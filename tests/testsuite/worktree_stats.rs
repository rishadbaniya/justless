//! `lookup`, `find` and `affected` record their code-graph use, and `stats`
//! counts the repository's other linked worktrees once, without changing them.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{BIN, git, has, lacks, text, tree};

const LIB: &str = "pub mod extra;\n\npub fn retry_budget(n: u32) -> u32 {\n    n + 1\n}\n";
const EXTRA: &str = "pub fn caller() -> u32 {\n    crate::retry_budget(2)\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn caller_adds_one() {\n        assert_eq!(super::caller(), 3);\n    }\n}\n";
const UNRELATED: &str = "pub fn quiet() -> u32 {\n    7\n}\n";

struct Lab {
    dir: TempDir,
    home: PathBuf,
}

impl Lab {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        fs::create_dir_all(&home).unwrap();
        Self { dir, home }
    }

    /// A committed Cargo project with a function, its caller and its test.
    fn repo(&self, name: &str) -> PathBuf {
        let root = self.dir.path().canonicalize().unwrap().join(name);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(root.join(".gitignore"), ".justless/\n").unwrap();
        fs::write(root.join("src/lib.rs"), LIB).unwrap();
        fs::write(root.join("src/extra.rs"), EXTRA).unwrap();
        fs::write(root.join("src/unrelated.rs"), UNRELATED).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "init"]);
        root
    }

    fn cli(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .env("CLAUDE_CONFIG_DIR", self.home.join(".claude"))
            .env("CODEX_HOME", self.home.join(".codex"))
            .env_remove("JUSTLESS_DISABLE")
            .output()
            .unwrap()
    }

    fn stdout(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.cli(cwd, args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        text(&output.stdout)
    }

    fn stats(&self, cwd: &Path) -> Value {
        serde_json::from_str(&self.stdout(cwd, &["stats", "--json"])).unwrap()
    }

    /// The code-graph totals of `stats --json`: calls, printed bytes and
    /// referenced file bytes.
    fn graph(&self, cwd: &Path) -> [u64; 3] {
        let graph = &self.stats(cwd)["graph"];
        ["calls", "shown_bytes", "referenced_file_bytes"].map(|key| graph[key].as_u64().unwrap())
    }

    /// Runs `args` and returns its stdout and what it added to the code-graph
    /// totals.
    fn measured(&self, cwd: &Path, args: &[&str]) -> (String, [u64; 3]) {
        let before = self.graph(cwd);
        let output = self.stdout(cwd, args);
        let after = self.graph(cwd);
        (output, [0, 1, 2].map(|at| after[at] - before[at]))
    }
}

/// The bytes of the distinct files named, in a project.
fn bytes(root: &Path, files: &[&str]) -> u64 {
    let mut files = files.to_vec();
    files.sort_unstable();
    files.dedup();
    files
        .iter()
        .map(|file| fs::metadata(root.join(file)).unwrap().len())
        .sum()
}

/// The `key` of each of `items` that has one.
fn strings<'a>(items: &'a Value, key: &str) -> Vec<&'a str> {
    items
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item[key].as_str())
        .collect()
}

#[test]
fn lookup_find_and_affected_record_their_exact_output_and_the_files_they_show() {
    let lab = Lab::new();
    let root = lab.repo("repo");
    let both = bytes(&root, &["src/lib.rs", "src/extra.rs"]);

    // `find`: the files of the matches on the page.
    let (page, added) = lab.measured(&root, &["find", "retry_budget", "--json"]);
    let json: Value = serde_json::from_str(&page).unwrap();
    let mut files = strings(&json["matches"], "file");
    files.sort_unstable();
    assert_eq!(files, ["src/extra.rs", "src/lib.rs"], "{json:#}");
    assert_eq!(added, [1, page.len() as u64, both]);
    let (output, added) = lab.measured(&root, &["find", "retry_budget"]);
    assert_eq!(added, [1, output.len() as u64, both]);
    // A page of one match counts that match's file alone.
    let (page, added) = lab.measured(&root, &["find", "retry_budget", "--limit", "1", "--json"]);
    let json: Value = serde_json::from_str(&page).unwrap();
    let shown = strings(&json["matches"], "file");
    assert_eq!(shown.len(), 1, "{json:#}");
    assert_eq!(added, [1, page.len() as u64, bytes(&root, &shown)]);

    // `affected`: the target's file, its dependents' and its tests', in text
    // and JSON, and a call with nothing changed.
    for args in [
        &["affected", "retry_budget"][..],
        &["affected", "retry_budget", "--json"],
    ] {
        let (output, added) = lab.measured(&root, args);
        has(&output, "caller");
        assert_eq!(added, [1, output.len() as u64, both], "{output}");
    }
    let (output, added) = lab.measured(&root, &["affected", "--changes"]);
    has(&output, "No changed files.");
    assert_eq!(added, [1, output.len() as u64, 0]);

    // `lookup`: the files of the results shown, never a run's log window.
    lab.stdout(&root, &["run", "--", "echo", "retry budget exhausted"]);
    let args = ["lookup", "retry", "budget", "exhausted", "--logs"];
    let (page, added) = lab.measured(&root, &[&args[..], &["--json"]].concat());
    let json: Value = serde_json::from_str(&page).unwrap();
    let results = &json["results"];
    assert!(strings(results, "run").len() == 1, "{json:#}");
    let shown = strings(results, "file");
    assert!(shown.contains(&"src/lib.rs"), "{json:#}");
    lacks(&shown.join(" "), ".justless");
    assert_eq!(added, [1, page.len() as u64, bytes(&root, &shown)]);
    let (output, added) = lab.measured(&root, &args);
    has(&output, "src/lib.rs");
    assert_eq!(added, [1, output.len() as u64, bytes(&root, &shown)]);

    let graph = &lab.stats(&root)["graph"];
    assert_eq!(
        graph["by_command"],
        json!({"affected": 3, "find": 3, "lookup": 2}),
        "{graph:#}"
    );
}

#[test]
fn stats_counts_linked_worktrees_once_and_never_changes_them() {
    let lab = Lab::new();
    let main = lab.repo("main");
    let base = main.parent().unwrap().to_path_buf();
    for name in ["linked", "bare", "aliased", "stale", "reused"] {
        git(&main, &["worktree", "add", "-q", &format!("../{name}")]);
    }
    let linked = base.join("linked");
    lab.stdout(&main, &["run", "--", "echo", "main"]);
    lab.stdout(&linked, &["run", "--", "echo", "linked"]);
    lab.stdout(&linked, &["find", "retry_budget"]);
    let (linked_graph, linked_runs) = {
        let stats = lab.stats(&linked);
        assert_eq!(stats["runs"], 1);
        assert!(stats.get("linked_worktrees").is_none(), "{stats:#}");
        (stats["graph"].clone(), stats["runs"].clone())
    };
    assert_eq!(linked_graph["calls"], 1);
    assert_eq!(linked_runs, 1);
    // A worktree whose state is a link to another's is not followed.
    #[cfg(unix)]
    std::os::unix::fs::symlink(linked.join(".justless"), base.join("aliased/.justless")).unwrap();
    // A worktree removed without `git worktree prune`, and one whose folder now
    // holds another repository, are left out though Git still lists them.
    let stale = base.join("stale");
    lab.stdout(&stale, &["run", "--", "echo", "stale"]);
    fs::remove_dir_all(&stale).unwrap();
    let reused = base.join("reused");
    fs::remove_dir_all(&reused).unwrap();
    fs::create_dir_all(&reused).unwrap();
    git(&reused, &["init", "-q"]);
    lab.stdout(&reused, &["run", "--", "echo", "reused"]);
    assert!(git(&main, &["worktree", "list"]).contains("stale"));

    let before = tree(&linked.join(".justless"));
    let stats = lab.stats(&main);
    assert_eq!(stats["linked_worktrees"], 1, "{stats:#}");
    assert_eq!(stats["runs"], 2, "{stats:#}");
    assert_eq!(stats["graph"], linked_graph);
    let report = lab.stdout(&main, &["stats"]);
    has(&report, "across 2 run(s) (including 1 linked worktree(s))");
    // Read without a change, and without making state where there was none.
    assert_eq!(tree(&linked.join(".justless")), before);
    assert!(!base.join("bare/.justless").exists());

    // A checkout with no other worktree reports as before.
    let solo = lab.repo("solo");
    lab.stdout(&solo, &["run", "--", "echo", "solo"]);
    let stats = lab.stats(&solo);
    assert!(stats.get("linked_worktrees").is_none(), "{stats:#}");
    lacks(&lab.stdout(&solo, &["stats"]), "linked worktree");
}
