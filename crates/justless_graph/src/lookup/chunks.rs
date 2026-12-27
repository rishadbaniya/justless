//! Splits a file into the places lookup ranks: one per symbol, Markdown
//! section, configuration block or text window.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use justless_syntax::config_outline;
use justless_syntax::idl_graph::{self, IdlLanguage};
use justless_syntax::polyglot::{self, Grammar, Parsers};
use justless_syntax::rust_syntax::{self, HttpMethod, Kind};

/// Field order inside a posting: name, signature, doc comments, body, path.
pub const NAME: usize = 0;
pub const SIG: usize = 1;
pub const DOC: usize = 2;
pub const BODY: usize = 3;
pub const PATH: usize = 4;
pub const FIELDS: usize = 5;

const MAX_NAME: usize = 100;
const MAX_CHUNKS: usize = 2_000;
const FILE_CHUNK_LINES: usize = 80;
const TEXT_WINDOW: usize = 60;
const DOC_BLOCK: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Code,
    Doc,
    Text,
    Data,
    Log,
}

impl Class {
    pub fn bits(self) -> u8 {
        match self {
            Self::Code => 0,
            Self::Doc => 1,
            Self::Text => 2,
            Self::Data => 3,
            Self::Log => 4,
        }
    }

    pub fn from_bits(bits: u8) -> Option<Self> {
        Some(match bits {
            0 => Self::Code,
            1 => Self::Doc,
            2 => Self::Text,
            3 => Self::Data,
            4 => Self::Log,
            _ => return None,
        })
    }

    /// The `source` value lookup reports for results of this class.
    pub fn source(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Doc => "doc",
            Self::Text => "text",
            Self::Data => "data",
            Self::Log => "log",
        }
    }

    /// How strongly results of this class compete: data files and logs rank low.
    pub fn prior(self) -> f64 {
        match self {
            Self::Code | Self::Doc => 1.0,
            Self::Text => 0.8,
            Self::Data => 0.2,
            Self::Log => 0.5,
        }
    }
}

/// One ranked place. Lines are 1-based and `start..=end` is the displayed range.
pub struct Chunk<'a> {
    pub start: usize,
    pub end: usize,
    pub declaration: usize,
    pub name: String,
    pub kind: String,
    pub test: bool,
    pub class: Class,
    /// Text of the name, signature, doc and body fields. The path field is
    /// shared by every chunk of a file and added when the chunk is indexed.
    pub fields: [Vec<Cow<'a, str>>; 4],
}

impl<'a> Chunk<'a> {
    fn new(start: usize, end: usize, name: &str, kind: &str, class: Class) -> Self {
        Self {
            start,
            end,
            declaration: start,
            name: clip(name, MAX_NAME),
            kind: kind.to_owned(),
            test: false,
            class,
            fields: Default::default(),
        }
    }

    fn add(&mut self, field: usize, text: impl Into<Cow<'a, str>>) {
        self.fields[field].push(text.into());
    }
}

/// Clips `text` to at most `limit` bytes on a character boundary, marking the cut.
pub fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(limit.saturating_sub('…'.len_utf8()));
    format!("{}…", &text[..end])
}

const DATA_EXTENSIONS: &[&str] = &["csv", "tsv", "jsonl", "ndjson", "lock", "svg", "map", "log"];
const LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "Gemfile.lock",
    "go.sum",
    "composer.lock",
];

/// Whether `file` is a credential, dotenv, kubeconfig, K8s secret filename,
/// `.justless` internal state, or Terraform variable/state file that must NEVER
/// be indexed into `lookup` chunks or quoted in `pack`/`find`/snippets.
pub(crate) fn is_secret_file(file: &str) -> bool {
    if justless_core::text::secret_path(Path::new(file)) {
        return true;
    }
    let parts: Vec<String> = file
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .map(str::to_ascii_lowercase)
        .collect();
    let Some(name) = parts.last() else {
        return false;
    };
    let is_yaml_or_json =
        name.ends_with(".yaml") || name.ends_with(".yml") || name.ends_with(".json");
    parts
        .iter()
        .any(|part| part == "terraform.tfstate.d" || part == ".justless")
        || name == ".tfvars"
        || name.ends_with(".tfvars")
        || name.contains(".tfvars.")
        || name == "terraform.tfstate"
        || name.starts_with("terraform.tfstate.")
        || name.ends_with(".tfstate")
        || name.contains(".tfstate.")
        || name == "kubeconfig"
        || name.starts_with("kubeconfig.")
        || name.starts_with("kubeconfig-")
        || name.starts_with("kubeconfig_")
        || name.ends_with(".kubeconfig")
        || (is_yaml_or_json && name.contains("secret"))
}

fn file_name(file: &str) -> &str {
    file.rsplit('/').next().unwrap_or(file)
}

fn file_stem(file: &str) -> &str {
    let name = file_name(file);
    Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name)
}

fn extension(file: &str) -> String {
    Path::new(file_name(file))
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn ends_with_ignore_ascii_case(text: &str, suffix: &[u8]) -> bool {
    text.len() >= suffix.len()
        && text.as_bytes()[text.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

fn grammar_for(file: &str, text: &str) -> Option<Grammar> {
    if is_secret_file(file) {
        return None;
    }
    Grammar::detect(file, text).or_else(|| {
        (extension(file) == "hh" && Grammar::Cpp.is_available()).then_some(Grammar::Cpp)
    })
}

fn is_bazel_build_file(file: &str) -> bool {
    matches!(
        file_name(file).to_ascii_lowercase().as_str(),
        "build" | "build.bazel" | "buck"
    )
}

fn is_makefile(file: &str) -> bool {
    let lower = file_name(file).to_ascii_lowercase();
    matches!(lower.as_str(), "makefile" | "gnumakefile")
        || lower.starts_with("makefile.")
        || extension(file) == "mk"
}

fn is_build_file(file: &str) -> bool {
    let lower = file_name(file).to_ascii_lowercase();
    let ext = extension(file);
    matches!(
        lower.as_str(),
        "build"
            | "build.bazel"
            | "workspace"
            | "workspace.bazel"
            | "module.bazel"
            | "buck"
            | "cmakelists.txt"
    ) || matches!(ext.as_str(), "bzl" | "cmake")
        || is_makefile(file)
}

fn is_terraform_file(file: &str) -> bool {
    !is_secret_file(file) && matches!(extension(file).as_str(), "tf" | "tofu" | "hcl")
}

fn is_package_json_file(file: &str) -> bool {
    file_name(file).eq_ignore_ascii_case("package.json")
}

fn is_yaml_file(file: &str) -> bool {
    matches!(extension(file).as_str(), "yaml" | "yml")
}

fn is_docker_compose_file(file: &str) -> bool {
    let lower = file_name(file).to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "docker-compose.yml" | "docker-compose.yaml" | "compose.yml" | "compose.yaml"
    ) || ((lower.starts_with("docker-compose.") || lower.starts_with("compose."))
        && (lower.ends_with(".yml") || lower.ends_with(".yaml")))
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_number(line_starts: &[usize], byte_offset: usize) -> usize {
    line_starts
        .partition_point(|&start| start <= byte_offset)
        .max(1)
}

fn is_dockerfile(file: &str) -> bool {
    let lower = file_name(file).to_ascii_lowercase();
    let ext = extension(file);
    matches!(lower.as_str(), "dockerfile" | "containerfile")
        || lower.starts_with("dockerfile.")
        || lower.starts_with("containerfile.")
        || matches!(ext.as_str(), "dockerfile" | "containerfile")
}

fn is_cmake_file(file: &str) -> bool {
    file_name(file).eq_ignore_ascii_case("cmakelists.txt") || extension(file) == "cmake"
}

fn is_config_or_build_file(file: &str) -> bool {
    let lower = file_name(file).to_ascii_lowercase();
    let ext = extension(file);
    is_build_file(file)
        || is_terraform_file(file)
        || is_dockerfile(file)
        || matches!(
            lower.as_str(),
            "justfile" | ".justfile" | "caddyfile" | "haproxy.cfg" | "nginx.conf" | ".editorconfig"
        )
        || lower.starts_with("justfile.")
        || lower.starts_with("caddyfile.")
        || lower.starts_with("nginx.")
        || lower.starts_with("haproxy.")
        || matches!(
            ext.as_str(),
            "yaml"
                | "yml"
                | "json"
                | "jsonc"
                | "json5"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "properties"
                | "nix"
                | "just"
                | "caddy"
                | "caddyfile"
                | "nginx"
                | "haproxy"
                | "xml"
                | "plist"
        )
}

fn key_words(key: &str) -> Vec<String> {
    let chars: Vec<char> = key.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    for (index, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            continue;
        }
        if let Some(&previous) = index.checked_sub(1).and_then(|i| chars.get(i))
            && previous.is_ascii_alphanumeric()
        {
            let next_lower = chars.get(index + 1).is_some_and(char::is_ascii_lowercase);
            let boundary = (previous.is_ascii_lowercase() && c.is_ascii_uppercase())
                || (previous.is_ascii_uppercase() && c.is_ascii_uppercase() && next_lower)
                || previous.is_ascii_digit() != c.is_ascii_digit();
            if boundary && !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        }
        word.push(c.to_ascii_lowercase());
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn key_names_credential(key: &str) -> bool {
    const SUBSTRINGS: &[&str] = &[
        "secret",
        "token",
        "password",
        "passwd",
        "passphrase",
        "pass_phrase",
        "pass-phrase",
        "pass.phrase",
        "credential",
        "apikey",
        "api_key",
        "api-key",
        "api.key",
        "access_key",
        "access-key",
        "access.key",
        "accesskey",
        "private_key",
        "private-key",
        "private.key",
        "privatekey",
        "private",
        "passcode",
    ];
    let lower = key.to_ascii_lowercase();
    key.eq_ignore_ascii_case("authorization")
        || SUBSTRINGS.iter().any(|word| lower.contains(word))
        || key_words(key).iter().any(|word| {
            matches!(
                word.as_str(),
                "key"
                    | "auth"
                    | "cert"
                    | "signing"
                    | "bearer"
                    | "pass"
                    | "pwd"
                    | "pw"
                    | "creds"
                    | "cred"
                    | "cookie"
                    | "jwt"
                    | "dsn"
            )
        })
}

fn has_credential_url(value: &str) -> bool {
    value.split("://").skip(1).any(|rest| {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        authority.contains('@')
    })
}

fn has_auth_header_token(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let is_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if is_start {
            for kw in [b"bearer".as_slice(), b"basic", b"digest"] {
                if bytes.len() >= i + kw.len()
                    && bytes[i..i + kw.len()].eq_ignore_ascii_case(kw)
                    && bytes
                        .get(i + kw.len())
                        .is_some_and(|b| matches!(b, b' ' | b'\t'))
                {
                    let mut j = i + kw.len();
                    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                        j += 1;
                    }
                    let tok_start = j;
                    while j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric()
                            || matches!(bytes[j], b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-'))
                    {
                        j += 1;
                    }
                    if j - tok_start >= 8 {
                        return true;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

fn match_assignment_op(rest: &str, allow_colon: bool) -> Option<&str> {
    if let Some(after) = rest
        .strip_prefix("::=")
        .or_else(|| rest.strip_prefix("?="))
        .or_else(|| rest.strip_prefix("+="))
        .or_else(|| rest.strip_prefix("!="))
        .or_else(|| rest.strip_prefix(":="))
    {
        return Some(after);
    }
    if let Some(after) = rest.strip_prefix('=') {
        return (!after.starts_with('=')).then_some(after);
    }
    if allow_colon && let Some(after) = rest.strip_prefix(':') {
        return (!after.starts_with(':')).then_some(after);
    }
    None
}

fn split_assignment_op(line: &str, allow_colon: bool) -> Option<(&str, &str)> {
    let mut clean = line.trim_start();
    // Strip common Makefile / shell / Dockerfile assignment prefixes.
    loop {
        let stripped = clean
            .strip_prefix("export ")
            .or_else(|| clean.strip_prefix("export\t"))
            .or_else(|| clean.strip_prefix("override "))
            .or_else(|| clean.strip_prefix("override\t"))
            .or_else(|| clean.strip_prefix("private "))
            .or_else(|| clean.strip_prefix("private\t"))
            .or_else(|| {
                (clean.len() >= 4
                    && clean.as_bytes()[..3].eq_ignore_ascii_case(b"env")
                    && matches!(clean.as_bytes()[3], b' ' | b'\t'))
                .then(|| &clean[4..])
            })
            .or_else(|| {
                (clean.len() >= 4
                    && clean.as_bytes()[..3].eq_ignore_ascii_case(b"arg")
                    && matches!(clean.as_bytes()[3], b' ' | b'\t'))
                .then(|| &clean[4..])
            });
        match stripped {
            Some(next) => clean = next.trim_start(),
            None => break,
        }
    }
    if clean.is_empty() || clean.starts_with('#') {
        return None;
    }
    let bytes = clean.as_bytes();
    let (key, after_key) = if matches!(bytes[0], b'"' | b'\'') {
        let q = bytes[0];
        let mut i = 1usize;
        while i < bytes.len() {
            if q == b'"' && bytes[i] == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if bytes[i] == q {
                let k = &clean[1..i];
                let rest = &clean[i + 1..];
                return Some((
                    k,
                    match_assignment_op(rest.trim_start(), allow_colon)?.trim(),
                ));
            }
            i += 1;
        }
        return None;
    } else {
        let len = bytes
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            .count();
        if len == 0 {
            return None;
        }
        (&clean[..len], &clean[len..])
    };
    let after_op = match_assignment_op(after_key.trim_start(), allow_colon)?;
    Some((key, after_op.trim()))
}

fn rhs_has_non_empty_value(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return false;
    }
    let trimmed = trimmed.trim_end_matches(',').trim();
    !matches!(trimmed, "" | "\"\"" | "''" | "{}" | "[]" | "null" | "~")
}

fn has_nested_credential_assignment(line: &str, allow_colon: bool) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let boundary = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric()
                || matches!(bytes[i - 1], b'_' | b'.' | b'-'));
        if boundary && (b.is_ascii_alphabetic() || b == b'_' || matches!(b, b'"' | b'\'')) {
            let (key, after_key_idx) = if matches!(b, b'"' | b'\'') {
                let q = b;
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && bytes[j] != q {
                    if q == b'"' && bytes[j] == b'\\' {
                        j = (j + 2).min(bytes.len());
                        continue;
                    }
                    j += 1;
                }
                if j >= bytes.len() {
                    i += 1;
                    continue;
                }
                (&line[start..j], j + 1)
            } else {
                let start = i;
                let mut j = start;
                while j < bytes.len()
                    && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'.' | b'-'))
                {
                    j += 1;
                }
                (&line[start..j], j)
            };
            if !key.is_empty() && key_names_credential(key) {
                let rest = &line[after_key_idx..];
                let ws_trimmed = rest.trim_start_matches([' ', '\t']);
                if let Some(after_op) = match_assignment_op(ws_trimmed, allow_colon) {
                    let val = after_op.trim_start();
                    // Stop value check at closing brace/comma when inside inline objects.
                    let val_head = val.split(['}', ']']).next().unwrap_or(val).trim();
                    if rhs_has_non_empty_value(val_head) {
                        return true;
                    }
                }
            }
            i = after_key_idx.max(i + 1);
            continue;
        }
        i += 1;
    }
    false
}

fn line_may_show_credential_opts(line: &str, allow_colon: bool) -> bool {
    if justless_core::redact::finds_secret(line)
        || has_credential_url(line)
        || has_auth_header_token(line)
    {
        return true;
    }
    if let Some((key, val)) = split_assignment_op(line, allow_colon)
        && rhs_has_non_empty_value(val)
        && key_names_credential(key)
    {
        return true;
    }
    has_nested_credential_assignment(line, allow_colon)
}

pub(crate) fn line_may_show_credential(line: &str) -> bool {
    line_may_show_credential_opts(line, true)
}

fn ends_with_odd_backslashes(line: &str) -> bool {
    let trimmed = line.trim_end_matches('\r');
    let count = trimmed.bytes().rev().take_while(|&b| b == b'\\').count();
    count % 2 == 1
}

fn parse_make_define_var(line: &str) -> Option<&str> {
    let mut clean = line.trim_start();
    loop {
        let stripped = clean
            .strip_prefix("override ")
            .or_else(|| clean.strip_prefix("override\t"))
            .or_else(|| clean.strip_prefix("export "))
            .or_else(|| clean.strip_prefix("export\t"))
            .or_else(|| clean.strip_prefix("private "))
            .or_else(|| clean.strip_prefix("private\t"));
        match stripped {
            Some(next) => clean = next.trim_start(),
            None => break,
        }
    }
    let rest = clean
        .strip_prefix("define ")
        .or_else(|| clean.strip_prefix("define\t"))?
        .trim_start();
    let name = rest
        .split([' ', '\t', '=', ':', '?', '+', '!'])
        .next()?
        .trim();
    (!name.is_empty()).then_some(name)
}

fn hcl_line_brace_delta(line: &str) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut i = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'#' => break,
            b'/' if bytes.get(i + 1) == Some(&b'/') => break,
            b'"' => in_str = true,
            b'{' | b'[' => opens += 1,
            b'}' | b']' => closes += 1,
            _ => {}
        }
        i += 1;
    }
    (opens, closes)
}

fn hcl_heredoc_marker(val: &str) -> Option<&str> {
    let rest = val
        .trim_start()
        .strip_prefix("<<-")
        .or_else(|| val.trim_start().strip_prefix("<<"))?;
    let len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        .count();
    (len > 0).then(|| &rest[..len])
}

fn hcl_parse_block_header(line: &str) -> Option<(&str, Option<&str>)> {
    let trimmed = line.trim_start();
    let kind_len = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        .count();
    if kind_len == 0 {
        return None;
    }
    let kind = &trimmed[..kind_len];
    let rest = trimmed[kind_len..].trim_start();
    if let Some(after_q) = rest.strip_prefix('"') {
        let end = after_q.find('"')?;
        let label = &after_q[..end];
        if after_q[end + 1..].contains('{') {
            return Some((kind, Some(label)));
        }
    } else if rest.starts_with('{') {
        return Some((kind, None));
    }
    None
}

fn hcl_block_has_sensitive_true(lines: &[&str], start: usize, end: usize) -> bool {
    for line_no in start..=end {
        let Some(&line) = lines.get(line_no.saturating_sub(1)) else {
            continue;
        };
        if let Some((k, v)) = split_assignment_op(line, false)
            && k == "sensitive"
            && v.split(['#', '/', ' ', '\t', '}']).next() == Some("true")
        {
            return true;
        }
    }
    false
}

fn hcl_def_is_sensitive(kind: &str, name: &str, lines: &[&str], start: usize, end: usize) -> bool {
    let clean_name = name.rsplit('.').next().unwrap_or(name);
    let header_kind = lines
        .get(start.saturating_sub(1))
        .and_then(|l| hcl_parse_block_header(l))
        .map(|(k, _)| k);
    let effective_kind = match kind {
        "block" => header_kind.unwrap_or(kind),
        other => other,
    };
    if matches!(effective_kind, "variable" | "var" | "output") {
        return key_names_credential(clean_name) || hcl_block_has_sensitive_true(lines, start, end);
    }
    if matches!(effective_kind, "local" | "attr") {
        return key_names_credential(clean_name)
            || lines
                .get(start.saturating_sub(1))
                .is_some_and(|l| line_may_show_credential_opts(l, true));
    }
    false
}

fn cmake_line_sets_credential(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.len() < 4 || !trimmed.as_bytes()[..3].eq_ignore_ascii_case(b"set") {
        return false;
    }
    let after = trimmed[3..].trim_start();
    let Some(inner) = after.strip_prefix('(') else {
        return false;
    };
    let mut parts = inner.split_whitespace();
    let Some(var) = parts.next() else {
        return false;
    };
    let var = var.trim_matches(['"', '\'']);
    let Some(val) = parts.next() else {
        return false;
    };
    let val = val.trim_end_matches(')').trim();
    key_names_credential(var) && rhs_has_non_empty_value(val)
}

fn apply_sensitive_config_lines(file: &str, lines: &[&str], mask: &mut [bool]) {
    if is_makefile(file) {
        let mut in_sensitive_cont = false;
        let mut in_sensitive_define = false;
        for (idx, &line) in lines.iter().enumerate() {
            if in_sensitive_define {
                mask[idx] = true;
                let t = line.trim();
                if t == "endef" || t.starts_with("endef ") || t.starts_with("endef\t") {
                    in_sensitive_define = false;
                }
                continue;
            }
            if in_sensitive_cont {
                mask[idx] = true;
                if !ends_with_odd_backslashes(line) {
                    in_sensitive_cont = false;
                }
                continue;
            }
            if let Some(def_var) = parse_make_define_var(line)
                && key_names_credential(def_var)
            {
                mask[idx] = true;
                in_sensitive_define = true;
                continue;
            }
            if line_may_show_credential_opts(line, false) {
                mask[idx] = true;
                if ends_with_odd_backslashes(line) {
                    in_sensitive_cont = true;
                }
            }
        }
        return;
    }

    if is_terraform_file(file) {
        let mut heredoc_end: Option<String> = None;
        let mut sensitive_assign_depth: usize = 0;
        let mut brace_depth: usize = 0;
        let mut sensitive_block_depth: Option<usize> = None;

        for (idx, &line) in lines.iter().enumerate() {
            if let Some(ref marker) = heredoc_end {
                mask[idx] = true;
                if line.trim() == marker {
                    heredoc_end = None;
                }
                continue;
            }
            let (opens, closes) = hcl_line_brace_delta(line);
            if sensitive_assign_depth > 0 {
                mask[idx] = true;
                sensitive_assign_depth = sensitive_assign_depth
                    .saturating_add(opens)
                    .saturating_sub(closes);
                brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
                continue;
            }
            if let Some(block_depth) = sensitive_block_depth {
                let next_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
                if next_depth < block_depth {
                    // Closing `}` line of the block is safe if it holds only `}`.
                    if line.trim() != "}" {
                        mask[idx] = true;
                    }
                    sensitive_block_depth = None;
                } else {
                    mask[idx] = true;
                }
                brace_depth = next_depth;
                continue;
            }
            if brace_depth == 0
                && let Some((bkind, label)) = hcl_parse_block_header(line)
                && matches!(bkind, "variable" | "output")
            {
                // Find the matching end of this block to detect `sensitive = true`.
                let mut scan_depth = opens.saturating_sub(closes);
                let mut block_end = idx + 1;
                if scan_depth > 0 {
                    for (j, &cand) in lines.iter().enumerate().skip(idx + 1) {
                        let (o, c) = hcl_line_brace_delta(cand);
                        scan_depth = scan_depth.saturating_add(o).saturating_sub(c);
                        block_end = j + 1;
                        if scan_depth == 0 {
                            break;
                        }
                    }
                }
                let is_sens = label.is_some_and(key_names_credential)
                    || hcl_block_has_sensitive_true(lines, idx + 1, block_end);
                if is_sens {
                    if opens <= closes {
                        // Single-line block such as `variable "db_password" { default = "hunter2" }`.
                        mask[idx] = true;
                    } else {
                        // Multi-line block: header line only names the variable; mask all body lines.
                        sensitive_block_depth = Some(brace_depth + opens - closes);
                    }
                    brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
                    continue;
                }
            }
            if line_may_show_credential_opts(line, true) {
                mask[idx] = true;
                if let Some((_, val)) = split_assignment_op(line, true)
                    && let Some(marker) = hcl_heredoc_marker(val)
                {
                    heredoc_end = Some(marker.to_owned());
                } else if opens > closes {
                    sensitive_assign_depth = opens - closes;
                }
            }
            brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
        }
        return;
    }

    if is_yaml_file(file) {
        let mut block_parent: Option<isize> = None;
        for (idx, &line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            let indent = yaml_indent(line);
            if let Some(parent) = block_parent {
                if !trimmed.is_empty() && (indent as isize) <= parent {
                    block_parent = None;
                } else {
                    mask[idx] = true;
                    continue;
                }
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let kv_str = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
            if let Some((k, val)) = yaml_key_val(kv_str)
                && key_names_credential(k)
            {
                if yaml_is_block_indicator(val) {
                    mask[idx] = true;
                    block_parent = Some(indent as isize);
                    continue;
                }
                if rhs_has_non_empty_value(strip_yaml_comment(val)) {
                    mask[idx] = true;
                    continue;
                }
            }
            if line_may_show_credential_opts(line, true) {
                mask[idx] = true;
            }
        }
        return;
    }

    if is_dockerfile(file) {
        let mut in_sensitive_cont = false;
        for (idx, &line) in lines.iter().enumerate() {
            if in_sensitive_cont {
                mask[idx] = true;
                if !ends_with_odd_backslashes(line) {
                    in_sensitive_cont = false;
                }
                continue;
            }
            if line_may_show_credential_opts(line, false) {
                mask[idx] = true;
                if ends_with_odd_backslashes(line) {
                    in_sensitive_cont = true;
                }
            }
        }
        return;
    }

    let cmake = is_cmake_file(file);
    for (idx, &line) in lines.iter().enumerate() {
        if line_may_show_credential_opts(line, true) || (cmake && cmake_line_sets_credential(line))
        {
            mask[idx] = true;
        }
    }
}

/// Per-line mask (`true` = line may contain a secret and must never be indexed
/// or quoted) for `pack` and `find`: secret paths, PEM private key bodies,
/// Kubernetes Secret value lines, and lines matching `redact::finds_secret`.
pub(crate) fn secret_content_lines(file: &str, lines: &[&str]) -> Vec<bool> {
    if lines.is_empty() {
        return Vec::new();
    }
    if is_secret_file(file) {
        return vec![true; lines.len()];
    }
    let mut mask = justless_core::redact::private_key_lines(lines.iter().copied());
    if mask.len() < lines.len() {
        mask.resize(lines.len(), false);
    }
    let k8s = k8s_secret_value_lines(file, lines);
    for (slot, is_k8s) in mask.iter_mut().zip(k8s) {
        *slot |= is_k8s;
    }
    for (slot, &line) in mask.iter_mut().zip(lines) {
        if !*slot && justless_core::redact::finds_secret(line) {
            *slot = true;
        }
    }
    mask
}

/// Full per-line mask for `lookup` indexing and snippet rendering: everything
/// in [`secret_content_lines`] plus credential-assignment lines (including
/// multiline Makefile/HCL/YAML/Dockerfile continuations) for config, build,
/// and HCL files.
pub(crate) fn sensitive_lines(file: &str, lines: &[&str]) -> Vec<bool> {
    let mut mask = secret_content_lines(file, lines);
    if mask.is_empty() || is_secret_file(file) {
        return mask;
    }
    if is_config_or_build_file(file) {
        apply_sensitive_config_lines(file, lines, &mut mask);
    }
    mask
}

/// How a file is chunked and how its results rank.
pub fn classify(file: &str, text: &str, lines: usize) -> Class {
    if is_secret_file(file) {
        return Class::Data;
    }
    let name = file_name(file);
    let extension = extension(file);
    // Keep K8s JSON and flow-YAML Secrets (even single-line minified >300B or
    // >400 lines) in `Class::Text` so `structured_config()` routes them through
    // metadata-only secret chunkers instead of `data()`.
    if extension == "json" && is_k8s_json_secret_text(text) {
        return Class::Text;
    }
    if is_yaml_file(file) && is_k8s_secret_yaml_text(text) {
        return Class::Text;
    }
    let is_idl = IdlLanguage::detect(file, text).is_some();
    if DATA_EXTENSIONS.contains(&extension.as_str())
        || ends_with_ignore_ascii_case(name, b".min.js")
        || ends_with_ignore_ascii_case(name, b"-lock.json")
        || LOCKFILES.contains(&name)
        || text.len() > 300 * lines.max(1)
        || (!is_idl && !is_package_json_file(file) && extension == "json" && lines > 400)
    {
        Class::Data
    } else if matches!(extension.as_str(), "md" | "markdown" | "mdx") {
        Class::Doc
    } else if extension == "rs"
        || grammar_for(file, text).is_some()
        || is_idl
        || is_build_file(file)
        || is_terraform_file(file)
    {
        Class::Code
    } else {
        Class::Text
    }
}

/// Whether a path names test code.
pub fn test_path(file: &str) -> bool {
    let (dir, name) = file.rsplit_once('/').map_or(("", file), |(d, n)| (d, n));
    (!dir.is_empty()
        && dir
            .split('/')
            .any(|part| matches!(part, "test" | "tests" | "__tests__" | "spec" | "e2e")))
        || file.contains("_test.")
        || file.contains(".test.")
        || file.contains(".spec.")
        || name.starts_with("test_")
        || file.ends_with("_tests.rs")
}

/// A comment line: `//`, `#` (not `#[`), `/*`, `*`, `--`, `;` or a triple quote.
pub fn is_comment(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("//")
        || (line.starts_with('#') && !line[1..].starts_with('['))
        || line.starts_with("/*")
        || line.starts_with('*')
        || line.starts_with("--")
        || line.starts_with(';')
        || line.starts_with("\"\"\"")
        || line.starts_with("'''")
}

fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// The chunks of one file, in line order. `parsers` is reused across files.
pub fn chunk<'a>(file: &str, text: &'a str, parsers: &mut Parsers) -> Vec<Chunk<'a>> {
    if is_secret_file(file) {
        return Vec::new();
    }
    let lines = text.lines().collect::<Vec<_>>();
    if lines.is_empty() {
        return Vec::new();
    }
    let chunks = match classify(file, text, lines.len()) {
        Class::Data => return data(file, &lines),
        Class::Doc => markdown(file, &lines),
        // Code without definitions is split like text but keeps its class.
        Class::Code => match code(file, text, &lines, parsers) {
            Some(Some(chunks)) => chunks,
            Some(None) => return data(file, &lines),
            None => plain(file, &lines, Class::Code),
        },
        Class::Text | Class::Log => match structured_config(file, text, &lines) {
            Some(chunks) => chunks,
            None => plain(file, &lines, Class::Text),
        },
    };
    if chunks.len() > MAX_CHUNKS {
        data(file, &lines)
    } else {
        chunks
    }
}

/// The chunks of a file split like plain text, for a file whose parser failed.
pub fn plain_text<'a>(file: &str, text: &'a str) -> Vec<Chunk<'a>> {
    if is_secret_file(file) {
        return Vec::new();
    }
    let lines = text.lines().collect::<Vec<_>>();
    if lines.is_empty() {
        return Vec::new();
    }
    let class = match classify(file, text, lines.len()) {
        Class::Log => Class::Text,
        class => class,
    };
    plain(file, &lines, class)
}

fn data<'a>(file: &str, lines: &[&'a str]) -> Vec<Chunk<'a>> {
    let name = file_name(file);
    let mut chunk = Chunk::new(1, lines.len(), name, "data", Class::Data);
    chunk.add(NAME, name.to_owned());
    let first = lines[0];
    let masked = sensitive_lines(file, lines);
    if masked.first() != Some(&true)
        && !is_k8s_json_secret_text(first)
        && !line_may_show_credential(first)
    {
        chunk.add(SIG, &first[..first.floor_char_boundary(400)]);
    }
    vec![chunk]
}

struct Definition {
    start: usize,
    end: usize,
    declaration: usize,
    /// The simple name followed by the qualified path segments.
    terms: String,
    /// Optional contextual terms added to the DOC field (such as AsyncAPI
    /// section kind and enclosing/target channel addresses).
    doc_terms: Option<String>,
    display: String,
    kind: String,
    test: bool,
    /// When true (e.g. a sensitive Makefile or HCL assignment stripped by
    /// `config_outline`), index only `NAME` and `DOC`, never signature/body values.
    hide_body: bool,
}

fn push_term_token(buf: &mut String, token: &str) {
    if token.is_empty() {
        return;
    }
    if !buf.is_empty() {
        buf.push(' ');
    }
    buf.push_str(token);
}

/// Maps 1-based line ranges of OpenAPI 3.1 `webhooks:` entries and
/// `components.pathItems:` entries to `("webhook" | "pathitem", key_name)` so
/// lookup indexes webhook event names (e.g. `orderCreated`) and reusable
/// pathItem names into the endpoint's searchable terms even when an explicit
/// `operationId` overrides the endpoint display name.
fn openapi_enclosing_context(lines: &[&str]) -> Vec<(usize, usize, &'static str, String)> {
    let first_non_empty = lines
        .iter()
        .map(|l| l.trim_start_matches('\u{feff}').trim_start())
        .find(|l| !l.is_empty());
    if first_non_empty.is_some_and(|l| l.starts_with('{')) {
        return openapi_json_enclosing_context(lines);
    }
    openapi_yaml_enclosing_context(lines)
}

fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    quote = None;
                }
            }
            _ => match b {
                b'"' | b'\'' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b':' | b'-') => {
                    quote = Some(b);
                }
                b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => {
                    return &line[..i];
                }
                _ => {}
            },
        }
        i += 1;
    }
    line
}

fn yaml_unquote(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn yaml_key_val(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if matches!(bytes[0], b'"' | b'\'') {
        let q = bytes[0];
        let mut i = 1;
        while i < bytes.len() {
            if q == b'"' && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                let after = trimmed[i + 1..].trim_start();
                let rest = after.strip_prefix(':')?;
                if rest.is_empty() || rest.starts_with([' ', '\t']) {
                    return Some((&trimmed[1..i], rest.trim()));
                }
                return None;
            }
            i += 1;
        }
        return None;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':' && (idx + 1 == bytes.len() || matches!(bytes[idx + 1], b' ' | b'\t')) {
            let k = trimmed[..idx].trim();
            if !k.is_empty() && !k.starts_with(['-', '{', '[', '?']) {
                return Some((k, trimmed[idx + 1..].trim()));
            }
            return None;
        }
    }
    None
}

fn yaml_indent(line: &str) -> usize {
    line.bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count()
}

fn openapi_yaml_enclosing_context(lines: &[&str]) -> Vec<(usize, usize, &'static str, String)> {
    let mut out = Vec::new();
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Sec {
        None,
        Webhooks,
        Components,
        PathItems,
    }
    let mut sec = Sec::None;
    let mut path_items_indent = 0usize;
    let mut entry_indent: Option<usize> = None;
    let mut active: Option<(usize, &'static str, String)> = None;

    let close = |active: &mut Option<(usize, &'static str, String)>,
                 end_line: usize,
                 out: &mut Vec<(usize, usize, &'static str, String)>| {
        if let Some((start, tag, key)) = active.take()
            && end_line >= start
        {
            out.push((start, end_line, tag, key));
        }
    };

    for (idx, &raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let line = if idx == 0 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = yaml_indent(line);
        if indent == 0 {
            close(&mut active, line_no.saturating_sub(1), &mut out);
            entry_indent = None;
            sec = match yaml_key_val(line).map(|(k, _)| k) {
                Some("webhooks") => Sec::Webhooks,
                Some("components") => Sec::Components,
                _ => Sec::None,
            };
            continue;
        }
        match sec {
            Sec::None => {}
            Sec::Components => {
                if let Some((k, _)) = yaml_key_val(line)
                    && k == "pathItems"
                {
                    sec = Sec::PathItems;
                    path_items_indent = indent;
                    entry_indent = None;
                }
            }
            Sec::PathItems => {
                if indent <= path_items_indent {
                    close(&mut active, line_no.saturating_sub(1), &mut out);
                    entry_indent = None;
                    if let Some((k, _)) = yaml_key_val(line)
                        && k == "pathItems"
                    {
                        path_items_indent = indent;
                    } else {
                        sec = Sec::Components;
                    }
                    continue;
                }
                let target_ind = *entry_indent.get_or_insert(indent);
                if indent == target_ind {
                    close(&mut active, line_no.saturating_sub(1), &mut out);
                    if let Some((k, _)) = yaml_key_val(line)
                        && !k.starts_with('$')
                    {
                        active = Some((line_no, "pathitem", k.to_owned()));
                    }
                }
            }
            Sec::Webhooks => {
                let target_ind = *entry_indent.get_or_insert(indent);
                if indent == target_ind {
                    close(&mut active, line_no.saturating_sub(1), &mut out);
                    if let Some((k, _)) = yaml_key_val(line)
                        && !k.starts_with('$')
                    {
                        active = Some((line_no, "webhook", k.to_owned()));
                    }
                }
            }
        }
    }
    close(&mut active, lines.len(), &mut out);
    out
}

fn openapi_json_enclosing_context(lines: &[&str]) -> Vec<(usize, usize, &'static str, String)> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut webhooks_depth: Option<usize> = None;
    let mut components_depth: Option<usize> = None;
    let mut path_items_depth: Option<usize> = None;
    let mut active: Option<(usize, usize, &'static str, String)> = None;

    for (idx, &raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let line = if idx == 0 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let trimmed = line.trim();
        let entry_key = trimmed.strip_prefix('"').and_then(|rest| {
            let end = rest.find('"')?;
            let after = rest[end + 1..].trim_start();
            after.starts_with(':').then(|| &rest[..end])
        });
        let opens = trimmed.bytes().filter(|&b| b == b'{').count();
        let closes = trimmed.bytes().filter(|&b| b == b'}').count();

        if let Some(key) = entry_key {
            if depth == 1 && key == "webhooks" && opens > closes {
                webhooks_depth = Some(depth + opens - closes);
            } else if depth == 1 && key == "components" && opens > closes {
                components_depth = Some(depth + opens - closes);
            } else if components_depth == Some(depth) && key == "pathItems" && opens > closes {
                path_items_depth = Some(depth + opens - closes);
            } else if webhooks_depth == Some(depth) && !key.starts_with('$') {
                active = Some((line_no, depth, "webhook", key.to_owned()));
            } else if path_items_depth == Some(depth) && !key.starts_with('$') {
                active = Some((line_no, depth, "pathitem", key.to_owned()));
            }
        }

        depth = depth.saturating_add(opens).saturating_sub(closes);
        if let Some((start, entry_depth, _, _)) = &active
            && depth <= *entry_depth
            && line_no >= *start
        {
            let (start, _, tag, key) = active.take().unwrap();
            out.push((start, line_no, tag, key));
        }
        if webhooks_depth.is_some_and(|d| depth < d) {
            webhooks_depth = None;
        }
        if path_items_depth.is_some_and(|d| depth < d) {
            path_items_depth = None;
        }
        if components_depth.is_some_and(|d| depth < d) {
            components_depth = None;
        }
    }
    if let Some((start, _, tag, key)) = active {
        out.push((start, lines.len(), tag, key));
    }
    out
}

fn definitions(
    file: &str,
    text: &str,
    source_lines: &[&str],
    parsers: &mut Parsers,
) -> Vec<Definition> {
    let lines = source_lines.len();
    let mut definitions = Vec::new();
    if extension(file) == "rs" {
        let parsed = rust_syntax::parse(text);
        if let Ok(syntax) = &parsed {
            for symbol in &syntax.symbols {
                let display = symbol.path.join("::");
                definitions.push(Definition {
                    start: symbol.start,
                    end: symbol.end,
                    declaration: symbol.declaration,
                    terms: format!("{} {}", symbol.name, display),
                    doc_terms: None,
                    display,
                    kind: symbol.kind.clone(),
                    test: symbol.test,
                    hide_body: false,
                });
            }
        }
        drop(parsed);
        // proc-macro2 keeps every parsed file's text in a thread-local source map.
        // Nothing parsed above outlives this point (the syntax facts hold plain line
        // numbers and a parse error has been dropped), so clearing it is safe.
        proc_macro2::extra::invalidate_current_thread_spans();
    } else if let Some(grammar) = grammar_for(file, text)
        && let Ok(facts) = parsers.parse(grammar, text)
    {
        let file_route = (grammar.family() == Grammar::JavaScript)
            .then(|| polyglot::nextjs_route_path(file))
            .flatten();
        let route_framework = if file_name(file).starts_with("+server.") {
            "sveltekit"
        } else {
            "nextjs"
        };
        for definition in facts.definitions {
            let mut terms = format!("{} {}", definition.name, definition.path);
            let mut doc_terms = None;
            if let Some(route_path) = file_route.as_deref()
                && definition.name == definition.path
                && HttpMethod::parse(&definition.name).is_some()
                && source_lines
                    .get(definition.start.saturating_sub(1))
                    .is_some_and(|line| line.trim_start().starts_with("export"))
            {
                push_term_token(&mut terms, route_path);
                doc_terms = Some(format!("{route_framework} route {}", definition.name));
            }
            let hide_body = grammar == Grammar::Hcl
                && hcl_def_is_sensitive(
                    &definition.kind,
                    &definition.name,
                    source_lines,
                    definition.start,
                    definition.end,
                );
            definitions.push(Definition {
                start: definition.start,
                end: definition.end,
                declaration: definition.declaration,
                terms,
                doc_terms,
                display: definition.path,
                kind: definition.kind,
                test: definition.test,
                hide_body,
            });
        }
    } else if let Some(idl_lang) = IdlLanguage::detect(file, text) {
        let facts = idl_graph::parse(idl_lang, text);
        let def_count = facts.definitions.len();
        let mut extra_terms: Vec<String> = vec![String::new(); def_count];
        let mut has_route: Vec<bool> = vec![false; def_count];
        for route in &facts.routes {
            if let Some(slot) = extra_terms.get_mut(route.handler) {
                if let Some(m) = route.method {
                    push_term_token(slot, m.as_str());
                }
                push_term_token(slot, &route.path);
                has_route[route.handler] = true;
            }
        }
        let mut channel_addrs: Vec<Vec<&str>> = vec![Vec::new(); def_count];
        for (def_idx, addr) in &facts.channel_addresses {
            if let Some(slot) = extra_terms.get_mut(*def_idx) {
                push_term_token(slot, addr);
            }
            if let Some(addrs) = channel_addrs.get_mut(*def_idx)
                && !addrs.contains(&addr.as_str())
            {
                addrs.push(addr.as_str());
            }
        }
        let mut extra_docs: Vec<String> = vec![String::new(); def_count];
        match idl_lang {
            IdlLanguage::AsyncApi => {
                for (idx, def) in facts.definitions.iter().enumerate() {
                    extra_docs[idx] = format!("asyncapi {}", def.kind);
                }
                for reference in &facts.references {
                    if let (Some(from_idx), Some(to_idx)) = (reference.from, reference.target)
                        && let (Some(from_def), Some(to_def)) = (
                            facts.definitions.get(from_idx),
                            facts.definitions.get(to_idx),
                        )
                        && from_def.kind == "operation"
                        && to_def.kind == "channel"
                    {
                        let slot = &mut extra_docs[from_idx];
                        push_term_token(slot, &to_def.name);
                        for addr in &channel_addrs[to_idx] {
                            push_term_token(slot, addr);
                        }
                    }
                }
            }
            IdlLanguage::OpenApi => {
                let contexts = openapi_enclosing_context(source_lines);
                for (idx, def) in facts.definitions.iter().enumerate() {
                    let slot = &mut extra_docs[idx];
                    push_term_token(slot, "openapi");
                    push_term_token(slot, &def.kind);
                    if def.kind == "endpoint"
                        && let Some((_, _, ctx_kind, ctx_key)) = contexts
                            .iter()
                            .find(|(s, e, _, _)| def.start >= *s && def.start <= *e)
                    {
                        push_term_token(slot, ctx_kind);
                        push_term_token(&mut extra_terms[idx], ctx_key);
                    }
                }
            }
            IdlLanguage::Protobuf => {
                for (idx, def) in facts.definitions.iter().enumerate() {
                    if has_route[idx] {
                        let slot = &mut extra_docs[idx];
                        push_term_token(slot, "protobuf grpc http rest");
                        push_term_token(slot, &def.kind);
                    }
                }
            }
            IdlLanguage::Prisma => {
                for (idx, def) in facts.definitions.iter().enumerate() {
                    extra_docs[idx] = format!("prisma {}", def.kind);
                }
                for reference in &facts.references {
                    if reference.kind == Kind::Data
                        && let Some(from_idx) = reference.from
                        && let Some(slot) = extra_terms.get_mut(from_idx)
                    {
                        push_term_token(slot, &reference.name);
                        if let Some((_, short)) = reference.name.rsplit_once('.') {
                            push_term_token(slot, short);
                        }
                    }
                }
            }
            IdlLanguage::GraphQl => {}
        }
        for (idx, definition) in facts.definitions.into_iter().enumerate() {
            let mut terms = format!("{} {}", definition.name, definition.path);
            if let Some(extra) = extra_terms.get(idx)
                && !extra.is_empty()
            {
                terms.push(' ');
                terms.push_str(extra);
            }
            let doc_terms = extra_docs.get(idx).filter(|doc| !doc.is_empty()).cloned();
            definitions.push(Definition {
                start: definition.start,
                end: definition.end,
                declaration: definition.declaration,
                terms,
                doc_terms,
                display: definition.path,
                kind: definition.kind,
                test: definition.test,
                hide_body: false,
            });
        }
    } else if is_build_file(file) || is_terraform_file(file) {
        let line_starts = compute_line_starts(text);
        let sections = config_outline::sections(file, text, &line_starts);
        let bazel_pkg =
            is_bazel_build_file(file).then(|| file.rsplit_once('/').map_or("", |(dir, _)| dir));
        let makefile = is_makefile(file);
        let terraform = is_terraform_file(file);
        for section in sections {
            let start = line_number(&line_starts, section.bytes.start);
            let end_byte = section.bytes.end.saturating_sub(1).max(section.bytes.start);
            let end = line_number(&line_starts, end_byte);
            let declaration = line_number(&line_starts, section.signature_start);
            let mut terms = section.name.clone();
            if section.kind == "target"
                && let Some(pkg) = bazel_pkg
            {
                let label = format!("//{pkg}:{}", section.name);
                push_term_token(&mut terms, &label);
            }
            if terraform {
                push_term_token(&mut terms, section.kind);
            }
            let doc_terms = if makefile {
                Some(format!("makefile {}", section.kind))
            } else if terraform {
                Some(format!("terraform hcl {}", section.kind))
            } else {
                None
            };
            let hide_body = if makefile && section.kind == "var" {
                key_names_credential(&section.name)
                    || (section.header_end == section.signature_start
                        && source_lines
                            .get(start.saturating_sub(1))
                            .is_none_or(|l| parse_make_define_var(l).is_none()))
            } else if terraform {
                hcl_def_is_sensitive(section.kind, &section.name, source_lines, start, end)
                    || (start == end && section.header_end == section.signature_start)
            } else {
                false
            };
            definitions.push(Definition {
                start,
                end,
                declaration,
                terms,
                doc_terms,
                display: section.name,
                kind: section.kind.to_owned(),
                test: section.kind == "test",
                hide_body,
            });
        }
    }
    definitions.retain(|definition| definition.kind != "file");
    for definition in &mut definitions {
        definition.end = definition.end.clamp(1, lines);
        definition.start = definition.start.clamp(1, definition.end);
        definition.declaration = definition
            .declaration
            .clamp(definition.start, definition.end);
    }
    definitions.sort_by_key(|definition| (definition.start, std::cmp::Reverse(definition.end)));
    definitions
}

/// Line numbers in `start..=end` outside every range in `nested`, which must be
/// sorted by start.
fn own_lines(start: usize, end: usize, nested: &[(usize, usize)]) -> Vec<usize> {
    let mut own = Vec::new();
    let mut line = start;
    for &(from, to) in nested {
        while line < from && line <= end {
            own.push(line);
            line += 1;
        }
        line = line.max(to + 1);
    }
    while line <= end {
        own.push(line);
        line += 1;
    }
    own
}

/// Ranges in `ranges` (sorted by start, then end descending) strictly inside
/// the range at `index`.
fn nested(ranges: &[(usize, usize)], index: usize) -> Vec<(usize, usize)> {
    let (start, end) = ranges[index];
    let mut inside = ranges
        .iter()
        .enumerate()
        .filter(|&(other, &(from, to))| {
            other != index && start <= from && to <= end && (from, to) != (start, end)
        })
        .map(|(_, &range)| range)
        .collect::<Vec<_>>();
    inside.sort_unstable();
    inside
}

fn starts_docstring(line: &str) -> bool {
    let line = line.trim_start();
    let line = line
        .strip_prefix(['r', 'u', 'R', 'U', 'b', 'f'])
        .unwrap_or(line);
    line.starts_with("\"\"\"") || line.starts_with("'''")
}

/// Symbol chunks, `None` when the file has no definitions, or `Some(None)`
/// when it has too many to be worth splitting.
fn code<'a>(
    file: &str,
    text: &str,
    lines: &[&'a str],
    parsers: &mut Parsers,
) -> Option<Option<Vec<Chunk<'a>>>> {
    let definitions = definitions(file, text, lines, parsers);
    if definitions.is_empty() {
        return None;
    }
    if definitions.len() > MAX_CHUNKS {
        return Some(None);
    }
    let line = |number: usize| lines[number - 1];
    let masked = sensitive_lines(file, lines);
    let is_masked = |number: usize| masked.get(number.saturating_sub(1)) == Some(&true);
    let test_file = test_path(file);
    // A comment or decorator block directly above a definition is part of it,
    // but never reaches back into an earlier definition that already ended.
    let mut ranges = Vec::with_capacity(definitions.len());
    let mut open = Vec::<usize>::new();
    let mut closed = 0;
    for (index, definition) in definitions.iter().enumerate() {
        while let Some(&top) = open.last() {
            if definitions[top].end < definition.start {
                closed = closed.max(definitions[top].end);
                open.pop();
            } else {
                break;
            }
        }
        let mut first = definition.start;
        while first > 1
            && first - 1 > closed
            && definition.start - first < DOC_BLOCK
            && (is_comment(line(first - 1)) || line(first - 1).trim_start().starts_with('@'))
        {
            first -= 1;
        }
        ranges.push((first, definition.end));
        open.push(index);
    }
    let mut chunks = Vec::new();
    for (index, definition) in definitions.iter().enumerate() {
        let (first, end) = ranges[index];
        let own = own_lines(first, end, &nested(&ranges, index));
        let mut chunk = Chunk::new(
            first,
            end,
            &definition.display,
            &definition.kind,
            Class::Code,
        );
        chunk.declaration = definition.declaration;
        chunk.test = definition.test || test_file;
        chunk.add(NAME, definition.terms.clone());
        if let Some(doc_terms) = &definition.doc_terms {
            chunk.add(DOC, doc_terms.clone());
        }
        if definition.hide_body {
            chunks.push(chunk);
            continue;
        }
        let mut used = vec![false; own.len()];
        let position = |number: usize| own.binary_search(&number).ok();
        // Doc: the block above, and comments or decorators between the start and the name
        // (the index starts a decorated Python definition at its first decorator).
        for (slot, &number) in own.iter().enumerate() {
            if number < definition.start
                || (number < definition.declaration
                    && (is_comment(line(number)) || line(number).trim_start().starts_with('@')))
            {
                if !is_masked(number) {
                    chunk.add(DOC, line(number));
                }
                used[slot] = true;
            }
        }
        // Signature: from the name to the line that opens the body.
        let mut last_signature = definition.declaration;
        for number in definition.declaration..=end.min(definition.declaration + 3) {
            let Some(slot) = position(number) else {
                continue;
            };
            if !is_masked(number) {
                chunk.add(SIG, line(number));
            }
            used[slot] = true;
            last_signature = number;
            if line(number).trim_end().ends_with(['{', ':', ';', ')']) {
                break;
            }
        }
        // A leading docstring belongs with the doc comments.
        if let Some(slot) = own.iter().position(|&number| number > last_signature)
            && starts_docstring(line(own[slot]))
        {
            let opening = line(own[slot]).trim();
            let quote = if opening.contains("'''") {
                "'''"
            } else {
                "\"\"\""
            };
            let closes_here = opening
                .find(quote)
                .is_some_and(|at| opening[at + 3..].contains(quote));
            for (offset, &number) in own[slot..].iter().take(DOC_BLOCK).enumerate() {
                if !is_masked(number) {
                    chunk.add(DOC, line(number));
                }
                used[slot + offset] = true;
                if closes_here || (offset > 0 && line(number).contains(quote)) {
                    break;
                }
            }
        }
        for (slot, &number) in own.iter().enumerate() {
            if !used[slot] && !is_masked(number) {
                chunk.add(BODY, line(number));
            }
        }
        chunks.push(chunk);
    }
    // Lines outside every definition, such as imports and module comments.
    let mut covered = vec![false; lines.len() + 1];
    for &(first, end) in &ranges {
        covered[first..=end].fill(true);
    }
    let mut runs = Vec::<Vec<usize>>::new();
    let uncovered = covered
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, covered)| !**covered)
        .map(|(number, _)| number);
    for number in uncovered {
        match runs.last_mut() {
            Some(run) if number - run[run.len() - 1] <= 3 && number - run[0] < FILE_CHUNK_LINES => {
                run.push(number)
            }
            _ => runs.push(vec![number]),
        }
    }
    let stem = file_stem(file);
    for run in &runs {
        let first = run.iter().position(|&number| !is_blank(line(number)));
        let last = run.iter().rposition(|&number| !is_blank(line(number)));
        let (Some(first), Some(last)) = (first, last) else {
            continue;
        };
        let run = &run[first..=last];
        if run
            .iter()
            .filter(|&&number| !is_blank(line(number)))
            .count()
            < 2
        {
            continue;
        }
        let mut chunk = Chunk::new(run[0], run[run.len() - 1], stem, "file", Class::Code);
        chunk.test = test_file;
        chunk.declaration = run[0];
        chunk.add(NAME, stem.to_owned());
        for &number in run {
            if is_masked(number) {
                continue;
            }
            let field = if is_comment(line(number)) { DOC } else { BODY };
            chunk.add(field, line(number));
        }
        chunks.push(chunk);
    }
    chunks.sort_by_key(|chunk| (chunk.start, std::cmp::Reverse(chunk.end)));
    Some(Some(chunks))
}

/// One chunk per heading, as `read` outlines Markdown, running to the next
/// heading of any level. Lines before the first heading form a preamble.
fn markdown<'a>(file: &str, lines: &[&'a str]) -> Vec<Chunk<'a>> {
    let headings = justless_core::markdown::headings(lines);
    let masked = sensitive_lines(file, lines);
    let name = file_name(file);
    let stem = file_stem(file);
    let mut chunks = Vec::new();
    let preamble = headings
        .first()
        .map_or(lines.len(), |heading| heading.first);
    if lines[..preamble]
        .iter()
        .filter(|line| !is_blank(line))
        .count()
        >= 2
    {
        let mut chunk = Chunk::new(1, preamble, name, "section", Class::Doc);
        chunk.add(NAME, name.to_owned());
        chunk.add(DOC, stem.to_owned());
        for (idx, line) in lines[..preamble].iter().enumerate() {
            if masked.get(idx) != Some(&true) {
                chunk.add(BODY, *line);
            }
        }
        chunks.push(chunk);
    }
    let mut ancestors = Vec::<(usize, &str)>::new();
    for (index, heading) in headings.iter().enumerate() {
        // `end` is the 1-based last line of the chunk and the 0-based line after it.
        let end = headings
            .get(index + 1)
            .map_or(lines.len(), |next| next.first);
        while ancestors
            .last()
            .is_some_and(|(depth, _)| *depth >= heading.level)
        {
            ancestors.pop();
        }
        let raw_title = heading.title.as_str();
        let title = if justless_core::redact::finds_secret(raw_title) {
            ""
        } else {
            raw_title
        };
        let display = if title.is_empty() { name } else { title };
        let mut chunk = Chunk::new(heading.first + 1, end, display, "section", Class::Doc);
        chunk.add(NAME, title.to_owned());
        for (_, ancestor) in &ancestors {
            chunk.add(DOC, ancestor.to_string());
        }
        chunk.add(DOC, stem.to_owned());
        for (offset, line) in lines[heading.last + 1..end].iter().enumerate() {
            let idx = heading.last + 1 + offset;
            if masked.get(idx) != Some(&true) {
                chunk.add(BODY, *line);
            }
        }
        chunks.push(chunk);
        ancestors.push((heading.level, title));
    }
    chunks
}

/// Strips the bracketed or parenthesized summary suffix `config_outline`
/// appends to labels (e.g. `"workspaces [packages/*, apps/*]"` -> `"workspaces"`).
fn section_base_name(label: &str) -> &str {
    let base = label.split_once(" [").map_or(label, |(head, _)| head);
    base.split_once(" (").map_or(base, |(head, _)| head).trim()
}

fn yaml_is_block_indicator(raw: &str) -> bool {
    let clean = strip_yaml_comment(raw).trim();
    let Some(rest) = clean.strip_prefix(['|', '>']) else {
        return false;
    };
    rest.bytes()
        .all(|b| matches!(b, b'+' | b'-') || b.is_ascii_digit())
}

fn is_safe_k8s_key_name(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key.contains(['\\', '\n', '\r', '\t', ' '])
        && !key.contains("://")
        && !justless_core::redact::finds_secret(key)
}

fn is_safe_k8s_scalar(raw: &str) -> Option<&str> {
    if yaml_is_block_indicator(raw) {
        return None;
    }
    let clean = strip_yaml_comment(raw).trim();
    if clean.is_empty() || clean.starts_with(['{', '[', '*', '!']) {
        return None;
    }
    let val = yaml_unquote(clean).trim();
    if val.is_empty() || val.contains("://") || justless_core::redact::finds_secret(val) {
        return None;
    }
    Some(val)
}

fn k8s_kind_is_secret(raw_val: &str) -> bool {
    let clean = strip_yaml_comment(raw_val).trim();
    if clean.is_empty()
        || clean.starts_with(['*', '|', '>', '{', '[', '!', '&'])
        || clean.contains('\\')
    {
        return true;
    }
    let lower = yaml_unquote(clean).trim().to_ascii_lowercase();
    lower.ends_with("secret") || lower.ends_with("secretlist")
}

fn k8s_section_kind(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "deployment" => "deployment",
        "statefulset" => "statefulset",
        "daemonset" => "daemonset",
        "replicaset" => "replicaset",
        "replicationcontroller" => "replicationcontroller",
        "job" => "job",
        "cronjob" => "cronjob",
        "pod" => "pod",
        "service" => "service",
        "ingress" => "ingress",
        "httproute" => "httproute",
        "gateway" => "gateway",
        "configmap" => "configmap",
        "secret" => "secret",
        "externalsecret" => "externalsecret",
        "sealedsecret" => "sealedsecret",
        "serviceaccount" => "serviceaccount",
        "role" => "role",
        "clusterrole" => "clusterrole",
        "rolebinding" => "rolebinding",
        "clusterrolebinding" => "clusterrolebinding",
        "networkpolicy" => "networkpolicy",
        "horizontalpodautoscaler" => "hpa",
        "poddisruptionbudget" => "pdb",
        "persistentvolumeclaim" => "pvc",
        "persistentvolume" => "pv",
        "namespace" => "namespace",
        "customresourcedefinition" => "crd",
        "helmrelease" => "helmrelease",
        "kustomization" => "kustomization",
        "scaledobject" => "scaledobject",
        "trigger" => "trigger",
        _ => "resource",
    }
}

/// Extracts ONLY the top-level mapping key names from a YAML flow mapping
/// (`{ KEY_A: "val", KEY_B: "val" }`), discarding all values without storing them.
fn yaml_flow_mapping_keys(raw: &str, out: &mut BTreeSet<String>) {
    let clean = strip_yaml_comment(raw).trim();
    let Some(inner) = clean.strip_prefix('{') else {
        return;
    };
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut expecting_key = true;
    while i < bytes.len() {
        match bytes[i] {
            b'}' if depth == 0 => break,
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => {
                expecting_key = true;
                i += 1;
            }
            b' ' | b'\t' => {
                i += 1;
            }
            _ if depth == 0 && expecting_key => {
                let start = i;
                if matches!(bytes[i], b'"' | b'\'') {
                    let q = bytes[i];
                    i += 1;
                    while i < bytes.len() {
                        if q == b'"' && bytes[i] == b'\\' {
                            i = (i + 2).min(bytes.len());
                            continue;
                        }
                        if bytes[i] == q {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    let key = yaml_unquote(&inner[start..i]);
                    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b':') {
                        if is_safe_k8s_key_name(key) {
                            out.insert(key.to_owned());
                        }
                        i += 1;
                        expecting_key = false;
                    }
                } else {
                    while i < bytes.len() && !matches!(bytes[i], b':' | b',' | b'}' | b'{' | b'[') {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b':') {
                        let key = inner[start..i].trim();
                        if is_safe_k8s_key_name(key) {
                            out.insert(key.to_owned());
                        }
                        i += 1;
                        expecting_key = false;
                    }
                }
            }
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if q == b'"' && bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
}

/// Splits YAML lines into 1-based inclusive `(start, end)` document ranges,
/// ignoring `---` lines inside block scalars (`|` / `>`).
fn split_yaml_docs(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut raw_docs: Vec<(usize, usize)> = Vec::new();
    let mut doc_start = 1usize;
    let mut block_parent: Option<isize> = None;

    for (idx, &raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let line = if idx == 0 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let trimmed = line.trim();
        let indent = yaml_indent(line);

        if let Some(parent) = block_parent {
            if !trimmed.is_empty() && (indent as isize) <= parent {
                block_parent = None;
            } else {
                continue;
            }
        }

        if indent == 0
            && (trimmed == "---" || trimmed.starts_with("--- ") || trimmed.starts_with("---\t"))
        {
            if line_no > doc_start {
                raw_docs.push((doc_start, line_no - 1));
            }
            doc_start = if trimmed == "---" {
                line_no + 1
            } else {
                line_no
            };
            continue;
        }
        if indent == 0 && trimmed == "..." {
            if line_no > doc_start {
                raw_docs.push((doc_start, line_no - 1));
            }
            doc_start = line_no + 1;
            continue;
        }

        let kv_line = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
        if let Some((_, val)) = yaml_key_val(kv_line)
            && yaml_is_block_indicator(val)
        {
            block_parent = Some(indent as isize);
        }
    }
    if doc_start <= lines.len() {
        raw_docs.push((doc_start, lines.len()));
    }

    let is_meta_noise = |line: &str| {
        let t = line.trim();
        t.is_empty()
            || t.starts_with('#')
            || t.starts_with('%')
            || t == "---"
            || t == "..."
            || (t.starts_with("{{") && t.ends_with("}}"))
    };

    let mut docs = Vec::new();
    for (mut s, mut e) in raw_docs {
        while s <= e && is_meta_noise(lines[s - 1]) {
            s += 1;
        }
        while e >= s && is_meta_noise(lines[e - 1]) {
            e -= 1;
        }
        if s <= e {
            docs.push((s, e));
        }
    }
    docs
}

fn yaml_strip_doc_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("--- ")
        .or_else(|| trimmed.strip_prefix("---\t"))
    {
        rest.trim_start()
    } else {
        line
    }
}

fn yaml_doc_is_flow_root(lines: &[&str], start: usize, end: usize) -> bool {
    for line_no in start..=end {
        let raw = lines[line_no - 1];
        let line = if line_no == 1 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let line = yaml_strip_doc_prefix(line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        return trimmed.starts_with(['{', '[']);
    }
    false
}

/// Parses top-level `(unquoted_key, trimmed_raw_value)` entries of a YAML flow
/// mapping `{ ... }` (handling single/double quotes, escapes, nested flow
/// containers, and `#` comments).
fn yaml_flow_mapping_entries(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('{') else {
        return out;
    };
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    let skip_ws_and_comments = |bytes: &[u8], i: &mut usize| {
        while *i < bytes.len() {
            match bytes[*i] {
                b' ' | b'\t' | b'\r' | b'\n' => *i += 1,
                b'#' => {
                    while *i < bytes.len() && bytes[*i] != b'\n' {
                        *i += 1;
                    }
                }
                _ => break,
            }
        }
    };
    loop {
        skip_ws_and_comments(bytes, &mut i);
        if i >= bytes.len() || bytes[i] == b'}' {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        // Parse key
        let key_start = i;
        let key = if matches!(bytes[i], b'"' | b'\'') {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() {
                if q == b'"' && bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            yaml_unquote(&inner[key_start..i]).to_owned()
        } else {
            while i < bytes.len() && !matches!(bytes[i], b':' | b',' | b'}' | b'{' | b'[' | b'\n') {
                i += 1;
            }
            inner[key_start..i].trim().to_owned()
        };
        skip_ws_and_comments(bytes, &mut i);
        if bytes.get(i) != Some(&b':') {
            // Skip to next comma or closing brace at depth 0
            while i < bytes.len() && !matches!(bytes[i], b',' | b'}') {
                i += 1;
            }
            continue;
        }
        i += 1; // consume ':'
        skip_ws_and_comments(bytes, &mut i);
        // Parse value until `,` or `}` at depth 0
        let val_start = i;
        let mut depth = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'"' | b'\'' => {
                    let q = bytes[i];
                    i += 1;
                    while i < bytes.len() {
                        if q == b'"' && bytes[i] == b'\\' {
                            i = (i + 2).min(bytes.len());
                            continue;
                        }
                        if bytes[i] == q {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                }
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    i += 1;
                }
                b',' if depth == 0 => break,
                b'#' if depth == 0 && (i == val_start || matches!(bytes[i - 1], b' ' | b'\t')) => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        let val = inner[val_start..i].trim().to_owned();
        if !key.is_empty() {
            out.push((key, val));
        }
        if bytes.get(i) == Some(&b',') {
            i += 1;
        }
    }
    out
}

fn yaml_flow_seq_mappings(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(inner) = raw.trim().strip_prefix('[') else {
        return out;
    };
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b']' => break,
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if q == b'"' && bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'{' => {
                let start = i;
                let mut depth = 0usize;
                while i < bytes.len() {
                    match bytes[i] {
                        b'"' | b'\'' => {
                            let q = bytes[i];
                            i += 1;
                            while i < bytes.len() {
                                if q == b'"' && bytes[i] == b'\\' {
                                    i = (i + 2).min(bytes.len());
                                    continue;
                                }
                                if bytes[i] == q {
                                    i += 1;
                                    break;
                                }
                                i += 1;
                            }
                        }
                        b'{' => {
                            depth += 1;
                            i += 1;
                        }
                        b'}' => {
                            depth -= 1;
                            i += 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
                out.push(inner[start..i].to_owned());
            }
            _ => i += 1,
        }
    }
    out
}

fn yaml_flow_mapping_is_k8s_secret(raw: &str) -> bool {
    let entries = yaml_flow_mapping_entries(raw);
    for (k, v) in &entries {
        if k == "kind" && k8s_kind_is_secret(v) {
            return true;
        }
        if matches!(k.as_str(), "stringData" | "encryptedData") {
            return true;
        }
        if k == "items" && v.trim_start().starts_with('[') {
            for item in yaml_flow_seq_mappings(v) {
                if yaml_flow_mapping_is_k8s_secret(&item) {
                    return true;
                }
            }
        }
    }
    false
}

fn yaml_join_flow_doc(lines: &[&str], start: usize, end: usize) -> String {
    let mut joined = String::new();
    for line_no in start..=end {
        let raw = lines[line_no - 1];
        let line = if line_no == 1 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let line = if line_no == start {
            yaml_strip_doc_prefix(line)
        } else {
            line
        };
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined.push_str(line);
    }
    joined
}

fn is_k8s_secret_yaml_text(text: &str) -> bool {
    if !(text.contains("Secret")
        || text.contains("secret")
        || text.contains("stringData")
        || text.contains("encryptedData")
        || text.contains("apiVersion"))
    {
        return false;
    }
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return false;
    }
    split_yaml_docs(&lines)
        .into_iter()
        .any(|(s, e)| is_k8s_secret_yaml_doc(&lines, s, e))
}

fn is_k8s_secret_yaml_doc(lines: &[&str], start: usize, end: usize) -> bool {
    if yaml_doc_is_flow_root(lines, start, end) {
        let joined = yaml_join_flow_doc(lines, start, end);
        let trimmed = joined.trim_start();
        if trimmed.starts_with('{') {
            return yaml_flow_mapping_is_k8s_secret(trimmed);
        }
        if trimmed.starts_with('[') {
            return yaml_flow_seq_mappings(trimmed)
                .iter()
                .any(|item| yaml_flow_mapping_is_k8s_secret(item));
        }
    }
    let mut is_list = false;
    let mut block_parent: Option<isize> = None;
    for line_no in start..=end {
        let raw = lines[line_no - 1];
        let line = if line_no == 1 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let line = yaml_strip_doc_prefix(line);
        let trimmed = line.trim();
        let indent = yaml_indent(line);
        if let Some(parent) = block_parent {
            if !trimmed.is_empty() && (indent as isize) <= parent {
                block_parent = None;
            } else {
                continue;
            }
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "?" || trimmed.starts_with("? ") {
            return true;
        }
        let kv_str = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
        if kv_str.starts_with('{') && yaml_flow_mapping_is_k8s_secret(kv_str) {
            return true;
        }
        if let Some((k, val)) = yaml_key_val(kv_str) {
            if yaml_is_block_indicator(val) {
                block_parent = Some(indent as isize);
            }
            if indent == 0 {
                if k == "kind" {
                    if k8s_kind_is_secret(val) {
                        return true;
                    }
                    let clean = yaml_unquote(strip_yaml_comment(val).trim());
                    if clean.ends_with("List") {
                        is_list = true;
                    }
                } else if matches!(k, "stringData" | "encryptedData") {
                    return true;
                }
            } else if (k == "kind" && k8s_kind_is_secret(val))
                || (is_list && matches!(k, "stringData" | "encryptedData"))
            {
                return true;
            }
        }
    }
    false
}

/// Fail-closed allowlist for a Kubernetes Secret / ExternalSecret / SealedSecret
/// document: marks every line in `start..=end` as unsafe (`true`) EXCEPT safe
/// `apiVersion`, `kind`, `type`, `metadata:` header and `metadata.{name,namespace,generateName}`
/// lines (and `refreshInterval` on ExternalSecret).
fn mark_k8s_secret_doc_unsafe(lines: &[&str], start: usize, end: usize, unsafe_mask: &mut [bool]) {
    for slot in &mut unsafe_mask[start - 1..end] {
        *slot = true;
    }
    // Flow-style root YAML Secret docs keep EVERY line masked.
    if yaml_doc_is_flow_root(lines, start, end) {
        return;
    }
    let mut in_metadata = false;
    let mut meta_child_indent: Option<usize> = None;
    let mut in_spec = false;
    let mut block_parent: Option<isize> = None;

    for line_no in start..=end {
        let raw = lines[line_no - 1];
        let line = if line_no == 1 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let line = yaml_strip_doc_prefix(line);
        let trimmed = line.trim();
        let indent = yaml_indent(line);
        if let Some(parent) = block_parent {
            if !trimmed.is_empty() && (indent as isize) <= parent {
                block_parent = None;
            } else {
                continue;
            }
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if justless_core::redact::finds_secret(raw) {
            continue;
        }
        let Some((k, val)) = yaml_key_val(trimmed) else {
            continue;
        };
        if yaml_is_block_indicator(val) {
            block_parent = Some(indent as isize);
            continue;
        }
        if indent == 0 {
            in_metadata = false;
            meta_child_indent = None;
            in_spec = false;
            match k {
                "apiVersion" | "kind" | "type" => {
                    if is_safe_k8s_scalar(val).is_some() {
                        unsafe_mask[line_no - 1] = false;
                    }
                }
                "metadata" => {
                    if strip_yaml_comment(val).trim().is_empty() {
                        in_metadata = true;
                        unsafe_mask[line_no - 1] = false;
                    }
                }
                "spec" => {
                    if strip_yaml_comment(val).trim().is_empty() {
                        in_spec = true;
                    }
                }
                _ => {}
            }
        } else if in_metadata {
            let child_ind = *meta_child_indent.get_or_insert(indent);
            if indent == child_ind
                && matches!(k, "name" | "namespace" | "generateName")
                && is_safe_k8s_scalar(val).is_some()
            {
                unsafe_mask[line_no - 1] = false;
            }
        } else if in_spec && k == "refreshInterval" && is_safe_k8s_scalar(val).is_some() {
            unsafe_mask[line_no - 1] = false;
        }
    }
}

/// Scans a JSON string token starting at `bytes[start] == b'"'`, returning
/// `(end_exclusive_after_closing_quote)` or `None` if unterminated.
fn scan_json_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Detects Kubernetes Secret / ExternalSecret / SealedSecret / SecretList
/// JSON manifests regardless of formatting (single-line compact, >300B
/// minified, multi-line pretty-printed, or inside a `List` `items` array).
fn is_k8s_json_secret_text(text: &str) -> bool {
    if !text.contains("apiVersion") {
        return false;
    }
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut has_api_version = false;
    let mut secret_kind = false;
    let mut has_secret_data_key = false;

    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let Some(str_end) = scan_json_string(bytes, i) else {
            break;
        };
        let raw_key = &body[i + 1..str_end - 1];
        let mut j = str_end;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if bytes.get(j) == Some(&b':') {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            match raw_key {
                "apiVersion" => {
                    if bytes.get(j) == Some(&b'"') {
                        has_api_version = true;
                    }
                }
                "kind" => {
                    if bytes.get(j) == Some(&b'"')
                        && let Some(val_end) = scan_json_string(bytes, j)
                    {
                        let val = &body[j..val_end];
                        if k8s_kind_is_secret(val) {
                            secret_kind = true;
                        }
                        i = val_end;
                        continue;
                    }
                }
                "stringData" | "encryptedData" => {
                    has_secret_data_key = true;
                }
                _ => {}
            }
        }
        i = str_end;
    }
    has_api_version && (secret_kind || has_secret_data_key)
}

fn is_k8s_json_secret(lines: &[&str]) -> bool {
    if !lines.iter().any(|l| l.contains("apiVersion")) {
        return false;
    }
    let joined = lines.join("\n");
    is_k8s_json_secret_text(&joined)
}

/// Strictly parses a single-line JSON `"key": "scalar"` entry with optional
/// trailing `,` and NO braces, brackets, escapes, or trailing members.
fn single_json_safe_kv_line(trimmed: &str) -> Option<(&str, &str)> {
    let bytes = trimmed.as_bytes();
    let key_end = scan_json_string(bytes, 0)?;
    let key = &trimmed[1..key_end - 1];
    let mut i = key_end;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let val_end = scan_json_string(bytes, i)?;
    let raw_val = &trimmed[i..val_end];
    if raw_val.contains('\\') {
        return None;
    }
    i = val_end;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) == Some(&b',') {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    if i != bytes.len() {
        return None;
    }
    is_safe_k8s_scalar(raw_val).map(|clean| (key, clean))
}

#[derive(Debug)]
enum JsonFrame {
    Obj {
        expecting_key: bool,
        last_key: Option<String>,
    },
    Arr,
}

fn advance_json_frames(line: &str, frames: &mut Vec<JsonFrame>) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let Some(end) = scan_json_string(bytes, i) else {
                    break;
                };
                if let Some(JsonFrame::Obj {
                    expecting_key,
                    last_key,
                }) = frames.last_mut()
                    && *expecting_key
                {
                    *last_key = Some(line[i + 1..end - 1].to_owned());
                    *expecting_key = false;
                }
                i = end;
            }
            b'{' => {
                frames.push(JsonFrame::Obj {
                    expecting_key: true,
                    last_key: None,
                });
                i += 1;
            }
            b'[' => {
                frames.push(JsonFrame::Arr);
                i += 1;
            }
            b'}' | b']' => {
                frames.pop();
                i += 1;
            }
            b',' => {
                if let Some(JsonFrame::Obj {
                    expecting_key,
                    last_key,
                }) = frames.last_mut()
                {
                    *expecting_key = true;
                    *last_key = None;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
}

/// Returns a per-line mask (`true` = unsafe secret value line) for Kubernetes
/// `Secret` / `ExternalSecret` / `SealedSecret` manifests so snippet rendering
/// in `lookup` NEVER quotes `data:` / `stringData:` / `encryptedData:` values.
pub fn k8s_secret_value_lines(file: &str, lines: &[&str]) -> Vec<bool> {
    if lines.is_empty() {
        return Vec::new();
    }
    if is_secret_file(file) {
        return vec![true; lines.len()];
    }
    if is_yaml_file(file) {
        let docs = split_yaml_docs(lines);
        let mut mask = Vec::new();
        for (start, end) in docs {
            if is_k8s_secret_yaml_doc(lines, start, end) {
                if mask.is_empty() {
                    mask = vec![false; lines.len()];
                }
                mark_k8s_secret_doc_unsafe(lines, start, end, &mut mask);
            }
        }
        return mask;
    }
    if extension(file) == "json" && is_k8s_json_secret(lines) {
        let mut mask = vec![true; lines.len()];
        let mut frames: Vec<JsonFrame> = Vec::new();
        for (idx, &raw) in lines.iter().enumerate() {
            let trimmed = raw.trim_start_matches('\u{feff}').trim();
            let at_root_obj = frames.len() == 1 && matches!(frames[0], JsonFrame::Obj { .. });
            let in_root_metadata = frames.len() == 2
                && matches!(
                    &frames[0],
                    JsonFrame::Obj {
                        last_key: Some(k),
                        ..
                    } if k == "metadata"
                )
                && matches!(frames[1], JsonFrame::Obj { .. });
            if !justless_core::redact::finds_secret(raw)
                && let Some((k, _)) = single_json_safe_kv_line(trimmed)
                && ((at_root_obj && matches!(k, "apiVersion" | "kind" | "type"))
                    || (in_root_metadata && matches!(k, "name" | "namespace" | "generateName")))
            {
                mask[idx] = false;
            }
            advance_json_frames(trimmed, &mut frames);
        }
        return mask;
    }
    Vec::new()
}

struct K8sDocMeta {
    raw_kind: String,
    section_kind: &'static str,
    kind_line: usize,
    namespace: Option<String>,
    name: Option<String>,
    is_secret: bool,
    secret_type: Option<String>,
    secret_keys: BTreeSet<String>,
    containers: Vec<String>,
    images: Vec<String>,
    ports: Vec<String>,
    hosts: Vec<String>,
    paths: Vec<String>,
    service_type: Option<String>,
    ingress_class: Option<String>,
    scale_target: Option<String>,
    schedule: Option<String>,
    cm_keys: BTreeSet<String>,
}

fn push_unique_vec(out: &mut Vec<String>, val: &str, max: usize) {
    if out.len() < max && !val.is_empty() && !out.iter().any(|seen| seen == val) {
        out.push(val.to_owned());
    }
}

fn parse_k8s_yaml_doc(lines: &[&str], start: usize, end: usize) -> Option<K8sDocMeta> {
    let mut has_api_version = false;
    let mut raw_kind: Option<String> = None;
    let mut kind_line = start;
    let mut is_secret = is_k8s_secret_yaml_doc(lines, start, end);
    let mut namespace: Option<String> = None;
    let mut name: Option<String> = None;
    let mut secret_type: Option<String> = None;
    let mut secret_keys = BTreeSet::new();
    let mut cm_keys = BTreeSet::new();
    let mut containers = Vec::new();
    let mut images = Vec::new();
    let mut ports = Vec::new();
    let mut hosts = Vec::new();
    let mut paths = Vec::new();
    let mut service_type: Option<String> = None;
    let mut ingress_class: Option<String> = None;
    let mut scale_target: Option<String> = None;
    let mut schedule: Option<String> = None;

    if yaml_doc_is_flow_root(lines, start, end) {
        if !is_secret {
            return None;
        }
        let joined = yaml_join_flow_doc(lines, start, end);
        for (k, v) in yaml_flow_mapping_entries(joined.trim_start()) {
            match k.as_str() {
                "apiVersion" => has_api_version = true,
                "kind" => {
                    let clean = yaml_unquote(strip_yaml_comment(&v).trim());
                    if !clean.is_empty()
                        && !clean.contains('\\')
                        && !clean.starts_with(['{', '[', '*'])
                    {
                        raw_kind = Some(clean.to_owned());
                    }
                }
                "type" => {
                    if let Some(s) = is_safe_k8s_scalar(&v) {
                        secret_type = Some(s.to_owned());
                    }
                }
                "metadata" if v.trim_start().starts_with('{') => {
                    for (mk, mv) in yaml_flow_mapping_entries(v.trim_start()) {
                        if let Some(s) = is_safe_k8s_scalar(&mv) {
                            match mk.as_str() {
                                "name" | "generateName" if name.is_none() => {
                                    name = Some(s.to_owned())
                                }
                                "namespace" if namespace.is_none() => {
                                    namespace = Some(s.to_owned())
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "data" | "stringData" | "binaryData" | "encryptedData"
                    if v.trim_start().starts_with('{') =>
                {
                    yaml_flow_mapping_keys(&v, &mut secret_keys);
                }
                _ => {}
            }
        }
        let _ = has_api_version;
        let raw_kind = raw_kind.unwrap_or_else(|| "Secret".to_owned());
        let section_kind = k8s_section_kind(&raw_kind);
        return Some(K8sDocMeta {
            raw_kind,
            section_kind,
            kind_line,
            namespace,
            name,
            is_secret: true,
            secret_type,
            secret_keys,
            containers,
            images,
            ports,
            hosts,
            paths,
            service_type,
            ingress_class,
            scale_target,
            schedule,
            cm_keys,
        });
    }

    let mut top_section: Option<&str> = None;
    let mut meta_child_indent: Option<usize> = None;
    let mut data_map_indent: Option<usize> = None;
    let mut data_child_indent: Option<usize> = None;
    let mut containers_indent: Option<usize> = None;
    let mut container_item_indent: Option<usize> = None;
    let mut container_prop_indent: Option<usize> = None;
    let mut scale_target_indent: Option<usize> = None;
    let mut path_block_indent: Option<usize> = None;
    let mut block_parent: Option<isize> = None;

    for line_no in start..=end {
        let raw = lines[line_no - 1];
        let line = if line_no == 1 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let line = yaml_strip_doc_prefix(line);
        let trimmed = line.trim();
        let indent = yaml_indent(line);

        if let Some(parent) = block_parent {
            if !trimmed.is_empty() && (indent as isize) <= parent {
                block_parent = None;
            } else {
                continue;
            }
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if let Some(di) = data_map_indent
            && indent <= di
        {
            data_map_indent = None;
            data_child_indent = None;
        }
        if let Some(ci) = containers_indent
            && indent <= ci
        {
            containers_indent = None;
            container_item_indent = None;
            container_prop_indent = None;
        }
        if let Some(si) = scale_target_indent
            && indent <= si
        {
            scale_target_indent = None;
        }
        if let Some(pi) = path_block_indent
            && indent <= pi
        {
            path_block_indent = None;
        }

        let is_dash = trimmed == "-" || trimmed.starts_with("- ");
        let kv_str = trimmed.strip_prefix("- ").map_or(trimmed, str::trim_start);
        let Some((k, val)) = yaml_key_val(kv_str) else {
            continue;
        };
        if yaml_is_block_indicator(val) {
            block_parent = Some(indent as isize);
        }

        if indent == 0 {
            top_section = Some(k);
            meta_child_indent = None;
            match k {
                "apiVersion" => {
                    if !yaml_unquote(strip_yaml_comment(val).trim()).is_empty() {
                        has_api_version = true;
                    }
                }
                "kind" => {
                    kind_line = line_no;
                    if k8s_kind_is_secret(val) {
                        is_secret = true;
                    }
                    let clean = yaml_unquote(strip_yaml_comment(val).trim());
                    if !clean.is_empty()
                        && !clean.contains('\\')
                        && !clean.starts_with(['{', '[', '*'])
                    {
                        raw_kind = Some(clean.to_owned());
                    }
                }
                "type" => {
                    if let Some(v) = is_safe_k8s_scalar(val) {
                        secret_type = Some(v.to_owned());
                    }
                }
                "data" | "stringData" | "binaryData" | "encryptedData" => {
                    let target_set = if is_secret
                        || matches!(k, "stringData" | "encryptedData")
                        || raw_kind
                            .as_deref()
                            .is_some_and(|rk| rk.to_ascii_lowercase().ends_with("secret"))
                    {
                        &mut secret_keys
                    } else {
                        &mut cm_keys
                    };
                    if strip_yaml_comment(val).trim().starts_with('{') {
                        yaml_flow_mapping_keys(val, target_set);
                    } else if strip_yaml_comment(val).trim().is_empty() {
                        data_map_indent = Some(0);
                        data_child_indent = None;
                    }
                }
                _ => {}
            }
            continue;
        }

        // Metadata section: extract ONLY safe `name`, `generateName`, `namespace`.
        if top_section == Some("metadata") {
            let child_ind = *meta_child_indent.get_or_insert(indent);
            if indent == child_ind
                && let Some(v) = is_safe_k8s_scalar(val)
            {
                match k {
                    "name" if name.is_none() => name = Some(v.to_owned()),
                    "generateName" if name.is_none() => name = Some(v.to_owned()),
                    "namespace" if namespace.is_none() => namespace = Some(v.to_owned()),
                    _ => {}
                }
            }
            continue;
        }

        // Inside `data:` / `stringData:` / `binaryData:` / `encryptedData:` mapping:
        // collect ONLY key names, NEVER values!
        if data_map_indent.is_some() {
            let target_ind = *data_child_indent.get_or_insert(indent);
            if indent == target_ind && !is_dash && is_safe_k8s_key_name(k) {
                if is_secret
                    || raw_kind
                        .as_deref()
                        .is_some_and(|rk| rk.to_ascii_lowercase().ends_with("secret"))
                {
                    secret_keys.insert(k.to_owned());
                } else {
                    cm_keys.insert(k.to_owned());
                }
            }
            continue;
        }

        // Secret-bearing resources (`Secret`, `ExternalSecret`, `SealedSecret`):
        // extract ONLY key names (`secretKey`, `encryptedData` keys, `template.data` keys), NEVER values!
        if is_secret {
            match k {
                "secretKey" => {
                    if let Some(v) = is_safe_k8s_scalar(val)
                        && is_safe_k8s_key_name(v)
                    {
                        secret_keys.insert(v.to_owned());
                    }
                }
                "encryptedData" | "stringData" => {
                    if strip_yaml_comment(val).trim().starts_with('{') {
                        yaml_flow_mapping_keys(val, &mut secret_keys);
                    } else if strip_yaml_comment(val).trim().is_empty() {
                        data_map_indent = Some(indent);
                        data_child_indent = None;
                    }
                }
                "data" if indent >= 4 => {
                    if strip_yaml_comment(val).trim().starts_with('{') {
                        yaml_flow_mapping_keys(val, &mut secret_keys);
                    } else if strip_yaml_comment(val).trim().is_empty() {
                        data_map_indent = Some(indent);
                        data_child_indent = None;
                    }
                }
                _ => {}
            }
            continue;
        }

        // Non-secret K8s resource metadata (containers, ports, images, ingress paths/hosts, HPA, CronJob).
        match k {
            "containers" | "initContainers" if strip_yaml_comment(val).trim().is_empty() => {
                containers_indent = Some(indent);
                container_item_indent = None;
                container_prop_indent = None;
            }
            "scaleTargetRef" => {
                scale_target_indent = Some(indent);
            }
            "path" => {
                if let Some(v) = is_safe_k8s_scalar(val) {
                    push_unique_vec(&mut paths, v, 8);
                } else if strip_yaml_comment(val).trim().is_empty() {
                    path_block_indent = Some(indent);
                }
            }
            "value" if path_block_indent.is_some() => {
                if let Some(v) = is_safe_k8s_scalar(val)
                    && v.starts_with('/')
                {
                    push_unique_vec(&mut paths, v, 8);
                }
            }
            "host" | "hostname" => {
                if let Some(v) = is_safe_k8s_scalar(val) {
                    push_unique_vec(&mut hosts, v, 4);
                }
            }
            "ingressClassName" if ingress_class.is_none() => {
                if let Some(v) = is_safe_k8s_scalar(val) {
                    ingress_class = Some(v.to_owned());
                }
            }
            "image" => {
                if let Some(v) = is_safe_k8s_scalar(val) {
                    push_unique_vec(&mut images, v, 4);
                }
            }
            "containerPort" | "port" | "targetPort" | "nodePort" => {
                if let Some(v) = is_safe_k8s_scalar(val) {
                    push_unique_vec(&mut ports, v, 8);
                }
            }
            "schedule" if schedule.is_none() => {
                if let Some(v) = is_safe_k8s_scalar(val) {
                    schedule = Some(v.to_owned());
                }
            }
            "type" if top_section == Some("spec") && service_type.is_none() => {
                if let Some(v) = is_safe_k8s_scalar(val) {
                    service_type = Some(v.to_owned());
                }
            }
            "name" => {
                if scale_target_indent.is_some() && scale_target.is_none() {
                    if let Some(v) = is_safe_k8s_scalar(val) {
                        scale_target = Some(v.to_owned());
                    }
                } else if containers_indent.is_some() {
                    if is_dash {
                        let target_item = *container_item_indent.get_or_insert(indent);
                        if indent == target_item {
                            container_prop_indent = None;
                            if let Some(v) = is_safe_k8s_scalar(val) {
                                push_unique_vec(&mut containers, v, 6);
                            }
                        }
                    } else if let Some(target_item) = container_item_indent
                        && indent > target_item
                    {
                        let target_prop = *container_prop_indent.get_or_insert(indent);
                        if indent == target_prop
                            && let Some(v) = is_safe_k8s_scalar(val)
                        {
                            push_unique_vec(&mut containers, v, 6);
                        }
                    }
                }
            }
            _ => {
                if containers_indent.is_some() && is_dash {
                    let target_item = *container_item_indent.get_or_insert(indent);
                    if indent == target_item {
                        container_prop_indent = None;
                    }
                } else if containers_indent.is_some()
                    && let Some(target_item) = container_item_indent
                    && indent > target_item
                {
                    container_prop_indent.get_or_insert(indent);
                }
            }
        }
    }

    if !has_api_version && !is_secret {
        return None;
    }
    let raw_kind = raw_kind.or_else(|| is_secret.then(|| "Secret".to_owned()))?;
    let section_kind = k8s_section_kind(&raw_kind);
    if matches!(section_kind, "secret" | "externalsecret" | "sealedsecret") {
        is_secret = true;
    }
    Some(K8sDocMeta {
        raw_kind,
        section_kind,
        kind_line,
        namespace,
        name,
        is_secret,
        secret_type,
        secret_keys,
        containers,
        images,
        ports,
        hosts,
        paths,
        service_type,
        ingress_class,
        scale_target,
        schedule,
        cm_keys,
    })
}

fn k8s_yaml_chunks<'a>(file: &str, text: &'a str, lines: &[&'a str]) -> Option<Vec<Chunk<'a>>> {
    let docs = split_yaml_docs(lines);
    if docs.is_empty() {
        return None;
    }
    let parsed: Vec<(usize, usize, Option<K8sDocMeta>)> = docs
        .into_iter()
        .map(|(s, e)| (s, e, parse_k8s_yaml_doc(lines, s, e)))
        .collect();
    if !parsed.iter().any(|(_, _, meta)| meta.is_some()) {
        return None;
    }

    // Cross-reference Wave 34's `config_outline::sections` for K8s section kinds
    // when available so lookup kinds match `read --outline` in lockstep.
    let line_starts = compute_line_starts(text);
    let outline_kinds: HashMap<usize, &'static str> =
        config_outline::sections(file, text, &line_starts)
            .into_iter()
            .filter(|sec| !matches!(sec.kind, "section" | "key" | "document" | "text"))
            .map(|sec| (line_number(&line_starts, sec.bytes.start), sec.kind))
            .collect();

    let masked = sensitive_lines(file, lines);
    let mut chunks = Vec::with_capacity(parsed.len());
    for (doc_start, doc_end, meta) in parsed {
        let Some(meta) = meta else {
            // Non-K8s companion document inside a multi-doc file.
            let mut chunk =
                Chunk::new(doc_start, doc_end, file_name(file), "document", Class::Text);
            chunk.add(NAME, file_name(file).to_owned());
            for line_no in doc_start..=doc_end {
                let line = lines[line_no - 1];
                if masked.get(line_no - 1) != Some(&true) {
                    chunk.add(BODY, line);
                }
            }
            chunks.push(chunk);
            continue;
        };

        let kind = outline_kinds
            .get(&doc_start)
            .copied()
            .unwrap_or(meta.section_kind);
        let display_name = if kind == "resource" {
            match (&meta.namespace, &meta.name) {
                (Some(ns), Some(n)) => format!("{}/{ns}/{n}", meta.raw_kind),
                (None, Some(n)) => format!("{}/{n}", meta.raw_kind),
                (Some(ns), None) => format!("{}/{ns}", meta.raw_kind),
                (None, None) => meta.raw_kind.clone(),
            }
        } else {
            match (&meta.namespace, &meta.name) {
                (Some(ns), Some(n)) => format!("{ns}/{n}"),
                (None, Some(n)) => n.clone(),
                (Some(ns), None) => ns.clone(),
                (None, None) => meta.raw_kind.clone(),
            }
        };

        let mut chunk = Chunk::new(doc_start, doc_end, &display_name, kind, Class::Text);
        chunk.declaration = meta.kind_line.clamp(doc_start, doc_end);

        let mut name_terms = String::new();
        push_term_token(&mut name_terms, &meta.raw_kind);
        if kind != meta.raw_kind.to_ascii_lowercase() {
            push_term_token(&mut name_terms, kind);
        }
        push_term_token(&mut name_terms, &display_name);
        if let Some(n) = &meta.name {
            push_term_token(&mut name_terms, n);
        }
        if let Some(ns) = &meta.namespace {
            push_term_token(&mut name_terms, ns);
        }

        let mut doc_terms = format!("k8s kubernetes {kind}");

        if meta.is_secret {
            // CRITICAL SECURITY CONTRACT: index ONLY key names and safe metadata,
            // NEVER `data:` / `stringData:` / `binaryData:` / `encryptedData:` values!
            for k in &meta.secret_keys {
                push_term_token(&mut name_terms, k);
            }
            if let Some(t) = &meta.secret_type {
                push_term_token(&mut doc_terms, t);
            }
            chunk.add(NAME, name_terms);
            chunk.add(DOC, doc_terms);

            let mut unsafe_mask = vec![false; lines.len()];
            mark_k8s_secret_doc_unsafe(lines, doc_start, doc_end, &mut unsafe_mask);
            for line_no in doc_start..=doc_end {
                if !unsafe_mask[line_no - 1] && masked.get(line_no - 1) != Some(&true) {
                    chunk.add(SIG, lines[line_no - 1]);
                }
            }
            chunks.push(chunk);
            continue;
        }

        for c in &meta.containers {
            push_term_token(&mut name_terms, c);
        }
        for p in &meta.ports {
            push_term_token(&mut name_terms, p);
        }
        for h in &meta.hosts {
            push_term_token(&mut name_terms, h);
        }
        for p in &meta.paths {
            push_term_token(&mut name_terms, p);
        }
        if let Some(target) = &meta.scale_target {
            push_term_token(&mut name_terms, target);
        }
        for k in &meta.cm_keys {
            push_term_token(&mut name_terms, k);
        }
        for img in &meta.images {
            push_term_token(&mut doc_terms, img);
        }
        if let Some(st) = &meta.service_type {
            push_term_token(&mut doc_terms, st);
        }
        if let Some(cls) = &meta.ingress_class {
            push_term_token(&mut doc_terms, cls);
        }
        if let Some(sched) = &meta.schedule {
            push_term_token(&mut doc_terms, sched);
        }

        chunk.add(NAME, name_terms);
        chunk.add(DOC, doc_terms);

        for line_no in doc_start..=doc_end {
            let line = lines[line_no - 1];
            if masked.get(line_no - 1) == Some(&true) {
                continue;
            }
            if let Some(k) = key(line) {
                chunk.add(SIG, k);
            }
            chunk.add(BODY, line);
        }
        chunks.push(chunk);
    }

    (!chunks.is_empty()).then_some(chunks)
}

fn collect_k8s_json_obj_meta(
    obj: &serde_json::Map<String, serde_json::Value>,
    raw_kind: &mut String,
    name: &mut Option<String>,
    namespace: &mut Option<String>,
    secret_type: &mut Option<String>,
    keys: &mut BTreeSet<String>,
) {
    if let Some(k) = obj.get("kind").and_then(|v| v.as_str())
        && !k.is_empty()
        && !k.contains('\\')
        && !justless_core::redact::finds_secret(k)
    {
        *raw_kind = k.to_owned();
    }
    if secret_type.is_none()
        && let Some(t) = obj.get("type").and_then(|v| v.as_str())
        && let Some(s) = is_safe_k8s_scalar(t)
    {
        *secret_type = Some(s.to_owned());
    }
    if let Some(meta) = obj.get("metadata").and_then(|v| v.as_object()) {
        for field in ["name", "generateName"] {
            if name.is_none()
                && let Some(n) = meta.get(field).and_then(|v| v.as_str())
                && let Some(s) = is_safe_k8s_scalar(n)
            {
                *name = Some(s.to_owned());
            }
        }
        if namespace.is_none()
            && let Some(ns) = meta.get("namespace").and_then(|v| v.as_str())
            && let Some(s) = is_safe_k8s_scalar(ns)
        {
            *namespace = Some(s.to_owned());
        }
    }
    for data_field in ["data", "stringData", "binaryData", "encryptedData"] {
        if let Some(map) = obj.get(data_field).and_then(|v| v.as_object()) {
            for k in map.keys() {
                if is_safe_k8s_key_name(k) {
                    keys.insert(k.clone());
                }
            }
        }
    }
    if let Some(spec) = obj.get("spec").and_then(|v| v.as_object()) {
        for data_field in ["encryptedData", "data"] {
            if let Some(map) = spec.get(data_field).and_then(|v| v.as_object()) {
                for k in map.keys() {
                    if is_safe_k8s_key_name(k) {
                        keys.insert(k.clone());
                    }
                }
            } else if let Some(arr) = spec.get(data_field).and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(sk) = item.get("secretKey").and_then(|v| v.as_str())
                        && is_safe_k8s_key_name(sk)
                    {
                        keys.insert(sk.to_owned());
                    }
                }
            }
        }
        if let Some(tpl_data) = spec
            .get("target")
            .and_then(|t| t.get("template"))
            .and_then(|t| t.get("data"))
            .and_then(|d| d.as_object())
        {
            for k in tpl_data.keys() {
                if is_safe_k8s_key_name(k) {
                    keys.insert(k.clone());
                }
            }
        }
    }
    if let Some(items) = obj.get("items").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(item_obj) = item.as_object() {
                let mut item_kind = String::from("Secret");
                collect_k8s_json_obj_meta(
                    item_obj,
                    &mut item_kind,
                    name,
                    namespace,
                    secret_type,
                    keys,
                );
            }
        }
    }
}

/// Safe metadata-only chunking for Kubernetes JSON Secret manifests (both
/// single-line compact/minified and pretty-printed).
fn k8s_json_secret_chunks<'a>(text: &str, lines: &[&'a str]) -> Option<Vec<Chunk<'a>>> {
    if !is_k8s_json_secret_text(text) {
        return None;
    }
    let mut raw_kind = String::from("Secret");
    let mut name: Option<String> = None;
    let mut namespace: Option<String> = None;
    let mut secret_type: Option<String> = None;
    let mut keys = BTreeSet::new();

    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(body) {
        collect_k8s_json_obj_meta(
            &map,
            &mut raw_kind,
            &mut name,
            &mut namespace,
            &mut secret_type,
            &mut keys,
        );
    }

    let kind = k8s_section_kind(&raw_kind);
    let display_name = match (&namespace, &name) {
        (Some(ns), Some(n)) => format!("{ns}/{n}"),
        (None, Some(n)) => n.clone(),
        _ => raw_kind.clone(),
    };
    let mut chunk = Chunk::new(1, lines.len(), &display_name, kind, Class::Text);
    let mut name_terms = format!("{raw_kind} {kind} {display_name}");
    if let Some(n) = &name {
        push_term_token(&mut name_terms, n);
    }
    if let Some(ns) = &namespace {
        push_term_token(&mut name_terms, ns);
    }
    for k in &keys {
        push_term_token(&mut name_terms, k);
    }
    let mut doc_terms = format!("k8s kubernetes {kind}");
    if let Some(t) = &secret_type {
        push_term_token(&mut doc_terms, t);
    }
    chunk.add(NAME, name_terms);
    chunk.add(DOC, doc_terms);
    Some(vec![chunk])
}

/// Structural chunks for Wave 34 `package.json` and Docker Compose files via
/// `config_outline::sections`, preserving nested line ownership and secret safety.
fn structured_sections_chunks<'a>(
    file: &str,
    text: &'a str,
    lines: &[&'a str],
    sections: Vec<config_outline::Section>,
    is_pkg: bool,
) -> Option<Vec<Chunk<'a>>> {
    if sections.is_empty() || sections.len() > MAX_CHUNKS {
        return None;
    }
    let line_starts = compute_line_starts(text);
    let masked = sensitive_lines(file, lines);

    struct Entry {
        start: usize,
        end: usize,
        declaration: usize,
        display: String,
        kind: &'static str,
        name_terms: String,
        doc_terms: String,
        hide_body: bool,
    }

    let mut entries = Vec::with_capacity(sections.len());
    for sec in sections {
        let start = line_number(&line_starts, sec.bytes.start).clamp(1, lines.len());
        let end_byte = sec.bytes.end.saturating_sub(1).max(sec.bytes.start);
        let end = line_number(&line_starts, end_byte).clamp(start, lines.len());
        let declaration = line_number(&line_starts, sec.signature_start).clamp(start, end);
        let base = section_base_name(&sec.name);

        let (display, name_terms, doc_terms, hide_body) = if is_pkg {
            let sensitive_single =
                start == end && sec.header_end == sec.signature_start && sec.kind == "key";
            match sec.kind {
                "script" => {
                    let qualified = format!("scripts.{}", sec.name);
                    let terms = format!("{qualified} {}", sec.name);
                    (
                        qualified,
                        terms,
                        "package.json npm script".to_owned(),
                        sec.header_end == sec.signature_start && start == end,
                    )
                }
                "export" => {
                    let display = if base == "exports" {
                        "exports".to_owned()
                    } else {
                        format!("exports {base}")
                    };
                    let terms = format!("exports {base} {}", sec.name);
                    (
                        display,
                        terms,
                        "package.json export subpath".to_owned(),
                        false,
                    )
                }
                "deps" => (
                    base.to_owned(),
                    sec.name.clone(),
                    "package.json dependencies".to_owned(),
                    false,
                ),
                _ if base == "workspaces" => (
                    "workspaces".to_owned(),
                    sec.name.clone(),
                    "package.json workspaces monorepo".to_owned(),
                    false,
                ),
                _ => (
                    base.to_owned(),
                    sec.name.clone(),
                    "package.json".to_owned(),
                    sensitive_single,
                ),
            }
        } else {
            // Docker Compose
            let hide = base == "secrets"
                || (start == end && sec.header_end == sec.signature_start && sec.kind == "key");
            match sec.kind {
                "service" => {
                    let short = base.strip_prefix("service.").unwrap_or(base);
                    let terms = format!("{base} {short} {}", sec.name);
                    (
                        base.to_owned(),
                        terms,
                        "docker compose service".to_owned(),
                        false,
                    )
                }
                _ => (
                    base.to_owned(),
                    sec.name.clone(),
                    if base == "secrets" {
                        "docker compose secrets".to_owned()
                    } else {
                        "docker compose".to_owned()
                    },
                    hide,
                ),
            }
        };

        entries.push(Entry {
            start,
            end,
            declaration,
            display,
            kind: sec.kind,
            name_terms,
            doc_terms,
            hide_body,
        });
    }

    entries.sort_by_key(|e| (e.start, std::cmp::Reverse(e.end)));
    let ranges: Vec<(usize, usize)> = entries.iter().map(|e| (e.start, e.end)).collect();

    let mut chunks = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let mut chunk = Chunk::new(
            entry.start,
            entry.end,
            &entry.display,
            entry.kind,
            Class::Text,
        );
        chunk.declaration = entry.declaration;
        chunk.add(NAME, entry.name_terms.clone());
        chunk.add(DOC, entry.doc_terms.clone());
        if !entry.hide_body {
            let own = own_lines(entry.start, entry.end, &nested(&ranges, idx));
            for number in own {
                let line = lines[number - 1];
                if masked.get(number - 1) == Some(&true) {
                    continue;
                }
                if number == entry.declaration {
                    chunk.add(SIG, line);
                } else {
                    if let Some(k) = key(line) {
                        chunk.add(SIG, k);
                    }
                    chunk.add(BODY, line);
                }
            }
        }
        chunks.push(chunk);
    }

    let _ = file;
    (!chunks.is_empty()).then_some(chunks)
}

/// Structural chunking for Wave 34 config formats (`Class::Text`):
/// Kubernetes manifests (YAML + JSON secret guard), `package.json`, and
/// Docker Compose (`docker-compose*.yml` / `compose*.yml`).
fn structured_config<'a>(file: &str, text: &'a str, lines: &[&'a str]) -> Option<Vec<Chunk<'a>>> {
    if is_yaml_file(file) {
        if let Some(k8s) = k8s_yaml_chunks(file, text, lines) {
            return Some(k8s);
        }
        let line_starts = compute_line_starts(text);
        let sections = config_outline::sections(file, text, &line_starts);
        if (is_docker_compose_file(file) || sections.iter().any(|s| s.kind == "service"))
            && sections.iter().any(|s| s.kind == "service")
        {
            return structured_sections_chunks(file, text, lines, sections, false);
        }
        return None;
    }
    if extension(file) == "json" {
        if let Some(k8s_secret) = k8s_json_secret_chunks(text, lines) {
            return Some(k8s_secret);
        }
        if is_package_json_file(file) {
            let line_starts = compute_line_starts(text);
            let sections = config_outline::sections(file, text, &line_starts);
            return structured_sections_chunks(file, text, lines, sections, true);
        }
    }
    None
}

/// The name of a `[section]` header line, such as TOML or INI tables.
fn section(line: &str) -> Option<&str> {
    let inner = line.trim().strip_prefix('[')?.strip_suffix(']')?;
    (!inner.is_empty() && !inner.contains(']')).then(|| inner.trim())
}

/// The key of a `key = value` or `"key": value` line.
fn key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let line = line.strip_prefix('"').unwrap_or(line);
    let length = line
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        .count();
    if length == 0 {
        return None;
    }
    let rest = &line[length..];
    let rest = rest.strip_prefix('"').unwrap_or(rest).trim_start();
    rest.starts_with([':', '=']).then(|| &line[..length])
}

/// Configuration and other text: split at `[section]` headers, then into windows.
fn plain<'a>(file: &str, lines: &[&'a str], class: Class) -> Vec<Chunk<'a>> {
    let name = file_name(file);
    let masked = sensitive_lines(file, lines);
    let mut segments = Vec::<(usize, usize, &str)>::new();
    let mut current = (1, name);
    for (index, line) in lines.iter().enumerate() {
        let number = index + 1;
        if let Some(title) = section(line) {
            let safe_title = if justless_core::redact::finds_secret(title) {
                name
            } else {
                title
            };
            if number > current.0 {
                segments.push((current.0, number - 1, current.1));
            }
            current = (number, safe_title);
        }
    }
    segments.push((current.0, lines.len(), current.1));
    let mut chunks = Vec::new();
    for (start, end, title) in segments {
        let mut first = start;
        while first <= end {
            let last = (first + TEXT_WINDOW - 1).min(end);
            let window = &lines[first - 1..last];
            if window.iter().any(|line| !is_blank(line)) {
                let mut chunk = Chunk::new(first, last, title, "text", class);
                chunk.declaration = first
                    + window
                        .iter()
                        .position(|line| !is_blank(line))
                        .unwrap_or_default();
                chunk.add(NAME, format!("{title} {name}"));
                for (offset, line) in window.iter().enumerate() {
                    let line_idx = first - 1 + offset;
                    if masked.get(line_idx) == Some(&true) {
                        continue;
                    }
                    if let Some(key) = key(line) {
                        chunk.add(SIG, key);
                    }
                    chunk.add(BODY, *line);
                }
                chunks.push(chunk);
            }
            first = last + 1;
        }
    }
    chunks
}

/// Line numbers of a chunk whose text was indexed, given the ranges of the
/// other chunks in its file. Used to pick snippet lines without parsing again.
pub fn indexed_lines(
    class: Class,
    range: (usize, usize),
    others: impl Iterator<Item = (usize, usize)>,
) -> Vec<usize> {
    if class == Class::Data {
        return vec![range.0];
    }
    let mut inside = others
        .filter(|&(from, to)| range.0 <= from && to <= range.1 && (from, to) != range)
        .collect::<Vec<_>>();
    inside.sort_unstable();
    own_lines(range.0, range.1, &inside)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(chunks: &[Chunk]) -> Vec<String> {
        chunks
            .iter()
            .map(|chunk| {
                format!(
                    "{}-{} {} {}{}",
                    chunk.start,
                    chunk.end,
                    chunk.kind,
                    chunk.name,
                    if chunk.test { " test" } else { "" }
                )
            })
            .collect()
    }

    fn field(chunk: &Chunk, field: usize) -> Vec<String> {
        chunk.fields[field]
            .iter()
            .map(|text| text.trim().to_owned())
            .collect()
    }

    #[test]
    fn rust_children_are_excluded_from_their_parent() {
        let source = "\
//! Retry policy.
use std::time::Duration;

/// How long to wait.
#[derive(Debug)]
pub struct Policy {
    attempts: u32,
}

/// Shared behaviour.
pub trait Backoff {
    /// Delay before an attempt.
    fn delay(&self, attempt: u32) -> Duration;

    /// Whether to give up.
    fn give_up(&self) -> bool {
        false
    }
}
";
        let chunks = chunk("src/policy.rs", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            [
                "1-2 file policy",
                "4-8 struct Policy",
                "10-19 trait Backoff",
                "12-13 method Backoff::delay",
                "15-18 method Backoff::give_up"
            ]
        );
        let policy = &chunks[1];
        assert_eq!(field(policy, DOC), ["/// How long to wait."]);
        assert_eq!(field(policy, SIG), ["pub struct Policy {"]);
        assert_eq!(
            field(policy, BODY),
            ["#[derive(Debug)]", "attempts: u32,", "}"]
        );
        let backoff = &chunks[2];
        assert_eq!(field(backoff, DOC), ["/// Shared behaviour."]);
        assert_eq!(field(backoff, SIG), ["pub trait Backoff {"]);
        assert_eq!(field(backoff, BODY), ["", "}"]);
        assert_eq!(field(&chunks[3], DOC), ["/// Delay before an attempt."]);
        assert_eq!(field(&chunks[0], DOC), ["//! Retry policy."]);
        assert_eq!(
            indexed_lines(
                Class::Code,
                (10, 19),
                [(12, 13), (15, 18), (4, 8)].into_iter()
            ),
            [10, 11, 14, 19]
        );
    }

    #[test]
    fn python_decorators_and_docstrings() {
        let source = "\
import time


@retry(times=3)
def download(url, tries=3):
    \"\"\"Download a file,
    retrying on failure.\"\"\"
    return fetch(url)


def test_download():
    assert download('x')
";
        let chunks = chunk("scripts/fetch.py", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            ["4-8 function download", "11-12 function test_download test"]
        );
        let download = &chunks[0];
        assert_eq!(download.declaration, 5);
        assert_eq!(
            field(download, DOC),
            [
                "@retry(times=3)",
                "\"\"\"Download a file,",
                "retrying on failure.\"\"\""
            ]
        );
        assert_eq!(field(download, SIG), ["def download(url, tries=3):"]);
        assert_eq!(field(download, BODY), ["return fetch(url)"]);
    }

    #[test]
    fn markdown_sections_follow_source_headings() {
        let source = "\
Intro line one.
Intro line two.
# Operations
```sh
# not a heading
```
## Deploy
Ship it.
### Rollback
Undo it.
## Retries
Downloads are retried.
";
        let chunks = chunk("docs/operations.md", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            [
                "1-2 section operations.md",
                "3-6 section Operations",
                "7-8 section Deploy",
                "9-10 section Rollback",
                "11-12 section Retries"
            ]
        );
        assert_eq!(
            field(&chunks[3], DOC),
            ["Operations", "Deploy", "operations"]
        );
        assert_eq!(field(&chunks[4], DOC), ["Operations", "operations"]);
        assert_eq!(field(&chunks[1], BODY), ["```sh", "# not a heading", "```"]);
    }

    #[test]
    fn markdown_sections_start_at_setext_headings() {
        let source = "\
# Install

Run the installer.

Usage
=====

Call the tool.

<div>
# not a heading
</div>

Flags across
two lines
---------
Pass --help.
";
        let chunks = chunk("README.md", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            [
                "1-4 section Install",
                "5-13 section Usage",
                "14-17 section Flags across two lines"
            ]
        );
        assert_eq!(field(&chunks[1], BODY)[..2], ["", "Call the tool."]);
        assert_eq!(field(&chunks[2], DOC), ["Usage", "README"]);
        assert_eq!(field(&chunks[2], BODY), ["Pass --help."]);
    }

    #[test]
    fn configuration_sections_and_keys() {
        let source = "\
name = \"app\"

[server]
port = 8080

[retry]
max_attempts = 5
\"base_delay_ms\": 250
";
        let chunks = chunk("config/app.toml", source, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            ["1-2 text app.toml", "3-5 text server", "6-8 text retry"]
        );
        assert_eq!(field(&chunks[2], SIG), ["max_attempts", "base_delay_ms"]);
        assert_eq!(field(&chunks[0], SIG), ["name"]);
        let long = (1..=130)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let chunks = chunk("notes.txt", &long, &mut Parsers::default());
        assert_eq!(
            summary(&chunks),
            [
                "1-60 text notes.txt",
                "61-120 text notes.txt",
                "121-130 text notes.txt"
            ]
        );
    }

    #[test]
    fn data_files_index_only_their_first_line() {
        let lock = "{\n  \"retry\": 1\n}\n";
        let chunks = chunk("package-lock.json", lock, &mut Parsers::default());
        assert_eq!(summary(&chunks), ["1-3 data package-lock.json"]);
        assert!(chunks[0].fields[BODY].is_empty());
        assert_eq!(field(&chunks[0], SIG), ["{"]);
        let wide = format!("{}\n", "x".repeat(301));
        assert_eq!(classify("notes.txt", &wide, 1), Class::Data);
        assert_eq!(classify("notes.txt", &"x".repeat(300), 1), Class::Text);
        assert_eq!(classify("data/events.csv", "a,b\n", 1), Class::Data);
        assert_eq!(classify("web/app.min.js", "a\n", 1), Class::Data);
        assert_eq!(classify("go.sum", "a\n", 1), Class::Data);
        assert_eq!(classify("docs/guide.mdx", "a\n", 1), Class::Doc);
        assert_eq!(classify("web/client.ts", "a\n", 1), Class::Code);
        let many = (0..2_001)
            .map(|n| format!("[s{n}]\nk = 1\n"))
            .collect::<String>();
        let chunks = chunk("big.ini", &many, &mut Parsers::default());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].class, Class::Data);
    }

    #[test]
    fn test_paths_and_comments() {
        for path in [
            "tests/cli.rs",
            "src/__tests__/a.ts",
            "a/spec/b.rb",
            "web/a.test.ts",
            "web/a.spec.js",
            "pkg/a_test.go",
            "test_fetch.py",
            "py/test_fetch.py",
            "src/lookup_tests.rs",
        ] {
            assert!(test_path(path), "{path}");
        }
        for path in ["src/contest.rs", "latest/a.rs", "src/testing.rs"] {
            assert!(!test_path(path), "{path}");
        }
        for line in [
            "// a", "  # a", "#", "/* a", " * a", "-- a", "; a", "\"\"\"a", "'''",
        ] {
            assert!(is_comment(line), "{line}");
        }
        for line in ["#[derive(Debug)]", "let a = 1;", "@decorator", ""] {
            assert!(!is_comment(line), "{line}");
        }
        assert_eq!(clip(&"é".repeat(60), 100).len(), 99);
        assert!(clip(&"é".repeat(60), 100).ends_with('…'));
    }

    #[test]
    fn unparsable_code_falls_back_to_text() {
        let chunks = chunk(
            "src/broken.rs",
            "fn broken( {\n  let x\n",
            &mut Parsers::default(),
        );
        assert_eq!(summary(&chunks), ["1-2 text broken.rs"]);
        assert_eq!(chunks[0].class, Class::Code);
        let generated = (0..2_001)
            .map(|n| format!("fn f{n}() {{}}\n"))
            .collect::<String>();
        let chunks = chunk("src/generated.rs", &generated, &mut Parsers::default());
        assert_eq!(summary(&chunks), ["1-2001 data generated.rs"]);
    }

    #[test]
    fn idl_schemas_classify_as_code_and_chunk_by_indexed_definitions() {
        let proto = "\
syntax = \"proto3\";
package acme.orders.v1;

// Creates a customer order.
service OrderService {
  // Submit a new order.
  rpc CreateOrder(CreateOrderRequest) returns (Order);
}

message Order {
  message LineItem {
    string sku = 1;
  }
  string id = 1;
  OrderStatus status = 2;
}

enum OrderStatus {
  ORDER_STATUS_PENDING = 0;
}
";
        assert_eq!(
            classify("proto/orders.proto", proto, proto.lines().count()),
            Class::Code
        );
        let proto_chunks = chunk("proto/orders.proto", proto, &mut Parsers::default());
        assert!(proto_chunks.iter().all(|c| c.class == Class::Code));
        assert_eq!(
            summary(&proto_chunks),
            [
                "1-2 file orders",
                "4-8 service OrderService",
                "6-7 rpc OrderService::CreateOrder",
                "10-16 message Order",
                "11-13 message Order::LineItem",
                "18-20 enum OrderStatus",
            ]
        );
        assert_eq!(field(&proto_chunks[2], DOC), ["// Submit a new order."]);

        let graphql = "\
scalar DateTime
interface Node {
  id: ID!
}
enum OrderStatus {
  PENDING
  PAID
}
type Order implements Node {
  id: ID!
  status: OrderStatus!
}
input OrderFilter {
  status: OrderStatus
}
union SearchResult = Order
type Query {
  orders(filter: OrderFilter): [Order!]!
}
type Mutation {
  createOrder(id: ID!): Order!
}
type Subscription {
  orderUpdated(id: ID!): Order!
}
";
        for path in ["schema/orders.graphql", "schema/orders.gql"] {
            assert_eq!(
                classify(path, graphql, graphql.lines().count()),
                Class::Code
            );
            let gql_chunks = chunk(path, graphql, &mut Parsers::default());
            assert!(gql_chunks.iter().all(|c| c.class == Class::Code));
            let kinds_names: Vec<(&str, &str)> = gql_chunks
                .iter()
                .map(|c| (c.kind.as_str(), c.name.as_str()))
                .collect();
            for expected in [
                ("scalar", "DateTime"),
                ("interface", "Node"),
                ("enum", "OrderStatus"),
                ("type", "Order"),
                ("input", "OrderFilter"),
                ("union", "SearchResult"),
                ("query", "Query::orders"),
                ("mutation", "Mutation::createOrder"),
                ("subscription", "Subscription::orderUpdated"),
            ] {
                assert!(
                    kinds_names.contains(&expected),
                    "{path}: missing {expected:?} in {kinds_names:?}"
                );
            }
        }

        let prisma = "\
datasource db {
  provider = \"postgresql\"
}

/// Customer purchase order.
model Order {
  id     Int         @id
  status OrderStatus
}

view ActiveOrder {
  id Int
}

enum OrderStatus {
  PENDING
  PAID
}

type Address {
  city String
}
";
        assert_eq!(
            classify("prisma/schema.prisma", prisma, prisma.lines().count()),
            Class::Code
        );
        let prisma_chunks = chunk("prisma/schema.prisma", prisma, &mut Parsers::default());
        assert!(prisma_chunks.iter().all(|c| c.class == Class::Code));
        let prisma_kinds: Vec<(&str, &str)> = prisma_chunks
            .iter()
            .map(|c| (c.kind.as_str(), c.name.as_str()))
            .collect();
        for expected in [
            ("model", "Order"),
            ("view", "ActiveOrder"),
            ("enum", "OrderStatus"),
            ("type", "Address"),
        ] {
            assert!(
                prisma_kinds.contains(&expected),
                "missing {expected:?} in {prisma_kinds:?}"
            );
        }
    }

    #[test]
    fn openapi_specs_classify_as_code_and_normal_yaml_json_do_not() {
        let openapi_yaml = "\
openapi: 3.0.3
servers:
  - url: /api/v1
paths:
  /orders/{id}:
    # Fetch one order.
    get:
      operationId: getOrder
      responses:
        '200':
          description: ok
components:
  schemas:
    Order:
      type: object
      properties:
        id:
          type: string
";
        assert_eq!(
            classify(
                "api/openapi.yaml",
                openapi_yaml,
                openapi_yaml.lines().count()
            ),
            Class::Code
        );
        let oa_chunks = chunk("api/openapi.yaml", openapi_yaml, &mut Parsers::default());
        assert!(oa_chunks.iter().all(|c| c.class == Class::Code));
        let oa_kinds: Vec<(&str, &str, usize, usize)> = oa_chunks
            .iter()
            .map(|c| (c.kind.as_str(), c.name.as_str(), c.start, c.end))
            .collect();
        assert!(
            oa_kinds.contains(&("endpoint", "getOrder", 6, 11)),
            "expected getOrder chunk with leading comment: {oa_kinds:?}"
        );
        assert!(
            oa_kinds.contains(&("schema", "Order", 14, 18)),
            "expected Order schema chunk: {oa_kinds:?}"
        );
        let ep_chunk = oa_chunks.iter().find(|c| c.name == "getOrder").unwrap();
        assert!(
            field(ep_chunk, NAME)
                .iter()
                .any(|t| t.contains("/api/v1/orders/:param")),
            "endpoint NAME terms should include normalized route path: {:?}",
            field(ep_chunk, NAME)
        );

        // Large Swagger 2.0 JSON (>400 lines) still classifies as Class::Code (not Data).
        let mut large_swagger = String::from(
            "{\n  \"swagger\": \"2.0\",\n  \"basePath\": \"/v2\",\n  \"paths\": {\n    \"/items\": {\n      \"get\": {\n        \"operationId\": \"listItems\"\n      }\n    }\n  },\n  \"definitions\": {\n",
        );
        for i in 0..140 {
            if i > 0 {
                large_swagger.push_str(",\n");
            }
            large_swagger.push_str(&format!(
                "    \"Model{i}\": {{\n      \"type\": \"object\",\n      \"description\": \"m{i}\"\n    }}"
            ));
        }
        large_swagger.push_str("\n  }\n}\n");
        let line_count = large_swagger.lines().count();
        assert!(line_count > 400);
        assert_eq!(
            classify("api/swagger.json", &large_swagger, line_count),
            Class::Code
        );
        let sw_chunks = chunk("api/swagger.json", &large_swagger, &mut Parsers::default());
        assert!(
            sw_chunks
                .iter()
                .any(|c| c.kind == "endpoint" && c.name == "listItems")
        );

        // Ordinary JSON/YAML config files MUST NOT classify as Class::Code.
        let pkg = "{\"name\": \"app\", \"dependencies\": {\"openapi\": \"3.0.0\"}}\n";
        let tsconfig = "{\"compilerOptions\": {\"paths\": {\"@/*\": [\"src/*\"]}}}\n";
        let ci = "name: CI\non: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
        let compose = "version: '3.8'\nservices:\n  api:\n    image: node:20\n";
        let k8s = "apiVersion: v1\nkind: Service\nmetadata:\n  name: api\n";
        for (file, text) in [
            ("package.json", pkg),
            ("tsconfig.json", tsconfig),
            (".github/workflows/ci.yml", ci),
            ("docker-compose.yml", compose),
            ("k8s/service.yaml", k8s),
        ] {
            assert_eq!(
                classify(file, text, text.lines().count()),
                Class::Text,
                "{file} must stay Class::Text"
            );
        }
    }

    #[test]
    fn asyncapi_specs_classify_as_code_and_index_channel_addresses_while_normal_configs_stay_text()
    {
        let asyncapi_yaml = "\
asyncapi: 2.6.0
info:
  title: Order Events
  version: 1.0.0
channels:
  # Emitted when an order is created.
  orders.created:
    publish:
      operationId: publishOrderCreated
      message:
        $ref: '#/components/messages/OrderCreated'
  billing/{tenant}/invoices:
    subscribe:
      operationId: onBillingInvoice
      message:
        $ref: '#/components/messages/InvoiceEvent'
components:
  messages:
    OrderCreated:
      payload:
        $ref: '#/components/schemas/OrderCreatedPayload'
    InvoiceEvent:
      payload:
        $ref: '#/components/schemas/InvoicePayload'
  schemas:
    OrderCreatedPayload:
      type: object
      properties:
        orderId:
          type: string
    InvoicePayload:
      type: object
";
        assert_eq!(
            classify(
                "events/orders.yaml",
                asyncapi_yaml,
                asyncapi_yaml.lines().count()
            ),
            Class::Code
        );
        let yaml_chunks = chunk("events/orders.yaml", asyncapi_yaml, &mut Parsers::default());
        assert!(yaml_chunks.iter().all(|c| c.class == Class::Code));
        let yaml_kinds: Vec<(&str, &str)> = yaml_chunks
            .iter()
            .map(|c| (c.kind.as_str(), c.name.as_str()))
            .collect();
        for expected in [
            ("channel", "orders.created"),
            ("channel", "billing/{tenant}/invoices"),
            ("operation", "publishOrderCreated"),
            ("operation", "onBillingInvoice"),
            ("message", "OrderCreated"),
            ("schema", "OrderCreatedPayload"),
        ] {
            assert!(
                yaml_kinds.contains(&expected),
                "missing {expected:?} in {yaml_kinds:?}"
            );
        }
        let ch_orders = yaml_chunks
            .iter()
            .find(|c| c.kind == "channel" && c.name == "orders.created")
            .unwrap();
        assert!(
            field(ch_orders, DOC)
                .iter()
                .any(|d| d.contains("asyncapi channel")),
            "channel DOC should carry asyncapi channel context: {:?}",
            field(ch_orders, DOC)
        );
        let op_pub = yaml_chunks
            .iter()
            .find(|c| c.kind == "operation" && c.name == "publishOrderCreated")
            .unwrap();
        assert!(
            field(op_pub, DOC)
                .iter()
                .any(|d| d.contains("orders.created")),
            "operation DOC should carry enclosing channel name: {:?}",
            field(op_pub, DOC)
        );

        // AsyncAPI 3.0 JSON (including >400-line specs) classifies as Class::Code
        // and appends `channel_addresses` into searchable NAME terms.
        let mut asyncapi_json = String::from(
            r##"{
  "asyncapi": "3.0.0",
  "info": { "title": "Order Events", "version": "1.0.0" },
  "channels": {
    "orderCreated": {
      "address": "orders.created",
      "messages": {
        "orderCreatedMsg": { "$ref": "#/components/messages/OrderCreated" }
      }
    }
  },
  "operations": {
    "consumeOrderCreated": {
      "action": "receive",
      "channel": { "$ref": "#/channels/orderCreated" },
      "messages": [
        { "$ref": "#/channels/orderCreated/messages/orderCreatedMsg" }
      ]
    }
  },
  "components": {
    "messages": {
      "OrderCreated": {
        "payload": { "$ref": "#/components/schemas/OrderCreatedPayload" }
      }
    },
    "schemas": {
      "OrderCreatedPayload": {
        "type": "object",
        "properties": { "id": { "type": "string" } }
      }"##,
        );
        for i in 0..140 {
            asyncapi_json.push_str(&format!(
                ",\n      \"ExtraModel{i}\": {{\n        \"type\": \"object\",\n        \"description\": \"m{i}\"\n      }}"
            ));
        }
        asyncapi_json.push_str("\n    }\n  }\n}\n");
        let line_count = asyncapi_json.lines().count();
        assert!(line_count > 400);
        assert_eq!(
            classify("events/asyncapi.json", &asyncapi_json, line_count),
            Class::Code
        );
        let json_chunks = chunk(
            "events/asyncapi.json",
            &asyncapi_json,
            &mut Parsers::default(),
        );
        assert!(json_chunks.iter().all(|c| c.class == Class::Code));
        let ch_json = json_chunks
            .iter()
            .find(|c| c.kind == "channel" && c.name == "orderCreated")
            .unwrap();
        assert!(
            field(ch_json, NAME)
                .iter()
                .any(|t| t.contains("orders.created")),
            "AsyncAPI 3.0 channel NAME terms must include channel address alias: {:?}",
            field(ch_json, NAME)
        );
        let op_json = json_chunks
            .iter()
            .find(|c| c.kind == "operation" && c.name == "consumeOrderCreated")
            .unwrap();
        assert!(
            field(op_json, DOC)
                .iter()
                .any(|t| t.contains("orders.created")),
            "AsyncAPI 3.0 operation DOC terms must include target channel address: {:?}",
            field(op_json, DOC)
        );

        // Ordinary YAML/JSON/JSON5 files with asyncapi mentions never promote to Class::Code.
        for (file, text) in [
            (
                "package.json",
                "{\"name\": \"demo\", \"dependencies\": {\"asyncapi\": \"3.0.0\"}}\n",
            ),
            (
                "config/app.json5",
                "{\n  // asyncapi: 3.0.0\n  broker: 'kafka',\n}\n",
            ),
            (
                "docker-compose.yml",
                "version: '3.8'\nservices:\n  broker:\n    image: asyncapi/cli\n",
            ),
            (
                "k8s/deploy.yaml",
                "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: broker\n",
            ),
        ] {
            assert_eq!(
                classify(file, text, text.lines().count()),
                Class::Text,
                "{file} must stay Class::Text"
            );
        }
    }

    #[test]
    fn polyglot_zig_elixir_cpp_and_build_files_classify_and_chunk_cleanly() {
        let mut parsers = Parsers::default();

        // Build files (Bazel Starlark & CMake) classify as Class::Code and chunk structurally.
        let bazel = "\
load(\"@rules_rust//rust:defs.bzl\", \"rust_library\", \"rust_test\")

rust_library(
    name = \"pkg_lib\",
    srcs = [\"src/lib.rs\"],
)

rust_test(
    name = \"unit_test\",
    deps = [\":pkg_lib\"],
)
";
        assert_eq!(
            classify("pkg/BUILD.bazel", bazel, bazel.lines().count()),
            Class::Code
        );
        let bazel_chunks = chunk("pkg/BUILD.bazel", bazel, &mut parsers);
        assert!(bazel_chunks.iter().all(|c| c.class == Class::Code));
        let unit_chunk = bazel_chunks
            .iter()
            .find(|c| c.kind == "target" && c.name == "unit_test")
            .unwrap();
        assert!(
            field(unit_chunk, NAME)
                .iter()
                .any(|t| t.contains("//pkg:unit_test")),
            "Bazel target NAME terms should include //pkg:unit_test label: {:?}",
            field(unit_chunk, NAME)
        );

        let bzl = "\
def order_rule(name):
    native.rust_library(name = name)

def billing_rule(name):
    native.rust_test(name = name)
";
        assert_eq!(
            classify("defs/rules.bzl", bzl, bzl.lines().count()),
            Class::Code
        );
        let bzl_chunks = chunk("defs/rules.bzl", bzl, &mut parsers);
        assert!(bzl_chunks.iter().any(|c| c.name == "order_rule"));

        let cmake = "\
cmake_minimum_required(VERSION 3.22)
project(OrderEngine)
add_library(order_core STATIC src/order.cpp)
add_test(NAME order_unit_test COMMAND order_core_test)
";
        for path in ["CMakeLists.txt", "cmake/OrderHelpers.cmake"] {
            assert_eq!(classify(path, cmake, cmake.lines().count()), Class::Code);
            let cm_chunks = chunk(path, cmake, &mut parsers);
            assert!(cm_chunks.iter().all(|c| c.class == Class::Code));
            assert!(cm_chunks.iter().any(|c| c.name == "order_core"));
            assert!(
                cm_chunks
                    .iter()
                    .any(|c| c.name == "order_unit_test" && c.test)
            );
        }

        // `.mdx` is Doc and `.json5` is Text.
        assert_eq!(
            classify("docs/guide.mdx", "# Guide\nHello.\n", 2),
            Class::Doc
        );
        assert_eq!(
            classify("config/app.json5", "{\n  retries: 3,\n}\n", 3),
            Class::Text
        );

        // C/C++ including `.hh` and `.hxx` headers.
        if Grammar::Cpp.is_available() {
            let cpp_hdr = "\
namespace billing {
class OrderService {
public:
    int create_order(int id);
};
}
";
            for path in [
                "include/order_service.hpp",
                "include/order_service.hh",
                "include/order_service.hxx",
                "src/order_service.cc",
                "src/order_service.cpp",
                "src/order_service.cxx",
            ] {
                assert_eq!(
                    classify(path, cpp_hdr, cpp_hdr.lines().count()),
                    Class::Code,
                    "{path}"
                );
                let chunks = chunk(path, cpp_hdr, &mut parsers);
                assert!(
                    chunks.iter().any(|c| c.name.contains("OrderService")),
                    "{path}: {:?}",
                    summary(&chunks)
                );
            }
        }
        if Grammar::C.is_available() {
            let c_src = "int create_c_order(int id) { return id; }\n";
            for path in ["src/orders.c", "include/orders.h"] {
                assert_eq!(classify(path, c_src, 1), Class::Code, "{path}");
            }
        }

        // Zig symbol chunking.
        if Grammar::Zig.is_available() {
            let zig = "\
const OrderService = struct {
    pub fn create(id: u32) u32 {
        return id;
    }
};

test \"creates zig order\" {
    _ = OrderService.create(1);
}
";
            assert_eq!(
                classify("src/orders.zig", zig, zig.lines().count()),
                Class::Code
            );
            let zig_chunks = chunk("src/orders.zig", zig, &mut parsers);
            assert!(zig_chunks.iter().all(|c| c.class == Class::Code));
            assert!(zig_chunks.iter().any(|c| c.name == "OrderService"));
            assert!(zig_chunks.iter().any(|c| c.name == "OrderService::create"));
            assert!(zig_chunks.iter().any(|c| c.test));
        }

        // Elixir `.ex` & `.exs` symbol chunking.
        if Grammar::Elixir.is_available() {
            let ex = "\
defmodule MyApp.Orders do
  def create_order(attrs) do
    attrs
  end
end
";
            for path in ["lib/my_app/orders.ex", "test/my_app/orders_test.exs"] {
                assert_eq!(
                    classify(path, ex, ex.lines().count()),
                    Class::Code,
                    "{path}"
                );
                let ex_chunks = chunk(path, ex, &mut parsers);
                assert!(ex_chunks.iter().all(|c| c.class == Class::Code));
                assert!(ex_chunks.iter().any(|c| c.name == "MyApp.Orders"));
                assert!(
                    ex_chunks
                        .iter()
                        .any(|c| c.name == "MyApp.Orders::create_order")
                );
            }
        }
    }

    #[test]
    fn k8s_makefile_package_json_compose_terraform_chunking_and_secret_safety() {
        let mut parsers = Parsers::default();

        // 1. Multi-doc Kubernetes manifest: Deployment, Service, Ingress, HPA, CronJob,
        //    ConfigMap, Secret, ExternalSecret, and SealedSecret.
        let canary_b64 = ["c2Vj", "cmV0", "X2Nh", "bmFy", "eV92", "YWx1", "ZQ=="].concat();
        let canary_val = "canary_x9k2_m4p7_val";
        let ext_remote = "vault/prod/billing/canary_remote_path";
        let sealed_blob = ["AgBy3i", "4OJSWK", "Canary", "Blob99"].concat();
        let k8s_manifest = format!(
            concat!(
                "apiVersion: apps/v1\n",
                "kind: Deployment\n",
                "metadata:\n",
                "  name: billing-api\n",
                "  namespace: prod\n",
                "spec:\n",
                "  replicas: 3\n",
                "  template:\n",
                "    spec:\n",
                "      containers:\n",
                "        - name: billing-worker\n",
                "          image: ghcr.io/acme/billing-api:1.4\n",
                "          ports:\n",
                "            - containerPort: 8080\n",
                "---\n",
                "apiVersion: networking.k8s.io/v1\n",
                "kind: Ingress\n",
                "metadata:\n",
                "  name: billing-ingress\n",
                "  namespace: prod\n",
                "spec:\n",
                "  rules:\n",
                "    - host: api.acme.test\n",
                "      http:\n",
                "        paths:\n",
                "          - path: /api/orders\n",
                "            pathType: Prefix\n",
                "---\n",
                "apiVersion: autoscaling/v2\n",
                "kind: HorizontalPodAutoscaler\n",
                "metadata:\n",
                "  name: billing-hpa\n",
                "  namespace: prod\n",
                "spec:\n",
                "  scaleTargetRef:\n",
                "    name: billing-api\n",
                "  minReplicas: 2\n",
                "  maxReplicas: 10\n",
                "---\n",
                "apiVersion: v1\n",
                "kind: Secret\n",
                "metadata:\n",
                "  name: billing-db-creds\n",
                "  namespace: prod\n",
                "  annotations:\n",
                "    last-applied: \"{plain}\"\n",
                "type: Opaque\n",
                "data:\n",
                "  DATABASE_URL: {b64}\n",
                "stringData:\n",
                "  API_KEY: {plain}\n",
                "---\n",
                "apiVersion: external-secrets.io/v1beta1\n",
                "kind: ExternalSecret\n",
                "metadata:\n",
                "  name: billing-ext-secret\n",
                "  namespace: prod\n",
                "spec:\n",
                "  refreshInterval: 1h\n",
                "  data:\n",
                "    - secretKey: STRIPE_WEBHOOK_KEY\n",
                "      remoteRef:\n",
                "        key: {remote}\n",
                "---\n",
                "apiVersion: bitnami.com/v1alpha1\n",
                "kind: SealedSecret\n",
                "metadata:\n",
                "  name: billing-sealed\n",
                "  namespace: prod\n",
                "spec:\n",
                "  encryptedData:\n",
                "    SIGNING_KEY: {sealed}\n",
            ),
            b64 = canary_b64,
            plain = canary_val,
            remote = ext_remote,
            sealed = sealed_blob,
        );
        assert_eq!(
            classify(
                "k8s/stack.yaml",
                &k8s_manifest,
                k8s_manifest.lines().count()
            ),
            Class::Text
        );
        let k8s_chunks = chunk("k8s/stack.yaml", &k8s_manifest, &mut parsers);
        assert_eq!(k8s_chunks.len(), 6, "{:?}", summary(&k8s_chunks));
        let deploy = k8s_chunks
            .iter()
            .find(|c| c.kind == "deployment" && c.name == "prod/billing-api")
            .unwrap();
        assert!(
            field(deploy, NAME)
                .iter()
                .any(|t| t.contains("billing-worker") && t.contains("8080")),
            "Deployment NAME should include container name and port: {:?}",
            field(deploy, NAME)
        );
        assert!(field(deploy, DOC).iter().any(|t| t.contains("k8s")));

        let ingress = k8s_chunks
            .iter()
            .find(|c| c.kind == "ingress" && c.name == "prod/billing-ingress")
            .unwrap();
        assert!(
            field(ingress, NAME)
                .iter()
                .any(|t| t.contains("/api/orders") && t.contains("api.acme.test")),
            "Ingress NAME should include host and path: {:?}",
            field(ingress, NAME)
        );

        let hpa = k8s_chunks
            .iter()
            .find(|c| c.kind == "hpa" && c.name == "prod/billing-hpa")
            .unwrap();
        assert!(
            field(hpa, NAME).iter().any(|t| t.contains("billing-api")),
            "HPA NAME should include scaleTargetRef name: {:?}",
            field(hpa, NAME)
        );

        // Secret, ExternalSecret, SealedSecret: key names indexed, ZERO values indexed!
        for (kind, name, expected_key) in [
            ("secret", "prod/billing-db-creds", "DATABASE_URL"),
            (
                "externalsecret",
                "prod/billing-ext-secret",
                "STRIPE_WEBHOOK_KEY",
            ),
            ("sealedsecret", "prod/billing-sealed", "SIGNING_KEY"),
        ] {
            let sec = k8s_chunks
                .iter()
                .find(|c| c.kind == kind && c.name == name)
                .unwrap_or_else(|| panic!("missing {kind} {name} in {:?}", summary(&k8s_chunks)));
            assert!(
                field(sec, NAME).iter().any(|t| t.contains(expected_key)),
                "{kind} should index key name {expected_key}: {:?}",
                field(sec, NAME)
            );
            assert!(sec.fields[BODY].is_empty(), "{kind} BODY must be empty");
        }
        for c in &k8s_chunks {
            for f in &c.fields {
                for piece in f {
                    for forbidden in [
                        canary_b64.as_str(),
                        canary_val,
                        ext_remote,
                        sealed_blob.as_str(),
                    ] {
                        assert!(
                            !piece.contains(forbidden),
                            "K8s secret value `{forbidden}` leaked into chunk `{}` field: `{piece}`",
                            c.name
                        );
                    }
                }
            }
        }
        // Snippet line mask blocks every secret value & annotation line!
        let k8s_lines: Vec<&str> = k8s_manifest.lines().collect();
        let mask = k8s_secret_value_lines("k8s/stack.yaml", &k8s_lines);
        assert_eq!(mask.len(), k8s_lines.len());
        for (idx, line) in k8s_lines.iter().enumerate() {
            for forbidden in [
                canary_b64.as_str(),
                canary_val,
                ext_remote,
                sealed_blob.as_str(),
            ] {
                if line.contains(forbidden) {
                    assert!(
                        mask[idx],
                        "line {} with secret value must be masked: {line}",
                        idx + 1
                    );
                }
            }
        }

        // 2. Makefile / GNUmakefile / *.mk classify as Class::Code and chunk targets & vars.
        let makefile = "\
REGISTRY ?= ghcr.io/acme
.PHONY: build test-integration docker-build

build:
\tcargo build --release

test-integration: build
\tcargo test --test integration

docker-build:
\tdocker build -t $(REGISTRY)/app .
";
        for path in ["Makefile", "GNUmakefile", "mk/deploy.mk"] {
            assert_eq!(
                classify(path, makefile, makefile.lines().count()),
                Class::Code,
                "{path}"
            );
            let mk_chunks = chunk(path, makefile, &mut parsers);
            assert!(mk_chunks.iter().all(|c| c.class == Class::Code));
            assert!(
                mk_chunks
                    .iter()
                    .any(|c| c.kind == "target" && c.name == "docker-build"),
                "{path}: {:?}",
                summary(&mk_chunks)
            );
            assert!(
                mk_chunks
                    .iter()
                    .any(|c| c.kind == "target" && c.name == "test-integration")
            );
            assert!(
                mk_chunks
                    .iter()
                    .any(|c| c.kind == "var" && c.name == "REGISTRY")
            );
        }

        // 3. package.json indexes scripts (`scripts.build`, `scripts.test:e2e`), workspaces, exports.
        let pkg_json = r#"{
  "name": "@acme/web",
  "version": "1.0.0",
  "workspaces": [
    "packages/*",
    "apps/*"
  ],
  "exports": {
    ".": "./dist/index.mjs",
    "./client": "./dist/client.mjs"
  },
  "scripts": {
    "build": "vite build",
    "test:e2e": "playwright test"
  }
}
"#;
        assert_eq!(
            classify("package.json", pkg_json, pkg_json.lines().count()),
            Class::Text
        );
        let pkg_chunks = chunk("package.json", pkg_json, &mut parsers);
        assert!(
            pkg_chunks
                .iter()
                .any(|c| c.kind == "script" && c.name == "scripts.build"),
            "{:?}",
            summary(&pkg_chunks)
        );
        assert!(
            pkg_chunks
                .iter()
                .any(|c| c.kind == "script" && c.name == "scripts.test:e2e"),
            "{:?}",
            summary(&pkg_chunks)
        );
        assert!(pkg_chunks.iter().any(|c| c.name == "workspaces"));
        assert!(pkg_chunks.iter().any(|c| c.name == "exports ./client"));

        // 4. Docker Compose & Terraform + strict exclusion of .env*, *.tfvars*, *.tfstate*.
        let compose = "\
services:
  api:
    image: ghcr.io/acme/api:1.0
    ports:
      - \"8080:8080\"
    depends_on:
      - postgres
  postgres:
    image: postgres:16
volumes:
  pgdata:
";
        let compose_chunks = chunk("docker-compose.yml", compose, &mut parsers);
        assert!(
            compose_chunks
                .iter()
                .any(|c| c.kind == "service" && c.name == "service.api"),
            "{:?}",
            summary(&compose_chunks)
        );
        assert!(
            compose_chunks
                .iter()
                .any(|c| c.kind == "service" && c.name == "service.postgres")
        );

        let tf = "\
resource \"aws_s3_bucket\" \"orders\" {
  bucket = \"acme-orders\"
}

variable \"region\" {
  default = \"us-east-1\"
}
";
        for path in ["infra/main.tf", "infra/main.tofu"] {
            assert_eq!(
                classify(path, tf, tf.lines().count()),
                Class::Code,
                "{path}"
            );
            let tf_chunks = chunk(path, tf, &mut parsers);
            assert!(!tf_chunks.is_empty(), "{path}");
            assert!(tf_chunks.iter().all(|c| c.class == Class::Code));
        }

        let tfvars_body = format!("{}_word = \"{canary_val}\"\n", "db_pass");
        for forbidden_path in [
            ".env",
            ".env.local",
            "infra/prod.tfvars",
            "infra/secrets.auto.tfvars",
            "infra/prod.tfvars.json",
            "terraform.tfstate",
            "terraform.tfstate.backup",
            "terraform.tfstate.d/prod/state.json",
            "kubeconfig",
        ] {
            assert!(is_secret_file(forbidden_path), "{forbidden_path}");
            assert_eq!(
                classify(forbidden_path, &tfvars_body, 1),
                Class::Data,
                "{forbidden_path} must never be Code/Text"
            );
            assert!(
                chunk(forbidden_path, &tfvars_body, &mut parsers).is_empty(),
                "{forbidden_path} must emit zero chunks"
            );
        }
    }

    #[test]
    fn k8s_json_flow_yaml_makefile_and_hcl_secret_leaks_are_closed() {
        let mut parsers = Parsers::default();
        let assert_no_chunk_contains = |chunks: &[Chunk<'_>], secrets: &[&str], label: &str| {
            for c in chunks {
                assert!(
                    !secrets.iter().any(|s| c.name.contains(s)),
                    "{label}: secret leaked into chunk name `{}`",
                    c.name
                );
                for field_vals in &c.fields {
                    for piece in field_vals {
                        for secret in secrets {
                            assert!(
                                !piece.contains(secret),
                                "{label}: secret `{secret}` leaked into chunk `{}` field: `{piece}`",
                                c.name
                            );
                        }
                    }
                }
            }
        };

        // 1. Single-line compact K8s JSON Secret (<= 300B and > 300B) in a non-secret filename.
        let short_val = ["ShortJson", "Canary99"].concat();
        let compact_small = format!(
            "{{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{{\"name\":\"db-creds\",\"namespace\":\"prod\"}},\"data\":{{\"DB_PASS\":\"{short_val}\"}}}}\n"
        );
        assert!(compact_small.len() <= 300);
        assert_eq!(
            classify("k8s/manifest.json", &compact_small, 1),
            Class::Text
        );
        let small_chunks = chunk("k8s/manifest.json", &compact_small, &mut parsers);
        assert_eq!(small_chunks.len(), 1);
        assert_eq!(small_chunks[0].kind, "secret");
        assert!(
            field(&small_chunks[0], NAME)
                .iter()
                .any(|t| t.contains("DB_PASS"))
        );
        assert_no_chunk_contains(&small_chunks, &[short_val.as_str()], "compact_small_json");
        let small_lines: Vec<&str> = compact_small.lines().collect();
        assert_eq!(
            k8s_secret_value_lines("k8s/manifest.json", &small_lines),
            vec![true]
        );

        let long_val = format!("LongJsonCanary_{}", "Z".repeat(260));
        let compact_large = format!(
            "{{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"metadata\":{{\"name\":\"big-creds\",\"namespace\":\"prod\"}},\"data\":{{\"TOKEN\":\"{long_val}\"}}}}\n"
        );
        assert!(compact_large.len() > 300);
        assert_eq!(classify("k8s/large.json", &compact_large, 1), Class::Text);
        let large_chunks = chunk("k8s/large.json", &compact_large, &mut parsers);
        assert_eq!(large_chunks.len(), 1);
        assert_eq!(large_chunks[0].kind, "secret");
        assert_no_chunk_contains(&large_chunks, &[&long_val], "compact_large_json");

        // 2. Pretty-printed K8s JSON Secret with "name"/"type"/"namespace" inside "data".
        let data_name_val = ["CanaryData", "NameVal1"].concat();
        let data_type_val = ["CanaryData", "TypeVal2"].concat();
        let data_ns_val = ["CanaryData", "NsVal3"].concat();
        let annot_val = ["AnnotLeak", "Val4"].concat();
        let pretty_json = format!(
            concat!(
                "{{\n",
                "  \"apiVersion\": \"v1\",\n",
                "  \"kind\": \"Secret\",\n",
                "  \"metadata\": {{\n",
                "    \"name\": \"app-creds\",\n",
                "    \"namespace\": \"prod\",\n",
                "    \"annotations\": {{\n",
                "      \"name\": \"{annot}\"\n",
                "    }}\n",
                "  }},\n",
                "  \"data\": {{\n",
                "    \"name\": \"{n}\",\n",
                "    \"type\": \"{t}\",\n",
                "    \"namespace\": \"{ns}\"\n",
                "  }}\n",
                "}}\n",
            ),
            annot = annot_val,
            n = data_name_val,
            t = data_type_val,
            ns = data_ns_val,
        );
        let pretty_lines: Vec<&str> = pretty_json.lines().collect();
        let json_mask = k8s_secret_value_lines("k8s/pretty.json", &pretty_lines);
        assert_eq!(json_mask.len(), pretty_lines.len());
        for (idx, line) in pretty_lines.iter().enumerate() {
            for forbidden in [
                data_name_val.as_str(),
                data_type_val.as_str(),
                data_ns_val.as_str(),
                annot_val.as_str(),
            ] {
                if line.contains(forbidden) {
                    assert!(
                        json_mask[idx],
                        "JSON secret line {} with `{forbidden}` must stay masked: {line}",
                        idx + 1
                    );
                }
            }
            if line.contains("\"app-creds\"") || line.contains("\"prod\"") {
                assert!(
                    !json_mask[idx],
                    "safe metadata line {} should remain unmasked: {line}",
                    idx + 1
                );
            }
        }
        let pretty_chunks = chunk("k8s/pretty.json", &pretty_json, &mut parsers);
        assert_no_chunk_contains(
            &pretty_chunks,
            &[
                data_name_val.as_str(),
                data_type_val.as_str(),
                data_ns_val.as_str(),
                annot_val.as_str(),
            ],
            "pretty_json_data_keys",
        );

        // 3. Flow-style YAML root Secret (compact >300B and multi-line).
        let flow_val = ["FlowYaml", "Canary42xyz"].concat();
        let flow_yaml = format!(
            "{{ apiVersion: v1, kind: Secret, metadata: {{ name: flow-creds, namespace: prod }}, data: {{ DB_PASS: {flow_val}, PAD: {} }} }}\n",
            "P".repeat(260)
        );
        assert!(flow_yaml.len() > 300);
        assert_eq!(classify("k8s/flow.yaml", &flow_yaml, 1), Class::Text);
        let flow_chunks = chunk("k8s/flow.yaml", &flow_yaml, &mut parsers);
        assert_eq!(flow_chunks.len(), 1);
        assert_eq!(flow_chunks[0].kind, "secret");
        assert!(
            field(&flow_chunks[0], NAME)
                .iter()
                .any(|t| t.contains("DB_PASS"))
        );
        assert_no_chunk_contains(&flow_chunks, &[flow_val.as_str()], "flow_yaml");
        let flow_lines: Vec<&str> = flow_yaml.lines().collect();
        assert_eq!(
            k8s_secret_value_lines("k8s/flow.yaml", &flow_lines),
            vec![true]
        );

        // 4. Makefile `?=`, `+=`, `::=`, `!=`, multiline `:= \` and `define ... endef` secrets.
        let mk_v1 = ["Prod", "Secret99!x"].concat();
        let mk_v2 = ["Plus", "Canary88"].concat();
        let mk_v3 = ["ColonColon", "Canary77"].concat();
        let mk_v4 = ["Shell", "Canary66"].concat();
        let mk_v5 = "hunter2";
        let mk_v6 = ["Define", "Canary55"].concat();
        let mk_text = format!(
            concat!(
                "REGISTRY ?= ghcr.io/acme\n",
                "API_TOKEN ?= {v1}\n",
                "EXTRA_SECRET += {v2}\n",
                "SIGNING_KEY ::= {v3}\n",
                "AUTH_TOKEN != echo {v4}\n",
                "DB_PASSWORD := \\\n",
                "\t{v5}\n",
                "define MASTER_KEY\n",
                "{v6}\n",
                "endef\n",
                "build:\n",
                "\tcargo build --release\n",
            ),
            v1 = mk_v1,
            v2 = mk_v2,
            v3 = mk_v3,
            v4 = mk_v4,
            v5 = mk_v5,
            v6 = mk_v6,
        );
        let mk_chunks = chunk("Makefile", &mk_text, &mut parsers);
        assert!(
            mk_chunks
                .iter()
                .any(|c| c.kind == "var" && c.name == "API_TOKEN")
        );
        assert!(
            mk_chunks
                .iter()
                .any(|c| c.kind == "var" && c.name == "DB_PASSWORD")
        );
        assert_no_chunk_contains(
            &mk_chunks,
            &[
                mk_v1.as_str(),
                mk_v2.as_str(),
                mk_v3.as_str(),
                mk_v4.as_str(),
                mk_v5,
                mk_v6.as_str(),
            ],
            "makefile_secrets",
        );

        // 5. Terraform/HCL secrets under Grammar::Hcl (multiline variable, sensitive=true, locals, resource).
        let tf_v1 = ["TfVar", "Canary99"].concat();
        let tf_v2 = ["TfSensitive", "Canary88"].concat();
        let tf_v3 = ["TfLocal", "Canary77"].concat();
        let tf_v4 = ["TfResource", "Canary66"].concat();
        let tf_text = format!(
            concat!(
                "variable \"region\" {{\n",
                "  default = \"us-east-1\"\n",
                "}}\n",
                "variable \"db_password\" {{\n",
                "  type    = string\n",
                "  default = \"{v1}\"\n",
                "}}\n",
                "variable \"opaque_flag\" {{\n",
                "  sensitive = true\n",
                "  default   = \"{v2}\"\n",
                "}}\n",
                "locals {{\n",
                "  api_token = \"{v3}\"\n",
                "  service   = \"orders\"\n",
                "}}\n",
                "resource \"aws_db_instance\" \"main\" {{\n",
                "  engine   = \"postgres\"\n",
                "  password = \"{v4}\"\n",
                "}}\n",
            ),
            v1 = tf_v1,
            v2 = tf_v2,
            v3 = tf_v3,
            v4 = tf_v4,
        );
        let tf_chunks = chunk("infra/main.tf", &tf_text, &mut parsers);
        assert!(!tf_chunks.is_empty());
        assert_no_chunk_contains(
            &tf_chunks,
            &[
                tf_v1.as_str(),
                tf_v2.as_str(),
                tf_v3.as_str(),
                tf_v4.as_str(),
            ],
            "hcl_secrets",
        );
        // Non-sensitive Terraform fields remain searchable!
        assert!(
            tf_chunks
                .iter()
                .flat_map(|c| c.fields.iter().flatten())
                .any(|t| t.contains("us-east-1")),
            "non-sensitive region default should remain indexed"
        );
        assert!(
            tf_chunks
                .iter()
                .flat_map(|c| c.fields.iter().flatten())
                .any(|t| t.contains("postgres")),
            "non-sensitive engine field should remain indexed"
        );

        // 6. `*secret*.yaml|yml|json` and `.justless` paths are secret files.
        for path in [
            "k8s/db-secret.yaml",
            "secrets.yml",
            "app.secret.json",
            "kubeconfig-prod",
            ".justless/runs/r1/stdout",
            ".JUSTLESS/cache.json",
        ] {
            assert!(
                is_secret_file(path),
                "{path} must be treated as secret file"
            );
        }
    }
}
