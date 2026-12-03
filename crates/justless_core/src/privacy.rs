//! What a learned rule may contain. A command that looks like it carries a credential
//! drops its whole correction; nothing is masked. Rule slots are allowlisted tokens.
//!
//! The token formats are adapted from gitleaks (MIT License, Copyright (c) 2019
//! Zachary Rice): <https://github.com/gitleaks/gitleaks/blob/master/config/gitleaks.toml>.
use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

const TOKEN_TRIGGERS: &[&str] = &[
    "A3T",
    "AKIA",
    "ASIA",
    "ABIA",
    "ACCA",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xox",
    "xapp-",
    "sk-",
    "sk_",
    "rk_",
    "npm_",
    "pypi-AgEIcHlwaS5vcmc",
    "AIza",
    ".ey",
    "-----BEGIN ",
    "hooks.slack.com/",
    "hf_",
];

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?-u)",
        r"\b(?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16}\b",
        r"|\bgh[pousr]_[0-9A-Za-z]{36}\b",
        r"|github_pat_[A-Za-z0-9_]{22,}",
        r"|glpat-[A-Za-z0-9_-]{20}",
        r"|xox[abposr]-[0-9A-Za-z-]{10,}",
        r"|xapp-[0-9]-",
        r"|\bsk-(?:ant-|proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}",
        r"|\b[sr]k_(?:live|test|prod)_[A-Za-z0-9]{10,}",
        r"|\bnpm_[A-Za-z0-9]{36}\b",
        r"|pypi-AgEIcHlwaS5vcmc",
        r"|\bAIza[A-Za-z0-9_-]{35}\b",
        r"|\bey[A-Za-z0-9_-]{10,}\.ey[A-Za-z0-9_-]{10,}\.",
        r"|-----BEGIN [A-Z ]*PRIVATE KEY",
        r"|hooks\.slack\.com/",
        r"|\bhf_[A-Za-z0-9]{30,}",
    ))
    .expect("token patterns")
});

fn has_token(text: &str) -> bool {
    text.len() >= 7
        && TOKEN_TRIGGERS.iter().any(|trigger| text.contains(trigger))
        && TOKENS.is_match(text)
}

static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        // user@host and e-mail addresses; a version such as pkg@1.2 is not a host.
        r"(?-u)[A-Za-z0-9._%+-]@[A-Za-z][A-Za-z0-9-]*",
        r"|\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b",
    ))
    .expect("address patterns")
});
/// npm dist-tags, as in `left-pad@latest`, which name a release rather than a host.
const DIST_TAGS: &[&str] = &[
    "latest", "next", "beta", "alpha", "canary", "rc", "stable", "lts", "nightly",
];

fn address(text: &str) -> bool {
    if !text.contains('@') && text.bytes().filter(|&b| b == b'.').count() < 3 {
        return false;
    }
    ADDRESS.find_iter(text).any(|found| {
        let Some((_, host)) = found.as_str().split_once('@') else {
            return true;
        };
        !DIST_TAGS.contains(&host) || text[found.end()..].starts_with('.')
    })
}

static SCOPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^@[a-z0-9][a-z0-9._-]*/[a-z0-9][a-z0-9._-]*$").expect("npm scope pattern")
});
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_@%+=:,./-]{1,64}$").expect("slot pattern"));

const KEYWORDS: &[&str] = &[
    "pass",
    "pwd",
    "secret",
    "token",
    "apikey",
    "api_key",
    "api-key",
    "access_key",
    "private_key",
    "credential",
    "creds",
    "auth",
    "cookie",
    "session_id",
    "bearer",
    "header",
];
const HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "token",
    "api-key",
    "apikey",
    "secret",
];
const NETWORK: &[&str] = &[
    "ssh",
    "scp",
    "sftp",
    "rsync",
    "curl",
    "wget",
    "http",
    "xh",
    "nc",
    "telnet",
    "ftp",
    "mysql",
    "psql",
    "mongo",
    "mongosh",
    "redis-cli",
    "aws",
    "gcloud",
    "az",
    "doctl",
    "flyctl",
    "heroku",
    "vercel",
    "netlify",
    "vault",
    "op",
    "gpg",
    "pass",
    "security",
    "openssl",
    "ssh-add",
    "ssh-keygen",
];
const WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "time", "nohup", "command", "builtin", "exec", "eval", "xargs",
    "timeout", "nice", "stdbuf",
];

/// Whether a raw command, with its stripped `NAME=value` words, may carry a credential,
/// an address, a path outside the workspace or a network tool.
pub fn unsafe_command(raw: &str, env: &[String], root: &Path) -> bool {
    screen(raw, env, Some(root))
}

/// Whether a command may carry a credential or an address, or runs a network tool,
/// whatever its paths. A zsh glob error is the local shell's wherever it ran.
pub fn carries_credential(raw: &str, env: &[String]) -> bool {
    screen(raw, env, None)
}

/// Whether the run archive should leave out a command line because it may carry a
/// credential or an address, or runs a network tool. `learn` drops such commands
/// anyway, so withholding them loses no evidence.
pub fn withhold_command(argv: &[String]) -> bool {
    let raw = shlex::try_join(argv.iter().map(String::as_str)).unwrap_or_else(|_| argv.join(" "));
    carries_credential(&raw, &[])
}

/// Whether an option or build-arg name looks like it carries a credential or secret.
pub fn is_secret_name(name: &str) -> bool {
    keyword(name)
}

fn contains_ascii_ignore_case(haystack: &str, needle: &[u8]) -> bool {
    let bytes = haystack.as_bytes();
    if needle.is_empty() {
        return true;
    }
    bytes
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Shell words that may precede a command name in the same piece.
const COMPOUND_KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "do", "while", "until", "coproc", "!", "{", "(",
];

/// Whether `word` is a redirection (`<f`, `2>/dev/null`, `&>log`, `{fd}>&2`), and whether its
/// target is the next word (`<` alone, `2>`).
fn redirection(word: &str) -> Option<bool> {
    let rest = match word.strip_prefix('{') {
        Some(after) => after.split_once('}').map_or(word, |(_, r)| r),
        None => word.trim_start_matches(|c: char| c.is_ascii_digit()),
    };
    const OPS: &[&str] = &[
        "&>>", "<<<", "<<-", "&>", "<<", ">>", "<>", ">&", "<&", ">|", "<", ">",
    ];
    let op = OPS.iter().find(|op| rest.starts_with(**op))?;
    Some(rest.len() == op.len())
}

fn parse_radix_digits(bytes: &[u8], start: usize, max_digits: usize, radix: u32) -> (u32, usize) {
    let mut val = 0u32;
    let mut count = 0usize;
    while count < max_digits && start + count < bytes.len() {
        let Some(d) = (bytes[start + count] as char).to_digit(radix) else {
            break;
        };
        val = val * radix + d;
        count += 1;
    }
    (val, count)
}

/// Decode an ANSI-C `$'...'` string starting at `bytes[start..start + 2] == b"$'"`.
/// Returns `(decoded, index_after_closing_quote)`.
fn decode_ansi_c(raw: &str, start: usize) -> (String, usize) {
    let bytes = raw.as_bytes();
    let mut i = start + 2;
    let mut out = Vec::new();
    let mut nul_seen = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            i += 1;
            break;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 1;
            let esc = bytes[i];
            let simple = match esc {
                b'\\' | b'\'' | b'"' | b'?' => Some(esc),
                b'a' => Some(0x07),
                b'b' => Some(0x08),
                b'e' | b'E' => Some(0x1b),
                b'f' => Some(0x0c),
                b'n' => Some(b'\n'),
                b'r' => Some(b'\r'),
                b't' => Some(b'\t'),
                b'v' => Some(0x0b),
                _ => None,
            };
            if let Some(ch) = simple {
                if !nul_seen {
                    out.push(ch);
                }
                i += 1;
            } else if esc == b'x' || esc == b'u' || esc == b'U' {
                let max = match esc {
                    b'x' => 2,
                    b'u' => 4,
                    _ => 8,
                };
                i += 1;
                let (val, count) = parse_radix_digits(bytes, i, max, 16);
                if count > 0 {
                    i += count;
                    if val == 0 {
                        nul_seen = true;
                    } else if !nul_seen {
                        if esc == b'x' {
                            out.push(val as u8);
                        } else if let Some(ch) = char::from_u32(val) {
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                    }
                } else if !nul_seen {
                    out.extend_from_slice(&[b'\\', esc]);
                }
            } else if matches!(esc, b'0'..=b'7') {
                let (val, count) = parse_radix_digits(bytes, i, 3, 8);
                i += count;
                if (val & 0xff) == 0 {
                    nul_seen = true;
                } else if !nul_seen {
                    out.push(val as u8);
                }
            } else if esc == b'c' && i + 1 < bytes.len() {
                let ctrl = bytes[i + 1].to_ascii_uppercase() ^ 0x40;
                i += 2;
                if ctrl == 0 {
                    nul_seen = true;
                } else if !nul_seen {
                    out.push(ctrl);
                }
            } else {
                if !nul_seen {
                    out.extend_from_slice(&[b'\\', esc]);
                }
                i += 1;
            }
            continue;
        }
        if !nul_seen {
            out.push(b);
        }
        i += 1;
    }
    (String::from_utf8_lossy(&out).into_owned(), i)
}

fn push_posix_single_quoted(dst: &mut String, decoded: &str) {
    dst.push('\'');
    for ch in decoded.chars() {
        if ch == '\'' {
            dst.push_str("'\\''");
        } else {
            dst.push(ch);
        }
    }
    dst.push('\'');
}

/// Length of an unquoted `$IFS` or `${IFS...}` word-splitting expansion at `bytes[i..]`.
fn ifs_expansion_len(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i..i + 4) == Some(b"$IFS") {
        let next_is_ident = bytes
            .get(i + 4)
            .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_');
        return (!next_is_ident).then_some(4);
    }
    if bytes.get(i..i + 5) == Some(b"${IFS") {
        match bytes.get(i + 5) {
            Some(b'}') => return Some(6),
            Some(
                b'[' | b':' | b'-' | b'=' | b'+' | b'?' | b'%' | b'#' | b'/' | b'^' | b',' | b'@',
            ) => {
                let mut j = i + 5;
                let mut depth = 1usize;
                let mut in_single = false;
                let mut in_double = false;
                while j < bytes.len() {
                    let b = bytes[j];
                    if !in_single && b == b'\\' {
                        j += 2;
                        continue;
                    }
                    if !in_double && b == b'\'' {
                        in_single = !in_single;
                        j += 1;
                        continue;
                    }
                    if !in_single && b == b'"' {
                        in_double = !in_double;
                        j += 1;
                        continue;
                    }
                    if !in_single && bytes.get(j..j + 2) == Some(b"${") {
                        depth += 1;
                        j += 2;
                        continue;
                    }
                    if !in_single && !in_double && b == b'{' {
                        depth += 1;
                        j += 1;
                        continue;
                    }
                    if !in_single && b == b'}' {
                        if depth > 1 {
                            depth -= 1;
                        } else if !in_double {
                            return Some(j - i + 1);
                        }
                    }
                    j += 1;
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

fn contains_ifs(s: &str) -> bool {
    s.contains("$IFS") || s.contains("${IFS")
}

/// Bodies of top-level `$(...)`, `<(...)`, `>(...)` and backtick substitutions outside single
/// quotes. An unterminated one runs to the end, so its text is still screened.
fn substitutions(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut found = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !in_single && b == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += raw[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        if !in_single && !in_double && b == b'$' && bytes.get(i + 1) == Some(&b'\'') {
            i = decode_ansi_c(raw, i).1;
            continue;
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if in_single {
            i += 1;
            continue;
        }
        if matches!(b, b'$' | b'<' | b'>') && bytes.get(i + 1) == Some(&b'(') {
            let body = i + 2;
            let mut depth = 1usize;
            let mut case_depth = 0usize;
            let mut j = body;
            let mut quote = 0u8;
            let is_word = |x: u8| x.is_ascii_alphanumeric() || matches!(x, b'_' | b'-');
            while j < bytes.len() {
                let c = bytes[j];
                if c == b'\\' && quote != b'\'' {
                    j += 1;
                    if j < bytes.len() {
                        j += raw[j..].chars().next().map_or(1, char::len_utf8);
                    }
                    continue;
                }
                if quote == 0 && c == b'$' && bytes.get(j + 1) == Some(&b'\'') {
                    j = decode_ansi_c(raw, j).1;
                    continue;
                }
                if quote != 0 {
                    if c == quote {
                        quote = 0;
                    }
                } else if matches!(c, b'\'' | b'"') {
                    quote = c;
                } else if (j == body || !is_word(bytes[j - 1]))
                    && bytes.get(j..j + 4) == Some(b"case")
                    && bytes.get(j + 4).is_none_or(|&n| !is_word(n))
                {
                    case_depth += 1;
                    j += 4;
                    continue;
                } else if case_depth > 0
                    && (j == body || !is_word(bytes[j - 1]))
                    && bytes.get(j..j + 4) == Some(b"esac")
                    && bytes.get(j + 4).is_none_or(|&n| !is_word(n))
                {
                    case_depth -= 1;
                    j += 4;
                    continue;
                } else if c == b'(' {
                    depth += 1;
                } else if c == b')' {
                    if depth == 1 && case_depth > 0 {
                        // Case pattern terminator (`a)`) inside `$(case ... in ... esac)`.
                        j += 1;
                        continue;
                    }
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                j += 1;
            }
            let end = j.min(bytes.len());
            found.push(&raw[body..end]);
            i = end + 1;
            continue;
        }
        if b == b'`' {
            let body = i + 1;
            let mut j = body;
            while j < bytes.len() && bytes[j] != b'`' {
                if bytes[j] == b'\\' {
                    j += 1;
                    if j < bytes.len() {
                        j += raw[j..].chars().next().map_or(1, char::len_utf8);
                    }
                } else {
                    j += 1;
                }
            }
            let end = j.min(bytes.len());
            found.push(&raw[body..end]);
            i = end + 1;
            continue;
        }
        i += 1;
    }
    found
}

#[derive(Clone, Debug)]
struct Word {
    text: String,
    is_op: bool,
}

impl Word {
    fn as_str(&self) -> &str {
        self.text.as_str()
    }
}

/// Split `raw` on unquoted shell control operators (`&&`, `||`, `|&`, `;`, `|`, `&`, `\n`, and
/// top-level `)` outside `()`/`$(...)`/extglobs), decoding ANSI-C `$'...'` strings and
/// normalizing unquoted `$IFS`/`${IFS...}` to space before shell word-splitting each piece.
fn split_shell_words(raw: &str) -> Vec<Word> {
    let mut words = Vec::new();
    let bytes = raw.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut sub_paren_depth = 0usize;
    let mut prev_unescaped: Option<u8> = None;
    let mut copy_start = 0;
    let mut seg_buf = String::new();
    let mut i = 0;
    let push_segment = |segment: &str, out: &mut Vec<Word>| {
        if segment.trim().is_empty() {
            return;
        }
        let parsed = shlex::split(segment)
            .unwrap_or_else(|| segment.split_whitespace().map(str::to_owned).collect());
        out.extend(parsed.into_iter().map(|text| Word { text, is_op: false }));
    };
    while i < bytes.len() {
        let b = bytes[i];
        if !in_single && b == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += raw[i..].chars().next().map_or(1, char::len_utf8);
            }
            prev_unescaped = None;
            continue;
        }
        if !in_single && !in_double && b == b'$' {
            if bytes.get(i + 1) == Some(&b'\'') {
                seg_buf.push_str(&raw[copy_start..i]);
                let (decoded, next_i) = decode_ansi_c(raw, i);
                push_posix_single_quoted(&mut seg_buf, &decoded);
                i = next_i;
                copy_start = i;
                prev_unescaped = None;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'"') {
                // Bash `$"..."` locale string behaves like double-quoted `"..."`.
                seg_buf.push_str(&raw[copy_start..i]);
                i += 1;
                copy_start = i;
                prev_unescaped = None;
                continue;
            }
            if let Some(len) = ifs_expansion_len(bytes, i) {
                seg_buf.push_str(&raw[copy_start..i]);
                seg_buf.push(' ');
                i += len;
                copy_start = i;
                prev_unescaped = None;
                continue;
            }
        }
        if !in_double && b == b'\'' {
            in_single = !in_single;
            i += 1;
            prev_unescaped = None;
            continue;
        }
        if !in_single && b == b'"' {
            in_double = !in_double;
            i += 1;
            prev_unescaped = None;
            continue;
        }
        if !in_single && !in_double {
            if b == b'('
                && (sub_paren_depth > 0
                    || matches!(
                        prev_unescaped,
                        Some(b'$' | b'<' | b'>' | b'@' | b'!' | b'?' | b'*' | b'+')
                    ))
            {
                sub_paren_depth += 1;
                i += 1;
                prev_unescaped = Some(b);
                continue;
            }
            if b == b')' && sub_paren_depth > 0 {
                sub_paren_depth -= 1;
                i += 1;
                prev_unescaped = Some(b);
                continue;
            }
            let op = if bytes.get(i..i + 2) == Some(b"&&") {
                Some(("&&", 2))
            } else if bytes.get(i..i + 2) == Some(b"||") {
                Some(("||", 2))
            } else if bytes.get(i..i + 2) == Some(b"|&") {
                Some(("|", 2))
            } else if b == b';' || b == b'\n' {
                Some((";", 1))
            } else if b == b'|' {
                Some(("|", 1))
            } else if b == b')' && prev_unescaped != Some(b'(') {
                Some((")", 1))
            } else if b == b'&'
                && !matches!(bytes.get(i + 1), Some(b'>'))
                && !matches!(prev_unescaped, Some(b'>' | b'<'))
            {
                // A bare `&` backgrounds a command; `>&`, `<&` and `&>` are redirections.
                Some(("&", 1))
            } else {
                None
            };
            if let Some((tok, len)) = op {
                seg_buf.push_str(&raw[copy_start..i]);
                push_segment(&seg_buf, &mut words);
                seg_buf.clear();
                words.push(Word {
                    text: tok.to_owned(),
                    is_op: true,
                });
                i += len;
                copy_start = i;
                prev_unescaped = None;
                continue;
            }
            prev_unescaped = Some(b);
        } else {
            prev_unescaped = None;
        }
        i += 1;
    }
    seg_buf.push_str(&raw[copy_start..]);
    push_segment(&seg_buf, &mut words);
    words
}

/// How deep nested scripts and substitutions are screened before failing closed.
const MAX_SCREEN_DEPTH: usize = 8;

fn screen(raw: &str, env: &[String], root: Option<&Path>) -> bool {
    screen_at(raw, env, root, 0)
}

fn screen_at(raw: &str, env: &[String], root: Option<&Path>, depth: usize) -> bool {
    if depth > MAX_SCREEN_DEPTH {
        return true;
    }
    if has_token(raw) || raw.contains("://") || address(raw) {
        return true;
    }
    if contains_ascii_ignore_case(raw, b"authorization:")
        || contains_ascii_ignore_case(raw, b"bearer ")
    {
        return true;
    }
    let words = split_shell_words(raw);
    if env
        .iter()
        .map(String::as_str)
        .chain(words.iter().filter(|w| !w.is_op).map(Word::as_str))
        .any(|word| {
            secret_assignment(word)
                || json_secret_pair(word)
                || has_token(word)
                || word.contains("://")
                || address(word)
                || contains_ascii_ignore_case(word, b"authorization:")
                || contains_ascii_ignore_case(word, b"bearer ")
        })
    {
        return true;
    }
    // Command substitutions run commands of their own, as in `echo $(kubectl get secrets)`.
    if substitutions(raw)
        .into_iter()
        .any(|body| screen_at(body, &[], root, depth + 1))
    {
        return true;
    }
    // A script passed as one word, as in `sh -c '...'`, is screened like a command.
    // Each level is shorter than the last, so this ends.
    if words.iter().any(|w| {
        !w.is_op
            && w.text.len() < raw.len()
            && (w.text.contains(char::is_whitespace)
                || w.text.contains([';', '|', '&', '`'])
                || w.text.contains("$(")
                || contains_ifs(&w.text))
            && screen_at(&w.text, &[], root, depth + 1)
    }) {
        return true;
    }
    let root_str = root.map(Path::to_string_lossy);
    for (index, w) in words.iter().enumerate() {
        if w.is_op {
            continue;
        }
        let word = w.as_str();
        let next_w = words.get(index + 1);
        let next = next_w.filter(|n| !n.is_op).map(Word::as_str);
        let next2 = words.get(index + 2).filter(|n| !n.is_op).map(Word::as_str);
        let non_op_next = next.filter(|value| !value.is_empty());

        // Catch spaced `=` assignments such as `db_password = hunter2`,
        // `-var=db_password = hunter2`, `db_password= hunter2`, or `db_password =hunter2`.
        let lhs = word
            .strip_prefix('-')
            .and_then(|rest| rest.split_once('=').map(|(_, v)| v))
            .unwrap_or(word);
        if next == Some("=")
            && let Some(val) = next2.filter(|v| !v.is_empty())
            && secret_assignment(&format!("{lhs}={val}"))
        {
            return true;
        }
        if lhs.ends_with('=')
            && let Some(val) = non_op_next
            && secret_assignment(&format!("{lhs}{val}"))
        {
            return true;
        }
        // `export API_KEY=` with its value pasted on the next line, which the shell
        // then runs as a command of its own.
        if lhs.ends_with('=')
            && next_w.is_some_and(|w| w.is_op && w.as_str() == ";")
            && let Some(val) = next2.filter(|v| !v.is_empty())
            && secret_assignment(&format!("{lhs}{val}"))
        {
            return true;
        }
        if let Some(val) = non_op_next.and_then(|v| v.strip_prefix('='))
            && !val.is_empty()
            && secret_assignment(&format!("{lhs}={val}"))
        {
            return true;
        }

        if let Some(name) = word.strip_prefix('-') {
            let (name, value) = match name.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => {
                    if keyword(name) {
                        // A secret-taking flag followed by ANY non-empty value token
                        // carries a secret, even when that secret starts with `-`.
                        (name, non_op_next)
                    } else {
                        (name, non_op_next.filter(|value| !value.starts_with('-')))
                    }
                }
            };
            if value.is_some_and(|value| !value.trim().is_empty()) && keyword(name) {
                return true;
            }
            // Catch `--build-arg=API_TOKEN=val`, `--set=a=1,db.password=val`, `--env=DB_PASSWORD=val`.
            if value.is_some_and(secret_assignment) {
                return true;
            }
            let header_val = match word {
                "-H" | "--header" => non_op_next,
                _ => word
                    .strip_prefix("-H")
                    .filter(|v| !v.is_empty())
                    .or_else(|| word.strip_prefix("--header=")),
            };
            if header_val.is_some_and(|value| {
                HEADERS
                    .iter()
                    .any(|header| contains_ascii_ignore_case(value, header.as_bytes()))
            }) {
                return true;
            }
            let user_val = match word {
                "-u" | "--user" | "-U" | "--proxy-user" => non_op_next,
                _ => word
                    .strip_prefix("-u")
                    .or_else(|| word.strip_prefix("-U"))
                    .filter(|v| !v.is_empty())
                    .or_else(|| word.strip_prefix("--user="))
                    .or_else(|| word.strip_prefix("--proxy-user=")),
            };
            if user_val.is_some_and(|value| {
                value.split_once(':').is_some_and(|(user, pass)| {
                    let pass = pass.trim();
                    !pass.is_empty()
                        && !(!user.is_empty()
                            && user.bytes().all(|b| b.is_ascii_digit())
                            && pass.bytes().all(|b| b.is_ascii_digit()))
                })
            }) {
                return true;
            }
        }
        for part in std::iter::once(word).chain(word.split_once('=').map(|(_, v)| v)) {
            if random(part) {
                return true;
            }
            if let Some(root) = &root_str
                && (part.starts_with('~')
                    || part.starts_with('/')
                        && part != root.as_ref()
                        && part
                            .strip_prefix(root.as_ref())
                            .is_none_or(|rest| !rest.starts_with('/'))
                        && !part.starts_with("/dev/null"))
            {
                return true;
            }
        }
    }
    network_at(&words, root, depth)
}

/// Whether a value may be substituted into a rule's text.
pub fn safe_token(token: &str) -> bool {
    TOKEN.is_match(token)
        && !token.starts_with('/')
        && !token.split('/').any(|part| part == "..")
        && !token.contains("://")
        && (!token.contains('@') || SCOPE.is_match(token))
        && !random(token)
        && !TOKENS.is_match(token)
        && !key_shaped(token)
}

/// Whether a finished rule is one short line that cannot open or close markup.
pub fn safe_rule_text(text: &str) -> bool {
    text.len() <= 160
        && !text.contains(['\n', '\r'])
        && !text.contains("<!--")
        && !text.contains("-->")
        && text.matches('`').count().is_multiple_of(2)
}

fn keyword(name: &str) -> bool {
    KEYWORDS
        .iter()
        .any(|keyword| contains_ascii_ignore_case(name, keyword.as_bytes()))
}

fn is_secret_kv(segment: &str) -> bool {
    segment.split_once('=').is_some_and(|(name, value)| {
        let name = name.trim();
        let value = value.trim();
        !name.is_empty()
            && !name.starts_with('-')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '[' | ']'))
            && !value.is_empty()
            && (keyword(name) || names_key(name))
    })
}

/// Whether a name has `key` as a word, split at punctuation, case changes and
/// digits: `DATADOG_KEY`, `hf.key`, `masterKey` and `HMACKey` do; `KEYBOARD`,
/// `MONKEY`, `hotkeys` and `keyboardLayout` do not.
fn names_key(name: &str) -> bool {
    let bytes = name.as_bytes();
    let mut start = 0;
    for index in 0..=bytes.len() {
        let end = index == bytes.len() || !bytes[index].is_ascii_alphanumeric();
        let hump = !end
            && index > start
            && bytes[index - 1].is_ascii_alphanumeric()
            && ((bytes[index - 1].is_ascii_lowercase() && bytes[index].is_ascii_uppercase())
                || (bytes[index - 1].is_ascii_uppercase()
                    && bytes[index].is_ascii_uppercase()
                    && bytes.get(index + 1).is_some_and(u8::is_ascii_lowercase))
                || bytes[index - 1].is_ascii_digit() != bytes[index].is_ascii_digit());
        if end || hump {
            if bytes[start..index].eq_ignore_ascii_case(b"key") {
                return true;
            }
            start = if end { index + 1 } else { index };
        }
    }
    false
}

/// Decode JSON string escapes (`\uXXXX`, `\"`, `\\`, etc.) so escaped keys such as
/// `"\u0070assword"` are screened like their decoded names.
fn decode_json_key(raw: &str) -> Cow<'_, str> {
    if !raw.contains('\\') {
        return Cow::Borrowed(raw);
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'u' {
                let (val, count) = parse_radix_digits(bytes, i + 2, 4, 16);
                if count == 4
                    && let Some(ch) = char::from_u32(val)
                {
                    out.push(ch);
                    i += 6;
                    continue;
                }
            } else if let Some(ch) = match bytes[i + 1] {
                b'"' | b'\\' | b'/' => Some(bytes[i + 1] as char),
                b'b' => Some('\x08'),
                b'f' => Some('\x0c'),
                b'n' => Some('\n'),
                b'r' => Some('\r'),
                b't' => Some('\t'),
                _ => None,
            } {
                out.push(ch);
                i += 2;
                continue;
            }
            out.push('\\');
            i += 1;
            continue;
        }
        let ch = raw[i..].chars().next().expect("valid utf-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

/// A JSON (or single-quoted) `"<secret-key>": <value>` pair, as in helm's
/// `--set-json 'db={"password":"x"}'`, whose value is a non-empty string, number,
/// object or array.
fn json_secret_pair(word: &str) -> bool {
    let bytes = word.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let q = bytes[i];
        if !matches!(q, b'"' | b'\'') {
            i += 1;
            continue;
        }
        let key_start = i + 1;
        let mut j = key_start;
        while j < bytes.len() && bytes[j] != q {
            if bytes[j] == b'\\' {
                j += 1;
                if j < bytes.len() {
                    j += word[j..].chars().next().map_or(1, char::len_utf8);
                }
            } else {
                j += 1;
            }
        }
        if j >= bytes.len() {
            // Do not let an earlier unmatched quote (e.g. `a'b={"password":"x"}`) abort scanning.
            i += 1;
            continue;
        }
        let key = &word[key_start..j];
        let mut k = j + 1;
        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
            k += 1;
        }
        if bytes.get(k) == Some(&b':') {
            let decoded = decode_json_key(key);
            if keyword(&decoded) {
                let value = word[k + 1..].trim_start();
                let secret = match value.as_bytes().first() {
                    Some(&vq @ (b'"' | b'\'')) => value.as_bytes().get(1).is_some_and(|&c| c != vq),
                    Some(b'{') => value[1..]
                        .trim_start()
                        .as_bytes()
                        .first()
                        .is_some_and(|&c| c != b'}'),
                    Some(b'[') => value[1..]
                        .trim_start()
                        .as_bytes()
                        .first()
                        .is_some_and(|&c| c != b']'),
                    Some(c) => c.is_ascii_digit() || *c == b'-',
                    None => false,
                };
                if secret {
                    return true;
                }
            }
            i = j + 1;
        } else {
            // Do not skip past an inner `"key": value` pair after a stray `"` or `'`.
            i += 1;
        }
    }
    false
}

/// `NAME=value`, including dotted configuration keys such as git's `-c a.b=value`,
/// comma-separated lists such as helm's `--set a=1,db.password=hunter2`, and
/// whitespace around `=`.
fn secret_assignment(word: &str) -> bool {
    is_secret_kv(word) || word.split(',').any(is_secret_kv)
}

/// A long word of key-like characters with letters, digits and high entropy. Hex
/// hashes stay under 4.0 bits per character.
fn random(word: &str) -> bool {
    word.len() >= 20
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b))
        && word.bytes().any(|b| b.is_ascii_alphabetic())
        && word.bytes().any(|b| b.is_ascii_digit())
        && entropy(word) > 4.0
}

/// A long word only a key would be, which `random` lets pass because hashes and
/// names share its alphabet: hex of 16 digits or more, or letters whose case flips
/// at random, as a Hugging Face token's do after its prefix.
fn key_shaped(word: &str) -> bool {
    let bytes = word.as_bytes();
    let hex = bytes.len() >= 16
        && bytes.iter().all(u8::is_ascii_hexdigit)
        && bytes.iter().any(u8::is_ascii_digit)
        && bytes.iter().any(u8::is_ascii_alphabetic);
    hex || random_letters(word)
}

/// Letters whose case flips in at least 2 of every 5 neighbouring pairs, with
/// lowercase runs of 2.5 letters on average or fewer, and high entropy. A name
/// changes case only between words, so `getUserAccountSettingsFromCache` passes.
fn random_letters(word: &str) -> bool {
    let bytes = word.as_bytes();
    if bytes.len() < 20 || !bytes.iter().all(u8::is_ascii_alphabetic) {
        return false;
    }
    let flips = bytes
        .windows(2)
        .filter(|pair| pair[0].is_ascii_uppercase() != pair[1].is_ascii_uppercase())
        .count();
    let lower = bytes.iter().filter(|b| b.is_ascii_lowercase()).count();
    let runs = bytes
        .iter()
        .enumerate()
        .filter(|&(index, b)| {
            b.is_ascii_lowercase() && (index == 0 || !bytes[index - 1].is_ascii_lowercase())
        })
        .count();
    flips * 5 >= (bytes.len() - 1) * 2 && lower * 2 <= runs * 5 && entropy(word) > 4.0
}

fn entropy(word: &str) -> f64 {
    let mut counts = [0u32; 256];
    for byte in word.bytes() {
        counts[usize::from(byte)] += 1;
    }
    let length = word.len() as f64;
    counts
        .iter()
        .filter(|&&count| count > 0)
        .map(|&count| {
            let p = f64::from(count) / length;
            -p * p.log2()
        })
        .sum()
}

/// First subcommand after leading global flags (and their values) for programs
/// whose auth/login subcommands may be preceded by options such as `-n prod`,
/// `--kube-context prod`, `-chdir=infra`, or `--context prod`.
fn first_subcommand<'a>(prog: &str, args: &'a [Word]) -> Option<(&'a str, usize)> {
    let takes_value = |flag: &str| -> bool {
        match prog {
            "kubectl" => matches!(
                flag,
                "-n" | "--namespace"
                    | "--context"
                    | "--kubeconfig"
                    | "--cluster"
                    | "--user"
                    | "-s"
                    | "--server"
                    | "--as"
                    | "--as-group"
                    | "--as-uid"
                    | "--certificate-authority"
                    | "--client-certificate"
                    | "--client-key"
                    | "--token"
                    | "--username"
                    | "--password"
                    | "--cache-dir"
                    | "--request-timeout"
                    | "--tls-server-name"
                    | "--profile"
                    | "--profile-output"
                    | "-v"
                    | "--v"
                    | "--vmodule"
                    | "--log-dir"
                    | "--log-file"
                    | "--log-file-max-size"
                    | "--log-backtrace-at"
                    | "--log-flush-frequency"
                    | "--stderrthreshold"
                    | "--kuberc"
            ),
            "helm" => matches!(
                flag,
                "-n" | "--namespace"
                    | "--kube-context"
                    | "--kubeconfig"
                    | "--kube-apiserver"
                    | "--kube-as-user"
                    | "--kube-as-group"
                    | "--kube-ca-file"
                    | "--kube-tls-server-name"
                    | "--kube-token"
                    | "--plugins"
                    | "--content-cache"
                    | "--registry-config"
                    | "--repository-cache"
                    | "--repository-config"
                    | "--burst-limit"
                    | "--qps"
            ),
            "terraform" | "tofu" | "terragrunt" => matches!(
                flag,
                "-chdir"
                    | "--chdir"
                    | "--terragrunt-working-dir"
                    | "--working-dir"
                    | "--terragrunt-config"
                    | "--config"
                    | "--terragrunt-iam-role"
                    | "--iam-role"
                    | "--terragrunt-download-dir"
                    | "--download-dir"
                    | "--terragrunt-tfpath"
                    | "--tf-path"
                    | "--log-level"
                    | "--log-format"
            ),
            "docker" | "podman" => matches!(
                flag,
                "-c" | "--context"
                    | "-H"
                    | "--host"
                    | "--config"
                    | "-l"
                    | "--log-level"
                    | "--tlscacert"
                    | "--tlscert"
                    | "--tlskey"
                    | "--connection"
                    | "--identity"
                    | "--url"
                    | "--root"
                    | "--runroot"
                    | "--tmpdir"
                    | "--storage-driver"
                    | "--storage-opt"
                    | "--runtime"
                    | "--network-cmd-path"
                    | "--events-backend"
                    | "--cgroup-manager"
                    | "--namespace"
                    | "--volumepath"
            ),
            "npm" => matches!(
                flag,
                "-C" | "--prefix"
                    | "--userconfig"
                    | "--globalconfig"
                    | "--registry"
                    | "--cache"
                    | "--loglevel"
            ),
            _ => false,
        }
    };
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        let s = arg.as_str();
        if s == "--" {
            return args.get(i + 1).map(|w| (w.as_str(), i + 1));
        }
        if let Some(separate_target) = redirection(s) {
            i += if separate_target { 2 } else { 1 };
            continue;
        }
        if s.starts_with('-') {
            i += 1;
            if !s.contains('=') && takes_value(s) {
                i += 1;
            }
            continue;
        }
        return Some((s, i));
    }
    None
}

fn is_kubectl_secret_arg(arg: &str) -> bool {
    if arg.starts_with('-') {
        return false;
    }
    arg.split(',').any(|item| {
        let resource = item.split(['/', '.']).next().unwrap_or("");
        resource.eq_ignore_ascii_case("secret") || resource.eq_ignore_ascii_case("secrets")
    })
}

fn looks_like_signal(spec: &str) -> bool {
    const SIGNALS: &[&str] = &[
        "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "IOT", "BUS", "FPE", "KILL", "USR1", "SEGV",
        "USR2", "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CLD", "CONT", "STOP", "TSTP", "TTIN",
        "TTOU", "URG", "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "POLL", "PWR", "SYS",
        "ALL",
    ];
    !spec.is_empty()
        && spec.split(',').all(|part| {
            let p = part.trim();
            if p.is_empty() {
                return false;
            }
            if p.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
            let upper = p.to_ascii_uppercase();
            let base = upper.strip_prefix("SIG").unwrap_or(&upper);
            SIGNALS.contains(&base) || base.starts_with("RTMIN") || base.starts_with("RTMAX")
        })
}

/// Index of the wrapped command after a wrapper's own options, and the operand of
/// `env -S`/`--split-string`, which is itself a command string.
fn skip_wrapper_flags(wrapper: &str, words: &[Word], mut index: usize) -> (usize, Option<String>) {
    if wrapper == "eval" {
        if words
            .get(index)
            .is_some_and(|w| !w.is_op && w.as_str() == "--")
        {
            index += 1;
        }
        return (index, None);
    }
    let short_values: &[u8] = match wrapper {
        "env" => b"uCSa",
        "sudo" | "doas" => b"ughprtCDRTU",
        "exec" => b"a",
        "time" => b"fo",
        "xargs" => b"adEILnPsRJS",
        "timeout" => b"ks",
        "nice" => b"n",
        "stdbuf" => b"ioe",
        _ => b"",
    };
    let long_values: &[&str] = match wrapper {
        "env" => &[
            "--unset",
            "--chdir",
            "--split-string",
            "--argv0",
            "--ignore-signal",
            "--block-signal",
            "--default-signal",
        ],
        "sudo" | "doas" => &[
            "--user",
            "--group",
            "--host",
            "--prompt",
            "--role",
            "--type",
            "--chdir",
            "--chroot",
            "--close-from",
            "--command-timeout",
            "--other-user",
        ],
        "time" => &["--format", "--output"],
        // GNU xargs `--eof`, `--replace`, and `--max-lines` only take optional values via `=`,
        // never as a separate next word.
        "xargs" => &[
            "--arg-file",
            "--delimiter",
            "--max-args",
            "--max-procs",
            "--max-chars",
            "--process-slot-var",
        ],
        "timeout" => &["--kill-after", "--signal"],
        "nice" => &["--adjustment"],
        "stdbuf" => &["--input", "--output", "--error"],
        _ => &[],
    };
    while let Some(w) = words.get(index) {
        if w.is_op {
            break;
        }
        let arg = w.as_str();
        if arg == "--" {
            index += 1;
            break;
        }
        if wrapper == "env" && arg == "-" {
            // Standalone `-` is POSIX/GNU shorthand for `env -i`.
            index += 1;
            continue;
        }
        if wrapper == "env" && !arg.starts_with('-') && arg.contains('=') {
            index += 1;
            continue;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        index += 1;
        let next_value = words
            .get(index)
            .filter(|next| !next.is_op)
            .map(|w| w.text.clone());
        if let Some(long) = arg.strip_prefix("--") {
            let (name, attached) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (long, None),
            };
            let flag = format!("--{name}");
            if !long_values.contains(&flag.as_str()) {
                continue;
            }
            let optional_signal = matches!(
                flag.as_str(),
                "--ignore-signal" | "--block-signal" | "--default-signal"
            );
            let value = match attached {
                Some(value) => Some(value),
                None => {
                    if let Some(val) = next_value
                        && (!optional_signal || looks_like_signal(&val))
                    {
                        index += 1;
                        Some(val)
                    } else {
                        None
                    }
                }
            };
            if flag == "--split-string" {
                return (index, Some(value.unwrap_or_default()));
            }
            continue;
        }
        // A short cluster such as `-Eu root` or `-Sterraform`: the first value-taking letter
        // takes the rest of the cluster, or the next word.
        let cluster = &arg.as_bytes()[1..];
        if let Some(pos) = cluster.iter().position(|b| short_values.contains(b)) {
            let attached = &arg[pos + 2..];
            let value = if attached.is_empty() {
                if next_value.is_some() {
                    index += 1;
                }
                next_value
            } else {
                Some(attached.to_owned())
            };
            if wrapper == "env" && cluster[pos] == b'S' {
                return (index, Some(value.unwrap_or_default()));
            }
        }
    }
    // `timeout [OPTION]... DURATION COMMAND [ARG]...`: skip the positional DURATION operand.
    if wrapper == "timeout" && words.get(index).is_some_and(|w| !w.is_op) {
        index += 1;
    }
    (index, None)
}

fn screen_glued_command(
    after: &str,
    words: &[Word],
    index: usize,
    root: Option<&Path>,
    depth: usize,
) -> (bool, usize) {
    let mut end = index + 1;
    while end < words.len() && !words[end].is_op {
        end += 1;
    }
    let mut cmd = Vec::with_capacity(end - index);
    cmd.push(Word {
        text: after.to_owned(),
        is_op: false,
    });
    cmd.extend(words[index + 1..end].iter().cloned());
    (network_at(&cmd, root, depth + 1), end)
}

/// If `word` is a function `()` header (inline `f()`, `f(){cmd`, `f()(cmd` when `inline` is true,
/// or a separate `()`, `(){`, `(){cmd`, `()(cmd` token when `inline` is false), return any glued
/// command text after `()` and leading `{`/`(`.
fn split_func_parens(word: &str, inline: bool) -> Option<&str> {
    if inline {
        if word.ends_with("()") {
            Some("")
        } else {
            word.split_once("(){")
                .or_else(|| word.split_once("()("))
                .map(|(_, rest)| rest.trim_start_matches(['{', '(']))
        }
    } else if word == "()" {
        Some("")
    } else if word.starts_with("(){") || word.starts_with("()(") {
        Some(word[2..].trim_start_matches(['{', '(']))
    } else {
        None
    }
}

/// Match a shell function header starting at `words[index]` (`function name [()...]`,
/// `name()[{/(]`, or `name ()[{/(]`), returning `(last_header_index, glued_command)`.
fn match_func_header(words: &[Word], index: usize) -> Option<(usize, &str)> {
    let word = words[index].as_str();
    let non_op = |i: usize| words.get(i).filter(|w| !w.is_op).map(Word::as_str);
    if word == "function" {
        let Some(fname) = non_op(index + 1) else {
            return Some((index, ""));
        };
        if let Some(after) = split_func_parens(fname, true) {
            return Some((index + 1, after));
        }
        if let Some(parens) = non_op(index + 2)
            && let Some(after) = split_func_parens(parens, false)
        {
            return Some((index + 2, after));
        }
        return Some((index + 1, ""));
    }
    if let Some(after) = split_func_parens(word, true) {
        return Some((index, after));
    }
    non_op(index + 1)
        .and_then(|parens| split_func_parens(parens, false))
        .map(|after| (index + 1, after))
}

/// Whether an archiver is given its password as an argument: `zip -P PASSWORD`,
/// `zip --password PASSWORD` or `unzip -P PASSWORD`, `-P` also in a group such as
/// `-rP`, and the glued `-pPASSWORD` or `-hpPASSWORD` of 7-Zip and RAR.
fn archive_password(name: &str, args: &[Word]) -> bool {
    args.iter().map(Word::as_str).any(|arg| match name {
        "zip" | "unzip" => {
            arg == "--password"
                || arg.starts_with("--password=")
                || (arg.len() > 1
                    && arg.starts_with('-')
                    && arg[1..].bytes().all(|b| b.is_ascii_alphanumeric())
                    && arg.contains('P'))
        }
        "7z" | "7za" | "7zr" | "7zz" => arg.len() > 2 && arg.starts_with("-p"),
        "rar" | "unrar" => {
            (arg.len() > 2 && arg.starts_with("-p")) || (arg.len() > 3 && arg.starts_with("-hp"))
        }
        _ => false,
    })
}

fn network_at(words: &[Word], root: Option<&Path>, depth: usize) -> bool {
    if depth > MAX_SCREEN_DEPTH {
        return true;
    }
    let mut start = true;
    let mut case_depth = 0usize;
    let mut expect_case_pattern = false;
    let mut index = 0;
    while index < words.len() {
        let w = &words[index];
        let word = w.as_str();
        if expect_case_pattern {
            if !w.is_op && word == "esac" {
                case_depth = case_depth.saturating_sub(1);
                expect_case_pattern = false;
                start = true;
            } else if w.is_op && word == ")" {
                expect_case_pattern = false;
                start = true;
            }
            index += 1;
            continue;
        }
        if w.is_op {
            if case_depth > 0
                && word == ";"
                && words
                    .get(index + 1)
                    .is_some_and(|n| n.is_op && matches!(n.as_str(), ";" | "&"))
            {
                expect_case_pattern = true;
                start = true;
                index += 2;
                continue;
            }
            start = true;
        } else if start {
            if case_depth > 0 && word == "esac" {
                case_depth -= 1;
                index += 1;
                continue;
            }
            if word == "case" {
                case_depth += 1;
                index += 1;
                while index < words.len() && !words[index].is_op && words[index].as_str() != "in" {
                    index += 1;
                }
                if words
                    .get(index)
                    .is_some_and(|n| !n.is_op && n.as_str() == "in")
                {
                    index += 1;
                }
                expect_case_pattern = true;
                continue;
            }
            if let Some((hdr_idx, after)) = match_func_header(words, index) {
                if after.is_empty() {
                    index = hdr_idx + 1;
                    continue;
                }
                let (hit, end) = screen_glued_command(after, words, hdr_idx, root, depth);
                if hit {
                    return true;
                }
                start = false;
                index = end;
                continue;
            }
            if COMPOUND_KEYWORDS.contains(&word) {
                index += 1;
                continue;
            }
            if let Some(separate_target) = redirection(word) {
                index += if separate_target { 2 } else { 1 };
                continue;
            }
            let trimmed = word.trim_start_matches(['(', '{']);
            if trimmed.is_empty() || trimmed == "!" {
                index += 1;
                continue;
            }
            let name = trimmed
                .rsplit('/')
                .next()
                .unwrap_or(trimmed)
                .trim_end_matches([')', '}']);
            if WRAPPERS.contains(&name) {
                let (next, split) = skip_wrapper_flags(name, words, index + 1);
                if name == "eval" {
                    let mut end = next;
                    while end < words.len() && !words[end].is_op {
                        end += 1;
                    }
                    if next < end {
                        let joined = words[next..end]
                            .iter()
                            .map(Word::as_str)
                            .collect::<Vec<_>>()
                            .join(" ");
                        if screen_at(&joined, &[], root, depth + 1) {
                            return true;
                        }
                    }
                    start = false;
                    index = end;
                    continue;
                }
                if let Some(script) = split {
                    // `env -S 'cmd args' more`: the operand and the rest form the command.
                    let mut end = next;
                    while end < words.len() && !words[end].is_op {
                        end += 1;
                    }
                    let mut command = split_shell_words(&script);
                    command.extend(words[next..end].iter().cloned());
                    if network_at(&command, root, depth + 1) {
                        return true;
                    }
                    start = false;
                    index = end;
                    continue;
                }
                index = next;
                continue;
            }
            if secret_assignment(trimmed) || trimmed.contains('=') {
                index += 1;
                continue;
            }
            let mut end = index + 1;
            while end < words.len() && !words[end].is_op {
                end += 1;
            }
            let args = &words[index + 1..end];
            let sub = first_subcommand(name, args);
            if NETWORK.contains(&name)
                || matches!(
                    (name, sub.map(|(s, _)| s)),
                    ("docker" | "podman", Some("login"))
                        | ("gh", Some("auth"))
                        | ("npm", Some("login"))
                        | ("helm", Some("login" | "registry"))
                        | ("terraform" | "tofu" | "terragrunt", Some("login"))
                        | ("kubectl", Some("auth"))
                )
            {
                return true;
            }
            if archive_password(name, args) {
                return true;
            }
            // Drop kubectl invocations that read, write or configure secrets/credentials
            // or dump raw kubeconfig credentials via `kubectl config view --raw`.
            if name == "kubectl" {
                if let Some(("config", sub_idx)) = sub {
                    let rest = &args[sub_idx + 1..];
                    let has_view = rest.iter().any(|a| {
                        let s = a.as_str();
                        !s.starts_with('-') && s.eq_ignore_ascii_case("view")
                    });
                    let has_raw = rest.iter().any(|a| {
                        let s = a.as_str();
                        s == "--raw"
                            || (s.starts_with("--raw=") && !s.eq_ignore_ascii_case("--raw=false"))
                    });
                    if has_view && has_raw {
                        return true;
                    }
                }
                if args.iter().any(|arg| {
                    let s = arg.as_str();
                    s.eq_ignore_ascii_case("set-credentials") || is_kubectl_secret_arg(s)
                }) {
                    return true;
                }
            }
            start = false;
            index = end;
            continue;
        }
        index += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_archivers_given_a_password() {
        let word = concat!("hun", "ter2");
        for raw in [
            format!("zip -P {word} out.zip f"),
            format!("zip -rP {word} out.zip dir"),
            format!("zip --password {word} out.zip f"),
            format!("unzip -P {word} out.zip"),
            format!("unzip -qP {word} out.zip"),
            format!("7z a -p{word} out.7z f"),
            format!("unrar x -p{word} a.rar"),
        ] {
            assert!(carries_credential(&raw, &[]), "{raw}");
        }
        for raw in [
            "zip -r out.zip dir",
            "unzip -p out.zip f",
            "unzip -o out.zip",
            "7z x out.7z",
            "7z a -p out.7z f",
        ] {
            assert!(!carries_credential(raw, &[]), "{raw}");
        }
    }

    #[test]
    fn drops_commands_with_credentials() {
        let root = Path::new("/work/repo");
        for raw in [
            "API_TOKEN=abc123 make test",
            "./deploy --password hunter2",
            "git clone https://u:p@example.invalid/x",
            &format!(
                "gh pr list --repo {}",
                "ghp_".to_owned() + &"a1B2".repeat(9)
            ),
            "make test ARG=Zx8Qk2Lp9Vr4Tn7Wm3Yb6Hc1",
            "cat /home/someone/x",
            "ssh host make",
            "curl -H 'Authorization: x' localhost",
            "ping 10.0.0.1",
            "git push git@github.com",
            "ls ~/secrets",
            "git -c http.extraHeader=X-Thing:abc --version",
            "git -c 'http.extraHeader=Authorization: Bearer abc' fetch",
            "cargo publish --token abc",
            "mail me@latest.example",
            "sh -c 'true && API_TOKEN=x make'",
            "bash -c \"sh -c 'make --password hunter2'\"",
            "sh -c 'cat /home/someone/x'",
            "kubectl get secrets -n prod",
            "kubectl create secret generic app --from-literal=a=b",
            "kubectl auth can-i get pods",
            "kubectl -n prod auth can-i get pods",
            "kubectl --namespace=prod auth whoami",
            "kubectl get secret/db-creds",
            "kubectl get secrets/tls-cert",
            "kubectl get secret,configmap",
            "kubectl get pods,secrets,configmaps",
            "kubectl get secret.v1/db-creds",
            "kubectl config set-credentials admin",
            "kubectl config view --raw",
            "kubectl --context prod config view --raw",
            "helm registry login registry.example",
            "helm --kube-context prod registry login registry.example",
            "helm -n prod --debug registry login",
            "helm upgrade app ./chart --set a=1,db.password=hunter2",
            "helm upgrade app ./chart --set=a=1,db.password=hunter2",
            "helm upgrade app ./chart --set 'a=1, db.password = hunter2'",
            "terraform login",
            "terraform -chdir=infra login",
            "tofu -chdir=infra login",
            "terragrunt --working-dir infra login",
            "terraform apply -var 'db_password = hunter2'",
            "terraform apply -var=\"db_password = hunter2\"",
            "terraform apply -var=db_password = hunter2",
            "terraform apply -var db_password = hunter2",
            "terraform apply -var db_password= hunter2",
            "terraform apply -var db_password =hunter2",
            "docker --context prod login",
            "docker -c prod -D login registry.example",
            "docker build --build-arg=API_TOKEN=hunter2 .",
            "cargo publish --token -hunter2",
            "./deploy --password -hunter2",
            "./cli --secret -hunter2",
            "./cli --api-key -hunter2",
            "./cli --passphrase -hunter2",
            "sh -c 'true&&kubectl get secrets'",
            "true&&terraform login&&terraform init",
            "echo ok;ssh host",
            "true||docker login",
            "env -u FOO terraform login",
        ] {
            assert!(unsafe_command(raw, &[], root), "{raw}");
        }
        for raw in [
            "make test",
            "cargo test -p core token_parser",
            "cd /work/repo/server && make",
            "git log --oneline -n 5 2>/dev/null",
            "npm install left-pad@1.3.0",
            "npm install left-pad@latest @types/node@next",
            "sh -c 'cd server && make test'",
            "echo 'a&&b' && make test",
            "git rev-parse 3f9a1c2e7b40d3c1a8e9f0b2c4d6e8f0a1b3c5d7",
            "kubectl -n staging get pods",
            "kubectl get secretstore",
            "kubectl config view",
            "helm dependency update ./charts/app",
            "helm upgrade app ./chart --set a=1,replicas=3",
            "terraform -chdir=infra plan",
            "docker build --build-arg APP_ENV=staging .",
            "docker --context prod build --build-arg APP_ENV=staging .",
        ] {
            assert!(!unsafe_command(raw, &[], root), "{raw}");
        }
        assert!(unsafe_command("make", &["DB_PASSWORD=x".into()], root));
        // Paths outside the workspace count only for unsafe_command.
        assert!(!carries_credential("cd /srv/other && ls *.log", &[]));
        assert!(carries_credential("ssh host ls *.log", &[]));
        assert!(carries_credential("TOKEN=x ls *.log", &[]));
    }

    fn assert_screening(unsafe_raw: &[&str], safe_raw: &[&str]) {
        let root = Path::new("/work/repo");
        for raw in unsafe_raw {
            assert!(unsafe_command(raw, &[], root), "should drop: {raw}");
        }
        for raw in safe_raw {
            assert!(!unsafe_command(raw, &[], root), "should keep: {raw}");
        }
    }

    #[test]
    fn compound_keywords_and_leading_redirections_do_not_hide_the_command() {
        assert_screening(
            &[
                "if true; then kubectl get secrets; fi",
                "if true; then terraform login; fi",
                "</dev/null terraform login",
                "< /dev/null terraform login",
                "while true; do 2>/dev/null terraform login; done",
                "terraform 2>/dev/null login",
            ],
            &[
                "if true; then make test; fi",
                "</dev/null make test",
                "kubectl get pods",
            ],
        );
    }

    #[test]
    fn wrapper_long_flags_and_env_split_string_are_screened() {
        assert_screening(
            &[
                "sudo --user root terraform login",
                "sudo -Eu root terraform login",
                "doas -u root terraform login",
                "env -S terraform login",
                "env -S 'terraform login'",
                "env --split-string='kubectl get secrets'",
            ],
            &["sudo --user root make test", "env -S 'make test'"],
        );
    }

    #[test]
    fn background_operator_and_substitutions_are_screened() {
        let assign = concat!("echo $(API_", "TOKEN=x)");
        assert_screening(
            &[
                "true&terraform login",
                "echo $(kubectl get secrets)",
                "echo `kubectl get secrets`",
                "echo \"it's $(terraform login)\"",
                "diff <(kubectl get secrets) x",
                assign,
            ],
            &[
                "make test 2>&1",
                "cargo test &> log",
                "make test &",
                "echo $(date)",
            ],
        );
    }

    #[test]
    fn json_secret_values_and_kubectl_valued_globals_are_screened() {
        let set_json = concat!(
            "helm upgrade app ./chart --set-json 'db={\"pass",
            "word\":\"x\"}'"
        );
        assert_screening(
            &[
                set_json,
                "kubectl --stderrthreshold 0 config view --raw",
                "kubectl --kuberc k --log-backtrace-at x config view --raw",
            ],
            &[
                "helm upgrade app ./chart --set-json '{\"replicas\":3}'",
                "helm upgrade app ./chart --set replicas=3",
                "kubectl --stderrthreshold 0 get pods",
                "kubectl get pods",
            ],
        );
    }

    #[test]
    fn allowlists_rule_slots_and_text() {
        for token in [
            "make",
            "test:unit",
            "@scope/pkg",
            "server/api",
            "--include",
            "-p",
        ] {
            assert!(safe_token(token), "{token}");
        }
        for token in [
            "",
            "/etc",
            "../x",
            "x-->y",
            "a`b",
            "user@host",
            "http://x",
            "Zx8Qk2Lp9Vr4Tn7Wm3Yb6Hc1",
        ] {
            assert!(!safe_token(token), "{token}");
        }
        assert!(safe_rule_text("Run `make` from `server/`."));
        assert!(!safe_rule_text("Run `make from `server/`."));
        assert!(!safe_rule_text("a <!-- b"));
        assert!(!safe_rule_text(&"x".repeat(161)));
    }

    #[test]
    fn ansi_c_quoting_wrappers_shell_syntax_and_json_bypasses_are_screened() {
        let env_ansi = concat!("env $'API_", "TOKEN=hunter2'");
        let set_ansi = concat!("helm upgrade a ./c --set $'db.pass", "word=hunter2'");
        let json_obj = concat!(
            "helm upgrade a ./c --set-json 'db={\"creden",
            "tials\":{\"u\":\"a\",\"p\":\"hunter2\"}}'"
        );
        let json_arr = concat!(
            "helm upgrade a ./c --set-json '{\"sec",
            "ret\":[\"hunter2\"]}'"
        );
        let json_esc = concat!(
            "helm upgrade a ./c --set-json '{\"\\u0070ass",
            "word\":\"hunter2\"}'"
        );
        let json_quote = concat!(
            "helm upgrade a ./c --set-json \"a'b={\\\"pass",
            "word\\\":\\\"hunter2\\\"}\""
        );
        let hdr_api = concat!("mycli -H'X-Api-", "Key:hunter2' status");
        let hdr_auth = concat!("mycli -HAuthori", "zation:Basic123 status");
        let user_pass = concat!("mycli -u admin:hun", "ter2 status");
        let long_user_pass = concat!("mycli --user admin:hun", "ter2 status");
        let attached_user = concat!("mycli -uadmin:hun", "ter2 status");

        assert_screening(
            &[
                // 1. ANSI-C quoting `$'...'`
                "$'ssh' h",
                "$'\\x73\\x73\\x68' h",
                "$'kubectl' get secrets",
                "$'terraform' login",
                env_ansi,
                set_ansi,
                "echo $'a\\''&&terraform login",
                "echo $'a\\''$(terraform login)",
                // 2. Wrapper gaps (`env -`, `--argv0`, `-a`, `--ignore-signal`, `xargs`, `timeout`, `nice`)
                "env - terraform login",
                "env - kubectl get secrets",
                "env - ssh h",
                "env --argv0 foo terraform login",
                "env -a foo terraform login",
                "env --ignore-signal PIPE terraform login",
                "env --ignore-signal terraform login",
                "env --block-signal INT ssh h",
                "env --default-signal HUP kubectl get secrets",
                "echo h | xargs ssh",
                "xargs -I {} -P 4 terraform login",
                "timeout 10 terraform login",
                "timeout -k 5 -s KILL 30s kubectl get secrets",
                "nice terraform login",
                "nice -n 10 ssh h",
                "nice -10 kubectl get secrets",
                "nice --adjustment 5 terraform login",
                // 3. Shell syntax (`case`, functions, `${IFS}`/`$IFS`)
                "case x in x) kubectl get secrets;; esac",
                "case x in a) echo ok;; b) terraform login;; esac",
                "case x in (a|b) ssh h;; esac",
                "case x in a)kubectl get secrets;; esac",
                "f() { terraform login; }",
                "function f { terraform login; }",
                "function f() { kubectl get secrets; }",
                "f () { ssh h; }",
                "echo $(case a in a) ssh h;; esac)",
                "sh -c 'terraform${IFS}login'",
                "bash -c 'kubectl$IFS\"get\"${IFS}secrets'",
                "sh -c 'ssh${IFS}h'",
                // 4. JSON/flags & helm global flags
                json_obj,
                json_arr,
                json_esc,
                json_quote,
                hdr_api,
                hdr_auth,
                user_pass,
                long_user_pass,
                attached_user,
                "helm --plugins ./p registry login",
            ],
            &[
                // Benign controls must still learn cleanly
                "helm upgrade app ./chart --set replicas=3",
                "helm --plugins ./p upgrade app ./chart --set-json '{\"replicas\":3}'",
                "kubectl get pods",
                "env - make test",
                "env --ignore-signal PIPE make test",
                "timeout 10 make test",
                "nice -n 10 make test",
                "xargs -0 grep TODO",
                "case x in a) make test;; esac",
                "f() { make test; }",
                "function build { cargo test; }",
                "sh -c 'make${IFS}test'",
                "mycli -H 'Accept: application/json' status",
                "mycli -H'Accept: application/json' status",
                "docker run -u 1000:1000 alpine make",
                "sudo -u root make test",
                "git push -u origin main",
            ],
        );
    }

    #[test]
    fn xargs_optional_long_flags_case_parens_func_ifs_eval_and_stray_quote_json_are_screened() {
        let stray_dq_json = concat!(
            "helm upgrade a ./c --set-json 'a\"b={\"pass",
            "word\":\"hunter2\"}'"
        );
        let benign_json = concat!(
            "helm upgrade a ./c --set-json '{\"label\":\"pass",
            "word\",\"replicas\":3}'"
        );
        assert_screening(
            &[
                // 1. GNU xargs optional-value long flags never consume the next word.
                "echo h | xargs --replace ssh",
                "echo h | xargs --eof ssh",
                "echo h | xargs --max-lines ssh",
                "echo h | xargs --replace terraform login",
                // 2. Quoted or escaped `)` inside `case` patterns does not end pattern scanning.
                "case b in 'a)'|b) ssh h;; esac",
                "case b in a\\)|b) ssh h;; esac",
                "case b in ')'|b) ssh h;; esac",
                "case b in 'a)b') ssh h;; esac",
                "case b in 'a)'|b)ssh h;; esac",
                // 3. Function headers `f (){ ... }` and `f ()(...)` (and with `function`).
                "f (){ ssh h; }",
                "f ()(ssh h)",
                "f ()(terraform login)",
                "function f (){ ssh h; }",
                "function f ()(kubectl get secrets)",
                // 4. Case-modifying `${IFS^}` / `${IFS,,}` parameter expansions.
                "terraform${IFS^}login",
                "terraform${IFS^^}login",
                "ssh${IFS,,}h",
                "ssh${IFS,}h",
                // 5. `eval` wrapper and its string/split arguments.
                "eval terraform login",
                "eval -- terraform login",
                "eval \"terraform login\"",
                "eval 'echo ok;' 'ssh' 'h'",
                "eval 'cat /home/someone/x'",
                // 6. Stray `"` before JSON secret key in `--set-json`.
                stray_dq_json,
            ],
            &[
                "echo h | xargs --replace echo hi",
                "echo h | xargs --max-lines=2 make test",
                "case b in 'a)'|b) make test;; esac",
                "f (){ make test; }",
                "f ()(make test)",
                "make${IFS^}test",
                "eval make test",
                "eval \"make test\"",
                benign_json,
            ],
        );
    }

    #[test]
    fn escaped_case_paren_nested_ifs_and_builtin_stdbuf_wrappers_are_screened() {
        assert_screening(
            &[
                // 1. Escaped `\(` immediately before `case` pattern terminator `)`.
                "bash -c \"case '(' in \\\\() ssh host;; esac\"",
                "case '(' in \\() ssh host;; esac",
                "case '$' in \\$(x) ssh host;; esac",
                // 2. `${IFS[0]}` array subscript and nested-brace `${IFS:-${X}}` expansions.
                "bash -c 'ssh${IFS[0]}host'",
                "bash -c 'terraform${IFS:-${X}}login'",
                "bash -c 'terraform${IFS:-${X:-${Y}}}login'",
                "bash -c 'terraform${IFS:-\"}\"}login'",
                // 3. `builtin` and `stdbuf` wrappers (short attached, short separate, and long flags).
                "bash -c 'builtin eval terraform login'",
                "bash -c 'builtin -- eval ssh host'",
                "stdbuf -o0 ssh host",
                "stdbuf -o 0 terraform login",
                "stdbuf -i0 -oL -e0 ssh host",
                "stdbuf --output=0 --error L kubectl get secrets",
            ],
            &[
                "bash -c \"case '(' in \\\\() make test;; esac\"",
                "bash -c 'make${IFS[0]}test'",
                "bash -c 'make${IFS:-${X}}test'",
                "bash -c 'builtin echo ok'",
                "stdbuf -o0 cargo test",
                "stdbuf --output=L make test",
            ],
        );
    }

    #[test]
    fn key_assignments_and_key_shaped_slots_are_withheld() {
        let hex = concat!("9f86d081884c7d65", "9a2feaa0c55ad015");
        let letters = concat!("vqAeXbKpLmNoQrStUvW", "xYzAbCdEfGhPaoL");
        let hf = format!("{}{letters}", concat!("h", "f_"));
        for raw in [
            format!("HF_KEY= {hf} python train.py"),
            format!("DATADOG_KEY= {hex} ./deploy.sh"),
            format!("DATADOG_KEY={hex} ./deploy.sh"),
            format!("masterKey={hex} ./deploy.sh"),
            format!("export DD_API_KEY=\n{hex}"),
            format!("export DATADOG_KEY=\n{hex}\n./deploy.sh"),
            format!("python upload.py {hf}"),
        ] {
            assert!(carries_credential(&raw, &[]), "should drop: {raw}");
        }
        assert!(carries_credential(
            "./deploy.sh",
            &[format!("DATADOG_KEY={hex}")]
        ));
        for raw in [
            "pnpm install",
            "KEYBOARD=us setxkbmap",
            "MONKEY=1 make test",
            "sort -k2 data.txt",
            "export EDITOR=\nvim notes.txt",
            "cargo test -p core keyword_parser",
        ] {
            assert!(!carries_credential(raw, &[]), "should keep: {raw}");
        }
        for token in [hex, letters, hf.as_str()] {
            assert!(!safe_token(token), "{token}");
        }
        for token in [
            "pnpm",
            "deadbeef",
            "x86_64-unknown-linux-gnu",
            "buildIntegrationTests",
            "getUserAccountSettingsFromCache",
            "kubernetes-dashboard",
        ] {
            assert!(safe_token(token), "{token}");
        }
    }
}
