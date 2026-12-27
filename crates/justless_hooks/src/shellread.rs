//! Single-file shell commands that read an inclusive source range, `cat`, and
//! `git show REV:path`, which prints a file as a revision or the index holds it,
//! each optionally piped into `cut -c1-N` or `cut -b1-N`.
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use justless_core::workspace::{Workspace, shell_quote};
use justless_source::source::Snapshot;
use justless_state::capture::{self, Origin, SourceOutline};
use justless_state::history;

/// One window a read prints: lines `first..=last`, or `first` to the end of
/// the file. With `from_end`, `first` counts lines back from the end, as
/// `tail -n N` does.
#[derive(Clone, Copy)]
struct Span {
    first: usize,
    last: Option<usize>,
    from_end: bool,
}

/// The windows of a recognized read, in the order the command prints them.
#[derive(Clone)]
pub struct LineRange {
    spans: Vec<Span>,
    /// The operand names a Git object, such as `HEAD~1:src/a.rs`, rather than
    /// a file in the working tree.
    object: bool,
    /// A `cat` of the whole file.
    whole: bool,
    /// `cat -n FILE | …` or `nl -ba FILE | …`: each line after its number.
    numbered: Option<Numbering>,
}

/// How a read numbers its lines: as `cat -n` and `nl -ba` both print them, the
/// number right-aligned in six columns and a tab before the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Numbering {
    Cat,
    /// `nl` also starts a new section, and its numbers again, at a line that is
    /// only `\:`, `\:\:` or `\:\:\:`.
    Nl,
}

impl Numbering {
    fn command(self) -> [&'static str; 2] {
        match self {
            Self::Cat => ["cat", "-n"],
            Self::Nl => ["nl", "-ba"],
        }
    }
}

/// A last `| cut -c1-N` or `| cut -b1-N` stage (also `-c 1-N`, `-c-N` and
/// `-c -N`), which keeps the start of each line. A rewritten read keeps the stage
/// as written, so `cut` itself still decides what is printed.
struct Cut {
    /// The stage as written, from the blanks before its `|`.
    stage: String,
    /// `-b` counts bytes. With `-c`, GNU `cut` counts bytes too and BSD `cut`
    /// characters.
    bytes: bool,
    width: usize,
}

impl Cut {
    /// `stage`, the text after a line's last `|`, when it is `cut` with only `-c`
    /// or `-b` and a literal range from the first column: whether it counts bytes,
    /// and the width.
    fn parse(stage: &str) -> Option<(bool, usize)> {
        // No byte of these is shell syntax, so the stage runs as it reads.
        let literal = stage.bytes().all(|byte| {
            matches!(
                byte,
                b' ' | b'\t' | b'\'' | b'"' | b'-' | b'0'..=b'9' | b'b' | b'c' | b't' | b'u'
            )
        });
        let words = crate::agents::literal_command(stage).filter(|_| literal)?;
        let (flag, range) = match words.as_slice() {
            [cut, flag, range] if cut == "cut" => (flag.as_str(), range.as_str()),
            [cut, both] if cut == "cut" => both.split_at_checked(2)?,
            _ => return None,
        };
        let bytes = match flag {
            "-b" => true,
            "-c" => false,
            _ => return None,
        };
        let width = range
            .strip_prefix("1-")
            .or_else(|| range.strip_prefix('-'))?;
        Some((bytes, decimal(width)?))
    }

    /// `text` as `cut` prints it, counting characters when `characters` is
    /// set: each line cut to its first `width` columns and ended by a newline.
    /// `None` when counting bytes splits a character.
    fn apply(&self, text: &str, characters: bool) -> Option<String> {
        let mut printed = Vec::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let line = line.strip_suffix('\n').unwrap_or(line);
            let end = if characters {
                line.char_indices()
                    .nth(self.width)
                    .map_or(line.len(), |(at, _)| at)
            } else {
                self.width.min(line.len())
            };
            printed.extend_from_slice(&line.as_bytes()[..end]);
            printed.push(b'\n');
        }
        String::from_utf8(printed).ok()
    }

    /// Whether `output` is what this stage prints from `text`, as GNU or BSD
    /// `cut` count. Claude Code drops the final newlines of a result it shows.
    fn printed(&self, text: &str, output: &str) -> bool {
        let output = output.trim_end_matches('\n');
        [false, true]
            .into_iter()
            .filter(|&characters| !(characters && self.bytes))
            .filter_map(|characters| self.apply(text, characters))
            .any(|cut| cut.trim_end_matches('\n') == output)
    }
}

/// The end of a `read --shell-range` argument that prints the lines as they are,
/// never an outline, because `cut` reads them.
const RAW: &str = ",raw";

fn decimal(text: &str) -> Option<usize> {
    if text.is_empty() || text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl Span {
    fn closed(text: &str, separator: char) -> Option<Self> {
        let (first, last) = text.split_once(separator)?;
        let (first, last) = (decimal(first)?, decimal(last)?);
        (first <= last).then_some(Self {
            first,
            last: Some(last),
            from_end: false,
        })
    }

    fn tail(text: &str) -> Option<Self> {
        Some(Self {
            first: decimal(text.strip_prefix('+')?)?,
            last: None,
            from_end: false,
        })
    }
}

impl LineRange {
    fn new(spans: Vec<Span>) -> Self {
        Self {
            spans,
            object: false,
            whole: false,
            numbered: None,
        }
    }

    /// A `sed -n` script of `A,Bp`, `A,$p`, or single-line `Ap` addresses, one
    /// or several joined by `;`, such as `12,107p;209,260p`, `10,$p`, or `42p`.
    fn sed(script: &str) -> Option<Self> {
        let mut iter = script.split(';').peekable();
        let mut spans = Vec::new();
        while let Some(part) = iter.next() {
            let is_last = iter.peek().is_none();
            let body = part.strip_suffix('p')?;
            let span = if let Some(first) = body.strip_suffix(",$") {
                if !is_last {
                    return None;
                }
                Span {
                    first: decimal(first)?,
                    last: None,
                    from_end: false,
                }
            } else if body.contains(',') {
                Span::closed(body, ',')?
            } else if spans.is_empty() && is_last {
                let line = decimal(body)?;
                Span {
                    first: line,
                    last: Some(line),
                    from_end: false,
                }
            } else {
                return None;
            };
            spans.push(span);
        }
        (!spans.is_empty()).then(|| Self::new(spans))
    }

    /// The `read --shell-range` argument: `A-B` and `+N` windows joined by commas.
    fn parse(text: &str) -> Option<Self> {
        let spans = text
            .split(',')
            .map(|part| Span::tail(part).or_else(|| Span::closed(part, '-')))
            .collect::<Option<Vec<_>>>()?;
        Some(Self::new(spans))
    }

    /// A `bat`/`batcat` `-r`/`--line-range` argument: `A:B`, `A:`, or `:B`.
    fn bat_range(text: &str) -> Option<Self> {
        let (start, end) = text.split_once(':')?;
        let span = match (start.is_empty(), end.is_empty()) {
            (true, true) => return None,
            (true, false) => Span {
                first: 1,
                last: Some(decimal(end)?),
                from_end: false,
            },
            (false, true) => Span {
                first: decimal(start)?,
                last: None,
                from_end: false,
            },
            (false, false) => {
                let first = decimal(start)?;
                let last = decimal(end)?;
                (first <= last).then_some(Span {
                    first,
                    last: Some(last),
                    from_end: false,
                })?
            }
        };
        Some(Self::new(vec![span]))
    }
}

/// The object name in `git show REV:path`, `git show REV:./path` or
/// `git show :path` (the index), also after safe Git display global flags such
/// as `--no-pager`, `-P` or `--no-optional-locks`.
pub fn show(words: &[String]) -> Option<&str> {
    if words.first().map(String::as_str) != Some("git") {
        return None;
    }
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    show_refs(&refs)
}

fn show_refs<'a>(words: &[&'a str]) -> Option<&'a str> {
    let ["git", rest @ ..] = words else {
        return None;
    };
    let ["show", spec] = justless_shell::filters::git_display_subcommand(rest) else {
        return None;
    };
    blob_path(spec).map(|_| *spec)
}

/// The path part of an object name that names a file, such as `src/a.rs` in
/// `HEAD~1:./src/a.rs`. The revision is a plain name with `~`, `^` and `@`, so
/// a `:/text` message search, a `:N:path` stage or a `^{type}` peel is not one.
pub fn blob_path(spec: &str) -> Option<&str> {
    let (rev, path) = spec.split_once(':')?;
    if rev.starts_with('-')
        || !rev
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/~^@".contains(&b))
    {
        return None;
    }
    let path = path.strip_prefix("./").unwrap_or(path);
    let normal = Path::new(path)
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    (normal
        && !path.is_empty()
        && !path.starts_with('-')
        && !path.ends_with('/')
        && !path.contains(':')
        && !path.chars().any(char::is_control))
    .then_some(path)
}

/// A Git invocation that only reads: no optional locks, no fsmonitor hook, and
/// no fetch of an object a partial clone left out.
fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["--no-pager", "-c", "core.fsmonitor=false"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// The text of blob `id`, as `git show` prints it: no text conversion, at most
/// `cap` bytes, UTF-8 without NUL bytes. A tree, a submodule commit or any
/// other object type fails `cat-file blob`.
fn blob(dir: &Path, id: &str, cap: u64) -> Option<String> {
    if ![40, 64].contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut child = git(dir)
        .args(["cat-file", "blob", id])
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()?
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 > cap {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    if !child.wait().ok()?.success() || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// The blob that `git show SPEC` prints in `dir`, and its id.
pub fn object(dir: &Path, spec: &str, cap: u64) -> Option<(String, String)> {
    blob_path(spec)?;
    let output = git(dir)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options", spec])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let id = String::from_utf8(output.stdout).ok()?;
    let id = id.strip_suffix('\n')?.to_owned();
    let text = blob(dir, &id, cap)?;
    Some((id, text))
}

/// A plain, undecorated `bat`/`batcat` single-file read (`--plain`/`-p`/`-pp`/
/// `--style=plain`, optional `--paging=never`/`--color=never`/`--decorations=never`
/// and optional single `-r`/`--line-range`). Any other flag, bare `bat`, or
/// multiple operands return `None`.
fn bat_plain_command<'a>(words: &[&'a str]) -> Option<(&'a str, LineRange)> {
    let [program, rest @ ..] = words else {
        return None;
    };
    if !matches!(*program, "bat" | "batcat") {
        return None;
    }
    let mut plain = false;
    let mut range: Option<LineRange> = None;
    let mut file: Option<&'a str> = None;
    let mut iter = rest.iter().copied();
    while let Some(arg) = iter.next() {
        match arg {
            "--plain" | "-p" | "-pp" | "--style=plain" => plain = true,
            "--style" => {
                if iter.next() != Some("plain") {
                    return None;
                }
                plain = true;
            }
            "--paging=never" | "--color=never" | "--decorations=never" => {}
            "--paging" | "--color" | "--decorations" => {
                if iter.next() != Some("never") {
                    return None;
                }
            }
            "-r" | "--line-range" => {
                if range.is_some() {
                    return None;
                }
                range = Some(LineRange::bat_range(iter.next()?)?);
            }
            _ if arg.starts_with("--line-range=") => {
                if range.is_some() {
                    return None;
                }
                range = Some(LineRange::bat_range(&arg["--line-range=".len()..])?);
            }
            _ if arg.starts_with("-r") && arg.len() > 2 => {
                if range.is_some() {
                    return None;
                }
                range = Some(LineRange::bat_range(&arg[2..])?);
            }
            _ if arg.starts_with('-') => return None,
            _ => {
                if file.is_some() {
                    return None;
                }
                file = Some(arg);
            }
        }
    }
    if !plain {
        return None;
    }
    let file = file?;
    let range = range.unwrap_or_else(|| LineRange {
        whole: true,
        ..LineRange::new(vec![Span::tail("+1").expect("line 1")])
    });
    Some((file, range))
}

/// A standalone single-file read: `sed -n 'A,Bp[;C,Dp…]' FILE` (or `sed -ne` /
/// `sed -n -e`), `head -n N FILE`, `tail -n N FILE`, `tail -n +N FILE`,
/// `cat FILE`, plain `bat`/`batcat`, or `git show REV:path`, whose operand is
/// then the object name.
#[cfg(test)]
fn command(words: &[String]) -> Option<(&str, LineRange)> {
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    command_words(&refs)
}

fn command_words<'a>(words: &[&'a str]) -> Option<(&'a str, LineRange)> {
    let whole = || LineRange::new(vec![Span::tail("+1").expect("line 1")]);
    if let Some(spec) = show_refs(words) {
        let mut range = whole();
        range.object = true;
        return Some((spec, range));
    }
    let (file, range) = match words {
        ["cat", file] => (
            *file,
            LineRange {
                whole: true,
                ..whole()
            },
        ),
        ["sed", "-n" | "-ne", address, file] | ["sed", "-n", "-e", address, file] => {
            (*file, LineRange::sed(address)?)
        }
        ["head", "-n", address, file] => (
            *file,
            LineRange::new(vec![Span {
                first: 1,
                last: Some(decimal(address)?),
                from_end: false,
            }]),
        ),
        ["tail", "-n", address, file] => (
            *file,
            LineRange::new(vec![Span::tail(address).or_else(|| {
                Some(Span {
                    first: decimal(address)?,
                    last: None,
                    from_end: true,
                })
            })?]),
        ),
        ["bat" | "batcat", ..] => bat_plain_command(words)?,
        _ => return None,
    };
    if file.is_empty() || file.starts_with(['-', '=']) || file.chars().any(char::is_control) {
        return None;
    }
    Some((file, range))
}

/// Split a command line at unquoted `&&` and `|`, each part with the operator
/// after it. Any other operator, expansion or escape fails `literal_command`.
fn split(command: &str) -> Option<Vec<(Range<usize>, &'static str)>> {
    let mut parts = Vec::new();
    let (mut quote, mut start, mut at) = (None, 0, 0);
    let bytes = command.as_bytes();
    while let Some(&byte) = bytes.get(at) {
        let operator = match quote {
            Some(open) if byte == open => {
                quote = None;
                None
            }
            None if matches!(byte, b'\'' | b'"') => {
                quote = Some(byte);
                None
            }
            None if bytes[at..].starts_with(b"&&") => Some("&&"),
            None if bytes[at..].starts_with(b"||") || byte == b'&' => return None,
            None if byte == b'|' => Some("|"),
            _ => None,
        };
        match operator {
            Some(operator) => {
                parts.push((start..at, operator));
                at += operator.len();
                start = at;
            }
            None => at += 1,
        }
    }
    if quote.is_some() {
        return None;
    }
    parts.push((start..command.len(), ""));
    Some(parts)
}

/// Zero-allocation pre-check for [`parse`]: any recognized read must begin with
/// one of its known command words (or a quote that may wrap one), and a `git`
/// read must contain `:` for `REV:path`.
fn may_start_read(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let bytes = trimmed.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if matches!(first, b'\'' | b'"') {
        return true;
    }
    let end = bytes
        .iter()
        .position(|&b| matches!(b, b' ' | b'\t' | b'|' | b'&' | b'\'' | b'"'))
        .unwrap_or(bytes.len());
    if end < bytes.len() && matches!(bytes[end], b'\'' | b'"') {
        return true;
    }
    match &trimmed[..end] {
        "cd" | "cat" | "head" | "tail" | "sed" | "nl" | "bat" | "batcat" => true,
        "git" => bytes.contains(&b':'),
        _ => false,
    }
}

/// Normalize `head -N`, `head`/`tail` attached `-nN`, `-n+N`, `--lines=N`,
/// `--lines=+N` and `--lines N`/`+N` into `head|tail -n ARG …`.
fn head_count(mut words: Vec<String>) -> Vec<String> {
    let valid_tail = |arg: &str| {
        arg.strip_prefix('+')
            .map_or_else(|| decimal(arg).is_some(), |n| decimal(n).is_some())
    };
    match words.as_slice() {
        [head, opt, ..] if head == "head" => {
            if let Some(arg) = opt
                .strip_prefix("-n")
                .or_else(|| opt.strip_prefix("--lines="))
                .or_else(|| opt.strip_prefix('-'))
                && decimal(arg).is_some()
            {
                let arg = arg.to_owned();
                words.splice(1..2, ["-n".to_owned(), arg]);
            } else if opt == "--lines" && words.get(2).is_some_and(|arg| decimal(arg).is_some()) {
                words[1] = "-n".to_owned();
            }
        }
        [tail, opt, ..] if tail == "tail" => {
            if let Some(arg) = opt
                .strip_prefix("-n")
                .or_else(|| opt.strip_prefix("--lines="))
                && valid_tail(arg)
            {
                let arg = arg.to_owned();
                words.splice(1..2, ["-n".to_owned(), arg]);
            } else if opt == "--lines" && words.get(2).is_some_and(|arg| valid_tail(arg)) {
                words[1] = "-n".to_owned();
            }
        }
        _ => {}
    }
    words
}

/// A recognized read: one of the forms `command` takes, or `cat FILE` piped
/// into one `head -n N`, `tail -n N`, `tail -n +N` or `sed -n` script, each
/// after an optional `cd DIR &&` and before an optional `| cat` or `| cut`.
pub struct ShellRead {
    /// The `cd DIR && ` that starts the command line, as written.
    prefix: String,
    /// The directory that `cd` enters.
    dir: Option<String>,
    file: String,
    range: LineRange,
    /// Where the read ends when a `| cat` follows it.
    unpiped: Option<usize>,
    /// A last `| cut` that keeps the start of each line.
    cut: Option<Cut>,
}

/// Whether a read of `lines` lines and `bytes` bytes keeps its text instead of an
/// outline: at most 150 lines and 6 KiB, or, when the client shows it whole, at
/// most `whole` lines, the `read_outline_lines` setting. In 30 days of this
/// project's Claude Code transcripts, a compacted shell read of at most 600
/// lines was read again 67% to 83% of the time and left the agent with 95% to
/// 127% of the bytes of the raw read (`scripts/read_followups.py`, 2026-11-20).
pub fn small(lines: usize, bytes: usize, whole: Option<u64>) -> bool {
    lines <= 150 && bytes <= 6144 || whole.is_some_and(|whole| lines as u64 <= whole)
}

pub use justless_core::text::secret_path;

/// The read a command line runs, if it is one of the forms `ShellRead` describes.
pub fn parse(line: &str) -> Option<ShellRead> {
    if !may_start_read(line) {
        return None;
    }
    let mut parts = split(line)?;
    // A last `| cat` or `| cat -` prints the read's bytes unchanged, and a last
    // `| cut` the start of each of its lines.
    let (mut unpiped, mut cut) = (None, None);
    if let [.., (_, "|"), (last, "")] = parts.as_slice() {
        let stage = &line[last.clone()];
        let cat = crate::agents::literal_command(stage)
            .is_some_and(|words| words == ["cat"] || words == ["cat", "-"]);
        let cutting = if cat { None } else { Cut::parse(stage) };
        if cat || cutting.is_some() {
            parts.pop();
            let read = parts.last_mut()?;
            read.1 = "";
            let end = read.0.end;
            match cutting {
                Some((bytes, width)) => {
                    let start = line[..end].trim_end_matches([' ', '\t']).len();
                    cut = Some(Cut {
                        stage: line[start..].to_owned(),
                        bytes,
                        width,
                    });
                }
                None => unpiped = Some(end),
            }
        }
    }
    let words = |at: usize| crate::agents::literal_command(&line[parts.get(at)?.0.clone()]);
    let (prefix, dir, first) = match parts.first()?.1 {
        "&&" => match words(0)?.as_slice() {
            [cd, dir] if cd == "cd" && !dir.starts_with('-') && !dir.contains(char::is_control) => {
                (
                    format!("{} ", &line[..parts[1].0.start]),
                    Some(dir.clone()),
                    1,
                )
            }
            _ => return None,
        },
        _ => (String::new(), None, 0),
    };
    let read = head_count(words(first)?);
    let read_refs: Vec<&str> = read.iter().map(String::as_str).collect();
    let (file, range) = match &parts[first..] {
        [(_, "")] => command_words(&read_refs)?,
        // A `cut` follows only a read that is one command, so the line has one pipe.
        [(_, "|"), (_, "")] if cut.is_none() => {
            let filter = head_count(words(first + 1)?);
            let (program, flag, address) = match filter.as_slice() {
                [program, flag, address] => (program.as_str(), flag.as_str(), address.as_str()),
                [program, flag, e_flag, address]
                    if program == "sed" && flag == "-n" && e_flag == "-e" =>
                {
                    ("sed", "-n", address.as_str())
                }
                _ => return None,
            };
            // `cat -n` and `nl -ba` number every line, `nl` with sections.
            let (file, numbered) = match read_refs.as_slice() {
                ["cat", file] => (*file, None),
                ["cat", "-n", file] => (*file, Some(Numbering::Cat)),
                ["nl", "-ba", file] => (*file, Some(Numbering::Nl)),
                ["bat" | "batcat", ..] => {
                    let (file, range) = bat_plain_command(&read_refs)?;
                    if !range.whole {
                        return None;
                    }
                    (file, None)
                }
                _ => return None,
            };
            let filters: &[&str] = if numbered.is_some() {
                &["head", "sed"]
            } else {
                &["head", "tail", "sed"]
            };
            if !filters.contains(&program) {
                return None;
            }
            let (_, mut range) = command_words(&[program, flag, address, file])?;
            range.numbered = numbered;
            (file, range)
        }
        _ => return None,
    };
    // A `git show` blob is routed only to be outlined, which `cut` would garble.
    if cut.is_some() && range.object {
        return None;
    }
    Some(ShellRead {
        prefix,
        dir,
        file: file.to_owned(),
        range,
        unpiped,
        cut,
    })
}

impl ShellRead {
    /// `line`, the command this read was parsed from, without its last `| cat`,
    /// so every hook judges the read as it would the read alone.
    pub fn unpiped<'l>(&self, line: &'l str) -> &'l str {
        self.unpiped
            .map_or(line, |end| line[..end].trim_end_matches([' ', '\t']))
    }

    /// Whether the read is a `git show` of an object, which falls back to the
    /// ordinary run report when it cannot be outlined.
    pub fn object(&self) -> bool {
        self.range.object
    }

    /// Whether the read is a `cat` of the whole file.
    pub fn whole(&self) -> bool {
        self.range.whole
    }

    /// Whether `cut` keeps only the start of each line the read prints.
    pub fn cut(&self) -> bool {
        self.cut.is_some()
    }

    /// Whether the command names a file that holds credentials or unredacted
    /// `.justless/` state, judged from its text for a prediction made without
    /// reading the files.
    pub fn names_secret(&self) -> bool {
        let file = if self.range.object {
            blob_path(&self.file).unwrap_or(&self.file)
        } else {
            &self.file
        };
        let joined = Path::new(self.dir.as_deref().unwrap_or("")).join(file);
        crate::read_gate::is_secret_read_path(&joined)
            || crate::read_gate::has_justless_state_segment(&joined.to_string_lossy())
    }

    /// Whether the read stays in `root` when it runs from `cwd`, judged from the
    /// command alone as `directory` and `Selection::open` judge it, for a read
    /// recorded in a transcript whose files may have changed since.
    pub fn inside(&self, root: &Path, cwd: &Path) -> bool {
        let dir = justless_graph::find::lexical(&cwd.join(self.dir.as_deref().unwrap_or("")));
        dir.starts_with(root)
            && (self.range.object
                || dir
                    .join(&self.file)
                    .strip_prefix(root)
                    .is_ok_and(|relative| {
                        !relative.components().any(|c| c == Component::ParentDir)
                    }))
    }

    /// The workspace directory the read runs in. Claude Code's main session keeps
    /// a `cd`, so once the command ran its `cwd` can already be the directory a
    /// relative `cd` entered, while a subagent's is where the command started.
    fn directory(&self, ws: &Workspace, cwd: &Path, ran: bool) -> Option<PathBuf> {
        let Some(dir) = &self.dir else {
            return Some(cwd.to_path_buf());
        };
        let entered: PathBuf = Path::new(dir)
            .components()
            .filter(|c| *c != Component::CurDir)
            .collect();
        let directory = match cwd.join(dir).canonicalize() {
            Ok(directory) if directory.is_dir() => directory,
            _ if ran
                && entered
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
                && cwd.ends_with(&entered) =>
            {
                cwd.to_path_buf()
            }
            _ => return None,
        };
        directory.starts_with(&ws.root).then_some(directory)
    }
}

/// One printed window, resolved against the file.
struct Window {
    first: usize,
    last: usize,
    bytes: Range<usize>,
}

struct Selection {
    source: Snapshot,
    /// The workspace file, or for a Git object its path, which picks the parser.
    file: String,
    /// For `git show`: the object name as the command gave it, and the blob id.
    object: Option<(String, String)>,
    windows: Vec<Window>,
    text: String,
    /// The last window stops at a requested line rather than at the end of
    /// the file, where sed and head implementations differ on a missing
    /// final newline.
    closed: bool,
    /// `text` numbers each line as `cat -n` or `nl -ba` does.
    numbered: Option<Numbering>,
}

impl Selection {
    fn new(source: Snapshot, file: &str, range: &LineRange) -> Option<Self> {
        let total = source.line_count();
        let mut windows: Vec<Window> = Vec::new();
        for span in &range.spans {
            let first = if span.from_end {
                total.checked_sub(span.first).map_or(1, |rest| rest + 1)
            } else {
                span.first
            };
            // sed prints overlapping or out-of-order addresses line by line,
            // repeating lines, so only ascending, disjoint windows are exact.
            if windows.last().is_some_and(|window| first <= window.last) {
                return None;
            }
            let (last, bytes) = source.line_window(first, span.last.unwrap_or(usize::MAX))?;
            windows.push(Window { first, last, bytes });
        }
        let mut text: String = windows
            .iter()
            .map(|window| &source.text[window.bytes.clone()])
            .collect();
        if let Some(numbering) = range.numbered {
            // Past six digits a number widens its column.
            let last = windows.last()?.last;
            if last > 999_999
                || numbering == Numbering::Nl
                    && source
                        .text
                        .lines()
                        .take(last)
                        .any(|line| matches!(line, "\\:" | "\\:\\:" | "\\:\\:\\:"))
            {
                return None;
            }
            text = windows
                .iter()
                .flat_map(|window| {
                    source.text[window.bytes.clone()]
                        .split_inclusive('\n')
                        .zip(window.first..)
                })
                .map(|(line, number)| format!("{number:>6}\t{line}"))
                .collect();
        }
        let closed = range.spans.last()?.last.is_some();
        Some(Self {
            source,
            file: file.to_owned(),
            object: None,
            windows,
            text,
            closed,
            numbered: range.numbered,
        })
    }

    /// The blob `git show SPEC` prints in `dir`, as `id` when the hook already
    /// resolved the name.
    fn object(
        ws: &Workspace,
        dir: &Path,
        spec: &str,
        id: Option<&str>,
        range: &LineRange,
    ) -> Option<Self> {
        let path = blob_path(spec)?;
        let cap = ws.settings().ok()?.max_file_bytes;
        let (id, text) = match id {
            Some(id) => (id.to_owned(), blob(dir, id, cap)?),
            None => object(dir, spec, cap)?,
        };
        let mut read = Self::new(Snapshot::from_text(path, text), path, range)?;
        read.object = Some((spec.to_owned(), id));
        Some(read)
    }

    /// How the outline header names the read.
    fn name(&self) -> &str {
        self.object.as_ref().map_or(&self.file, |(spec, _)| spec)
    }

    /// The windows as `read --shell-range` and the outline header name them.
    fn ranges(&self, separator: &str) -> String {
        let last = self.windows.len() - 1;
        self.windows
            .iter()
            .enumerate()
            .map(|(i, window)| {
                if i == last && !self.closed {
                    format!("+{}", window.first)
                } else {
                    format!("{}-{}", window.first, window.last)
                }
            })
            .collect::<Vec<_>>()
            .join(separator)
    }

    /// The `justless read --shell-range` command that prints this selection. With
    /// `raw` it prints the lines even where an outline would fit, for a read whose
    /// output feeds `cut`.
    fn shell_command(&self, ws: &Workspace, session: Option<&str>, raw: bool) -> String {
        let object = match &self.object {
            Some((_, id)) => format!(" --shell-object {id}"),
            None => String::new(),
        };
        let session = session
            .filter(|id| !id.is_empty())
            .map(|id| {
                format!(
                    " --shell-session {}",
                    &capture::source_digest(id.as_bytes())[..24]
                )
            })
            .unwrap_or_default();
        let numbered = match self.numbered {
            Some(Numbering::Cat) => " --shell-numbered cat",
            Some(Numbering::Nl) => " --shell-numbered nl",
            None => "",
        };
        format!(
            "justless --root {} read --shell-range {}{}{numbered}{object}{session} -- {}",
            shell_quote(&ws.root),
            self.ranges(","),
            if raw { RAW } else { "" },
            shell_quote(Path::new(self.name()))
        )
    }

    fn open(ws: &Workspace, cwd: &Path, file: &str, range: &LineRange) -> Option<Self> {
        if range.object {
            return cwd
                .starts_with(&ws.root)
                .then(|| Self::object(ws, cwd, file, None, range))?;
        }
        let path = cwd.join(file);
        let relative = path.strip_prefix(&ws.root).ok()?;
        if relative.components().any(|c| c == Component::ParentDir) {
            return None;
        }
        let relative: std::path::PathBuf = relative.components().collect();
        let file = relative.to_str()?;
        Self::new(Snapshot::open(ws, file).ok()?, file, range)
    }

    fn text(&self) -> &str {
        &self.text
    }

    /// Whether the read may print a credential or unredacted `.justless/`
    /// state: its file's name or folder marks it as sensitive or internal state,
    /// its YAML/JSON content declares a Kubernetes Secret manifest, or the lines
    /// it prints hold text that a run would redact.
    fn may_show_secret(&self) -> bool {
        let path = Path::new(&self.file);
        crate::read_gate::is_secret_read_path(path)
            || crate::read_gate::has_justless_state_segment(&self.file)
            || crate::read_gate::is_k8s_secret_manifest(path, &self.text)
            || crate::read_gate::is_k8s_secret_manifest(path, &self.source.text)
            || justless_core::redact::finds_secret(&self.text)
    }

    fn observe(&self, ws: &Workspace, outline: bool) {
        // A blob from a revision or the index is not the working file.
        if self.object.is_some() {
            return;
        }
        let digest = capture::source_digest(self.source.text.as_bytes());
        for window in &self.windows {
            history::saw_range(
                ws,
                &self.file,
                window.first,
                window.last,
                digest.clone(),
                outline,
            );
        }
    }

    /// The note that suggests the file's outline, on a session's third distinct
    /// range read of a large workspace file. See [`history::should_hint_outline`].
    /// A read of the whole file, or of a Git blob, is not a range read, and reads
    /// whose client names no session cannot be told apart by session.
    fn hint(&self, ws: &Workspace, session: Option<&str>) -> Option<String> {
        let whole = matches!(&self.windows[..], [window] if window.first == 1 && !self.closed);
        let session = session.filter(|session| !session.is_empty())?;
        if self.object.is_some() || whole {
            return None;
        }
        let lines = self.source.line_count();
        history::should_hint_outline(
            ws,
            session,
            &self.file,
            &self.ranges(","),
            (lines, self.source.text.len()),
        )
        .then(|| history::outline_hint(ws, &self.file, lines))
    }

    /// A read that keeps its text (see [`small`]). `shown` is whether Claude Code
    /// shows the result whole, not as a preview of a file it saved. The line
    /// threshold was measured on Claude Code, so other clients keep the earlier
    /// rule and pass false.
    fn small(&self, ws: &Workspace, shown: bool) -> bool {
        let whole = ws
            .settings()
            .ok()
            .filter(|_| shown)
            .map(|settings| settings.read_outline_lines);
        let lines: usize = self
            .windows
            .iter()
            .map(|window| window.last + 1 - window.first)
            .sum();
        small(lines, self.text.len(), whole)
    }

    fn outline(&mut self, ws: &Workspace, baseline: usize, claude: bool) -> Option<String> {
        let settings = ws.settings().ok()?;
        if settings.lossless_only {
            return None;
        }
        let path = Path::new(&self.file);
        if crate::read_gate::is_secret_read_path(path)
            || crate::read_gate::has_justless_state_segment(&self.file)
            || crate::read_gate::is_k8s_secret_manifest(path, &self.text)
            || crate::read_gate::is_k8s_secret_manifest(path, &self.source.text)
        {
            return None;
        }
        let bytes = self.text.len() as u64;
        // Claude Code drops the final newlines of a result it shows whole. A
        // baseline smaller than that is the preview of a result it saved to a file.
        let shown = claude && baseline >= self.text.trim_end_matches('\n').len();
        if self.small(ws, shown)
            || bytes > settings.max_run_bytes
            || settings.max_runs == 0
            || bytes > settings.max_archive_bytes
        {
            return None;
        }
        // Leave room for the exact command and the capture footer, including
        // the root when a nested project needs it.
        let budget = settings
            .context_budget
            .min(baseline / 2)
            .checked_sub(160 + 2 * ws.justless().len())?;
        self.source.index(&self.file).ok()?;
        if crate::agents::uncovered_code(&self.file, &self.source)?
            .iter()
            .any(|&i| {
                self.windows
                    .iter()
                    .any(|window| (window.first - 1..window.last).contains(&i))
            })
        {
            return None;
        }
        let shown = self
            .windows
            .iter()
            .map(|window| format!("{}-{}", window.first, window.last))
            .collect::<Vec<_>>()
            .join(", ");
        let mut outline = format!("{} lines {shown}\n", self.name());
        let mut count = 0;
        let mut shown = 0;
        for (name, kind, a, b) in self.source.symbols() {
            if kind == "text" {
                return None;
            }
            // A row for each symbol a window shows part of, not one that only
            // encloses a whole window, such as the impl around a method.
            let listed = self.windows.iter().any(|window| {
                a <= window.last && b >= window.first && !(a <= window.first && b >= window.last)
            });
            if kind == "import" || !listed {
                continue;
            }
            let row = format!("  L{a}-{b} {kind} {name}\n");
            count += 1;
            if shown + 1 == count && outline.len() + row.len() + 32 <= budget {
                outline.push_str(&row);
                shown += 1;
            }
        }
        if shown < 2 {
            return None;
        }
        if count > shown {
            outline.push_str(&format!("  … {} more symbols\n", count - shown));
        }
        // A digest or name cut out of a sensitive line must not escape redaction.
        if let Some(redactor) = justless_core::redact::for_run(ws).ok()?
            && matches!(redactor.text(self.text()), std::borrow::Cow::Owned(_))
        {
            return None;
        }
        Some(outline)
    }

    fn compact(
        &mut self,
        ws: &Workspace,
        baseline: usize,
        session: &str,
        claude: bool,
    ) -> Option<String> {
        let outline = self.outline(ws, baseline, claude)?;
        let words = self.command();
        let args: Vec<_> = words.iter().map(OsString::from).collect();
        let mut command = shlex::try_join(words.iter().map(String::as_str)).ok()?;
        if self.numbered.is_some() {
            let script = shlex::try_quote(&self.sed_script()).ok()?.into_owned();
            command = format!("{command} | sed -n {script}");
        }
        let origin = Origin {
            command,
            // Kept apart from `git show` patches, whose preview budget adapts
            // to how often their clipped runs are replayed.
            label: if self.object.is_some() {
                "git show REV:path".into()
            } else {
                words[0].clone()
            },
            note: String::new(),
            outline: Some(SourceOutline {
                text: outline,
                baseline,
                trim_footer: claude,
            }),
        };
        let result = capture::record(
            ws,
            &args,
            self.text().as_bytes(),
            0,
            ws.settings().ok()?.context_budget,
            session,
            &origin,
        )
        .ok()?;
        let mut text = String::new();
        for (_, bytes) in result.previews {
            text.push_str(std::str::from_utf8(&bytes).ok()?);
        }
        text.push_str(&result.footer);
        self.observe(ws, true);
        Some(text)
    }

    /// The `sed -n` script that prints these windows.
    fn sed_script(&self) -> String {
        let last = self.windows.len() - 1;
        self.windows
            .iter()
            .enumerate()
            .map(|(i, window)| {
                if i == last && !self.closed {
                    format!("{},$p", window.first)
                } else {
                    format!("{},{}p", window.first, window.last)
                }
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    /// The command that prints these bytes, which keys the archived run.
    fn command(&self) -> Vec<String> {
        if let Some((spec, _)) = &self.object {
            return vec!["git".into(), "show".into(), spec.clone()];
        }
        if let Some(numbering) = self.numbered {
            let [program, flag] = numbering.command();
            return [program, flag, &self.file].map(str::to_owned).to_vec();
        }
        let (program, address) = match (&self.windows[..], self.closed) {
            ([window], false) if window.first == 1 => return vec!["cat".into(), self.file.clone()],
            ([window], false) => ("tail", format!("+{}", window.first)),
            _ => ("sed", self.sed_script()),
        };
        [program, "-n", &address, &self.file]
            .map(str::to_owned)
            .to_vec()
    }
}

/// Other shell clients run a pure workspace read after the same `cd`. Leave the
/// native sed in charge where implementations disagree on an unterminated last
/// line. A `git show` is pinned to the blob its name resolves to now, and like a
/// `cat` rerouted only when an outline will shorten it. Claude Code runs the
/// command itself and `claude` checks it after, except a wide `cat` that the
/// range outline cannot show, which every client reroutes to the outline
/// `justless read` gives the whole file when there is one.
///
/// `checked` says the client checks the rewritten command before it runs it.
/// Another client would run it without asking, so a read that may print a
/// credential stays as written, for the client's own approval.
pub fn rewrite(
    ws: &Workspace,
    cwd: &Path,
    shell: &ShellRead,
    session: Option<&str>,
    claude: bool,
    checked: bool,
) -> Option<String> {
    // A count from the end is resolved here, before the command runs, so a file
    // that grows in between would print other lines. Only the post-run hook,
    // which checks the bytes the command printed, takes `tail -n N`.
    if ws.settings().is_ok_and(|s| s.lossless_only)
        || (claude && !shell.whole())
        || shell.range.spans.iter().any(|span| span.from_end)
    {
        return None;
    }
    let mut read = Selection::open(
        ws,
        &shell.directory(ws, cwd, false)?,
        &shell.file,
        &shell.range,
    )?;
    if read.closed && !read.text().ends_with('\n')
        || crate::read_gate::has_justless_state_segment(&read.file)
        || !checked && read.may_show_secret()
    {
        return None;
    }
    // A read into `cut` prints its lines as they are into the stage as written, so
    // `cut` itself prints the result. Claude Code runs it as written.
    if let Some(cut) = &shell.cut {
        return (!claude).then(|| {
            format!(
                "{}{}{}",
                shell.prefix,
                read.shell_command(ws, session, true),
                cut.stage
            )
        });
    }
    let small = read.small(ws, claude);
    if shell.whole() && (small || read.outline(ws, read.text.len(), claude).is_none()) {
        return (!small)
            .then(|| crate::agents::read_instead(ws, &ws.root, &read.file))?
            .map(|instead| format!("{}{instead}", shell.prefix));
    }
    if claude {
        return None;
    }
    if read.object.is_some() {
        read.outline(ws, read.text.len(), false)?;
    }
    Some(format!(
        "{}{}",
        shell.prefix,
        read.shell_command(ws, session, false)
    ))
}

/// A read a Codex command list runs as one of its commands, as `parse` takes it,
/// that `piece` can print before it runs: not a `git show` blob, which takes the
/// run route there, and not counted from the end of the file.
pub fn parse_script(line: &str) -> Option<ShellRead> {
    parse(line).filter(|read| {
        read.prefix.is_empty()
            && !read.range.object
            && !read.range.spans.iter().any(|span| span.from_end)
    })
}

/// The `justless read` that replaces a read in a Codex command list run from
/// `cwd`. Nothing in a list Codex approves may run as written, so a small file,
/// which a single read leaves alone, gets the command too, and it prints the same
/// bytes. A read counted from the end, a file outside the workspace, one that
/// cannot be read as text and a closed range that ends without a newline leave the
/// list as written, and so does, unless the client is `checked` (see [`rewrite`]),
/// a read that may print a credential.
pub fn piece(
    ws: &Workspace,
    cwd: &Path,
    shell: &ShellRead,
    session: Option<&str>,
    checked: bool,
) -> Option<String> {
    if ws.settings().is_ok_and(|s| s.lossless_only)
        || shell.range.object
        || shell.range.spans.iter().any(|span| span.from_end)
    {
        return None;
    }
    let mut read = Selection::open(
        ws,
        &shell.directory(ws, cwd, false)?,
        &shell.file,
        &shell.range,
    )?;
    if read.closed && !read.text().ends_with('\n')
        || crate::read_gate::has_justless_state_segment(&read.file)
        || !checked && read.may_show_secret()
    {
        return None;
    }
    if let Some(cut) = &shell.cut {
        return Some(format!(
            "{}{}",
            read.shell_command(ws, session, true),
            cut.stage
        ));
    }
    if shell.whole()
        && !read.small(ws, false)
        && read.outline(ws, read.text.len(), false).is_none()
        && let Some(instead) = crate::agents::read_instead(ws, &ws.root, &read.file)
    {
        return Some(instead);
    }
    Some(read.shell_command(ws, session, false))
}

/// `read --shell-range`: `file` is a workspace file, or with `object` the name
/// a `git show` gave blob `object`. A range that ends in `,raw` prints the lines
/// even where an outline would fit.
pub fn read(
    ws: &Workspace,
    file: &str,
    object: Option<&str>,
    (range, numbered): (&str, Option<Numbering>),
    session: &str,
) -> Result<()> {
    let (range, raw) = match range.strip_suffix(RAW) {
        Some(range) => (range, true),
        None => (range, false),
    };
    let mut range = LineRange::parse(range)
        .context("expected positive line ranges A-B or +N, joined by commas")?;
    range.numbered = numbered;
    let read = match object {
        Some(id) => Some(
            Selection::object(ws, &ws.cwd, file, Some(id), &range)
                .with_context(|| format!("read Git blob {id} as {file}"))?,
        ),
        None => Selection::new(Snapshot::open(ws, file)?, file, &range),
    };
    let Some(mut read) = read else {
        return Ok(());
    };
    let mut out = io::stdout().lock();
    let compacted = if raw {
        None
    } else {
        read.compact(ws, read.text.len(), session, false)
    };
    if let Some(text) = compacted {
        out.write_all(text.as_bytes())?;
    } else {
        out.write_all(read.text().as_bytes())?;
        // Lines that `cut` shows the start of still count as read, so a repeat
        // counts and a later outline of the file is credited in full.
        read.observe(ws, false);
    }
    // The lines go out before any note, and an error writing them is left, as
    // before, to the flush at exit.
    let flushed = out.flush().is_ok();
    drop(out);
    // A note on stderr cannot reach the program that reads stdout, unless the
    // two are one stream, and then the read is not counted towards it. Without
    // `--shell-session`, the session is "terminal". An error writing the note
    // never fails the read.
    if flushed
        && stderr_apart()
        && let Some(hint) = read.hint(ws, Some(session).filter(|s| *s != "terminal"))
    {
        let _ = writeln!(io::stderr(), "{hint}");
    }
    Ok(())
}

/// Whether stderr is a terminal or another file than stdout, so a note written
/// to it stays out of the output a pipe or file takes from stdout.
fn stderr_apart() -> bool {
    use std::io::IsTerminal;
    if io::stderr().is_terminal() {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::fd::{AsFd, BorrowedFd};
        use std::os::unix::fs::MetadataExt;
        let stat = |fd: BorrowedFd<'_>| {
            std::fs::File::from(fd.try_clone_to_owned().ok()?)
                .metadata()
                .ok()
        };
        if let (Some(out), Some(err)) = (stat(io::stdout().as_fd()), stat(io::stderr().as_fd())) {
            return (out.dev(), out.ino()) != (err.dev(), err.ino());
        }
    }
    false
}

/// The selection a Claude Code Bash result printed, its session's directory and
/// the bytes Claude Code would show, when the result is exactly those bytes.
fn ran(ws: &Workspace, input: &Value, shell: &ShellRead) -> Option<(Selection, PathBuf, usize)> {
    let response = &input["tool_response"];
    if !response["stderr"].as_str()?.is_empty()
        || response["returnCodeInterpretation"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    let cwd = input["cwd"]
        .as_str()
        .map(Path::new)
        .unwrap_or(&ws.cwd)
        .canonicalize()
        .ok()?;
    let read = Selection::open(
        ws,
        &shell.directory(ws, &cwd, true)?,
        &shell.file,
        &shell.range,
    )?;
    let stdout = response["stdout"].as_str()?;
    let persisted = response["persistedOutputPath"].as_str();
    let stored;
    let (output, baseline) = if let Some(path) = persisted {
        stored = crate::postroute::read_persisted(path, &response["persistedOutputSize"], stdout)?;
        (
            std::str::from_utf8(&stored).ok()?,
            stdout
                .chars()
                .take(crate::postroute::PREVIEW_CHARS)
                .map(char::len_utf8)
                .sum(),
        )
    } else {
        (stdout, stdout.len())
    };
    let selected = read.text();
    let printed = match &shell.cut {
        Some(cut) => cut.printed(selected, output),
        None => {
            output == selected || persisted.is_none() && selected.trim_end_matches('\n') == output
        }
    };
    if !printed {
        return None;
    }
    // BSD and GNU sed differ at an unterminated EOF. A post hook can keep
    // either client's original result without reconstructing that final byte.
    if read.closed && !selected.ends_with('\n') {
        return None;
    }
    Some((read, cwd, baseline))
}

/// Claude executes the original command itself and checks permissions on the original command.
/// Accept the result only if it matches the selected source bytes. A result this
/// cannot outline, other than a small read that keeps its text, gets `fallback`.
pub fn claude(
    ws: &Workspace,
    input: &Value,
    shell: &ShellRead,
    fallback: impl FnOnce() -> Option<Value>,
) -> Option<Value> {
    if shell.names_secret() {
        return None;
    }
    let Some((mut read, cwd, baseline)) = ran(ws, input, shell) else {
        return fallback();
    };
    if read.may_show_secret() {
        return None;
    }
    let id = input["session_id"].as_str();
    let digest = id.map(|s| capture::source_digest(s.as_bytes())[..24].to_owned());
    let session = digest.as_deref().unwrap_or("terminal");
    let working = ws.working_in(&cwd);
    // Claude Code shows a result it saved to a file as a preview of its first
    // characters. The agent did not see the lines whole, so the read is recorded
    // as an outline of them, which never counts as a repeated read.
    let saved = input["tool_response"]["persistedOutputPath"].is_string();
    let shown = if shell.cut.is_some() {
        // Only the read list reproduces `cut`, so only its report replaces the
        // result, and records what it showed. A result it leaves counts as read,
        // like the read alone.
        let shown = fallback();
        if shown.is_none() {
            read.observe(ws, saved);
        }
        shown
    } else if let Some(text) = read.compact(&working, baseline, session, true) {
        let mut updated = input["tool_response"].as_object()?.clone();
        updated.insert("stdout".into(), json!(text));
        for key in [
            "persistedOutputPath",
            "persistedOutputSize",
            "stdoutHoldsOutputEnd",
        ] {
            updated.remove(key);
        }
        Some(
            json!({"hookSpecificOutput":{"hookEventName":"PostToolUse","updatedToolOutput":updated}}),
        )
    } else {
        let other = (!read.small(ws, !saved)).then(fallback).flatten();
        if other.is_none() {
            read.observe(ws, saved);
        }
        other
    };
    // Reads count toward the note by session, so only in one the client names.
    let named = digest
        .as_deref()
        .filter(|_| id.is_some_and(|id| !id.is_empty()));
    let Some(hint) = read.hint(&working, named) else {
        return shown;
    };
    // The note goes to the model beside the result, never into it.
    let mut shown =
        shown.unwrap_or_else(|| json!({"hookSpecificOutput":{"hookEventName":"PostToolUse"}}));
    let output = &mut shown["hookSpecificOutput"];
    let context = match output["additionalContext"].as_str() {
        Some(context) => format!("{context}\n{hint}"),
        None => hint,
    };
    output["additionalContext"] = json!(context);
    Some(shown)
}

#[cfg(test)]
mod tests {
    use super::{Cut, Span, blob_path, command, parse, parse_script};

    #[test]
    fn a_read_into_a_literal_first_columns_cut_keeps_the_stage_as_written() {
        // (line, `cd` prefix, file and range, the stage as written, counts bytes, width)
        for (line, prefix, read, stage, bytes, width) in [
            (
                "sed -n '10,40p' a.rs | cut -c1-120",
                "",
                "a.rs 10-40",
                " | cut -c1-120",
                false,
                120,
            ),
            (
                "sed -n 10,40p a.rs|cut -c 1-80",
                "",
                "a.rs 10-40",
                "|cut -c 1-80",
                false,
                80,
            ),
            (
                "head -n 30 a.rs | cut -b1-20",
                "",
                "a.rs 1-30",
                " | cut -b1-20",
                true,
                20,
            ),
            (
                "tail -n +5 a.rs \t|  cut -b 1-20  ",
                "",
                "a.rs +5",
                " \t|  cut -b 1-20  ",
                true,
                20,
            ),
            (
                "cat a.rs | cut -c-60",
                "",
                "a.rs +1",
                " | cut -c-60",
                false,
                60,
            ),
            (
                "sed -n '1,5p;9,12p' a.rs | cut -c -7",
                "",
                "a.rs 1-5,9-12",
                " | cut -c -7",
                false,
                7,
            ),
            (
                "bat -pp -r 3:9 a.rs | cut '-b1-9'",
                "",
                "a.rs 3-9",
                " | cut '-b1-9'",
                true,
                9,
            ),
            (
                "cd src && sed -n 1,5p a.rs | cut \"-c\" 1-9",
                "cd src && ",
                "a.rs 1-5",
                " | cut \"-c\" 1-9",
                false,
                9,
            ),
        ] {
            let parsed = parse(line).unwrap_or_else(|| panic!("not a read: {line}"));
            let spans: Vec<String> = parsed
                .range
                .spans
                .iter()
                .map(|span| match span.last {
                    Some(last) => format!("{}-{last}", span.first),
                    None => format!("+{}", span.first),
                })
                .collect();
            assert_eq!(parsed.prefix, prefix, "{line}");
            assert_eq!(
                format!("{} {}", parsed.file, spans.join(",")),
                read,
                "{line}"
            );
            let cut = parsed.cut.as_ref().unwrap();
            assert_eq!(
                (cut.stage.as_str(), cut.bytes, cut.width),
                (stage, bytes, width),
                "{line}"
            );
            assert!(line.ends_with(&cut.stage), "{line}");
            assert_eq!(parse_script(line).is_some(), prefix.is_empty(), "{line}");
        }
        // Only `cut -c` or `-b` with a literal range from the first column, as the
        // one stage after a read that is one command, and nothing else.
        for line in [
            "sed -n 10,40p a.rs | cut -f1 -d:",
            "sed -n 10,40p a.rs | cut -d: -f1",
            "sed -n 10,40p a.rs | cut -d'|' -f1",
            "sed -n 10,40p a.rs | sh",
            "sed -n 10,40p a.rs | bash -c cut",
            "sed -n 10,40p a.rs | awk '{print}'",
            "sed -n 10,40p a.rs | xargs cut -c1-9",
            "sed -n 10,40p a.rs | tuc -c1-9",
            "sed -n 10,40p a.rs | /usr/bin/cut -c1-9",
            "sed -n 10,40p a.rs | cut -c2-60",
            "sed -n 10,40p a.rs | cut -c1-",
            "sed -n 10,40p a.rs | cut -c-",
            "sed -n 10,40p a.rs | cut -c1-0",
            "sed -n 10,40p a.rs | cut -c-0",
            "sed -n 10,40p a.rs | cut -c1-08",
            "sed -n 10,40p a.rs | cut -c1--8",
            "sed -n 10,40p a.rs | cut -c+1-8",
            "sed -n 10,40p a.rs | cut -c1-99999999999999999999999",
            "sed -n 10,40p a.rs | cut -c1-60,70-80",
            "sed -n 10,40p a.rs | cut -c1-60 a.rs",
            "sed -n 10,40p a.rs | cut -c1-60 -",
            "sed -n 10,40p a.rs | cut -c 1-60 -",
            "sed -n 10,40p a.rs | cut -c1-60 --",
            "sed -n 10,40p a.rs | cut -s -c1-60",
            "sed -n 10,40p a.rs | cut -c1-60 -s",
            "sed -n 10,40p a.rs | cut -n -b1-60",
            "sed -n 10,40p a.rs | cut -bc1-60",
            "sed -n 10,40p a.rs | cut -tc1-60",
            "sed -n 10,40p a.rs | cut -c 1-60 -c 1-5",
            "sed -n 10,40p a.rs | cut --characters=1-60",
            "sed -n 10,40p a.rs | cut --bytes 1-60",
            "sed -n 10,40p a.rs | cut",
            "sed -n 10,40p a.rs | cut -c",
            "sed -n 10,40p a.rs | cut -c$W",
            "sed -n 10,40p a.rs | cut -c1-$W",
            "sed -n 10,40p a.rs | cut -c\"1-$W\"",
            "sed -n 10,40p a.rs | cut -c1-`echo 5`",
            "sed -n 10,40p a.rs | cut -c1-$(echo 5)",
            "sed -n 10,40p a.rs | cut -c1-6'0",
            "sed -n 10,40p a.rs | cut -c1-60 > out",
            "sed -n 10,40p a.rs | cut -c1-60 2>&1",
            "sed -n 10,40p a.rs | cut -c1-60 < a.rs",
            "sed -n 10,40p a.rs | cut -c1-60 | cat",
            "sed -n 10,40p a.rs | cut -c1-60 | cut -c1-9",
            "sed -n 10,40p a.rs | cut -c1-60; rm a.rs",
            "sed -n 10,40p a.rs | cut -c1-60 && rm a.rs",
            "sed -n 10,40p a.rs | cut -c1-60 &",
            "sed -n 10,40p a.rs | cut -c1-60\n",
            "sed -n 10,40p a.rs | cut -c\u{ff11}-60",
            "sed -n 10,40p a.rs |& cut -c1-60",
            "sed -n 10,40p a.rs || cut -c1-60",
            "sed -n 10,40p a.rs 2>&1 | cut -c1-60",
            "sed -n 10,40p $F | cut -c1-60",
            "cat a.rs | head -n 5 | cut -c1-60",
            "nl -ba a.rs | sed -n 1,5p | cut -c1-60",
            "cat a.rs | cat | cut -c1-60",
            "cat -n a.rs | cut -c1-60",
            "git show HEAD:a.rs | cut -c1-60",
            "tail -n 5 a.rs | head -n 2 | cut -c1-60",
            "| cut -c1-60",
            "cut -c1-60 a.rs",
        ] {
            assert!(parse(line).is_none(), "{line}");
        }
    }

    #[test]
    fn cut_output_is_checked_as_gnu_or_bsd_cut_counts_it() {
        let cut = |stage: &str| {
            let (bytes, width) = Cut::parse(stage).unwrap();
            Cut {
                stage: stage.into(),
                bytes,
                width,
            }
        };
        // Each line keeps its first columns and a newline, also the last.
        let text = "fn alpha() {}\n\nfn beta() {}";
        assert_eq!(
            cut("cut -c1-4").apply(text, false).as_deref(),
            Some("fn a\n\nfn b\n")
        );
        // GNU `cut -c` counts bytes like `-b`; BSD `cut -c` counts characters.
        let text = "héllo wörld\nabc\n";
        assert_eq!(
            cut("cut -c1-2").apply(text, true).as_deref(),
            Some("hé\nab\n")
        );
        assert_eq!(
            cut("cut -c1-3").apply(text, false).as_deref(),
            Some("hé\nabc\n")
        );
        // Bytes that split a character are not text the hook checks against.
        assert_eq!(cut("cut -b1-2").apply(text, false), None);
        assert!(cut("cut -c1-2").printed(text, "hé\nab"));
        assert!(cut("cut -c1-3").printed(text, "hé\nabc\n"));
        assert!(cut("cut -c1-3").printed(text, "hél\nabc"));
        assert!(!cut("cut -b1-3").printed(text, "hél\nabc"));
        assert!(!cut("cut -c1-3").printed(text, "héllo wörld\nabc"));
        assert!(!cut("cut -c1-3").printed(text, "hé\nabc\nmore"));
    }

    #[test]
    fn git_show_names_a_file_in_a_revision_or_the_index() {
        let words = |text: &str| shlex::split(text).unwrap();
        for (spec, path) in [
            ("HEAD:src/a.rs", "src/a.rs"),
            ("HEAD~1:./a.rs", "a.rs"),
            (":a.rs", "a.rs"),
            ("main^:a", "a"),
            ("@~2:a/b.py", "a/b.py"),
        ] {
            assert_eq!(blob_path(spec), Some(path), "{spec}");
        }
        for spec in [
            "HEAD",
            "HEAD:",
            "HEAD:./",
            ":/fix",
            ":0:a.rs",
            "HEAD:../a",
            "HEAD^{tree}:a",
            "-p:a",
            "HEAD:src/",
            "a b:c",
        ] {
            assert_eq!(blob_path(spec), None, "{spec}");
        }
        let unpaged = words("git --no-pager show HEAD:a.rs");
        let (spec, range) = command(&unpaged).unwrap();
        assert!(spec == "HEAD:a.rs" && range.object);
        for text in [
            "git show HEAD",
            "git show HEAD:a.rs b.rs",
            "git show -p HEAD:a.rs",
            "git -C x show HEAD:a.rs",
        ] {
            assert!(command(&words(text)).is_none(), "{text}");
        }
    }

    #[test]
    fn cat_cd_and_piped_reads_are_the_single_file_read() {
        let shown = |line: &str| {
            parse(line).map(|read| {
                let spans = read.range.spans.iter().map(|span| match span {
                    Span { from_end: true, .. } => format!("-{}", span.first),
                    Span { last: None, .. } => format!("+{}", span.first),
                    Span {
                        last: Some(last), ..
                    } => format!("{}-{last}", span.first),
                });
                let kind = match read.range.numbered {
                    Some(numbering) => numbering.command().join(" ").replace(' ', ""),
                    None if read.whole() => "cat".into(),
                    None => String::new(),
                };
                let kind = if kind.is_empty() {
                    kind
                } else {
                    format!(" {kind}")
                };
                let kind = if read.object() { " object" } else { &kind };
                format!(
                    "{}{}:{} {}{kind}",
                    read.prefix,
                    read.dir.as_deref().unwrap_or(""),
                    read.file,
                    spans.collect::<Vec<_>>().join(",")
                )
            })
        };
        for (line, read) in [
            ("cat src/a.rs", ":src/a.rs +1 cat"),
            ("cat 'a|b && c.rs'", ":a|b && c.rs +1 cat"),
            ("cd src && cat a.rs", "cd src && src:a.rs +1 cat"),
            (
                "cd 'my dir'&&sed -n '5,9p' a.rs",
                "cd 'my dir'&& my dir:a.rs 5-9",
            ),
            ("cd ./x && head -n 40 a.rs", "cd ./x && ./x:a.rs 1-40"),
            (
                "cd x && git show HEAD:./a.rs",
                "cd x && x:HEAD:./a.rs +1 object",
            ),
            ("cat a.rs | head -n 40", ":a.rs 1-40"),
            ("cat ä\u{3000}.rs | head -n 2", ":ä\u{3000}.rs 1-2"),
            ("cat a.rs | tail -n 30", ":a.rs -30"),
            ("cat a.rs|tail -n +30", ":a.rs +30"),
            ("cat a.rs | sed -n '1,2p;8,9p'", ":a.rs 1-2,8-9"),
            ("cd x && cat a.rs | sed -n 3,4p", "cd x && x:a.rs 3-4"),
            ("sed -n '1,200p' a.rs | cat", ":a.rs 1-200"),
            ("cd x && head -n 30 a.rs | cat -", "cd x && x:a.rs 1-30"),
            ("cat a.rs | head -n 40 | cat", ":a.rs 1-40"),
            ("cat a.rs|cat", ":a.rs +1 cat"),
            ("cat -n a.rs | sed -n '5,9p'", ":a.rs 5-9 cat-n"),
            ("cat -n a.rs | head -n 40", ":a.rs 1-40 cat-n"),
            ("cat a.rs | head -40", ":a.rs 1-40"),
            ("head -25 a.rs", ":a.rs 1-25"),
            ("head -n5 a.rs", ":a.rs 1-5"),
            ("cat a | head -n5", ":a 1-5"),
            ("head --lines=12 a.rs", ":a.rs 1-12"),
            ("head --lines 12 a.rs", ":a.rs 1-12"),
            ("cat a.rs | head --lines=12", ":a.rs 1-12"),
            ("tail -n20 a.rs", ":a.rs -20"),
            ("tail -n+30 a.rs", ":a.rs +30"),
            ("tail --lines=20 a.rs", ":a.rs -20"),
            ("tail --lines=+30 a.rs", ":a.rs +30"),
            ("tail --lines +30 a.rs", ":a.rs +30"),
            ("cat a.rs | tail -n+10", ":a.rs +10"),
            ("cat a.rs | tail -n10", ":a.rs -10"),
            ("sed -n '10,$p' a.rs", ":a.rs +10"),
            ("sed -n '1,5p;10,$p' a.rs", ":a.rs 1-5,+10"),
            ("cat a.rs | sed -n '10,$p'", ":a.rs +10"),
            ("nl -ba a.rs | sed -n '10,$p'", ":a.rs +10 nl-ba"),
            ("cat -n a.rs | head -7", ":a.rs 1-7 cat-n"),
            (
                "nl -ba a.rs | sed -n '5,9p;20,30p'",
                ":a.rs 5-9,20-30 nl-ba",
            ),
            (
                "cd x && nl -ba a.rs | head -n 3 | cat",
                "cd x && x:a.rs 1-3 nl-ba",
            ),
            ("git show HEAD:a.rs | cat", ":HEAD:a.rs +1 object"),
            ("git -P show HEAD:a.rs", ":HEAD:a.rs +1 object"),
            (
                "git --no-pager --no-optional-locks show HEAD:./a.rs",
                ":HEAD:./a.rs +1 object",
            ),
        ] {
            assert_eq!(shown(line).as_deref(), Some(read), "{line}");
        }
        for line in [
            "cat a b",
            "cat -n a",
            "cat -A a",
            "cat -- a",
            "cat *.rs",
            "cat a > b",
            "cat <<EOF",
            "cat a | head",
            "cat a | head -05",
            "head -n05 a.rs",
            "head -n+5 a.rs",
            "head --lines=-5 a.rs",
            "tail -n+0 a.rs",
            "tail -c5 a.rs",
            "sed -n '10,$p;20,30p' a.rs",
            "sed -n '0,$p' a.rs",
            "cat a | grep -n x",
            "cat a | head -n 5 | tail -n 2",
            "cat a b | head -n 1",
            "sed -n 1,2p a | head -n 1",
            "cat -n a | tail -n 2",
            "cat -n a | head",
            "cat -b a | head -n 2",
            "nl a | sed -n 1,2p",
            "nl -b a a | sed -n 1,2p",
            "sed -n 1,2p a | nl -ba",
            "cat -n a b | head -n 2",
            "cat a |& head -n 2",
            "cat a &",
            "cat a && cat b",
            "true && cat a",
            "cd x; cat a",
            "cd x || cat a",
            "cd x && cd y && cat a",
            "cd && cat a",
            "cd - && cat a",
            "cd $HOME && cat a",
            "cd ~/x && cat a",
            "cat ~/a",
            "cat a | cat | cat",
            "cat a | cat -n",
            "cat a | cat -u",
            "cat a | cat b",
            "cat a b | cat",
            "cat a && cat",
            "cd x && cat",
            "| cat",
        ] {
            assert_eq!(shown(line), None, "{line}");
        }
    }

    #[test]
    fn bat_plain_sed_flags_and_fail_closed_reads() {
        let shown = |line: &str| {
            parse(line).map(|read| {
                let spans = read
                    .range
                    .spans
                    .iter()
                    .map(|span| match span {
                        Span { from_end: true, .. } => format!("-{}", span.first),
                        Span { last: None, .. } => format!("+{}", span.first),
                        Span {
                            last: Some(last), ..
                        } => format!("{}-{last}", span.first),
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                format!(
                    "{}{}:{} {}{}",
                    read.prefix,
                    read.dir.as_deref().unwrap_or(""),
                    read.file,
                    spans,
                    if read.whole() { " whole" } else { "" }
                )
            })
        };
        for (line, expected) in [
            ("bat --plain src/a.rs", ":src/a.rs +1 whole"),
            ("bat -p src/a.rs", ":src/a.rs +1 whole"),
            (
                "bat -pp --paging=never --color=never src/a.rs",
                ":src/a.rs +1 whole",
            ),
            (
                "batcat --style=plain 'my dir/a.rs'",
                ":my dir/a.rs +1 whole",
            ),
            ("bat -p -r 10:50 a.rs", ":a.rs 10-50"),
            ("bat --plain --line-range=10: a.rs", ":a.rs +10"),
            ("batcat -p -r :25 a.rs", ":a.rs 1-25"),
            ("bat --plain a.rs | head -n 40", ":a.rs 1-40"),
            (
                "cd src && bat -p \"a b.rs\" | cat",
                "cd src && src:a b.rs +1 whole",
            ),
            ("sed -ne '1,20p' a.rs", ":a.rs 1-20"),
            ("sed -n -e '42p' a.rs", ":a.rs 42-42"),
            ("cat a.rs | sed -ne '5,10p'", ":a.rs 5-10"),
        ] {
            assert_eq!(shown(line).as_deref(), Some(expected), "{line}");
        }
        for rejected in [
            "bat src/a.rs",
            "bat -n src/a.rs",
            "bat -p -n src/a.rs",
            "bat -p --color=always src/a.rs",
            "bat -p --style=full src/a.rs",
            "bat -p a.rs b.rs",
            "bat -p *.rs",
            "bat -p a.rs > out.txt",
            "bat -p a.rs | grep foo",
            "bat -p -r 20:10 a.rs",
            "bat -p -r 0:5 a.rs",
            "bat -p -r 1:5 -r 10:20 a.rs",
            "bat -p -r 1:5 a.rs | head -n 2",
            "cat 'unclosed",
            "cargo test --locked",
            "git status",
        ] {
            assert_eq!(shown(rejected), None, "{rejected}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn p0_shellread_blocks_tfvars_tfstate_k8s_secrets_and_justless_state() {
        use super::{Workspace, parse_script, piece, rewrite};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::for_hook(Some(&root), None).unwrap();

        let tfvars = (0..80)
            .map(|i| format!("var_{i:02} = \"value-{i:02}\"\n"))
            .collect::<String>();
        let tfstate = "{\n  \"version\": 4,\n  \"resources\": []\n}\n".repeat(15);
        let k8s_secret_named = (0..80)
            .map(|i| format!("  key_{i:02}: dmFsdWUt{i:02}\n"))
            .collect::<String>();
        let k8s_bundle = format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: app-creds\ndata:\n{k8s_secret_named}"
        );
        let k8s_flow =
            "{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"data\":{\"db\":\"c2VjcmV0\"}}\n"
                .repeat(60);
        let k8s_json = "{\n  \"apiVersion\": \"v1\",\n  \"kind\": \"Secret\",\n  \"data\": {\"db\": \"c2VjcmV0\"}\n}\n";
        let raw_stdout = (0..120)
            .map(|i| format!("archived raw output line {i:03}\n"))
            .collect::<String>();
        let normal_rs = (0..80)
            .map(|i| format!("pub fn f_{i:02}() -> usize {{ {i} }}\n"))
            .collect::<String>();

        std::fs::write(root.join("prod.tfvars"), &tfvars).unwrap();
        std::fs::write(root.join("terraform.tfstate"), &tfstate).unwrap();
        std::fs::write(root.join("k8s-secret.yaml"), &k8s_bundle).unwrap();
        std::fs::create_dir_all(root.join("k8s")).unwrap();
        std::fs::write(root.join("k8s/bundle.yaml"), &k8s_bundle).unwrap();
        std::fs::write(root.join("k8s/flow.yaml"), &k8s_flow).unwrap();
        std::fs::write(root.join("k8s/bundle.json"), k8s_json).unwrap();
        std::fs::create_dir_all(root.join(".justless/runs/run-abc")).unwrap();
        std::fs::write(root.join(".justless/runs/run-abc/stdout"), &raw_stdout).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), &normal_rs).unwrap();

        // Unchecked (auto-approving) clients MUST NOT rewrite any secret or `.justless/` read.
        for cmd in [
            "head -n 50 prod.tfvars",
            "head -n 50 k8s-secret.yaml",
            "head -n 50 terraform.tfstate",
            "head -n 50 k8s/bundle.yaml",
            "sed -n '20,60p' k8s/bundle.yaml",
            "head -n 50 k8s/flow.yaml",
            "head -n 50 k8s/bundle.json",
            "sed -n '1,100p' .justless/runs/run-abc/stdout",
            "cd .justless/runs/run-abc && head -n 50 stdout",
        ] {
            let parsed = parse(cmd).unwrap_or_else(|| panic!("expected parse for `{cmd}`"));
            assert_eq!(
                rewrite(&ws, &root, &parsed, Some("sess-1"), false, false),
                None,
                "rewrite(checked=false) must refuse `{cmd}`"
            );
            if let Some(script_read) = parse_script(cmd) {
                assert_eq!(
                    piece(&ws, &root, &script_read, Some("sess-1"), false),
                    None,
                    "piece(checked=false) must refuse `{cmd}`"
                );
            }
        }

        // `names_secret` flags secret filenames and `.justless/` segments case-insensitively.
        for cmd in [
            "head -n 50 prod.tfvars",
            "head -n 50 k8s-secret.yaml",
            "head -n 50 k8s-secret.json",
            "head -n 50 terraform.tfstate",
            "sed -n '1,100p' .justless/runs/run-abc/stdout",
            "sed -n '1,100p' .JUSTLESS/runs/run-abc/stdout",
            "cd .JustLess/runs/run-abc && head -n 50 stdout",
        ] {
            let parsed = parse(cmd).unwrap_or_else(|| panic!("expected parse for `{cmd}`"));
            assert!(parsed.names_secret(), "names_secret must flag `{cmd}`");
        }

        // Even with `checked = true`, `.justless/` state paths are never rewritten.
        let justless_read = parse("sed -n '1,100p' .justless/runs/run-abc/stdout").unwrap();
        assert_eq!(
            rewrite(&ws, &root, &justless_read, Some("sess-1"), false, true),
            None,
            "rewrite(checked=true) must still refuse .justless/ state"
        );

        // Control: ordinary source reads still rewrite normally.
        let ok = parse("head -n 50 src/lib.rs").unwrap();
        assert!(!ok.names_secret());
        assert!(
            rewrite(&ws, &root, &ok, Some("sess-1"), false, false)
                .is_some_and(|cmd| cmd.contains("read --shell-range 1-50"))
        );
    }
}
