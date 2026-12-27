//! Compact, lossless-link views for display-oriented Git commands:
//! `git log`, `git reflog`, `git status`, `git branch`, `git tag`,
//! `git stash list`, `git blame`, `git worktree list`, and `git submodule status`.
//!
//! - `git log` in default multi-line format compacts commits into dense single
//!   lines (`<short-hash> YYYY-MM-DD Author: subject [stdout:A-B]`), keeping
//!   branch/tag decorations and `Merge:` notes verbatim while folding bodies and
//!   older commits behind exact `[stdout:A-B]` links. `--oneline`, `--reverse`,
//!   `--stat`, custom one-line formats and `git reflog` keep their newest entries
//!   and count the rest.
//! - `git status` strips Git's `(use "git ...")` usage hints, keeps branch and
//!   operation headers plus exact per-state counts, surfaces 100% of conflicted
//!   paths (with conflict kinds), renames (`old -> new`), and small sections
//!   verbatim, and groups dense directories cleanly with `[stdout:A-B]` links.
//! - `git branch` prioritizes the current (`*`) branch, linked worktrees (`+`),
//!   and `[gone]` / `[ahead N]` / `[behind N]` tracking branches first, then
//!   folds large pools of plain local branches and groups repetitive remote
//!   prefixes (`remotes/origin/ (N branches)`) with exact `[stdout:A-B]` links.
//! - `git tag` and `git stash list` keep the most relevant entries and fold the
//!   rest behind exact counts and `[stdout:A-B]` links.
//!
//! Every view reads stdout as the preview scan passes it (after redaction),
//! declines unrecognized or machine-formatted output (`--porcelain`, `-z`, `-p`,
//! `--graph`, `--format` on branch/tag/stash), and replaces the output only when
//! strictly smaller and within `budget`.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::Path;

use crate::listing::Listing;
use justless_core::text::plural;
use justless_core::view_util::{stdout_tag as line_range_tag, strip_ansi_cow};

/// A Git command view, fed one stdout line at a time.
pub enum View {
    Log(Box<Log>),
    Status(Box<Status>),
    Branch(Box<Branch>),
    Tag(Box<Tag>),
    Stash(Box<Stash>),
    Blame(Box<Blame>),
    Worktree(Box<Worktree>),
    Submodule(Box<Submodule>),
}

impl View {
    /// The view for `words`, when they run a display-oriented Git command this
    /// module understands.
    pub fn select(words: &[&str], budget: usize) -> Option<Self> {
        let owned = justless_shell::wrappers::effective(words);
        let words: Vec<&str> = match &owned {
            Some(words) => words.iter().map(String::as_str).collect(),
            None => words.to_vec(),
        };
        let (subcommand, args) = subcommand(justless_shell::filters::unwrap_tool(&words))?;
        match subcommand {
            "log" => Log::new(args, budget).map(Box::new).map(Self::Log),
            "reflog" => Log::reflog(args, budget).map(Box::new).map(Self::Log),
            "status" => status_display(args).then(|| Self::Status(Box::new(Status::new()))),
            "branch" => Branch::new(args).map(Box::new).map(Self::Branch),
            "tag" => Tag::new(args).map(Box::new).map(Self::Tag),
            "stash" => Stash::new(args, budget).map(Box::new).map(Self::Stash),
            "blame" => Blame::new(args).map(Box::new).map(Self::Blame),
            "worktree" => Worktree::new(args).map(Box::new).map(Self::Worktree),
            "submodule" => Submodule::new(args).map(Box::new).map(Self::Submodule),
            _ => None,
        }
    }

    pub fn observe(&mut self, text: &str, n: usize) {
        let clean = strip_ansi_cow(text);
        let text = clean.as_ref();
        match self {
            Self::Log(log) => log.observe(text, n),
            Self::Status(status) => status.observe(text, n),
            Self::Branch(branch) => branch.observe(text, n),
            Self::Tag(tag) => tag.observe(text, n),
            Self::Stash(stash) => stash.observe(text, n),
            Self::Blame(blame) => blame.observe(text, n),
            Self::Worktree(worktree) => worktree.observe(text, n),
            Self::Submodule(submodule) => submodule.observe(text, n),
        }
    }

    /// The report within `budget` bytes, or `None` when the output does not
    /// benefit from compaction or was not recognized.
    pub fn finish(self, budget: usize) -> Option<String> {
        match self {
            Self::Log(log) => (*log).finish(budget),
            Self::Status(status) => (*status).finish(budget),
            Self::Branch(branch) => (*branch).finish(budget),
            Self::Tag(tag) => (*tag).finish(budget),
            Self::Stash(stash) => (*stash).finish(budget),
            Self::Blame(blame) => (*blame).finish(budget),
            Self::Worktree(worktree) => (*worktree).finish(budget),
            Self::Submodule(submodule) => (*submodule).finish(budget),
        }
    }
}

/// Git's subcommand and its arguments, after the global options that change only
/// where or how Git runs.
fn subcommand<'a>(words: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    let (program, mut rest) = words.split_first()?;
    if Path::new(program).file_name().and_then(|n| n.to_str()) != Some("git") {
        return None;
    }
    while let Some((first, tail)) = rest.split_first() {
        match *first {
            "--no-pager"
            | "-P"
            | "--paginate"
            | "--no-optional-locks"
            | "--no-replace-objects"
            | "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs" => rest = tail,
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" if !tail.is_empty() => {
                rest = &tail[1..];
            }
            word if ["--git-dir=", "--work-tree=", "--namespace="]
                .iter()
                .any(|prefix| word.starts_with(prefix)) =>
            {
                rest = tail
            }
            word if word.starts_with('-') => return None,
            word => return Some((word, tail)),
        }
    }
    None
}

// ---------------------------------------------------------------------------
// git log / git reflog
// ---------------------------------------------------------------------------

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_commit_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("commit ") else {
        return false;
    };
    let hex = rest.split(' ').next().unwrap_or("");
    (7..=64).contains(&hex.len()) && is_lower_hex(hex)
}

fn starts_with_hex_id(line: &str, min_len: usize) -> bool {
    let hex = line.split(' ').next().unwrap_or("");
    (min_len..=64).contains(&hex.len()) && is_lower_hex(hex)
}

fn is_graph_connector_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed.bytes().any(|b| matches!(b, b'|' | b'/' | b'\\'))
        && trimmed
            .bytes()
            .all(|b| matches!(b, b'|' | b'/' | b'\\' | b'_' | b'-' | b' ' | b'*'))
}

/// How a log's commits are separated.
#[derive(Clone, Copy, PartialEq)]
enum Shape {
    /// Each commit starts at a `commit SHA` line, as the default format prints.
    Headers,
    /// Each line is a commit that starts with its id, as `--oneline` prints.
    Ids,
    /// Each line is a commit, as a one-line `--format` template prints.
    Lines,
}

/// One kept commit (either verbatim or compacted to one line) along with the
/// exact 1-based line span it covers in raw stdout.
struct KeptCommit {
    text: String,
    first_line: usize,
    raw_end_line: usize,
}

/// Incremental parser for a single multi-line `git log` commit header + body.
struct ParsedCommit {
    store: bool,
    hash: String,
    decorations: String,
    merge: Option<String>,
    author: Option<String>,
    has_author: bool,
    committer: Option<String>,
    date: Option<String>,
    subject: Option<String>,
    in_body: bool,
    valid: bool,
    first_line: usize,
    body_end_line: usize,
    raw_end_line: usize,
}

impl ParsedCommit {
    fn start(line: &str, n: usize, store: bool) -> Self {
        let rest = line.strip_prefix("commit ").unwrap_or("");
        let (hash, tail) = rest.split_once(' ').unwrap_or((rest, ""));
        let short_hash = &hash[..hash.len().min(7)];
        let (hash, decorations) = if store {
            (short_hash.to_owned(), tail.trim().to_owned())
        } else {
            (String::new(), String::new())
        };
        Self {
            store,
            hash,
            decorations,
            merge: None,
            author: None,
            has_author: false,
            committer: None,
            date: None,
            subject: None,
            in_body: false,
            valid: !short_hash.is_empty(),
            first_line: n,
            body_end_line: n,
            raw_end_line: n,
        }
    }

    fn observe_line(&mut self, line: &str, n: usize) {
        self.raw_end_line = n;
        if self.store && !line.trim().is_empty() {
            self.body_end_line = n;
        }
        if !self.valid {
            return;
        }
        if !self.in_body {
            if line.is_empty() {
                self.in_body = true;
                return;
            }
            if let Some(val) = line.strip_prefix("Merge:") {
                if self.store {
                    self.merge = Some(val.trim().to_owned());
                }
            } else if let Some(val) = line.strip_prefix("Author:") {
                self.has_author = true;
                if self.store {
                    self.author = Some(compact_author(val.trim()).to_owned());
                }
            } else if let Some(val) = line.strip_prefix("Commit:") {
                if self.store {
                    self.committer = Some(compact_author(val.trim()).to_owned());
                }
            } else if let Some(val) = line
                .strip_prefix("Date:")
                .or_else(|| line.strip_prefix("AuthorDate:"))
            {
                if self.store && self.date.is_none() {
                    self.date = Some(compact_date(val.trim()));
                }
            } else if line.starts_with("CommitDate:")
                || line.starts_with("Reflog:")
                || line.starts_with("Reflog message:")
                || line.starts_with("Encoding:")
            {
                // Standard metadata headers in `--pretty=fuller` or reflog-style logs.
            } else {
                // Unexpected header (e.g. GPG signature or `--pretty=raw` tree/parent).
                self.valid = false;
            }
            return;
        }
        if line.is_empty() {
            return;
        }
        if let Some(msg) = line
            .strip_prefix("    ")
            .or_else(|| line.strip_prefix('\t'))
        {
            if self.store && self.subject.is_none() {
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    self.subject = Some(trimmed.to_owned());
                }
            }
        } else {
            // Non-indented line after the message (e.g. diff, stat, or notes
            // injected by git config) cannot be folded without losing data.
            self.valid = false;
        }
    }

    fn format_compact(&self) -> Option<String> {
        if !self.valid {
            return None;
        }
        let author = self.author.as_deref()?;
        let mut out = String::with_capacity(
            self.hash.len()
                + self.decorations.len()
                + author.len()
                + self.subject.as_deref().map_or(0, str::len)
                + 48,
        );
        out.push_str(&self.hash);
        if !self.decorations.is_empty() {
            out.push(' ');
            out.push_str(&self.decorations);
        }
        if let Some(date) = &self.date {
            out.push(' ');
            out.push_str(date);
        }
        out.push(' ');
        out.push_str(author);
        if let Some(committer) = &self.committer
            && committer != author
        {
            let _ = write!(out, " (committer: {committer})");
        }
        if let Some(subject) = &self.subject {
            out.push_str(": ");
            out.push_str(subject);
        }
        if let Some(merge) = &self.merge {
            let _ = write!(out, " (Merge: {merge})");
        }
        let _ = writeln!(
            out,
            " {}",
            line_range_tag(self.first_line, self.body_end_line)
        );
        Some(out)
    }
}

fn compact_author(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some((name, _email)) = trimmed.rsplit_once(" <")
        && trimmed.ends_with('>')
    {
        let name = name.trim();
        if !name.is_empty() {
            return name;
        }
    }
    trimmed.trim_matches(['<', '>']).trim()
}

fn month_number(name: &str) -> Option<u8> {
    match name {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn is_digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

/// Normalize Git's default / ISO / RFC date strings to `YYYY-MM-DD`, preserving
/// relative or custom date strings verbatim.
fn compact_date(raw: &str) -> String {
    let s = raw.trim();
    let bytes = s.as_bytes();
    // ISO / short: `2026-11-25...`
    if bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return s[..10].to_owned();
    }
    let mut parts = s.split_whitespace();
    if let (Some(_), Some(p1), Some(p2), Some(p3), Some(p4)) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        // Default / local ctime: `Wed Nov 25 14:52:23 2026 +0000`
        if let Some(month) = month_number(p1)
            && let Ok(day) = p2.parse::<u8>()
            && (1..=31).contains(&day)
            && p3.contains(':')
            && is_digits(p4, 4)
        {
            return format!("{p4}-{month:02}-{day:02}");
        }
        // RFC 2822: `Wed, 25 Nov 2026 14:52:23 +0000`
        if let Ok(day) = p1.parse::<u8>()
            && (1..=31).contains(&day)
            && let Some(month) = month_number(p2)
            && is_digits(p3, 4)
            && p4.contains(':')
        {
            return format!("{p3}-{month:02}-{day:02}");
        }
    }
    s.to_owned()
}

/// A log's newest commits within the budget, and the count of the rest.
pub struct Log {
    /// `--reverse`: the newest commits come last.
    reverse: bool,
    shape: Shape,
    /// Whether multi-line `Shape::Headers` commits should be compacted to 1-line
    /// entries when valid.
    compact_headers: bool,
    /// Remains true only while every observed commit parses cleanly as a
    /// standard multi-line commit without config-injected stats/diffs/sigs.
    can_compact: bool,
    budget: usize,
    bytes: usize,
    lines: usize,
    commits: usize,
    /// A line did not start a commit where one had to.
    unknown: bool,
    /// Current raw commit being accumulated for verbatim mode or fallback.
    current_raw: Option<(String, usize, usize)>,
    /// Current structured commit being parsed for compact multi-line mode.
    current_parsed: Option<ParsedCommit>,
    /// Verbatim commits kept in order (fallback when `!compact_headers` or `!can_compact`).
    kept_raw: VecDeque<KeptCommit>,
    kept_raw_bytes: usize,
    raw_full: bool,
    /// Compact 1-line commits kept in order when `compact_headers && can_compact`.
    kept_compact: VecDeque<KeptCommit>,
    kept_compact_bytes: usize,
    compact_full: bool,
}

impl Log {
    fn new(args: &[&str], budget: usize) -> Option<Self> {
        // `-p` and the other patch options have the patch summary.
        let patch = |arg: &str| {
            matches!(
                arg,
                "-p" | "-u"
                    | "--patch"
                    | "--patch-with-stat"
                    | "--patch-with-raw"
                    | "-W"
                    | "--function-context"
                    | "-m"
                    | "-c"
                    | "--cc"
                    | "--dd"
                    | "--remerge-diff"
                    | "--binary"
            ) || [
                "-U",
                "--unified",
                "--diff-merges",
                "-L",
                "--output",
                "--word-diff",
                "--color-words",
            ]
            .iter()
            .any(|prefix| arg.starts_with(prefix))
        };
        // Options that print more lines for each commit, which only commit headers
        // can then separate (and which must not be collapsed into 1-line summaries).
        let extra = |arg: &str| {
            [
                "--stat",
                "--numstat",
                "--shortstat",
                "--name-only",
                "--name-status",
                "--raw",
                "--summary",
                "--dirstat",
                "--compact-summary",
                "--notes",
                "--show-notes",
                "--show-signature",
                "--show-linear-break",
                "--check",
            ]
            .iter()
            .any(|option| arg.starts_with(option))
        };
        let mut shape = Some(Shape::Headers);
        let mut compactable_pretty = true;
        let mut reverse = false;
        let mut more = false;
        for &arg in args.iter().take_while(|arg| **arg != "--") {
            if patch(arg) || matches!(arg, "--graph" | "-z" | "--left-right" | "--boundary") {
                return None;
            }
            if arg == "--reverse" {
                reverse = true;
            } else if arg == "--oneline" {
                shape = Some(Shape::Ids);
                compactable_pretty = false;
            } else if arg == "--pretty" {
                shape = Some(Shape::Headers);
                compactable_pretty = true;
            } else if let Some(format) = arg
                .strip_prefix("--pretty=")
                .or_else(|| arg.strip_prefix("--format="))
            {
                shape = pretty(format);
                compactable_pretty = matches!(format, "" | "short" | "medium" | "full" | "fuller");
            } else if extra(arg) {
                more = true;
            }
        }
        let shape = shape?;
        // A line per commit holds no room for the lines these options add.
        if shape != Shape::Headers && more {
            return None;
        }
        let compact_headers = shape == Shape::Headers && compactable_pretty && !more;
        Some(Self::with_shape(reverse, shape, compact_headers, budget))
    }

    fn with_shape(reverse: bool, shape: Shape, compact_headers: bool, budget: usize) -> Self {
        Self {
            reverse,
            shape,
            compact_headers,
            can_compact: compact_headers,
            budget,
            bytes: 0,
            lines: 0,
            commits: 0,
            unknown: false,
            current_raw: None,
            current_parsed: None,
            kept_raw: VecDeque::new(),
            kept_raw_bytes: 0,
            raw_full: false,
            kept_compact: VecDeque::new(),
            kept_compact_bytes: 0,
            compact_full: false,
        }
    }

    fn reflog(args: &[&str], budget: usize) -> Option<Self> {
        let mut iter = args.iter().copied().take_while(|arg| *arg != "--");
        if let Some(first) = iter.next() {
            if matches!(first, "expire" | "delete" | "drop" | "exists" | "write") {
                return None;
            }
            // Reject custom formats, patches, graphs, and NUL-delimited reflog output.
            for arg in std::iter::once(first).chain(iter) {
                if arg == "show" || arg == "--oneline" || arg == "--date=relative" {
                    continue;
                }
                if arg.starts_with("--pretty")
                    || arg.starts_with("--format")
                    || matches!(arg, "-p" | "-u" | "--patch" | "--graph" | "-z" | "--stat")
                {
                    return None;
                }
            }
        }
        Some(Self::with_shape(false, Shape::Ids, false, budget))
    }

    fn observe(&mut self, text: &str, n: usize) {
        self.bytes += text.len();
        self.lines = n;
        if self.unknown {
            return;
        }
        let line = text.trim_end_matches(['\n', '\r']);
        if self.shape == Shape::Lines && is_graph_connector_line(line) {
            self.unknown = true;
            return;
        }
        let starts = match self.shape {
            Shape::Headers => is_commit_header(line),
            Shape::Ids => starts_with_hex_id(line, 4),
            Shape::Lines => true,
        };
        // A header format's first line, and every line of `--oneline`, starts
        // a commit. Other lines, such as a patch or a signature check that
        // the configuration adds, are no commit to count.
        if !starts && (n == 1 || self.shape == Shape::Ids) {
            self.unknown = true;
            return;
        }
        if starts {
            self.close();
            self.commits += 1;
            if !self.raw_full || self.reverse {
                self.current_raw = Some((String::new(), n, n));
            }
            if self.can_compact {
                let store = !self.compact_full || self.reverse;
                self.current_parsed = Some(ParsedCommit::start(line, n, store));
            }
        } else if let Some(parsed) = self.current_parsed.as_mut() {
            parsed.observe_line(line, n);
            if !parsed.valid {
                self.can_compact = false;
                self.kept_compact.clear();
                self.kept_compact_bytes = 0;
            }
        }
        if let Some((current, _, end)) = self.current_raw.as_mut() {
            *end = n;
            if (!self.raw_full || self.reverse) && current.len() <= self.budget {
                current.push_str(text);
            }
        }
    }

    /// Keep the commit just read, if it fits.
    fn close(&mut self) {
        if let Some((text, first_line, raw_end_line)) = self.current_raw.take() {
            push_kept(
                &mut self.kept_raw,
                &mut self.kept_raw_bytes,
                &mut self.raw_full,
                KeptCommit {
                    text,
                    first_line,
                    raw_end_line,
                },
                self.budget,
                self.reverse,
            );
        }
        if let Some(parsed) = self.current_parsed.take()
            && self.can_compact
        {
            if !parsed.store {
                if !parsed.valid || !parsed.has_author {
                    self.can_compact = false;
                    self.kept_compact.clear();
                    self.kept_compact_bytes = 0;
                }
                return;
            }
            if let Some(line) = parsed.format_compact() {
                let want = !self.compact_full || self.reverse;
                if want {
                    push_kept(
                        &mut self.kept_compact,
                        &mut self.kept_compact_bytes,
                        &mut self.compact_full,
                        KeptCommit {
                            text: line,
                            first_line: parsed.first_line,
                            raw_end_line: parsed.raw_end_line,
                        },
                        self.budget,
                        self.reverse,
                    );
                }
            } else {
                self.can_compact = false;
                self.kept_compact.clear();
                self.kept_compact_bytes = 0;
            }
        }
    }

    fn finish(mut self, budget: usize) -> Option<String> {
        self.close();
        if self.unknown {
            return None;
        }
        if self.compact_headers && self.can_compact && !self.kept_compact.is_empty() {
            let over_budget = self.bytes > budget;
            // Even when a multi-line log fits the budget, compact 3+ verbose commits
            // if doing so cuts at least 25% (and stays strictly smaller).
            let compact_all = self.kept_compact.len() == self.commits
                && self.commits >= 3
                && self.kept_compact_bytes <= budget
                && self.kept_compact_bytes * 4 <= self.bytes * 3;
            if over_budget || compact_all {
                if let Some(view) = finish_kept(
                    self.kept_compact,
                    self.kept_compact_bytes,
                    self.commits,
                    self.lines,
                    self.reverse,
                    budget,
                ) && view.len() < self.bytes
                {
                    return Some(view);
                }
            } else {
                return None;
            }
        }
        if self.bytes <= budget {
            return None;
        }
        finish_kept(
            self.kept_raw,
            self.kept_raw_bytes,
            self.commits,
            self.lines,
            self.reverse,
            budget,
        )
        .filter(|view| view.len() < self.bytes)
    }
}

fn push_kept(
    kept: &mut VecDeque<KeptCommit>,
    kept_bytes: &mut usize,
    full: &mut bool,
    commit: KeptCommit,
    budget: usize,
    reverse: bool,
) {
    if reverse {
        if commit.text.len() > budget {
            // Nothing before a commit too long to show can be kept with the
            // newer ones after it.
            kept.clear();
            *kept_bytes = 0;
            return;
        }
        *kept_bytes += commit.text.len();
        kept.push_back(commit);
        while *kept_bytes > budget {
            let old = kept.pop_front().expect("kept commits");
            *kept_bytes -= old.text.len();
        }
    } else if !*full {
        if *kept_bytes + commit.text.len() <= budget {
            *kept_bytes += commit.text.len();
            kept.push_back(commit);
        } else {
            *full = true;
        }
    }
}

fn finish_kept(
    mut kept: VecDeque<KeptCommit>,
    mut kept_bytes: usize,
    commits: usize,
    lines: usize,
    reverse: bool,
    budget: usize,
) -> Option<String> {
    loop {
        if kept.is_empty() {
            return None;
        }
        let rest = commits - kept.len();
        if rest == 0 {
            if kept_bytes <= budget {
                let mut view = String::with_capacity(kept_bytes);
                for commit in &kept {
                    view.push_str(&commit.text);
                }
                return Some(view);
            }
        } else {
            let range = if reverse {
                (1, kept.front()?.first_line.saturating_sub(1))
            } else {
                (kept.back()?.raw_end_line + 1, lines)
            };
            let count = format!(
                "+{} {}\n",
                plural(rest, "older commit", "older commits"),
                line_range_tag(range.0, range.1)
            );
            let ends_line = kept.back().is_none_or(|c| c.text.ends_with('\n'));
            let gap = usize::from(!reverse && !ends_line);
            if kept_bytes + gap + count.len() <= budget {
                let mut view = String::with_capacity(kept_bytes + gap + count.len());
                if reverse {
                    view.push_str(&count);
                }
                for commit in &kept {
                    view.push_str(&commit.text);
                }
                if !reverse {
                    if gap > 0 {
                        view.push('\n');
                    }
                    view.push_str(&count);
                }
                return Some(view);
            }
        }
        let dropped = if reverse {
            kept.pop_front()
        } else {
            kept.pop_back()
        };
        kept_bytes -= dropped?.text.len();
    }
}

/// How a `--pretty` or `--format` value separates commits, if it is known.
fn pretty(format: &str) -> Option<Shape> {
    match format {
        "" | "short" | "medium" | "full" | "fuller" | "raw" => Some(Shape::Headers),
        "oneline" | "reference" => Some(Shape::Ids),
        "email" | "mboxrd" => None,
        _ => {
            let template = format
                .strip_prefix("format:")
                .or_else(|| format.strip_prefix("tformat:"));
            // A named format from the configuration is unknown here.
            let template = template.or_else(|| format.contains('%').then_some(format))?;
            // Line breaks, bodies, notes, trailers, wrapping and signature checks
            // can print more than one line.
            let multiline = template.contains('\n')
                || ["%n", "%b", "%B", "%N", "%(trailers", "%w(", "%G", "%x0"]
                    .iter()
                    .any(|code| template.contains(code));
            // A JSON template keeps the JSON view.
            let json = template.trim_start().starts_with(['{', '[']);
            (!multiline && !json).then_some(Shape::Lines)
        }
    }
}

// ---------------------------------------------------------------------------
// git status
// ---------------------------------------------------------------------------

/// Whether `git status` runs with `args` in its long or short human format.
fn status_display(args: &[&str]) -> bool {
    for &arg in args.iter().take_while(|arg| **arg != "--") {
        if arg.starts_with("--porcelain")
            || arg.starts_with("--column")
            || matches!(arg, "-z" | "--null" | "-v" | "-vv" | "--verbose")
        {
            return false;
        }
        // Clustered short options such as `-sb` or `-suno`.
        if let Some(cluster) = arg.strip_prefix('-').filter(|rest| !rest.starts_with('-')) {
            for flag in cluster.chars() {
                match flag {
                    'z' | 'v' => return false,
                    // `-u` takes the rest of the cluster as its value.
                    'u' => break,
                    _ => {}
                }
            }
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Conflicted,
    Staged,
    Modified,
    Untracked,
    Ignored,
}

const STATES: [State; 5] = [
    State::Conflicted,
    State::Staged,
    State::Modified,
    State::Untracked,
    State::Ignored,
];

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Conflicted => "conflicted",
            Self::Staged => "staged",
            Self::Modified => "modified",
            Self::Untracked => "untracked",
            Self::Ignored => "ignored",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Lines before the sections, such as the branch and an operation in progress
/// (including multi-step interactive rebase headers), that a status report keeps at most.
const LEAD_LINES: usize = 24;

/// Sections with at most this many entries stay verbatim (with change kinds,
/// rename sources, and submodule notes preserved).
const SMALL_SECTION: usize = 8;

/// A single directory with at least this many entries triggers directory grouping
/// even when the overall status fits inside a generous budget.
const DENSE_DIR_THRESHOLD: usize = 8;

/// One parsed file entry in `git status`.
struct StatusEntry {
    line: usize,
    path: String,
    kind: &'static str,
    from: Option<String>,
    note: Option<String>,
}

/// Compact per-directory statistics tracked directly by `Status` so large
/// monorepo status reports always have exact `[stdout:A-B]` links even under
/// heavy directory folding or overflow.
struct StatusDirStats {
    count: usize,
    first: usize,
    last: usize,
    samples: Vec<String>,
}

/// A status grouped by state and directory, preserving all conflicts, renames,
/// change kinds, and branch headers while stripping usage hints.
pub struct Status {
    /// Short format, known from the first line.
    short: Option<bool>,
    lead: Vec<String>,
    section: Option<State>,
    entries: [Vec<StatusEntry>; 5],
    listings: Vec<Listing>,
    /// Separate path listings excluding renames/copies for `Staged` (0) and
    /// `Modified` (1), so large sections with renames count each entry once.
    non_rename_listings: [Listing; 2],
    counts: [usize; 5],
    dir_stats: [BTreeMap<String, StatusDirStats>; 5],
    hints: usize,
    bytes: usize,
    unknown: bool,
}

fn is_short_status_line(line: &str) -> bool {
    let b = line.as_bytes();
    b.len() >= 4
        && b[2] == b' '
        && matches!(
            b[0],
            b' ' | b'M' | b'T' | b'A' | b'D' | b'R' | b'C' | b'U' | b'?' | b'!'
        )
        && matches!(
            b[1],
            b' ' | b'M' | b'T' | b'A' | b'D' | b'R' | b'C' | b'U' | b'?' | b'!'
        )
        && line[3..].chars().next().is_some_and(|c| !c.is_whitespace())
}

impl Status {
    fn new() -> Self {
        Self {
            short: None,
            lead: Vec::new(),
            section: None,
            entries: Default::default(),
            // Tracked paths under build or dependency directories are changes like
            // any other; untracked and ignored ones collapse as in a listing.
            listings: STATES
                .iter()
                .map(|state| Listing::of_paths(!matches!(state, State::Untracked | State::Ignored)))
                .collect(),
            non_rename_listings: [Listing::of_paths(true), Listing::of_paths(true)],
            counts: [0; 5],
            dir_stats: Default::default(),
            hints: 0,
            bytes: 0,
            unknown: false,
        }
    }

    fn observe(&mut self, text: &str, n: usize) {
        self.bytes += text.len();
        if self.unknown {
            return;
        }
        let line = text.trim_end_matches(['\n', '\r']);
        let short = *self
            .short
            .get_or_insert_with(|| line.starts_with("## ") || is_short_status_line(line));
        let known = if short {
            self.short_line(line, n)
        } else {
            self.long_line(line, n)
        };
        if !known || self.lead.len() > LEAD_LINES {
            self.unknown = true;
        }
    }

    fn add(
        &mut self,
        state: State,
        raw_path: &str,
        kind: &'static str,
        note: Option<&str>,
        n: usize,
    ) {
        // A rename/copy names the old and the new path; keep `from` for zero loss.
        // Any other name holding ` -> ` is the file's own.
        let (from, path) = match raw_path.rsplit_once(" -> ") {
            Some((old, new)) if matches!(kind, "renamed" | "copied") => (Some(old.to_owned()), new),
            _ => (None, raw_path),
        };
        let idx = state.index();
        self.counts[idx] += 1;
        self.listings[idx].observe(path, n);
        if from.is_none() {
            match state {
                State::Staged => self.non_rename_listings[0].observe(path, n),
                State::Modified => self.non_rename_listings[1].observe(path, n),
                _ => {}
            }
        }
        let is_dir = path.len() > 1 && path.ends_with('/');
        let trimmed = path.trim_start_matches("./").trim_end_matches('/');
        let (parent, leaf) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
        let make_sample = || {
            if is_dir {
                format!("{leaf}/")
            } else {
                leaf.to_owned()
            }
        };
        if let Some(stats) = self.dir_stats[idx].get_mut(parent) {
            stats.count += 1;
            stats.first = stats.first.min(n);
            stats.last = stats.last.max(n);
            if stats.samples.len() < 4 {
                stats.samples.push(make_sample());
            }
        } else if self.dir_stats[idx].len() < 100_000 {
            self.dir_stats[idx].insert(
                parent.to_owned(),
                StatusDirStats {
                    count: 1,
                    first: n,
                    last: n,
                    samples: vec![make_sample()],
                },
            );
        }
        // Keep full entry metadata for conflicts (always), renames (always), and
        // sections that may render verbatim (cap non-conflict/non-rename entries
        // only when huge so memory stays bounded on 100k-file repos).
        if state == State::Conflicted
            || from.is_some()
            || self.entries[idx].len() <= SMALL_SECTION + 1
        {
            self.entries[idx].push(StatusEntry {
                line: n,
                path: path.to_owned(),
                kind,
                from,
                note: note.map(str::to_owned),
            });
        }
    }

    fn short_line(&mut self, line: &str, n: usize) -> bool {
        if self.counts.iter().all(|&count| count == 0) && line.starts_with("## ") {
            self.lead.push(line.to_owned());
            return true;
        }
        if !is_short_status_line(line) {
            return false;
        }
        let (code, path) = line.split_at(3);
        let (x, y) = (code.as_bytes()[0], code.as_bytes()[1]);
        match (x, y) {
            (b'?', b'?') => self.add(State::Untracked, path, "", None, n),
            (b'!', b'!') => self.add(State::Ignored, path, "", None, n),
            (b'?' | b'!', _) | (_, b'?' | b'!') => return false,
            (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D') => {
                let kind = short_conflict_kind(x, y);
                self.add(State::Conflicted, path, kind, None, n);
            }
            _ => {
                if x != b' ' {
                    self.add(State::Staged, path, short_change_kind(x), None, n);
                }
                if y != b' ' {
                    // If `x` was a rename (`RM old -> new`), the working-tree edit is on `new`.
                    let dest = if matches!(x, b'R' | b'C') {
                        path.rsplit_once(" -> ").map_or(path, |(_, new)| new)
                    } else {
                        path
                    };
                    self.add(State::Modified, dest, short_change_kind(y), None, n);
                }
            }
        }
        true
    }

    fn long_line(&mut self, line: &str, n: usize) -> bool {
        // Preserve `(all conflicts fixed: ...)` state notices during rebase/cherry-pick/revert;
        // drop usage hints such as `  (use "git add <file>..." to update …)`.
        if line.starts_with("  (") {
            if self.section.is_none() && line.starts_with("  (all conflicts fixed:") {
                self.lead.push(line.to_owned());
            } else {
                self.hints += 1;
            }
            return true;
        }
        let Some(state) = self.section else {
            let section = match line {
                "Changes to be committed:" => Some(State::Staged),
                "Changes not staged for commit:" => Some(State::Modified),
                "Untracked files:" => Some(State::Untracked),
                "Unmerged paths:" => Some(State::Conflicted),
                "Ignored files:" => Some(State::Ignored),
                _ => None,
            };
            if section.is_some() {
                self.section = section;
            } else if line.starts_with("no changes added to commit")
                || line.starts_with("nothing added to commit")
                || line.starts_with("nothing to commit")
            {
                self.hints += 1;
            } else if !(line.is_empty() || line.starts_with('\t')) {
                // The branch, its upstream and an operation in progress.
                self.lead.push(line.to_owned());
            }
            return !line.starts_with('\t');
        };
        if line.is_empty() {
            self.section = None;
            return true;
        }
        let Some(entry) = line.strip_prefix('\t') else {
            return false;
        };
        if matches!(state, State::Untracked | State::Ignored) {
            self.add(state, entry, "", None, n);
            return true;
        }
        let Some((label, path)) = entry.split_once(':') else {
            return false;
        };
        let kind: &'static str = match state {
            State::Conflicted => match label {
                "both modified" => "both modified",
                "both added" => "both added",
                "both deleted" => "both deleted",
                "added by us" => "added by us",
                "added by them" => "added by them",
                "deleted by us" => "deleted by us",
                "deleted by them" => "deleted by them",
                _ => return false,
            },
            _ => match label {
                "modified" => "modified",
                "new file" => "new file",
                "deleted" => "deleted",
                "renamed" => "renamed",
                "copied" => "copied",
                "typechange" => "typechange",
                _ => return false,
            },
        };
        let (clean_path, note) = split_submodule_path(path.trim_start());
        self.add(state, clean_path, kind, note, n);
        true
    }

    fn has_dense_dir(&self) -> bool {
        self.dir_stats.iter().enumerate().any(|(idx, dirs)| {
            dirs.values().any(|s| s.count >= DENSE_DIR_THRESHOLD)
                || (self.counts[idx] >= 20 && dirs.len() >= 10)
        })
    }

    fn finish(self, budget: usize) -> Option<String> {
        let total: usize = self.counts.iter().sum();
        let should_compact = self.bytes > budget
            || (self.short == Some(false) && self.hints > 0)
            || self.has_dense_dir();
        if self.unknown || total == 0 || !should_compact {
            return None;
        }
        let mut head = String::with_capacity(budget.min(self.bytes));
        for line in &self.lead {
            head.push_str(line);
            head.push('\n');
        }
        let mut first_count = true;
        for state in STATES {
            if state == State::Ignored && self.counts[state.index()] == 0 {
                continue;
            }
            if !first_count {
                head.push_str(" · ");
            }
            first_count = false;
            let _ = write!(head, "{} {}", self.counts[state.index()], state.name());
        }
        head.push('\n');

        // Allocate conflicted paths first, then small verbatim sections, then
        // tracked staged/modified sections, then untracked/ignored pools so
        // large untracked directory dumps never squeeze out conflicts or tracked work.
        let mut order: Vec<State> = STATES
            .into_iter()
            .filter(|state| self.counts[state.index()] > 0)
            .collect();
        order.sort_by_key(|&state| {
            let count = self.counts[state.index()];
            let tier = if state == State::Conflicted {
                0u8
            } else if count <= SMALL_SECTION {
                1
            } else {
                match state {
                    State::Staged => 2,
                    State::Modified => 3,
                    State::Untracked => 4,
                    State::Ignored => 5,
                    State::Conflicted => 0,
                }
            };
            (tier, state.index())
        });

        let mut room = budget.checked_sub(head.len())?;
        let mut reports: [Option<String>; 5] = Default::default();
        let mut listings: Vec<Option<Listing>> = self.listings.into_iter().map(Some).collect();
        let [staged_nr, modified_nr] = self.non_rename_listings;
        let mut non_rename: [Option<Listing>; 2] = [Some(staged_nr), Some(modified_nr)];
        let mut entries_by_state = self.entries;
        let dir_stats_by_state = self.dir_stats;

        for (done, &state) in order.iter().enumerate() {
            let rest_states = &order[done + 1..];
            let remaining = rest_states.len() + 1;
            let equal_share = room / remaining;
            let reserved_for_others = rest_states.len() * 140;
            let priority_share = room.saturating_sub(reserved_for_others).max(equal_share);
            let section_share = if matches!(state, State::Staged | State::Modified) {
                let trailing_untracked = rest_states
                    .iter()
                    .filter(|s| matches!(s, State::Untracked | State::Ignored))
                    .count();
                let remaining_tracked = remaining - trailing_untracked;
                if trailing_untracked > 0 {
                    let tracked_pool = room.saturating_sub(trailing_untracked * 180);
                    (tracked_pool / remaining_tracked).max(equal_share)
                } else {
                    equal_share
                }
            } else {
                equal_share
            };
            let idx = state.index();
            let count = self.counts[idx];
            let entries = std::mem::take(&mut entries_by_state[idx]);
            let listing = listings[idx].take()?;
            let nr_listing = match state {
                State::Staged => non_rename[0].take(),
                State::Modified => non_rename[1].take(),
                _ => None,
            };

            let report = render_status_section(
                state,
                count,
                &entries,
                &dir_stats_by_state[idx],
                listing,
                nr_listing,
                section_share,
                priority_share,
            )?;
            room = room.checked_sub(report.len())?;
            reports[idx] = Some(report);
        }
        for report in reports.into_iter().flatten() {
            head.push_str(&report);
        }
        (head.len() <= budget && head.len() < self.bytes).then_some(head)
    }
}

fn short_conflict_kind(x: u8, y: u8) -> &'static str {
    match (x, y) {
        (b'U', b'U') => "both modified",
        (b'A', b'A') => "both added",
        (b'D', b'D') => "both deleted",
        (b'A', b'U') => "added by us",
        (b'U', b'A') => "added by them",
        (b'D', b'U') => "deleted by us",
        (b'U', b'D') => "deleted by them",
        _ => "unmerged",
    }
}

fn short_change_kind(code: u8) -> &'static str {
    match code {
        b'M' => "modified",
        b'A' => "new file",
        b'D' => "deleted",
        b'R' => "renamed",
        b'C' => "copied",
        b'T' => "typechange",
        _ => "",
    }
}

fn status_dir_depth(dir: &str) -> usize {
    if dir.is_empty() {
        0
    } else {
        dir.split('/').count()
    }
}

fn status_dir_prefix(dir: &str, depth: usize) -> String {
    if dir.is_empty() || depth == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (idx, part) in dir.split('/').take(depth).enumerate() {
        if idx > 0 {
            out.push('/');
        }
        out.push_str(part);
    }
    out
}

fn listing_has_unlinked_overflow(report: &str) -> bool {
    report
        .lines()
        .last()
        .is_some_and(|l| l.starts_with('+') && !l.contains("[stdout:"))
}

fn write_verbatim_status_entry(out: &mut String, entry: &StatusEntry) {
    let is_dir = entry.path.len() > 1 && entry.path.ends_with('/');
    let trimmed = entry.path.trim_start_matches("./").trim_end_matches('/');
    let (parent, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
    if parent.is_empty() {
        out.push_str("./ 1: ");
    } else {
        out.push_str(parent);
        out.push_str("/ 1: ");
    }
    out.push_str(name);
    if is_dir {
        out.push('/');
    }
    if let Some(from) = &entry.from {
        let _ = write!(out, " ({} from {from})", entry.kind);
    } else if !entry.kind.is_empty() {
        if let Some(note) = &entry.note {
            let _ = write!(out, " ({}, {note})", entry.kind);
        } else {
            let _ = write!(out, " ({})", entry.kind);
        }
    } else if let Some(note) = &entry.note {
        let _ = write!(out, " ({note})");
    }
    let _ = writeln!(out, " [stdout:{}]", entry.line);
}

fn render_prefix_grouped_status(
    state: State,
    count: usize,
    dir_stats: &BTreeMap<String, StatusDirStats>,
    budget: usize,
) -> Option<String> {
    if dir_stats.is_empty() {
        return None;
    }
    let header = format!(
        "{}: {} in {}\n",
        state.name(),
        plural(count, "entry", "entries"),
        plural(dir_stats.len(), "directory", "directories")
    );
    if header.len() >= budget {
        return None;
    }

    struct PrefixGroup {
        prefix: String,
        sole_dir: Option<String>,
        count: usize,
        dirs: usize,
        first: usize,
        last: usize,
        samples: Vec<String>,
    }

    let build_groups = |depth: usize| -> Vec<PrefixGroup> {
        let mut map: BTreeMap<String, PrefixGroup> = BTreeMap::new();
        for (dir_key, stats) in dir_stats {
            let target = status_dir_prefix(dir_key, depth);
            let group = map.entry(target.clone()).or_insert_with(|| PrefixGroup {
                prefix: target.clone(),
                sole_dir: Some(dir_key.clone()),
                count: 0,
                dirs: 0,
                first: stats.first,
                last: stats.last,
                samples: Vec::new(),
            });
            if group.dirs > 0 {
                group.sole_dir = None;
            }
            group.count += stats.count;
            group.dirs += 1;
            group.first = group.first.min(stats.first);
            group.last = group.last.max(stats.last);
            if group.samples.len() < 4 {
                let rel_sub = if dir_key == &target || target.is_empty() {
                    dir_key.as_str()
                } else {
                    dir_key
                        .strip_prefix(&target)
                        .and_then(|s| s.strip_prefix('/'))
                        .unwrap_or("")
                };
                for sample in &stats.samples {
                    if group.samples.len() >= 4 {
                        break;
                    }
                    if rel_sub.is_empty() || dir_key == &target {
                        group.samples.push(sample.clone());
                    } else {
                        group.samples.push(format!("{rel_sub}/{sample}"));
                    }
                }
            }
        }
        let mut groups: Vec<PrefixGroup> = map.into_values().collect();
        for group in &mut groups {
            if group.dirs == 1
                && let Some(sole) = group.sole_dir.take()
                && sole.len() > group.prefix.len()
            {
                let strip_sub = sole
                    .strip_prefix(&group.prefix)
                    .and_then(|s| s.strip_prefix('/'))
                    .unwrap_or(&sole);
                let strip_pfx = format!("{strip_sub}/");
                for s in &mut group.samples {
                    if let Some(rest) = s.strip_prefix(&strip_pfx) {
                        *s = rest.to_owned();
                    }
                }
                group.prefix = sole;
            }
        }
        groups
    };

    let format_group = |g: &PrefixGroup, max_samples: usize| -> String {
        let dir_label = if g.prefix.is_empty() {
            "./".to_owned()
        } else {
            format!("{}/", g.prefix)
        };
        let take = g.samples.len().min(max_samples);
        let more = g.count.saturating_sub(take);
        let mut line = String::with_capacity(96);
        if g.dirs > 1 {
            let _ = write!(line, "{dir_label} {} ({} dirs): ", g.count, g.dirs);
        } else {
            let _ = write!(line, "{dir_label} {}: ", g.count);
        }
        for (i, s) in g.samples.iter().take(take).enumerate() {
            if i > 0 {
                line.push_str(", ");
            }
            line.push_str(s);
        }
        if more > 0 {
            let _ = write!(line, " +{more} more");
        }
        let _ = writeln!(line, " {}", line_range_tag(g.first, g.last));
        line
    };

    let max_depth = dir_stats
        .keys()
        .map(|k| status_dir_depth(k))
        .max()
        .unwrap_or(1)
        .max(1);
    let start_depth = if matches!(state, State::Untracked | State::Ignored) && dir_stats.len() > 8 {
        max_depth.min(2)
    } else {
        max_depth
    };

    let mut body = String::new();
    for depth in (1..=start_depth).rev() {
        let groups = build_groups(depth);
        for k in [4usize, 2, 1] {
            body.clear();
            for group in &groups {
                body.push_str(&format_group(group, k));
                if header.len() + body.len() > budget {
                    break;
                }
            }
            if header.len() + body.len() <= budget {
                return Some(format!("{header}{body}"));
            }
        }
    }

    // Even depth 1 has too many top-level directories: show the largest
    // directories first and fold the rest with an exact `[stdout:A-B]` range.
    let mut top_groups = build_groups(1);
    top_groups.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.prefix.cmp(&b.prefix)));
    body.clear();
    let mut shown = 0usize;
    let reserve = 72usize;
    for (idx, group) in top_groups.iter().enumerate() {
        let line = format_group(group, 2);
        let has_more = idx + 1 < top_groups.len();
        let need = if has_more { reserve } else { 0 };
        if header.len() + body.len() + line.len() + need <= budget {
            body.push_str(&line);
            shown += 1;
        } else {
            break;
        }
    }
    if shown < top_groups.len() {
        let rest = &top_groups[shown..];
        let rest_dirs: usize = rest.iter().map(|g| g.dirs).sum();
        let rest_entries: usize = rest.iter().map(|g| g.count).sum();
        let first = rest.iter().map(|g| g.first).min().unwrap_or(1);
        let last = rest.iter().map(|g| g.last).max().unwrap_or(first);
        let tail = format!(
            "+{} ({}) {}\n",
            plural(rest_dirs, "more directory", "more directories"),
            plural(rest_entries, "entry", "entries"),
            line_range_tag(first, last)
        );
        if header.len() + body.len() + tail.len() <= budget {
            body.push_str(&tail);
        } else {
            return None;
        }
    }
    Some(format!("{header}{body}"))
}

#[allow(clippy::too_many_arguments)]
fn render_status_section(
    state: State,
    count: usize,
    entries: &[StatusEntry],
    dir_stats: &BTreeMap<String, StatusDirStats>,
    listing: Listing,
    non_rename_listing: Option<Listing>,
    section_share: usize,
    priority_share: usize,
) -> Option<String> {
    // Keep 100% of conflicted paths and small sections verbatim whenever they fit.
    let want_verbatim = state == State::Conflicted || count <= SMALL_SECTION;
    if want_verbatim && entries.len() == count {
        let mut out = String::with_capacity(entries.len() * 48 + 32);
        let _ = writeln!(
            out,
            "{}: {}",
            state.name(),
            plural(count, "entry", "entries")
        );
        for entry in entries {
            write_verbatim_status_entry(&mut out, entry);
        }
        if out.len() <= priority_share {
            return Some(out);
        }
        // For overflowing conflicts, keep as many verbatim conflict entries (with
        // conflict kinds) as fit and fold the remainder with an exact `[stdout:A-B]`.
        if state == State::Conflicted {
            let mut bounded = format!("{}: {}\n", state.name(), plural(count, "entry", "entries"));
            let mut kept = 0usize;
            let mut line_buf = String::with_capacity(96);
            for (idx, entry) in entries.iter().enumerate() {
                line_buf.clear();
                write_verbatim_status_entry(&mut line_buf, entry);
                let reserve = if idx + 1 < entries.len() { 64 } else { 0 };
                if bounded.len() + line_buf.len() + reserve <= priority_share {
                    bounded.push_str(&line_buf);
                    kept += 1;
                } else {
                    break;
                }
            }
            if kept > 0 && kept < entries.len() {
                let rest = &entries[kept..];
                let first = rest.iter().map(|e| e.line).min().unwrap_or(1);
                let last = rest.iter().map(|e| e.line).max().unwrap_or(first);
                let tail = format!(
                    "+{} {}\n",
                    plural(
                        rest.len(),
                        "more conflicted entry",
                        "more conflicted entries"
                    ),
                    line_range_tag(first, last)
                );
                if bounded.len() + tail.len() <= priority_share {
                    bounded.push_str(&tail);
                    return Some(bounded);
                }
            }
        }
    }

    // Large untracked / ignored directory sprawl: fold cleanly by directory prefix
    // with exact `[stdout:A-B]` links instead of emitting wide flat directory lists.
    if matches!(state, State::Untracked | State::Ignored)
        && count > SMALL_SECTION
        && dir_stats.len() > 8
        && let Some(grouped) = render_prefix_grouped_status(state, count, dir_stats, section_share)
    {
        return Some(grouped);
    }

    // In large staged/modified sections, keep any renames verbatim alongside
    // directory grouping for the remaining non-rename entries so every entry is
    // counted once and no rename source is lost.
    let renames: Vec<&StatusEntry> = entries.iter().filter(|e| e.from.is_some()).collect();
    if !renames.is_empty()
        && count > SMALL_SECTION
        && let Some(nr_listing) = non_rename_listing
    {
        let mut rename_lines = String::with_capacity(renames.len() * 64);
        for entry in &renames {
            write_verbatim_status_entry(&mut rename_lines, entry);
        }
        let non_rename_count = count - renames.len();
        if non_rename_count == 0 {
            let combined = format!(
                "{}: {}\n{rename_lines}",
                state.name(),
                plural(count, "entry", "entries")
            );
            if combined.len() <= priority_share {
                return Some(combined);
            }
        } else if rename_lines.len() + 64 < priority_share {
            let grouped_budget = priority_share.saturating_sub(rename_lines.len() + 48);
            if let Some((report, _)) = nr_listing.finish(state.name(), grouped_budget, None, true)
                && !listing_has_unlinked_overflow(&report)
                && let Some((group_header, body)) = report.split_once('\n')
            {
                let suffix = group_header
                    .strip_prefix(state.name())
                    .and_then(|s| s.strip_prefix(": "))
                    .unwrap_or(group_header);
                let header = format!(
                    "{}: {} ({} renamed, {suffix})\n",
                    state.name(),
                    plural(count, "entry", "entries"),
                    renames.len()
                );
                let combined = format!("{header}{rename_lines}{body}");
                if combined.len() <= priority_share {
                    return Some(combined);
                }
            }
        }
    }

    if let Some((report, _)) = listing.finish(state.name(), section_share, None, true)
        && !listing_has_unlinked_overflow(&report)
    {
        return Some(report);
    }
    render_prefix_grouped_status(state, count, dir_stats, section_share)
}

/// Split a submodule's path and its trailing `git status` note, such as
/// `sub (new commits, modified content)`.
fn split_submodule_path(path: &str) -> (&str, Option<&str>) {
    if let Some((name, note)) = path.rsplit_once(" (")
        && let Some(note) = note.strip_suffix(')')
        && note.split(", ").all(|part| {
            matches!(
                part,
                "new commits" | "modified content" | "untracked content"
            )
        })
    {
        return (name, Some(note));
    }
    (path, None)
}

// ---------------------------------------------------------------------------
// git branch
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackState {
    None,
    Diverged,
    Gone,
}

struct BranchEntry {
    line: usize,
    marker: char,
    name: String,
    detail: String,
    track: TrackState,
    remote_prefix: Option<String>,
    short_name: String,
}

/// Prioritized, prefix-tightened `git branch` view.
pub struct Branch {
    remotes_only: bool,
    entries: Vec<BranchEntry>,
    bytes: usize,
    unknown: bool,
}

/// Minimum number of branches before under-budget tightening kicks in.
const BRANCH_TIGHTEN_MIN: usize = 15;

/// Maximum plain local branches printed individually before folding into a
/// compact count + sample list.
const BRANCH_PLAIN_INLINE_MAX: usize = 6;

impl Branch {
    fn new(args: &[&str]) -> Option<Self> {
        let remotes_only = branch_display(args)?;
        Some(Self {
            remotes_only,
            entries: Vec::new(),
            bytes: 0,
            unknown: false,
        })
    }

    fn observe(&mut self, text: &str, n: usize) {
        self.bytes += text.len();
        if self.unknown {
            return;
        }
        let line = text.trim_end_matches(['\n', '\r']);
        if line.is_empty() {
            return;
        }
        let Some((marker, rest)) = line
            .strip_prefix("* ")
            .map(|r| ('*', r))
            .or_else(|| line.strip_prefix("+ ").map(|r| ('+', r)))
            .or_else(|| line.strip_prefix("  ").map(|r| (' ', r)))
        else {
            self.unknown = true;
            return;
        };
        let (name, raw_detail) = parse_branch_name(rest);
        if name.is_empty() {
            self.unknown = true;
            return;
        }
        let detail = tighten_branch_detail(raw_detail, marker);
        let track = detect_tracking_state(&detail, marker);
        let (remote_prefix, short_name) = if let Some(after) = name.strip_prefix("remotes/") {
            if let Some((remote, branch)) = after.split_once('/') {
                (Some(format!("remotes/{remote}/")), branch.to_owned())
            } else {
                (None, name.to_owned())
            }
        } else if self.remotes_only {
            if let Some((remote, branch)) = name.split_once('/') {
                (Some(format!("{remote}/")), branch.to_owned())
            } else {
                (None, name.to_owned())
            }
        } else {
            (None, name.to_owned())
        };
        let short_name = if let Some(target) = detail.strip_prefix("-> ") {
            format!("{short_name} -> {target}")
        } else {
            short_name
        };
        self.entries.push(BranchEntry {
            line: n,
            marker,
            name: name.to_owned(),
            detail,
            track,
            remote_prefix,
            short_name,
        });
    }

    fn finish(self, budget: usize) -> Option<String> {
        if self.unknown || self.entries.is_empty() {
            return None;
        }
        let over_budget = self.bytes > budget;
        if !over_budget && self.entries.len() < BRANCH_TIGHTEN_MIN {
            return None;
        }

        let mut priority: Vec<&BranchEntry> = Vec::new();
        let mut plain_local: Vec<&BranchEntry> = Vec::new();
        let mut remotes: BTreeMap<&str, Vec<&BranchEntry>> = BTreeMap::new();

        let mut local_count = 0usize;
        let mut remote_count = 0usize;
        let mut current_count = 0usize;
        let mut diverged_count = 0usize;
        let mut gone_count = 0usize;

        for entry in &self.entries {
            if let Some(prefix) = entry.remote_prefix.as_deref() {
                remote_count += 1;
                remotes.entry(prefix).or_default().push(entry);
            } else {
                local_count += 1;
                if entry.marker == '*' {
                    current_count += 1;
                }
                match entry.track {
                    TrackState::Diverged => diverged_count += 1,
                    TrackState::Gone => gone_count += 1,
                    TrackState::None => {}
                }
                if entry.marker != ' ' || entry.track != TrackState::None {
                    priority.push(entry);
                } else {
                    plain_local.push(entry);
                }
            }
        }

        // Order priority: `*` current first, then `+` worktrees, then `[ahead]/[behind]`, then `[gone]`.
        priority.sort_by_key(|e| {
            let tier = match (e.marker, e.track) {
                ('*', _) => 0u8,
                ('+', _) => 1,
                (_, TrackState::Diverged) => 2,
                (_, TrackState::Gone) => 3,
                _ => 4,
            };
            (tier, e.line)
        });

        let mut out = format_branch_header(
            self.entries.len(),
            local_count,
            remote_count,
            current_count,
            diverged_count,
            gone_count,
        );
        if out.len() >= budget {
            return None;
        }

        // Format remote summary lines first so we know how much room to reserve for them.
        let remote_lines: Vec<(String, usize, usize, usize)> = remotes
            .iter()
            .map(|(prefix, list)| {
                let first = list.iter().map(|e| e.line).min().unwrap_or(1);
                let last = list.iter().map(|e| e.line).max().unwrap_or(first);
                (
                    format_remote_group(prefix, list, 6),
                    list.len(),
                    first,
                    last,
                )
            })
            .collect();

        let total_remote_bytes: usize = remote_lines.iter().map(|(l, ..)| l.len()).sum();
        let min_plain_reserve = if plain_local.is_empty() {
            0
        } else {
            format_plain_local_fold(&plain_local, 0).len()
        };
        let min_remote_reserve = if remote_lines.is_empty() { 0 } else { 64 };
        let remote_reserve = total_remote_bytes.min(budget / 3).max(min_remote_reserve);
        let mut room = budget.saturating_sub(out.len());

        // Tier 1: Always emit current (`*`), worktree (`+`), `[ahead]`/`[behind]`, and `[gone]` first.
        let mut shown_priority = 0usize;
        let priority_cap = room.saturating_sub(remote_reserve + min_plain_reserve);
        let mut used_priority = 0usize;
        for (idx, entry) in priority.iter().enumerate() {
            let line = format_branch_entry(entry);
            let tail_reserve = if idx + 1 < priority.len() { 64 } else { 0 };
            let fits_cap = used_priority + line.len() + tail_reserve <= priority_cap;
            let fits_hard =
                out.len() + line.len() + tail_reserve + min_plain_reserve + min_remote_reserve
                    <= budget;
            if (!fits_cap && shown_priority > 0) || !fits_hard {
                break;
            }
            out.push_str(&line);
            used_priority += line.len();
            shown_priority += 1;
        }
        if shown_priority < priority.len() {
            let rest = &priority[shown_priority..];
            let first = rest.iter().map(|e| e.line).min().unwrap_or(1);
            let last = rest.iter().map(|e| e.line).max().unwrap_or(first);
            let summary = format!(
                "+{} {}\n",
                plural(rest.len(), "more tracked branch", "more tracked branches"),
                line_range_tag(first, last)
            );
            if out.len() + summary.len() <= budget {
                out.push_str(&summary);
            }
        }
        room = budget.saturating_sub(out.len());

        // Tier 2: Plain local branches.
        if !plain_local.is_empty() {
            let local_room = room.saturating_sub(remote_reserve).max(min_plain_reserve);
            let inline: Option<String> = (plain_local.len() <= BRANCH_PLAIN_INLINE_MAX)
                .then(|| {
                    let mut buf = String::new();
                    for entry in &plain_local {
                        buf.push_str(&format_branch_entry(entry));
                    }
                    buf
                })
                .filter(|buf| buf.len() <= local_room);

            if let Some(buf) = inline {
                out.push_str(&buf);
            } else {
                let folded = format_plain_local_fold(&plain_local, local_room);
                if out.len() + folded.len() <= budget {
                    out.push_str(&folded);
                }
            }
        }

        // Tier 3: Grouped remote prefixes (`remotes/origin/ (N branches): ... [stdout:A-B]`).
        let mut shown_remotes = 0usize;
        for (idx, (line, _, _, _)) in remote_lines.iter().enumerate() {
            let rest_count = remote_lines.len() - idx - 1;
            let reserve_tail = if rest_count > 0 { 64 } else { 0 };
            if out.len() + line.len() + reserve_tail <= budget {
                out.push_str(line);
                shown_remotes += 1;
            } else {
                // Try a tighter sample count (2 names) for this remote group.
                if let Some((prefix, list)) = remotes.iter().nth(idx) {
                    let tighter = format_remote_group(prefix, list, 2);
                    if out.len() + tighter.len() + reserve_tail <= budget {
                        out.push_str(&tighter);
                        shown_remotes += 1;
                        continue;
                    }
                }
                break;
            }
        }
        if shown_remotes < remote_lines.len() {
            let omitted = &remote_lines[shown_remotes..];
            let branches: usize = omitted.iter().map(|(_, count, _, _)| *count).sum();
            let first = omitted.iter().map(|(_, _, f, _)| *f).min().unwrap_or(1);
            let last = omitted.iter().map(|(_, _, _, l)| *l).max().unwrap_or(first);
            let tail = format!(
                "+{} ({}) {}\n",
                plural(omitted.len(), "more remote", "more remotes"),
                plural(branches, "branch", "branches"),
                line_range_tag(first, last)
            );
            if out.len() + tail.len() <= budget {
                out.push_str(&tail);
            }
        }

        let saves_enough = over_budget || out.len() * 4 <= self.bytes * 3;
        (saves_enough && out.len() <= budget && out.len() < self.bytes).then_some(out)
    }
}

/// Returns `Some(remotes_only)` when `git branch` runs in a read-only display
/// mode this view understands, or `None` for mutating or machine-formatted runs.
fn branch_display(args: &[&str]) -> Option<bool> {
    let mut list = false;
    let mut remotes_only = false;
    let mut all = false;
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if let Some(short) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            for c in short.chars() {
                match c {
                    'a' => all = true,
                    'r' => remotes_only = true,
                    'v' | 'i' => {}
                    _ => return None,
                }
            }
            continue;
        }
        if arg.starts_with("--") {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(f, v)| (f, Some(v)));
            match flag {
                "--list" if inline.is_none() => list = true,
                "--all" if inline.is_none() => all = true,
                "--remotes" if inline.is_none() => remotes_only = true,
                "--verbose" | "--ignore-case" | "--no-abbrev" | "--no-color" | "--no-column"
                    if inline.is_none() => {}
                "--color" | "--abbrev" => {
                    if inline.is_some_and(str::is_empty) {
                        return None;
                    }
                }
                _ => {
                    consume_common_list_flag(flag, inline, &mut iter)?;
                }
            }
            continue;
        }
        if !list {
            return None;
        }
    }
    Some(remotes_only && !all)
}

/// Consume `--merged`/`--no-merged`/`--contains`/`--no-contains`/`--points-at`/`--sort`
/// flags shared by `git branch` and `git tag` display modes. Returns `Some(true)` if
/// `--sort` requests a descending order (value starting with `-`).
fn consume_common_list_flag<'a>(
    flag: &str,
    inline: Option<&'a str>,
    iter: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
) -> Option<bool> {
    match flag {
        "--merged" | "--no-merged" => {
            if inline.is_some_and(str::is_empty) {
                return None;
            }
            if inline.is_none() && iter.peek().is_some_and(|next| !next.starts_with('-')) {
                iter.next();
            }
            Some(false)
        }
        "--contains" | "--no-contains" | "--points-at" => {
            let value = inline.or_else(|| iter.next());
            if value.is_none_or(|v| v.is_empty() || v.starts_with('-')) {
                return None;
            }
            Some(false)
        }
        "--sort" => {
            let value = inline.or_else(|| iter.next());
            let val = value.filter(|v| !v.is_empty() && !v.starts_with("--"))?;
            Some(val.starts_with('-'))
        }
        _ => None,
    }
}

fn parse_branch_name(rest: &str) -> (&str, &str) {
    if rest.starts_with('(')
        && let Some(close) = rest.find(')')
    {
        return (&rest[..=close], rest[close + 1..].trim_start());
    }
    match rest.split_once(char::is_whitespace) {
        Some((name, tail)) => (name, tail.trim_start()),
        None => (rest, ""),
    }
}

fn tighten_branch_detail(raw: &str, marker: char) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Preserve symbolic ref targets cleanly (`-> origin/main`).
    if let Some(target) = trimmed.strip_prefix("->") {
        let target = target.trim();
        let mut out = String::with_capacity(target.len() + 3);
        out.push_str("-> ");
        out.push_str(target);
        return out;
    }
    // Collapse column padding between optional `(/path/to/wt)`, `<hash>`, and subject.
    let mut out = String::with_capacity(trimmed.len());
    let mut rest = trimmed;
    if marker == '+'
        && rest.starts_with('(')
        && let Some(close) = rest.find(')')
    {
        out.push_str(&rest[..=close]);
        rest = rest[close + 1..].trim_start();
    }
    if let Some((first, tail)) = rest.split_once(char::is_whitespace) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(first);
        let tail = tail.trim_start();
        if !tail.is_empty() {
            out.push(' ');
            out.push_str(tail);
        }
    } else if !rest.is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(rest);
    }
    out
}

fn is_nonempty_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn tracking_state_from_bracket(s: &str) -> TrackState {
    let Some(rest) = s.strip_prefix('[') else {
        return TrackState::None;
    };
    let Some(close) = rest.find(']') else {
        return TrackState::None;
    };
    let inside = &rest[..close];
    let status = match inside.split_once(": ") {
        Some((upstream, status)) => {
            if upstream.is_empty() || upstream.chars().any(char::is_whitespace) {
                return TrackState::None;
            }
            status
        }
        None => inside,
    };
    if status == "gone" {
        return TrackState::Gone;
    }
    if let Some(after_ahead) = status.strip_prefix("ahead ") {
        let ok = if let Some((ahead, behind)) = after_ahead.split_once(", behind ") {
            is_nonempty_ascii_digits(ahead) && is_nonempty_ascii_digits(behind)
        } else {
            is_nonempty_ascii_digits(after_ahead)
        };
        if ok {
            return TrackState::Diverged;
        }
    } else if let Some(behind) = status.strip_prefix("behind ")
        && is_nonempty_ascii_digits(behind)
    {
        return TrackState::Diverged;
    }
    TrackState::None
}

fn detect_tracking_state(detail: &str, marker: char) -> TrackState {
    let mut rest = detail;
    if marker == '+'
        && rest.starts_with('(')
        && let Some(close) = rest.find(')')
    {
        rest = rest[close + 1..].trim_start();
    }
    if !starts_with_hex_id(rest, 4) {
        return TrackState::None;
    }
    let Some((_, after_hash)) = rest.split_once(' ') else {
        return TrackState::None;
    };
    tracking_state_from_bracket(after_hash.trim_start())
}

fn format_branch_header(
    total: usize,
    local: usize,
    remote: usize,
    current: usize,
    diverged: usize,
    gone: usize,
) -> String {
    let mut out = String::with_capacity(96);
    let _ = write!(out, "git branch: {} (", plural(total, "branch", "branches"));
    let mut sep = false;
    let mut push_sep = |out: &mut String| {
        if sep {
            out.push_str(" · ");
        }
        sep = true;
    };
    if local > 0 && remote > 0 {
        push_sep(&mut out);
        let _ = write!(out, "{local} local, {remote} remote");
    } else if local > 0 {
        push_sep(&mut out);
        let _ = write!(out, "{local} local");
    } else if remote > 0 {
        push_sep(&mut out);
        let _ = write!(out, "{remote} remote");
    }
    if current > 0 {
        push_sep(&mut out);
        let _ = write!(out, "{current} current");
    }
    if diverged > 0 {
        push_sep(&mut out);
        let _ = write!(out, "{diverged} ahead/behind");
    }
    if gone > 0 {
        push_sep(&mut out);
        let _ = write!(out, "{gone} gone");
    }
    out.push_str(")\n");
    out
}

fn format_branch_entry(entry: &BranchEntry) -> String {
    if entry.detail.is_empty() {
        format!("{} {} [stdout:{}]\n", entry.marker, entry.name, entry.line)
    } else {
        format!(
            "{} {} {} [stdout:{}]\n",
            entry.marker, entry.name, entry.detail, entry.line
        )
    }
}

fn format_plain_local_fold(entries: &[&BranchEntry], room: usize) -> String {
    let first = entries.iter().map(|e| e.line).min().unwrap_or(1);
    let last = entries.iter().map(|e| e.line).max().unwrap_or(first);
    let range = line_range_tag(first, last);
    for max_names in [8, 6, 4, 2, 0] {
        let take = entries.len().min(max_names);
        let line = if take == 0 {
            format!("local ({} other) {range}\n", entries.len())
        } else {
            let names: Vec<&str> = entries[..take].iter().map(|e| e.name.as_str()).collect();
            let more = entries.len() - take;
            if more > 0 {
                format!(
                    "local ({} other): {} +{more} more {range}\n",
                    entries.len(),
                    names.join(", ")
                )
            } else {
                format!(
                    "local ({} other): {} {range}\n",
                    entries.len(),
                    names.join(", ")
                )
            }
        };
        if line.len() <= room || max_names == 0 {
            return line;
        }
    }
    unreachable!()
}

fn format_remote_group(prefix: &str, entries: &[&BranchEntry], max_names: usize) -> String {
    let first = entries.iter().map(|e| e.line).min().unwrap_or(1);
    let last = entries.iter().map(|e| e.line).max().unwrap_or(first);
    let range = line_range_tag(first, last);
    // Prioritize `HEAD -> ...`, `main`, `master`, `develop` in the preview names.
    let mut ranked: Vec<usize> = (0..entries.len()).collect();
    ranked.sort_by_key(|&i| {
        let s = entries[i].short_name.as_str();
        let rank = if s.starts_with("HEAD -> ") || s == "HEAD" {
            0u8
        } else if matches!(s, "main" | "master" | "develop") {
            1
        } else {
            2
        };
        (rank, i)
    });
    let take = entries.len().min(max_names);
    let names: Vec<&str> = ranked[..take]
        .iter()
        .map(|&i| entries[i].short_name.as_str())
        .collect();
    let more = entries.len() - take;
    if more > 0 {
        format!(
            "{prefix} ({}): {} +{more} more {range}\n",
            plural(entries.len(), "branch", "branches"),
            names.join(", ")
        )
    } else {
        format!(
            "{prefix} ({}): {} {range}\n",
            plural(entries.len(), "branch", "branches"),
            names.join(", ")
        )
    }
}

// ---------------------------------------------------------------------------
// git tag
// ---------------------------------------------------------------------------

struct TagEntry {
    name: String,
    annotation: Option<String>,
    first_line: usize,
    last_line: usize,
}

/// Compact `git tag` view preserving both newest and oldest tags (or leading
/// tags when sorted descending) with exact counts and `[stdout:A-B]` links.
pub struct Tag {
    descending: bool,
    entries: Vec<TagEntry>,
    bytes: usize,
    unknown: bool,
}

const TAG_TIGHTEN_MIN: usize = 30;
const TAG_TIGHTEN_KEEP: usize = 10;

impl Tag {
    fn new(args: &[&str]) -> Option<Self> {
        let descending = tag_display(args)?;
        Some(Self {
            descending,
            entries: Vec::new(),
            bytes: 0,
            unknown: false,
        })
    }

    fn observe(&mut self, text: &str, n: usize) {
        self.bytes += text.len();
        if self.unknown {
            return;
        }
        let line = text.trim_end_matches(['\n', '\r']);
        if line.is_empty() {
            return;
        }
        // Continuation lines of `git tag -n2+` start with indentation.
        if line.starts_with([' ', '\t']) {
            if let Some(last) = self.entries.last_mut() {
                last.last_line = n;
            } else {
                self.unknown = true;
            }
            return;
        }
        let (name, note) = match line.split_once(char::is_whitespace) {
            Some((name, rest)) => {
                let note = rest.trim();
                (name, (!note.is_empty()).then(|| note.to_owned()))
            }
            None => (line, None),
        };
        self.entries.push(TagEntry {
            name: name.to_owned(),
            annotation: note,
            first_line: n,
            last_line: n,
        });
    }

    fn finish(self, budget: usize) -> Option<String> {
        if self.unknown || self.entries.is_empty() {
            return None;
        }
        let over_budget = self.bytes > budget;
        if !over_budget && self.entries.len() < TAG_TIGHTEN_MIN {
            return None;
        }
        let header = format!("git tag: {}\n", plural(self.entries.len(), "tag", "tags"));
        if header.len() >= budget {
            return None;
        }
        let formatted: Vec<String> = self.entries.iter().map(format_tag_entry).collect();
        let total = self.entries.len();

        // For large descending tag lists (`git tag -l --sort=-v:refname`), keep the
        // latest release tags verbatim and group older semver major series behind exact
        // contiguous `[stdout:A-B]` links even when the raw list would fit under budget.
        if self.descending && total >= TAG_TIGHTEN_MIN {
            if let Some(grouped) =
                render_descending_semver_tags(&self.entries, &formatted, &header, budget)
                && grouped.len() < self.bytes
            {
                return Some(grouped);
            }
            if !over_budget {
                let keep = TAG_TIGHTEN_KEEP.min(total);
                let mut body = String::new();
                for line in formatted.iter().take(keep) {
                    body.push_str(line);
                }
                if keep < total {
                    let rest = total - keep;
                    let from = self.entries[keep].first_line;
                    let to = self.entries[total - 1].last_line;
                    let footer = format!(
                        "+{} {}\n",
                        plural(rest, "more tag", "more tags"),
                        line_range_tag(from, to)
                    );
                    let out = format!("{header}{body}{footer}");
                    if out.len() <= budget && out.len() < self.bytes {
                        return Some(out);
                    }
                }
            }
        }

        let all_len: usize = header.len() + formatted.iter().map(String::len).sum::<usize>();
        if all_len <= budget {
            let mut out = String::with_capacity(all_len);
            out.push_str(&header);
            for line in &formatted {
                out.push_str(line);
            }
            let saves_enough = over_budget || out.len() * 4 <= self.bytes * 3;
            return (saves_enough && out.len() < self.bytes).then_some(out);
        }

        // Fit newest entries (head when `--sort=-...`, otherwise small head + tail).
        if self.descending {
            let mut body = String::new();
            let mut shown = 0usize;
            for (i, line) in formatted.iter().enumerate() {
                let rest = total - i - 1;
                let footer_len = if rest > 0 { 48 } else { 0 };
                if header.len() + body.len() + line.len() + footer_len > budget {
                    break;
                }
                body.push_str(line);
                shown += 1;
            }
            if shown == 0 {
                return None;
            }
            let rest = total - shown;
            let from = self.entries[shown].first_line;
            let to = self.entries[total - 1].last_line;
            let footer = format!(
                "+{} {}\n",
                plural(rest, "more tag", "more tags"),
                line_range_tag(from, to)
            );
            let out = format!("{header}{body}{footer}");
            return (out.len() <= budget && out.len() < self.bytes).then_some(out);
        }

        // Ascending order (Git default): keep first few tags + newest tail tags.
        let head_target = 3.min(total);
        let mut head_count = 0usize;
        let mut head_bytes = 0usize;
        for line in formatted.iter().take(head_target) {
            if header.len() + head_bytes + line.len() + 96 > budget {
                break;
            }
            head_bytes += line.len();
            head_count += 1;
        }
        let mut tail_indices = Vec::new();
        let mut tail_bytes = 0usize;
        for i in (head_count..total).rev() {
            let line = &formatted[i];
            let mid_count = i - head_count;
            let mid_est = if mid_count > 0 { 48 } else { 0 };
            if header.len() + head_bytes + tail_bytes + line.len() + mid_est > budget {
                break;
            }
            tail_bytes += line.len();
            tail_indices.push(i);
        }
        tail_indices.reverse();
        if head_count == 0 && tail_indices.is_empty() {
            return None;
        }
        let tail_start = tail_indices.first().copied().unwrap_or(total);
        let mid_count = tail_start.saturating_sub(head_count);
        let mut out = String::with_capacity(budget.min(self.bytes));
        out.push_str(&header);
        for line in formatted.iter().take(head_count) {
            out.push_str(line);
        }
        if mid_count > 0 {
            let from = self.entries[head_count].first_line;
            let to = self.entries[tail_start - 1].last_line;
            let _ = writeln!(
                out,
                "+{} {}",
                plural(mid_count, "more tag", "more tags"),
                line_range_tag(from, to)
            );
        }
        for i in tail_indices {
            out.push_str(&formatted[i]);
        }
        (out.len() <= budget && out.len() < self.bytes).then_some(out)
    }
}

fn semver_major_label(name: &str) -> Option<String> {
    let (prefix, rest) = if let Some(rest) = name.strip_prefix('v') {
        ("v", rest)
    } else if let Some(rest) = name.strip_prefix('V') {
        ("V", rest)
    } else {
        ("", name)
    };
    let (major, after_major) = rest.split_once('.')?;
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minor = after_major.split(['.', '-', '+']).next().unwrap_or("");
    if minor.is_empty() || !minor.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("{prefix}{major}.x"))
}

fn render_descending_semver_tags(
    entries: &[TagEntry],
    formatted: &[String],
    header: &str,
    budget: usize,
) -> Option<String> {
    let labels: Vec<Option<String>> = entries
        .iter()
        .map(|e| semver_major_label(&e.name))
        .collect();
    let semver_count = labels.iter().filter(|l| l.is_some()).count();
    if semver_count * 5 < entries.len() * 4 {
        return None;
    }
    let mut distinct_majors = std::collections::BTreeSet::new();
    for label in labels.iter().flatten() {
        distinct_majors.insert(label.as_str());
    }
    if distinct_majors.len() < 2 {
        return None;
    }

    struct TagRun {
        label: String,
        start: usize,
        end: usize,
    }
    let mut runs: Vec<TagRun> = Vec::new();
    for (idx, opt_label) in labels.iter().enumerate() {
        let label = opt_label.as_deref().unwrap_or("other");
        if let Some(last) = runs.last_mut()
            && last.label == label
        {
            last.end = idx + 1;
        } else {
            runs.push(TagRun {
                label: label.to_owned(),
                start: idx,
                end: idx + 1,
            });
        }
    }
    if runs.len() > 16 {
        return None;
    }

    let format_older_run = |run: &TagRun| -> String {
        let count = run.end - run.start;
        let first = &entries[run.start];
        let last = &entries[run.end - 1];
        let range = line_range_tag(first.first_line, last.last_line);
        if count == 1 {
            match &first.annotation {
                Some(note) => format!("{} {} {range}\n", first.name, note),
                None => format!("{} {range}\n", first.name),
            }
        } else {
            format!(
                "{} ({}: {}..{}) {range}\n",
                run.label,
                plural(count, "tag", "tags"),
                first.name,
                last.name
            )
        }
    };

    let first_run = &runs[0];
    let first_len = first_run.end - first_run.start;
    let older_lines: Vec<String> = runs[1..].iter().map(format_older_run).collect();

    for keep_target in [10usize, 8, 5, 3, 2, 1] {
        let keep = keep_target.min(first_len);
        let mut out = String::with_capacity(budget.min(1024));
        out.push_str(header);
        for line in formatted.iter().take(keep) {
            out.push_str(line);
        }
        if keep < first_len {
            let rem = first_len - keep;
            let first = &entries[keep];
            let last = &entries[first_run.end - 1];
            let _ = writeln!(
                out,
                "{} (+{rem} older: {}..{}) {}",
                first_run.label,
                first.name,
                last.name,
                line_range_tag(first.first_line, last.last_line)
            );
        }
        for line in &older_lines {
            out.push_str(line);
        }
        if out.len() <= budget {
            return Some(out);
        }
    }

    // Very tight budget with many major runs: keep latest release tag(s), as many
    // older major groups as fit, and fold the trailing runs with an exact range.
    let keep = 2.min(first_len);
    let mut out = String::with_capacity(budget);
    out.push_str(header);
    for line in formatted.iter().take(keep) {
        if out.len() + line.len() + 64 <= budget {
            out.push_str(line);
        } else {
            return None;
        }
    }
    if keep < first_len {
        let rem = first_len - keep;
        let first = &entries[keep];
        let last = &entries[first_run.end - 1];
        let line = format!(
            "{} (+{rem} older: {}..{}) {}\n",
            first_run.label,
            first.name,
            last.name,
            line_range_tag(first.first_line, last.last_line)
        );
        if out.len() + line.len() + 48 <= budget {
            out.push_str(&line);
        } else {
            return None;
        }
    }
    let mut shown_runs = 1usize;
    for (idx, line) in older_lines.iter().enumerate() {
        let has_more = idx + 1 < older_lines.len();
        let reserve = if has_more { 48 } else { 0 };
        if out.len() + line.len() + reserve <= budget {
            out.push_str(line);
            shown_runs += 1;
        } else {
            break;
        }
    }
    if shown_runs < runs.len() {
        let rest_start = runs[shown_runs].start;
        let rest_count = entries.len() - rest_start;
        let from = entries[rest_start].first_line;
        let to = entries[entries.len() - 1].last_line;
        let footer = format!(
            "+{} {}\n",
            plural(rest_count, "more tag", "more tags"),
            line_range_tag(from, to)
        );
        if out.len() + footer.len() <= budget {
            out.push_str(&footer);
        } else {
            return None;
        }
    }
    Some(out)
}

fn format_tag_entry(entry: &TagEntry) -> String {
    match &entry.annotation {
        Some(note) if entry.last_line > entry.first_line => {
            format!(
                "{} {} {}\n",
                entry.name,
                note,
                line_range_tag(entry.first_line, entry.last_line)
            )
        }
        Some(note) => format!("{} {}\n", entry.name, note),
        None => format!("{}\n", entry.name),
    }
}

/// Returns `Some(descending)` when `git tag` runs in read-only listing mode.
fn tag_display(args: &[&str]) -> Option<bool> {
    let mut list = false;
    let mut descending = false;
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if let Some(short) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            let mut chars = short.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    'l' => list = true,
                    'i' => {}
                    'n' => {
                        let rest: String = chars.collect();
                        if !rest.is_empty() {
                            if !rest.bytes().all(|b| b.is_ascii_digit()) {
                                return None;
                            }
                        } else if iter.peek().is_some_and(|next| {
                            !next.is_empty() && next.bytes().all(|b| b.is_ascii_digit())
                        }) {
                            iter.next();
                        }
                        break;
                    }
                    _ => return None,
                }
            }
            continue;
        }
        if arg.starts_with("--") {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(f, v)| (f, Some(v)));
            match flag {
                "--list" if inline.is_none() => list = true,
                "--ignore-case" | "--no-color" | "--no-column" if inline.is_none() => {}
                "--color" => {
                    if inline.is_some_and(str::is_empty) {
                        return None;
                    }
                }
                _ => {
                    descending |= consume_common_list_flag(flag, inline, &mut iter)?;
                }
            }
            continue;
        }
        if !list {
            return None;
        }
    }
    Some(descending)
}

// ---------------------------------------------------------------------------
// git stash list
// ---------------------------------------------------------------------------

fn is_stash_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("stash@{") else {
        return false;
    };
    let Some(close) = rest.find('}') else {
        return false;
    };
    close > 0 && rest[close + 1..].starts_with(": ")
}

/// Minimum stash entries before sub-budget tightening folds older stashes.
const STASH_TIGHTEN_MIN: usize = 20;

/// Newest stash entries kept verbatim when tightening a long sub-budget stash list.
const STASH_TIGHTEN_KEEP: usize = 10;

/// A `git stash list` view that keeps the newest stashes and folds older ones
/// with exact count and `[stdout:A-B]` links.
pub struct Stash {
    budget: usize,
    bytes: usize,
    lines: usize,
    count: usize,
    kept: VecDeque<(String, usize)>,
    kept_bytes: usize,
    full: bool,
    unknown: bool,
}

impl Stash {
    fn new(args: &[&str], budget: usize) -> Option<Self> {
        let ["list", rest @ ..] = args else {
            return None;
        };
        if !stash_list_display(rest) {
            return None;
        }
        Some(Self {
            budget,
            bytes: 0,
            lines: 0,
            count: 0,
            kept: VecDeque::new(),
            kept_bytes: 0,
            full: false,
            unknown: false,
        })
    }

    fn observe(&mut self, text: &str, n: usize) {
        self.bytes += text.len();
        self.lines = n;
        if self.unknown {
            return;
        }
        let line = text.trim_end_matches(['\n', '\r']);
        if !is_stash_line(line) {
            self.unknown = true;
            return;
        }
        self.count += 1;
        if !self.full {
            if self.kept_bytes + text.len() <= self.budget {
                self.kept_bytes += text.len();
                self.kept.push_back((text.to_owned(), n));
            } else {
                self.full = true;
            }
        }
    }

    fn finish(mut self, budget: usize) -> Option<String> {
        let over_budget = self.bytes > budget;
        if self.unknown || self.count == 0 || (!over_budget && self.count < STASH_TIGHTEN_MIN) {
            return None;
        }
        if !over_budget {
            while self.kept.len() > STASH_TIGHTEN_KEEP {
                let Some((dropped, _)) = self.kept.pop_back() else {
                    break;
                };
                self.kept_bytes -= dropped.len();
            }
        }
        loop {
            if self.kept.is_empty() {
                return None;
            }
            let rest = self.count - self.kept.len();
            if rest > 0 {
                let from = self.kept.back()?.1 + 1;
                let footer = format!(
                    "+{} {}\n",
                    plural(rest, "older stash", "older stashes"),
                    line_range_tag(from, self.lines)
                );
                let gap = usize::from(self.kept.back().is_some_and(|(t, _)| !t.ends_with('\n')));
                if self.kept_bytes + gap + footer.len() <= budget {
                    let mut out = String::with_capacity(self.kept_bytes + gap + footer.len());
                    for (text, _) in &self.kept {
                        out.push_str(text);
                    }
                    if gap > 0 {
                        out.push('\n');
                    }
                    out.push_str(&footer);
                    return (out.len() < self.bytes).then_some(out);
                }
            }
            let (dropped, _) = self.kept.pop_back()?;
            self.kept_bytes -= dropped.len();
        }
    }
}

fn stash_list_display(args: &[&str]) -> bool {
    for &arg in args.iter().take_while(|a| **a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(k, _)| k);
        if matches!(
            flag,
            "-p" | "-u"
                | "--patch"
                | "--patch-with-stat"
                | "--patch-with-raw"
                | "--stat"
                | "--numstat"
                | "--shortstat"
                | "--name-only"
                | "--name-status"
                | "--raw"
                | "--summary"
                | "--dirstat"
                | "--compact-summary"
                | "--pretty"
                | "--format"
                | "--graph"
                | "-z"
                | "--null"
                | "--output"
                | "--ext-diff"
                | "--textconv"
                | "--porcelain"
                | "--word-diff"
                | "--color-words"
                | "--binary"
        ) || flag.starts_with("-U")
            || flag.starts_with("--unified")
        {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// git blame
// ---------------------------------------------------------------------------

const MAX_BLAME_LINES: usize = 50_000;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BlameCommitKey {
    sha: String,
    orig_file: Option<String>,
    meta: String,
}

struct BlameEntry {
    commit_id: usize,
    orig_line: Option<String>,
    lineno: usize,
    raw_line: usize,
    code: String,
}

/// Lossless `git blame` view that deduplicates repeated `<sha> (<Author> <timestamp> <line>)`
/// prefixes into a compact commit-metadata legend plus contiguous blame runs.
pub struct Blame {
    bytes: usize,
    commits: Vec<BlameCommitKey>,
    commit_ids: HashMap<BlameCommitKey, usize>,
    entries: Vec<BlameEntry>,
    unknown: bool,
}

impl Blame {
    fn new(args: &[&str]) -> Option<Self> {
        if !blame_display(args) {
            return None;
        }
        Some(Self {
            bytes: 0,
            commits: Vec::new(),
            commit_ids: HashMap::new(),
            entries: Vec::new(),
            unknown: false,
        })
    }

    fn observe(&mut self, text: &str, n: usize) {
        self.bytes += text.len();
        if self.unknown {
            return;
        }
        if self.entries.len() >= MAX_BLAME_LINES {
            self.unknown = true;
            return;
        }
        let line = text.trim_end_matches(['\n', '\r']);
        let Some(parsed) = parse_blame_line(line) else {
            self.unknown = true;
            return;
        };
        let key = BlameCommitKey {
            sha: parsed.sha.to_owned(),
            orig_file: parsed.orig_file.map(str::to_owned),
            meta: parsed.meta,
        };
        let commit_id = if let Some(&id) = self.commit_ids.get(&key) {
            id
        } else {
            let id = self.commits.len() + 1;
            self.commits.push(key.clone());
            self.commit_ids.insert(key, id);
            id
        };
        self.entries.push(BlameEntry {
            commit_id,
            orig_line: parsed.orig_line.map(str::to_owned),
            lineno: parsed.lineno,
            raw_line: n,
            code: parsed.code.to_owned(),
        });
    }

    fn render_prefix(&self, count: usize) -> String {
        let slice = &self.entries[..count];
        let mut used = vec![false; self.commits.len()];
        for entry in slice {
            used[entry.commit_id - 1] = true;
        }
        let used_count = used.iter().filter(|&&u| u).count();

        let mut out = String::new();
        let _ = writeln!(
            out,
            "git blame: {}, {}",
            plural(self.entries.len(), "line", "lines"),
            plural(self.commits.len(), "commit", "commits")
        );
        for (idx, commit) in self.commits.iter().enumerate() {
            if !used[idx] {
                continue;
            }
            let id = idx + 1;
            match &commit.orig_file {
                Some(file) => {
                    let _ = writeln!(out, "#{id} {} {} [{file}]", commit.sha, commit.meta);
                }
                None => {
                    let _ = writeln!(out, "#{id} {} {}", commit.sha, commit.meta);
                }
            }
        }
        out.push_str("---\n");

        let mut i = 0;
        while i < slice.len() {
            let commit_id = slice[i].commit_id;
            let mut j = i + 1;
            while j < slice.len()
                && slice[j].commit_id == commit_id
                && slice[j].lineno == slice[j - 1].lineno + 1
            {
                j += 1;
            }
            if j == i + 1 {
                let entry = &slice[i];
                match &entry.orig_line {
                    Some(orig) => {
                        let _ =
                            writeln!(out, "#{commit_id} {orig}->{}|{}", entry.lineno, entry.code);
                    }
                    None => {
                        let _ = writeln!(out, "#{commit_id} {}|{}", entry.lineno, entry.code);
                    }
                }
            } else {
                let _ = writeln!(
                    out,
                    "#{commit_id} L{}-{}",
                    slice[i].lineno,
                    slice[j - 1].lineno
                );
                for entry in &slice[i..j] {
                    match &entry.orig_line {
                        Some(orig) => {
                            let _ = writeln!(out, "{orig}->{}|{}", entry.lineno, entry.code);
                        }
                        None => {
                            let _ = writeln!(out, "{}|{}", entry.lineno, entry.code);
                        }
                    }
                }
            }
            i = j;
        }

        if count < self.entries.len() {
            let rem = self.entries.len() - count;
            let extra_commits = self.commits.len().saturating_sub(used_count);
            let from = self.entries[count].raw_line;
            let to = self.entries.last().map_or(from, |e| e.raw_line);
            if extra_commits > 0 {
                let _ = writeln!(
                    out,
                    "+{} (+{}) {}",
                    plural(rem, "more line", "more lines"),
                    plural(extra_commits, "other commit", "other commits"),
                    line_range_tag(from, to)
                );
            } else {
                let _ = writeln!(
                    out,
                    "+{} {}",
                    plural(rem, "more line", "more lines"),
                    line_range_tag(from, to)
                );
            }
        }
        out
    }

    fn finish(self, budget: usize) -> Option<String> {
        if self.unknown || self.entries.is_empty() {
            return None;
        }
        let full = self.render_prefix(self.entries.len());
        if full.len() <= budget {
            let over_budget = self.bytes > budget;
            let compact_all = self.entries.len() >= 4 && full.len() * 4 <= self.bytes * 3;
            if (over_budget || compact_all) && full.len() < self.bytes {
                return Some(full);
            }
            return None;
        }
        if self.entries.len() == 1 {
            return None;
        }
        // Binary-search the maximum prefix of blame lines that fits within `budget`.
        let mut lo = 1usize;
        let mut hi = self.entries.len() - 1;
        let mut best: Option<String> = None;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let candidate = self.render_prefix(mid);
            if candidate.len() <= budget {
                best = Some(candidate);
                lo = mid + 1;
            } else {
                if mid == 1 {
                    break;
                }
                hi = mid - 1;
            }
        }
        best.filter(|out| out.len() < self.bytes)
    }
}

struct ParsedBlameLine<'a> {
    sha: &'a str,
    orig_file: Option<&'a str>,
    orig_line: Option<&'a str>,
    meta: String,
    lineno: usize,
    code: &'a str,
}

fn parse_blame_line(line: &str) -> Option<ParsedBlameLine<'_>> {
    let (sha, after_sha) = line.split_once(char::is_whitespace)?;
    let hex = sha.strip_prefix('^').unwrap_or(sha);
    if !(4..=64).contains(&hex.len()) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rest = after_sha.trim_start();
    let (extra, meta_start) = if let Some(after_open) = rest.strip_prefix('(') {
        ("", after_open)
    } else {
        let (before, after_open) = rest.split_once(" (")?;
        (before.trim(), after_open)
    };
    let (orig_file, orig_line) = if extra.is_empty() {
        (None, None)
    } else if let Some((head, tail)) = extra.rsplit_once(char::is_whitespace)
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        let file = head.trim();
        ((!file.is_empty()).then_some(file), Some(tail))
    } else if extra.bytes().all(|b| b.is_ascii_digit()) {
        (None, Some(extra))
    } else {
        (Some(extra), None)
    };

    for (pos, ch) in meta_start.char_indices() {
        if ch != ')' {
            continue;
        }
        let after_close = &meta_start[pos + 1..];
        if !after_close.is_empty() && !after_close.starts_with(' ') {
            continue;
        }
        let inside = &meta_start[..pos];
        let Some((meta_raw, lineno_str)) = inside.rsplit_once(char::is_whitespace) else {
            continue;
        };
        if lineno_str.is_empty() || !lineno_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let mut meta = String::with_capacity(meta_raw.len());
        for (idx, word) in meta_raw.split_whitespace().enumerate() {
            if idx > 0 {
                meta.push(' ');
            }
            meta.push_str(word);
        }
        if meta.is_empty() {
            continue;
        }
        let lineno = lineno_str.parse::<usize>().ok()?;
        let code = after_close.strip_prefix(' ').unwrap_or(after_close);
        return Some(ParsedBlameLine {
            sha,
            orig_file,
            orig_line,
            meta,
            lineno,
            code,
        });
    }
    None
}

fn blame_display(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if matches!(
            arg,
            "-L" | "-S" | "--ignore-rev" | "--ignore-revs-file" | "--since"
        ) {
            let _ = iter.next();
            continue;
        }
        if arg.starts_with("-L")
            || arg.starts_with("-S")
            || arg.starts_with("-C")
            || arg.starts_with("-M")
        {
            continue;
        }
        if arg.starts_with("--") {
            let flag = arg.split_once('=').map_or(arg, |(k, _)| k);
            if matches!(
                flag,
                "--porcelain"
                    | "--line-porcelain"
                    | "--incremental"
                    | "--raw"
                    | "--null"
                    | "--output"
                    | "--ext-diff"
                    | "--textconv"
                    | "--contents"
                    | "--score-debug"
                    | "--show-stats"
                    | "--help"
            ) {
                return false;
            }
            continue;
        }
        if let Some(short) = arg.strip_prefix('-').filter(|s| !s.is_empty())
            && short.chars().any(|c| matches!(c, 'p' | 's' | 'z' | 'h'))
        {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// git worktree list
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum WorktreeState {
    Branch(String),
    Detached,
    Bare,
    Error,
}

struct WorktreeEntry {
    path: String,
    sha: String,
    state: WorktreeState,
    locked: bool,
    prunable: bool,
    lock_reason: Option<String>,
    prune_reason: Option<String>,
    first_line: usize,
    last_line: usize,
}

impl WorktreeEntry {
    /// Priority tier for pinning unusual worktree states ahead of normal branches.
    /// `None` denotes a normal branch worktree.
    fn notable_tier(&self) -> Option<u8> {
        if matches!(self.state, WorktreeState::Error) {
            Some(0)
        } else if self.prunable {
            Some(1)
        } else if self.locked {
            Some(2)
        } else if matches!(self.state, WorktreeState::Detached) {
            Some(3)
        } else if matches!(self.state, WorktreeState::Bare) {
            Some(4)
        } else {
            None
        }
    }

    fn format_with_path(&self, display_path: &str, indent: &str) -> String {
        let mut out = String::with_capacity(display_path.len() + 64);
        out.push_str(indent);
        out.push_str(display_path);
        match &self.state {
            WorktreeState::Branch(branch) => {
                let short = &self.sha[..self.sha.len().min(7)];
                let _ = write!(out, " {short} [{branch}]");
            }
            WorktreeState::Detached => {
                let short = &self.sha[..self.sha.len().min(7)];
                let _ = write!(out, " {short} (detached HEAD)");
            }
            WorktreeState::Bare => out.push_str(" (bare)"),
            WorktreeState::Error => out.push_str(" (error)"),
        }
        if self.locked {
            match &self.lock_reason {
                Some(reason) => {
                    let _ = write!(out, " locked: {reason}");
                }
                None => out.push_str(" locked"),
            }
        }
        if self.prunable {
            match &self.prune_reason {
                Some(reason) => {
                    let _ = write!(out, " prunable: {reason}");
                }
                None => out.push_str(" prunable"),
            }
        }
        let _ = writeln!(out, " {}", line_range_tag(self.first_line, self.last_line));
        out
    }
}

/// Compact `git worktree list` view that hoists shared directory prefixes,
/// strips wide column padding, pins unusual states (`prunable`, `locked`,
/// `(detached HEAD)`, `(bare)`, `(error)`), groups shared worktree directories,
/// and folds excess entries within `budget` with exact `[stdout:A-B]` links.
pub struct Worktree {
    entries: Vec<WorktreeEntry>,
    bytes: usize,
    unknown: bool,
}

impl Worktree {
    fn new(args: &[&str]) -> Option<Self> {
        let ["list", rest @ ..] = args else {
            return None;
        };
        if !worktree_list_display(rest) {
            return None;
        }
        Some(Self {
            entries: Vec::new(),
            bytes: 0,
            unknown: false,
        })
    }

    fn observe(&mut self, text: &str, n: usize) {
        self.bytes += text.len();
        if self.unknown {
            return;
        }
        let line = text.trim_end_matches(['\n', '\r']);
        if line.is_empty() {
            return;
        }
        // `git worktree list -v` prints indented reason lines (`\tlocked: ...`, `\tprunable: ...`).
        if let Some(note) = line.strip_prefix('\t') {
            let Some(last) = self.entries.last_mut() else {
                self.unknown = true;
                return;
            };
            last.last_line = n;
            let trimmed = note.trim();
            if let Some(reason) = trimmed.strip_prefix("locked:") {
                last.locked = true;
                let r = reason.trim();
                if !r.is_empty() {
                    last.lock_reason = Some(r.to_owned());
                }
            } else if trimmed == "locked" {
                last.locked = true;
            } else if let Some(reason) = trimmed.strip_prefix("prunable:") {
                last.prunable = true;
                let r = reason.trim();
                if !r.is_empty() {
                    last.prune_reason = Some(r.to_owned());
                }
            } else if trimmed == "prunable" {
                last.prunable = true;
            } else {
                self.unknown = true;
            }
            return;
        }
        let Some(entry) = parse_worktree_line(line, n) else {
            self.unknown = true;
            return;
        };
        self.entries.push(entry);
    }

    fn finish(self, budget: usize) -> Option<String> {
        if self.unknown || self.entries.is_empty() {
            return None;
        }
        let total = self.entries.len();
        let prunable_count = self.entries.iter().filter(|e| e.prunable).count();
        let locked_count = self.entries.iter().filter(|e| e.locked).count();
        let detached_count = self
            .entries
            .iter()
            .filter(|e| matches!(e.state, WorktreeState::Detached))
            .count();
        let bare_count = self
            .entries
            .iter()
            .filter(|e| matches!(e.state, WorktreeState::Bare))
            .count();
        let error_count = self
            .entries
            .iter()
            .filter(|e| matches!(e.state, WorktreeState::Error))
            .count();

        let base_prefix = common_worktree_prefix(&self.entries);

        let mut out = String::with_capacity(budget.min(self.bytes));
        let _ = write!(out, "{}", plural(total, "worktree", "worktrees"));
        let mut stats: Vec<String> = Vec::new();
        if error_count > 0 {
            stats.push(format!("{error_count} error"));
        }
        if prunable_count > 0 {
            stats.push(format!("{prunable_count} prunable"));
        }
        if locked_count > 0 {
            stats.push(format!("{locked_count} locked"));
        }
        if detached_count > 0 {
            stats.push(format!("{detached_count} detached"));
        }
        if bare_count > 0 {
            stats.push(format!("{bare_count} bare"));
        }
        if !stats.is_empty() {
            let _ = write!(out, " ({})", stats.join(", "));
        }
        if let Some(ref prefix) = base_prefix {
            let _ = write!(out, " · base: {prefix}");
        }
        out.push('\n');
        if out.len() >= budget {
            return None;
        }

        fn rel_path<'a>(path: &'a str, base_prefix: Option<&str>) -> &'a str {
            let Some(prefix) = base_prefix else {
                return path;
            };
            let trimmed = prefix.trim_end_matches('/');
            if path == trimmed {
                "."
            } else {
                path.strip_prefix(prefix).unwrap_or(path)
            }
        }
        let base_ref = base_prefix.as_deref();

        let mut notable: Vec<(u8, usize)> = Vec::new();
        let mut primary: Option<usize> = None;
        let mut normal: Vec<usize> = Vec::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            if let Some(tier) = entry.notable_tier() {
                notable.push((tier, idx));
            } else if idx == 0 {
                primary = Some(idx);
            } else {
                normal.push(idx);
            }
        }
        notable.sort_by_key(|&(tier, idx)| (tier, self.entries[idx].first_line));

        // 1. Pin unusual states first (error -> prunable -> locked -> detached -> bare).
        let mut omitted_notable: Vec<usize> = Vec::new();
        let normal_total = usize::from(primary.is_some()) + normal.len();
        let tail_reserve = if normal_total > 0 { 56 } else { 0 };
        for (pos, &(_, idx)) in notable.iter().enumerate() {
            let entry = &self.entries[idx];
            let line = entry.format_with_path(rel_path(&entry.path, base_ref), "");
            let more_notable = pos + 1 < notable.len();
            let reserve = tail_reserve + if more_notable { 56 } else { 0 };
            if out.len() + line.len() + reserve <= budget {
                out.push_str(&line);
            } else {
                omitted_notable.extend(notable[pos..].iter().map(|&(_, i)| i));
                break;
            }
        }
        if !omitted_notable.is_empty() {
            let first = omitted_notable
                .iter()
                .map(|&i| self.entries[i].first_line)
                .min()
                .unwrap_or(1);
            let last = omitted_notable
                .iter()
                .map(|&i| self.entries[i].last_line)
                .max()
                .unwrap_or(first);
            let summary = format!(
                "+{} {}\n",
                plural(
                    omitted_notable.len(),
                    "more notable worktree",
                    "more notable worktrees"
                ),
                line_range_tag(first, last)
            );
            if out.len() + summary.len() <= budget {
                out.push_str(&summary);
            }
        }

        // 2. Primary checkout (if normal) + remaining normal worktrees.
        let mut omitted_normal: Vec<usize> = Vec::new();
        if let Some(idx) = primary {
            let entry = &self.entries[idx];
            let line = entry.format_with_path(rel_path(&entry.path, base_ref), "");
            let reserve = if !normal.is_empty() { 56 } else { 0 };
            if out.len() + line.len() + reserve <= budget {
                out.push_str(&line);
            } else {
                omitted_normal.push(idx);
            }
        }

        // Group normal worktrees that share a long parent directory (`>= 12` bytes, `>= 2` entries).
        let mut dir_counts: HashMap<&str, usize> = HashMap::new();
        for &idx in &normal {
            let rel = rel_path(&self.entries[idx].path, base_ref);
            if let Some((parent, _)) = rel.rsplit_once('/')
                && parent.len() + 1 >= 12
            {
                *dir_counts.entry(parent).or_insert(0) += 1;
            }
        }

        // Preserve first-seen order while clustering entries belonging to grouped directories.
        let mut grouped_done: HashMap<&str, bool> = HashMap::new();
        let mut pos = 0usize;
        while pos < normal.len() {
            let idx = normal[pos];
            let rel = rel_path(&self.entries[idx].path, base_ref);
            if let Some((parent, _)) = rel.rsplit_once('/')
                && dir_counts.get(parent).copied().unwrap_or(0) >= 2
            {
                if grouped_done.insert(parent, true).is_some() {
                    pos += 1;
                    continue;
                }
                let members: Vec<usize> = normal[pos..]
                    .iter()
                    .copied()
                    .filter(|&i| {
                        rel_path(&self.entries[i].path, base_ref)
                            .rsplit_once('/')
                            .is_some_and(|(p, _)| p == parent)
                    })
                    .collect();
                let group_header = format!("{parent}/ ({}):\n", members.len());
                let remaining_outside = normal
                    .iter()
                    .filter(|&&i| {
                        let r = rel_path(&self.entries[i].path, base_ref);
                        match r.rsplit_once('/') {
                            Some((p, _)) if dir_counts.get(p).copied().unwrap_or(0) >= 2 => {
                                !grouped_done.contains_key(p)
                            }
                            _ => i > idx,
                        }
                    })
                    .count();
                let first_member = &self.entries[members[0]];
                let first_rel = rel_path(&first_member.path, base_ref);
                let first_leaf = first_rel
                    .rsplit_once('/')
                    .map_or(first_rel, |(_, leaf)| leaf);
                let first_line = first_member.format_with_path(first_leaf, "  ");
                let min_reserve = if members.len() > 1 || remaining_outside > 0 {
                    56
                } else {
                    0
                };
                if out.len() + group_header.len() + first_line.len() + min_reserve > budget {
                    omitted_normal.extend(members);
                    pos += 1;
                    continue;
                }
                out.push_str(&group_header);
                for (m_pos, &m_idx) in members.iter().enumerate() {
                    let entry = &self.entries[m_idx];
                    let entry_rel = rel_path(&entry.path, base_ref);
                    let leaf = entry_rel.rsplit_once('/').map_or(entry_rel, |(_, l)| l);
                    let line = entry.format_with_path(leaf, "  ");
                    let has_more = m_pos + 1 < members.len() || remaining_outside > 0;
                    let reserve = if has_more { 56 } else { 0 };
                    if out.len() + line.len() + reserve <= budget {
                        out.push_str(&line);
                    } else {
                        omitted_normal.extend(&members[m_pos..]);
                        break;
                    }
                }
            } else {
                let entry = &self.entries[idx];
                let line = entry.format_with_path(rel, "");
                let has_more = pos + 1 < normal.len();
                let reserve = if has_more { 56 } else { 0 };
                if out.len() + line.len() + reserve <= budget {
                    out.push_str(&line);
                } else {
                    omitted_normal.push(idx);
                }
            }
            pos += 1;
        }

        if !omitted_normal.is_empty() {
            let first = omitted_normal
                .iter()
                .map(|&i| self.entries[i].first_line)
                .min()
                .unwrap_or(1);
            let last = omitted_normal
                .iter()
                .map(|&i| self.entries[i].last_line)
                .max()
                .unwrap_or(first);
            let footer = format!(
                "+{} {}\n",
                plural(omitted_normal.len(), "more worktree", "more worktrees"),
                line_range_tag(first, last)
            );
            if out.len() + footer.len() <= budget {
                out.push_str(&footer);
            } else {
                return None;
            }
        }

        (out.len() <= budget && out.len() < self.bytes).then_some(out)
    }
}

fn worktree_list_display(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        match arg {
            "-v" | "--verbose" | "--no-verbose" | "--no-porcelain" | "--no-expire" => {}
            _ => {
                let (flag, inline) = arg
                    .split_once('=')
                    .map_or((arg, None), |(f, v)| (f, Some(v)));
                if flag == "--expire" {
                    let val = inline.or_else(|| iter.next());
                    if val.is_none_or(|v| v.is_empty() || v.starts_with('-')) {
                        return false;
                    }
                } else {
                    return false;
                }
            }
        }
    }
    true
}

fn parse_worktree_line(line: &str, n: usize) -> Option<WorktreeEntry> {
    let mut rest = line.trim_end();
    if rest.is_empty() {
        return None;
    }
    let mut locked = false;
    let mut prunable = false;
    loop {
        if let Some(before) = rest.strip_suffix(" prunable") {
            prunable = true;
            rest = before.trim_end();
        } else if let Some(before) = rest.strip_suffix(" locked") {
            locked = true;
            rest = before.trim_end();
        } else {
            break;
        }
    }
    if let Some(before) = rest.strip_suffix("(bare)") {
        if !before.ends_with(char::is_whitespace) {
            return None;
        }
        let path = before.trim_end();
        if path.is_empty() {
            return None;
        }
        return Some(WorktreeEntry {
            path: path.to_owned(),
            sha: String::new(),
            state: WorktreeState::Bare,
            locked,
            prunable,
            lock_reason: None,
            prune_reason: None,
            first_line: n,
            last_line: n,
        });
    }
    if let Some(before) = rest.strip_suffix("(error)") {
        if !before.ends_with(char::is_whitespace) {
            return None;
        }
        let path = before.trim_end();
        if path.is_empty() {
            return None;
        }
        return Some(WorktreeEntry {
            path: path.to_owned(),
            sha: String::new(),
            state: WorktreeState::Error,
            locked,
            prunable,
            lock_reason: None,
            prune_reason: None,
            first_line: n,
            last_line: n,
        });
    }
    let (before_state, state) = if let Some(before) = rest.strip_suffix("(detached HEAD)") {
        if !before.ends_with(char::is_whitespace) {
            return None;
        }
        (before.trim_end(), WorktreeState::Detached)
    } else if let Some(inner_tail) = rest.strip_suffix(']') {
        let open = inner_tail.rfind('[')?;
        let branch = &inner_tail[open + 1..];
        let before = &inner_tail[..open];
        if branch.is_empty() || !before.ends_with(char::is_whitespace) {
            return None;
        }
        (before.trim_end(), WorktreeState::Branch(branch.to_owned()))
    } else {
        return None;
    };

    let (before_sha, sha) = before_state.rsplit_once(char::is_whitespace)?;
    if !(7..=64).contains(&sha.len()) || !is_lower_hex(sha) {
        return None;
    }
    let path = before_sha.trim_end();
    if path.is_empty() {
        return None;
    }
    Some(WorktreeEntry {
        path: path.to_owned(),
        sha: sha.to_owned(),
        state,
        locked,
        prunable,
        lock_reason: None,
        prune_reason: None,
        first_line: n,
        last_line: n,
    })
}

/// Longest directory-boundary path prefix shared by all worktrees, returned
/// only when hoisting `base: <prefix>\n` strictly saves bytes.
fn common_worktree_prefix(entries: &[WorktreeEntry]) -> Option<String> {
    if entries.len() < 2 {
        return None;
    }
    let mut common: Vec<&str> = entries[0].path.split('/').collect();
    for entry in &entries[1..] {
        let parts: Vec<&str> = entry.path.split('/').collect();
        let shared = common
            .iter()
            .zip(parts.iter())
            .take_while(|(a, b)| a == b)
            .count();
        common.truncate(shared);
        if common.is_empty() {
            return None;
        }
    }
    // Never hoist bare `/` or empty prefix; require at least one real segment.
    let non_empty_segments = common.iter().filter(|s| !s.is_empty()).count();
    if non_empty_segments == 0 {
        return None;
    }
    let mut prefix = common.join("/");
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    if prefix.len() >= 8 && prefix.len() * (entries.len() - 1) > "base: \n".len() {
        Some(prefix)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// git submodule status
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmoduleState {
    Conflicted,
    Dirty,
    Uninitialized,
    Clean,
}

impl SubmoduleState {
    fn prefix(self) -> char {
        match self {
            Self::Conflicted => 'U',
            Self::Dirty => '+',
            Self::Uninitialized => '-',
            Self::Clean => ' ',
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Conflicted => 0,
            Self::Dirty => 1,
            Self::Uninitialized => 2,
            Self::Clean => 3,
        }
    }
}

struct SubmoduleEntry {
    state: SubmoduleState,
    sha: String,
    path: String,
    describe: Option<String>,
    line: usize,
}

impl SubmoduleEntry {
    fn format_line(&self) -> String {
        let short = &self.sha[..self.sha.len().min(7)];
        match &self.describe {
            Some(desc) => format!(
                "{}{short} {} ({desc}) [stdout:{}]\n",
                self.state.prefix(),
                self.path,
                self.line
            ),
            None => format!(
                "{}{short} {} [stdout:{}]\n",
                self.state.prefix(),
                self.path,
                self.line
            ),
        }
    }
}

/// Compact `git submodule status` view that summarizes per-state counts, pins
/// all non-clean (`U`, `+`, `-`) submodules first with 7-char SHAs and exact
/// `[stdout:N]` pointers, and folds excess clean submodules within `budget`.
pub struct Submodule {
    entries: Vec<SubmoduleEntry>,
    bytes: usize,
    unknown: bool,
}

impl Submodule {
    fn new(args: &[&str]) -> Option<Self> {
        let ["status", rest @ ..] = args else {
            return None;
        };
        if !submodule_status_display(rest) {
            return None;
        }
        Some(Self {
            entries: Vec::new(),
            bytes: 0,
            unknown: false,
        })
    }

    fn observe(&mut self, text: &str, n: usize) {
        self.bytes += text.len();
        if self.unknown {
            return;
        }
        let line = text.trim_end_matches(['\n', '\r']);
        if line.is_empty() {
            return;
        }
        let Some(entry) = parse_submodule_line(line, n) else {
            self.unknown = true;
            return;
        };
        self.entries.push(entry);
    }

    fn finish(self, budget: usize) -> Option<String> {
        if self.unknown || self.entries.is_empty() {
            return None;
        }
        let total = self.entries.len();
        let conflicted = self
            .entries
            .iter()
            .filter(|e| e.state == SubmoduleState::Conflicted)
            .count();
        let dirty = self
            .entries
            .iter()
            .filter(|e| e.state == SubmoduleState::Dirty)
            .count();
        let uninit = self
            .entries
            .iter()
            .filter(|e| e.state == SubmoduleState::Uninitialized)
            .count();
        let clean_count = self
            .entries
            .iter()
            .filter(|e| e.state == SubmoduleState::Clean)
            .count();

        let mut parts: Vec<String> = Vec::with_capacity(4);
        if conflicted > 0 {
            parts.push(format!("{conflicted} conflicted (U)"));
        }
        if dirty > 0 {
            parts.push(format!("{dirty} dirty (+)"));
        }
        if uninit > 0 {
            parts.push(format!("{uninit} uninitialized (-)"));
        }
        if clean_count > 0 || parts.is_empty() {
            parts.push(format!("{clean_count} clean"));
        }

        let mut out = String::with_capacity(budget.min(self.bytes));
        let _ = writeln!(
            out,
            "{}: {}",
            plural(total, "submodule", "submodules"),
            parts.join(", ")
        );
        if out.len() >= budget {
            return None;
        }

        let mut non_clean: Vec<&SubmoduleEntry> = self
            .entries
            .iter()
            .filter(|e| e.state != SubmoduleState::Clean)
            .collect();
        non_clean.sort_by_key(|e| (e.state.rank(), e.line));

        let clean: Vec<&SubmoduleEntry> = self
            .entries
            .iter()
            .filter(|e| e.state == SubmoduleState::Clean)
            .collect();

        let clean_reserve = if clean.is_empty() { 0 } else { 56 };
        let mut shown_non_clean = 0usize;
        for (pos, entry) in non_clean.iter().enumerate() {
            let line = entry.format_line();
            let more_nc = pos + 1 < non_clean.len();
            let reserve = clean_reserve + if more_nc { 56 } else { 0 };
            if out.len() + line.len() + reserve <= budget {
                out.push_str(&line);
                shown_non_clean += 1;
            } else {
                break;
            }
        }
        if shown_non_clean < non_clean.len() {
            let rest = &non_clean[shown_non_clean..];
            let first = rest.iter().map(|e| e.line).min().unwrap_or(1);
            let last = rest.iter().map(|e| e.line).max().unwrap_or(first);
            let summary = format!(
                "+{} {}\n",
                plural(
                    rest.len(),
                    "more non-clean submodule",
                    "more non-clean submodules"
                ),
                line_range_tag(first, last)
            );
            if out.len() + summary.len() <= budget {
                out.push_str(&summary);
            }
        }

        let mut shown_clean = 0usize;
        for (pos, entry) in clean.iter().enumerate() {
            let line = entry.format_line();
            let has_more = pos + 1 < clean.len();
            let reserve = if has_more { 56 } else { 0 };
            if out.len() + line.len() + reserve <= budget {
                out.push_str(&line);
                shown_clean += 1;
            } else {
                break;
            }
        }
        if shown_clean < clean.len() {
            let rest = &clean[shown_clean..];
            let first = rest.iter().map(|e| e.line).min().unwrap_or(1);
            let last = rest.iter().map(|e| e.line).max().unwrap_or(first);
            let footer = format!(
                "+{} {}\n",
                plural(rest.len(), "more clean submodule", "more clean submodules"),
                line_range_tag(first, last)
            );
            if out.len() + footer.len() <= budget {
                out.push_str(&footer);
            } else {
                return None;
            }
        }

        (out.len() <= budget && out.len() < self.bytes).then_some(out)
    }
}

fn submodule_status_display(args: &[&str]) -> bool {
    let mut after_double_dash = false;
    for &arg in args {
        if after_double_dash {
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        match arg {
            "--cached" | "--recursive" => {}
            word if word.starts_with('-') => return false,
            _ => {}
        }
    }
    true
}

fn parse_submodule_line(line: &str, n: usize) -> Option<SubmoduleEntry> {
    let first = line.as_bytes().first().copied()?;
    let state = match first {
        b' ' => SubmoduleState::Clean,
        b'+' => SubmoduleState::Dirty,
        b'-' => SubmoduleState::Uninitialized,
        b'U' => SubmoduleState::Conflicted,
        _ => return None,
    };
    let rest = &line[1..];
    let (sha, after_sha) = rest.split_once(' ')?;
    if !(7..=64).contains(&sha.len()) || !is_lower_hex(sha) {
        return None;
    }
    let after_sha = after_sha.trim_end();
    if after_sha.is_empty() {
        return None;
    }
    let (path, describe) = if let Some((p, tail)) = after_sha.rsplit_once(" (")
        && let Some(desc) = tail.strip_suffix(')')
        && !p.is_empty()
        && !desc.is_empty()
        && !desc.contains(char::is_whitespace)
    {
        (p, Some(desc.to_owned()))
    } else {
        (after_sha, None)
    };
    Some(SubmoduleEntry {
        state,
        sha: sha.to_owned(),
        path: path.to_owned(),
        describe,
        line: n,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(command: &str, output: &str, budget: usize) -> Option<String> {
        let words: Vec<&str> = command.split(' ').collect();
        let mut view = View::select(&words, budget)?;
        for (index, line) in output.split_inclusive('\n').enumerate() {
            view.observe(line, index + 1);
        }
        view.finish(budget)
    }

    fn oneline(count: usize) -> String {
        (0..count)
            .rev()
            .map(|i| format!("{:07x} commit number {i}\n", 0xabc0000 + i))
            .collect()
    }

    #[test]
    fn selects_display_logs_and_statuses_only() {
        let selected = |command: &str| {
            let words: Vec<&str> = command.split(' ').collect();
            View::select(&words, 2048).is_some()
        };
        for command in [
            "git log",
            "git log --oneline",
            "git --no-pager log -n 50 main..HEAD -- src",
            "git -C repo --no-optional-locks log --stat",
            "git log --format=%h·%s --reverse",
            "git status",
            "git status -sb",
            "git status --short --branch -uall",
            "git --no-optional-locks status",
            "git branch",
            "git branch -a",
            "git branch -vv",
            "git branch -avv",
            "git branch -r --sort=-committerdate",
            "git branch --merged main",
            "git branch --list feat/*",
            "git tag",
            "git tag -l v1.*",
            "git tag -n",
            "git tag -n3",
            "git tag --sort=-v:refname",
            "git stash list",
            "git stash list -n 20",
            "git reflog",
            "git reflog show main",
            "git blame src/main.rs",
            "git blame -L 1,50 -w src/main.rs",
            "git --no-pager blame --date=short src/main.rs",
            "git worktree list",
            "git worktree list -v",
            "git worktree list --verbose --expire=2.weeks.ago",
            "git --no-pager worktree list",
            "git submodule status",
            "git submodule status --cached --recursive",
            "git submodule status -- libs/core",
            "git -C repo submodule status",
        ] {
            assert!(selected(command), "{command}");
        }
        for command in [
            "git worktree list --porcelain",
            "git worktree list --porcelain -z",
            "git worktree list -z",
            "git worktree list --help",
            "git worktree list extra",
            "git worktree add ../wt main",
            "git submodule status --quiet",
            "git submodule status -q",
            "git submodule status --help",
            "git submodule status --porcelain",
            "git submodule update --init",
            "git blame --porcelain src/main.rs",
            "git blame --line-porcelain src/main.rs",
            "git blame --incremental src/main.rs",
            "git blame -p src/main.rs",
            "git blame --raw src/main.rs",
            "git log -p",
            "git log --patch",
            "git log -U1",
            "git log --graph --oneline",
            "git log -z",
            "git log --oneline --stat",
            "git log --format=%h%n%b",
            "git log --pretty=email",
            "git log --pretty=myalias",
            "git log -L1,2:src/main.rs",
            "git log --oneline --word-diff",
            "git log --color-words",
            "git log --binary",
            "git log --format={\"h\":\"%h\"}",
            "git status --porcelain",
            "git status --porcelain=v2",
            "git status -z",
            "git status -sz",
            "git status -v",
            "git status --column",
            "git branch new-branch",
            "git branch -d old",
            "git branch -D old",
            "git branch -m old new",
            "git branch --format=%(refname:short)",
            "git branch --column",
            "git branch --show-current",
            "git tag v1.0.0",
            "git tag -a v1.0.0 -m release",
            "git tag -d v1.0.0",
            "git tag --format=%(refname:short)",
            "git tag --column",
            "git stash",
            "git stash push",
            "git stash pop",
            "git stash list -p",
            "git stash list --stat",
            "git stash list --format=%gd",
            "git reflog expire --all",
            "git show",
            "git -x log",
            "cat log",
        ] {
            assert!(!selected(command), "{command}");
        }
    }

    #[test]
    fn a_log_that_fits_stays_as_it_is() {
        assert_eq!(view("git log --oneline", &oneline(10), 2048), None);
    }

    #[test]
    fn a_long_log_keeps_its_newest_commits_and_counts_the_rest() {
        let log = oneline(200);
        let report = view("git log --oneline", &log, 1024).unwrap();
        assert!(report.len() <= 1024, "{report}");
        let lines: Vec<&str> = report.lines().collect();
        let kept = lines.len() - 1;
        assert_eq!(lines[..kept], log.lines().collect::<Vec<_>>()[..kept]);
        assert_eq!(
            lines[kept],
            format!("+{} older commits [stdout:{}-200]", 200 - kept, kept + 1)
        );
    }

    #[test]
    fn a_reversed_log_keeps_its_newest_commits_at_the_end() {
        let log: String = oneline(200)
            .lines()
            .rev()
            .map(|l| format!("{l}\n"))
            .collect();
        let report = view("git log --oneline --reverse", &log, 1024).unwrap();
        let lines: Vec<&str> = report.lines().collect();
        let kept = lines.len() - 1;
        let first = 200 - kept + 1;
        assert_eq!(
            lines[0],
            format!("+{} older commits [stdout:1-{}]", 200 - kept, first - 1)
        );
        assert_eq!(lines[1..], log.lines().collect::<Vec<_>>()[first - 1..]);
    }

    #[test]
    fn a_full_log_compacts_commits_and_cuts_between_them() {
        let log: String = (0..40)
            .rev()
            .map(|i| {
                format!(
                    "commit {:040x}\nAuthor: Alice Smith <alice@example.com>\nDate:   Mon Nov 2 10:00:00 2026 +0000\n\n    change {i}\n\n    body line\n",
                    i + 1
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let report = view("git log", &log, 1000).unwrap();
        assert!(report.len() <= 1000, "{report}");
        let lines: Vec<&str> = report.lines().collect();
        let kept = lines.len() - 1;
        assert!(
            kept >= 10,
            "expected >=10 compact commits in 1000B, got {kept}:\n{report}"
        );
        assert!(
            lines[0].starts_with("0000000 2026-11-02 Alice Smith: change 39 [stdout:1-7]"),
            "{}",
            lines[0]
        );
        let footer = lines[kept];
        let total = log.lines().count();
        let expected_from = kept * 8 + 1;
        assert_eq!(
            footer,
            format!(
                "+{} older commits [stdout:{expected_from}-{total}]",
                40 - kept
            )
        );
        let next = log.lines().nth(expected_from - 1).unwrap();
        assert!(next.starts_with("commit "), "{next}");
    }

    #[test]
    fn a_stat_log_keeps_verbatim_commits_and_cuts_between_them() {
        let log: String = (0..40)
            .rev()
            .map(|i| {
                format!(
                    "commit {:040x}\nAuthor: A <a@example.com>\nDate:   Mon Nov 2 10:00:00 2026 +0000\n\n    change {i}\n\n src/lib.rs | 2 +-\n 1 file changed, 1 insertion(+), 1 deletion(-)\n",
                    i + 1
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let report = view("git log --stat", &log, 1000).unwrap();
        let commits = report.matches("\ncommit ").count() + 1;
        let shown = report.lines().count() - 1;
        let total = log.lines().count();
        assert!(report.starts_with("commit "), "{report}");
        assert!(
            report.ends_with(&format!(
                "+{} older commits [stdout:{}-{total}]\n",
                40 - commits,
                shown + 1
            )),
            "{report}"
        );
        let next = log.lines().nth(shown).unwrap();
        assert!(next.starts_with("commit "), "{next}");
    }

    #[test]
    fn verbose_multiline_git_log_30_commits_achieves_high_reduction_with_decorations_and_merges() {
        let mut log = String::new();
        for i in (1..=30).rev() {
            let hash = format!("{:07x}{:033x}", 0x1a2b300 + i, i);
            let dec = if i == 30 {
                " (HEAD -> main, tag: v1.0, origin/main)"
            } else if i == 25 {
                " (tag: v0.9)"
            } else {
                ""
            };
            let _ = writeln!(log, "commit {hash}{dec}");
            if i == 29 {
                let _ = writeln!(log, "Merge: a1b2c3d e4f5a6b");
            }
            let _ = writeln!(log, "Author: Alice Developer <alice.developer@example.com>");
            let _ = writeln!(log, "Date:   Wed Nov 25 14:52:{:02} 2026 +0000", i % 60);
            log.push('\n');
            let _ = writeln!(log, "    feat(gitview): improve output handling step {i}");
            log.push('\n');
            let _ = writeln!(
                log,
                "    Detailed commit body explaining why step {i} is needed across the"
            );
            let _ = writeln!(
                log,
                "    repository, including migration notes and verification details."
            );
            if i > 1 {
                log.push('\n');
            }
        }
        // Even with a generous budget where all 30 commits fit after compaction,
        // verbose multi-line logs compact cleanly and cut >= 65% of bytes.
        let report = view("git log", &log, 16_384).unwrap();
        let raw_bytes = log.len();
        let compact_bytes = report.len();
        let reduction_pct = (raw_bytes - compact_bytes) * 100 / raw_bytes;
        assert!(
            reduction_pct >= 65,
            "expected >=65% reduction, got {reduction_pct}% ({raw_bytes} -> {compact_bytes})\n{report}"
        );
        assert_eq!(report.lines().count(), 30, "{report}");
        assert!(
            report.contains("(HEAD -> main, tag: v1.0, origin/main) 2026-11-25 Alice Developer: feat(gitview): improve output handling step 30 [stdout:1-8]"),
            "{report}"
        );
        assert!(
            report.contains("(Merge: a1b2c3d e4f5a6b) [stdout:10-18]"),
            "{report}"
        );
        assert!(report.contains("(tag: v0.9)"), "{report}");
        assert!(!report.contains("Detailed commit body"), "{report}");

        // `--reverse` preserves oldest-folded-first and newest-at-bottom.
        let report_rev = view("git log --reverse", &log, 1024).unwrap();
        assert!(report_rev.len() <= 1024, "{report_rev}");
        assert!(report_rev.starts_with("+"), "{report_rev}");
        assert!(
            report_rev.contains("older commits [stdout:1-"),
            "{report_rev}"
        );
    }

    #[test]
    fn compact_date_handles_iso_rfc_ctime_and_relative() {
        assert_eq!(compact_date("Wed Nov 25 14:52:23 2026 +0545"), "2026-11-25");
        assert_eq!(compact_date("Mon Nov 2 10:00:00 2026 +0000"), "2026-11-02");
        assert_eq!(compact_date("2026-11-25 14:52:23 +0000"), "2026-11-25");
        assert_eq!(compact_date("2026-11-25T14:52:23+05:45"), "2026-11-25");
        assert_eq!(compact_date("2026-11-25"), "2026-11-25");
        assert_eq!(
            compact_date("Wed, 25 Nov 2026 14:52:23 +0545"),
            "2026-11-25"
        );
        assert_eq!(compact_date("2 hours ago"), "2 hours ago");
    }

    #[test]
    fn compact_date_handles_multibyte_utf8_without_panicking() {
        assert_eq!(compact_date("2026-11-日"), "2026-11-日");
        assert_eq!(compact_date("2026-11-1日"), "2026-11-1日");
        assert_eq!(compact_date("2026-11-🔥"), "2026-11-🔥");
        assert_eq!(compact_date("2026-11-25日"), "2026-11-25");
    }

    #[test]
    fn a_log_in_an_unknown_format_keeps_the_preview() {
        let log = "abc\n".repeat(1000);
        assert_eq!(view("git log", &log, 512), None);
        // Every `--oneline` line starts with a commit id; a patch line does not.
        let mut log = oneline(200);
        log.insert_str(log.find('\n').unwrap() + 1, "+added line\n");
        assert_eq!(view("git log --oneline", &log, 512), None);
    }

    #[test]
    fn a_short_status_counts_and_groups_each_state() {
        let mut status = String::from("## main...origin/main [ahead 2]\n");
        status.push_str("UU src/conflict.rs\n");
        status.push_str("MM src/both.rs\n");
        status.push_str("A  src/new.rs\n");
        status.push_str("R  old.rs -> src/renamed.rs\n");
        for i in 0..80 {
            status.push_str(&format!("?? scratch/notes/file{i:03}.txt\n"));
        }
        let report = view("git status -sb", &status, 1024).unwrap();
        assert!(report.len() <= 1024);
        assert!(
            report.starts_with(
                "## main...origin/main [ahead 2]\n1 conflicted · 3 staged · 1 modified · 80 untracked\n"
            ),
            "{report}"
        );
        assert!(report.contains("staged: 3 entries"), "{report}");
        assert!(
            report.contains("conflict.rs (both modified) [stdout:2]"),
            "{report}"
        );
        assert!(
            report.contains("renamed.rs (renamed from old.rs) [stdout:5]"),
            "{report}"
        );
        assert!(report.contains("[stdout:6-85]"), "{report}");

        // `git status -sb --show-stash` (or `status.showStash = true`) prints a
        // second `## stash: N` header line before the file entries.
        let mut with_stash = String::from("## main...origin/main\n## stash: 3\n");
        for i in 0..80 {
            with_stash.push_str(&format!(" M src/file{i:03}.rs\n"));
        }
        let report = view("git status -sb --show-stash", &with_stash, 1024).unwrap();
        assert!(
            report.starts_with(
                "## main...origin/main\n## stash: 3\n0 conflicted · 0 staged · 80 modified · 0 untracked\n"
            ),
            "{report}"
        );
    }

    #[test]
    fn a_status_keeps_whole_names_that_hold_an_arrow() {
        let status = "On branch main\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n\tmodified:   notes -> old.txt\n\nno changes added to commit (use \"git add\" and/or \"git commit -a\")\n";
        let report = view("git status", status, 1024).unwrap();
        assert!(
            report.contains("./ 1: notes -> old.txt (modified) [stdout:4]"),
            "{report}"
        );

        let mut status = String::from(" M \"notes -> old.txt\"\nRM a.txt -> b.txt\n");
        for i in 0..40 {
            status.push_str(&format!("?? scratch/file{i:02}.txt\n"));
        }
        let report = view("git status -s", &status, 1024).unwrap();
        assert!(
            report.contains("./ 1: \"notes -> old.txt\" (modified) [stdout:1]"),
            "{report}"
        );
        assert!(
            report.contains("./ 1: b.txt (modified) [stdout:2]"),
            "{report}"
        );
        assert!(
            report.contains("./ 1: b.txt (renamed from a.txt) [stdout:2]"),
            "{report}"
        );
    }

    #[test]
    fn a_long_status_keeps_its_lead_and_drops_hints() {
        let mut status = String::from(
            "On branch main\nYour branch is ahead of 'origin/main' by 1 commit.\n  (use \"git push\" to publish your local commits)\n\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n\tmodified:   src/lib.rs\n\tmodified:   vendor (new commits)\n\nUntracked files:\n  (use \"git add <file>...\" to include in what will be committed)\n",
        );
        for i in 0..80 {
            status.push_str(&format!("\tlogs/run{i:03}.txt\n"));
        }
        status
            .push_str("\nno changes added to commit (use \"git add\" and/or \"git commit -a\")\n");
        let report = view("git status", &status, 1024).unwrap();
        assert!(
            report.starts_with(
                "On branch main\nYour branch is ahead of 'origin/main' by 1 commit.\n0 conflicted · 0 staged · 2 modified · 80 untracked\n"
            ),
            "{report}"
        );
        assert!(
            report.contains("vendor (modified, new commits)"),
            "{report}"
        );
        assert!(!report.contains("(use"), "{report}");
        assert!(
            report.contains("80 entries in 1 directory under logs/"),
            "{report}"
        );
    }

    #[test]
    fn large_git_status_with_conflicts_renames_hints_and_40_untracked_files() {
        let mut status = String::from(concat!(
            "On branch feat/merge-work\n",
            "Your branch and 'origin/feat/merge-work' have diverged,\n",
            "and have 2 and 3 different commits each, respectively.\n",
            "  (use \"git pull\" if you want to integrate the remote branch with yours)\n",
            "You have unmerged paths.\n",
            "  (fix conflicts and run \"git commit\")\n",
            "  (use \"git merge --abort\" to abort the merge)\n",
            "\n",
            "Changes to be committed:\n",
            "  (use \"git restore --staged <file>...\" to unstage)\n",
            "\trenamed:    src/old_auth.rs -> src/auth/session.rs\n",
            "\tnew file:   src/auth/token.rs\n",
            "\n",
            "Unmerged paths:\n",
            "  (use \"git add/rm <file>...\" as appropriate to mark resolution)\n",
            "\tboth modified:   src/api/handler.rs\n",
            "\tboth added:      src/api/routes.rs\n",
            "\tdeleted by us:   src/legacy/v1.rs\n",
            "\tdeleted by them: src/legacy/v2.rs\n",
            "\tboth modified:   src/api/auth.rs\n",
            "\tboth modified:   src/api/middleware.rs\n",
            "\tboth modified:   src/api/errors.rs\n",
            "\tboth modified:   src/api/metrics.rs\n",
            "\n",
            "Changes not staged for commit:\n",
            "  (use \"git add/rm <file>...\" to update what will be committed)\n",
            "  (use \"git restore <file>...\" to discard changes in working directory)\n",
            "\tmodified:   Cargo.toml\n",
            "\tdeleted:    docs/deprecated.md\n",
            "\n",
            "Untracked files:\n",
            "  (use \"git add <file>...\" to include in what will be committed)\n",
        ));
        for i in 0..24 {
            let _ = writeln!(status, "\tgenerated/proto/msg_{i:02}.rs");
        }
        for i in 0..16 {
            let _ = writeln!(status, "\ttmp/snapshots/snap_{i:02}.json");
        }
        status
            .push_str("\nno changes added to commit (use \"git add\" and/or \"git commit -a\")\n");

        let report = view("git status", &status, 4096).unwrap();
        let reduction_pct = (status.len() - report.len()) * 100 / status.len();
        assert!(
            reduction_pct >= 40,
            "expected >=40% reduction, got {reduction_pct}% ({} -> {})\n{report}",
            status.len(),
            report.len()
        );
        // Zero usage hints remain.
        assert!(!report.contains("(use "), "{report}");
        assert!(!report.contains("(fix conflicts"), "{report}");
        assert!(!report.contains("no changes added to commit"), "{report}");
        // Branch header + diverged status + exact counts preserved.
        assert!(report.contains("On branch feat/merge-work\n"), "{report}");
        assert!(report.contains("have diverged,"), "{report}");
        assert!(
            report.contains("8 conflicted · 2 staged · 2 modified · 40 untracked\n"),
            "{report}"
        );
        // 100% of all 8 conflicted files preserved verbatim with conflict kinds (never capped at 6!).
        for needle in [
            "handler.rs (both modified)",
            "routes.rs (both added)",
            "v1.rs (deleted by us)",
            "v2.rs (deleted by them)",
            "auth.rs (both modified)",
            "middleware.rs (both modified)",
            "errors.rs (both modified)",
            "metrics.rs (both modified)",
        ] {
            assert!(
                report.contains(needle),
                "missing conflict {needle}:\n{report}"
            );
        }
        // Renames and small sections preserved verbatim.
        assert!(
            report.contains("session.rs (renamed from src/old_auth.rs)"),
            "{report}"
        );
        assert!(report.contains("token.rs (new file)"), "{report}");
        assert!(report.contains("Cargo.toml (modified)"), "{report}");
        assert!(report.contains("deprecated.md (deleted)"), "{report}");
        // Dense untracked directories grouped cleanly with `[stdout:A-B]`.
        assert!(
            report.contains("generated/proto/ 24: msg_00.rs"),
            "{report}"
        );
        assert!(
            report.contains("tmp/snapshots/ 16: snap_00.json"),
            "{report}"
        );
    }

    #[test]
    fn large_staged_section_preserves_renames_without_double_counting() {
        let mut status = String::from(concat!(
            "On branch main\n",
            "\n",
            "Changes to be committed:\n",
            "  (use \"git restore --staged <file>...\" to unstage)\n",
            "\trenamed:    src/legacy_a.rs -> src/core/a.rs\n",
            "\trenamed:    src/legacy_b.rs -> src/core/b.rs\n",
        ));
        for i in 0..16 {
            let _ = writeln!(status, "\tmodified:   src/handlers/h{i:02}.rs");
        }
        let report = view("git status", &status, 2048).unwrap();
        assert!(
            report.contains("0 conflicted · 18 staged · 0 modified · 0 untracked\n"),
            "{report}"
        );
        assert!(
            report.contains(
                "staged: 18 entries (2 renamed, 16 entries in 1 directory under src/handlers/"
            ),
            "{report}"
        );
        assert!(
            report.contains("a.rs (renamed from src/legacy_a.rs) [stdout:5]"),
            "{report}"
        );
        assert!(
            report.contains("b.rs (renamed from src/legacy_b.rs) [stdout:6]"),
            "{report}"
        );
        assert!(report.contains("./ 16: h00.rs"), "{report}");
        assert!(!report.contains("(use "), "{report}");
    }

    #[test]
    fn git_log_single_commit_stays_verbatim_and_config_injected_lines_fall_back() {
        // Single verbose commit under budget stays verbatim so `git log -1` shows full body.
        let single = concat!(
            "commit 0000000000000000000000000000000000000001 (HEAD -> main)\n",
            "Author: Alice <a@example.com>\n",
            "Date:   Wed Nov 25 14:52:23 2026 +0000\n",
            "\n",
            "    feat: single commit\n",
            "\n",
            "    full body that agent asked to read\n",
        );
        assert_eq!(view("git log", single, 4096), None);

        // `--pretty=fuller` preserves distinct committer.
        let mut fuller = String::new();
        for i in (1..=6).rev() {
            let _ = write!(
                fuller,
                "commit {:040x}\nAuthor:     Alice <a@example.com>\nAuthorDate: Wed Nov 25 14:52:23 2026 +0000\nCommit:     Bob <b@example.com>\nCommitDate: Wed Nov 25 15:00:00 2026 +0000\n\n    subject {i}\n\n    body line {i}\n\n",
                i
            );
        }
        let report = view("git log --pretty=fuller", &fuller, 4096).unwrap();
        assert!(
            report.contains("2026-11-25 Alice (committer: Bob): subject 6 [stdout:1-9]"),
            "{report}"
        );

        // Config-injected GPG signature lines cause clean fallback to verbatim commit-boundary cut.
        let gpg_log: String = (0..30)
            .rev()
            .map(|i| {
                format!(
                    "commit {:040x}\ngpg: Signature made Wed Nov 25 14:52:23 2026 UTC\nAuthor: Alice <a@example.com>\nDate:   Wed Nov 25 14:52:23 2026 +0000\n\n    signed {i}\n",
                    i + 1
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let fallback = view("git log", &gpg_log, 1000).unwrap();
        assert!(fallback.starts_with("commit "), "{fallback}");
        assert!(fallback.contains("gpg: Signature made"), "{fallback}");
        assert!(fallback.contains("older commits [stdout:"), "{fallback}");
    }

    #[test]
    fn git_branch_local_only_vv_and_remote_only_r_compact_cleanly() {
        let mut local_vv = String::new();
        local_vv
            .push_str("  feat/synced-00                1000000 [origin/feat/synced-00] synced 0\n");
        local_vv.push_str(
            "  feat/gone-branch              1000001 [origin/feat/gone-branch: gone] merged\n",
        );
        local_vv.push_str(
            "* develop                       1000002 [origin/develop: ahead 3] active work\n",
        );
        for i in 1..25 {
            let _ = writeln!(
                local_vv,
                "  feat/synced-{i:02}                {:07x} [origin/feat/synced-{i:02}] synced {i}",
                0x2000000 + i
            );
        }
        let report = view("git branch -vv", &local_vv, 1024).unwrap();
        let pos_dev = report
            .find("* develop 1000002 [origin/develop: ahead 3]")
            .unwrap();
        let pos_gone = report
            .find("feat/gone-branch 1000001 [origin/feat/gone-branch: gone]")
            .unwrap();
        let pos_fold = report.find("local (25 other):").unwrap();
        assert!(pos_dev < pos_gone && pos_gone < pos_fold, "{report}");

        let mut remote_r = String::from("  origin/HEAD -> origin/main\n  origin/main\n");
        for i in 0..40 {
            let _ = writeln!(remote_r, "  origin/feat/branch-{i:02}");
        }
        for i in 0..8 {
            let _ = writeln!(remote_r, "  upstream/release-{i}");
        }
        let r_report = view("git branch -r", &remote_r, 512).unwrap();
        assert!(
            r_report.contains("origin/ (42 branches): HEAD -> origin/main, main,"),
            "{r_report}"
        );
        assert!(r_report.contains("upstream/ (8 branches):"), "{r_report}");
        assert!(r_report.contains("[stdout:1-42]"), "{r_report}");
        assert!(r_report.contains("[stdout:43-50]"), "{r_report}");
    }

    #[test]
    fn git_tag_multiline_annotations_fold_behind_ranges() {
        let mut tags = String::new();
        for i in 0..40 {
            let _ = writeln!(tags, "v2.{i}.0          Release 2.{i}.0 summary");
            let _ = writeln!(tags, "    Detailed changelog line 1 for v2.{i}.0");
            let _ = writeln!(tags, "    Detailed changelog line 2 for v2.{i}.0");
        }
        let report = view("git tag -n3", &tags, 1024).unwrap();
        assert!(report.len() <= 1024, "{report}");
        assert!(
            report.contains("v2.0.0 Release 2.0.0 summary [stdout:1-3]"),
            "{report}"
        );
        assert!(
            report.contains("v2.39.0 Release 2.39.0 summary [stdout:118-120]"),
            "{report}"
        );
        assert!(!report.contains("Detailed changelog line"), "{report}");
    }

    #[test]
    fn a_status_with_unknown_lines_keeps_the_preview() {
        let mut status = String::from("On branch main\n\nSubmodule changes to be committed:\n\n");
        status.push_str(&"* sub abc..def (1):\n  > change\n".repeat(100));
        assert_eq!(view("git status", &status, 512), None);
    }

    #[test]
    fn large_git_branch_vv_and_all_prioritizes_current_gone_diverged_and_groups_remotes() {
        let mut out = String::new();
        // 30 local branches with wide padding: 1 current, 1 worktree, 2 ahead/behind, 3 gone, 23 plain.
        out.push_str(
            "  feat/plain-00                      1000000 [origin/feat/plain-00] plain branch 0\n",
        );
        out.push_str(
            "  feat/stale-old-work                1000001 [origin/feat/stale-old-work: gone] old wip\n",
        );
        out.push_str(
            "  feat/plain-01                      1000002 [origin/feat/plain-01] plain branch 1\n",
        );
        out.push_str(
            "  feat/needs-pull                    1000003 [origin/feat/needs-pull: behind 4] lagging\n",
        );
        out.push_str(
            "* main                               1eee17a [origin/main: ahead 2] expand outlining\n",
        );
        out.push_str(
            "+ wt/hotfix (/tmp/wt)                2222222 [origin/wt/hotfix: ahead 1] urgent fix\n",
        );
        out.push_str(
            "  feat/abandoned-api                 1000004 [origin/feat/abandoned-api: gone] dropped pr\n",
        );
        out.push_str(
            "  feat/diverged                      1000005 [origin/feat/diverged: ahead 1, behind 3] rebase me\n",
        );
        out.push_str(
            "  feat/removed-upstream              1000006 [origin/feat/removed-upstream: gone] merged pr\n",
        );
        for i in 2..23 {
            let _ = writeln!(
                out,
                "  feat/plain-{i:02}                      {:07x} [origin/feat/plain-{i:02}] plain branch {i}",
                0x2000000 + i
            );
        }
        // 50 remote branches across origin and upstream.
        out.push_str("  remotes/origin/HEAD                -> origin/main\n");
        out.push_str("  remotes/origin/main                1eee17a expand outlining\n");
        for i in 0..43 {
            let _ = writeln!(
                out,
                "  remotes/origin/feature/topic-{i:02}    {:07x} remote topic commit {i}",
                0x3000000 + i
            );
        }
        for i in 0..5 {
            let _ = writeln!(
                out,
                "  remotes/upstream/release-{i}         {:07x} upstream release {i}",
                0x4000000 + i
            );
        }

        let report = view("git branch -avv", &out, 2048).unwrap();
        let reduction_pct = (out.len() - report.len()) * 100 / out.len();
        assert!(
            reduction_pct >= 70,
            "expected >=70% reduction, got {reduction_pct}% ({} -> {})\n{report}",
            out.len(),
            report.len()
        );
        assert!(report.len() <= 2048, "{report}");
        assert!(
            report.starts_with(
                "git branch: 80 branches (30 local, 50 remote · 1 current · 4 ahead/behind · 3 gone)\n"
            ),
            "{report}"
        );
        // Priority ordering: `* main` first, then `+ wt/hotfix`, then ahead/behind, then gone, before plain/remotes.
        let pos_main = report
            .find("* main 1eee17a [origin/main: ahead 2]")
            .unwrap();
        let pos_wt = report.find("+ wt/hotfix (/tmp/wt) 2222222").unwrap();
        let pos_behind = report
            .find("feat/needs-pull 1000003 [origin/feat/needs-pull: behind 4]")
            .unwrap();
        let pos_diverged = report
            .find("feat/diverged 1000005 [origin/feat/diverged: ahead 1, behind 3]")
            .unwrap();
        let pos_gone = report
            .find("feat/stale-old-work 1000001 [origin/feat/stale-old-work: gone]")
            .unwrap();
        let pos_local_fold = report.find("local (23 other):").unwrap();
        let pos_origin = report.find("remotes/origin/ (45 branches):").unwrap();
        let pos_upstream = report.find("remotes/upstream/ (5 branches):").unwrap();
        assert!(pos_main < pos_wt && pos_wt < pos_behind && pos_behind < pos_diverged);
        assert!(pos_diverged < pos_gone && pos_gone < pos_local_fold);
        assert!(pos_local_fold < pos_origin && pos_origin < pos_upstream);
        assert!(report.contains("HEAD -> origin/main"), "{report}");
        assert!(report.contains("[stdout:31-75]"), "{report}");
        assert!(report.contains("[stdout:76-80]"), "{report}");
    }

    #[test]
    fn large_git_tag_and_stash_list_compact_with_exact_ranges() {
        let mut tags = String::new();
        for i in 0..150 {
            let _ = writeln!(tags, "v1.{i}.0");
        }
        let report = view("git tag", &tags, 300).unwrap();
        assert!(report.len() <= 300, "{report}");
        assert!(
            report.starts_with("git tag: 150 tags\nv1.0.0\n"),
            "{report}"
        );
        assert!(report.contains("more tags [stdout:"), "{report}");
        assert!(report.ends_with("v1.149.0\n"), "{report}");

        let desc: String = (0..150).rev().map(|i| format!("v1.{i}.0\n")).collect();
        let desc_report = view("git tag --sort=-v:refname", &desc, 300).unwrap();
        assert!(desc_report.len() <= 300, "{desc_report}");
        assert!(
            desc_report.starts_with("git tag: 150 tags\nv1.149.0\n"),
            "{desc_report}"
        );
        assert!(desc_report.contains("more tags [stdout:"), "{desc_report}");

        let mut stashes = String::new();
        for i in 0..40 {
            let _ = writeln!(
                stashes,
                "stash@{{{i}}}: WIP on main: {:07x} temporary experiment {i}",
                0xabc0000 + i
            );
        }
        let stash_report = view("git stash list", &stashes, 512).unwrap();
        assert!(stash_report.len() <= 512, "{stash_report}");
        assert!(
            stash_report.starts_with("stash@{0}: WIP on main:"),
            "{stash_report}"
        );
        assert!(
            stash_report.contains("older stashes [stdout:"),
            "{stash_report}"
        );
        assert!(stash_report.ends_with("-40]\n"), "{stash_report}");
    }

    #[test]
    fn large_git_reflog_keeps_newest_entries_with_line_range_for_older_ones() {
        let mut reflog = String::new();
        for i in 0..120 {
            reflog.push_str(&format!(
                "{i:07x} HEAD@{{{i}}}: commit: update feature step {i}\n"
            ));
        }
        let report = view("git reflog", &reflog, 512).unwrap();
        assert!(report.len() <= 512, "len={}: {report}", report.len());
        assert!(
            report.contains("HEAD@{0}: commit: update feature step 0"),
            "{report}"
        );
        assert!(report.contains("older commits [stdout:"), "{report}");
        assert_eq!(view("git reflog expire --all", &reflog, 512), None);
    }

    #[test]
    fn git_blame_deduplicates_prefixes_losslessly_with_contiguous_runs() {
        let commits = [
            (
                "^4f11c3d8",
                "Alice Developer  ",
                "2026-01-10 14:22:05 +0000",
            ),
            ("8af83112", "Bob Smith        ", "2026-02-14 09:15:33 -0500"),
            ("cd26de39", "Carol Engineer   ", "2026-03-01 18:40:12 +0000"),
            ("00000000", "Not Committed Yet", "2026-11-25 16:00:00 +0000"),
        ];
        let mut raw = String::new();
        for i in 1..=120 {
            let (sha, author, ts) = commits[(i - 1) / 30];
            let code = match i % 5 {
                0 => String::new(),
                1 => format!("fn step_{i:03}() {{"),
                2 => format!("    let v = {i};"),
                3 => "    v + 1".to_owned(),
                _ => "}".to_owned(),
            };
            let _ = writeln!(raw, "{sha} ({author} {ts} {i:>3}) {code}");
        }

        // Lossless view fits well within budget and cuts raw size by >3x.
        let report = view("git blame src/lib.rs", &raw, 8192).expect("blame compacted");
        let ratio_x10 = raw.len() * 10 / report.len();
        assert!(
            ratio_x10 >= 30,
            "expected >=3.0x reduction on git blame, got {:.2}x ({} -> {})\n{report}",
            raw.len() as f64 / report.len() as f64,
            raw.len(),
            report.len()
        );
        assert!(
            report.starts_with("git blame: 120 lines, 4 commits\n"),
            "{report}"
        );
        assert!(
            report.contains("#1 ^4f11c3d8 Alice Developer 2026-01-10 14:22:05 +0000\n"),
            "{report}"
        );
        assert!(
            report.contains("#2 8af83112 Bob Smith 2026-02-14 09:15:33 -0500\n"),
            "{report}"
        );
        assert!(
            report.contains("#3 cd26de39 Carol Engineer 2026-03-01 18:40:12 +0000\n"),
            "{report}"
        );
        assert!(
            report.contains("#4 00000000 Not Committed Yet 2026-11-25 16:00:00 +0000\n"),
            "{report}"
        );
        assert!(report.contains("#1 L1-30\n1|fn step_001() {\n"), "{report}");
        assert!(
            report.contains("#2 L31-60\n31|fn step_031() {\n"),
            "{report}"
        );
        assert!(report.contains("#4 L91-120\n"), "{report}");
        assert!(report.contains("120|\n"), "blank line preserved: {report}");

        // Tighter budget folds tail runs cleanly with exact `[stdout:A-B]` range.
        let tight = view("git blame src/lib.rs", &raw, 900).expect("tight blame compacted");
        assert!(tight.len() <= 900, "len={}: {tight}", tight.len());
        assert!(tight.contains("more lines"), "{tight}");
        assert!(tight.contains("-120]\n"), "{tight}");

        // `-f -n` moved-file & original line numbers stay 100% lossless too.
        let moved = "\
4f11c3d8 src/old.rs 10 (Alice (Bot) 2026-01-10 14:22:05 +0000 1) fn moved(x: i32) {
4f11c3d8 src/old.rs 11 (Alice (Bot) 2026-01-10 14:22:05 +0000 2)     x + 1
4f11c3d8 src/old.rs 12 (Alice (Bot) 2026-01-10 14:22:05 +0000 3) }
4f11c3d8 src/old.rs 13 (Alice (Bot) 2026-01-10 14:22:05 +0000 4) // end
";
        let moved_view = view("git blame -f -n src/new.rs", moved, 2048).unwrap();
        assert!(
            moved_view.contains("#1 4f11c3d8 Alice (Bot) 2026-01-10 14:22:05 +0000 [src/old.rs]"),
            "{moved_view}"
        );
        assert!(
            moved_view.contains("10->1|fn moved(x: i32) {"),
            "{moved_view}"
        );
    }

    #[test]
    fn ansi_colored_git_views_strip_escapes_and_match_plain() {
        let mut plain_log = String::new();
        let mut color_log = String::new();
        for i in 0..8 {
            let _ = write!(
                plain_log,
                "commit {i:040x}\nAuthor: Alice <a@example.com>\nDate:   Wed Nov 25 14:52:23 2026 +0000\n\n    step {i}\n\n"
            );
            let _ = write!(
                color_log,
                "\x1b[33mcommit {i:040x}\x1b[m\nAuthor: Alice <a@example.com>\nDate:   Wed Nov 25 14:52:23 2026 +0000\n\n    step {i}\n\n"
            );
        }
        assert_eq!(
            view("git log", &color_log, 2048),
            view("git log", &plain_log, 2048)
        );
        assert!(view("git log", &color_log, 2048).is_some());

        let mut plain_status = String::from("## main...origin/main\n");
        let mut color_status = String::from("\x1b[32m## main...origin/main\x1b[m\n");
        for i in 0..24 {
            let _ = writeln!(plain_status, " M src/mod_{i:02}.rs");
            let _ = writeln!(color_status, " \x1b[31mM\x1b[m src/mod_{i:02}.rs");
        }
        assert_eq!(
            view("git status -sb", &color_status, 2048),
            view("git status -sb", &plain_status, 2048)
        );
        assert!(view("git status -sb", &color_status, 2048).is_some());

        let mut plain_stash = String::new();
        let mut color_stash = String::new();
        for i in 0..30 {
            let _ = writeln!(
                plain_stash,
                "stash@{{{i}}}: WIP on main: abc{i:04} step {i}"
            );
            let _ = writeln!(
                color_stash,
                "\x1b[36mstash@{{{i}}}\x1b[m: WIP on main: abc{i:04} step {i}"
            );
        }
        assert_eq!(
            view("git stash list", &color_stash, 400),
            view("git stash list", &plain_stash, 400)
        );
        assert!(view("git stash list", &color_stash, 400).is_some());
    }

    #[test]
    fn zero_regex_git_matchers_handle_edge_cases() {
        assert!(is_commit_header("commit 1234567"));
        assert!(is_commit_header("commit 1234567890abcdef (HEAD -> main)"));
        assert!(!is_commit_header("commit 123456"));
        assert!(!is_commit_header("commit 123456G"));
        assert!(starts_with_hex_id("abcd subject", 4));
        assert!(!starts_with_hex_id("abc subject", 4));

        assert!(is_short_status_line(" M src/lib.rs"));
        assert!(is_short_status_line("?? README.md"));
        assert!(is_short_status_line("UU conflict.rs"));
        assert!(!is_short_status_line(" M  leading-space"));
        assert!(!is_short_status_line("XX bad.rs"));

        assert_eq!(
            tracking_state_from_bracket("[origin/main: gone] msg"),
            TrackState::Gone
        );
        assert_eq!(
            tracking_state_from_bracket("[origin/main: ahead 2] msg"),
            TrackState::Diverged
        );
        assert_eq!(
            tracking_state_from_bracket("[origin/main: ahead 2, behind 5] msg"),
            TrackState::Diverged
        );
        assert_eq!(
            tracking_state_from_bracket("[origin/main: behind 1] msg"),
            TrackState::Diverged
        );
        assert_eq!(
            tracking_state_from_bracket("[origin/main] msg"),
            TrackState::None
        );
        assert_eq!(
            tracking_state_from_bracket("[bad ref: gone] msg"),
            TrackState::None
        );
        assert_eq!(
            tracking_state_from_bracket("[origin/main: ahead ] msg"),
            TrackState::None
        );

        assert!(is_stash_line("stash@{0}: WIP on main"));
        assert!(!is_stash_line("stash@{}: empty"));
        assert!(!is_stash_line("stash@{0} missing colon"));
    }

    #[test]
    fn worktree_list_hoists_prefix_pins_unusual_states_and_folds_under_budget() {
        let raw = "\
/Users/dev/repo                                         a1b2c3d [main]
/Users/dev/repo/.claude/worktrees/fix-auth              d4e5f6a [fix-auth]
/Users/dev/repo/.claude/worktrees/refactor-api          9876543 (detached HEAD)
/Users/dev/repo/.claude/worktrees/stale-branch          1234567 [stale-branch] prunable
/Users/dev/repo/.claude/worktrees/locked-wt             abcdef0 [locked-wt] locked
";
        let report = view("git worktree list", raw, 4096).expect("worktree view compacted");
        assert!(report.len() < raw.len(), "expected smaller:\n{report}");
        assert!(
            report.starts_with(
                "5 worktrees (1 prunable, 1 locked, 1 detached) · base: /Users/dev/repo/\n"
            ),
            "{report}"
        );
        let prunable_pos = report
            .find(".claude/worktrees/stale-branch 1234567 [stale-branch] prunable [stdout:4]")
            .expect("prunable pinned");
        let locked_pos = report
            .find(".claude/worktrees/locked-wt abcdef0 [locked-wt] locked [stdout:5]")
            .expect("locked pinned");
        let detached_pos = report
            .find(".claude/worktrees/refactor-api 9876543 (detached HEAD) [stdout:3]")
            .expect("detached pinned");
        let main_pos = report
            .find(". a1b2c3d [main] [stdout:1]")
            .expect("primary checkout kept");
        let normal_pos = report
            .find(".claude/worktrees/fix-auth d4e5f6a [fix-auth] [stdout:2]")
            .expect("normal worktree kept");
        assert!(
            prunable_pos < locked_pos
                && locked_pos < detached_pos
                && detached_pos < main_pos
                && main_pos < normal_pos,
            "{report}"
        );

        // Large 25-worktree multi-agent output groups `.claude/worktrees/` and folds under tight budget.
        let mut many = String::from(
            "/Users/dev/repo                                                      a1b2c3d [main]\n",
        );
        for i in 1..=22 {
            let _ = writeln!(
                many,
                "/Users/dev/repo/.claude/worktrees/agent-task-{i:02}                      {:07x} [agent-task-{i:02}]",
                0x1000000 + i
            );
        }
        many.push_str(
            "/Users/dev/repo/.claude/worktrees/stale-agent                        deadbee [stale-agent] prunable\n",
        );
        many.push_str(
            "/Users/dev/repo/.claude/worktrees/bare-mirror                        (bare)\n",
        );
        let tight = view("git worktree list", &many, 640).expect("tight worktree view");
        assert!(tight.len() <= 640, "len={}: {tight}", tight.len());
        assert!(tight.len() < many.len());
        assert!(
            tight.contains("stale-agent deadbee [stale-agent] prunable [stdout:24]"),
            "{tight}"
        );
        assert!(tight.contains("bare-mirror (bare) [stdout:25]"), "{tight}");
        assert!(tight.contains(".claude/worktrees/ (22):"), "{tight}");
        assert!(tight.contains("more worktrees [stdout:"), "{tight}");

        // `-v` continuation lines attach lock/prune reasons with exact line ranges.
        let verbose = "\
/Users/dev/repo                                         a1b2c3d [main]
/Users/dev/repo/.claude/worktrees/locked-wt             abcdef0 [locked-wt]
\tlocked: deployment in progress
/Users/dev/repo/.claude/worktrees/stale-wt              1234567 [stale-wt]
\tprunable: gitdir file points to non-existent location
";
        let vreport = view("git worktree list -v", verbose, 4096).expect("verbose worktree view");
        assert!(vreport.len() < verbose.len(), "{vreport}");
        assert!(
            vreport.contains("locked: deployment in progress [stdout:2-3]"),
            "{vreport}"
        );
        assert!(
            vreport.contains("prunable: gitdir file points to non-existent location [stdout:4-5]"),
            "{vreport}"
        );

        // Machine formats, porcelain content, and single tiny worktree return None.
        assert!(view("git worktree list --porcelain", raw, 4096).is_none());
        assert!(view("git worktree list -z", raw, 4096).is_none());
        assert!(
            view(
                "git worktree list",
                "worktree /Users/dev/repo\nHEAD a1b2c3d\nbranch refs/heads/main\n",
                4096
            )
            .is_none()
        );
        assert!(
            view("git worktree list", "/repo a1b2c3d [main]\n", 4096).is_none(),
            "single short line must not expand"
        );
    }

    #[test]
    fn submodule_status_pins_non_clean_first_and_folds_clean_under_budget() {
        let raw = concat!(
            " a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2 libs/core (v1.2.3)\n",
            "+b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3 libs/ui (v2.0.1-4-gb2c3d4e)\n",
            "-c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4 libs/uninit\n",
            "Ud4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5 libs/conflict\n",
        );
        let report = view("git submodule status", raw, 4096).expect("submodule view");
        assert!(
            report.len() < raw.len(),
            "expected strictly smaller ({} vs {}):\n{report}",
            report.len(),
            raw.len()
        );
        assert!(
            report.starts_with(
                "4 submodules: 1 conflicted (U), 1 dirty (+), 1 uninitialized (-), 1 clean\n"
            ),
            "{report}"
        );
        let u_pos = report.find("Ud4e5f6a libs/conflict [stdout:4]").unwrap();
        let d_pos = report
            .find("+b2c3d4e libs/ui (v2.0.1-4-gb2c3d4e) [stdout:2]")
            .unwrap();
        let uninit_pos = report.find("-c3d4e5f libs/uninit [stdout:3]").unwrap();
        let clean_pos = report
            .find(" a1b2c3d libs/core (v1.2.3) [stdout:1]")
            .unwrap();
        assert!(
            u_pos < d_pos && d_pos < uninit_pos && uninit_pos < clean_pos,
            "{report}"
        );

        // 30 submodules under a tight budget: all non-clean pinned, excess clean folded with exact range.
        let mut many = String::new();
        for i in 1..=28 {
            let _ = writeln!(
                many,
                " {:040x} vendor/pkg-{i:02} (v1.0.{i})",
                0x1000_0000u64 + i
            );
        }
        many.push_str(&format!(
            "+{:040x} vendor/dirty-lib (v2.1.0)\n",
            0xdeadbeefu64
        ));
        many.push_str(&format!("-{:040x} vendor/missing-lib\n", 0xcafebabeu64));

        let tight = view("git submodule status --recursive", &many, 420).expect("tight submodule");
        assert!(tight.len() <= 420, "len={}: {tight}", tight.len());
        assert!(tight.len() < many.len());
        assert!(
            tight.starts_with("30 submodules: 1 dirty (+), 1 uninitialized (-), 28 clean\n"),
            "{tight}"
        );
        assert!(
            tight.contains("+0000000 vendor/dirty-lib (v2.1.0) [stdout:29]"),
            "{tight}"
        );
        assert!(
            tight.contains("-0000000 vendor/missing-lib [stdout:30]"),
            "{tight}"
        );
        assert!(tight.contains("more clean submodules [stdout:"), "{tight}");
        assert!(tight.contains("-28]"), "{tight}");

        // ANSI parity and unrecognized-output rejection.
        let ansi = format!("\x1b[32m{raw}\x1b[0m");
        assert_eq!(
            view("git submodule status", &ansi, 4096),
            view("git submodule status", raw, 4096)
        );
        assert!(view("git submodule status", "not a submodule line\n", 4096).is_none());
        assert!(view("git submodule status -q", raw, 4096).is_none());
    }

    #[test]
    fn large_monorepo_git_status_pins_conflicts_and_tracked_while_folding_untracked_with_links() {
        let mut status = String::from(concat!(
            "On branch feat/monorepo-migration\n",
            "You have unmerged paths.\n",
            "  (fix conflicts and run \"git commit\")\n",
            "\n",
            "Unmerged paths:\n",
            "  (use \"git add/rm <file>...\" as appropriate to mark resolution)\n",
            "\tboth modified:   crates/core/src/auth.rs\n",
            "\tdeleted by us:   crates/api/src/legacy.rs\n",
            "\tboth added:      crates/web/src/routes.rs\n",
            "\n",
            "Changes to be committed:\n",
            "  (use \"git restore --staged <file>...\" to unstage)\n",
            "\trenamed:    crates/core/src/old.rs -> crates/core/src/new.rs\n",
        ));
        for i in 0..12 {
            let _ = writeln!(status, "\tmodified:   crates/core/src/mod_{i:02}.rs");
        }
        status.push_str("\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n");
        for d in 0..6 {
            for i in 0..10 {
                let _ = writeln!(
                    status,
                    "\tmodified:   services/svc_{d:02}/handlers/route_{i:02}.ts"
                );
            }
        }
        status.push_str("\nUntracked files:\n  (use \"git add <file>...\" to include in what will be committed)\n");
        for d in 0..15 {
            for i in 0..5 {
                let _ = writeln!(status, "\tgenerated/proto/v{d:02}/schema_{i:02}.pb.rs");
            }
        }
        for d in 0..15 {
            for i in 0..4 {
                let _ = writeln!(status, "\ttmp/runs/run_{d:02}/trace_{i:02}.log");
            }
        }

        // 3 conflicts + 13 staged + 60 modified + 135 untracked across 30 untracked dirs = 211 files!
        let report = view("git status", &status, 2048).expect("monorepo status compacted");
        assert!(report.len() <= 2048, "len={}: {report}", report.len());
        let pct = (status.len() - report.len()) * 100 / status.len();
        assert!(
            pct >= 75,
            "expected >=75% reduction on 211-file monorepo status, got {pct}% ({} -> {})\n{report}",
            status.len(),
            report.len()
        );
        assert!(
            report.contains("3 conflicted · 13 staged · 60 modified · 135 untracked\n"),
            "{report}"
        );
        // Conflicts pinned first with exact conflict kinds & line pointers.
        let c_pos = report.find("conflicted: 3 entries").unwrap();
        let s_pos = report.find("staged: 13 entries").unwrap();
        let m_pos = report.find("modified: 60 entries").unwrap();
        let u_pos = report.find("untracked: 135 entries").unwrap();
        assert!(c_pos < s_pos && s_pos < m_pos && m_pos < u_pos, "{report}");
        assert!(
            report.contains("auth.rs (both modified) [stdout:7]"),
            "{report}"
        );
        assert!(
            report.contains("legacy.rs (deleted by us) [stdout:8]"),
            "{report}"
        );
        assert!(
            report.contains("routes.rs (both added) [stdout:9]"),
            "{report}"
        );
        assert!(
            report.contains("new.rs (renamed from crates/core/src/old.rs) [stdout:13]"),
            "{report}"
        );
        // Untracked trees fold cleanly by directory prefix with exact `[stdout:A-B]`.
        assert!(
            report.contains("generated/proto/ 75 (15 dirs):"),
            "{report}"
        );
        assert!(report.contains("tmp/runs/ 60 (15 dirs):"), "{report}");
        // Every single `+N more` overflow line (if any) MUST carry an exact `[stdout:A-B]` link.
        for line in report.lines().filter(|l| l.starts_with('+')) {
            assert!(
                line.contains("[stdout:"),
                "overflow line missing stdout range: {line}\n{report}"
            );
        }

        // Tight budget with 35 distinct top-level untracked dirs + 12 conflicts:
        // conflicts keep verbatim conflict kinds + overflow link, and untracked overflow carries `[stdout:A-B]`.
        let mut tight_raw = String::from("## main\n");
        for i in 0..12 {
            let _ = writeln!(tight_raw, "UU src/conflict_{i:02}.rs");
        }
        for i in 0..35 {
            let _ = writeln!(tight_raw, "?? topdir_{i:02}/file_a.txt");
            let _ = writeln!(tight_raw, "?? topdir_{i:02}/file_b.txt");
        }
        let tight = view("git status -sb", &tight_raw, 650).expect("tight monorepo status");
        assert!(tight.len() <= 650, "len={}: {tight}", tight.len());
        assert!(tight.contains("(both modified) [stdout:2]"), "{tight}");
        for line in tight.lines().filter(|l| l.starts_with('+')) {
            assert!(
                line.contains("[stdout:"),
                "overflow line missing stdout range: {line}\n{tight}"
            );
        }
    }

    #[test]
    fn huge_git_branch_avv_150_branches_pins_current_diverged_gone_and_never_drops_groups() {
        let mut raw = String::new();
        for i in 0..30 {
            let _ = writeln!(
                raw,
                "  feat/plain-local-{i:02}          {:06x} [origin/feat/plain-local-{i:02}] plain {i}",
                0x100000 + i
            );
        }
        // Short 6-char SHA (--abbrev=6) tracking states must still be detected & pinned!
        raw.push_str(
            "  fix/stale-gone-1           abcdef [origin/fix/stale-gone-1: gone] old pr\n",
        );
        raw.push_str(
            "  fix/stale-gone-2           abcde0 [origin/fix/stale-gone-2: gone] merged\n",
        );
        raw.push_str(
            "  feat/behind-main           abcde1 [origin/feat/behind-main: behind 7] needs rebase\n",
        );
        raw.push_str(
            "  feat/ahead-main            abcde2 [origin/feat/ahead-main: ahead 4] ready\n",
        );
        raw.push_str("* main                       abcde3 [origin/main: ahead 1] latest\n");
        raw.push_str("  remotes/origin/HEAD        -> origin/main\n");
        raw.push_str("  remotes/origin/main        abcde3 latest\n");
        for i in 0..115 {
            let _ = writeln!(
                raw,
                "  remotes/origin/feat/r-{i:03}  {:06x} remote work {i}",
                0x200000 + i
            );
        }

        // Generous budget: pins current, ahead/behind, gone ahead of plain local and 117 origin remotes.
        let report = view("git branch -avv", &raw, 2048).expect("152-branch view");
        assert!(report.len() <= 2048, "{report}");
        let pct = (raw.len() - report.len()) * 100 / raw.len();
        assert!(
            pct >= 85,
            "expected >=85% cut on 152 branches, got {pct}% ({} -> {})\n{report}",
            raw.len(),
            report.len()
        );
        let p_main = report.find("* main abcde3 [origin/main: ahead 1]").unwrap();
        let p_behind = report
            .find("feat/behind-main abcde1 [origin/feat/behind-main: behind 7]")
            .unwrap();
        let p_ahead = report
            .find("feat/ahead-main abcde2 [origin/feat/ahead-main: ahead 4]")
            .unwrap();
        let p_gone = report
            .find("fix/stale-gone-1 abcdef [origin/fix/stale-gone-1: gone]")
            .unwrap();
        let p_local = report.find("local (30 other):").unwrap();
        let p_origin = report.find("remotes/origin/ (117 branches):").unwrap();
        assert!(
            p_main < p_behind
                && p_behind < p_ahead
                && p_ahead < p_gone
                && p_gone < p_local
                && p_local < p_origin,
            "{report}"
        );
        assert!(report.contains("[stdout:36-152]"), "{report}");

        // Very tight budget (360 B): must STILL retain `* main`, tracked overflow link,
        // local fold link, AND remotes/origin summary without silently dropping any tier!
        let tight = view("git branch -avv", &raw, 360).expect("tight 152-branch view");
        assert!(tight.len() <= 360, "len={}: {tight}", tight.len());
        assert!(tight.contains("* main abcde3"), "{tight}");
        assert!(tight.contains("more tracked branch"), "{tight}");
        assert!(tight.contains("local (30 other)"), "{tight}");
        assert!(
            tight.contains("remotes/origin/") || tight.contains("more remote"),
            "{tight}"
        );
    }

    #[test]
    fn git_log_graph_oneline_and_graph_lines_decline_cleanly() {
        let mut graph = String::new();
        for i in 0..80 {
            let _ = writeln!(
                graph,
                "* {:07x} (HEAD -> main) merge feature {i}",
                0xabc0000 + i
            );
            graph.push_str("|\\\n");
            let _ = writeln!(graph, "| * {:07x} implement part {i}", 0xdef0000 + i);
            graph.push_str("|/\n");
        }
        // `--graph` flags in any position cleanly decline so ASCII graph topology is never mangled.
        for cmd in [
            "git log --graph --oneline",
            "git log --oneline --graph",
            "git log --all --graph --oneline --decorate",
            "git --no-pager log --graph --oneline -n 80",
        ] {
            assert_eq!(view(cmd, &graph, 512), None, "{cmd}");
        }
        // Even if a git alias or config injects graph lines into stdout without `--graph` in argv,
        // `git log`, `git log --oneline`, and `git log --format=...` decline instead of miscounting `|\`.
        for cmd in ["git log", "git log --oneline", "git log --format=%h %s"] {
            assert_eq!(view(cmd, &graph, 512), None, "{cmd}");
        }
    }

    #[test]
    fn git_stash_list_55_entries_folds_older_stashes_under_both_default_and_tight_budgets() {
        let mut stashes = String::new();
        for i in 0..55 {
            let _ = writeln!(
                stashes,
                "stash@{{{i}}}: On feat/auth: {:07x} checkpoint step {i:02}",
                0xabc0000 + i
            );
        }
        // Under default 4096B budget (raw ~3.1 KB fits budget!), 55 stashes STILL tighten cleanly!
        assert!(stashes.len() < 4096, "len={}", stashes.len());
        let report = view("git stash list", &stashes, 4096).expect("55 stashes compacted");
        let pct = (stashes.len() - report.len()) * 100 / stashes.len();
        assert!(
            pct >= 70,
            "expected >=70% reduction on 55 stashes, got {pct}% ({} -> {}):\n{report}",
            stashes.len(),
            report.len()
        );
        assert!(report.starts_with("stash@{0}: On feat/auth:"), "{report}");
        assert!(report.contains("stash@{9}: On feat/auth:"), "{report}");
        assert!(!report.contains("stash@{10}:"), "{report}");
        assert!(
            report.ends_with("+45 older stashes [stdout:11-55]\n"),
            "{report}"
        );
        // Exact line-range verification against raw lines.
        let raw_lines: Vec<&str> = stashes.lines().collect();
        assert!(raw_lines[10].starts_with("stash@{10}:"));
        assert!(raw_lines[54].starts_with("stash@{54}:"));

        // Tight budget (480B) stays bounded with exact `[stdout:A-55]`.
        let tight = view("git stash list", &stashes, 480).expect("tight 55 stashes");
        assert!(tight.len() <= 480, "len={}: {tight}", tight.len());
        assert!(tight.starts_with("stash@{0}:"), "{tight}");
        assert!(tight.contains("older stashes [stdout:"), "{tight}");
        assert!(tight.ends_with("-55]\n"), "{tight}");
    }

    #[test]
    fn git_tag_descending_120_semver_tags_keeps_latest_and_groups_older_majors_with_exact_links() {
        let mut raw = String::new();
        for minor in (0..30).rev() {
            let _ = writeln!(raw, "v3.{minor}.0");
        }
        for minor in (0..35).rev() {
            let _ = writeln!(raw, "v2.{minor}.0");
        }
        for minor in (0..35).rev() {
            let _ = writeln!(raw, "v1.{minor}.0");
        }
        for minor in (0..20).rev() {
            let _ = writeln!(raw, "v0.{minor}.0");
        }
        let raw_lines: Vec<&str> = raw.lines().collect();
        assert_eq!(raw_lines.len(), 120);

        // Under default 4096B budget (raw ~980B!), keeps latest v3.x releases + groups older majors!
        let report =
            view("git tag -l --sort=-v:refname", &raw, 4096).expect("120 semver tags grouped");
        let pct = (raw.len() - report.len()) * 100 / raw.len();
        assert!(
            pct >= 65,
            "expected >=65% cut on 120 semver tags, got {pct}% ({} -> {}):\n{report}",
            raw.len(),
            report.len()
        );
        assert!(
            report.starts_with("git tag: 120 tags\nv3.29.0\n"),
            "{report}"
        );
        assert!(report.contains("v3.20.0\n"), "{report}");
        assert!(
            report.contains("v3.x (+20 older: v3.19.0..v3.0.0) [stdout:11-30]\n"),
            "{report}"
        );
        assert!(
            report.contains("v2.x (35 tags: v2.34.0..v2.0.0) [stdout:31-65]\n"),
            "{report}"
        );
        assert!(
            report.contains("v1.x (35 tags: v1.34.0..v1.0.0) [stdout:66-100]\n"),
            "{report}"
        );
        assert!(
            report.contains("v0.x (20 tags: v0.19.0..v0.0.0) [stdout:101-120]\n"),
            "{report}"
        );
        // Verify every `[stdout:A-B]` boundary matches exact raw lines!
        assert_eq!(raw_lines[10], "v3.19.0");
        assert_eq!(raw_lines[29], "v3.0.0");
        assert_eq!(raw_lines[30], "v2.34.0");
        assert_eq!(raw_lines[64], "v2.0.0");
        assert_eq!(raw_lines[65], "v1.34.0");
        assert_eq!(raw_lines[99], "v1.0.0");
        assert_eq!(raw_lines[100], "v0.19.0");
        assert_eq!(raw_lines[119], "v0.0.0");

        // Tight budget (260B) still keeps latest v3.29.0 and groups older majors within budget!
        let tight =
            view("git tag -l --sort=-v:refname", &raw, 260).expect("tight semver tags grouped");
        assert!(tight.len() <= 260, "len={}: {tight}", tight.len());
        assert!(tight.contains("v3.29.0\n"), "{tight}");
        assert!(tight.contains("v2.x (35 tags:"), "{tight}");
        assert!(tight.contains("v1.x (35 tags:"), "{tight}");
        assert!(tight.contains("v0.x (20 tags:"), "{tight}");
    }

    #[test]
    fn git_status_preserves_detached_head_interactive_rebase_merge_and_cherry_pick_banners() {
        // 1. Detached HEAD (long and short `-sb`).
        let mut detached = String::from(concat!(
            "HEAD detached at v2.4.0\n",
            "Changes not staged for commit:\n",
            "  (use \"git add <file>...\" to update what will be committed)\n",
            "  (use \"git restore <file>...\" to discard changes in working directory)\n",
            "\tmodified:   src/config.rs\n",
            "\n",
            "Untracked files:\n",
            "  (use \"git add <file>...\" to include in what will be committed)\n",
        ));
        for i in 0..14 {
            let _ = writeln!(detached, "\tlogs/run_{i:02}.log");
        }
        let d_report = view("git status", &detached, 2048).expect("detached status compacted");
        assert!(
            d_report.starts_with(
                "HEAD detached at v2.4.0\n0 conflicted · 0 staged · 1 modified · 14 untracked\n"
            ),
            "{d_report}"
        );
        assert!(!d_report.contains("(use "), "{d_report}");

        let mut detached_sb = String::from("## HEAD (no branch)\n M src/config.rs\n");
        for i in 0..25 {
            let _ = writeln!(detached_sb, "?? logs/run_{i:02}.log");
        }
        let d_sb_report =
            view("git status -sb", &detached_sb, 2048).expect("detached -sb compacted");
        assert!(
            d_sb_report.starts_with(
                "## HEAD (no branch)\n0 conflicted · 0 staged · 1 modified · 25 untracked\n"
            ),
            "{d_sb_report}"
        );

        // 2. Interactive rebase with 14+ lead lines (5 done + 5 next todo commands) + conflicts + untracked sprawl!
        let mut rebase = String::from(concat!(
            "interactive rebase in progress; onto 9f8e7d6\n",
            "Last commands done (5 commands done):\n",
            "   pick 1111111 feat: add auth middleware\n",
            "   pick 2222222 feat: parse jwt claims\n",
            "   edit 3333333 fix: handle token expiry\n",
            "   squash 4444444 fix: tighten clock skew\n",
            "   pick 5555555 test: add auth unit tests\n",
            "Next commands to do (5 remaining commands):\n",
            "   pick 6666666 feat: add refresh endpoint\n",
            "   reword 7777777 docs: document auth flow\n",
            "   fixup 8888888 test: cover refresh rotation\n",
            "   pick 9999999 refactor: simplify error types\n",
            "   pick aaaaaaa chore: cleanup debug logs\n",
            "  (use \"git rebase --edit-todo\" to view and edit)\n",
            "You are currently rebasing branch 'feat/auth' on '9f8e7d6'.\n",
            "  (fix conflicts and then run \"git rebase --continue\")\n",
            "  (use \"git rebase --skip\" to skip this patch)\n",
            "  (use \"git rebase --abort\" to check out the original branch)\n",
            "\n",
            "Unmerged paths:\n",
            "  (use \"git restore --staged <file>...\" to unstage)\n",
            "  (use \"git add <file>...\" to mark resolution)\n",
            "\tboth modified:   src/auth/token.rs\n",
            "\n",
            "Untracked files:\n",
            "  (use \"git add <file>...\" to include in what will be committed)\n",
        ));
        for i in 0..20 {
            let _ = writeln!(rebase, "\tbuild/cache/item_{i:02}.tmp");
        }
        let r_report = view("git status", &rebase, 4096).expect("interactive rebase compacted");
        assert!(r_report.len() < rebase.len(), "{r_report}");
        for banner in [
            "interactive rebase in progress; onto 9f8e7d6\n",
            "Last commands done (5 commands done):\n",
            "   edit 3333333 fix: handle token expiry\n",
            "Next commands to do (5 remaining commands):\n",
            "   pick 6666666 feat: add refresh endpoint\n",
            "You are currently rebasing branch 'feat/auth' on '9f8e7d6'.\n",
        ] {
            assert!(
                r_report.contains(banner),
                "missing interactive rebase banner {banner:?}:\n{r_report}"
            );
        }
        assert!(
            r_report.contains("1 conflicted · 0 staged · 0 modified · 20 untracked\n"),
            "{r_report}"
        );
        assert!(
            r_report.contains("token.rs (both modified) [stdout:23]"),
            "{r_report}"
        );
        assert!(!r_report.contains("(use "), "{r_report}");

        // 3. Merge in progress (all conflicts resolved, still merging).
        let mut merge = String::from(concat!(
            "On branch main\n",
            "All conflicts fixed but you are still merging.\n",
            "  (use \"git commit\" to conclude merge)\n",
            "\n",
            "Changes to be committed:\n",
            "  (use \"git restore --staged <file>...\" to unstage)\n",
            "\tmodified:   src/lib.rs\n",
            "\tnew file:   src/merged.rs\n",
            "\n",
            "Untracked files:\n",
            "  (use \"git add <file>...\" to include in what will be committed)\n",
        ));
        for i in 0..12 {
            let _ = writeln!(merge, "\ttmp/merge_{i:02}.out");
        }
        let m_report = view("git status", &merge, 2048).expect("merge status compacted");
        assert!(
            m_report.starts_with(
                "On branch main\nAll conflicts fixed but you are still merging.\n0 conflicted · 2 staged · 0 modified · 12 untracked\n"
            ),
            "{m_report}"
        );
        assert!(!m_report.contains("(use "), "{m_report}");

        // 4. Cherry-pick in progress with `(all conflicts fixed: ...)` preserved verbatim!
        let mut cp = String::from(concat!(
            "On branch release/v2\n",
            "You are currently cherry-picking commit a1b2c3d.\n",
            "  (all conflicts fixed: run \"git cherry-pick --continue\")\n",
            "  (use \"git cherry-pick --skip\" to skip this patch)\n",
            "  (use \"git cherry-pick --abort\" to cancel the cherry-pick operation)\n",
            "\n",
            "Changes to be committed:\n",
            "  (use \"git restore --staged <file>...\" to unstage)\n",
            "\tmodified:   src/api/handler.rs\n",
            "\n",
            "Untracked files:\n",
            "  (use \"git add <file>...\" to include in what will be committed)\n",
        ));
        for i in 0..12 {
            let _ = writeln!(cp, "\ttmp/cp_{i:02}.log");
        }
        let cp_report = view("git status", &cp, 2048).expect("cherry-pick status compacted");
        assert!(
            cp_report.starts_with(concat!(
                "On branch release/v2\n",
                "You are currently cherry-picking commit a1b2c3d.\n",
                "  (all conflicts fixed: run \"git cherry-pick --continue\")\n",
                "0 conflicted · 1 staged · 0 modified · 12 untracked\n",
            )),
            "{cp_report}"
        );
        assert!(!cp_report.contains("(use "), "{cp_report}");
    }
}
