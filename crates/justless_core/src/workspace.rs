use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Location {
    pub file: String,
    pub start: usize,
    pub end: usize,
}

impl std::fmt::Display for Location {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let file = display_path(&self.file);
        if self.start == self.end {
            write!(formatter, "{file}:{}", self.start)
        } else {
            write!(formatter, "{file}:{}-{}", self.start, self.end)
        }
    }
}

/// Quotes a name that contains control characters, such as a newline, so one
/// result stays on one line. Other names are returned unchanged.
pub fn display_path(name: &str) -> std::borrow::Cow<'_, str> {
    if name.chars().any(char::is_control) {
        format!("{name:?}").into()
    } else {
        name.into()
    }
}

#[derive(Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub state: PathBuf,
    /// The directory the command started in, which can lie outside `root`. A
    /// command printed for the agent to run next is run from here. Empty when
    /// that directory is unknown, as for the MCP server's commands.
    pub origin: PathBuf,
}

/// Set for a command whose output reaches an agent whose shell may work anywhere,
/// such as the MCP server's child: every command it prints names `--root`.
pub const ORIGIN_UNKNOWN: &str = "JUSTLESS_ORIGIN_UNKNOWN";

/// How a `justless` command printed for the agent to run next starts, so that
/// run from the directory the printing command started in it reaches the same
/// workspace. Each is `justless`, or `justless --root ROOT` with the absolute root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    /// For commands that name runs, recall IDs, symbols or workspace-relative
    /// paths: `--root` when a plain `justless` started there finds another root.
    pub command: String,
    /// For `read`, `expand` and `edit`, whose bare paths resolve from the current
    /// directory first unless `--root` is given: `--root` also whenever that
    /// directory is not the root.
    pub files: String,
}

impl Invocation {
    pub fn plain() -> Self {
        Self {
            command: "justless".into(),
            files: "justless".into(),
        }
    }
}

/// A path quoted for a POSIX shell when it needs quoting.
pub fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    shlex::try_quote(&text).map_or_else(|_| text.to_string(), |quoted| quoted.into_owned())
}

/// A relative file path as a printed command's argument: quoted for a POSIX
/// shell, and starting with `./` when it would otherwise start with `-`, so the
/// command reads it as a path rather than an option (`-release.md`).
pub fn shell_path(file: &str) -> String {
    if file.starts_with('-') {
        shell_quote(Path::new(&format!("./{file}")))
    } else {
        shell_quote(Path::new(file))
    }
}

/// Text as a printed command's last positional argument: quoted, and after
/// `--` when it starts with `-`, so the command reads it as text, not an option.
pub fn shell_text(text: &str) -> String {
    let quoted = shell_quote(Path::new(text));
    if text.starts_with('-') {
        format!("-- {quoted}")
    } else {
        quoted
    }
}

pub const PROJECT_MARKERS: &[&str] = &[
    ".justless.toml",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "go.mod",
    "pom.xml",
    "composer.json",
    "Gemfile",
    "CMakeLists.txt",
];

/// How a custom `[[filters]]` rule collapses consecutive duplicate lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DedupeMode {
    #[default]
    Off,
    Exact,
    Normalized,
}

impl<'de> Deserialize<'de> for DedupeMode {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = DedupeMode;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("false, true, or \"normalized\"")
            }

            fn visit_bool<E: serde::de::Error>(
                self,
                value: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(if value {
                    DedupeMode::Exact
                } else {
                    DedupeMode::Off
                })
            }

            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                match value {
                    "normalized" => Ok(DedupeMode::Normalized),
                    "exact" => Ok(DedupeMode::Exact),
                    "off" | "none" | "false" => Ok(DedupeMode::Off),
                    other => Err(E::invalid_value(serde::de::Unexpected::Str(other), &self)),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceRule {
    pub pattern: String,
    pub with: String,
}

/// Optional exit-code-specific override sub-table (`on_success` / `on_failure`)
/// for a custom `[[filters]]` rule.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutcomeRule {
    pub omit: Option<String>,
    pub keep: Option<String>,
    pub replace: Option<Vec<ReplaceRule>>,
    pub max_line_bytes: Option<usize>,
    pub on_empty: Option<String>,
    pub dedupe: Option<DedupeMode>,
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub strip_empty: Option<bool>,
}

#[derive(Clone)]
pub struct CompiledOutcome {
    pub omit: Option<Regex>,
    pub keep: Option<Regex>,
    pub replace: Option<Vec<(Regex, String)>>,
    pub max_line_bytes: Option<usize>,
    pub on_empty: Option<String>,
    pub dedupe: Option<DedupeMode>,
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub strip_empty: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub command: Vec<String>,
    #[serde(default)]
    pub omit: Option<String>,
    #[serde(default)]
    pub keep: Option<String>,
    #[serde(default)]
    pub replace: Vec<ReplaceRule>,
    #[serde(default)]
    pub max_line_bytes: Option<usize>,
    #[serde(default)]
    pub on_empty: Option<String>,
    #[serde(default)]
    pub dedupe: Option<DedupeMode>,
    #[serde(default)]
    pub head: Option<usize>,
    #[serde(default)]
    pub tail: Option<usize>,
    #[serde(default)]
    pub strip_empty: bool,
    #[serde(default)]
    pub on_success: Option<OutcomeRule>,
    #[serde(default)]
    pub on_failure: Option<OutcomeRule>,
}

#[derive(Clone)]
pub struct CompiledRule {
    pub omit: Option<Regex>,
    pub keep: Option<Regex>,
    pub replace: Vec<(Regex, String)>,
    pub max_line_bytes: Option<usize>,
    pub on_empty: Option<String>,
    pub dedupe: DedupeMode,
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub strip_empty: bool,
    pub on_success: Option<CompiledOutcome>,
    pub on_failure: Option<CompiledOutcome>,
}

fn compile_non_empty_regex(pattern: &str, field: &str) -> Result<Regex> {
    let regex = Regex::new(pattern).with_context(|| format!("invalid {field} regex"))?;
    ensure!(!regex.is_match(""), "{field} must not match empty text");
    Ok(regex)
}

fn compile_replace_rules(entries: &[ReplaceRule], field: &str) -> Result<Vec<(Regex, String)>> {
    let mut replace = Vec::with_capacity(entries.len());
    for entry in entries {
        let regex = compile_non_empty_regex(&entry.pattern, field)?;
        replace.push((regex, entry.with.clone()));
    }
    Ok(replace)
}

fn check_filter_limits(
    max_line_bytes: Option<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    prefix: &str,
) -> Result<()> {
    if let Some(limit) = max_line_bytes {
        ensure!(limit >= 16, "{prefix}.max_line_bytes must be at least 16");
    }
    if let Some(lines) = head {
        ensure!(lines > 0, "{prefix}.head must be positive");
    }
    if let Some(lines) = tail {
        ensure!(lines > 0, "{prefix}.tail must be positive");
    }
    Ok(())
}

impl OutcomeRule {
    fn has_action(&self) -> bool {
        self.omit.is_some()
            || self.keep.is_some()
            || self.replace.is_some()
            || self.max_line_bytes.is_some()
            || self.on_empty.is_some()
            || self.dedupe.is_some()
            || self.head.is_some()
            || self.tail.is_some()
            || self.strip_empty.is_some()
    }

    fn compile(&self, section: &str) -> Result<CompiledOutcome> {
        let omit = self
            .omit
            .as_deref()
            .map(|p| compile_non_empty_regex(p, &format!("{section}.omit")))
            .transpose()?;
        let keep = self
            .keep
            .as_deref()
            .map(|p| compile_non_empty_regex(p, &format!("{section}.keep")))
            .transpose()?;
        let replace = self
            .replace
            .as_deref()
            .map(|r| compile_replace_rules(r, &format!("{section}.replace.pattern")))
            .transpose()?;
        check_filter_limits(self.max_line_bytes, self.head, self.tail, section)?;
        Ok(CompiledOutcome {
            omit,
            keep,
            replace,
            max_line_bytes: self.max_line_bytes,
            on_empty: self.on_empty.clone(),
            dedupe: self.dedupe,
            head: self.head,
            tail: self.tail,
            strip_empty: self.strip_empty,
        })
    }
}

impl Rule {
    pub fn compile(&self) -> Result<CompiledRule> {
        ensure!(
            !self.command.is_empty() && self.command.iter().all(|s| !s.is_empty()),
            "filters.command needs a nonempty argv prefix"
        );
        let has_base = self.omit.is_some()
            || self.keep.is_some()
            || !self.replace.is_empty()
            || self.max_line_bytes.is_some()
            || self.on_empty.is_some()
            || self.dedupe.is_some_and(|mode| mode != DedupeMode::Off)
            || self.head.is_some()
            || self.tail.is_some()
            || self.strip_empty;
        let has_outcome = self
            .on_success
            .as_ref()
            .is_some_and(OutcomeRule::has_action)
            || self
                .on_failure
                .as_ref()
                .is_some_and(OutcomeRule::has_action);
        ensure!(
            has_base || has_outcome,
            "filters entry needs at least one action (omit, keep, replace, max_line_bytes, on_empty, dedupe, head, tail, strip_empty, on_success or on_failure)"
        );
        let omit = self
            .omit
            .as_deref()
            .map(|p| compile_non_empty_regex(p, "filters.omit"))
            .transpose()?;
        let keep = self
            .keep
            .as_deref()
            .map(|p| compile_non_empty_regex(p, "filters.keep"))
            .transpose()?;
        let replace = compile_replace_rules(&self.replace, "filters.replace.pattern")?;
        check_filter_limits(self.max_line_bytes, self.head, self.tail, "filters")?;
        let on_success = self
            .on_success
            .as_ref()
            .map(|rule| rule.compile("filters.on_success"))
            .transpose()?;
        let on_failure = self
            .on_failure
            .as_ref()
            .map(|rule| rule.compile("filters.on_failure"))
            .transpose()?;
        Ok(CompiledRule {
            omit,
            keep,
            replace,
            max_line_bytes: self.max_line_bytes,
            on_empty: self.on_empty.clone(),
            dedupe: self.dedupe.unwrap_or(DedupeMode::Off),
            head: self.head,
            tail: self.tail,
            strip_empty: self.strip_empty,
            on_success,
            on_failure,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GlobalFiltersFile {
    filters: Vec<Rule>,
}

/// Current user's home directory from `HOME` / `USERPROFILE` (`USERPROFILE`
/// first on Windows, `HOME` first elsewhere).
pub fn user_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Optional user-level custom filters file:
/// `$XDG_CONFIG_HOME/justless/filters.toml`, or `~/.config/justless/filters.toml`
/// (`%APPDATA%\justless\filters.toml` on Windows).
pub fn user_filters_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("justless").join("filters.toml"));
    }
    #[cfg(windows)]
    {
        if let Some(dir) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(dir).join("justless").join("filters.toml"));
        }
    }
    user_home().map(|home| home.join(".config").join("justless").join("filters.toml"))
}

/// Hard ceiling for `.justless.toml` / `filters.toml` config files.
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
/// Upper bounds for numeric `.justless.toml` settings to prevent overflow or
/// pathological allocations.
const MAX_CONTEXT_BUDGET: usize = 64 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_ADAPTIVE_CAP_BYTES: usize = 256 * 1024 * 1024;
const MAX_READ_OUTLINE_LINES: u64 = 10_000_000;

fn load_user_filters() -> Result<Vec<Rule>> {
    let Some(path) = user_filters_path() else {
        return Ok(Vec::new());
    };
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("read {} metadata", path.display()));
        }
    };
    ensure!(
        !metadata.file_type().is_symlink() && metadata.is_file(),
        "{} must be a regular file",
        path.display()
    );
    let text = crate::text::read_regular_text_capped_nofollow(&path, MAX_SETTINGS_BYTES)
        .with_context(|| format!("read {}", path.display()))?;
    let parsed = toml_edit::de::from_str::<GlobalFiltersFile>(&text)
        .with_context(|| format!("read {}", path.display()))?;
    for (index, rule) in parsed.filters.iter().enumerate() {
        rule.compile()
            .with_context(|| format!("invalid filters[{index}] in {}", path.display()))?;
    }
    Ok(parsed.filters)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TestSettings {
    /// Gitignore-syntax globs whose changes run every runner's full suite.
    pub full_suite_on: Vec<String>,
    /// Gitignore-syntax globs for changed files with no test impact.
    pub ignore: Vec<String>,
}

/// Reject an `exclude_commands` or `route_commands` entry that is empty or an
/// invalid expression.
pub fn check_command_rule(setting: &str, entry: &str) -> Result<()> {
    ensure!(
        !entry.trim().is_empty(),
        "{setting} entries must not be empty"
    );
    if entry.starts_with('^') {
        Regex::new(entry)
            .map_err(|error| anyhow::anyhow!("invalid {setting} regex {entry}: {error}"))?;
    }
    Ok(())
}

/// Reject an `exclude_commands` entry that is empty or an invalid expression.
pub fn check_exclusion(entry: &str) -> Result<()> {
    check_command_rule("exclude_commands", entry)
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub filters: Vec<Rule>,
    pub context_budget: usize,
    /// A Claude Code or Antigravity CLI read that returns at most this many lines
    /// is never replaced by an outline; 0 outlines any whole read over the context
    /// budget. See `agents.rs`.
    pub read_outline_lines: u64,
    /// Whether Antigravity CLI's `before-read` hook returns an outline for large
    /// unbounded `read_file`/`view_file` calls. Defaults to true.
    pub agy_read_outline: bool,
    pub max_output_bytes: usize,
    pub max_file_bytes: u64,
    /// The most captured runs kept under `.justless/runs/`, newest first.
    pub max_runs: usize,
    /// The most bytes those runs may hold. The newest run is always kept.
    pub max_archive_bytes: u64,
    /// The most bytes one run archives from each stream. Output past it is read
    /// and counted but not stored, so one command can never fill the disk.
    pub max_run_bytes: u64,
    /// Replace secrets in captured command output with markers.
    pub redact: bool,
    /// Regular expressions for detected values to leave visible.
    pub redact_allow: Vec<String>,
    /// `[test]`: which changes run the full suite or have no test impact.
    pub test: TestSettings,
    /// Adapt each command family's preview budget to how often agents reopened
    /// its clipped logs in full. See `adaptive.rs`.
    pub adaptive_previews: bool,
    /// The highest adapted budget. Defaults to four times `max_output_bytes`.
    pub adaptive_cap_bytes: Option<usize>,
    /// The lowest adapted budget. Defaults to half of `max_output_bytes`, at least 512.
    pub adaptive_floor_bytes: Option<usize>,
    /// Show JSON tables with consecutive rows that share a field's value under
    /// one `@ VALUE` line. Off by default: plain rows are easier to count and quote.
    pub json_grouping: bool,
    /// Commands every hook leaves alone: the first words of a command, or a
    /// regular expression when the entry starts with `^`. See `crate::rewrite`.
    pub exclude_commands: Vec<String>,
    /// Additional commands to route through `justless run` in non-auto-approving
    /// hook paths (Claude Code, Gemini CLI, and Antigravity CLI Tier 2 `ask`),
    /// using the same prefix or `^regex` syntax as `exclude_commands`.
    pub route_commands: Vec<String>,
    /// Whether the user-level hooks `init --global` installs work in this project.
    pub global_hooks: bool,
    /// Restrict output replacement strictly to bijective/lossless views.
    #[serde(default)]
    pub lossless_only: bool,
    /// Reuse warm index/state from the primary checkout when running in a linked
    /// Git worktree.
    #[serde(default = "default_true")]
    pub share_worktree_index: bool,
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            filters: Vec::new(),
            context_budget: 2400,
            read_outline_lines: 600,
            agy_read_outline: true,
            max_output_bytes: 4096,
            max_file_bytes: 2 * 1024 * 1024,
            max_runs: 500,
            max_archive_bytes: 256 * 1024 * 1024,
            max_run_bytes: 256 * 1024 * 1024,
            redact: true,
            redact_allow: Vec::new(),
            test: TestSettings::default(),
            adaptive_previews: true,
            adaptive_cap_bytes: None,
            adaptive_floor_bytes: None,
            json_grouping: false,
            exclude_commands: Vec::new(),
            route_commands: Vec::new(),
            global_hooks: true,
            lossless_only: false,
            share_worktree_index: true,
        }
    }
}

/// Upper bound for `.git` pointer and `commondir` files read by
/// [`git_common_dir`].
const MAX_GIT_POINTER_BYTES: u64 = 64 * 1024;

fn read_git_pointer(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_GIT_POINTER_BYTES {
        return None;
    }
    let text = crate::text::read_regular_to_string_nofollow(path).ok()?;
    let line = text.trim_end_matches(['\r', '\n']);
    if line.contains(['\r', '\n', '\0']) {
        return None;
    }
    Some(line.to_owned())
}

/// Legacy Win32 path ceiling below which stripping `\\?\` stays safe without
/// `longPathsEnabled` (248 leaves room for directory APIs and a NUL terminator).
const WINDOWS_SAFE_PATH_LEN: usize = 248;

fn is_windows_reserved_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    matches!(stem.len(), 3 | 4)
        && (stem.eq_ignore_ascii_case("CON")
            || stem.eq_ignore_ascii_case("PRN")
            || stem.eq_ignore_ascii_case("AUX")
            || stem.eq_ignore_ascii_case("NUL")
            || (stem.len() == 4
                && (stem.as_bytes()[..3].eq_ignore_ascii_case(b"COM")
                    || stem.as_bytes()[..3].eq_ignore_ascii_case(b"LPT"))
                && matches!(stem.as_bytes()[3], b'1'..=b'9')))
}

fn windows_components_safe(rest: &str) -> bool {
    rest.split(['\\', '/']).all(|part| {
        !matches!(part, "." | "..")
            && !part.ends_with(['.', ' '])
            && !is_windows_reserved_name(part)
    })
}

/// Strips Windows extended-length verbatim prefixes (`\\?\C:\...` -> `C:\...`
/// and `\\?\UNC\server\share\...` -> `\\server\share\...`) whenever the
/// normalized path stays safely representable by ordinary Win32 APIs and shells.
/// Keeps device namespaces (`\\?\Volume{...}\`, `\\?\GLOBALROOT\`,
/// `\\?\PhysicalDrive0`), paths containing `..`, reserved device names,
/// trailing dots/spaces, and long paths (`>= 248` chars) intact.
pub fn normalize_windows_verbatim_str(path: &str) -> Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };
    if rest.len() >= 4
        && rest.as_bytes()[..3].eq_ignore_ascii_case(b"UNC")
        && matches!(rest.as_bytes()[3], b'\\' | b'/')
    {
        let unc = &rest[4..];
        let mut parts = unc.split(['\\', '/']);
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        if server.is_empty()
            || share.is_empty()
            || !windows_components_safe(unc)
            || unc.len() + 2 >= WINDOWS_SAFE_PATH_LEN
        {
            return Cow::Borrowed(path);
        }
        return Cow::Owned(format!(r"\\{unc}"));
    }
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        && rest.len() < WINDOWS_SAFE_PATH_LEN
        && windows_components_safe(&rest[3..])
    {
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(path)
}

#[cfg(windows)]
fn strip_windows_verbatim_path(path: PathBuf) -> PathBuf {
    match path.to_str() {
        Some(text) => match normalize_windows_verbatim_str(text) {
            Cow::Borrowed(same) if same.len() == text.len() => path,
            Cow::Borrowed(trimmed) => PathBuf::from(trimmed),
            Cow::Owned(normalized) => PathBuf::from(normalized),
        },
        None => path,
    }
}

pub fn canonicalize_clean(path: &Path) -> io::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    #[cfg(windows)]
    {
        Ok(strip_windows_verbatim_path(canonical))
    }
    #[cfg(not(windows))]
    {
        Ok(canonical)
    }
}

/// Parses a `<root>/.git` regular file (`gitdir: <path>`) and optional
/// `<gitdir>/commondir` without spawning any subprocesses.
fn parse_gitfile(root: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let line = read_git_pointer(&root.join(".git"))?;
    let raw_gitdir = line.strip_prefix("gitdir:")?.trim();
    if raw_gitdir.is_empty() {
        return None;
    }
    let gitdir = canonicalize_clean(&root.join(raw_gitdir)).ok()?;
    if !gitdir.is_dir() {
        return None;
    }
    let commondir_file = gitdir.join("commondir");
    match fs::symlink_metadata(&commondir_file) {
        Ok(_) => {
            let raw_common = read_git_pointer(&commondir_file)?;
            let raw_common = raw_common.trim();
            if raw_common.is_empty() {
                return None;
            }
            let common = canonicalize_clean(&gitdir.join(raw_common)).ok()?;
            if !common.is_dir() {
                return None;
            }
            Some((gitdir, Some(common)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some((gitdir, None)),
        Err(_) => None,
    }
}

/// Returns the shared common Git directory only when `root` is a linked Git
/// worktree (`.git` regular file with a distinct `<gitdir>/commondir`, a
/// canonicalized `gitdir` strictly under `<common>/worktrees`, and a regular
/// `<gitdir>/gitdir` file resolving back to `<root>/.git`).
fn linked_worktree_common_dir(root: &Path) -> Option<PathBuf> {
    let (gitdir, common) = parse_gitfile(root)?;
    let common = common?;
    if common == gitdir {
        return None;
    }
    let worktrees_link = common.join("worktrees");
    if !fs::symlink_metadata(&worktrees_link).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let worktrees_dir = canonicalize_clean(&worktrees_link).ok()?;
    if gitdir == worktrees_dir || !gitdir.starts_with(&worktrees_dir) {
        return None;
    }
    let backptr_raw = read_git_pointer(&gitdir.join("gitdir"))?;
    let backptr_raw = backptr_raw.trim();
    if backptr_raw.is_empty() {
        return None;
    }
    let backptr = canonicalize_clean(&gitdir.join(backptr_raw)).ok()?;
    let expected_gitfile = canonicalize_clean(&root.join(".git")).ok()?;
    (backptr == expected_gitfile).then_some(common)
}

/// The checkout an entry of `<common>/worktrees` belongs to: the folder its
/// `gitdir` file names the `.git` file of, when that `.git` file is a regular
/// file naming this same entry and `common` with a back-pointer that resolves to
/// it, as [`linked_worktree_common_dir`] checks. `worktrees` is the canonical
/// `<common>/worktrees`.
fn linked_worktree_root(entry: &Path, common: &Path, worktrees: &Path) -> Option<PathBuf> {
    // A link among the entries is not followed.
    if !fs::symlink_metadata(entry).is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let gitdir = canonicalize_clean(entry).ok()?;
    if gitdir == worktrees || !gitdir.starts_with(worktrees) {
        return None;
    }
    let pointer = read_git_pointer(&gitdir.join("gitdir"))?;
    let pointer = pointer.trim();
    if pointer.is_empty() {
        return None;
    }
    let root = gitdir.join(pointer).parent()?.to_path_buf();
    let (named, _) = parse_gitfile(&root)?;
    (named == gitdir && linked_worktree_common_dir(&root).as_deref() == Some(common))
        .then_some(root)
}

/// Resolves the common Git directory for `root` using only filesystem reads
/// (zero subprocesses):
/// - For a normal checkout (`<root>/.git` directory), returns the canonicalized
///   `<root>/.git`.
/// - For a linked Git worktree (`<root>/.git` file + `<gitdir>/commondir`),
///   returns the canonicalized shared Git directory.
/// - For a submodule or separate-git-dir `.git` file without `commondir`,
///   returns the canonicalized `<gitdir>`.
/// - Returns `None` when `.git` is missing, malformed, or points to a broken
///   or non-directory path.
pub fn git_common_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let metadata = fs::symlink_metadata(&dot_git).ok()?;
    if metadata.is_dir() {
        return canonicalize_clean(&dot_git)
            .ok()
            .filter(|path| path.is_dir());
    }
    if metadata.is_file() {
        let (gitdir, common) = parse_gitfile(root)?;
        return Some(common.unwrap_or(gitdir));
    }
    None
}

/// The marked root of a workspace entered at `cwd` when no `--root` is given: the
/// nearest Git checkout, then the nearest Justless state or settings, then the
/// nearest project manifest. Without one, `cwd` itself is the root.
pub fn marked_root(cwd: &Path) -> Option<&Path> {
    cwd.ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .or_else(|| {
            cwd.ancestors().find(|ancestor| {
                ancestor.join(".justless").is_dir() || ancestor.join(".justless.toml").is_file()
            })
        })
        .or_else(|| {
            cwd.ancestors().find(|ancestor| {
                PROJECT_MARKERS
                    .iter()
                    .any(|name| ancestor.join(name).is_file())
            })
        })
}

/// The root a plain `justless` started in `start` takes: its marked root, or
/// `start` itself.
pub fn found_root(start: &Path) -> &Path {
    marked_root(start).unwrap_or(start)
}

/// Whether an error means a path is gone: removed, or under something that is
/// not a directory.
fn gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The canonical directory at or nearest above `path`, for a hook whose `cwd` was
/// removed, such as a build folder an agent deleted while working in it. Only an
/// absolute path without `..` is walked, one component at a time, past parts
/// that are gone; a link whose target is gone stops the walk, since the
/// directory the agent was in was where the link led, not beside the link.
pub fn existing_dir(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return None;
    }
    for ancestor in path.ancestors() {
        match fs::metadata(ancestor) {
            Ok(metadata) if metadata.is_dir() => return canonicalize_clean(ancestor).ok(),
            // A `cwd` under a file names no directory there.
            Ok(_) => {}
            Err(error) if gone(&error) => {
                if fs::symlink_metadata(ancestor).is_ok_and(|metadata| metadata.is_symlink()) {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    None
}

impl Workspace {
    pub fn discover(root: Option<&Path>) -> Result<Self> {
        Self::locate(root, None, false)
    }

    /// Searches upward from `start` instead of the working directory, the way
    /// a command run from `start` would find its project.
    pub fn discover_from(start: &Path) -> Result<Self> {
        Self::locate(None, Some(start), false)
    }

    /// The workspace a hook serves: the one [`Workspace::discover`] finds, or,
    /// when the directory the hook runs in was removed and no root is given, the
    /// one the `cwd` its input names would find, searched from the nearest
    /// directory above it that still exists. A hook given a root serves it from
    /// wherever it runs. Commands keep failing in a removed directory instead,
    /// since they would run somewhere else.
    pub fn for_hook(root: Option<&Path>, cwd: Option<&Path>) -> Result<Self> {
        if root.is_some() {
            return Self::locate(root, None, true);
        }
        match (Self::discover(None), cwd) {
            (Err(_), Some(cwd)) if std::env::current_dir().is_err_and(|error| gone(&error)) => {
                Self::locate(None, Some(cwd), true)
            }
            (found, _) => found,
        }
    }

    /// For a hook, with `stand_in`, a `start` that is gone is searched from the
    /// nearest directory above it that still exists, and the start or root given
    /// stands in for a working directory that was removed.
    fn locate(root: Option<&Path>, start: Option<&Path>, stand_in: bool) -> Result<Self> {
        let current = std::env::current_dir().and_then(|dir| canonicalize_clean(&dir));
        let start = match start {
            Some(start) => Some(match canonicalize_clean(start) {
                Err(error) if stand_in && gone(&error) => existing_dir(start)
                    .ok_or(error)
                    .with_context(|| format!("open {}", start.display()))?,
                found => found.with_context(|| format!("open {}", start.display()))?,
            }),
            None => None,
        };
        let root = match root {
            Some(root) => {
                Some(canonicalize_clean(root).with_context(|| format!("open {}", root.display()))?)
            }
            None => None,
        };
        let cwd = match current {
            Ok(cwd) => cwd,
            Err(error) if stand_in && gone(&error) => {
                start.clone().or_else(|| root.clone()).ok_or(error)?
            }
            Err(error) => return Err(error.into()),
        };
        let start = start.unwrap_or_else(|| cwd.clone());
        let root = match root {
            Some(root) => root,
            None => found_root(&start).to_path_buf(),
        };
        ensure!(root.is_dir(), "{} is not a directory", root.display());
        let origin = if std::env::var_os(ORIGIN_UNKNOWN).is_some() {
            PathBuf::new()
        } else {
            cwd.clone()
        };
        let cwd = if cwd.starts_with(&root) {
            cwd
        } else {
            root.clone()
        };
        let state = root.join(".justless");
        Ok(Self {
            root,
            cwd,
            state,
            origin,
        })
    }

    /// The same workspace for a command printed for an agent working in `dir`,
    /// such as the directory a hook reports. A relative `dir` starts at `origin`.
    pub fn working_in(&self, dir: &Path) -> Self {
        Self {
            root: self.root.clone(),
            cwd: self.cwd.clone(),
            state: self.state.clone(),
            origin: self.origin.join(dir),
        }
    }

    /// The workspace of the nested checkout at `root`, a directory under this root,
    /// for an agent still working in `origin`.
    pub fn nested(&self, root: PathBuf) -> Self {
        Self {
            cwd: if self.cwd.starts_with(&root) {
                self.cwd.clone()
            } else {
                root.clone()
            },
            state: root.join(".justless"),
            origin: self.origin.clone(),
            root,
        }
    }

    /// How a printed command starts, for an agent working where this one started.
    pub fn invocation(&self) -> Invocation {
        // A directory that cannot be resolved gets `--root`, which works from anywhere.
        let origin = canonicalize_clean(&self.origin).ok();
        let found = origin
            .as_deref()
            .is_some_and(|origin| found_root(origin) == self.root);
        let at_root = origin.as_deref() == Some(self.root.as_path());
        let rooted = || format!("justless --root {}", shell_quote(&self.root));
        let plain = || "justless".to_owned();
        Invocation {
            command: if found { plain() } else { rooted() },
            files: if found && at_root { plain() } else { rooted() },
        }
    }

    /// The start of a printed command that names runs, recall IDs, symbols or
    /// workspace-relative paths. See [`Invocation::command`].
    pub fn justless(&self) -> String {
        self.invocation().command
    }

    pub fn git(&self, args: &[&str]) -> Result<Output> {
        Command::new("git")
            .arg("--literal-pathspecs")
            .args(args)
            .current_dir(&self.root)
            .output()
            .context("run git")
    }

    /// Whether this workspace is a linked Git worktree (`.git` regular file
    /// with a `<gitdir>/commondir` pointing to a shared repository directory).
    pub fn is_linked_worktree(&self) -> bool {
        linked_worktree_common_dir(&self.root).is_some()
    }

    /// Returns `<primary_root>/.justless` when this workspace is a linked Git
    /// worktree, the primary checkout has an existing `.justless` directory
    /// distinct from `self.state`, and `share_worktree_index` is enabled.
    pub fn shared_worktree_state_dir(&self) -> Option<PathBuf> {
        let common_dir = linked_worktree_common_dir(&self.root)?;
        if common_dir.file_name() != Some(std::ffi::OsStr::new(".git")) {
            return None;
        }
        let primary_root = common_dir.parent()?;
        let self_root = canonicalize_clean(&self.root).unwrap_or_else(|_| self.root.clone());
        if primary_root == self_root {
            return None;
        }
        let shared_state = primary_root.join(".justless");
        if shared_state == self.state
            || !fs::symlink_metadata(&shared_state).is_ok_and(|meta| meta.is_dir())
            || canonicalize_clean(&self.state).is_ok_and(|state| state == shared_state)
        {
            return None;
        }
        if !self.settings().ok()?.share_worktree_index {
            return None;
        }
        Some(shared_state)
    }

    /// The `.justless/` folders of the other linked worktrees of this checkout's
    /// repository, found from `<common>/worktrees/*/gitdir` with filesystem reads
    /// alone. Each worktree must point back at its entry, its state must be a
    /// folder rather than a link, and none is this workspace's own state. Sorted
    /// and without duplicates by canonical path.
    pub fn linked_worktree_state_dirs(&self) -> Vec<PathBuf> {
        let Some(common) = git_common_dir(&self.root) else {
            return Vec::new();
        };
        let worktrees = common.join("worktrees");
        if !fs::symlink_metadata(&worktrees).is_ok_and(|meta| meta.is_dir()) {
            return Vec::new();
        }
        let (Ok(worktrees), Ok(entries)) =
            (canonicalize_clean(&worktrees), fs::read_dir(&worktrees))
        else {
            return Vec::new();
        };
        let own = canonicalize_clean(&self.state).unwrap_or_else(|_| self.state.clone());
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|entry| linked_worktree_root(&entry.path(), &common, &worktrees))
            .filter_map(|root| {
                let state = root.join(".justless");
                fs::symlink_metadata(&state)
                    .is_ok_and(|meta| meta.is_dir())
                    .then(|| canonicalize_clean(&state).ok())
                    .flatten()
            })
            .filter(|state| *state != own)
            .collect();
        dirs.sort();
        dirs.dedup();
        dirs
    }

    pub fn source_path(&self, file: &str) -> Result<PathBuf> {
        ensure!(
            !file.is_empty() && !file.contains('\0'),
            "expected a workspace-relative file path"
        );
        let relative = Path::new(file);
        ensure!(
            relative
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
            "expected a workspace-relative file path"
        );
        let mut path = self.root.clone();
        for part in relative.components() {
            path.push(part);
        }
        let canonical = canonicalize_clean(&path).with_context(|| format!("open {file}"))?;
        let regular_no_symlink = fs::symlink_metadata(&path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file());
        ensure!(
            regular_no_symlink
                && (canonical == path || self.respelled(&path, &canonical))
                && canonical.is_file(),
            "expected a workspace file: {file}"
        );
        Ok(canonical)
    }

    /// macOS file systems return the stored Unicode normalization of a name, so
    /// the precomposed name Git prints can canonicalize to decomposed bytes.
    /// Accept that difference when no component is a symlink and only accented
    /// or other non-ASCII characters differ, so ASCII case still has to match.
    fn respelled(&self, path: &Path, canonical: &Path) -> bool {
        // Drop non-ASCII characters and any base letter a combining mark follows.
        let ascii = |path: &Path| {
            let text: Vec<char> = path.to_str()?.chars().collect();
            Some(
                text.iter()
                    .enumerate()
                    .filter(|&(at, c)| {
                        c.is_ascii() && !text.get(at + 1).is_some_and(|&next| combining(next))
                    })
                    .map(|(_, c)| *c)
                    .collect::<String>(),
            )
        };
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        let mut current = self.root.clone();
        canonical.starts_with(&self.root)
            && ascii(path).is_some()
            && ascii(path) == ascii(canonical)
            && relative.components().all(|part| {
                current.push(part);
                fs::symlink_metadata(&current).is_ok_and(|meta| !meta.file_type().is_symlink())
            })
    }

    pub fn relative_file(&self, path: &Path) -> Option<String> {
        #[cfg(windows)]
        let normalized_owned = path
            .to_str()
            .map(normalize_windows_verbatim_str)
            .map(|s| PathBuf::from(s.as_ref()));
        #[cfg(windows)]
        let path = normalized_owned.as_deref().unwrap_or(path);
        let relative = path.strip_prefix(&self.root).ok()?;
        let name = relative.to_str()?;
        self.source_path(name).ok()?;
        #[cfg(windows)]
        let name = name.replace('\\', "/");
        #[cfg(not(windows))]
        let name = name.to_owned();
        Some(name)
    }

    pub fn prepare_state(&self) -> Result<()> {
        private_dir(&self.state)?;
        // A directory whose own .gitignore says `*` is invisible to Git, so archived
        // output never shows up in `git status`, diffs or `git add -A`, including in
        // nested repositories and checkouts that do not ignore `.justless/`.
        let ignore = self.state.join(".gitignore");
        if fs::symlink_metadata(&ignore).is_err() {
            let _ = File::options()
                .write(true)
                .create_new(true)
                .open(&ignore)
                .and_then(|mut file| file.write_all(b"*\n"));
        }
        crate::registry::touch(self);
        Ok(())
    }

    pub fn settings(&self) -> Result<Settings> {
        let user_filters = load_user_filters()?;
        let path = self.root.join(".justless.toml");
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Settings {
                    filters: user_filters,
                    ..Settings::default()
                });
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read .justless.toml metadata ({})", path.display()));
            }
        };
        ensure!(
            !metadata.file_type().is_symlink() && metadata.is_file(),
            ".justless.toml ({}) must be a regular file",
            path.display()
        );
        let text = crate::text::read_regular_text_capped_nofollow(&path, MAX_SETTINGS_BYTES)
            .with_context(|| format!("read .justless.toml ({})", path.display()))?;
        let mut settings = toml_edit::de::from_str::<Settings>(&text)
            .with_context(|| format!("read .justless.toml ({})", path.display()))?;
        for (index, rule) in settings.filters.iter().enumerate() {
            rule.compile().with_context(|| {
                format!("invalid setting filters[{index}] in {}", path.display())
            })?;
        }
        if !user_filters.is_empty() {
            let mut merged = user_filters;
            merged.extend(settings.filters);
            settings.filters = merged;
        }
        ensure!(
            settings.context_budget >= 128,
            "{}: context_budget must be at least 128 (got {})",
            path.display(),
            settings.context_budget
        );
        ensure!(
            settings.context_budget <= MAX_CONTEXT_BUDGET,
            "{}: context_budget must be at most {MAX_CONTEXT_BUDGET} (got {})",
            path.display(),
            settings.context_budget
        );
        ensure!(
            settings.read_outline_lines <= MAX_READ_OUTLINE_LINES,
            "{}: read_outline_lines must be at most {MAX_READ_OUTLINE_LINES} (got {})",
            path.display(),
            settings.read_outline_lines
        );
        ensure!(
            settings.max_output_bytes >= 512,
            "{}: max_output_bytes must be at least 512 (got {})",
            path.display(),
            settings.max_output_bytes
        );
        ensure!(
            settings.max_output_bytes <= MAX_OUTPUT_BYTES,
            "{}: max_output_bytes must be at most {MAX_OUTPUT_BYTES} (got {})",
            path.display(),
            settings.max_output_bytes
        );
        ensure!(
            settings.max_file_bytes > 0,
            "{}: max_file_bytes must be positive (got {})",
            path.display(),
            settings.max_file_bytes
        );
        ensure!(
            settings.max_runs > 0,
            "{}: max_runs must be positive (got {})",
            path.display(),
            settings.max_runs
        );
        ensure!(
            settings.max_archive_bytes > 0,
            "{}: max_archive_bytes must be positive (got {})",
            path.display(),
            settings.max_archive_bytes
        );
        ensure!(
            settings.max_run_bytes > 0,
            "{}: max_run_bytes must be positive (got {})",
            path.display(),
            settings.max_run_bytes
        );
        ensure!(
            settings
                .adaptive_cap_bytes
                .is_none_or(|cap| cap >= settings.max_output_bytes),
            "{}: adaptive_cap_bytes must be at least max_output_bytes ({})",
            path.display(),
            settings.max_output_bytes
        );
        ensure!(
            settings
                .adaptive_cap_bytes
                .is_none_or(|cap| cap <= MAX_ADAPTIVE_CAP_BYTES),
            "{}: adaptive_cap_bytes must be at most {MAX_ADAPTIVE_CAP_BYTES}",
            path.display()
        );
        ensure!(
            settings
                .adaptive_floor_bytes
                .is_none_or(|floor| (512..=settings.max_output_bytes).contains(&floor)),
            "{}: adaptive_floor_bytes must be at least 512 and at most max_output_bytes ({})",
            path.display(),
            settings.max_output_bytes
        );
        for entry in &settings.exclude_commands {
            check_exclusion(entry)
                .with_context(|| format!("invalid setting in {}", path.display()))?;
        }
        for entry in &settings.route_commands {
            check_command_rule("route_commands", entry)
                .with_context(|| format!("invalid setting in {}", path.display()))?;
        }
        Ok(settings)
    }
}

fn combining(c: char) -> bool {
    matches!(
        u32::from(c),
        0x300..=0x36F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
    )
}

pub fn private_dir(path: &Path) -> Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            ensure!(metadata.is_dir(), "{} must be a directory", path.display());
            Ok(())
        }
        Err(error) => Err(error).with_context(|| format!("create {}", path.display())),
    }
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut temporary = NamedTempFile::new_in(path.parent().context("output directory")?)?;
    {
        let mut writer = BufWriter::new(temporary.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    temporary.persist(path)?;
    Ok(())
}

pub fn write_text(path: &Path, value: &str) -> Result<()> {
    let mut temporary = NamedTempFile::new_in(path.parent().context("output directory")?)?;
    if let Ok(metadata) = fs::symlink_metadata(path)
        && !metadata.file_type().is_symlink()
    {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())?;
    }
    temporary.write_all(value.as_bytes())?;
    temporary.persist(path)?;
    Ok(())
}

pub fn lock_state(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let started = std::time::Instant::now();
    let timeout = std::env::var("JUSTLESS_LOCK_TIMEOUT")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map_or(std::time::Duration::from_secs(30), |seconds| {
            std::time::Duration::from_secs_f64(seconds)
        });
    let mut announced = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("lock {}", path.display()));
            }
            Err(fs::TryLockError::WouldBlock) => {}
        }
        let waited = started.elapsed();
        ensure!(
            waited < timeout,
            "timed out after {:.0?} waiting for {} (held by another justless process)",
            waited,
            path.display()
        );
        if !announced && waited >= std::time::Duration::from_secs(1) {
            eprintln!(
                "justless: waiting for {} (held by another justless process)",
                path.display()
            );
            announced = true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_arguments_never_read_as_options() {
        assert_eq!(shell_path("-release.md"), "./-release.md");
        assert_eq!(shell_path("docs/-v.md"), "docs/-v.md");
        assert_eq!(shell_path("my notes.md"), "'my notes.md'");
        assert_eq!(shell_path("-a b.md"), "'./-a b.md'");
        assert_eq!(shell_text("-release.md"), "-- -release.md");
        assert_eq!(shell_text("src/a.rs"), "src/a.rs");
    }

    fn workspace(root: &Path, origin: &Path) -> Workspace {
        Workspace {
            root: root.to_path_buf(),
            cwd: root.to_path_buf(),
            state: root.join(".justless"),
            origin: origin.to_path_buf(),
        }
    }

    fn rooted(root: &Path) -> String {
        format!("justless --root {}", shell_quote(root))
    }

    #[test]
    fn printed_commands_name_the_root_only_where_a_plain_one_would_miss_it() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        for sub in [
            ".git",
            "billing",
            "docs",
            "vendor/lib/src",
            "vendor/lib/.git",
        ] {
            fs::create_dir_all(top.join(sub)).unwrap();
        }
        let plain = || "justless".to_owned();

        // Started at the root: nothing to add.
        let at_root = workspace(&top, &top).invocation();
        assert_eq!(at_root.command, plain());
        assert_eq!(at_root.files, plain());
        // A subdirectory finds the same root, but bare paths for `read`, `expand`
        // and `edit` would start there.
        let below = workspace(&top, &top.join("docs")).invocation();
        assert_eq!(below.command, plain());
        assert_eq!(below.files, rooted(&top));
        // `--root billing` from the top, or from inside billing, which has no marker.
        let billing = top.join("billing");
        for origin in [&top, &billing] {
            let scoped = workspace(&billing, origin).invocation();
            assert_eq!(scoped.command, rooted(&billing), "{}", origin.display());
            assert_eq!(scoped.files, rooted(&billing), "{}", origin.display());
        }
        // A hook-routed run inside a nested repository records in the outer one.
        let nested = workspace(&top, &top.join("vendor/lib/src")).invocation();
        assert_eq!(nested.command, rooted(&top));
        assert_eq!(nested.files, rooted(&top));
        // A directory that no longer exists cannot be checked, so the root is named.
        let gone = workspace(&top, &top.join("removed")).invocation();
        assert_eq!(gone.command, rooted(&top));
        // A hook's reported directory replaces where the hook itself started.
        let hook = workspace(&top, &top).working_in(Path::new("vendor/lib"));
        assert_eq!(hook.justless(), rooted(&top));
    }

    #[test]
    fn a_printed_root_is_quoted_for_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let spaced = top.join("my project");
        fs::create_dir(&spaced).unwrap();
        let command = workspace(&spaced, &top).justless();
        assert_eq!(
            shlex::split(&command).unwrap(),
            ["justless", "--root", spaced.to_str().unwrap()]
        );
    }

    #[test]
    fn linked_worktree_resolves_common_dir_and_shared_state_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let primary = base.join("primary");
        let wt_gitdir = primary.join(".git/worktrees/agent-1");
        let worktree = base.join("agent-1");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(primary.join(".justless")).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt_gitdir.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: ../primary/.git/worktrees/agent-1\r\n",
        )
        .unwrap();

        let ws = workspace(&worktree, &worktree);
        assert_eq!(git_common_dir(&worktree), Some(primary.join(".git")));
        assert!(ws.is_linked_worktree());
        assert_eq!(
            ws.shared_worktree_state_dir(),
            Some(primary.join(".justless"))
        );

        // Opting out in `.justless.toml` disables shared state while keeping
        // linked-worktree detection accurate.
        fs::write(
            worktree.join(".justless.toml"),
            "share_worktree_index = false\n",
        )
        .unwrap();
        assert!(ws.is_linked_worktree());
        assert_eq!(ws.shared_worktree_state_dir(), None);

        // Re-enabling works, and missing primary `.justless` returns None.
        fs::remove_file(worktree.join(".justless.toml")).unwrap();
        fs::remove_dir_all(primary.join(".justless")).unwrap();
        assert_eq!(ws.shared_worktree_state_dir(), None);
    }

    #[test]
    fn non_worktree_and_malformed_git_files_return_none_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();

        // Normal repository with `.git/` directory.
        let normal = base.join("normal");
        fs::create_dir_all(normal.join(".git")).unwrap();
        fs::create_dir_all(normal.join(".justless")).unwrap();
        let normal_ws = workspace(&normal, &normal);
        assert_eq!(git_common_dir(&normal), Some(normal.join(".git")));
        assert!(!normal_ws.is_linked_worktree());
        assert_eq!(normal_ws.shared_worktree_state_dir(), None);

        // Submodule-like `.git` file without `commondir`.
        let submodule = base.join("submodule");
        let module_git = base.join("parent/.git/modules/sub");
        fs::create_dir_all(&submodule).unwrap();
        fs::create_dir_all(&module_git).unwrap();
        fs::write(
            submodule.join(".git"),
            format!("gitdir: {}\n", module_git.display()),
        )
        .unwrap();
        let sub_ws = workspace(&submodule, &submodule);
        assert_eq!(git_common_dir(&submodule), Some(module_git));
        assert!(!sub_ws.is_linked_worktree());
        assert_eq!(sub_ws.shared_worktree_state_dir(), None);

        // Malformed `.git` files and broken pointers never panic.
        for (name, bytes) in [
            ("garbage", b"not a gitdir pointer\n".as_slice()),
            ("empty_target", b"gitdir:   \n".as_slice()),
            ("missing_target", b"gitdir: ./does-not-exist\n".as_slice()),
            ("multiline", b"gitdir: ./a\nextra\n".as_slice()),
            ("invalid_utf8", &[0xff, 0xfe, 0x00, b'\n']),
        ] {
            let root = base.join(name);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join(".git"), bytes).unwrap();
            let ws = workspace(&root, &root);
            assert_eq!(git_common_dir(&root), None, "{name}");
            assert!(!ws.is_linked_worktree(), "{name}");
            assert_eq!(ws.shared_worktree_state_dir(), None, "{name}");
        }

        // Broken `commondir` target returns None cleanly.
        let broken_common = base.join("broken-common");
        let broken_gitdir = base.join("broken-gitdir");
        fs::create_dir_all(&broken_common).unwrap();
        fs::create_dir_all(&broken_gitdir).unwrap();
        fs::write(broken_gitdir.join("commondir"), "../../nowhere\n").unwrap();
        fs::write(
            broken_common.join(".git"),
            format!("gitdir: {}\n", broken_gitdir.display()),
        )
        .unwrap();
        let broken_ws = workspace(&broken_common, &broken_common);
        assert_eq!(git_common_dir(&broken_common), None);
        assert!(!broken_ws.is_linked_worktree());
        assert_eq!(broken_ws.shared_worktree_state_dir(), None);

        // Plain directory without `.git`.
        let plain = base.join("plain");
        fs::create_dir_all(&plain).unwrap();
        let plain_ws = workspace(&plain, &plain);
        assert_eq!(git_common_dir(&plain), None);
        assert!(!plain_ws.is_linked_worktree());
        assert_eq!(plain_ws.shared_worktree_state_dir(), None);
    }

    #[test]
    fn settings_parse_lossless_only_and_share_worktree_index_with_clean_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = workspace(&root, &root);

        // Missing `.justless.toml` uses defaults.
        let defaults = ws.settings().unwrap();
        assert!(!defaults.lossless_only);
        assert!(defaults.share_worktree_index);

        // Older `.justless.toml` without the new keys deserializes cleanly.
        fs::write(
            root.join(".justless.toml"),
            "context_budget = 3000\nredact = false\n",
        )
        .unwrap();
        let legacy = ws.settings().unwrap();
        assert_eq!(legacy.context_budget, 3000);
        assert!(!legacy.redact);
        assert!(!legacy.lossless_only);
        assert!(legacy.share_worktree_index);

        // Explicit flags override defaults.
        fs::write(
            root.join(".justless.toml"),
            "lossless_only = true\nshare_worktree_index = false\n",
        )
        .unwrap();
        let custom = ws.settings().unwrap();
        assert!(custom.lossless_only);
        assert!(!custom.share_worktree_index);
    }

    #[test]
    fn linked_worktree_state_dirs_follow_only_entries_that_point_back() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let primary = base.join("primary");
        let admin = primary.join(".git/worktrees");
        fs::create_dir_all(primary.join(".justless")).unwrap();
        // A worktree as `git worktree add` leaves it, with its own state.
        let add = |name: &str, pointer: &str| {
            let entry = admin.join(name);
            let checkout = base.join(name);
            fs::create_dir_all(&entry).unwrap();
            fs::create_dir_all(&checkout).unwrap();
            fs::write(entry.join("commondir"), "../..\n").unwrap();
            fs::write(entry.join("gitdir"), format!("{pointer}\n")).unwrap();
            fs::write(
                checkout.join(".git"),
                format!("gitdir: {}\n", entry.display()),
            )
            .unwrap();
            fs::create_dir_all(checkout.join(".justless")).unwrap();
            checkout
        };
        let absolute = add(
            "absolute",
            &base.join("absolute/.git").display().to_string(),
        );
        // Git 2.48's `worktree.useRelativePaths` writes the pointer relative.
        let relative = add("relative", "../../../../relative/.git");
        // A worktree whose state is a link to another state.
        #[cfg(unix)]
        {
            let linked = add("linked", &base.join("linked/.git").display().to_string());
            fs::remove_dir(linked.join(".justless")).unwrap();
            std::os::unix::fs::symlink(absolute.join(".justless"), linked.join(".justless"))
                .unwrap();
        }
        // An entry whose checkout was removed, and one whose checkout names
        // another entry.
        let removed = add("removed", &base.join("removed/.git").display().to_string());
        fs::remove_dir_all(&removed).unwrap();
        let liar = admin.join("liar");
        fs::create_dir_all(&liar).unwrap();
        fs::write(liar.join("commondir"), "../..\n").unwrap();
        fs::write(
            liar.join("gitdir"),
            format!("{}\n", absolute.join(".git").display()),
        )
        .unwrap();
        // A link among the entries, and a worktree without state.
        #[cfg(unix)]
        std::os::unix::fs::symlink(admin.join("absolute"), admin.join("alias")).unwrap();
        let stateless = add(
            "stateless",
            &base.join("stateless/.git").display().to_string(),
        );
        fs::remove_dir(stateless.join(".justless")).unwrap();

        let states = |root: &Path| workspace(root, root).linked_worktree_state_dirs();
        let both = vec![absolute.join(".justless"), relative.join(".justless")];
        assert_eq!(states(&primary), both);
        // From a linked worktree: the others, never its own state.
        assert_eq!(states(&absolute), vec![relative.join(".justless")]);
        assert_eq!(states(&stateless), both);
        // No worktrees, or no repository.
        fs::remove_dir_all(&admin).unwrap();
        assert!(states(&primary).is_empty());
        assert!(states(&base).is_empty());
    }

    #[test]
    fn crafted_git_pointers_outside_worktrees_or_without_valid_backpointer_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();

        let victim = base.join("victim");
        let victim_wt = victim.join(".git/worktrees/legit");
        let legit_checkout = base.join("legit-checkout");
        fs::create_dir_all(&victim_wt).unwrap();
        fs::create_dir_all(victim.join(".justless")).unwrap();
        fs::create_dir_all(&legit_checkout).unwrap();
        fs::write(victim_wt.join("commondir"), "../..\n").unwrap();
        fs::write(
            victim_wt.join("gitdir"),
            format!("{}\n", legit_checkout.join(".git").display()),
        )
        .unwrap();
        fs::write(
            legit_checkout.join(".git"),
            format!("gitdir: {}\n", victim_wt.display()),
        )
        .unwrap();

        // 1. Crafted repo pointing to a fake gitdir outside `<common>/worktrees`.
        let evil_outside = base.join("evil-outside");
        let fake_gitdir = evil_outside.join("fake-gitdir");
        fs::create_dir_all(&fake_gitdir).unwrap();
        fs::write(
            fake_gitdir.join("commondir"),
            format!("{}\n", victim.join(".git").display()),
        )
        .unwrap();
        fs::write(
            fake_gitdir.join("gitdir"),
            format!("{}\n", evil_outside.join(".git").display()),
        )
        .unwrap();
        fs::write(evil_outside.join(".git"), "gitdir: ./fake-gitdir\n").unwrap();
        let ws_outside = workspace(&evil_outside, &evil_outside);
        assert!(!ws_outside.is_linked_worktree());
        assert_eq!(ws_outside.shared_worktree_state_dir(), None);

        // 2. Crafted repo pointing at another checkout's real worktree admin dir
        //    whose `gitdir` back-pointer points to `legit-checkout/.git`, not `evil-hijack/.git`.
        let evil_hijack = base.join("evil-hijack");
        fs::create_dir_all(&evil_hijack).unwrap();
        fs::write(
            evil_hijack.join(".git"),
            format!("gitdir: {}\n", victim_wt.display()),
        )
        .unwrap();
        let ws_hijack = workspace(&evil_hijack, &evil_hijack);
        assert!(!ws_hijack.is_linked_worktree());
        assert_eq!(ws_hijack.shared_worktree_state_dir(), None);

        // 3. Worktree admin dir missing `<gitdir>/gitdir` back-pointer is rejected.
        let missing_backptr_wt = victim.join(".git/worktrees/no-backptr");
        let no_backptr_checkout = base.join("no-backptr");
        fs::create_dir_all(&missing_backptr_wt).unwrap();
        fs::create_dir_all(&no_backptr_checkout).unwrap();
        fs::write(missing_backptr_wt.join("commondir"), "../..\n").unwrap();
        fs::write(
            no_backptr_checkout.join(".git"),
            format!("gitdir: {}\n", missing_backptr_wt.display()),
        )
        .unwrap();
        let ws_missing = workspace(&no_backptr_checkout, &no_backptr_checkout);
        assert!(!ws_missing.is_linked_worktree());
        assert_eq!(ws_missing.shared_worktree_state_dir(), None);

        // 4. Relative `<gitdir>/gitdir` back-pointer resolving to `<root>/.git` is accepted.
        let rel_wt = victim.join(".git/worktrees/rel-wt");
        let rel_checkout = base.join("rel-checkout");
        fs::create_dir_all(&rel_wt).unwrap();
        fs::create_dir_all(&rel_checkout).unwrap();
        fs::write(rel_wt.join("commondir"), "../..\n").unwrap();
        fs::write(rel_wt.join("gitdir"), "../../../../rel-checkout/.git\n").unwrap();
        fs::write(
            rel_checkout.join(".git"),
            "gitdir: ../victim/.git/worktrees/rel-wt\n",
        )
        .unwrap();
        let ws_rel = workspace(&rel_checkout, &rel_checkout);
        assert!(ws_rel.is_linked_worktree());
        assert_eq!(
            ws_rel.shared_worktree_state_dir(),
            Some(victim.join(".justless"))
        );

        // 5. Symlinked `<gitdir>/gitdir` is rejected.
        #[cfg(unix)]
        {
            let sym_wt = victim.join(".git/worktrees/sym-wt");
            let sym_checkout = base.join("sym-checkout");
            let sym_target = base.join("sym-target");
            fs::create_dir_all(&sym_wt).unwrap();
            fs::create_dir_all(&sym_checkout).unwrap();
            fs::write(sym_wt.join("commondir"), "../..\n").unwrap();
            fs::write(
                &sym_target,
                format!("{}\n", sym_checkout.join(".git").display()),
            )
            .unwrap();
            std::os::unix::fs::symlink(&sym_target, sym_wt.join("gitdir")).unwrap();
            fs::write(
                sym_checkout.join(".git"),
                format!("gitdir: {}\n", sym_wt.display()),
            )
            .unwrap();
            let ws_sym = workspace(&sym_checkout, &sym_checkout);
            assert!(!ws_sym.is_linked_worktree());
            assert_eq!(ws_sym.shared_worktree_state_dir(), None);
        }
    }

    #[test]
    fn existing_dir_walks_up_past_removed_parts_but_not_past_links_or_dot_dots() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        fs::create_dir_all(base.join("project/src")).unwrap();
        fs::write(base.join("project/file.txt"), "x").unwrap();
        assert_eq!(
            existing_dir(&base.join("project/src")),
            Some(base.join("project/src"))
        );
        // Removed parts, and parts under a file, give the nearest directory above.
        assert_eq!(
            existing_dir(&base.join("project/build/tmp/deeper")),
            Some(base.join("project"))
        );
        assert_eq!(
            existing_dir(&base.join("project/file.txt/sub")),
            Some(base.join("project"))
        );
        // Only absolute paths without `..` are walked.
        assert_eq!(existing_dir(Path::new("project/gone")), None);
        assert_eq!(existing_dir(&base.join("project/gone/../src")), None);
        #[cfg(unix)]
        {
            // A live link resolves as a directory there would; a link whose
            // target is gone stops the walk rather than leaving where it led.
            std::os::unix::fs::symlink(base.join("project"), base.join("link")).unwrap();
            assert_eq!(
                existing_dir(&base.join("link/gone")),
                Some(base.join("project"))
            );
            std::os::unix::fs::symlink(base.join("nowhere"), base.join("project/dangling"))
                .unwrap();
            assert_eq!(existing_dir(&base.join("project/dangling/sub")), None);
        }
    }

    #[test]
    fn settings_validate_custom_filters_at_load_time_and_support_outcome_subtables() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = workspace(&root, &root);

        // Valid exit-code-aware filter with dedupe, head, tail, strip_empty, on_success & on_failure.
        fs::write(
            root.join(".justless.toml"),
            r#"
[[filters]]
command = ["mytool"]
omit = "^TRACE "
dedupe = "normalized"
strip_empty = true
on_empty = "all green"

[filters.on_success]
head = 5
dedupe = true

[filters.on_failure]
tail = 20
dedupe = false
strip_empty = false
on_empty = "failed cleanly"
"#,
        )
        .unwrap();
        let settings = ws.settings().expect("valid exit-code-aware filter");
        assert_eq!(settings.filters.len(), 1);
        let rule = &settings.filters[0];
        assert_eq!(rule.dedupe, Some(DedupeMode::Normalized));
        assert!(rule.strip_empty);
        assert_eq!(rule.on_success.as_ref().unwrap().head, Some(5));
        assert_eq!(
            rule.on_success.as_ref().unwrap().dedupe,
            Some(DedupeMode::Exact)
        );
        assert_eq!(rule.on_failure.as_ref().unwrap().tail, Some(20));
        assert_eq!(
            rule.on_failure.as_ref().unwrap().dedupe,
            Some(DedupeMode::Off)
        );
        assert_eq!(rule.on_failure.as_ref().unwrap().strip_empty, Some(false));

        // Legacy minimal filter stays 100% backwards-compatible.
        fs::write(
            root.join(".justless.toml"),
            "[[filters]]\ncommand = [\"make\"]\nomit = \"^Entering\"\n",
        )
        .unwrap();
        let legacy = ws.settings().expect("legacy filter");
        assert_eq!(legacy.filters.len(), 1);
        assert!(!legacy.filters[0].strip_empty);
        assert_eq!(legacy.filters[0].dedupe, None);
        assert!(legacy.filters[0].on_success.is_none());
        assert!(legacy.filters[0].on_failure.is_none());

        // Broken regexes, empty commands, zero head/tail, and no-action rules fail at settings() load time.
        for (toml, needle) in [
            (
                "[[filters]]\ncommand = [\"mytool\"]\nomit = \"(\"\n",
                "invalid filters.omit regex",
            ),
            (
                "[[filters]]\ncommand = [\"mytool\"]\nomit = \".*\"\n",
                "must not match empty text",
            ),
            (
                "[[filters]]\ncommand = [\"mytool\"]\n[filters.on_failure]\nkeep = \"[\"\n",
                "invalid filters.on_failure.keep regex",
            ),
            (
                "[[filters]]\ncommand = [\"mytool\"]\n[filters.on_success]\nhead = 0\n",
                "head must be positive",
            ),
            (
                "[[filters]]\ncommand = [\"mytool\"]\ntail = 0\n",
                "tail must be positive",
            ),
            (
                "[[filters]]\ncommand = [\"mytool\"]\n",
                "needs at least one action",
            ),
            (
                "[[filters]]\ncommand = [\"mytool\"]\ndedupe = \"bogus\"\n",
                "read .justless.toml",
            ),
        ] {
            fs::write(root.join(".justless.toml"), toml).unwrap();
            let err = ws.settings().err().expect(toml);
            let msg = format!("{err:#}");
            assert!(msg.contains(needle), "expected {needle:?} in {msg:?}");
        }
    }

    #[test]
    fn settings_report_exact_path_bad_key_and_validate_numeric_caps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = workspace(&root, &root);
        let cfg = root.join(".justless.toml");
        let cfg_str = cfg.display().to_string();

        // Unknown key and type error report exact file path and bad key/value.
        for (toml, expected) in [
            ("bogus_setting = 123\n", "bogus_setting"),
            ("context_budget = \"not-a-number\"\n", "context_budget"),
            ("max_output_bytes = -1\n", "max_output_bytes"),
            ("read_outline_lines = \"wide\"\n", "read_outline_lines"),
        ] {
            fs::write(&cfg, toml).unwrap();
            let msg = format!("{:#}", ws.settings().err().expect(toml));
            assert!(msg.contains(&cfg_str), "missing file path in {msg:?}");
            assert!(
                msg.contains("read .justless.toml"),
                "missing header in {msg:?}"
            );
            assert!(msg.contains(expected), "missing {expected:?} in {msg:?}");
        }

        // Numeric cap boundaries (lower and upper).
        for (toml, expected) in [
            (
                "context_budget = 127\n",
                "context_budget must be at least 128",
            ),
            (
                &format!("context_budget = {}\n", MAX_CONTEXT_BUDGET + 1),
                "context_budget must be at most",
            ),
            (
                "max_output_bytes = 511\n",
                "max_output_bytes must be at least 512",
            ),
            (
                &format!("max_output_bytes = {}\n", MAX_OUTPUT_BYTES + 1),
                "max_output_bytes must be at most",
            ),
            (
                &format!("read_outline_lines = {}\n", MAX_READ_OUTLINE_LINES + 1),
                "read_outline_lines must be at most",
            ),
            ("max_file_bytes = 0\n", "max_file_bytes must be positive"),
            ("max_runs = 0\n", "max_runs must be positive"),
            ("max_run_bytes = 0\n", "max_run_bytes must be positive"),
            (
                "max_output_bytes = 4096\nadaptive_cap_bytes = 2048\n",
                "adaptive_cap_bytes must be at least max_output_bytes",
            ),
            (
                &format!("adaptive_cap_bytes = {}\n", MAX_ADAPTIVE_CAP_BYTES + 1),
                "adaptive_cap_bytes must be at most",
            ),
            (
                "max_output_bytes = 4096\nadaptive_floor_bytes = 256\n",
                "adaptive_floor_bytes must be at least 512 and at most max_output_bytes",
            ),
            (
                "max_output_bytes = 4096\nadaptive_floor_bytes = 8192\n",
                "adaptive_floor_bytes must be at least 512 and at most max_output_bytes",
            ),
        ] {
            fs::write(&cfg, toml).unwrap();
            let msg = format!("{:#}", ws.settings().err().expect(toml));
            assert!(msg.contains(&cfg_str), "missing file path in {msg:?}");
            assert!(msg.contains(expected), "missing {expected:?} in {msg:?}");
        }

        // Valid boundary values succeed cleanly.
        fs::write(
            &cfg,
            "context_budget = 128\nmax_output_bytes = 512\nread_outline_lines = 0\nadaptive_floor_bytes = 512\nadaptive_cap_bytes = 512\n",
        )
        .unwrap();
        let ok = ws.settings().expect("valid boundary settings");
        assert_eq!(ok.context_budget, 128);
        assert_eq!(ok.max_output_bytes, 512);
        assert_eq!(ok.read_outline_lines, 0);

        // Symlinked `.justless.toml` is strictly rejected with path context.
        #[cfg(unix)]
        {
            let target = root.join("real.toml");
            fs::write(&target, "context_budget = 2400\n").unwrap();
            fs::remove_file(&cfg).unwrap();
            std::os::unix::fs::symlink(&target, &cfg).unwrap();
            let msg = format!("{:#}", ws.settings().err().unwrap());
            assert!(msg.contains(&cfg_str), "{msg:?}");
            assert!(msg.contains("must be a regular file"), "{msg:?}");
        }
    }

    #[test]
    fn source_path_rejects_traversal_empty_nul_directories_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("repo");
        let outside = base.join("outside.txt");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        fs::write(&outside, "secret").unwrap();
        let ws = workspace(&root, &root);

        assert_eq!(
            ws.source_path("src/lib.rs").unwrap(),
            root.join("src/lib.rs")
        );

        for bad in [
            "",
            ".",
            "src",
            "./src/lib.rs",
            "../outside.txt",
            "src/../../outside.txt",
            "/etc/passwd",
            "src/lib.rs\0extra",
        ] {
            assert!(
                ws.source_path(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("escape.txt")).unwrap();
            std::os::unix::fs::symlink(root.join("src/lib.rs"), root.join("alias.rs")).unwrap();
            std::os::unix::fs::symlink(&base, root.join("parent_link")).unwrap();
            std::os::unix::fs::symlink(root.join("src"), root.join("inner_dir_link")).unwrap();
            for bad in [
                "escape.txt",
                "alias.rs",
                "parent_link/outside.txt",
                "inner_dir_link/lib.rs",
            ] {
                assert!(
                    ws.source_path(bad).is_err(),
                    "expected symlink rejection for {bad:?}"
                );
                assert_eq!(
                    ws.relative_file(&root.join(bad)),
                    None,
                    "relative_file must reject symlink path {bad:?}"
                );
            }
        }
    }

    #[test]
    fn windows_verbatim_and_unc_paths_normalize_cleanly_while_preserving_special_namespaces() {
        // Standard local drive verbatim paths strip `\\?\`.
        assert_eq!(
            normalize_windows_verbatim_str(r"\\?\C:\Users\dev\repo"),
            r"C:\Users\dev\repo"
        );
        assert_eq!(
            normalize_windows_verbatim_str(r"\\?\d:\work\proj\src\lib.rs"),
            r"d:\work\proj\src\lib.rs"
        );
        // Verbatim UNC paths normalize to standard `\\server\share\...` form.
        assert_eq!(
            normalize_windows_verbatim_str(r"\\?\UNC\fileserver\code\repo"),
            r"\\fileserver\code\repo"
        );
        assert_eq!(
            normalize_windows_verbatim_str(r"\\?\unc\corp-nas\share\sub\file.rs"),
            r"\\corp-nas\share\sub\file.rs"
        );
        // Plain Unix and ordinary Windows paths pass through untouched without allocating.
        for plain in [
            "/Users/dev/repo",
            "src/lib.rs",
            r"C:\Users\dev\repo",
            r"\\fileserver\code\repo",
        ] {
            assert!(matches!(
                normalize_windows_verbatim_str(plain),
                Cow::Borrowed(s) if s == plain
            ));
        }
        // Device namespaces, malformed UNC, parent traversal, trailing dot/space,
        // reserved DOS device names, and legacy-MAX_PATH long paths stay verbatim.
        let long_drive = format!(r"\\?\C:\{}", "segment\\".repeat(34));
        for keep in [
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\repo",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\repo",
            r"\\?\PhysicalDrive0",
            r"\\?\UNC\",
            r"\\?\UNC\serveronly",
            r"\\?\UNC\server\share\..\escape",
            r"\\?\C:\Users\dev\..\other",
            r"\\?\C:\Users\dev\trailingdot.",
            r"\\?\C:\Users\dev\trailingspace ",
            r"\\?\C:\Users\dev\CON\file.rs",
            r"\\?\C:\Users\dev\nul.txt",
            r"\\?\C:\Users\dev\COM1",
            long_drive.as_str(),
        ] {
            assert_eq!(
                normalize_windows_verbatim_str(keep).as_ref(),
                keep,
                "must preserve verbatim prefix for {keep:?}"
            );
        }
        // Multibyte UTF-8 components and verbatim paths never panic on byte-boundary checks.
        assert!(!is_windows_reserved_name("🦀"));
        assert!(!is_windows_reserved_name("éé"));
        assert_eq!(normalize_windows_verbatim_str(r"\\?\🦀"), r"\\?\🦀");
        assert_eq!(
            normalize_windows_verbatim_str(r"\\?\éé\file.rs"),
            r"\\?\éé\file.rs"
        );
        assert_eq!(
            normalize_windows_verbatim_str(r"\\?\C:\🦀\file.rs"),
            r"C:\🦀\file.rs"
        );
        assert_eq!(
            normalize_windows_verbatim_str(r"\\?\UNC\server\🦀\file.rs"),
            r"\\server\🦀\file.rs"
        );
    }

    #[test]
    fn settings_reject_zero_max_archive_bytes_with_exact_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = workspace(&root, &root);
        let cfg = root.join(".justless.toml");
        fs::write(&cfg, "max_archive_bytes = 0\n").unwrap();
        let msg = format!("{:#}", ws.settings().err().expect("zero max_archive_bytes"));
        assert!(msg.contains(&cfg.display().to_string()), "{msg}");
        assert!(msg.contains("max_archive_bytes must be positive"), "{msg}");
    }
}
