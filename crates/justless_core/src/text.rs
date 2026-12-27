//! Shared Layer 0 leaf primitives used across command views, syntax parsers,
//! run state, code graph, hooks and analytics.
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Parsers recurse once per level of source nesting, so a deep but valid file
/// needs more stack than the default main thread has.
pub const STACK_BYTES: usize = 512 << 20;

/// The largest `limit` an MCP tool takes. A cut notice that a tool can return
/// never suggests more.
pub const MCP_MAX_LIMIT: usize = 1000;

/// ANSI CSI escape sequence matcher.
pub static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("ANSI pattern"));

/// Set while `justless rewrite` asks a hook, so the hook records nothing.
static PREVIEW: AtomicBool = AtomicBool::new(false);

/// Whether the running hook is only a preview for `justless rewrite`.
pub fn previewing() -> bool {
    PREVIEW.load(Ordering::Relaxed)
}

/// Toggle preview mode for `justless rewrite`.
pub fn set_previewing(active: bool) {
    PREVIEW.store(active, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub const BOTH: [Self; 2] = [Self::Stdout, Self::Stderr];

    pub fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }

    pub fn select(name: &str) -> &'static [Self] {
        match name {
            "stdout" => &[Self::Stdout],
            "stderr" => &[Self::Stderr],
            _ => &Self::BOTH,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Stdout => 0,
            Self::Stderr => 1,
        }
    }

    pub fn print(self, bytes: &[u8]) -> io::Result<()> {
        match self {
            // Flush a final partial line now, so a shell's `2>&1` keeps it ahead of
            // the stderr preview and the footer.
            Self::Stdout => {
                let mut stdout = io::stdout().lock();
                stdout.write_all(bytes).and_then(|()| stdout.flush())
            }
            Self::Stderr => io::stderr().lock().write_all(bytes),
        }
    }
}

pub fn source_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn revision_for(file: &str, bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"justless-source-v1\0");
    hash.update(file.as_bytes());
    hash.update([0]);
    hash.update(bytes);
    format!("{:x}", hash.finalize())[..24].to_owned()
}

/// Slice `s` to at most `max_bytes` bytes on a valid UTF-8 character boundary
/// without allocating or appending an ellipsis.
#[inline]
pub fn short_slice(s: &str, max_bytes: usize) -> &str {
    &s[..s.floor_char_boundary(s.len().min(max_bytes))]
}

pub fn short(s: &str, len: usize) -> String {
    short_slice(s, len).to_owned()
}

pub fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub fn plural_s(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// The interpreter named by a leading `#!` line, plus any options or environment
/// variables an `env` form sets.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Shebang {
    pub program: String,
    pub options: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl Shebang {
    /// Reads `#!/bin/sh -e`, `#!/usr/bin/env -S bash -eu` or
    /// `#!/usr/bin/env PYTHONUTF8=1 python3`. Options are split at whitespace, as
    /// macOS does; Linux would pass them as one argument.
    pub fn parse(code: &[u8]) -> Option<Self> {
        let line = code.strip_prefix(b"#!")?;
        let line = &line[..line.iter().position(|&b| b == b'\n').unwrap_or(line.len())];
        let line = String::from_utf8_lossy(line);
        let mut words = line.trim_end_matches('\r').split_whitespace();
        let basename = |word: &str| {
            let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
            let stripped = if base.len() > 4
                && base.as_bytes()[base.len() - 4..].eq_ignore_ascii_case(b".exe")
            {
                &base[..base.len() - 4]
            } else {
                base
            };
            stripped.to_owned()
        };
        let mut program = basename(words.next()?);
        let mut env = Vec::new();
        if program == "env" {
            program = loop {
                let word = words.next()?;
                if matches!(word, "-u" | "-C" | "-P" | "--unset" | "--chdir") {
                    // The next word is this option's value.
                    words.next();
                } else if word.starts_with('-') {
                    // `-S` and other options of `env` itself.
                } else if let Some((name, value)) = word.split_once('=') {
                    env.push((name.to_owned(), value.to_owned()));
                } else {
                    break basename(word);
                }
            };
        }
        Some(Self {
            program,
            options: words.map(str::to_owned).collect(),
            env,
        })
    }
}

/// File extensions belonging to source code, documentation, or public keys,
/// which should not match generic filename-prefix credential guards such as
/// `kubeconfig*` or `id_rsa*`.
fn has_non_secret_code_ext(name: &str) -> bool {
    matches!(
        name.rsplit_once('.').map(|(_, ext)| ext),
        Some(
            "rs" | "go"
                | "py"
                | "pyi"
                | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "java"
                | "kt"
                | "kts"
                | "scala"
                | "cs"
                | "rb"
                | "php"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "hpp"
                | "swift"
                | "dart"
                | "zig"
                | "ex"
                | "exs"
                | "lua"
                | "md"
                | "markdown"
                | "pub"
        )
    )
}

/// Whether a path names a file that commonly holds credentials, private keys,
/// Terraform vars/state, kubeconfigs, service-account JSONs, config files with
/// `secret` in their name, or sensitive directories (`.ssh/`, `.gnupg/`,
/// `.aws/`, `.docker/`, `.kube/`, `.git/`, `.justless/`, `terraform.tfstate.d/`).
pub fn secret_path(path: &Path) -> bool {
    const FOLDERS: [&str; 8] = [
        ".ssh",
        ".gnupg",
        ".aws",
        ".docker",
        ".kube",
        ".git",
        ".justless",
        "terraform.tfstate.d",
    ];
    const NAMES: [&str; 19] = [
        ".envrc",
        ".netrc",
        "_netrc",
        ".npmrc",
        ".pypirc",
        ".pgpass",
        ".htpasswd",
        ".git-credentials",
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ecdsa_sk",
        "id_ed25519",
        "id_ed25519_sk",
        ".tfvars",
        ".tfstate",
        "terraform.tfstate",
        "kubeconfig",
        "credentials.json",
    ];
    const EXTENSIONS: [&str; 10] = [
        "pem",
        "key",
        "p12",
        "pfx",
        "jks",
        "keystore",
        "ppk",
        "tfvars",
        "tfstate",
        "kubeconfig",
    ];
    const SECRET_NAME_EXTS: [&str; 8] =
        ["yaml", "yml", "json", "toml", "env", "ini", "cfg", "conf"];
    let parts: Vec<String> = path
        .components()
        .filter_map(|part| match part {
            Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        // Also split Windows-style backslashes when inspecting cross-platform paths on Unix.
        .flat_map(|part| {
            part.split('\\')
                .filter(|seg| !seg.is_empty() && *seg != ".")
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    let Some(name) = parts.last() else {
        return false;
    };
    parts.iter().any(|part| FOLDERS.contains(&part.as_str()))
        || name == ".env"
        || name.starts_with(".env.")
        || name.starts_with(".env-")
        || name.starts_with(".env_")
        || (name.len() > ".env".len() && name.ends_with(".env"))
        || NAMES.contains(&name.as_str())
        || name
            .rsplit_once('.')
            .is_some_and(|(_, extension)| EXTENSIONS.contains(&extension))
        || name.contains(".tfvars.")
        || name.contains(".tfstate.")
        || (name.contains("secret")
            && name
                .rsplit_once('.')
                .is_some_and(|(_, extension)| SECRET_NAME_EXTS.contains(&extension)))
        || (!has_non_secret_code_ext(name)
            && (name.starts_with("kubeconfig")
                || ["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))))
        || name.ends_with(".credentials.json")
        || name.ends_with("-credentials.json")
        || name.ends_with("_credentials.json")
        || (name.ends_with(".json")
            && (name.starts_with("service-account")
                || name.starts_with("service_account")
                || name.contains("-service-account")
                || name.contains("_service_account")
                || name.starts_with("client_secret")))
}

/// Open a regular file without blocking on a named pipe.
///
/// Any non-regular file in `.justless/`, including one in a sibling linked
/// worktree `stats` reads too, is an `InvalidInput` error rather than an open or
/// a read that never returns.
pub fn open_regular(path: &Path) -> io::Result<fs::File> {
    let refuse = || io::Error::new(ErrorKind::InvalidInput, "not a regular file");
    if !fs::metadata(path)?.is_file() {
        return Err(refuse());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // A file swapped for a named pipe after the check still opens at once, and
    // the check on the open file then refuses it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(refuse())
    }
}

/// Read a regular file to bytes without blocking on a named pipe.
pub fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Read a regular file of at most `cap` bytes, without blocking on a named pipe.
/// A larger file, or one that grows past `cap` while it is read, is an
/// `InvalidData` error holding [`OverCap`], so a file Justless did not write
/// cannot make it hold an unbounded buffer.
pub fn read_regular_capped(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let too_large = || io::Error::new(ErrorKind::InvalidData, OverCap(cap));
    let file = open_regular(path)?;
    if file.metadata()?.len() > cap {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(too_large());
    }
    Ok(bytes)
}

/// The error of a capped read for a file over its cap of this many bytes.
#[derive(Debug)]
pub struct OverCap(pub u64);

impl std::fmt::Display for OverCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "over {} bytes", self.0)
    }
}

impl std::error::Error for OverCap {}

/// Whether `error` is a capped read's [`OverCap`].
pub fn is_over_cap(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<OverCap>())
}

/// Read a regular UTF-8 text file of at most `cap` bytes, as
/// [`read_regular_capped`] does. Text that is not UTF-8 is an `InvalidData` error
/// worded as `fs::read_to_string` words it.
pub fn read_regular_text_capped(path: &Path, cap: u64) -> io::Result<String> {
    String::from_utf8(read_regular_capped(path, cap)?)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "stream did not contain valid UTF-8"))
}

/// Read a regular file to UTF-8 text without blocking on a named pipe.
pub fn read_regular_to_string(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_regular(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// Open a regular file without following a final symlink or blocking on a named pipe.
pub fn open_regular_nofollow(path: &Path) -> io::Result<fs::File> {
    let refuse = || io::Error::new(ErrorKind::InvalidInput, "not a regular file");
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(refuse());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(refuse())
    }
}

/// Read a regular file to UTF-8 text without following a final symlink or
/// blocking on a named pipe.
pub fn read_regular_to_string_nofollow(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_regular_nofollow(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// Read a regular file of at most `cap` bytes without following a final symlink
/// or blocking on a named pipe.
pub fn read_regular_capped_nofollow(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let too_large = || io::Error::new(ErrorKind::InvalidData, OverCap(cap));
    let file = open_regular_nofollow(path)?;
    if file.metadata()?.len() > cap {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(too_large());
    }
    Ok(bytes)
}

/// Read a regular UTF-8 text file of at most `cap` bytes without following a
/// final symlink or blocking on a named pipe.
pub fn read_regular_text_capped_nofollow(path: &Path, cap: u64) -> io::Result<String> {
    String::from_utf8(read_regular_capped_nofollow(path, cap)?)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "stream did not contain valid UTF-8"))
}

/// Open an existing regular file for writing without following a final symlink
/// or blocking on a named pipe.
pub fn open_regular_write_nofollow(path: &Path) -> io::Result<fs::File> {
    let refuse = || io::Error::new(ErrorKind::InvalidInput, "not a regular file");
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(refuse());
    }
    let mut options = fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(refuse())
    }
}

pub fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn now_ms() -> u64 {
    millis(SystemTime::now())
}

pub fn human_bytes(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

/// [`human_bytes`] for net savings, which can be negative.
pub fn signed_bytes(bytes: i64) -> String {
    let size = human_bytes(bytes.unsigned_abs());
    if bytes < 0 { format!("-{size}") } else { size }
}

pub fn signed_percent(part: i64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

pub fn rounded(percent: f64) -> f64 {
    (percent * 10.0).round() / 10.0
}

pub fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

/// The UTC calendar date for a Unix timestamp in milliseconds.
pub fn utc_date(ms: u64) -> String {
    utc_date_from_day(ms / 86_400_000)
}

pub fn utc_date_from_day(day: u64) -> String {
    // Civil-from-days conversion for the proleptic Gregorian calendar.
    let z = day as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Format a run's exit status, noting when a post-routed pipe or command list
/// only carries the exit code of the pipeline or final command.
pub fn exit_status_label(status: i32, note: &str, label: &str, has_pieces: bool) -> String {
    if note.is_empty() {
        status.to_string()
    } else if label.contains(" | ") {
        format!("{status} (pipe)")
    } else if has_pieces || label.ends_with("; …") {
        format!("{status} (last command)")
    } else {
        status.to_string()
    }
}

/// Budgeted line accumulator used by `context`, `seen` and `resume`.
pub struct Report {
    output: String,
    cap: usize,
    pub clipped: bool,
}

impl Report {
    pub const CLIPPED: &str = "[context budget reached]\n";

    pub fn new(cap: usize) -> Self {
        Self {
            output: String::with_capacity(cap.min(8192)),
            cap,
            clipped: false,
        }
    }

    pub fn line(&mut self, line: impl AsRef<str>) {
        let line = line.as_ref();
        let left = self
            .cap
            .saturating_sub(self.output.len() + Self::CLIPPED.len());
        if self.clipped || left == 0 {
            self.clipped = true;
        } else if line.len() < left {
            self.output.push_str(line);
            self.output.push('\n');
        } else {
            let end = line.floor_char_boundary(left.saturating_sub(4));
            if end > 0 {
                self.output.push_str(&line[..end]);
                self.output.push_str("…\n");
            }
            self.clipped = true;
        }
    }

    /// Bytes still available before the budget is reached. A line is kept
    /// whole while it is shorter than this.
    pub fn left(&self) -> usize {
        self.cap
            .saturating_sub(self.output.len() + Self::CLIPPED.len())
    }

    pub fn into_string(mut self) -> String {
        if self.clipped {
            self.output.push_str(Self::CLIPPED);
        }
        self.output
    }

    pub fn finish(self) -> Result<()> {
        io::stdout()
            .lock()
            .write_all(self.into_string().as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_reads_refuse_a_file_over_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(&path, b"0123456789").unwrap();
        assert_eq!(read_regular_capped(&path, 10).unwrap(), b"0123456789");
        let error = read_regular_capped(&path, 9).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "over 9 bytes");
        assert_eq!(read_regular_text_capped(&path, 10).unwrap(), "0123456789");
        let error = read_regular_text_capped(&path, 9).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(is_over_cap(&error));
        fs::write(&path, b"\xff\xfe").unwrap();
        let error = read_regular_text_capped(&path, 10).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(!is_over_cap(&error));
        assert_eq!(error.to_string(), "stream did not contain valid UTF-8");
    }

    #[test]
    fn env_files_by_any_name_hold_credentials() {
        for name in [
            ".env",
            ".env.local",
            ".env.example",
            ".env-prod",
            ".env_staging",
            ".envrc",
            "app.env",
            "config/prod.env",
            "CERT.PEM",
            "tls/server.key",
            "certs/client.p12",
            "certs/bundle.pfx",
            "store/trust.jks",
            "app.keystore",
            "putty.ppk",
            "/home/alice/.kube/config",
            "/home/alice/.aws/credentials",
            ".kube",
            ".aws",
            ".ssh",
            "/home/alice/.ssh/id_rsa",
            "/home/alice/.ssh/id_ed25519",
            "keys/id_rsa",
            "keys/id_ed25519",
            "keys/ID_ED25519_SK",
            ".netrc",
            "_netrc",
            "/home/alice/.npmrc",
            ".pypirc",
            ".pgpass",
            ".htpasswd",
            ".git-credentials",
            ".docker/config.json",
            ".gnupg/secring.gpg",
            ".git/config",
            r"C:\Users\alice\.aws\credentials",
            r"C:\Users\alice\.kube\config",
            r"secrets\.env.local",
        ] {
            assert!(secret_path(Path::new(name)), "{name}");
        }
        for name in [
            "env.rs",
            "src/environment.ts",
            "venv/lib.py",
            "env",
            ".gitignore",
            ".gitattributes",
            ".gitmodules",
            ".dockerignore",
            "Dockerfile",
            "src/main.rs",
            "key.rs",
            "id_rsa.pub",
            "id_ed25519.pub",
            "kube.rs",
            "aws_client.py",
            "",
        ] {
            assert!(!secret_path(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn capped_nofollow_reads_enforce_size_utf8_and_symlink_safety() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.txt");
        fs::write(&file, b"0123456789").unwrap();
        assert_eq!(
            read_regular_capped_nofollow(&file, 10).unwrap(),
            b"0123456789"
        );
        assert_eq!(
            read_regular_text_capped_nofollow(&file, 10).unwrap(),
            "0123456789"
        );
        let over = read_regular_capped_nofollow(&file, 9).unwrap_err();
        assert_eq!(over.kind(), ErrorKind::InvalidData);
        assert!(is_over_cap(&over));

        let bad_utf8 = dir.path().join("bad.bin");
        fs::write(&bad_utf8, [0xff, 0xfe]).unwrap();
        let err = read_regular_text_capped_nofollow(&bad_utf8, 10).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(!is_over_cap(&err));

        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            let err = read_regular_capped_nofollow(&link, 100).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            let err = read_regular_text_capped_nofollow(&link, 100).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn shebang_handles_windows_paths_and_exe_suffixes() {
        assert_eq!(
            Shebang::parse(b"#!C:\\Python312\\python3.exe -u\r\n").unwrap(),
            Shebang {
                program: "python3".into(),
                options: vec!["-u".into()],
                env: Vec::new(),
            }
        );
        assert_eq!(
            Shebang::parse(b"#!/usr/bin/env python3.EXE\n").unwrap(),
            Shebang {
                program: "python3".into(),
                options: Vec::new(),
                env: Vec::new(),
            }
        );
        // Bare `.exe` stays non-empty.
        assert_eq!(Shebang::parse(b"#!.exe\n").unwrap().program, ".exe");
        // Multibyte UTF-8 interpreters never panic on char boundaries when checking `.exe`.
        assert_eq!(
            Shebang::parse(b"#!\xc3\xa9\xc3\xa9a\n").unwrap().program,
            "ééa"
        );
        assert_eq!(
            Shebang::parse(b"#!\xf0\x9f\xa6\x80\n").unwrap().program,
            "🦀"
        );
        assert_eq!(
            Shebang::parse(b"#!\xc3\xa9\xc3\xa9.EXE\n").unwrap().program,
            "éé"
        );
    }

    #[test]
    fn secret_path_guards_infra_state_kubeconfig_service_accounts_and_justless_without_matching_code()
     {
        for secret in [
            "terraform.tfvars",
            "infra/prod.tfvars",
            "infra/prod.auto.tfvars",
            "infra/prod.tfvars.json",
            "infra/PROD.AUTO.TFVARS.JSON",
            "infra/prod.tfvars.bak",
            "terraform.tfstate",
            "infra/terraform.tfstate.backup",
            "infra/prod.tfstate",
            "infra/prod.tfstate.1700000000.backup",
            "infra/terraform.tfstate.d/prod/state",
            "kubeconfig",
            "k8s/kubeconfig.yaml",
            "k8s/kubeconfig-prod.yml",
            "k8s/kubeconfig_staging",
            "k8s/cluster.kubeconfig",
            "k8s/db-secret.yaml",
            "deploy/app_secrets.yml",
            "config/secrets.json",
            "config/secrets.toml",
            "config/my_secret.env",
            "config/app_secret.ini",
            "config/secret.cfg",
            "config/secrets.conf",
            "credentials.json",
            "gcp/application_default_credentials.json",
            "gcp/prod-credentials.json",
            "gcp/prod.credentials.json",
            "gcp/service-account.json",
            "gcp/service-account-prod.json",
            "gcp/billing-service-account.json",
            "gcp/service_account_key.json",
            "oauth/client_secret_12345.json",
            "keys/id_rsa_prod",
            "keys/id_rsa-deploy",
            "keys/id_ed25519_work",
            "keys/ID_ED25519-CI",
            "keys/id_ecdsa_corp",
            "keys/id_dsa_legacy",
            ".justless",
            ".justless/runs/r1/stdout",
            "sub/.JUSTLESS/state.json",
            r"C:\repo\.justless\index.bin",
            r"C:\infra\prod.auto.tfvars",
            r"C:\k8s\prod-secrets.yaml",
        ] {
            assert!(secret_path(Path::new(secret)), "must be secret: {secret}");
        }
        for safe in [
            "secret_path.rs",
            "src/secret.ts",
            "src/secret_manager.py",
            "pkg/secret.go",
            "docs/secrets.md",
            "foo.rs",
            "src/kubeconfig.go",
            "src/kubeconfig.rs",
            "docs/kubeconfig.md",
            "keys/id_rsa.pub",
            "keys/id_ed25519.pub",
            "keys/id_ecdsa.pub",
            "keys/id_dsa.pub",
            "src/id_rsa_parser.rs",
            ".justless.toml",
            "infra/main.tf",
            "infra/variables.tf",
            "package.json",
            "openapi.yaml",
            "docker-compose.yml",
            "private/db_pass_secret_path.txt",
        ] {
            assert!(!secret_path(Path::new(safe)), "must NOT be secret: {safe}");
        }
    }
}
