//! The machine-wide project registry: `$XDG_STATE_HOME/justless/projects.json`,
//! or `~/.local/state/justless/projects.json`.
//!
//! Each project keeps its own data in its `.justless/`, so deleting that directory
//! still deletes its archived output. The registry only lists where those
//! directories are: each project root, its repository (the resolved common Git
//! directory, shared by a repository's worktrees) and when
//! Justless last used it. It never holds output or command lines. A project is
//! added or refreshed when its `.justless/` is used, at most once an hour, so the
//! file is safe to delete and is rebuilt as projects are used. It lets `stats --all`
//! total every project, `log`, `search` and `context --run` find a run made in
//! another project, and `doctor` list the projects with hooks.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::text::{now_ms, previewing};
use crate::workspace::{Workspace, git_common_dir, private_dir, write_json};

const FILE: &str = "projects.json";
/// How long a use counts as recent enough that the entry is not rewritten.
const REFRESH_MS: u64 = 60 * 60 * 1000;
/// The most projects kept, most recently used first.
const MAX_PROJECTS: usize = 1000;
/// Hard ceiling on `projects.json` size so a corrupted or attacker-planted file
/// cannot force an unbounded read.
const MAX_REGISTRY_BYTES: u64 = 4 * 1024 * 1024;
/// Internal, for tests: the folders that count as temporary, separated like `PATH`,
/// instead of the system's temporary folder, `/tmp` and `/var/tmp`.
pub const TEMP_OVERRIDE: &str = "JUSTLESS_TEST_TEMP_DIRS";

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    projects: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub root: PathBuf,
    /// The repository's common Git directory, the same for each of its worktrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<PathBuf>,
    /// When Justless last used the project, in Unix milliseconds.
    #[serde(default)]
    pub used_ms: u64,
}

/// The registry's directory, or `None` without a state or home directory.
pub fn home() -> Option<PathBuf> {
    let variable = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    variable("XDG_STATE_HOME")
        .filter(|path| path.is_absolute())
        .or_else(|| variable(home).map(|home| home.join(".local").join("state")))
        .map(|state| state.join("justless"))
}

fn load(directory: &Path) -> Registry {
    crate::text::read_regular_capped_nofollow(&directory.join(FILE), MAX_REGISTRY_BYTES)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Whether `root` is an existing real project directory with a real `.justless/`
/// state directory (never following symlinks on either component).
fn has_live_project(root: &Path) -> bool {
    root.is_absolute()
        && fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir())
        && fs::symlink_metadata(root.join(".justless")).is_ok_and(|meta| meta.is_dir())
}

/// Whether `root` is an existing real project directory (used by read-only
/// `projects()` to filter deleted temporary directories without hiding live
/// projects whose `.justless/` was removed).
fn has_live_root(root: &Path) -> bool {
    root.is_absolute() && fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir())
}

/// Deduplicates entries by `root` in place (keeping the newest timestamp and
/// preserving `repository` when set), ordered most recently used first.
fn normalize_entries(projects: &mut Vec<Entry>) {
    projects.sort_by(|a, b| a.root.cmp(&b.root).then_with(|| b.used_ms.cmp(&a.used_ms)));
    projects.dedup_by(|later, kept| {
        if later.root == kept.root {
            if kept.repository.is_none() {
                kept.repository = later.repository.take();
            }
            true
        } else {
            false
        }
    });
    projects.sort_by(|a, b| b.used_ms.cmp(&a.used_ms).then_with(|| a.root.cmp(&b.root)));
}

/// Drops entries whose project root or `.justless/` state is gone (except an
/// optional `keep` root being recorded right now), deduplicates, orders most
/// recently used first, and enforces `MAX_PROJECTS`.
fn prune_and_normalize(projects: &mut Vec<Entry>, keep: Option<&Path>) {
    projects.retain(|entry| {
        keep.is_some_and(|root| entry.root == root) || has_live_project(&entry.root)
    });
    normalize_entries(projects);
    projects.truncate(MAX_PROJECTS);
}

fn entry_is_recent(registry: &Registry, root: &Path, now: u64) -> bool {
    registry
        .projects
        .iter()
        .any(|entry| entry.root == root && now.saturating_sub(entry.used_ms) < REFRESH_MS)
}

fn projects_in(directory: &Path) -> Vec<Entry> {
    let mut projects = load(directory).projects;
    projects.retain(|entry| has_live_root(&entry.root));
    normalize_entries(&mut projects);
    projects.truncate(MAX_PROJECTS);
    projects
}

/// The registered projects whose directories still exist, most recently used first.
/// Read-only: never writes or acquires a lock.
pub fn projects() -> Vec<Entry> {
    home().map(|home| projects_in(&home)).unwrap_or_default()
}

/// Note that Justless used `workspace`. Rewrites the file only when the project is
/// new or its last use is over an hour old, never waits for another process, and
/// ignores every error: the registry is a convenience.
pub fn touch(workspace: &Workspace) {
    if previewing() {
        return;
    }
    let Some(directory) = home() else {
        return;
    };
    let _ = touch_at(&directory, &workspace.root, now_ms());
}

/// Updates the registry in `directory` for `root` at `now` (Unix milliseconds).
/// Returns `true` when `projects.json` was written, and `false` when the write
/// was skipped (no `.justless/` state dir, entry updated within `REFRESH_MS`,
/// lock held by another process, or no effective change).
fn touch_at(directory: &Path, root: &Path, now: u64) -> bool {
    if !has_live_project(root) {
        return false;
    }
    if entry_is_recent(&load(directory), root, now) {
        return false;
    }
    // Resolve the common Git directory before acquiring the non-blocking lock
    // (pure filesystem reads, zero subprocesses) to minimize contention across
    // parallel worktree agents.
    let repo = repository(root);
    update(directory, |registry| {
        if entry_is_recent(registry, root, now) {
            return false;
        }
        let before = registry.projects.clone();
        registry.projects.retain(|entry| entry.root != root);
        registry.projects.push(Entry {
            root: root.to_path_buf(),
            repository: repo,
            used_ms: now,
        });
        prune_and_normalize(&mut registry.projects, Some(root));
        registry.projects != before
    })
    .unwrap_or(false)
}

/// Drop `root` from the registry, as `init --remove --purge` does.
pub fn forget(root: &Path) {
    if let Some(directory) = home() {
        let _ = forget_at(&directory, root);
    }
}

fn forget_at(directory: &Path, root: &Path) -> bool {
    if !fs::symlink_metadata(directory.join(FILE)).is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    update(directory, |registry| {
        let before = registry.projects.clone();
        registry.projects.retain(|entry| entry.root != root);
        prune_and_normalize(&mut registry.projects, None);
        registry.projects != before
    })
    .unwrap_or(false)
}

/// Apply `change` without ever waiting on a lock, skipping when another process
/// holds the non-blocking lock or when `projects.json` / `projects.lock` is a
/// symlink or non-regular file. Writes atomically via a private temp file and
/// rename. Returns `Ok(true)` only when `projects.json` was actually written.
fn update(directory: &Path, change: impl FnOnce(&mut Registry) -> bool) -> Result<bool> {
    if let Some(parent) = directory.parent() {
        fs::create_dir_all(parent)?;
    }
    private_dir(directory)?;
    let file = directory.join(FILE);
    if let Ok(meta) = fs::symlink_metadata(&file)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Ok(false);
    }
    let lock_path = directory.join("projects.lock");
    if let Ok(meta) = fs::symlink_metadata(&lock_path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Ok(false);
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let lock = options.open(&lock_path)?;
    if !lock.metadata()?.is_file() {
        return Ok(false);
    }
    if lock.try_lock().is_err() {
        return Ok(false);
    }
    let mut registry = load(directory);
    if change(&mut registry) {
        // Re-verify target is not a symlink or non-regular file right before rename.
        if let Ok(meta) = fs::symlink_metadata(&file)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Ok(false);
        }
        // The temporary file `write_json` renames into place is private.
        write_json(&file, &registry)?;
        return Ok(true);
    }
    Ok(false)
}

/// The resolved common Git directory of the repository at `root`, if it is one.
pub fn repository(root: &Path) -> Option<PathBuf> {
    git_common_dir(root)
}

/// The folders whose projects `stats --all` and `discover --all` leave out unless asked.
pub fn temporary_folders() -> Vec<PathBuf> {
    let folders = match std::env::var_os(TEMP_OVERRIDE) {
        Some(list) => std::env::split_paths(&list).collect(),
        None => vec![
            std::env::temp_dir(),
            PathBuf::from("/tmp"),
            PathBuf::from("/var/tmp"),
        ],
    };
    folders
        .into_iter()
        .filter_map(|folder| folder.canonicalize().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn touch_skips_redundant_disk_rewrite_within_throttle_window_and_deduplicates() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let reg_dir = base.join("state/justless");

        // Primary repo + linked worktree, resolved purely via filesystem.
        let primary = base.join("repo");
        let wt_gitdir = primary.join(".git/worktrees/wt-1");
        let worktree = base.join("wt-1");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(primary.join(".justless")).unwrap();
        fs::create_dir_all(worktree.join(".justless")).unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: ../repo/.git/worktrees/wt-1\n",
        )
        .unwrap();

        // `touch_at` never waits on the lock. While other tests spawn children, a
        // forked child can briefly inherit the lock descriptor until it execs, so
        // a write that must land retries for a moment instead of failing.
        let lands = |now| {
            (0..100).any(|_| {
                touch_at(&reg_dir, &worktree, now) || {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    false
                }
            })
        };

        let t0 = 1_700_000_000_000;
        assert!(lands(t0));

        let file = reg_dir.join(FILE);
        let bytes_before = fs::read(&file).unwrap();
        #[cfg(unix)]
        let inode_before = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&file).unwrap().ino()
        };

        let first = load(&reg_dir);
        assert_eq!(first.projects.len(), 1);
        assert_eq!(first.projects[0].root, worktree);
        assert_eq!(first.projects[0].repository, Some(primary.join(".git")));
        assert_eq!(first.projects[0].used_ms, t0);

        // Rapid back-to-back touches within the throttle window skip disk writes.
        assert!(!touch_at(&reg_dir, &worktree, t0 + 50));
        assert!(!touch_at(&reg_dir, &worktree, t0 + REFRESH_MS - 1));
        assert_eq!(fs::read(&file).unwrap(), bytes_before);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&file).unwrap().ino(), inode_before);
        }

        // Once the throttle window elapses, the entry updates cleanly with no duplicate.
        let t1 = t0 + REFRESH_MS;
        assert!(lands(t1));
        let refreshed = load(&reg_dir);
        assert_eq!(refreshed.projects.len(), 1);
        assert_eq!(refreshed.projects[0].root, worktree);
        assert_eq!(refreshed.projects[0].repository, Some(primary.join(".git")));
        assert_eq!(refreshed.projects[0].used_ms, t1);

        // Pre-existing duplicate paths collapse to one entry keeping the newest timestamp.
        let mut dupes = vec![
            Entry {
                root: primary.clone(),
                repository: Some(primary.join(".git")),
                used_ms: t0,
            },
            Entry {
                root: primary.clone(),
                repository: None,
                used_ms: t1,
            },
            Entry {
                root: worktree.clone(),
                repository: Some(primary.join(".git")),
                used_ms: t0 + 100,
            },
        ];
        normalize_entries(&mut dupes);
        assert_eq!(dupes.len(), 2);
        assert_eq!(dupes[0].root, primary);
        assert_eq!(dupes[0].used_ms, t1);
        assert_eq!(dupes[0].repository, Some(primary.join(".git")));
        assert_eq!(dupes[1].root, worktree);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_projects_json_does_not_block_load() {
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join(FILE);
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );

        let dir = temp.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let reg = load(&dir);
            let _ = tx.send(reg.projects.len());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(count) => assert_eq!(count, 0),
            Err(_) => panic!("registry::load blocked on a FIFO projects.json"),
        }
    }

    /// `touch_at` and `forget_at` intentionally never wait on `projects.lock`.
    /// While sibling tests spawn child processes (`mkfifo`, etc.), a forked
    /// child can briefly inherit the lock descriptor until `exec`, so a write
    /// that must land retries briefly instead of flaking.
    fn lands(mut op: impl FnMut() -> bool) -> bool {
        (0..100).any(|_| {
            op() || {
                std::thread::sleep(std::time::Duration::from_millis(5));
                false
            }
        })
    }

    #[test]
    fn touch_and_read_prune_deleted_projects_preserve_valid_and_enforce_cap() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let reg_dir = base.join("state/justless");

        let valid_a = base.join("valid-a");
        let valid_b = base.join("valid-b");
        let stale_temp = base.join("ephemeral-test-dir");
        for p in [&valid_a, &valid_b, &stale_temp] {
            fs::create_dir_all(p.join(".justless")).unwrap();
        }

        let t0 = 1_700_000_000_000;
        assert!(lands(|| touch_at(&reg_dir, &valid_a, t0)));
        assert!(lands(|| touch_at(&reg_dir, &stale_temp, t0 + 10)));
        assert_eq!(projects_in(&reg_dir).len(), 2);

        // Delete the temporary project; read-only `projects_in` drops it immediately
        // without rewriting disk, and the next touch prunes it from `projects.json`.
        fs::remove_dir_all(&stale_temp).unwrap();
        let read_only = projects_in(&reg_dir);
        assert_eq!(read_only.len(), 1);
        assert_eq!(read_only[0].root, valid_a);

        assert!(lands(|| touch_at(&reg_dir, &valid_b, t0 + 20)));
        let on_disk = load(&reg_dir).projects;
        assert_eq!(on_disk.len(), 2);
        assert_eq!(on_disk[0].root, valid_b);
        assert_eq!(on_disk[1].root, valid_a);

        // Cap enforcement: keep newest `MAX_PROJECTS` valid entries.
        let mut many: Vec<Entry> = (0..MAX_PROJECTS + 25)
            .map(|i| Entry {
                root: base.join(format!("p-{i:04}")),
                repository: None,
                used_ms: t0 + i as u64,
            })
            .collect();
        normalize_entries(&mut many);
        many.truncate(MAX_PROJECTS);
        assert_eq!(many.len(), MAX_PROJECTS);
        assert_eq!(many[0].used_ms, t0 + (MAX_PROJECTS + 24) as u64);
        assert_eq!(many.last().unwrap().used_ms, t0 + 25);

        // `forget_at` removes the target and keeps valid peers intact.
        assert!(lands(|| forget_at(&reg_dir, &valid_a)));
        let after_forget = load(&reg_dir).projects;
        assert_eq!(after_forget.len(), 1);
        assert_eq!(after_forget[0].root, valid_b);
    }

    #[test]
    fn update_never_waits_when_lock_is_held() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let reg_dir = base.join("state/justless");
        let project = base.join("proj");
        fs::create_dir_all(&reg_dir).unwrap();
        fs::create_dir_all(project.join(".justless")).unwrap();

        let lock = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(reg_dir.join("projects.lock"))
            .unwrap();
        lock.lock().unwrap();

        let started = std::time::Instant::now();
        assert!(!touch_at(&reg_dir, &project, 1_700_000_000_000));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "registry::touch_at must never block on a held lock"
        );
        assert!(!reg_dir.join(FILE).exists());
        drop(lock);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_at_registry_file_lock_or_project_state_are_rejected() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let reg_dir = base.join("state/justless");
        fs::create_dir_all(&reg_dir).unwrap();

        let outside = base.join("outside.json");
        let payload = r#"{"projects":[{"root":"/tmp/fake","used_ms":1}]}"#;
        fs::write(&outside, payload).unwrap();

        // Symlinked `projects.json` is never followed on read or overwritten on write.
        let file = reg_dir.join(FILE);
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        assert!(load(&reg_dir).projects.is_empty());

        let project = base.join("real-proj");
        fs::create_dir_all(project.join(".justless")).unwrap();
        assert!(!touch_at(&reg_dir, &project, 1_700_000_000_000));
        assert_eq!(fs::read_to_string(&outside).unwrap(), payload);
        assert!(
            fs::symlink_metadata(&file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_file(&file).unwrap();

        // Symlinked `projects.lock` is rejected safely.
        let lock_target = base.join("lock-target");
        fs::write(&lock_target, "keep").unwrap();
        std::os::unix::fs::symlink(&lock_target, reg_dir.join("projects.lock")).unwrap();
        assert!(!touch_at(&reg_dir, &project, 1_700_000_000_000));
        assert_eq!(fs::read_to_string(&lock_target).unwrap(), "keep");
        fs::remove_file(reg_dir.join("projects.lock")).unwrap();

        // Project whose `.justless` is a symlink is not registered.
        let sym_proj = base.join("sym-proj");
        fs::create_dir_all(&sym_proj).unwrap();
        std::os::unix::fs::symlink(project.join(".justless"), sym_proj.join(".justless")).unwrap();
        assert!(!touch_at(&reg_dir, &sym_proj, 1_700_000_000_000));
    }
}
