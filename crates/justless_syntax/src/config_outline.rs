//! Structural outlines for config, DevOps, build, stylesheet, IDL, proxy, and markup files:
//! TOML, YAML (including GitHub Actions workflows, OpenAPI/Swagger and AsyncAPI 2/3 specs,
//! Docker Compose files, and multi-document Kubernetes manifests),
//! JSON/JSONC/JSON5 (including OpenAPI/Swagger, AsyncAPI 2/3, root arrays, and large minified JSON),
//! Terraform/OpenTofu/Terragrunt HCL (`*.tf`, `*.tofu`, `*.hcl`, and secret-safe `*.tfvars`),
//! Nix (`*.nix`), Makefile/Justfile, Bazel/Buck2 Starlark (`BUILD`, `*.bzl`, etc.),
//! CMake (`CMakeLists.txt`, `*.cmake`), Dockerfile/Containerfile,
//! Nginx/Caddy/HAProxy configs, INI/Conf/EditorConfig/Properties,
//! secret-safe `.env*` files (key names and section headers only, never values),
//! CSS/SCSS/Less, Proto/GraphQL/Prisma IDL schemas, and XML/HTML/MSBuild/plist/SVG files.
//!
//! Each section carries exact byte ranges in the original text so `expand`
//! reproduces the exact source bytes and `edit` replaces verified sections.
//! Malformed, unbalanced, or trivial files with fewer than two sections return
//! an empty list so `Snapshot` falls back to normal text pages.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use justless_core::view_util::short_slice;

/// Byte threshold above which single-line/minified JSON, CSS, or XML files
/// still produce structural sections using exact byte spans.
const MINIFIED_THRESHOLD: usize = 2000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub kind: &'static str,
    pub bytes: Range<usize>,
    pub signature_start: usize,
    pub header_end: usize,
}

/// Whether `file` is a dotenv file (`.env`, `.env.*`, `.env-*`, `.env_*`,
/// `.envrc`, or `*.env`).
pub(crate) fn is_env_file(file: &str) -> bool {
    let path = Path::new(file);
    let lower_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    lower_name == ".env"
        || lower_name == ".envrc"
        || lower_name.starts_with(".env.")
        || lower_name.starts_with(".env-")
        || lower_name.starts_with(".env_")
        || path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("env"))
}

/// Whether `file` is a Terraform/OpenTofu variable-values file (`*.tfvars`,
/// `*.auto.tfvars`, `*.tfvars.json`, or `*.auto.tfvars.json`).
pub(crate) fn is_tfvars_file(file: &str) -> bool {
    let path = Path::new(file);
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tfvars"))
        || is_tfvars_json_file(file)
}

fn is_tfvars_json_file(file: &str) -> bool {
    Path::new(file)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".tfvars.json"))
}

/// Extract structural sections for supported config, build, schema, stylesheet,
/// proxy, and markup files. `line_starts` holds the 0-based byte offset of each line.
pub fn sections(file: &str, text: &str, line_starts: &[usize]) -> Vec<Section> {
    let path = Path::new(file);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let lower_name = file_name.to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    if is_env_file(file) {
        return env_sections(text, line_starts);
    }
    if matches!(
        lower_name.as_str(),
        "build" | "build.bazel" | "workspace" | "workspace.bazel" | "module.bazel" | "buck"
    ) || ext.as_deref() == Some("bzl")
    {
        return hide_sensitive_signatures(text, starlark_sections(text, line_starts));
    }
    if lower_name == "cmakelists.txt" || ext.as_deref() == Some("cmake") {
        return hide_sensitive_signatures(text, cmake_sections(text, line_starts));
    }
    if matches!(lower_name.as_str(), "makefile" | "gnumakefile")
        || lower_name.starts_with("makefile.")
        || ext.as_deref() == Some("mk")
    {
        return hide_sensitive_signatures(text, makefile_sections(text, line_starts));
    }
    if matches!(lower_name.as_str(), "justfile" | ".justfile")
        || lower_name.starts_with("justfile.")
        || ext.as_deref() == Some("just")
    {
        return hide_sensitive_signatures(text, justfile_sections(text, line_starts));
    }
    if matches!(lower_name.as_str(), "dockerfile" | "containerfile")
        || lower_name.starts_with("dockerfile.")
        || lower_name.starts_with("containerfile.")
        || matches!(ext.as_deref(), Some("dockerfile" | "containerfile"))
    {
        return hide_sensitive_signatures(text, dockerfile_sections(text, line_starts));
    }
    if lower_name == "caddyfile"
        || lower_name.starts_with("caddyfile.")
        || matches!(ext.as_deref(), Some("caddyfile" | "caddy"))
    {
        return caddy_sections(text, line_starts);
    }
    if lower_name == "haproxy.cfg"
        || (lower_name.starts_with("haproxy.") && matches!(ext.as_deref(), Some("cfg" | "conf")))
        || ext.as_deref() == Some("haproxy")
    {
        return haproxy_sections(text, line_starts, true);
    }
    if lower_name == "nginx.conf"
        || (lower_name.starts_with("nginx.") && ext.as_deref() == Some("conf"))
        || ext.as_deref() == Some("nginx")
    {
        return nginx_sections(text, line_starts);
    }
    if lower_name == ".editorconfig" {
        return ini_sections(text, line_starts);
    }

    match ext.as_deref() {
        Some("toml") => toml_sections(text, line_starts),
        Some("yaml" | "yml") => yaml_sections(file, text, line_starts),
        Some("json" | "jsonc") => json_sections(file, text, line_starts, false),
        Some("json5") => json_sections(file, text, line_starts, true),
        Some("tf" | "tofu" | "hcl" | "tfvars") => {
            hcl_sections(text, line_starts, ext.as_deref() == Some("tfvars"))
        }
        Some("nix") => nix_sections(text, line_starts),
        Some("conf") => {
            let ini = ini_sections(text, line_starts);
            if !ini.is_empty() {
                ini
            } else {
                nginx_sections(text, line_starts)
            }
        }
        Some("cfg") => {
            let ini = ini_sections(text, line_starts);
            if !ini.is_empty() {
                ini
            } else {
                haproxy_sections(text, line_starts, false)
            }
        }
        Some("ini" | "properties") => ini_sections(text, line_starts),
        Some("css") => css_sections(text, line_starts, false),
        Some("scss" | "less") => css_sections(text, line_starts, true),
        Some("proto") => idl_sections(text, line_starts, IdlKind::Proto),
        Some("graphql" | "gql") => idl_sections(text, line_starts, IdlKind::GraphQl),
        Some("prisma") => idl_sections(text, line_starts, IdlKind::Prisma),
        Some("xml" | "csproj" | "fsproj" | "props" | "targets" | "plist" | "svg") => {
            hide_sensitive_signatures(text, xml_sections(text, line_starts, false))
        }
        Some("html" | "htm") => {
            hide_sensitive_signatures(text, xml_sections(text, line_starts, true))
        }
        _ => Vec::new(),
    }
}

fn line_offset(line_starts: &[usize], text_len: usize, line: usize) -> usize {
    line_starts.get(line).copied().unwrap_or(text_len)
}

fn line_text<'a>(text: &'a str, line_starts: &[usize], line: usize) -> &'a str {
    let start = line_offset(line_starts, text.len(), line);
    let end = line_offset(line_starts, text.len(), line + 1);
    text[start..end]
        .strip_suffix('\n')
        .unwrap_or(&text[start..end])
        .strip_suffix('\r')
        .unwrap_or_else(|| text[start..end].trim_end_matches(['\n', '\r']))
}

/// The length of a leading byte order mark, where a scan of `text` starts.
fn bom_len(text: &str) -> usize {
    if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    }
}

/// The index of the first `\n` in `bytes` from `i` on, or the end of `bytes`.
fn line_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn line_of(line_starts: &[usize], offset: usize) -> usize {
    line_starts
        .partition_point(|&start| start <= offset)
        .saturating_sub(1)
}

fn compact_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip_label(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    if max < 4 {
        return String::new();
    }
    format!("{}…", short_slice(text, max - 3).trim_end())
}

/// Expand `start..end` to full lines when only whitespace precedes `start` on
/// its line and only whitespace follows `end` on its line; otherwise return the
/// exact byte range `start..end`.
fn whole_line_or_exact(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Range<usize> {
    let first_line = line_of(line_starts, start);
    let last_line = line_of(line_starts, end.saturating_sub(1));
    let line_start = line_offset(line_starts, text.len(), first_line);
    let line_end = line_offset(line_starts, text.len(), last_line + 1);
    if text[line_start..start].trim().is_empty() && text[end..line_end].trim().is_empty() {
        line_start..line_end
    } else {
        start..end
    }
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

// ---------------------------------------------------------------------------
// TOML
// ---------------------------------------------------------------------------

fn toml_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    if toml_edit::ImDocument::parse(text).is_err() {
        return Vec::new();
    }
    let mut headers: Vec<(usize, String, bool)> = Vec::new();
    let mut multiline: Option<&'static str> = None;

    for idx in 0..line_starts.len() {
        let line = line_text(text, line_starts, idx);
        if multiline.is_none() {
            let clean = strip_toml_comment(line).trim();
            if let Some(inner) = clean.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
                let name = inner.trim();
                if !name.is_empty() {
                    headers.push((idx, name.to_owned(), true));
                }
            } else if let Some(inner) = clean.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let name = inner.trim();
                if !name.is_empty() && !name.starts_with('[') && !name.ends_with(']') {
                    headers.push((idx, name.to_owned(), false));
                }
            }
        }
        advance_toml_multiline(line, &mut multiline);
    }

    if headers.len() < 2 {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(headers.len() + 1);

    // Keep top-level keys before the first table header visible.
    if headers[0].0 > 0
        && let Some(first_key) = (0..headers[0].0).find(|&i| {
            let t = line_text(text, line_starts, i).trim();
            !t.is_empty() && !t.starts_with('#')
        })
    {
        out.push(Section {
            name: "(root)".into(),
            kind: "section",
            bytes: offset(0)..offset(headers[0].0),
            signature_start: offset(first_key),
            header_end: offset(first_key + 1),
        });
    }

    for (pos, (first, raw_name, is_array)) in headers.iter().enumerate() {
        let end_line = headers.get(pos + 1).map_or(line_starts.len(), |h| h.0);
        let (name, header_end) = if *is_array {
            let label = toml_array_label(text, line_starts, *first + 1, end_line)
                .map(|label| format!("{raw_name}:{label}"))
                .unwrap_or_else(|| raw_name.clone());
            (label, offset(*first + 1))
        } else {
            // `[table]` header text already equals `name`; leave signature empty to avoid duplication.
            (raw_name.clone(), offset(*first))
        };
        out.push(Section {
            name,
            kind: "table",
            bytes: offset(*first)..offset(end_line),
            signature_start: offset(*first),
            header_end,
        });
    }
    out
}

fn toml_array_label(text: &str, line_starts: &[usize], start: usize, end: usize) -> Option<String> {
    for idx in start..end.min(start + 12) {
        let line = strip_toml_comment(line_text(text, line_starts, idx)).trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if matches!(k.trim(), "name" | "id") {
            let label = unquote(v);
            if !label.is_empty() && !label.contains('\n') {
                return Some(label.to_owned());
            }
        }
    }
    None
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(b'"') => {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    quote = None;
                }
            }
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'#' => return &line[..i],
                _ => {}
            },
        }
        i += 1;
    }
    line
}

fn advance_toml_multiline(line: &str, state: &mut Option<&'static str>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match *state {
            Some("\"\"\"") => {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i..].starts_with(b"\"\"\"") {
                    *state = None;
                    i += 3;
                    continue;
                }
                i += 1;
            }
            Some("'''") => {
                if bytes[i..].starts_with(b"'''") {
                    *state = None;
                    i += 3;
                    continue;
                }
                i += 1;
            }
            Some(_) => i += 1,
            None => match bytes[i] {
                b'#' => break,
                b'"' if bytes[i..].starts_with(b"\"\"\"") => {
                    *state = Some("\"\"\"");
                    i += 3;
                }
                b'\'' if bytes[i..].starts_with(b"'''") => {
                    *state = Some("'''");
                    i += 3;
                }
                b'"' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i += 2;
                        } else if bytes[i] == b'"' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                }
                b'\'' => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'\'' {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                _ => i += 1,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// YAML
// ---------------------------------------------------------------------------

fn yaml_sections(file: &str, text: &str, line_starts: &[usize]) -> Vec<Section> {
    let docs = if line_starts.len() < 2 {
        vec![(0, line_starts.len())]
    } else {
        split_yaml_docs(text, line_starts)
    };
    let secret_docs: Vec<(usize, usize)> = docs
        .iter()
        .copied()
        .filter(|&(start, end)| yaml_doc_is_secret(text, line_starts, start, end))
        .collect();
    let mut out = if line_starts.len() < 2 {
        Vec::new()
    } else {
        yaml_structured_sections(file, text, line_starts, &docs)
    };
    yaml_redact_signatures(text, line_starts, &secret_docs, &mut out);
    if out.is_empty() && !text.is_empty() {
        // Text pages print the first line of every 80-line page as their
        // signature. Where that line could hold a secret (a Secret doc, an
        // enclosing block/flow/quoted scalar, a sensitive ancestor key, or a
        // sensitive line), emit the same pages here with its signature removed.
        let offset = |line: usize| line_offset(line_starts, text.len(), line);
        let pages = yaml_text_page_flags(text, line_starts, &secret_docs);
        if pages.iter().any(|&(_, hidden)| hidden) {
            for &(line, hidden) in &pages {
                let end = offset(line + 80);
                out.push(Section {
                    name: format!("lines-{}", line + 1),
                    kind: "text",
                    bytes: offset(line)..end,
                    signature_start: offset(line),
                    header_end: if hidden {
                        offset(line)
                    } else {
                        offset(line + 1).min(end)
                    },
                });
            }
        }
    }
    out
}

/// For each 80-line text page start in `text`, return `(line_idx, hide_signature)`.
/// Tracks active block scalars (including next-line `|`/`>` and those opened after
/// a key it cannot read), multiline quoted/flow constructs, multiline plain scalars,
/// and enclosing sensitive ancestor keys so page-2+ fallback headers never leak PEM
/// bodies, flow payloads, or nested credentials.
fn yaml_text_page_flags(
    text: &str,
    line_starts: &[usize],
    secret_docs: &[(usize, usize)],
) -> Vec<(usize, bool)> {
    let total = line_starts.len().max(1);
    let mut pages = Vec::with_capacity(total.div_ceil(80));
    let mut block_indent: Option<isize> = None;
    let mut pending_block_parent: Option<usize> = None;
    let mut quoted: Option<u8> = None;
    let mut flow_depth = 0usize;
    // The indent of the line that opened a multiline quoted or flow construct.
    let mut multiline_indent = 0usize;
    // Lines more indented than this continue a plain scalar: text, not structure,
    // such as a key body pasted unquoted after `blob:` or `-`.
    let mut plain_parent: Option<isize> = None;
    let mut sensitive_indent: Option<usize> = None;

    for idx in 0..total {
        let line = if idx < line_starts.len() {
            yaml_line(text, line_starts, idx)
        } else {
            ""
        };
        let trimmed = line.trim();
        let indent = line
            .bytes()
            .take_while(|&b| matches!(b, b' ' | b'\t'))
            .count();
        let in_multiline = quoted.is_some() || flow_depth > 0;

        if !in_multiline
            && indent == 0
            && (trimmed == "---"
                || trimmed.starts_with("--- ")
                || trimmed.starts_with("---\t")
                || trimmed == "...")
        {
            block_indent = None;
            pending_block_parent = None;
            plain_parent = None;
            sensitive_indent = None;
        }

        let in_block = if in_multiline {
            false
        } else if let Some(parent) = block_indent {
            if !trimmed.is_empty() && (indent as isize) <= parent {
                block_indent = None;
                false
            } else {
                true
            }
        } else {
            false
        };
        let in_plain = !in_multiline
            && !in_block
            && plain_parent.is_some_and(|parent| trimmed.is_empty() || indent as isize > parent);
        if !in_multiline && !in_block && !in_plain {
            plain_parent = None;
        }

        if !in_multiline
            && !in_block
            && !in_plain
            && !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && let Some(s_ind) = sensitive_indent
        {
            let is_dash = trimmed == "-" || trimmed.starts_with("- ") || trimmed.starts_with("-\t");
            if indent < s_ind || (indent == s_ind && !is_dash) {
                sensitive_indent = None;
            }
        }

        if idx % 80 == 0 {
            let hide = secret_docs.iter().any(|&(s, e)| (s..e).contains(&idx))
                || in_multiline
                || in_block
                || in_plain
                || sensitive_indent.is_some()
                || yaml_signature_is_sensitive(line);
            pages.push((idx, hide));
        }

        if in_multiline {
            advance_yaml_flow_and_quote(line, &mut quoted, Some(&mut flow_depth));
            // A multiline quoted or flow key can close with a block indicator.
            if quoted.is_none() && flow_depth == 0 && yaml_ends_with_block_indicator(line) {
                block_indent = Some(multiline_indent as isize);
            }
        } else if !in_block && !in_plain && !trimmed.is_empty() && !trimmed.starts_with('#') {
            let content_line = if indent == 0 {
                trimmed
                    .strip_prefix("--- ")
                    .or_else(|| trimmed.strip_prefix("---\t"))
                    .map(str::trim)
                    .unwrap_or(trimmed)
            } else {
                trimmed
            };
            if content_line.is_empty()
                || content_line.starts_with('#')
                || content_line == "---"
                || content_line == "..."
            {
                continue;
            }
            if sensitive_indent.is_none()
                && let Some(col) = yaml_sensitive_ancestor_col(indent, content_line)
            {
                sensitive_indent = Some(col);
            }
            let pending = pending_block_parent;
            if indent == 0
                && pending_block_parent.is_none()
                && yaml_is_block_scalar_indicator(content_line)
            {
                block_indent = Some(-1);
            } else if let Some(parent) =
                yaml_block_scalar_step(indent, content_line, &mut pending_block_parent)
            {
                block_indent = Some(parent as isize);
            } else {
                advance_yaml_flow_and_quote(content_line, &mut quoted, Some(&mut flow_depth));
                if quoted.is_some() || flow_depth > 0 {
                    multiline_indent = indent;
                } else if let Some(parent) = yaml_unread_block_parent(indent, content_line) {
                    block_indent = Some(parent as isize);
                } else {
                    plain_parent = yaml_plain_scalar_parent(indent, content_line, pending);
                }
            }
        }
    }
    pages
}

/// Whether a line ends with `: ` and a block scalar indicator, whatever key comes
/// before it: an empty one in `: |`, or a flow one in `[a, b]: >-`.
fn yaml_ends_with_block_indicator(line: &str) -> bool {
    let clean = strip_yaml_comment(line).trim_end();
    clean
        .rsplit_once(": ")
        .or_else(|| clean.rsplit_once(":\t"))
        .is_some_and(|(_, rest)| yaml_is_block_scalar_indicator(rest))
}

/// The column a block scalar opened after a key the tracker cannot read belongs to.
fn yaml_unread_block_parent(indent: usize, trimmed: &str) -> Option<usize> {
    let (content, _) = yaml_strip_sequence_dashes(indent, trimmed);
    yaml_ends_with_block_indicator(content).then(|| indent + (trimmed.len() - content.len()))
}

/// The column a plain scalar starting on this line belongs to: lines indented more
/// continue it. `pending` is the parent a bare `key:` or `-` left for this line.
fn yaml_plain_scalar_parent(indent: usize, trimmed: &str, pending: Option<usize>) -> Option<isize> {
    let (content, dash_col) = yaml_strip_sequence_dashes(indent, trimmed);
    if content == "-" {
        return None;
    }
    let (parent, value) = match (yaml_mapping_key(content), dash_col) {
        (Some((_, value)), _) => (indent + (trimmed.len() - content.len()), value),
        (None, Some(dash_col)) => (dash_col, content),
        // A bare scalar under `key:` or `-`, or one with no parent, which lines
        // at its own indent continue.
        (None, None) => match pending.filter(|&parent| parent < indent) {
            Some(parent) => (parent, content),
            None => {
                let value = yaml_strip_node_props(strip_yaml_comment(content).trim());
                return yaml_starts_plain(value).then_some(indent as isize - 1);
            }
        },
    };
    let value = yaml_strip_node_props(strip_yaml_comment(value).trim());
    yaml_starts_plain(value).then_some(parent as isize)
}

/// Whether a value is a plain scalar, which can go on over more indented lines.
fn yaml_starts_plain(value: &str) -> bool {
    !value.is_empty() && !value.starts_with(['"', '\'', '{', '[', '|', '>', '#'])
}

/// `trimmed` without the `- ` (or `-\t`) markers of the sequence entries it opens,
/// and the column of the last marker.
fn yaml_strip_sequence_dashes(indent: usize, trimmed: &str) -> (&str, Option<usize>) {
    let mut content = trimmed;
    let mut dash_col = None;
    while let Some(rest) = content
        .strip_prefix("- ")
        .or_else(|| content.strip_prefix("-\t"))
    {
        dash_col = Some(indent + (trimmed.len() - content.len()));
        content = rest.trim_start_matches([' ', '\t']);
    }
    (content, dash_col)
}

fn yaml_sensitive_ancestor_col(indent: usize, trimmed: &str) -> Option<usize> {
    let mut content = trimmed;
    while let Some(rest) = content
        .strip_prefix("- ")
        .or_else(|| content.strip_prefix("-\t"))
    {
        content = rest.trim_start_matches([' ', '\t']);
    }
    let key_col = indent + (trimmed.len() - content.len());
    let (key, _) = yaml_mapping_key(content)?;
    let stripped = yaml_strip_node_props(content);
    let sensitive = yaml_is_secret_data_key(key)
        || key.eq_ignore_ascii_case("secrets")
        || yaml_key_names_credential(key)
        || (stripped.starts_with('"') && key.contains('\\'))
        || stripped.starts_with('*');
    sensitive.then_some(key_col)
}

/// Secret values must never reach an outline: no signature in a Secret-like
/// document (beyond `apiVersion`/`kind`), and none anywhere whose line holds
/// `data`/`stringData`/`binaryData`, a credential-named key or value, a flow
/// collection, or a URL with credentials.
fn yaml_redact_signatures(
    text: &str,
    line_starts: &[usize],
    secret_docs: &[(usize, usize)],
    sections: &mut [Section],
) {
    for section in sections {
        if section.header_end <= section.signature_start {
            continue;
        }
        let line = line_of(line_starts, section.signature_start);
        let sig = text
            .get(section.signature_start..section.header_end)
            .unwrap_or_default();
        let in_secret = secret_docs.iter().any(|&(s, e)| (s..e).contains(&line));
        let allowed_in_secret = || {
            let mut lines = sig.lines().filter(|l| !l.trim().is_empty());
            let first = yaml_strip_line_prefixes(lines.next().unwrap_or_default());
            lines.next().is_none()
                && yaml_mapping_key(first).is_some_and(|(key, value)| {
                    let clean = yaml_clean_scalar(value);
                    matches!(key, "apiVersion" | "kind")
                        && !clean.is_empty()
                        && clean
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/' | b'-'))
                })
        };
        let hide = if in_secret {
            !allowed_in_secret()
        } else {
            yaml_signature_is_sensitive(sig)
        };
        if hide {
            section.header_end = section.signature_start;
        }
    }
}

/// Strip a leading UTF-8 BOM, document marker (`--- `), and sequence dashes (`- `).
fn yaml_strip_line_prefixes(line: &str) -> &str {
    let mut t = line.trim_start_matches('\u{feff}').trim();
    if let Some(rest) = t.strip_prefix("---")
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        t = rest.trim_start();
    }
    while let Some(rest) = t.strip_prefix('-')
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        t = rest.trim_start();
    }
    t
}

/// Token patterns matching `redact.rs` so no API key, private key, JWT, or auth header
/// can leak via a YAML outline signature or text-page fallback line.
static YAML_SECRET_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"-----BEGIN[ A-Z0-9_-]{0,40}PRIVATE KEY",
        r"|LS0tLS1CRUdJTi[A-Za-z0-9+/]{20,}",
        r"|\b(?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16}\b",
        r"|\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{22,})\b",
        r"|\bgl(?:pat|dt|rt|ptt)-[A-Za-z0-9_-]{16,}\b",
        r"|\bxox[abposre]-[A-Za-z0-9-]{10,}\b|\bxapp-\d-[A-Za-z0-9-]{10,}\b|hooks\.slack\.com/",
        r"|\b[rs]k_(?:live|test|prod)_[A-Za-z0-9]{10,}\b",
        r"|\bsk-(?:ant-|proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}\b",
        r"|\bAIza[A-Za-z0-9_-]{30,}\b",
        r"|\bnpm_[A-Za-z0-9]{30,}\b",
        r"|pypi-AgEIcHlwaS5vcmc",
        r"|\bhf_[A-Za-z]{30,}\b",
        r"|\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
        r"|(?i)\b(?:bearer|basic|digest)\s+[A-Za-z0-9._~+/=-]{8,}",
    ))
    .expect("yaml secret token pattern")
});

fn yaml_is_secret_data_key(key: &str) -> bool {
    matches!(key, "data" | "stringData" | "binaryData" | "encryptedData")
}

fn yaml_text_names_credential(lower: &str) -> bool {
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
    if SUBSTRINGS.iter().any(|word| lower.contains(word)) {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| {
            matches!(
                part,
                "pass" | "pwd" | "creds" | "cred" | "cookie" | "jwt" | "dsn"
            )
        })
}

fn yaml_key_names_credential(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    key.eq_ignore_ascii_case("authorization")
        || yaml_text_names_credential(&lower)
        || yaml_key_words(key).iter().any(|word| {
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

/// The lowercased words of a key, split at punctuation, where case changes in
/// `masterKey`, before an acronym's last capital in `HMACKey`, and around digits in
/// `aes256Key`. `keyboardLayout` holds no `key` word, so it stays a name.
fn yaml_key_words(key: &str) -> Vec<String> {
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

fn yaml_key_is_escaped(raw_line: &str, key: &str) -> bool {
    yaml_strip_node_props(yaml_strip_line_prefixes(raw_line)).starts_with('"') && key.contains('\\')
}

fn yaml_has_credential_url(value: &str) -> bool {
    // `scheme://user:pass@host`
    value.split("://").skip(1).any(|rest| {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        authority.contains('@')
    })
}

/// Detect `ENV_KEY=value` lines (such as Compose `environment:` list items) whose LHS
/// names a secret/key/auth variable and whose RHS is non-empty.
fn yaml_env_assignment_is_sensitive(line: &str) -> bool {
    let clean = unquote(strip_yaml_comment(line).trim()).trim();
    let Some((lhs, rhs)) = clean.split_once('=') else {
        return false;
    };
    let lhs = lhs.trim();
    let rhs = rhs.trim();
    if lhs.is_empty()
        || rhs.is_empty()
        || !lhs
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return false;
    }
    yaml_key_names_credential(lhs)
}

fn yaml_value_is_sensitive(value: &str) -> bool {
    if YAML_SECRET_TOKEN.is_match(value) || yaml_has_credential_url(value) {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    yaml_text_names_credential(&lower) || yaml_env_assignment_is_sensitive(value)
}

/// Whether a line of plain text taken as a label could show a credential: a run's
/// redaction would find one, it holds a token shape or a URL with a password, or
/// it assigns a value to a one-word key that names a credential, as in
/// `API_TOKEN=…` or `password: …`. Prose that only mentions a token keeps its label.
pub(crate) fn line_may_show_credential(line: &str) -> bool {
    if justless_core::redact::finds_secret(line)
        || YAML_SECRET_TOKEN.is_match(line)
        || yaml_has_credential_url(line)
    {
        return true;
    }
    let clean = line.trim();
    let clean = clean.strip_prefix("export ").unwrap_or(clean).trim_start();
    let Some(at) = clean.find(['=', ':']) else {
        return false;
    };
    let key = clean[..at].trim().trim_matches(['"', '\'']);
    let value = clean[at + 1..].trim();
    !key.is_empty()
        && !value.is_empty()
        && !key.contains(char::is_whitespace)
        && yaml_key_names_credential(key)
}

/// Whether the signature `sig` of an assignment to `key` in JSON, HCL or Nix could
/// show a credential, by the rules that hide YAML mapping values.
pub(crate) fn assignment_is_sensitive(key: &str, sig: &str) -> bool {
    yaml_key_names_credential(key)
        || yaml_value_is_sensitive(sig)
        || justless_core::redact::finds_secret(sig)
}

/// Whether an HCL assignment's signature could show a credential: by its own key
/// and text, as [`assignment_is_sensitive`] judges them, or by a key inside an
/// inline object, as in `conn = { url = "…", pw = "…" }`.
pub(crate) fn hcl_assignment_is_sensitive(key: &str, sig: &str) -> bool {
    static NESTED_KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"["']?([A-Za-z_][A-Za-z0-9_.-]*)["']?\s*[=:]"#).expect("valid pattern")
    });
    assignment_is_sensitive(key, sig)
        || NESTED_KEY
            .captures_iter(sig)
            .any(|found| yaml_key_names_credential(&found[1]))
}

/// Drop the signatures, such as a Makefile variable line or an XML start tag with
/// its attributes, that could show a credential. Names and byte ranges stay.
fn hide_sensitive_signatures(text: &str, mut sections: Vec<Section>) -> Vec<Section> {
    for section in &mut sections {
        let sig = text
            .get(section.signature_start..section.header_end)
            .unwrap_or_default();
        if yaml_value_is_sensitive(sig) || justless_core::redact::finds_secret(sig) {
            section.header_end = section.signature_start;
        }
    }
    sections
}

/// Extract a single-line non-flow, non-block, non-sensitive YAML scalar value safe to
/// include in an outline label (`Section.name`).
fn yaml_safe_scalar(raw: &str) -> Option<&str> {
    if yaml_is_block_scalar_indicator(raw) {
        return None;
    }
    let stripped = yaml_strip_node_props(strip_yaml_comment(raw).trim());
    if stripped.starts_with(['{', '[']) {
        return None;
    }
    let clean = yaml_clean_scalar(stripped);
    (!clean.is_empty()
        && !yaml_value_is_sensitive(clean)
        && !justless_core::redact::finds_secret(clean))
    .then_some(clean)
}

fn yaml_signature_is_sensitive(sig: &str) -> bool {
    if justless_core::redact::finds_secret(sig) {
        return true;
    }
    for raw in sig.lines() {
        let line = yaml_strip_line_prefixes(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let stripped_line = yaml_strip_node_props(line);
        if stripped_line.starts_with(['{', '[']) {
            return true;
        }
        if let Some((key, value)) = yaml_mapping_key(line) {
            let stripped_val = yaml_strip_node_props(strip_yaml_comment(value).trim());
            if stripped_val.starts_with(['{', '['])
                || yaml_is_secret_data_key(key)
                || (stripped_line.starts_with('"')
                    && key.contains('\\')
                    && !stripped_val.is_empty())
                || yaml_key_names_credential(key)
                || yaml_value_is_sensitive(value)
            {
                return true;
            }
        } else if yaml_value_is_sensitive(line) {
            return true;
        }
    }
    false
}

fn yaml_kind_is_secret(value: &str) -> bool {
    // Aliases (`*k`), block/flow indicators, unterminated tags, or escaped quoted kinds
    // (`"Sec\u0072et"`) fail closed.
    if value.starts_with(['*', '|', '>', '{', '[', '!', '&']) || value.contains('\\') {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    lower.ends_with("secret") || lower.ends_with("secretlist")
}

fn yaml_clean_kind_scalar(raw: &str) -> &str {
    let stripped = yaml_strip_node_props(strip_yaml_comment(raw).trim());
    let trimmed = stripped
        .trim_end_matches(|c: char| matches!(c, ',' | '}' | ']') || c.is_ascii_whitespace());
    unquote(trimmed).trim()
}

/// Whether `s` contains an unclosed double-quoted scalar ending with an unescaped
/// trailing `\` (YAML escaped line break), which can split `"kind"` across lines.
fn yaml_has_unclosed_backslash_quote(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(b'"') => {
                if b == b'\\' {
                    if i + 1 >= bytes.len() {
                        return true;
                    }
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    quote = None;
                }
            }
            _ => match b {
                b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => break,
                b'"' | b'\''
                    if i == 0
                        || matches!(bytes[i - 1], b' ' | b'\t' | b'{' | b'[' | b',' | b':') =>
                {
                    quote = Some(b);
                }
                _ => {}
            },
        }
        i += 1;
    }
    false
}

/// Whether the YAML document in `start..end` declares a Secret-like `kind`
/// anywhere: at the top level, inside `List` items, on the line after `kind:`,
/// on a `---` line, via an explicit `?` key, or inside a flow collection. Raw
/// lines are scanned (block scalars included), so an embedded manifest also
/// counts: this fails closed.
fn yaml_doc_is_secret(text: &str, line_starts: &[usize], start: usize, end: usize) -> bool {
    let mut pending_kind = false;
    let mut first_content = true;
    let mut flow_doc = false;
    let mut quoted: Option<u8> = None;
    let mut flow_depth = 0usize;
    let mut block_indent: Option<isize> = None;
    let mut pending_block_parent: Option<usize> = None;
    for idx in start..end {
        let raw = line_text(text, line_starts, idx);
        let t = yaml_strip_line_prefixes(raw);
        let indent = raw
            .bytes()
            .take_while(|&b| matches!(b, b' ' | b'\t'))
            .count();
        let trimmed = raw.trim();
        let in_block = if quoted.is_some() || flow_depth > 0 {
            false
        } else if let Some(parent) = block_indent {
            if !trimmed.is_empty() && (indent as isize) <= parent {
                block_indent = None;
                false
            } else {
                true
            }
        } else {
            false
        };
        if t.is_empty() || (quoted.is_none() && t.starts_with('#')) {
            continue;
        }
        let stripped_t = yaml_strip_node_props(t);
        if first_content {
            first_content = false;
            flow_doc = stripped_t.starts_with(['{', '[']);
        }
        // Explicit `?` mapping keys (`? kind\n: Secret`) and `\`-continued double-quoted
        // strings (`"ki\\\nnd": Secret`) cannot be screened line by line.
        if stripped_t == "?"
            || stripped_t.starts_with("? ")
            || stripped_t.starts_with("?\t")
            || (quoted.is_none() && yaml_has_unclosed_backslash_quote(stripped_t))
        {
            return true;
        }
        let in_flow = flow_doc || flow_depth > 0 || t.contains(['{', '[']);
        let flow_tail = if in_flow {
            let entry = stripped_t
                .rsplit([',', '{', '['])
                .next()
                .unwrap_or_default()
                .trim_start();
            yaml_strip_node_props(entry)
        } else {
            ""
        };
        if in_flow
            && (flow_tail == "?"
                || flow_tail.starts_with("? ")
                || flow_tail.starts_with("?\t")
                || stripped_t.starts_with(':'))
        {
            return true;
        }
        if std::mem::take(&mut pending_kind) {
            let clean = yaml_clean_kind_scalar(t);
            if clean.is_empty() && t.starts_with(['!', '&']) {
                pending_kind = true;
            } else if yaml_kind_is_secret(clean) {
                return true;
            }
        }
        let mut check_mapping = |key_src: &str, (key, value): (&str, &str)| -> bool {
            let may_be_kind = key.eq_ignore_ascii_case("kind")
                || (key_src.starts_with('"') && key.contains('\\'))
                || key_src.starts_with('*');
            if may_be_kind {
                let clean = yaml_clean_kind_scalar(value);
                if clean.is_empty() {
                    pending_kind = true;
                } else if yaml_kind_is_secret(clean) {
                    return true;
                }
            }
            false
        };
        if let Some(kv) = yaml_mapping_key(t)
            && check_mapping(stripped_t, kv)
        {
            return true;
        }
        if in_flow
            && let Some(kv) = yaml_mapping_key(flow_tail)
            && check_mapping(flow_tail, kv)
        {
            return true;
        }
        let lower = t.to_ascii_lowercase();
        if in_flow
            && ((lower.contains("kind") && (lower.contains("secret") || t.contains('*')))
                || t.contains("\\u")
                || t.contains("\\U")
                || t.contains("\\x"))
        {
            return true;
        }
        if quoted.is_some() || flow_depth > 0 {
            advance_yaml_flow_and_quote(raw, &mut quoted, Some(&mut flow_depth));
        } else if !in_block {
            if indent == 0 && pending_block_parent.is_none() && yaml_is_block_scalar_indicator(t) {
                block_indent = Some(-1);
            } else if let Some(parent) =
                yaml_block_scalar_step(indent, trimmed, &mut pending_block_parent)
            {
                block_indent = Some(parent as isize);
            } else {
                advance_yaml_flow_and_quote(raw, &mut quoted, Some(&mut flow_depth));
            }
        }
    }
    false
}

/// Strip leading YAML node properties (`&anchor`, `!tag`, `!!str`, `!<verbatim>`).
fn yaml_strip_node_props(raw: &str) -> &str {
    let mut rest = raw.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix("!<") {
            let Some(end) = after.find('>') else {
                break;
            };
            rest = after[end + 1..].trim_start();
        } else if rest.starts_with(['&', '!']) {
            let end = rest.find([' ', '\t', ',', ']', '}']).unwrap_or(rest.len());
            if rest
                .as_bytes()
                .get(end)
                .is_some_and(|b| matches!(b, b',' | b']' | b'}'))
            {
                rest = &rest[end..];
                break;
            }
            rest = rest[end..].trim_start();
        } else {
            break;
        }
    }
    rest
}

fn yaml_structured_sections(
    file: &str,
    text: &str,
    line_starts: &[usize],
    docs: &[(usize, usize)],
) -> Vec<Section> {
    let docs = docs.to_vec();
    if docs.len() >= 2 {
        if let Some(k8s) = k8s_multi_doc_sections(text, line_starts, &docs) {
            return k8s;
        }
        return yaml_multi_doc_sections(text, line_starts, &docs);
    }
    let (start, end) = docs.first().copied().unwrap_or((0, line_starts.len()));
    if let Some(openapi) = openapi_yaml_sections(text, line_starts, start, end) {
        return openapi;
    }
    if let Some(asyncapi) = asyncapi_yaml_sections(text, line_starts, start, end) {
        return asyncapi;
    }
    if is_github_workflow_path(file)
        && let Some(workflow) = github_actions_yaml_sections(text, line_starts, start, end)
    {
        return workflow;
    }
    if is_gitlab_ci_path(file)
        && let Some(gitlab) = gitlab_ci_yaml_sections(text, line_starts, start, end)
    {
        return gitlab;
    }
    if let Some(compose) = docker_compose_yaml_sections(file, text, line_starts, start, end) {
        return compose;
    }
    if let Some(k8s) = k8s_single_doc_sections(text, line_starts, start, end) {
        return k8s;
    }
    yaml_single_doc_sections(text, line_starts, start, end, None)
}

fn yaml_line<'a>(text: &'a str, line_starts: &[usize], idx: usize) -> &'a str {
    let raw = line_text(text, line_starts, idx);
    if idx == 0 {
        raw.strip_prefix('\u{feff}').unwrap_or(raw)
    } else {
        raw
    }
}

/// Whether a trimmed line is a bare `---` separator (or `---` followed only by
/// whitespace or a `#` comment) with no inline document content on the same line.
fn yaml_is_bare_doc_sep(trimmed: &str) -> bool {
    if trimmed == "---" {
        return true;
    }
    trimmed
        .strip_prefix("--- ")
        .or_else(|| trimmed.strip_prefix("---\t"))
        .is_some_and(|after| {
            let rest = after.trim();
            rest.is_empty() || rest.starts_with('#')
        })
}

fn split_yaml_docs(text: &str, line_starts: &[usize]) -> Vec<(usize, usize)> {
    let mut markers = Vec::new();
    let mut block_indent: Option<usize> = None;
    let mut pending_block_parent: Option<usize> = None;
    let mut quoted: Option<u8> = None;

    for idx in 0..line_starts.len() {
        let line = yaml_line(text, line_starts, idx);
        let trimmed = line.trim();
        if quoted.is_some() {
            advance_yaml_flow_and_quote(trimmed, &mut quoted, None);
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if let Some(parent) = block_indent {
            if !trimmed.is_empty() && indent <= parent {
                block_indent = None;
            } else {
                continue;
            }
        }
        if indent == 0
            && (trimmed == "---" || trimmed.starts_with("--- ") || trimmed.starts_with("---\t"))
        {
            pending_block_parent = None;
            markers.push(idx);
            if let Some(after) = trimmed
                .strip_prefix("--- ")
                .or_else(|| trimmed.strip_prefix("---\t"))
            {
                let rest = after.trim();
                if !rest.is_empty() && !rest.starts_with('#') {
                    advance_yaml_flow_and_quote(rest, &mut quoted, None);
                }
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(parent) = yaml_block_scalar_step(indent, trimmed, &mut pending_block_parent) {
            block_indent = Some(parent);
        } else {
            advance_yaml_flow_and_quote(trimmed, &mut quoted, None);
        }
    }

    if markers.is_empty() {
        return vec![(0, line_starts.len())];
    }

    let has_content = |a: usize, b: usize| {
        (a..b).any(|i| {
            let t = yaml_line(text, line_starts, i).trim();
            !t.is_empty()
                && !t.starts_with('#')
                && !t.starts_with('%')
                && !yaml_is_bare_doc_sep(t)
                && t != "..."
                && !is_helm_directive_line(t)
        })
    };

    let mut docs = Vec::new();
    if markers[0] > 0 && has_content(0, markers[0]) {
        docs.push((0, markers[0]));
    }
    for (pos, &start) in markers.iter().enumerate() {
        let end = markers.get(pos + 1).copied().unwrap_or(line_starts.len());
        if has_content(start, end) {
            docs.push((start, end));
        }
    }
    docs
}

/// A line that is only a Helm/Go template action (`{{- if .Values.x }}`).
fn is_helm_directive_line(trimmed: &str) -> bool {
    trimmed.starts_with("{{") && trimmed.ends_with("}}")
}

fn yaml_multi_doc_sections(
    text: &str,
    line_starts: &[usize],
    docs: &[(usize, usize)],
) -> Vec<Section> {
    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    for (idx, &(start, end)) in docs.iter().enumerate() {
        let label = yaml_doc_label(text, line_starts, start, end)
            .unwrap_or_else(|| format!("doc-{}", idx + 1));
        let sig_line = (start..end)
            .find(|&i| {
                let t = line_text(text, line_starts, i)
                    .trim_start_matches('\u{feff}')
                    .trim();
                !t.is_empty() && !t.starts_with('#') && !yaml_is_bare_doc_sep(t)
            })
            .unwrap_or(start);
        out.push(Section {
            name: label.clone(),
            kind: "document",
            bytes: offset(start)..offset(end),
            signature_start: offset(sig_line),
            header_end: offset(sig_line + 1),
        });
        if end.saturating_sub(start) >= 20 && !yaml_doc_is_secret(text, line_starts, start, end) {
            let children = yaml_single_doc_sections(text, line_starts, start, end, Some(&label));
            for child in children {
                let span = line_of(line_starts, child.bytes.end.saturating_sub(1))
                    .saturating_sub(line_of(line_starts, child.bytes.start))
                    + 1;
                if span >= 4 {
                    out.push(child);
                }
            }
        }
    }
    out
}

fn yaml_doc_label(text: &str, line_starts: &[usize], start: usize, end: usize) -> Option<String> {
    let mut kind: Option<String> = None;
    let mut meta_name: Option<String> = None;
    let mut top_name: Option<String> = None;
    let mut in_metadata = false;
    let mut meta_indent: Option<usize> = None;

    yaml_visit_lines(text, line_starts, start, end, |_, indent, trimmed| {
        if indent == 0 {
            in_metadata = false;
            meta_indent = None;
            if let Some((k, v)) = yaml_mapping_key(trimmed) {
                let stripped = yaml_strip_node_props(strip_yaml_comment(v).trim());
                let clean = yaml_clean_scalar(stripped);
                match k {
                    "kind"
                        if !clean.is_empty()
                            && !stripped.starts_with(['{', '['])
                            && !yaml_is_block_scalar_indicator(v) =>
                    {
                        kind = Some(clean.to_owned());
                    }
                    "name" => {
                        if let Some(safe) = yaml_safe_scalar(v) {
                            top_name = Some(safe.to_owned());
                        }
                    }
                    "metadata" => {
                        in_metadata = true;
                        if let Some(entries) = yaml_flow_mapping_entries(v)
                            && let Some((_, name)) = entries.iter().find(|(k, _)| *k == "name")
                            && let Some(safe) = yaml_safe_scalar(name)
                        {
                            meta_name = Some(safe.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        } else if in_metadata {
            let target = *meta_indent.get_or_insert(indent);
            if indent == target
                && let Some(("name", v)) = yaml_mapping_key(trimmed)
                && let Some(safe) = yaml_safe_scalar(v)
            {
                meta_name = Some(safe.to_owned());
            }
        }
        true
    });
    match (kind, meta_name, top_name) {
        (Some(k), Some(n), _) => Some(format!("{k}/{n}")),
        (Some(k), None, _) => Some(k),
        (None, _, Some(n)) => Some(n),
        _ => None,
    }
}

fn yaml_single_doc_sections(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
    prefix: Option<&str>,
) -> Vec<Section> {
    let top_keys = yaml_keys_at_indent(text, line_starts, start, end, 0);
    if top_keys.is_empty() {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    let secret_doc = yaml_doc_is_secret(text, line_starts, start, end);

    for (pos, (first, key)) in top_keys.iter().enumerate() {
        let next = top_keys.get(pos + 1).map_or(end, |k| k.0);
        let full_name = match prefix {
            Some(p) => format!("{p}.{key}"),
            None => key.clone(),
        };
        let raw_line = line_text(text, line_starts, *first);
        let key_escaped = yaml_key_is_escaped(raw_line, key);
        let has_inline_value = !key_escaped
            && yaml_mapping_key(raw_line.trim()).is_some_and(|(_, rest)| !rest.is_empty());
        out.push(Section {
            name: full_name.clone(),
            kind: if prefix.is_some() { "section" } else { "key" },
            bytes: offset(*first)..offset(next),
            signature_start: offset(*first),
            header_end: if has_inline_value {
                offset(*first + 1)
            } else {
                offset(*first)
            },
        });

        // Expand nested mapping sections (such as GitHub Actions `jobs.*`,
        // docker-compose `services.*`, or OpenAPI `paths.*`) when they hold
        // real multi-line subsections rather than a flat scalar map. Never
        // expand Secret documents, Secret-style data maps, escaped quoted keys
        // (such as `"da\x74a"`), or Compose `secrets`.
        if prefix.is_none()
            && !secret_doc
            && !key_escaped
            && !yaml_is_secret_data_key(key)
            && key != "secrets"
            && next.saturating_sub(*first) >= 10
            && let Some(child_indent) = yaml_first_child_indent(text, line_starts, *first + 1, next)
        {
            let children = yaml_keys_at_indent(text, line_starts, *first + 1, next, child_indent);
            if should_expand_children(children.len(), next, &children) {
                for (cpos, (cfirst, ckey)) in children.iter().enumerate() {
                    let cnext = children.get(cpos + 1).map_or(next, |c| c.0);
                    let child_raw = line_text(text, line_starts, *cfirst);
                    let child_has_value = !yaml_key_is_escaped(child_raw, ckey)
                        && yaml_mapping_key(child_raw.trim())
                            .is_some_and(|(_, rest)| !rest.is_empty());
                    out.push(Section {
                        name: format!("{full_name}.{ckey}"),
                        kind: "section",
                        bytes: offset(*cfirst)..offset(cnext),
                        signature_start: offset(*cfirst),
                        header_end: if child_has_value {
                            offset(*cfirst + 1)
                        } else {
                            offset(*cfirst)
                        },
                    });
                }
            }
        }
    }

    if prefix.is_none() && out.len() < 2 {
        return Vec::new();
    }
    out
}

/// The section of the YAML key `name` on line `first`, which runs to line
/// `next`, with the key's line as its header when the key has an inline value.
fn yaml_key_section(
    text: &str,
    line_starts: &[usize],
    name: String,
    kind: &'static str,
    first: usize,
    next: usize,
) -> Section {
    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let has_inline_value = yaml_mapping_key(line_text(text, line_starts, first).trim())
        .is_some_and(|(_, rest)| !rest.is_empty());
    Section {
        name,
        kind,
        bytes: offset(first)..offset(next),
        signature_start: offset(first),
        header_end: if has_inline_value {
            offset(first + 1)
        } else {
            offset(first)
        },
    }
}

/// Adds a `KEY.CHILD` section for each child key of the YAML mapping `key` on
/// lines `first..next`, when it spans 10 or more lines of real subsections.
fn yaml_child_sections(
    text: &str,
    line_starts: &[usize],
    key: &str,
    first: usize,
    next: usize,
    out: &mut Vec<Section>,
) {
    if next.saturating_sub(first) >= 10
        && let Some(child_indent) = yaml_first_child_indent(text, line_starts, first + 1, next)
    {
        let children = yaml_keys_at_indent(text, line_starts, first + 1, next, child_indent);
        if should_expand_children(children.len(), next, &children) {
            for (cpos, (cfirst, ckey)) in children.iter().enumerate() {
                let cnext = children.get(cpos + 1).map_or(next, |c| c.0);
                let name = format!("{key}.{ckey}");
                let section = yaml_key_section(text, line_starts, name, "section", *cfirst, cnext);
                out.push(section);
            }
        }
    }
}

fn should_expand_children(count: usize, parent_end: usize, children: &[(usize, String)]) -> bool {
    if !(2..=64).contains(&count) {
        return false;
    }
    let mut multiline = 0;
    let mut any_large = false;
    for (pos, (first, _)) in children.iter().enumerate() {
        let next = children.get(pos + 1).map_or(parent_end, |c| c.0);
        let span = next.saturating_sub(*first);
        if span >= 2 {
            multiline += 1;
        }
        if span >= 4 {
            any_large = true;
        }
    }
    multiline >= 2 || any_large
}

fn yaml_first_child_indent(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Option<usize> {
    for idx in start..end {
        let line = yaml_line(text, line_starts, idx);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        return (indent > 0 && trimmed != "-" && !trimmed.starts_with("- ")).then_some(indent);
    }
    None
}

fn yaml_keys_at_indent(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
    target_indent: usize,
) -> Vec<(usize, String)> {
    let mut keys = Vec::new();
    yaml_visit_lines(text, line_starts, start, end, |idx, indent, trimmed| {
        if indent == target_indent
            && let Some((key, _)) = yaml_mapping_key(trimmed)
        {
            keys.push((idx, key.to_owned()));
        }
        true
    });
    keys
}

fn yaml_mapping_key(trimmed: &str) -> Option<(&str, &str)> {
    let trimmed = yaml_strip_node_props(trimmed.trim_start_matches('\u{feff}').trim());
    if trimmed.starts_with(['#', '-', '?', '{', '[']) || trimmed == "---" || trimmed == "..." {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut just_closed_quote = false;
    let mut idx = 0;
    while idx < bytes.len() {
        let b = bytes[idx];
        match quote {
            Some(b'"') => {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    quote = None;
                    just_closed_quote = true;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    if bytes.get(idx + 1) == Some(&b'\'') {
                        idx += 1;
                    } else {
                        quote = None;
                        just_closed_quote = true;
                    }
                }
            }
            Some(_) => {}
            None => match b {
                b'"' | b'\'' if idx == 0 => quote = Some(b),
                b' ' | b'\t' => {}
                b':' => {
                    let next = bytes.get(idx + 1).copied();
                    if just_closed_quote || matches!(next, None | Some(b' ' | b'\t')) {
                        let key = unquote(&trimmed[..idx]);
                        if key.is_empty() {
                            return None;
                        }
                        let rest = trimmed[idx + 1..].trim();
                        return Some((key, rest));
                    }
                    just_closed_quote = false;
                }
                _ => just_closed_quote = false,
            },
        }
        idx += 1;
    }
    None
}

fn strip_yaml_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(b'"') => {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 1;
                    } else {
                        quote = None;
                    }
                }
            }
            Some(_) => {}
            None => match b {
                b'"' | b'\'' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    quote = Some(b);
                }
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    return raw[..i].trim_end();
                }
                _ => {}
            },
        }
        i += 1;
    }
    raw.trim_end()
}

fn yaml_clean_scalar(raw: &str) -> &str {
    unquote(strip_yaml_comment(raw).trim()).trim()
}

/// Split the inside of a flow collection at its top-level commas, honoring
/// quotes and nested `{}`/`[]`.
fn split_flow_top_level(inner: &str) -> Vec<&str> {
    let bytes = inner.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 1;
                } else if b == b'"' {
                    quote = None;
                }
            }
            Some(q) => {
                if b == q {
                    if bytes.get(i + 1) == Some(&q) {
                        i += 1;
                    } else {
                        quote = None;
                    }
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    parts.push(inner[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            },
        }
        i += 1;
    }
    let tail = inner.get(start..).unwrap_or_default().trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts.retain(|p| !p.is_empty());
    parts
}

/// The `(key, value)` entries of a one-line flow mapping such as
/// `{name: x, "namespace": "y"}`, or `None` when `raw` is not one.
fn yaml_flow_mapping_entries(raw: &str) -> Option<Vec<(&str, &str)>> {
    let clean = yaml_strip_node_props(strip_yaml_comment(raw).trim());
    let inner = clean.strip_prefix('{')?.strip_suffix('}')?;
    let mut entries = Vec::new();
    for item in split_flow_top_level(inner) {
        let (key, value) = if let Some(q @ ('"' | '\'')) = item.chars().next() {
            let close = item[1..].find(q)? + 1;
            let rest = item[close + 1..].trim_start().strip_prefix(':')?;
            (&item[1..close], rest.trim())
        } else {
            let colon = item.find(':')?;
            (item[..colon].trim(), item[colon + 1..].trim())
        };
        if !key.is_empty() {
            entries.push((key, value));
        }
    }
    Some(entries)
}

fn yaml_is_block_scalar_indicator(raw: &str) -> bool {
    let clean = yaml_strip_node_props(strip_yaml_comment(raw).trim());
    let Some(tail) = clean.strip_prefix(['|', '>']) else {
        return false;
    };
    let mut saw_chomp = false;
    let mut saw_indent = false;
    for b in tail.bytes() {
        match b {
            b'+' | b'-' if !saw_chomp => saw_chomp = true,
            b'1'..=b'9' if !saw_indent => saw_indent = true,
            _ => return false,
        }
    }
    true
}

fn yaml_block_scalar_parent_indent(indent: usize, trimmed: &str) -> Option<usize> {
    yaml_block_scalar_step(indent, trimmed, &mut None)
}

/// Detect a YAML block scalar header (`key: |`, `- |`, `- key: >`, or standalone
/// next-line `|`/`>` after a bare `key:`/`-`) while updating `pending_parent`.
fn yaml_block_scalar_step(
    indent: usize,
    trimmed: &str,
    pending_parent: &mut Option<usize>,
) -> Option<usize> {
    let mut content = trimmed;
    let mut last_dash_col = indent;
    let mut saw_dash = false;
    while let Some(rest) = content
        .strip_prefix("- ")
        .or_else(|| content.strip_prefix("-\t"))
    {
        last_dash_col = indent + (trimmed.len() - content.len());
        content = rest.trim_start_matches([' ', '\t']);
        saw_dash = true;
    }
    let key_col = indent + (trimmed.len() - content.len());

    if let Some((_, rest)) = yaml_mapping_key(content) {
        if yaml_is_block_scalar_indicator(rest) {
            *pending_parent = None;
            return Some(key_col);
        }
        let clean = yaml_strip_node_props(strip_yaml_comment(rest).trim());
        *pending_parent = clean.is_empty().then_some(key_col);
        return None;
    }
    if yaml_is_block_scalar_indicator(content) {
        let base = if saw_dash {
            *pending_parent = None;
            last_dash_col
        } else {
            pending_parent
                .take()
                .filter(|&p| p < indent)
                .unwrap_or(indent)
        };
        return Some(base);
    }
    if content == "-" {
        *pending_parent = Some(key_col);
    } else if yaml_strip_node_props(strip_yaml_comment(content).trim()).is_empty() {
        if saw_dash {
            *pending_parent = Some(last_dash_col);
        }
    } else {
        *pending_parent = None;
    }
    None
}

/// Advance multiline YAML quote (and optionally `{...}`/`[...]` flow) nesting across `line`,
/// opening quotes/flows only at token starts (not mid-plain-scalar, e.g. `summary: Alice's API`).
fn advance_yaml_flow_and_quote(
    line: &str,
    quote: &mut Option<u8>,
    mut flow_depth: Option<&mut usize>,
) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut expect_token = quote.is_none();
    let mut just_closed_quote = false;
    let mut saw_block_colon = false;
    let mut local_flow = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        match *quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    *quote = None;
                    expect_token = false;
                    just_closed_quote = true;
                }
                i += 1;
            }
            Some(b'\'') => {
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    *quote = None;
                    expect_token = false;
                    just_closed_quote = true;
                }
                i += 1;
            }
            _ => {
                if b == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
                    break;
                }
                if matches!(b, b' ' | b'\t') {
                    i += 1;
                    continue;
                }
                if expect_token && matches!(b, b'!' | b'&') {
                    let next_i = line.len() - yaml_strip_node_props(&line[i..]).len();
                    if next_i > i {
                        i = next_i;
                        continue;
                    }
                }
                if expect_token && matches!(b, b'"' | b'\'') {
                    *quote = Some(b);
                    expect_token = false;
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                let depth = flow_depth.as_deref().copied().unwrap_or(local_flow);
                if (depth > 0 || expect_token) && matches!(b, b'{' | b'[') {
                    if let Some(d) = flow_depth.as_deref_mut() {
                        *d += 1;
                    } else {
                        local_flow += 1;
                    }
                    expect_token = true;
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                if depth > 0 && matches!(b, b'}' | b']') {
                    if let Some(d) = flow_depth.as_deref_mut() {
                        *d -= 1;
                    } else {
                        local_flow -= 1;
                    }
                    expect_token = false;
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                if depth > 0 && b == b',' {
                    expect_token = true;
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                if b == b':' {
                    let next_sep = if depth > 0 {
                        bytes
                            .get(i + 1)
                            .is_none_or(|&n| matches!(n, b' ' | b'\t' | b',' | b']' | b'}'))
                    } else {
                        !saw_block_colon
                            && bytes.get(i + 1).is_none_or(|&n| matches!(n, b' ' | b'\t'))
                    };
                    if just_closed_quote || next_sep {
                        if depth == 0 {
                            saw_block_colon = true;
                        }
                        expect_token = true;
                        just_closed_quote = false;
                        i += 1;
                        continue;
                    }
                }
                if depth == 0
                    && expect_token
                    && matches!(b, b'-' | b'?')
                    && bytes.get(i + 1).is_none_or(|&n| matches!(n, b' ' | b'\t'))
                {
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                expect_token = false;
                just_closed_quote = false;
                i += 1;
            }
        }
    }
}

/// Visit non-comment YAML content lines in `start..end` while skipping block
/// scalars (`|`/`>`) and multiline quoted scalars. Returns `true` if a quoted
/// scalar remains unclosed at the end of the range.
fn yaml_visit_lines(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
    mut visit: impl FnMut(usize, usize, &str) -> bool,
) -> bool {
    let mut block_indent: Option<usize> = None;
    let mut pending_block_parent: Option<usize> = None;
    let mut quoted: Option<u8> = None;
    for idx in start..end {
        let line = yaml_line(text, line_starts, idx);
        let trimmed = line.trim();
        if quoted.is_some() {
            advance_yaml_flow_and_quote(trimmed, &mut quoted, None);
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if let Some(parent) = block_indent {
            if !trimmed.is_empty() && indent <= parent {
                block_indent = None;
            } else {
                continue;
            }
        }
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || (indent == 0
                && (trimmed == "---"
                    || trimmed.starts_with("--- ")
                    || trimmed.starts_with("---\t")))
            || trimmed == "..."
        {
            if indent == 0 && (trimmed.starts_with("---") || trimmed == "...") {
                pending_block_parent = None;
            }
            continue;
        }
        if !visit(idx, indent, trimmed) {
            break;
        }
        if let Some(parent) = yaml_block_scalar_step(indent, trimmed, &mut pending_block_parent) {
            block_indent = Some(parent);
        } else {
            advance_yaml_flow_and_quote(trimmed, &mut quoted, None);
        }
    }
    quoted.is_some()
}

fn yaml_has_unclosed_quote(text: &str, line_starts: &[usize], start: usize, end: usize) -> bool {
    yaml_visit_lines(text, line_starts, start, end, |_, _, _| true)
}

fn is_github_workflow_path(file: &str) -> bool {
    let normalized = file.replace('\\', "/").to_ascii_lowercase();
    (normalized.starts_with(".github/workflows/") || normalized.contains("/.github/workflows/"))
        && (normalized.ends_with(".yml") || normalized.ends_with(".yaml"))
}

fn is_gitlab_ci_path(file: &str) -> bool {
    let normalized = file.replace('\\', "/").to_ascii_lowercase();
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    matches!(base, ".gitlab-ci.yml" | ".gitlab-ci.yaml")
        || base.ends_with(".gitlab-ci.yml")
        || base.ends_with(".gitlab-ci.yaml")
        || ((normalized.starts_with(".gitlab/ci/") || normalized.contains("/.gitlab/ci/"))
            && (normalized.ends_with(".yml") || normalized.ends_with(".yaml")))
}

fn yaml_block_sequence_scalars(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Vec<String> {
    let mut seq_indent: Option<usize> = None;
    for idx in start..end {
        let line = yaml_line(text, line_starts, idx);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent > 0 && (trimmed.starts_with("- ") || trimmed.starts_with("-\t")) {
            seq_indent = Some(indent);
        }
        break;
    }
    let Some(seq_indent) = seq_indent else {
        return Vec::new();
    };
    let mut items = Vec::new();
    yaml_visit_lines(text, line_starts, start, end, |_, indent, trimmed| {
        if indent == seq_indent
            && let Some(rest) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("-\t"))
        {
            let body = rest.trim_start();
            if yaml_mapping_key(body).is_none() && !yaml_is_block_scalar_indicator(body) {
                let stripped = yaml_strip_node_props(strip_yaml_comment(body).trim());
                if !stripped.starts_with(['{', '[']) {
                    let clean = yaml_clean_scalar(stripped);
                    if !clean.is_empty()
                        && !justless_core::redact::finds_secret(clean)
                        && !yaml_value_is_sensitive(clean)
                    {
                        items.push(clean.to_owned());
                    }
                }
            }
        }
        items.len() < 16
    });
    items
}

fn workflow_on_triggers(
    text: &str,
    line_starts: &[usize],
    first: usize,
    next: usize,
) -> Vec<String> {
    let raw_line = yaml_line(text, line_starts, first);
    if yaml_mapping_key(raw_line.trim())
        .is_some_and(|(_, val)| !strip_yaml_comment(val).trim().is_empty())
    {
        return Vec::new();
    }
    let seq = yaml_block_sequence_scalars(text, line_starts, first + 1, next);
    if !seq.is_empty() {
        return seq;
    }
    let Some(child_indent) = yaml_first_child_indent(text, line_starts, first + 1, next) else {
        return Vec::new();
    };
    yaml_keys_at_indent(text, line_starts, first + 1, next, child_indent)
        .into_iter()
        .filter_map(|(line_idx, key)| {
            let raw = line_text(text, line_starts, line_idx);
            if yaml_key_is_escaped(raw, &key)
                || yaml_key_names_credential(&key)
                || justless_core::redact::finds_secret(&key)
            {
                return None;
            }
            Some(key)
        })
        .collect()
}

struct WorkflowStep {
    first: usize,
    next: usize,
    label: String,
    has_named_or_uses: bool,
}

struct WorkflowJob {
    first: usize,
    next: usize,
    name: String,
    runs_on_line: Option<usize>,
    uses_line: Option<usize>,
    steps: Vec<WorkflowStep>,
}

fn github_actions_yaml_sections(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Option<Vec<Section>> {
    if yaml_doc_is_secret(text, line_starts, start, end) {
        return None;
    }
    let top_keys = yaml_keys_at_indent(text, line_starts, start, end, 0);
    let jobs_pos = top_keys.iter().position(|(_, k)| k == "jobs")?;
    let jobs_first = top_keys[jobs_pos].0;
    let jobs_next = top_keys.get(jobs_pos + 1).map_or(end, |k| k.0);
    let job_indent = yaml_first_child_indent(text, line_starts, jobs_first + 1, jobs_next)?;
    let job_keys = yaml_keys_at_indent(text, line_starts, jobs_first + 1, jobs_next, job_indent);
    if job_keys.is_empty() {
        return None;
    }

    let mut jobs = Vec::with_capacity(job_keys.len());
    for (jpos, (jfirst, jkey)) in job_keys.iter().enumerate() {
        let jnext = job_keys.get(jpos + 1).map_or(jobs_next, |j| j.0);
        let mut runs_on_line = None;
        let mut uses_line = None;
        let mut steps = Vec::new();
        if let Some(prop_indent) = yaml_first_child_indent(text, line_starts, *jfirst + 1, jnext) {
            let props = yaml_keys_at_indent(text, line_starts, *jfirst + 1, jnext, prop_indent);
            for (ppos, (pfirst, pkey)) in props.iter().enumerate() {
                let pnext = props.get(ppos + 1).map_or(jnext, |p| p.0);
                let trimmed = line_text(text, line_starts, *pfirst).trim();
                match pkey.as_str() {
                    "runs-on" => {
                        if let Some((_, val)) = yaml_mapping_key(trimmed) {
                            let clean = val.split_once(" #").map_or(val, |(h, _)| h).trim();
                            if !clean.is_empty() && runs_on_line.is_none() {
                                runs_on_line = Some(*pfirst);
                            }
                        }
                    }
                    "uses" => {
                        if let Some((_, val)) = yaml_mapping_key(trimmed) {
                            let clean = val.split_once(" #").map_or(val, |(h, _)| h).trim();
                            if !clean.is_empty() && uses_line.is_none() {
                                uses_line = Some(*pfirst);
                            }
                        }
                    }
                    "steps" => {
                        steps = parse_workflow_steps(
                            text,
                            line_starts,
                            *pfirst + 1,
                            pnext,
                            prop_indent,
                        );
                    }
                    _ => {}
                }
            }
        }
        jobs.push(WorkflowJob {
            first: *jfirst,
            next: jnext,
            name: jkey.clone(),
            runs_on_line,
            uses_line,
            steps,
        });
    }

    // Activate enriched job/step outlining for workflows with named or `uses:`
    // steps, multi-step jobs, reusable workflow calls, or substantial length so
    // tiny synthetic fixtures keep the compact generic YAML key/section view.
    let rich = line_starts.len() >= 25
        || jobs.iter().any(|j| {
            j.uses_line.is_some()
                || j.steps.len() >= 2
                || j.steps.iter().any(|s| s.has_named_or_uses)
        });
    if !rich {
        return None;
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    for (pos, (first, key)) in top_keys.iter().enumerate() {
        let next = top_keys.get(pos + 1).map_or(end, |k| k.0);
        if key == "on" {
            let triggers = workflow_on_triggers(text, line_starts, *first, next);
            if !triggers.is_empty() {
                out.push(Section {
                    name: format_bracketed_label("on", &triggers, 96),
                    kind: "key",
                    bytes: offset(*first)..offset(next),
                    signature_start: offset(*first),
                    header_end: offset(*first),
                });
                yaml_child_sections(text, line_starts, key, *first, next, &mut out);
                continue;
            }
        }
        let section = yaml_key_section(text, line_starts, key.clone(), "key", *first, next);
        out.push(section);

        if key == "jobs" {
            for job in &jobs {
                let (sig_start, header_end) = match job.runs_on_line.or(job.uses_line) {
                    Some(sig_line) => (offset(sig_line), offset(sig_line + 1)),
                    None => (offset(job.first), offset(job.first)),
                };
                out.push(Section {
                    name: job.name.clone(),
                    kind: "job",
                    bytes: offset(job.first)..offset(job.next),
                    signature_start: sig_start,
                    header_end,
                });
                for step in &job.steps {
                    out.push(Section {
                        name: step.label.clone(),
                        kind: "step",
                        bytes: offset(step.first)..offset(step.next),
                        signature_start: offset(step.first),
                        header_end: offset(step.first),
                    });
                }
            }
        } else if !yaml_key_is_escaped(line_text(text, line_starts, *first), key)
            && !yaml_is_secret_data_key(key)
            && key != "secrets"
        {
            yaml_child_sections(text, line_starts, key, *first, next, &mut out);
        }
    }

    (out.len() >= 2).then_some(out)
}

fn gitlab_ci_yaml_sections(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Option<Vec<Section>> {
    if yaml_doc_is_secret(text, line_starts, start, end) {
        return None;
    }
    let top_keys = yaml_keys_at_indent(text, line_starts, start, end, 0);
    if top_keys.len() < 2 {
        return None;
    }

    let is_global_keyword = |key: &str| {
        matches!(
            key,
            "stages"
                | "variables"
                | "workflow"
                | "default"
                | "include"
                | "image"
                | "services"
                | "before_script"
                | "after_script"
                | "cache"
                | "spec"
        )
    };
    let is_job_prop = |key: &str| {
        matches!(
            key,
            "script"
                | "trigger"
                | "extends"
                | "stage"
                | "rules"
                | "needs"
                | "only"
                | "except"
                | "artifacts"
                | "parallel"
                | "release"
                | "environment"
                | "image"
                | "services"
                | "before_script"
                | "after_script"
                | "inherit"
                | "allow_failure"
                | "when"
                | "pages"
        )
    };

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(top_keys.len());
    let mut job_or_template_count = 0usize;

    for (pos, (first, key)) in top_keys.iter().enumerate() {
        let next = top_keys.get(pos + 1).map_or(end, |k| k.0);
        let raw_line = line_text(text, line_starts, *first);
        let escaped = yaml_key_is_escaped(raw_line, key);

        if key == "stages" && !escaped {
            let stages = yaml_block_sequence_scalars(text, line_starts, *first + 1, next);
            if !stages.is_empty() {
                out.push(Section {
                    name: format_bracketed_label("stages", &stages, 96),
                    kind: "key",
                    bytes: offset(*first)..offset(next),
                    signature_start: offset(*first),
                    header_end: offset(*first),
                });
                continue;
            }
            out.push(yaml_key_section(
                text,
                line_starts,
                key.clone(),
                "key",
                *first,
                next,
            ));
            continue;
        }

        if escaped || key == "variables" || yaml_is_secret_data_key(key) || key == "secrets" {
            out.push(Section {
                name: key.clone(),
                kind: "key",
                bytes: offset(*first)..offset(next),
                signature_start: offset(*first),
                header_end: offset(*first),
            });
            continue;
        }

        if is_global_keyword(key) {
            out.push(yaml_key_section(
                text,
                line_starts,
                key.clone(),
                "key",
                *first,
                next,
            ));
            continue;
        }

        let mut is_job = false;
        let mut stage_line = None;
        let mut extends_line = None;
        let mut trigger_line = None;
        let mut image_line = None;

        if let Some(prop_indent) = yaml_first_child_indent(text, line_starts, *first + 1, next) {
            let props = yaml_keys_at_indent(text, line_starts, *first + 1, next, prop_indent);
            for (pfirst, pkey) in props {
                if is_job_prop(&pkey) {
                    is_job = true;
                }
                let trimmed = line_text(text, line_starts, pfirst).trim();
                let inline_scalar = yaml_mapping_key(trimmed)
                    .map(|(_, v)| strip_yaml_comment(v).trim())
                    .is_some_and(|v| !v.is_empty() && !yaml_is_block_scalar_indicator(v));
                if !inline_scalar {
                    continue;
                }
                match pkey.as_str() {
                    "stage" if stage_line.is_none() => stage_line = Some(pfirst),
                    "extends" if extends_line.is_none() => extends_line = Some(pfirst),
                    "trigger" if trigger_line.is_none() => trigger_line = Some(pfirst),
                    "image" if image_line.is_none() => image_line = Some(pfirst),
                    _ => {}
                }
            }
        }

        let is_template = key.starts_with('.');
        if is_template || is_job {
            job_or_template_count += 1;
            let bytes = offset(*first)..offset(next);
            let sig_line = stage_line.or(extends_line).or(trigger_line).or(image_line);
            let (sig_start, header_end) = match sig_line {
                Some(line_idx) => {
                    let ls = offset(line_idx);
                    let le = offset(line_idx + 1).min(bytes.end);
                    let span_ok = text.get(bytes.start..le).is_some_and(|s| {
                        !yaml_signature_is_sensitive(s) && !justless_core::redact::finds_secret(s)
                    });
                    if span_ok && ls >= bytes.start && le >= ls {
                        (ls, le)
                    } else {
                        (bytes.start, bytes.start)
                    }
                }
                None => (bytes.start, bytes.start),
            };
            out.push(Section {
                name: clip_label(key, 96),
                kind: if is_template { "template" } else { "job" },
                bytes,
                signature_start: sig_start,
                header_end,
            });
        } else {
            out.push(yaml_key_section(
                text,
                line_starts,
                key.clone(),
                "key",
                *first,
                next,
            ));
        }
    }

    (job_or_template_count > 0 && out.len() >= 2).then_some(out)
}

fn parse_workflow_steps(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
    min_indent: usize,
) -> Vec<WorkflowStep> {
    let mut step_indent: Option<usize> = None;
    for idx in start..end {
        let line = yaml_line(text, line_starts, idx);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent >= min_indent && (trimmed == "-" || trimmed.starts_with("- ")) {
            step_indent = Some(indent);
        }
        break;
    }
    let Some(step_indent) = step_indent else {
        return Vec::new();
    };

    let mut starts = Vec::new();
    let mut block_indent: Option<usize> = None;
    let mut pending_block_parent: Option<usize> = None;
    let mut quoted: Option<u8> = None;
    let mut flow_depth = 0usize;
    for idx in start..end {
        let line = yaml_line(text, line_starts, idx);
        let trimmed = line.trim();
        if quoted.is_some() || flow_depth > 0 {
            advance_yaml_flow_and_quote(trimmed, &mut quoted, Some(&mut flow_depth));
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if let Some(parent) = block_indent {
            if indent <= parent {
                block_indent = None;
            } else {
                continue;
            }
        }
        if indent == step_indent && (trimmed == "-" || trimmed.starts_with("- ")) {
            starts.push(idx);
        }
        if let Some(parent) = yaml_block_scalar_step(indent, trimmed, &mut pending_block_parent) {
            block_indent = Some(parent);
        } else {
            advance_yaml_flow_and_quote(trimmed, &mut quoted, Some(&mut flow_depth));
        }
    }

    let mut steps = Vec::with_capacity(starts.len());
    for (pos, &sfirst) in starts.iter().enumerate() {
        let snext = starts.get(pos + 1).copied().unwrap_or(end);
        let (label, has_named_or_uses) =
            workflow_step_label(text, line_starts, sfirst, snext, pos + 1);
        steps.push(WorkflowStep {
            first: sfirst,
            next: snext,
            label,
            has_named_or_uses,
        });
    }
    steps
}

fn workflow_step_label(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
    ordinal: usize,
) -> (String, bool) {
    let mut name: Option<String> = None;
    let mut uses: Option<String> = None;
    let mut id: Option<String> = None;
    let mut run_cmd: Option<String> = None;
    let mut block_indent: Option<usize> = None;
    let mut capture_run_block = false;
    let mut prop_indent: Option<usize> = None;

    let clean_val = |raw: &str| -> String {
        let stripped = raw.split_once(" #").map_or(raw, |(h, _)| h).trim();
        unquote(stripped).trim().to_owned()
    };

    for idx in start..end {
        let line = yaml_line(text, line_starts, idx);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if let Some(parent) = block_indent {
            if indent <= parent {
                block_indent = None;
                capture_run_block = false;
            } else {
                if capture_run_block && run_cmd.is_none() {
                    run_cmd = Some(trimmed.to_owned());
                }
                continue;
            }
        }

        let kv = if idx == start {
            trimmed
                .strip_prefix("- ")
                .and_then(|after| yaml_mapping_key(after.trim_start()))
        } else {
            let target = *prop_indent.get_or_insert(indent);
            if indent == target {
                yaml_mapping_key(trimmed)
            } else {
                None
            }
        };

        let block_parent = yaml_block_scalar_parent_indent(indent, trimmed);
        if let Some((k, v)) = kv {
            let opens_block = block_parent.is_some();
            match k {
                "name" if name.is_none() && !opens_block => {
                    let val = clean_val(v);
                    if !val.is_empty() {
                        name = Some(val);
                    }
                }
                "uses" if uses.is_none() && !opens_block => {
                    let val = clean_val(v);
                    if !val.is_empty() {
                        uses = Some(val);
                    }
                }
                "id" if id.is_none() && !opens_block => {
                    let val = clean_val(v);
                    if !val.is_empty() {
                        id = Some(val);
                    }
                }
                "run" if run_cmd.is_none() => {
                    if opens_block {
                        capture_run_block = true;
                    } else {
                        let val = clean_val(v);
                        if !val.is_empty() {
                            run_cmd = Some(val);
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(parent) = block_parent {
            block_indent = Some(parent);
        }
    }

    let has_named_or_uses = name.is_some() || uses.is_some();
    let raw_label = if let Some(n) = name {
        n
    } else if let Some(u) = uses {
        u
    } else if let Some(i) = id {
        i
    } else if let Some(r) = run_cmd {
        format!("run: {r}")
    } else {
        format!("step-{ordinal}")
    };
    // A label shows even where the step's signature is hidden. One whose text holds
    // a secret value, as a run's redaction finds it, gives way to the ordinal;
    // words that only name a credential, as in `Create GitHub App token`, stay.
    if justless_core::redact::finds_secret(&raw_label) || yaml_has_credential_url(&raw_label) {
        return (format!("step-{ordinal}"), has_named_or_uses);
    }
    (clip_label(&compact_ws(&raw_label), 72), has_named_or_uses)
}

fn openapi_version_matches(key: &str, value: &str) -> bool {
    match key {
        "openapi" => value.starts_with("3."),
        "swagger" => value.starts_with("2."),
        _ => false,
    }
}

fn openapi_operation_label(method: &str, path_key: &str, op_id: Option<&str>) -> String {
    let clean_id = op_id.map(str::trim).filter(|id| {
        !id.is_empty()
            && !id.contains('\n')
            && !justless_core::redact::finds_secret(id)
            && !YAML_SECRET_TOKEN.is_match(id)
    });
    match clean_id {
        Some(id) => clip_label(&format!("{method} {path_key} ({id})"), 96),
        None => clip_label(&format!("{method} {path_key}"), 96),
    }
}

fn openapi_http_method(key: &str) -> Option<&'static str> {
    match key.to_ascii_lowercase().as_str() {
        "get" => Some("GET"),
        "post" => Some("POST"),
        "put" => Some("PUT"),
        "patch" => Some("PATCH"),
        "delete" => Some("DELETE"),
        "head" => Some("HEAD"),
        "options" => Some("OPTIONS"),
        "trace" => Some("TRACE"),
        "query" => Some("QUERY"),
        _ => None,
    }
}

fn openapi_yaml_sections(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Option<Vec<Section>> {
    if yaml_doc_is_secret(text, line_starts, start, end) {
        return None;
    }
    let top_keys = yaml_keys_at_indent(text, line_starts, start, end, 0);
    let has_spec_version = top_keys.iter().any(|(line, key)| {
        matches!(key.as_str(), "openapi" | "swagger")
            && yaml_mapping_key(line_text(text, line_starts, *line).trim()).is_some_and(|(_, v)| {
                let clean = yaml_clean_scalar(yaml_strip_node_props(strip_yaml_comment(v).trim()));
                openapi_version_matches(key, clean)
            })
    });
    let has_api_body = top_keys.iter().any(|(_, k)| {
        matches!(
            k.as_str(),
            "paths" | "components" | "definitions" | "webhooks"
        )
    });
    if !has_spec_version || !has_api_body {
        return None;
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    for (pos, (first, key)) in top_keys.iter().enumerate() {
        let next = top_keys.get(pos + 1).map_or(end, |k| k.0);
        let section = yaml_key_section(text, line_starts, key.clone(), "key", *first, next);
        out.push(section);

        match key.as_str() {
            "paths" | "webhooks" => {
                if let Some(child_indent) =
                    yaml_first_child_indent(text, line_starts, *first + 1, next)
                {
                    let items =
                        yaml_keys_at_indent(text, line_starts, *first + 1, next, child_indent);
                    let kind = if key == "paths" { "path" } else { "webhook" };
                    for (ipos, (ifirst, ikey)) in items.iter().enumerate() {
                        let inext = items.get(ipos + 1).map_or(next, |c| c.0);
                        let mut methods = Vec::new();
                        let method_keys =
                            yaml_first_child_indent(text, line_starts, *ifirst + 1, inext)
                                .map(|method_indent| {
                                    yaml_keys_at_indent(
                                        text,
                                        line_starts,
                                        *ifirst + 1,
                                        inext,
                                        method_indent,
                                    )
                                })
                                .unwrap_or_default();
                        for (_, mkey) in &method_keys {
                            if let Some(m) = openapi_http_method(mkey)
                                && !methods.contains(&m)
                            {
                                methods.push(m);
                            }
                        }
                        let label = if methods.is_empty() {
                            ikey.clone()
                        } else {
                            format!("{ikey} [{}]", methods.join(", "))
                        };
                        out.push(Section {
                            name: clip_label(&label, 96),
                            kind,
                            bytes: offset(*ifirst)..offset(inext),
                            signature_start: offset(*ifirst),
                            header_end: offset(*ifirst),
                        });
                        for (mpos, (mfirst, mkey)) in method_keys.iter().enumerate() {
                            let Some(method) = openapi_http_method(mkey) else {
                                continue;
                            };
                            let mnext = method_keys.get(mpos + 1).map_or(inext, |m| m.0);
                            let mut op_id: Option<String> = None;
                            let mut summary_line: Option<usize> = None;
                            if let Some(op_indent) =
                                yaml_first_child_indent(text, line_starts, *mfirst + 1, mnext)
                            {
                                for (pfirst, pkey) in yaml_keys_at_indent(
                                    text,
                                    line_starts,
                                    *mfirst + 1,
                                    mnext,
                                    op_indent,
                                ) {
                                    let trimmed = line_text(text, line_starts, pfirst).trim();
                                    let Some((_, raw_val)) = yaml_mapping_key(trimmed) else {
                                        continue;
                                    };
                                    if yaml_is_block_scalar_indicator(raw_val) {
                                        continue;
                                    }
                                    let clean = yaml_clean_scalar(yaml_strip_node_props(
                                        strip_yaml_comment(raw_val).trim(),
                                    ));
                                    if clean.is_empty() || clean.starts_with(['{', '[']) {
                                        continue;
                                    }
                                    match pkey.as_str() {
                                        "operationId" if op_id.is_none() => {
                                            op_id = Some(clean.to_owned());
                                        }
                                        "summary" if summary_line.is_none() => {
                                            summary_line = Some(pfirst);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            let op_bytes = offset(*mfirst)..offset(mnext);
                            let (sig_start, header_end) = match summary_line {
                                Some(sline) => {
                                    let ls = offset(sline);
                                    let le = offset(sline + 1).min(op_bytes.end);
                                    let safe = text.get(op_bytes.start..le).is_some_and(|slice| {
                                        !yaml_signature_is_sensitive(slice)
                                            && !justless_core::redact::finds_secret(slice)
                                    });
                                    if safe && ls >= op_bytes.start && le >= ls {
                                        (ls, le)
                                    } else {
                                        (op_bytes.start, op_bytes.start)
                                    }
                                }
                                None => (op_bytes.start, op_bytes.start),
                            };
                            out.push(Section {
                                name: openapi_operation_label(method, ikey, op_id.as_deref()),
                                kind: "operation",
                                bytes: op_bytes,
                                signature_start: sig_start,
                                header_end,
                            });
                        }
                    }
                }
            }
            "components" => {
                if let Some(group_indent) =
                    yaml_first_child_indent(text, line_starts, *first + 1, next)
                {
                    let groups =
                        yaml_keys_at_indent(text, line_starts, *first + 1, next, group_indent);
                    for (gpos, (gfirst, gkey)) in groups.iter().enumerate() {
                        let gnext = groups.get(gpos + 1).map_or(next, |g| g.0);
                        out.push(Section {
                            name: format!("components.{gkey}"),
                            kind: "section",
                            bytes: offset(*gfirst)..offset(gnext),
                            signature_start: offset(*gfirst),
                            header_end: offset(*gfirst),
                        });
                        if let Some(item_indent) =
                            yaml_first_child_indent(text, line_starts, *gfirst + 1, gnext)
                        {
                            let items = yaml_keys_at_indent(
                                text,
                                line_starts,
                                *gfirst + 1,
                                gnext,
                                item_indent,
                            );
                            for (ipos, (ifirst, ikey)) in items.iter().enumerate() {
                                let inext = items.get(ipos + 1).map_or(gnext, |c| c.0);
                                let (kind, name) = if gkey == "schemas" {
                                    ("schema", ikey.clone())
                                } else {
                                    ("component", format!("{gkey}.{ikey}"))
                                };
                                out.push(Section {
                                    name: clip_label(&name, 96),
                                    kind,
                                    bytes: offset(*ifirst)..offset(inext),
                                    signature_start: offset(*ifirst),
                                    header_end: offset(*ifirst),
                                });
                            }
                        }
                    }
                }
            }
            "definitions" => {
                if let Some(item_indent) =
                    yaml_first_child_indent(text, line_starts, *first + 1, next)
                {
                    let items =
                        yaml_keys_at_indent(text, line_starts, *first + 1, next, item_indent);
                    for (ipos, (ifirst, ikey)) in items.iter().enumerate() {
                        let inext = items.get(ipos + 1).map_or(next, |c| c.0);
                        out.push(Section {
                            name: clip_label(ikey, 96),
                            kind: "schema",
                            bytes: offset(*ifirst)..offset(inext),
                            signature_start: offset(*ifirst),
                            header_end: offset(*ifirst),
                        });
                    }
                }
            }
            _ => yaml_child_sections(text, line_starts, key, *first, next, &mut out),
        }
    }

    (out.len() >= 2).then_some(out)
}

// ---------------------------------------------------------------------------
// AsyncAPI 2.x & 3.x YAML / JSON helpers
// ---------------------------------------------------------------------------

fn asyncapi_version_matches(value: &str) -> bool {
    (value.starts_with("2.") || value.starts_with("3."))
        && value.as_bytes().get(2).is_some_and(u8::is_ascii_digit)
}

fn asyncapi_v2_verb(key: &str) -> Option<&'static str> {
    match key.to_ascii_lowercase().as_str() {
        "publish" => Some("publish"),
        "subscribe" => Some("subscribe"),
        _ => None,
    }
}

fn asyncapi_v3_action(val: &str) -> Option<&'static str> {
    match val.trim().to_ascii_lowercase().as_str() {
        "send" => Some("send"),
        "receive" => Some("receive"),
        _ => None,
    }
}

fn asyncapi_safe_label_token(val: &str) -> Option<&str> {
    let clean = val.trim();
    (!clean.is_empty()
        && !clean.contains('\n')
        && !justless_core::redact::finds_secret(clean)
        && !YAML_SECRET_TOKEN.is_match(clean)
        && !yaml_has_credential_url(clean))
    .then_some(clean)
}

fn asyncapi_channel_ref_name(raw_ref: &str) -> Option<String> {
    let clean = asyncapi_safe_label_token(raw_ref)?;
    let suffix = clean
        .strip_prefix("#/channels/")
        .or_else(|| clean.strip_prefix("#/components/channels/"))?;
    let segment = suffix.split('/').next()?;
    if segment.is_empty() {
        return None;
    }
    let decoded = segment.replace("~1", "/").replace("~0", "~");
    asyncapi_safe_label_token(&decoded).map(str::to_owned)
}

fn asyncapi_v2_operation_label(verb: &str, channel_key: &str, op_id: Option<&str>) -> String {
    match op_id.and_then(asyncapi_safe_label_token) {
        Some(id) => clip_label(&format!("{verb} {channel_key} ({id})"), 120),
        None => clip_label(&format!("{verb} {channel_key}"), 120),
    }
}

fn asyncapi_v3_operation_label(
    op_key: &str,
    action: Option<&str>,
    channel: Option<&str>,
) -> String {
    let safe_ch = channel.and_then(asyncapi_safe_label_token);
    let raw = match (action, safe_ch) {
        (Some(act), Some(ch)) if ch == op_key => format!("{act} {ch}"),
        (Some(act), Some(ch)) => format!("{act} {ch} ({op_key})"),
        (Some(act), None) => format!("{act} {op_key}"),
        (None, Some(ch)) if ch == op_key => op_key.to_owned(),
        (None, Some(ch)) => format!("{op_key} ({ch})"),
        (None, None) => op_key.to_owned(),
    };
    clip_label(&raw, 120)
}

fn asyncapi_yaml_channel_sections(
    text: &str,
    line_starts: &[usize],
    first: usize,
    next: usize,
    ckey: &str,
    emit_v2_ops: bool,
    out: &mut Vec<Section>,
) {
    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let child_keys = yaml_first_child_indent(text, line_starts, first + 1, next)
        .map(|ind| yaml_keys_at_indent(text, line_starts, first + 1, next, ind))
        .unwrap_or_default();

    let mut verbs = Vec::new();
    let mut address: Option<String> = None;
    for &(cline, ref prop) in &child_keys {
        if let Some(verb) = asyncapi_v2_verb(prop) {
            if !verbs.contains(&verb) {
                verbs.push(verb);
            }
        } else if prop == "address"
            && address.is_none()
            && let Some((_, raw_val)) = yaml_mapping_key(line_text(text, line_starts, cline).trim())
            && let Some(safe) = yaml_safe_scalar(raw_val)
            && safe != ckey
        {
            address = Some(safe.to_owned());
        }
    }

    let label = if !verbs.is_empty() {
        format!("{ckey} [{}]", verbs.join(", "))
    } else if let Some(addr) = address {
        format!("{ckey} [{addr}]")
    } else {
        ckey.to_owned()
    };
    out.push(Section {
        name: clip_label(&label, 120),
        kind: "channel",
        bytes: offset(first)..offset(next),
        signature_start: offset(first),
        header_end: offset(first),
    });

    if !emit_v2_ops {
        return;
    }

    for (mpos, (mfirst, mkey)) in child_keys.iter().enumerate() {
        let Some(verb) = asyncapi_v2_verb(mkey) else {
            continue;
        };
        let mnext = child_keys.get(mpos + 1).map_or(next, |m| m.0);
        let mut op_id: Option<String> = None;
        let mut summary_line: Option<usize> = None;
        if let Some(op_indent) = yaml_first_child_indent(text, line_starts, *mfirst + 1, mnext) {
            for (pfirst, pkey) in
                yaml_keys_at_indent(text, line_starts, *mfirst + 1, mnext, op_indent)
            {
                let trimmed = line_text(text, line_starts, pfirst).trim();
                let Some((_, raw_val)) = yaml_mapping_key(trimmed) else {
                    continue;
                };
                if yaml_is_block_scalar_indicator(raw_val) {
                    continue;
                }
                let clean =
                    yaml_clean_scalar(yaml_strip_node_props(strip_yaml_comment(raw_val).trim()));
                if clean.is_empty() || clean.starts_with(['{', '[']) {
                    continue;
                }
                match pkey.as_str() {
                    "operationId" if op_id.is_none() => {
                        op_id = Some(clean.to_owned());
                    }
                    "summary" if summary_line.is_none() => {
                        summary_line = Some(pfirst);
                    }
                    _ => {}
                }
            }
        }
        let op_bytes = offset(*mfirst)..offset(mnext);
        let (sig_start, header_end) = match summary_line {
            Some(sline) => {
                let ls = offset(sline);
                let le = offset(sline + 1).min(op_bytes.end);
                let safe = text.get(op_bytes.start..le).is_some_and(|slice| {
                    !yaml_signature_is_sensitive(slice)
                        && !justless_core::redact::finds_secret(slice)
                });
                if safe && ls >= op_bytes.start && le >= ls {
                    (ls, le)
                } else {
                    (op_bytes.start, op_bytes.start)
                }
            }
            None => (op_bytes.start, op_bytes.start),
        };
        out.push(Section {
            name: asyncapi_v2_operation_label(verb, ckey, op_id.as_deref()),
            kind: "operation",
            bytes: op_bytes,
            signature_start: sig_start,
            header_end,
        });
    }
}

fn asyncapi_yaml_v3_operation_section(
    text: &str,
    line_starts: &[usize],
    first: usize,
    next: usize,
    op_key: &str,
) -> Section {
    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut action: Option<&'static str> = None;
    let mut channel_target: Option<String> = None;
    let mut summary_line: Option<usize> = None;

    if let Some(op_indent) = yaml_first_child_indent(text, line_starts, first + 1, next) {
        let props = yaml_keys_at_indent(text, line_starts, first + 1, next, op_indent);
        for (ppos, (pfirst, pkey)) in props.iter().enumerate() {
            let pnext = props.get(ppos + 1).map_or(next, |p| p.0);
            let trimmed = line_text(text, line_starts, *pfirst).trim();
            let raw_val = yaml_mapping_key(trimmed).map_or("", |(_, v)| v);
            match pkey.as_str() {
                "action" if action.is_none() => {
                    if !yaml_is_block_scalar_indicator(raw_val) {
                        let clean = yaml_clean_scalar(yaml_strip_node_props(
                            strip_yaml_comment(raw_val).trim(),
                        ));
                        action = asyncapi_v3_action(clean);
                    }
                }
                "channel" if channel_target.is_none() => {
                    if let Some(entries) = yaml_flow_mapping_entries(raw_val) {
                        if let Some((_, ref_raw)) = entries.iter().find(|(k, _)| *k == "$ref") {
                            let clean = yaml_clean_scalar(yaml_strip_node_props(ref_raw.trim()));
                            channel_target = asyncapi_channel_ref_name(clean);
                        }
                    } else if let Some(ch_indent) =
                        yaml_first_child_indent(text, line_starts, *pfirst + 1, pnext)
                    {
                        for (rline, rkey) in
                            yaml_keys_at_indent(text, line_starts, *pfirst + 1, pnext, ch_indent)
                        {
                            if rkey == "$ref"
                                && let Some((_, ref_raw)) =
                                    yaml_mapping_key(line_text(text, line_starts, rline).trim())
                            {
                                let clean = yaml_clean_scalar(yaml_strip_node_props(
                                    strip_yaml_comment(ref_raw).trim(),
                                ));
                                channel_target = asyncapi_channel_ref_name(clean);
                                break;
                            }
                        }
                    }
                }
                "summary" if summary_line.is_none() => {
                    if !yaml_is_block_scalar_indicator(raw_val) {
                        let clean = yaml_clean_scalar(yaml_strip_node_props(
                            strip_yaml_comment(raw_val).trim(),
                        ));
                        if !clean.is_empty() && !clean.starts_with(['{', '[']) {
                            summary_line = Some(*pfirst);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let op_bytes = offset(first)..offset(next);
    let (sig_start, header_end) = match summary_line {
        Some(sline) => {
            let ls = offset(sline);
            let le = offset(sline + 1).min(op_bytes.end);
            let safe = text.get(op_bytes.start..le).is_some_and(|slice| {
                !yaml_signature_is_sensitive(slice) && !justless_core::redact::finds_secret(slice)
            });
            if safe && ls >= op_bytes.start && le >= ls {
                (ls, le)
            } else {
                (op_bytes.start, op_bytes.start)
            }
        }
        None => (op_bytes.start, op_bytes.start),
    };

    Section {
        name: asyncapi_v3_operation_label(op_key, action, channel_target.as_deref()),
        kind: "operation",
        bytes: op_bytes,
        signature_start: sig_start,
        header_end,
    }
}

fn asyncapi_yaml_sections(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Option<Vec<Section>> {
    if yaml_doc_is_secret(text, line_starts, start, end)
        || yaml_has_unclosed_quote(text, line_starts, start, end)
    {
        return None;
    }
    let top_keys = yaml_keys_at_indent(text, line_starts, start, end, 0);
    let has_spec_version = top_keys.iter().any(|(line, key)| {
        key == "asyncapi"
            && yaml_mapping_key(line_text(text, line_starts, *line).trim()).is_some_and(|(_, v)| {
                let clean = yaml_clean_scalar(yaml_strip_node_props(strip_yaml_comment(v).trim()));
                asyncapi_version_matches(clean)
            })
    });
    let has_api_body = top_keys
        .iter()
        .any(|(_, k)| matches!(k.as_str(), "channels" | "operations" | "components"));
    if !has_spec_version || !has_api_body {
        return None;
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    for (pos, (first, key)) in top_keys.iter().enumerate() {
        let next = top_keys.get(pos + 1).map_or(end, |k| k.0);
        out.push(yaml_key_section(
            text,
            line_starts,
            key.clone(),
            "key",
            *first,
            next,
        ));

        match key.as_str() {
            "channels" => {
                if let Some(child_indent) =
                    yaml_first_child_indent(text, line_starts, *first + 1, next)
                {
                    let channels =
                        yaml_keys_at_indent(text, line_starts, *first + 1, next, child_indent);
                    for (cpos, (cfirst, ckey)) in channels.iter().enumerate() {
                        let cnext = channels.get(cpos + 1).map_or(next, |c| c.0);
                        asyncapi_yaml_channel_sections(
                            text,
                            line_starts,
                            *cfirst,
                            cnext,
                            ckey,
                            true,
                            &mut out,
                        );
                    }
                }
            }
            "operations" => {
                if let Some(child_indent) =
                    yaml_first_child_indent(text, line_starts, *first + 1, next)
                {
                    let ops =
                        yaml_keys_at_indent(text, line_starts, *first + 1, next, child_indent);
                    for (opos, (ofirst, okey)) in ops.iter().enumerate() {
                        let onext = ops.get(opos + 1).map_or(next, |o| o.0);
                        out.push(asyncapi_yaml_v3_operation_section(
                            text,
                            line_starts,
                            *ofirst,
                            onext,
                            okey,
                        ));
                    }
                }
            }
            "components" => {
                if let Some(group_indent) =
                    yaml_first_child_indent(text, line_starts, *first + 1, next)
                {
                    let groups =
                        yaml_keys_at_indent(text, line_starts, *first + 1, next, group_indent);
                    for (gpos, (gfirst, gkey)) in groups.iter().enumerate() {
                        let gnext = groups.get(gpos + 1).map_or(next, |g| g.0);
                        out.push(Section {
                            name: format!("components.{gkey}"),
                            kind: "section",
                            bytes: offset(*gfirst)..offset(gnext),
                            signature_start: offset(*gfirst),
                            header_end: offset(*gfirst),
                        });
                        if let Some(item_indent) =
                            yaml_first_child_indent(text, line_starts, *gfirst + 1, gnext)
                        {
                            let items = yaml_keys_at_indent(
                                text,
                                line_starts,
                                *gfirst + 1,
                                gnext,
                                item_indent,
                            );
                            for (ipos, (ifirst, ikey)) in items.iter().enumerate() {
                                let inext = items.get(ipos + 1).map_or(gnext, |c| c.0);
                                match gkey.as_str() {
                                    "messages" => out.push(Section {
                                        name: clip_label(ikey, 120),
                                        kind: "message",
                                        bytes: offset(*ifirst)..offset(inext),
                                        signature_start: offset(*ifirst),
                                        header_end: offset(*ifirst),
                                    }),
                                    "schemas" => out.push(Section {
                                        name: clip_label(ikey, 120),
                                        kind: "schema",
                                        bytes: offset(*ifirst)..offset(inext),
                                        signature_start: offset(*ifirst),
                                        header_end: offset(*ifirst),
                                    }),
                                    "channels" => asyncapi_yaml_channel_sections(
                                        text,
                                        line_starts,
                                        *ifirst,
                                        inext,
                                        ikey,
                                        false,
                                        &mut out,
                                    ),
                                    "operations" => out.push(asyncapi_yaml_v3_operation_section(
                                        text,
                                        line_starts,
                                        *ifirst,
                                        inext,
                                        ikey,
                                    )),
                                    _ => out.push(Section {
                                        name: clip_label(&format!("{gkey}.{ikey}"), 120),
                                        kind: "component",
                                        bytes: offset(*ifirst)..offset(inext),
                                        signature_start: offset(*ifirst),
                                        header_end: offset(*ifirst),
                                    }),
                                }
                            }
                        }
                    }
                }
            }
            _ => yaml_child_sections(text, line_starts, key, *first, next, &mut out),
        }
    }

    (out.len() >= 2).then_some(out)
}

// ---------------------------------------------------------------------------
// Docker Compose & Multi-Document Kubernetes YAML
// ---------------------------------------------------------------------------

fn format_bracketed_label(base: &str, parts: &[String], max_bytes: usize) -> String {
    if parts.is_empty() {
        return clip_label(base, max_bytes);
    }
    let summary = parts.join(", ");
    let full = format!("{base} [{summary}]");
    if full.len() <= max_bytes {
        return full;
    }
    // Keep base name + closing `]` intact while UTF-8-safely clipping the summary.
    let overhead = base.len() + " […]".len();
    if overhead < max_bytes {
        let budget = max_bytes - overhead;
        let head =
            short_slice(&summary, budget).trim_end_matches(|c: char| c.is_whitespace() || c == ',');
        if !head.is_empty() {
            return format!("{base} [{head}…]");
        }
    }
    clip_label(&full, max_bytes)
}

fn is_docker_compose_path(file: &str) -> bool {
    let file_name = Path::new(file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Some(stem) = file_name
        .strip_suffix(".yml")
        .or_else(|| file_name.strip_suffix(".yaml"))
    else {
        return false;
    };
    stem.starts_with("docker-compose")
        || stem == "compose"
        || stem.starts_with("compose.")
        || stem.starts_with("compose-")
        || stem.starts_with("compose_")
}

struct ComposeService {
    first: usize,
    next: usize,
    name: String,
    image: Option<String>,
    build: Option<String>,
    ports: Vec<String>,
    total_ports: usize,
    depends_on: Vec<String>,
    total_depends_on: usize,
}

fn compose_safe_dep_name(raw: &str) -> Option<&str> {
    if yaml_is_block_scalar_indicator(raw) {
        return None;
    }
    let stripped = yaml_strip_node_props(strip_yaml_comment(raw).trim());
    if stripped.starts_with(['{', '[', '*']) {
        return None;
    }
    let clean = yaml_clean_scalar(stripped);
    (!clean.is_empty()
        && !clean.contains(['\n', '=', '{', '}', '[', ']'])
        && !clean.chars().any(char::is_whitespace)
        && !YAML_SECRET_TOKEN.is_match(clean)
        && !yaml_has_credential_url(clean)
        && !justless_core::redact::finds_secret(clean))
    .then_some(clean)
}

fn parse_compose_depends_on(
    text: &str,
    line_starts: &[usize],
    first: usize,
    next: usize,
    inline_val: &str,
    prop_indent: usize,
) -> (Vec<String>, usize) {
    let mut deps = Vec::new();
    let mut total = 0usize;
    let mut seen = BTreeSet::new();
    let mut push_dep = |val: &str| {
        if !val.is_empty() && seen.insert(val.to_owned()) {
            total += 1;
            if deps.len() < 3 {
                deps.push(clip_label(val, 24));
            }
        }
    };

    let inline = yaml_strip_node_props(strip_yaml_comment(inline_val).trim());
    // Inline flow sequence: `depends_on: [db, redis]`
    if let Some(inner) = inline.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        for item in split_flow_top_level(inner) {
            if let Some(clean) = compose_safe_dep_name(item) {
                push_dep(clean);
            }
        }
        return (deps, total);
    }
    // Inline flow mapping: `depends_on: { db: { condition: service_healthy } }`
    if let Some(entries) = yaml_flow_mapping_entries(inline) {
        for (k, _) in entries {
            if let Some(clean) = compose_safe_dep_name(k) {
                push_dep(clean);
            }
        }
        return (deps, total);
    }

    // Block sequence (`- db`) OR long-syntax block mapping (`db:\n  condition: service_healthy`).
    let mut child_indent: Option<usize> = None;
    let mut is_seq: Option<bool> = None;
    yaml_visit_lines(
        text,
        line_starts,
        first + 1,
        next,
        |idx, indent, trimmed| {
            if indent < prop_indent {
                return false;
            }
            let target_indent = match child_indent {
                Some(ind) => ind,
                None => {
                    let seq = trimmed == "-" || trimmed.starts_with("- ");
                    if !seq && indent == prop_indent {
                        return false;
                    }
                    child_indent = Some(indent);
                    is_seq = Some(seq);
                    indent
                }
            };
            if indent != target_indent {
                return true;
            }
            if is_seq == Some(true) {
                if let Some(after_dash) = trimmed.strip_prefix("- ").map(str::trim_start)
                    && let Some(clean) = compose_safe_dep_name(after_dash)
                {
                    push_dep(clean);
                }
            } else if let Some((k, _)) = yaml_mapping_key(trimmed)
                && !yaml_key_is_escaped(line_text(text, line_starts, idx), k)
                && let Some(clean) = compose_safe_dep_name(k)
            {
                push_dep(clean);
            }
            true
        },
    );
    (deps, total)
}

fn parse_compose_build(
    text: &str,
    line_starts: &[usize],
    first: usize,
    next: usize,
    inline_val: &str,
) -> Option<String> {
    let stripped_inline = yaml_strip_node_props(strip_yaml_comment(inline_val).trim());
    if !stripped_inline.is_empty()
        && !yaml_is_block_scalar_indicator(inline_val)
        && !stripped_inline.starts_with(['{', '['])
    {
        return yaml_safe_scalar(inline_val).map(str::to_owned);
    }
    let child_indent = yaml_first_child_indent(text, line_starts, first + 1, next)?;
    let children = yaml_keys_at_indent(text, line_starts, first + 1, next, child_indent);
    let mut context = None;
    let mut dockerfile = None;
    for (cline, ckey) in &children {
        if let Some((_, raw)) = yaml_mapping_key(line_text(text, line_starts, *cline).trim()) {
            let Some(val) = yaml_safe_scalar(raw) else {
                continue;
            };
            match ckey.as_str() {
                "context" if context.is_none() => context = Some(val.to_owned()),
                "dockerfile" if dockerfile.is_none() => dockerfile = Some(val.to_owned()),
                _ => {}
            }
        }
    }
    context
        .or(dockerfile)
        .or_else(|| (!children.is_empty()).then(|| ".".to_owned()))
}

fn parse_compose_ports(
    text: &str,
    line_starts: &[usize],
    first: usize,
    next: usize,
    inline_val: &str,
    prop_indent: usize,
) -> (Vec<String>, usize) {
    let mut ports = Vec::new();
    let mut total = 0usize;
    let push_port = |val: String, ports: &mut Vec<String>, total: &mut usize| {
        if !val.is_empty() {
            *total += 1;
            if ports.len() < 2 {
                ports.push(clip_label(&val, 24));
            }
        }
    };

    // Inline flow list: `ports: ["8080:8080", {target: 80, published: 8080}]`
    let inline = yaml_strip_node_props(strip_yaml_comment(inline_val).trim());
    if let Some(inner) = inline.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        for item in split_flow_top_level(inner) {
            if let Some(entries) = yaml_flow_mapping_entries(item) {
                let get = |name: &str| {
                    entries
                        .iter()
                        .find(|(k, _)| *k == name)
                        .and_then(|(_, v)| yaml_safe_scalar(v))
                };
                let label = match (get("published"), get("target")) {
                    (Some(p), Some(t)) => format!("{p}:{t}"),
                    (Some(p), None) => p.to_owned(),
                    (None, Some(t)) => t.to_owned(),
                    (None, None) => continue,
                };
                push_port(label, &mut ports, &mut total);
                continue;
            }
            if let Some(clean) = yaml_safe_scalar(item) {
                push_port(clean.to_owned(), &mut ports, &mut total);
            }
        }
        return (ports, total);
    }

    // Block sequence under `ports:` (short syntax `"8080:80"` or long syntax `target:`/`published:`)
    let mut item_indent: Option<usize> = None;
    let mut item_starts = Vec::new();
    yaml_visit_lines(
        text,
        line_starts,
        first + 1,
        next,
        |idx, indent, trimmed| {
            if indent < prop_indent {
                return false;
            }
            let target_indent = match item_indent {
                Some(ind) => ind,
                None => {
                    if trimmed == "-" || trimmed.starts_with("- ") {
                        item_indent = Some(indent);
                        indent
                    } else {
                        return false;
                    }
                }
            };
            if indent == target_indent && (trimmed == "-" || trimmed.starts_with("- ")) {
                item_starts.push(idx);
            }
            true
        },
    );

    for (pos, &sfirst) in item_starts.iter().enumerate() {
        let snext = item_starts.get(pos + 1).copied().unwrap_or(next);
        let first_trimmed = line_text(text, line_starts, sfirst).trim();
        let after_dash = first_trimmed
            .strip_prefix("- ")
            .map(str::trim_start)
            .unwrap_or_default();
        if !after_dash.is_empty()
            && yaml_mapping_key(after_dash).is_none()
            && let Some(clean) = yaml_safe_scalar(after_dash)
        {
            push_port(clean.to_owned(), &mut ports, &mut total);
            continue;
        }
        // Long-syntax port mapping (`published:` + `target:`)
        let mut published: Option<String> = None;
        let mut target: Option<String> = None;
        for idx in sfirst..snext {
            let trimmed = line_text(text, line_starts, idx).trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let kv_str = if idx == sfirst {
                trimmed
                    .strip_prefix("- ")
                    .map(str::trim_start)
                    .unwrap_or(trimmed)
            } else {
                trimmed
            };
            if let Some((k, raw)) = yaml_mapping_key(kv_str) {
                let Some(val) = yaml_safe_scalar(raw) else {
                    continue;
                };
                match k {
                    "published" if published.is_none() => published = Some(val.to_owned()),
                    "target" if target.is_none() => target = Some(val.to_owned()),
                    _ => {}
                }
            }
        }
        match (published, target) {
            (Some(p), Some(t)) => push_port(format!("{p}:{t}"), &mut ports, &mut total),
            (None, Some(t)) => push_port(t, &mut ports, &mut total),
            (Some(p), None) => push_port(p, &mut ports, &mut total),
            (None, None) => {}
        }
    }
    (ports, total)
}

fn parse_compose_service(
    text: &str,
    line_starts: &[usize],
    first: usize,
    next: usize,
    name: String,
) -> ComposeService {
    let mut image = None;
    let mut build = None;
    let mut ports = Vec::new();
    let mut total_ports = 0usize;
    let mut depends_on = Vec::new();
    let mut total_depends_on = 0usize;

    if let Some(prop_indent) = yaml_first_child_indent(text, line_starts, first + 1, next) {
        let props = yaml_keys_at_indent(text, line_starts, first + 1, next, prop_indent);
        for (ppos, (pfirst, pkey)) in props.iter().enumerate() {
            let pnext = props.get(ppos + 1).map_or(next, |p| p.0);
            let trimmed = line_text(text, line_starts, *pfirst).trim();
            let raw_val = yaml_mapping_key(trimmed).map_or("", |(_, v)| v);
            match pkey.as_str() {
                "image" if image.is_none() => {
                    image = yaml_safe_scalar(raw_val).map(str::to_owned);
                }
                "build" if build.is_none() => {
                    build = parse_compose_build(text, line_starts, *pfirst, pnext, raw_val);
                }
                "ports" if total_ports == 0 => {
                    (ports, total_ports) = parse_compose_ports(
                        text,
                        line_starts,
                        *pfirst,
                        pnext,
                        raw_val,
                        prop_indent,
                    );
                }
                "depends_on" if total_depends_on == 0 => {
                    (depends_on, total_depends_on) = parse_compose_depends_on(
                        text,
                        line_starts,
                        *pfirst,
                        pnext,
                        raw_val,
                        prop_indent,
                    );
                }
                _ => {}
            }
        }
    }

    ComposeService {
        first,
        next,
        name,
        image,
        build,
        ports,
        total_ports,
        depends_on,
        total_depends_on,
    }
}

fn docker_compose_yaml_sections(
    file: &str,
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Option<Vec<Section>> {
    if yaml_doc_is_secret(text, line_starts, start, end)
        || yaml_has_unclosed_quote(text, line_starts, start, end)
    {
        return None;
    }
    let top_keys = yaml_keys_at_indent(text, line_starts, start, end, 0);
    // Do not hijack Kubernetes manifests.
    if top_keys.iter().any(|(_, k)| k == "apiVersion")
        && top_keys.iter().any(|(_, k)| k == "kind")
        && top_keys.iter().any(|(_, k)| k == "metadata")
    {
        return None;
    }

    let services_pos = top_keys.iter().position(|(_, k)| k == "services")?;
    let services_first = top_keys[services_pos].0;
    let services_next = top_keys.get(services_pos + 1).map_or(end, |k| k.0);
    if let Some((_, rest)) = yaml_mapping_key(line_text(text, line_starts, services_first).trim())
        && !yaml_strip_node_props(strip_yaml_comment(rest).trim()).is_empty()
    {
        return None;
    }
    let svc_indent = yaml_first_child_indent(text, line_starts, services_first + 1, services_next)?;
    let svc_keys = yaml_keys_at_indent(
        text,
        line_starts,
        services_first + 1,
        services_next,
        svc_indent,
    );
    if svc_keys.is_empty() {
        return None;
    }

    let mut services = Vec::with_capacity(svc_keys.len());
    for (spos, (sfirst, sname)) in svc_keys.iter().enumerate() {
        let snext = svc_keys.get(spos + 1).map_or(services_next, |s| s.0);
        services.push(parse_compose_service(
            text,
            line_starts,
            *sfirst,
            snext,
            sname.clone(),
        ));
    }

    let has_compose_signal = services
        .iter()
        .any(|s| s.image.is_some() || s.build.is_some() || s.total_ports > 0);
    if !is_docker_compose_path(file) && !has_compose_signal {
        return None;
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    for (pos, (first, key)) in top_keys.iter().enumerate() {
        let next = top_keys.get(pos + 1).map_or(end, |k| k.0);
        match key.as_str() {
            "services" => {
                for svc in &services {
                    let mut summary = Vec::new();
                    if let Some(ref img) = svc.image {
                        summary.push(format!("image={}", clip_label(img, 42)));
                    } else if let Some(ref bld) = svc.build {
                        summary.push(format!("build={}", clip_label(bld, 36)));
                    }
                    if !svc.ports.is_empty() {
                        let extra = svc.total_ports.saturating_sub(svc.ports.len());
                        let mut p = svc.ports.join(", ");
                        if extra > 0 {
                            p.push_str(&format!(", +{extra}"));
                        }
                        summary.push(format!("ports={p}"));
                    }
                    if !svc.depends_on.is_empty() {
                        let extra = svc.total_depends_on.saturating_sub(svc.depends_on.len());
                        let mut d = svc.depends_on.join(", ");
                        if extra > 0 {
                            d.push_str(&format!(", +{extra}"));
                        }
                        summary.push(format!("depends_on={d}"));
                    }
                    let base = format!("service.{}", svc.name);
                    out.push(Section {
                        name: format_bracketed_label(&base, &summary, 124),
                        kind: "service",
                        bytes: offset(svc.first)..offset(svc.next),
                        signature_start: offset(svc.first),
                        header_end: offset(svc.first),
                    });
                }
            }
            "volumes" | "networks" | "configs" | "secrets" => {
                // Only extract child key names (NEVER values, file paths, or secret literals).
                let mut child_preview = Vec::new();
                if let Some(child_indent) =
                    yaml_first_child_indent(text, line_starts, *first + 1, next)
                {
                    let children =
                        yaml_keys_at_indent(text, line_starts, *first + 1, next, child_indent);
                    let mut shown = 0usize;
                    let mut total_safe = 0usize;
                    for (cline, cname) in &children {
                        if yaml_key_is_escaped(line_text(text, line_starts, *cline), cname)
                            || YAML_SECRET_TOKEN.is_match(cname)
                            || yaml_has_credential_url(cname)
                            || justless_core::redact::finds_secret(cname)
                        {
                            continue;
                        }
                        total_safe += 1;
                        if shown < 3 {
                            child_preview.push(clip_label(cname, 24));
                            shown += 1;
                        }
                    }
                    let extra = total_safe.saturating_sub(shown);
                    if extra > 0 {
                        child_preview.push(format!("+{extra}"));
                    }
                }
                out.push(Section {
                    name: format_bracketed_label(key, &child_preview, 124),
                    kind: "section",
                    bytes: offset(*first)..offset(next),
                    signature_start: offset(*first),
                    header_end: offset(*first),
                });
            }
            _ => {
                let raw_val = yaml_mapping_key(line_text(text, line_starts, *first).trim())
                    .map_or("", |(_, rest)| rest);
                let has_inline_value = !strip_yaml_comment(raw_val).trim().is_empty();
                // Only `version` and `name` show their value: extension
                // fields (`x-*`) and anything else may hold credentials.
                let shows_value = matches!(key.as_str(), "version" | "name");
                out.push(Section {
                    name: clip_label(key, 96),
                    kind: if has_inline_value { "key" } else { "section" },
                    bytes: offset(*first)..offset(next),
                    signature_start: offset(*first),
                    header_end: if has_inline_value && shows_value {
                        offset(*first + 1)
                    } else {
                        offset(*first)
                    },
                });
            }
        }
    }

    (out.len() >= 2).then_some(out)
}

struct K8sDocInfo {
    start: usize,
    end: usize,
    section_kind: &'static str,
    label: String,
    has_rich_detail: bool,
    has_metadata: bool,
    has_body_section: bool,
    is_secret: bool,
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

fn is_helm_template_expr(s: &str) -> bool {
    s.starts_with("{{") && s.contains("}}")
}

/// Safe single-line scalar for non-secret Kubernetes / Helm summary fields.
fn k8s_safe_value(raw: &str) -> Option<&str> {
    if let Some(safe) = yaml_safe_scalar(raw) {
        return Some(safe);
    }
    if yaml_is_block_scalar_indicator(raw) {
        return None;
    }
    let stripped = yaml_strip_node_props(strip_yaml_comment(raw).trim());
    if !is_helm_template_expr(stripped) {
        return None;
    }
    let clean = yaml_clean_scalar(stripped);
    (!clean.is_empty()
        && !yaml_value_is_sensitive(clean)
        && !justless_core::redact::finds_secret(clean))
    .then_some(clean)
}

/// Resource names and namespaces (`db-creds`, `api-token-sync`) are identifiers,
/// not values, so credential-sounding words stay visible; detected secrets,
/// credential URLs, block scalars and flow collections never do.
fn k8s_name_value(raw: &str) -> Option<&str> {
    if let Some(safe) = k8s_safe_value(raw) {
        return Some(safe);
    }
    if yaml_is_block_scalar_indicator(raw) {
        return None;
    }
    let stripped = yaml_strip_node_props(strip_yaml_comment(raw).trim());
    if stripped.starts_with(['{', '[', '*']) {
        return None;
    }
    let clean = yaml_clean_scalar(stripped);
    is_k8s_safe_key_name(clean).then_some(clean)
}

fn is_k8s_safe_key_name(key: &str) -> bool {
    !key.is_empty()
        && !key.contains(['\\', '\n', '\r', '\t', ' '])
        && !YAML_SECRET_TOKEN.is_match(key)
        && !yaml_has_credential_url(key)
        && !justless_core::redact::finds_secret(key)
}

fn k8s_format_secret_keys(keys: &BTreeSet<String>) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    let safe: Vec<String> = keys
        .iter()
        .filter(|k| is_k8s_safe_key_name(k))
        .take(4)
        .map(|k| clip_label(k, 28))
        .collect();
    if safe.is_empty() {
        let count = keys.len();
        let noun = if count == 1 { "key" } else { "keys" };
        return Some(format!("{count} {noun}"));
    }
    let extra = keys.len().saturating_sub(safe.len());
    let mut list = safe.join(", ");
    if extra > 0 {
        list.push_str(&format!(", +{extra}"));
    }
    Some(format!("keys: [{list}]"))
}

fn k8s_mapping_key_names(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
    keys_out: &mut BTreeSet<String>,
) {
    if let Some(child_indent) = yaml_first_child_indent(text, line_starts, start, end) {
        for (line_idx, k) in yaml_keys_at_indent(text, line_starts, start, end, child_indent) {
            if !yaml_key_is_escaped(line_text(text, line_starts, line_idx), &k) {
                keys_out.insert(k);
            }
        }
    }
}

/// Extract key names only (NEVER secret values or `remoteRef` targets) from
/// `ExternalSecret` / `SealedSecret` `spec:` sections.
fn k8s_external_secret_summary(
    text: &str,
    line_starts: &[usize],
    spec_start: usize,
    spec_end: usize,
    keys_out: &mut BTreeSet<String>,
) -> Vec<String> {
    let mut refresh: Option<String> = None;
    let mut data_map_indent: Option<usize> = None;
    let mut data_map_child_indent: Option<usize> = None;

    yaml_visit_lines(
        text,
        line_starts,
        spec_start,
        spec_end,
        |_, indent, trimmed| {
            if let Some(parent_ind) = data_map_indent {
                if indent <= parent_ind {
                    data_map_indent = None;
                    data_map_child_indent = None;
                } else {
                    let target_ind = *data_map_child_indent.get_or_insert(indent);
                    if indent == target_ind
                        && !trimmed.starts_with('-')
                        && let Some((k, _)) = yaml_mapping_key(trimmed)
                        && !yaml_key_is_escaped(trimmed, k)
                    {
                        keys_out.insert(k.to_owned());
                    }
                    return true;
                }
            }

            let kv_str = trimmed
                .strip_prefix("- ")
                .map(str::trim_start)
                .unwrap_or(trimmed);
            if let Some((k, raw)) = yaml_mapping_key(kv_str) {
                match k {
                    "refreshInterval" if refresh.is_none() => {
                        let val = yaml_clean_scalar(raw);
                        if !val.is_empty()
                            && val
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
                        {
                            refresh = Some(val.to_owned());
                        }
                    }
                    "secretKey" => {
                        let val = yaml_clean_scalar(raw);
                        if is_k8s_safe_key_name(val) {
                            keys_out.insert(val.to_owned());
                        }
                    }
                    "encryptedData" | "data" | "stringData" => {
                        if let Some(entries) = yaml_flow_mapping_entries(raw) {
                            for (fk, _) in entries {
                                if is_k8s_safe_key_name(fk) {
                                    keys_out.insert(fk.to_owned());
                                }
                            }
                        } else if strip_yaml_comment(raw).trim().is_empty() && k != "data" {
                            data_map_indent = Some(indent);
                            data_map_child_indent = None;
                        } else if k == "data" && strip_yaml_comment(raw).trim().is_empty() {
                            // Distinguish `spec.target.template.data:` (mapping of key->val) from
                            // `spec.data:` (sequence of `- secretKey: ...`).
                            if indent >= 4 {
                                data_map_indent = Some(indent);
                                data_map_child_indent = None;
                            }
                        }
                    }
                    _ => {}
                }
            }
            true
        },
    );

    let mut parts = Vec::new();
    if let Some(r) = refresh {
        parts.push(format!("refresh={}", clip_label(&r, 16)));
    }
    parts
}

fn k8s_sequence_item_count(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
    min_indent: usize,
) -> usize {
    let mut item_indent: Option<usize> = None;
    let mut count = 0usize;
    yaml_visit_lines(text, line_starts, start, end, |_, indent, trimmed| {
        if indent < min_indent {
            return false;
        }
        let target = match item_indent {
            Some(ind) => ind,
            None => {
                if trimmed == "-" || trimmed.starts_with("- ") {
                    item_indent = Some(indent);
                    indent
                } else {
                    return false;
                }
            }
        };
        if indent == target && (trimmed == "-" || trimmed.starts_with("- ")) {
            count += 1;
        }
        true
    });
    count
}

fn k8s_workload_summary(
    text: &str,
    line_starts: &[usize],
    spec_start: usize,
    spec_end: usize,
) -> (Vec<String>, bool) {
    let mut replicas: Option<String> = None;
    let mut schedule: Option<String> = None;
    let mut images: Vec<String> = Vec::new();
    let mut total_images = 0usize;
    let mut container_names: Vec<String> = Vec::new();
    let mut total_containers = 0usize;
    let mut container_ports: Vec<String> = Vec::new();
    let mut total_ports = 0usize;

    if let Some(spec_indent) = yaml_first_child_indent(text, line_starts, spec_start, spec_end) {
        for (l, k) in yaml_keys_at_indent(text, line_starts, spec_start, spec_end, spec_indent) {
            if let Some((_, raw)) = yaml_mapping_key(line_text(text, line_starts, l).trim()) {
                let Some(val) = k8s_safe_value(raw) else {
                    continue;
                };
                match k.as_str() {
                    "replicas" if replicas.is_none() => replicas = Some(val.to_owned()),
                    "schedule" if schedule.is_none() => schedule = Some(val.to_owned()),
                    _ => {}
                }
            }
        }
    }

    let mut containers_indent: Option<usize> = None;
    let mut item_indent: Option<usize> = None;
    let mut prop_indent: Option<usize> = None;
    let mut ports_indent: Option<usize> = None;

    yaml_visit_lines(
        text,
        line_starts,
        spec_start,
        spec_end,
        |_, indent, trimmed| {
            if let Some(ci) = containers_indent
                && indent <= ci
            {
                containers_indent = None;
                item_indent = None;
                prop_indent = None;
                ports_indent = None;
            }
            if let Some(pi) = ports_indent
                && indent <= pi
            {
                ports_indent = None;
            }

            let is_dash = trimmed == "-" || trimmed.starts_with("- ");
            let kv_str = trimmed
                .strip_prefix("- ")
                .map(str::trim_start)
                .unwrap_or(trimmed);

            if let Some((k, raw)) = yaml_mapping_key(kv_str) {
                if matches!(k, "containers" | "initContainers")
                    && strip_yaml_comment(raw).trim().is_empty()
                {
                    containers_indent = Some(indent);
                    item_indent = None;
                    prop_indent = None;
                    ports_indent = None;
                    return true;
                }
                if k == "image"
                    && let Some(val) = k8s_safe_value(raw)
                {
                    total_images += 1;
                    if images.is_empty() {
                        images.push(val.to_owned());
                    }
                }
                if containers_indent.is_some() {
                    if is_dash {
                        let target_item = *item_indent.get_or_insert(indent);
                        if indent == target_item {
                            prop_indent = None;
                            ports_indent = None;
                            if k == "name"
                                && let Some(val) = k8s_safe_value(raw)
                            {
                                total_containers += 1;
                                if container_names.len() < 3 {
                                    container_names.push(clip_label(val, 24));
                                }
                            }
                        }
                    } else if let Some(target_item) = item_indent
                        && indent > target_item
                    {
                        let target_prop = *prop_indent.get_or_insert(indent);
                        if indent == target_prop {
                            if k == "name"
                                && let Some(val) = k8s_safe_value(raw)
                            {
                                total_containers += 1;
                                if container_names.len() < 3 {
                                    container_names.push(clip_label(val, 24));
                                }
                            } else if k == "ports" {
                                ports_indent = Some(indent);
                            }
                        }
                    }
                    if ports_indent.is_some()
                        && k == "containerPort"
                        && let Some(val) = k8s_safe_value(raw)
                    {
                        total_ports += 1;
                        if container_ports.len() < 3 {
                            container_ports.push(clip_label(val, 12));
                        }
                    }
                }
            }
            true
        },
    );

    let has_rich = total_images > 0 || schedule.is_some() || total_ports > 0;
    let mut parts = Vec::new();
    if let Some(r) = replicas {
        parts.push(format!("replicas={}", clip_label(&r, 12)));
    }
    if let Some(sched) = schedule {
        parts.push(format!("schedule={}", clip_label(&sched, 24)));
    }
    if let Some(first_img) = images.first() {
        let mut s = format!("image={}", clip_label(first_img, 42));
        if total_images > 1 {
            s.push_str(&format!(" +{}", total_images - 1));
        }
        parts.push(s);
    } else if !container_names.is_empty() {
        let extra = total_containers.saturating_sub(container_names.len());
        let mut s = format!("containers={}", container_names.join(", "));
        if extra > 0 {
            s.push_str(&format!(", +{extra}"));
        }
        parts.push(s);
    }
    if !container_ports.is_empty() {
        let extra = total_ports.saturating_sub(container_ports.len());
        let mut s = format!("ports={}", container_ports.join(", "));
        if extra > 0 {
            s.push_str(&format!(", +{extra}"));
        }
        parts.push(s);
    }
    (parts, has_rich)
}

fn k8s_service_summary(
    text: &str,
    line_starts: &[usize],
    spec_start: usize,
    spec_end: usize,
) -> (Vec<String>, bool) {
    let mut svc_type: Option<String> = None;
    let mut ports: Vec<String> = Vec::new();
    let mut total_ports = 0usize;

    if let Some(spec_indent) = yaml_first_child_indent(text, line_starts, spec_start, spec_end) {
        let props = yaml_keys_at_indent(text, line_starts, spec_start, spec_end, spec_indent);
        for (ppos, (pfirst, pkey)) in props.iter().enumerate() {
            let pnext = props.get(ppos + 1).map_or(spec_end, |p| p.0);
            match pkey.as_str() {
                "type" if svc_type.is_none() => {
                    if let Some((_, raw)) =
                        yaml_mapping_key(line_text(text, line_starts, *pfirst).trim())
                    {
                        let val = yaml_clean_scalar(raw);
                        if !val.is_empty() && !yaml_is_block_scalar_indicator(raw) {
                            svc_type = Some(val.to_owned());
                        }
                    }
                }
                "ports" if total_ports == 0 => {
                    yaml_visit_lines(text, line_starts, *pfirst + 1, pnext, |_, _, trimmed| {
                        let kv_str = trimmed
                            .strip_prefix("- ")
                            .map(str::trim_start)
                            .unwrap_or(trimmed);
                        if let Some(("port", raw)) = yaml_mapping_key(kv_str) {
                            let val = yaml_clean_scalar(raw);
                            if !val.is_empty() {
                                total_ports += 1;
                                if ports.len() < 3 {
                                    ports.push(clip_label(val, 12));
                                }
                            }
                        }
                        true
                    });
                }
                _ => {}
            }
        }
    }

    let has_rich = svc_type.is_some() || total_ports > 0;
    let mut parts = Vec::new();
    if let Some(t) = svc_type {
        parts.push(clip_label(&t, 20));
    }
    if !ports.is_empty() {
        let extra = total_ports.saturating_sub(ports.len());
        let mut s = format!("ports={}", ports.join(", "));
        if extra > 0 {
            s.push_str(&format!(", +{extra}"));
        }
        parts.push(s);
    }
    (parts, has_rich)
}

fn k8s_ingress_summary(
    text: &str,
    line_starts: &[usize],
    spec_start: usize,
    spec_end: usize,
) -> Vec<String> {
    let mut hosts = Vec::new();
    let mut total_hosts = 0usize;
    let mut paths = Vec::new();
    let mut total_paths = 0usize;
    let mut class_name: Option<String> = None;

    yaml_visit_lines(text, line_starts, spec_start, spec_end, |_, _, trimmed| {
        let kv_str = trimmed
            .strip_prefix("- ")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        if let Some((k, raw)) = yaml_mapping_key(kv_str)
            && let Some(val) = k8s_safe_value(raw)
        {
            match k {
                "host" => {
                    total_hosts += 1;
                    if hosts.len() < 2 {
                        hosts.push(clip_label(val, 32));
                    }
                }
                "path" => {
                    total_paths += 1;
                    if paths.len() < 2 {
                        paths.push(clip_label(val, 24));
                    }
                }
                "ingressClassName" if class_name.is_none() => {
                    class_name = Some(val.to_owned());
                }
                _ => {}
            }
        }
        true
    });

    let mut parts = Vec::new();
    if !hosts.is_empty() {
        let extra = total_hosts.saturating_sub(hosts.len());
        let mut s = hosts.join(", ");
        if extra > 0 {
            s.push_str(&format!(", +{extra}"));
        }
        parts.push(s);
    } else if let Some(cls) = class_name {
        parts.push(clip_label(&cls, 24));
    }
    if !paths.is_empty() {
        let extra = total_paths.saturating_sub(paths.len());
        let mut s = format!("paths={}", paths.join(", "));
        if extra > 0 {
            s.push_str(&format!(", +{extra}"));
        }
        parts.push(s);
    }
    parts
}

fn k8s_hpa_summary(
    text: &str,
    line_starts: &[usize],
    spec_start: usize,
    spec_end: usize,
) -> Vec<String> {
    let mut min_r: Option<String> = None;
    let mut max_r: Option<String> = None;
    let mut target_name: Option<String> = None;
    let mut in_target = false;
    let mut target_indent = 0usize;

    yaml_visit_lines(
        text,
        line_starts,
        spec_start,
        spec_end,
        |_, indent, trimmed| {
            if in_target && indent <= target_indent {
                in_target = false;
            }
            if let Some((k, raw)) = yaml_mapping_key(trimmed) {
                if k == "scaleTargetRef" {
                    in_target = true;
                    target_indent = indent;
                } else if in_target && k == "name" && target_name.is_none() {
                    if let Some(v) = k8s_safe_value(raw) {
                        target_name = Some(v.to_owned());
                    }
                } else if !in_target {
                    match k {
                        "minReplicas" if min_r.is_none() => {
                            if let Some(v) = k8s_safe_value(raw) {
                                min_r = Some(v.to_owned());
                            }
                        }
                        "maxReplicas" if max_r.is_none() => {
                            if let Some(v) = k8s_safe_value(raw) {
                                max_r = Some(v.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
            }
            true
        },
    );

    let mut parts = Vec::new();
    if let Some(t) = target_name {
        parts.push(format!("target={}", clip_label(&t, 28)));
    }
    match (min_r, max_r) {
        (Some(lo), Some(hi)) => parts.push(format!("replicas={lo}..{hi}")),
        (None, Some(hi)) => parts.push(format!("max={hi}")),
        (Some(lo), None) => parts.push(format!("min={lo}")),
        (None, None) => {}
    }
    parts
}

fn k8s_triggers_summary(
    text: &str,
    line_starts: &[usize],
    spec_start: usize,
    spec_end: usize,
) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(spec_indent) = yaml_first_child_indent(text, line_starts, spec_start, spec_end) {
        let props = yaml_keys_at_indent(text, line_starts, spec_start, spec_end, spec_indent);
        for (ppos, (pfirst, pkey)) in props.iter().enumerate() {
            let pnext = props.get(ppos + 1).map_or(spec_end, |p| p.0);
            if pkey == "triggers" {
                let count =
                    k8s_sequence_item_count(text, line_starts, *pfirst + 1, pnext, spec_indent + 1);
                if count > 0 {
                    let noun = if count == 1 { "trigger" } else { "triggers" };
                    parts.push(format!("{count} {noun}"));
                }
            }
        }
    }
    parts
}

fn parse_k8s_doc(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Option<K8sDocInfo> {
    let top_keys = yaml_keys_at_indent(text, line_starts, start, end, 0);
    let mut has_api_version = false;
    let mut kind: Option<String> = None;
    let mut metadata_span: Option<(usize, usize)> = None;
    let mut spec_span: Option<(usize, usize)> = None;
    let mut rules_span: Option<(usize, usize)> = None;
    let mut secret_type: Option<String> = None;
    let mut data_spans: Vec<(usize, usize)> = Vec::new();
    let mut metadata_flow: Option<Vec<(&str, &str)>> = None;
    let mut flow_data_keys: BTreeSet<String> = BTreeSet::new();
    let mut has_body_section = false;

    for (pos, (first, key)) in top_keys.iter().enumerate() {
        let next = top_keys.get(pos + 1).map_or(end, |k| k.0);
        let raw_val =
            yaml_mapping_key(line_text(text, line_starts, *first).trim()).map_or("", |(_, v)| v);
        match key.as_str() {
            "apiVersion" => {
                if !yaml_clean_scalar(raw_val).is_empty() {
                    has_api_version = true;
                }
            }
            "kind" => {
                let stripped = yaml_strip_node_props(strip_yaml_comment(raw_val).trim());
                let val = yaml_clean_scalar(stripped);
                if !val.is_empty()
                    && !yaml_is_block_scalar_indicator(raw_val)
                    && !stripped.starts_with(['{', '[', '*', '!'])
                    && !val.contains('\\')
                {
                    kind = Some(val.to_owned());
                }
            }
            "metadata" => {
                metadata_span = Some((*first + 1, next));
                metadata_flow = yaml_flow_mapping_entries(raw_val);
            }
            "spec" => {
                spec_span = Some((*first + 1, next));
                has_body_section = true;
            }
            "rules" => {
                rules_span = Some((*first + 1, next));
                has_body_section = true;
            }
            "subjects" | "roleRef" | "webhooks" | "triggers" => {
                has_body_section = true;
            }
            "type" => {
                let stripped = yaml_strip_node_props(strip_yaml_comment(raw_val).trim());
                let val = yaml_clean_scalar(stripped);
                if !val.is_empty()
                    && !yaml_is_block_scalar_indicator(raw_val)
                    && !stripped.starts_with(['{', '['])
                    && !YAML_SECRET_TOKEN.is_match(val)
                    && !yaml_has_credential_url(val)
                {
                    secret_type = Some(val.to_owned());
                }
            }
            "data" | "stringData" | "binaryData" => {
                has_body_section = true;
                data_spans.push((*first + 1, next));
                // Collect only the key names of a flow map (`data: {a: "1"}`), never its values.
                if let Some(entries) = yaml_flow_mapping_entries(raw_val) {
                    flow_data_keys.extend(entries.into_iter().map(|(k, _)| k.to_owned()));
                }
            }
            _ => {}
        }
    }

    if !has_api_version {
        return None;
    }
    let kind = kind?;
    let has_metadata = metadata_span.is_some();
    // `List`/`SecretList` documents carry no `metadata:` of their own.
    let (meta_start, meta_end) = match metadata_span {
        Some(span) => span,
        None if kind.ends_with("List") => (end, end),
        None => return None,
    };

    let mut meta_name: Option<String> = None;
    let mut meta_gen_name: Option<String> = None;
    let mut meta_namespace: Option<String> = None;
    for (k, raw) in metadata_flow.unwrap_or_default() {
        let Some(val) = k8s_name_value(raw) else {
            continue;
        };
        match k {
            "name" if meta_name.is_none() => meta_name = Some(val.to_owned()),
            "generateName" if meta_gen_name.is_none() => meta_gen_name = Some(val.to_owned()),
            "namespace" if meta_namespace.is_none() => meta_namespace = Some(val.to_owned()),
            _ => {}
        }
    }
    if let Some(meta_indent) = yaml_first_child_indent(text, line_starts, meta_start, meta_end) {
        for (l, k) in yaml_keys_at_indent(text, line_starts, meta_start, meta_end, meta_indent) {
            if let Some((_, raw)) = yaml_mapping_key(line_text(text, line_starts, l).trim()) {
                let Some(val) = k8s_name_value(raw) else {
                    continue;
                };
                match k.as_str() {
                    "name" if meta_name.is_none() => meta_name = Some(val.to_owned()),
                    "generateName" if meta_gen_name.is_none() => {
                        meta_gen_name = Some(val.to_owned())
                    }
                    "namespace" if meta_namespace.is_none() => {
                        meta_namespace = Some(val.to_owned())
                    }
                    _ => {}
                }
            }
        }
    }

    let section_kind = k8s_section_kind(&kind);
    let resource_name = meta_name.or(meta_gen_name);
    let base = if section_kind == "resource" {
        match (&meta_namespace, &resource_name) {
            (Some(ns), Some(n)) => format!("{kind}/{ns}/{n}"),
            (None, Some(n)) => format!("{kind}/{n}"),
            (Some(ns), None) => format!("{kind}/{ns}"),
            (None, None) => kind.clone(),
        }
    } else {
        match (&meta_namespace, &resource_name) {
            (Some(ns), Some(n)) => format!("{ns}/{n}"),
            (None, Some(n)) => n.clone(),
            (Some(ns), None) => ns.clone(),
            (None, None) => kind.clone(),
        }
    };

    let mut has_rich_detail = meta_namespace.is_some();
    let mut summary: Vec<String> = Vec::new();
    let lower_kind = kind.to_ascii_lowercase();
    let is_secret = yaml_kind_is_secret(&kind);

    match lower_kind.as_str() {
        "secret" => {
            // Security contract: NEVER read or print Secret `data:`/`stringData:` values!
            has_rich_detail = true;
            if let Some(t) = secret_type {
                summary.push(clip_label(&t, 28));
            }
            let mut key_names = flow_data_keys.clone();
            for &(ds, de) in &data_spans {
                k8s_mapping_key_names(text, line_starts, ds, de, &mut key_names);
            }
            if let Some(keys_label) = k8s_format_secret_keys(&key_names) {
                summary.push(keys_label);
            }
        }
        "externalsecret" | "sealedsecret" => {
            // Security contract: NEVER read or print inline data or remoteRef values!
            has_rich_detail = true;
            let mut key_names = flow_data_keys.clone();
            for &(ds, de) in &data_spans {
                k8s_mapping_key_names(text, line_starts, ds, de, &mut key_names);
            }
            if let Some((ss, se)) = spec_span {
                summary.extend(k8s_external_secret_summary(
                    text,
                    line_starts,
                    ss,
                    se,
                    &mut key_names,
                ));
            }
            if let Some(keys_label) = k8s_format_secret_keys(&key_names) {
                summary.push(keys_label);
            }
        }
        "configmap" => {
            has_rich_detail = true;
            let mut key_names = flow_data_keys.clone();
            for &(ds, de) in &data_spans {
                k8s_mapping_key_names(text, line_starts, ds, de, &mut key_names);
            }
            let count = key_names.len();
            if count > 0 {
                let noun = if count == 1 { "key" } else { "keys" };
                summary.push(format!("{count} {noun}"));
            }
        }
        "deployment"
        | "statefulset"
        | "daemonset"
        | "replicaset"
        | "replicationcontroller"
        | "job"
        | "cronjob"
        | "pod" => {
            if let Some((ss, se)) = spec_span {
                let (parts, rich) = k8s_workload_summary(text, line_starts, ss, se);
                summary.extend(parts);
                has_rich_detail |= rich;
            }
        }
        "service" => {
            if let Some((ss, se)) = spec_span {
                let (parts, rich) = k8s_service_summary(text, line_starts, ss, se);
                summary.extend(parts);
                has_rich_detail |= rich;
            }
        }
        "ingress" => {
            has_rich_detail = true;
            if let Some((ss, se)) = spec_span {
                summary.extend(k8s_ingress_summary(text, line_starts, ss, se));
            }
        }
        "role" | "clusterrole" => {
            has_rich_detail = true;
            if let Some((rs, re)) = rules_span {
                let count = k8s_sequence_item_count(text, line_starts, rs, re, 0);
                if count > 0 {
                    let noun = if count == 1 { "rule" } else { "rules" };
                    summary.push(format!("{count} {noun}"));
                }
            }
        }
        "horizontalpodautoscaler" => {
            has_rich_detail = true;
            if let Some((ss, se)) = spec_span {
                summary.extend(k8s_hpa_summary(text, line_starts, ss, se));
            }
        }
        "scaledobject" | "trigger" => {
            has_rich_detail = true;
            if let Some((ss, se)) = spec_span {
                summary.extend(k8s_triggers_summary(text, line_starts, ss, se));
            }
        }
        _ => {
            if is_secret {
                has_rich_detail = true;
                let mut key_names = flow_data_keys.clone();
                for &(ds, de) in &data_spans {
                    k8s_mapping_key_names(text, line_starts, ds, de, &mut key_names);
                }
                if let Some(keys_label) = k8s_format_secret_keys(&key_names) {
                    summary.push(keys_label);
                }
            }
        }
    }

    Some(K8sDocInfo {
        start,
        end,
        section_kind,
        label: format_bracketed_label(&base, &summary, 124),
        has_rich_detail,
        has_metadata,
        has_body_section,
        is_secret,
    })
}

fn k8s_multi_doc_sections(
    text: &str,
    line_starts: &[usize],
    docs: &[(usize, usize)],
) -> Option<Vec<Section>> {
    if docs.len() < 2 || yaml_has_unclosed_quote(text, line_starts, 0, line_starts.len()) {
        return None;
    }

    let mut parsed = Vec::with_capacity(docs.len());
    for &(start, end) in docs {
        parsed.push(parse_k8s_doc(text, line_starts, start, end)?);
    }

    // Activate enriched Kubernetes resource outlining for manifests with
    // namespaces, workload images/ports, service types/ports, ConfigMap/Secret/
    // RBAC/Ingress resources, 3+ documents, or substantial length so tiny
    // synthetic stub fixtures keep the compact generic multi-doc YAML view.
    let rich =
        docs.len() >= 3 || line_starts.len() >= 20 || parsed.iter().any(|d| d.has_rich_detail);
    if !rich {
        return None;
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(parsed.len());
    for doc in parsed {
        out.push(Section {
            name: doc.label,
            kind: doc.section_kind,
            bytes: offset(doc.start)..offset(doc.end),
            signature_start: offset(doc.start),
            header_end: offset(doc.start),
        });
    }
    Some(out)
}

fn k8s_single_doc_sections(
    text: &str,
    line_starts: &[usize],
    start: usize,
    end: usize,
) -> Option<Vec<Section>> {
    if yaml_has_unclosed_quote(text, line_starts, start, end) {
        return None;
    }
    let doc = parse_k8s_doc(text, line_starts, start, end)?;
    if !doc.has_metadata || !doc.has_body_section {
        return None;
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    out.push(Section {
        name: doc.label,
        kind: doc.section_kind,
        bytes: offset(doc.start)..offset(doc.end),
        signature_start: offset(doc.start),
        header_end: offset(doc.start),
    });

    let top_keys = yaml_keys_at_indent(text, line_starts, start, end, 0);
    let secret_doc = doc.is_secret || yaml_doc_is_secret(text, line_starts, start, end);
    for (pos, (first, key)) in top_keys.iter().enumerate() {
        let next = top_keys.get(pos + 1).map_or(end, |k| k.0);
        if matches!(key.as_str(), "apiVersion" | "kind") {
            continue;
        }
        let raw_line = line_text(text, line_starts, *first);
        let key_escaped = yaml_key_is_escaped(raw_line, key);
        out.push(Section {
            name: key.clone(),
            kind: "section",
            bytes: offset(*first)..offset(next),
            signature_start: offset(*first),
            header_end: offset(*first),
        });
        // Expand multi-line non-secret `spec` / `rules` children for fast navigation.
        if !secret_doc
            && !key_escaped
            && !yaml_is_secret_data_key(key)
            && key == "spec"
            && next.saturating_sub(*first) >= 10
            && let Some(child_indent) = yaml_first_child_indent(text, line_starts, *first + 1, next)
        {
            let children = yaml_keys_at_indent(text, line_starts, *first + 1, next, child_indent);
            if should_expand_children(children.len(), next, &children) {
                for (cpos, (cfirst, ckey)) in children.iter().enumerate() {
                    let cnext = children.get(cpos + 1).map_or(next, |c| c.0);
                    out.push(Section {
                        name: format!("spec.{ckey}"),
                        kind: "section",
                        bytes: offset(*cfirst)..offset(cnext),
                        signature_start: offset(*cfirst),
                        header_end: offset(*cfirst),
                    });
                }
            }
        }
    }

    (out.len() >= 2).then_some(out)
}

// ---------------------------------------------------------------------------
// JSON / JSONC
// ---------------------------------------------------------------------------

struct JsonMember {
    name: String,
    key_start: usize,
    val_start: usize,
    val_end: usize,
    children: Vec<JsonMember>,
}

struct JsonElement {
    label: Option<String>,
    start: usize,
    end: usize,
    is_composite: bool,
}

enum JsonRoot {
    Object(Vec<JsonMember>),
    Array(Vec<JsonElement>),
}

fn json_sections(file: &str, text: &str, line_starts: &[usize], json5: bool) -> Vec<Section> {
    let mut parser = JsonScanner::new(text, json5);
    let Some(root) = parser.parse_root() else {
        return Vec::new();
    };
    let is_k8s_secret = match &root {
        JsonRoot::Object(members) => json_object_is_k8s_secret(text, members, json5),
        JsonRoot::Array(elements) => json_array_has_k8s_secret(text, elements, json5),
    };
    let hide_values = is_tfvars_json_file(file) || is_k8s_secret;
    let mut sections = match root {
        JsonRoot::Object(members) => {
            json_object_sections(file, text, line_starts, &members, json5, hide_values)
        }
        JsonRoot::Array(elements) => json_array_sections(text, line_starts, &elements, hide_values),
    };
    for section in &mut sections {
        let sig = text
            .get(section.signature_start..section.header_end)
            .unwrap_or_default();
        if hide_values || assignment_is_sensitive(&section.name, sig) {
            let safe = section.bytes.start;
            section.signature_start = safe;
            section.header_end = safe;
        }
    }
    if sections.is_empty() && is_k8s_secret && !text.is_empty() {
        let offset = |line: usize| line_offset(line_starts, text.len(), line);
        let total = line_starts.len().max(1);
        for line in (0..total).step_by(80) {
            let end = offset(line + 80);
            sections.push(Section {
                name: format!("lines-{}", line + 1),
                kind: "text",
                bytes: offset(line)..end,
                signature_start: offset(line),
                header_end: offset(line),
            });
        }
    }
    sections
}

fn is_package_json_file(file: &str) -> bool {
    Path::new(file)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("package.json"))
}

fn json_object_sections(
    file: &str,
    text: &str,
    line_starts: &[usize],
    members: &[JsonMember],
    json5: bool,
    hide_values: bool,
) -> Vec<Section> {
    if members.is_empty() {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let distinct_top_lines: BTreeSet<usize> = members
        .iter()
        .map(|m| line_of(line_starts, m.key_start))
        .collect();
    let minified = distinct_top_lines.len() < 2 && text.len() > MINIFIED_THRESHOLD;
    let expand_single_minified = !hide_values
        && minified
        && members.len() == 1
        && (2..=64).contains(&members[0].children.len());
    if !minified
        && distinct_top_lines.len() < 2
        && !(!hide_values && members.len() == 1 && json_should_expand(&members[0], line_starts))
    {
        return Vec::new();
    }
    if minified && members.len() < 2 && !expand_single_minified {
        return Vec::new();
    }

    if !hide_values {
        if let Some(openapi) = openapi_json_sections(text, line_starts, members, minified, json5) {
            return openapi;
        }
        if let Some(asyncapi) = asyncapi_json_sections(text, line_starts, members, minified, json5)
        {
            return asyncapi;
        }
        if !minified
            && is_package_json_file(file)
            && let Some(pkg) = package_json_sections(text, line_starts, members, json5)
        {
            return pkg;
        }
    }

    let mut out = Vec::new();
    for (idx, member) in members.iter().enumerate() {
        let first_line = line_of(line_starts, member.key_start);
        let last_line = line_of(line_starts, member.val_end.saturating_sub(1));
        let prev_ends_here = idx > 0
            && line_of(line_starts, members[idx - 1].val_end.saturating_sub(1)) == first_line;
        let next_starts_here = members
            .get(idx + 1)
            .is_some_and(|next| line_of(line_starts, next.key_start) == last_line);

        let bytes = if !minified && !prev_ends_here && !next_starts_here {
            offset(first_line)..offset(last_line + 1)
        } else {
            member.key_start..member.val_end
        };
        let (signature_start, header_end) = if hide_values {
            (bytes.start, bytes.start)
        } else {
            let header_end = if first_line == last_line && member.val_end - member.key_start > 80 {
                member.val_start.min(bytes.end)
            } else {
                offset(first_line + 1).min(bytes.end)
            };
            (member.key_start, header_end)
        };
        out.push(Section {
            name: member.name.clone(),
            kind: if is_tfvars_json_file(file) {
                "var"
            } else {
                "key"
            },
            bytes,
            signature_start,
            header_end,
        });

        let expand_children = !hide_values
            && (json_should_expand(member, line_starts) || (expand_single_minified && idx == 0));
        if expand_children {
            for child in &member.children {
                let cfirst = line_of(line_starts, child.key_start);
                let clast = line_of(line_starts, child.val_end.saturating_sub(1));
                let cbytes = if minified {
                    child.key_start..child.val_end
                } else {
                    offset(cfirst)..offset(clast + 1)
                };
                let cheader = if cfirst == clast && child.val_end - child.key_start > 80 {
                    child.val_start.min(cbytes.end)
                } else {
                    offset(cfirst + 1).min(cbytes.end)
                };
                out.push(Section {
                    name: format!("{}.{}", member.name, child.name),
                    kind: "section",
                    bytes: cbytes,
                    signature_start: child.key_start,
                    header_end: cheader,
                });
            }
        }
    }
    if out.len() < 2 {
        return Vec::new();
    }
    out
}

fn json_string_array_at(text: &str, start: usize, end: usize, json5: bool) -> Option<Vec<String>> {
    let slice = text.get(start..end)?;
    if !slice.starts_with('[') {
        return None;
    }
    let mut scanner = JsonScanner::new(slice, json5);
    let JsonRoot::Array(elements) = scanner.parse_root()? else {
        return None;
    };
    let mut out = Vec::with_capacity(elements.len());
    for elem in elements {
        if let Some(raw) = slice.get(elem.start..elem.end)
            && let Some(decoded) = decode_json_string_literal(raw, json5)
            && !decoded.is_empty()
            && !yaml_value_is_sensitive(&decoded)
            && !justless_core::redact::finds_secret(&decoded)
        {
            out.push(decoded);
        }
    }
    Some(out)
}

fn package_json_member_bytes(
    text: &str,
    line_starts: &[usize],
    siblings: &[JsonMember],
    idx: usize,
) -> Range<usize> {
    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let member = &siblings[idx];
    let first_line = line_of(line_starts, member.key_start);
    let last_line = line_of(line_starts, member.val_end.saturating_sub(1));
    let prev_ends_here =
        idx > 0 && line_of(line_starts, siblings[idx - 1].val_end.saturating_sub(1)) == first_line;
    let next_starts_here = siblings
        .get(idx + 1)
        .is_some_and(|next| line_of(line_starts, next.key_start) == last_line);
    let line_start = offset(first_line);
    let line_end = offset(last_line + 1);
    let prefix_ok = text
        .get(line_start..member.key_start)
        .is_some_and(|p| p.trim().is_empty());
    let suffix_ok = text.get(member.val_end..line_end).is_some_and(|s| {
        let rest = s.trim();
        let rest = rest.strip_prefix(',').unwrap_or(rest).trim();
        rest.is_empty() || rest.starts_with("//") || rest.starts_with("/*")
    });
    if !prev_ends_here && !next_starts_here && prefix_ok && suffix_ok {
        line_start..line_end
    } else {
        member.key_start..member.val_end
    }
}

fn is_package_json_meta_key(name: &str, line_span: usize) -> bool {
    matches!(
        name,
        "name"
            | "version"
            | "description"
            | "private"
            | "type"
            | "license"
            | "author"
            | "contributors"
            | "maintainers"
            | "repository"
            | "homepage"
            | "bugs"
            | "keywords"
            | "funding"
            | "main"
            | "module"
            | "browser"
            | "types"
            | "typings"
            | "bin"
            | "files"
            | "man"
            | "directories"
            | "sideEffects"
            | "packageManager"
            | "os"
            | "cpu"
    ) || (name == "engines" && line_span <= 6)
}

fn package_json_safe_str(text: &str, member: &JsonMember, json5: bool) -> Option<String> {
    let raw = text.get(member.val_start..member.val_end)?;
    let val = decode_json_string_literal(raw, json5)?;
    (!val.is_empty()
        && !val.contains(['\n', '\r'])
        && !yaml_value_is_sensitive(&val)
        && !justless_core::redact::finds_secret(&val))
    .then_some(val)
}

fn package_json_format_preview(items: &[String], max_shown: usize, max_item: usize) -> String {
    let shown: Vec<String> = items
        .iter()
        .take(max_shown)
        .map(|s| clip_label(s, max_item))
        .collect();
    let extra = items.len().saturating_sub(shown.len());
    let mut out = shown.join(", ");
    if extra > 0 {
        out.push_str(&format!(", +{extra}"));
    }
    out
}

fn package_json_sections(
    text: &str,
    line_starts: &[usize],
    members: &[JsonMember],
    json5: bool,
) -> Option<Vec<Section>> {
    if json_object_is_k8s_secret(text, members, json5) {
        return None;
    }
    let has_pkg_signal = members.iter().any(|m| {
        matches!(
            m.name.as_str(),
            "name"
                | "version"
                | "scripts"
                | "dependencies"
                | "devDependencies"
                | "peerDependencies"
                | "optionalDependencies"
                | "workspaces"
                | "exports"
                | "overrides"
                | "resolutions"
                | "packageManager"
                | "private"
        )
    });
    if !has_pkg_signal {
        return None;
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out: Vec<Section> = Vec::new();
    let mut idx = 0usize;

    while idx < members.len() {
        let member = &members[idx];
        let first_line = line_of(line_starts, member.key_start);
        let last_line = line_of(line_starts, member.val_end.saturating_sub(1));
        let span_lines = last_line.saturating_sub(first_line) + 1;

        // Group contiguous top-level metadata keys into a single compact `metadata` section.
        // Allowlisted manifest fields only; the row shows no raw values, and its
        // label uses only values that pass the secret checks.
        if is_package_json_meta_key(&member.name, span_lines) {
            let run_start = idx;
            let mut run_end = idx + 1;
            while run_end < members.len() {
                let m = &members[run_end];
                let fl = line_of(line_starts, m.key_start);
                let ll = line_of(line_starts, m.val_end.saturating_sub(1));
                if is_package_json_meta_key(&m.name, ll.saturating_sub(fl) + 1) {
                    run_end += 1;
                } else {
                    break;
                }
            }
            let start_bytes = package_json_member_bytes(text, line_starts, members, run_start);
            let end_bytes = package_json_member_bytes(text, line_starts, members, run_end - 1);
            let bytes = start_bytes.start..end_bytes.end;

            let mut pkg_name: Option<String> = None;
            let mut pkg_ver: Option<String> = None;
            let mut pkg_private = false;
            let mut pkg_type: Option<String> = None;
            let mut pkg_pm: Option<String> = None;
            for m in &members[run_start..run_end] {
                match m.name.as_str() {
                    "name" if pkg_name.is_none() => {
                        pkg_name = package_json_safe_str(text, m, json5);
                    }
                    "version" if pkg_ver.is_none() => {
                        pkg_ver = package_json_safe_str(text, m, json5);
                    }
                    "private" => {
                        if text.get(m.val_start..m.val_end) == Some("true") {
                            pkg_private = true;
                        }
                    }
                    "type" if pkg_type.is_none() => {
                        pkg_type = package_json_safe_str(text, m, json5);
                    }
                    "packageManager" if pkg_pm.is_none() => {
                        pkg_pm = package_json_safe_str(text, m, json5);
                    }
                    _ => {}
                }
            }
            let mut parts = Vec::new();
            match (pkg_name, pkg_ver) {
                (Some(n), Some(v)) => {
                    parts.push(format!("{}@{}", clip_label(&n, 36), clip_label(&v, 20)))
                }
                (Some(n), None) => parts.push(clip_label(&n, 40)),
                (None, Some(v)) => parts.push(clip_label(&v, 20)),
                (None, None) => {}
            }
            if pkg_private {
                parts.push("private".into());
            }
            if let Some(t) = pkg_type {
                parts.push(clip_label(&t, 16));
            }
            if let Some(pm) = pkg_pm {
                parts.push(clip_label(&pm, 24));
            }
            if parts.is_empty() {
                let keys: Vec<String> = members[run_start..run_end]
                    .iter()
                    .map(|m| m.name.clone())
                    .collect();
                parts.push(package_json_format_preview(&keys, 3, 20));
            }
            out.push(Section {
                name: format_bracketed_label("metadata", &parts, 124),
                kind: "section",
                bytes: bytes.clone(),
                signature_start: bytes.start,
                header_end: bytes.start,
            });
            idx = run_end;
            continue;
        }

        let bytes = package_json_member_bytes(text, line_starts, members, idx);
        match member.name.as_str() {
            "scripts" => {
                let count = member.children.len();
                let summary = if count > 0 {
                    let noun = if count == 1 { "script" } else { "scripts" };
                    vec![format!("{count} {noun}")]
                } else {
                    Vec::new()
                };
                out.push(Section {
                    name: format_bracketed_label("scripts", &summary, 124),
                    kind: "section",
                    bytes: bytes.clone(),
                    signature_start: bytes.start,
                    header_end: bytes.start,
                });
                if (1..=128).contains(&count) {
                    for (cidx, child) in member.children.iter().enumerate() {
                        let cbytes =
                            package_json_member_bytes(text, line_starts, &member.children, cidx);
                        let (sig_start, sig_end) = if child.val_start >= cbytes.start
                            && child.val_end <= cbytes.end
                            && line_of(line_starts, child.val_start)
                                == line_of(line_starts, child.val_end.saturating_sub(1))
                        {
                            (child.val_start, child.val_end)
                        } else {
                            (cbytes.start, cbytes.start)
                        };
                        out.push(Section {
                            name: clip_label(&child.name, 96),
                            kind: "script",
                            bytes: cbytes,
                            signature_start: sig_start,
                            header_end: sig_end,
                        });
                    }
                }
            }
            "workspaces" => {
                let mut ws_items =
                    json_string_array_at(text, member.val_start, member.val_end, json5)
                        .unwrap_or_default();
                if ws_items.is_empty()
                    && let Some(pkgs) = member.children.iter().find(|c| c.name == "packages")
                {
                    ws_items = json_string_array_at(text, pkgs.val_start, pkgs.val_end, json5)
                        .unwrap_or_default();
                }
                let summary = if ws_items.is_empty() {
                    Vec::new()
                } else {
                    vec![package_json_format_preview(&ws_items, 3, 28)]
                };
                out.push(Section {
                    name: format_bracketed_label("workspaces", &summary, 124),
                    kind: "section",
                    bytes: bytes.clone(),
                    signature_start: bytes.start,
                    header_end: bytes.start,
                });
            }
            "exports" => {
                if !member.children.is_empty() {
                    let count = member.children.len();
                    let noun = if count == 1 { "subpath" } else { "subpaths" };
                    out.push(Section {
                        name: format_bracketed_label("exports", &[format!("{count} {noun}")], 124),
                        kind: "section",
                        bytes: bytes.clone(),
                        signature_start: bytes.start,
                        header_end: bytes.start,
                    });
                    if count <= 48 {
                        for (cidx, child) in member.children.iter().enumerate() {
                            let cbytes = package_json_member_bytes(
                                text,
                                line_starts,
                                &member.children,
                                cidx,
                            );
                            if let Some(conds) =
                                parse_json_object_at(text, child.val_start, child.val_end, json5)
                            {
                                let cond_names: Vec<String> =
                                    conds.iter().map(|c| c.name.clone()).collect();
                                let summary = if cond_names.is_empty() {
                                    Vec::new()
                                } else {
                                    vec![package_json_format_preview(&cond_names, 4, 20)]
                                };
                                out.push(Section {
                                    name: format_bracketed_label(&child.name, &summary, 120),
                                    kind: "export",
                                    bytes: cbytes.clone(),
                                    signature_start: cbytes.start,
                                    header_end: cbytes.start,
                                });
                            } else {
                                let (sig_start, sig_end) = if child.val_start >= cbytes.start
                                    && child.val_end <= cbytes.end
                                    && line_of(line_starts, child.val_start)
                                        == line_of(line_starts, child.val_end.saturating_sub(1))
                                {
                                    (child.val_start, child.val_end)
                                } else {
                                    (cbytes.start, cbytes.start)
                                };
                                out.push(Section {
                                    name: clip_label(&child.name, 96),
                                    kind: "export",
                                    bytes: cbytes,
                                    signature_start: sig_start,
                                    header_end: sig_end,
                                });
                            }
                        }
                    }
                } else {
                    let (sig_start, sig_end) = if member.val_start >= bytes.start
                        && member.val_end <= bytes.end
                        && first_line == last_line
                    {
                        (member.val_start, member.val_end)
                    } else {
                        (bytes.start, bytes.start)
                    };
                    out.push(Section {
                        name: "exports".into(),
                        kind: "export",
                        bytes,
                        signature_start: sig_start,
                        header_end: sig_end,
                    });
                }
            }
            "dependencies"
            | "devDependencies"
            | "peerDependencies"
            | "optionalDependencies"
            | "bundledDependencies"
            | "bundleDependencies"
            | "overrides"
            | "resolutions" => {
                let mut dep_names: Vec<String> = member
                    .children
                    .iter()
                    .map(|c| c.name.clone())
                    .filter(|n| {
                        !yaml_value_is_sensitive(n) && !justless_core::redact::finds_secret(n)
                    })
                    .collect();
                if dep_names.is_empty()
                    && let Some(arr) =
                        json_string_array_at(text, member.val_start, member.val_end, json5)
                {
                    dep_names = arr;
                }
                let total = if !member.children.is_empty() {
                    member.children.len()
                } else {
                    dep_names.len()
                };
                let summary = if total > 0 {
                    let preview = package_json_format_preview(&dep_names, 3, 28);
                    if preview.is_empty() {
                        vec![format!("{total}")]
                    } else {
                        vec![format!("{total}: {preview}")]
                    }
                } else {
                    Vec::new()
                };
                out.push(Section {
                    name: format_bracketed_label(&member.name, &summary, 124),
                    kind: "deps",
                    bytes: bytes.clone(),
                    signature_start: bytes.start,
                    header_end: bytes.start,
                });
            }
            _ => {
                let is_single_line = first_line == last_line;
                let (sig_start, header_end) = if is_single_line {
                    let end = if member.val_end - member.key_start > 80 {
                        member.val_start.min(bytes.end)
                    } else {
                        offset(first_line + 1).min(bytes.end)
                    };
                    (member.key_start, end)
                } else {
                    (bytes.start, bytes.start)
                };
                out.push(Section {
                    name: clip_label(&member.name, 96),
                    kind: if is_single_line { "key" } else { "section" },
                    bytes,
                    signature_start: sig_start,
                    header_end,
                });
                if json_should_expand(member, line_starts) {
                    for (cidx, child) in member.children.iter().enumerate() {
                        let cfirst = line_of(line_starts, child.key_start);
                        let clast = line_of(line_starts, child.val_end.saturating_sub(1));
                        let cbytes =
                            package_json_member_bytes(text, line_starts, &member.children, cidx);
                        let cheader = if cfirst == clast && child.val_end - child.key_start > 80 {
                            child.val_start.min(cbytes.end)
                        } else {
                            offset(cfirst + 1).min(cbytes.end)
                        };
                        out.push(Section {
                            name: format!("{}.{}", member.name, child.name),
                            kind: "section",
                            bytes: cbytes,
                            signature_start: child.key_start,
                            header_end: cheader,
                        });
                    }
                }
            }
        }
        idx += 1;
    }

    (out.len() >= 2).then_some(out)
}

fn parse_json_object_at(
    text: &str,
    start: usize,
    end: usize,
    json5: bool,
) -> Option<Vec<JsonMember>> {
    let slice = text.get(start..end)?;
    if !slice.starts_with('{') {
        return None;
    }
    let mut scanner = JsonScanner::new(slice, json5);
    let mut members = scanner.parse_object(0)?;
    fn shift(members: &mut [JsonMember], delta: usize) {
        for member in members {
            member.key_start += delta;
            member.val_start += delta;
            member.val_end += delta;
            shift(&mut member.children, delta);
        }
    }
    shift(&mut members, start);
    Some(members)
}

fn json_member_bytes(
    text: &str,
    line_starts: &[usize],
    siblings: &[JsonMember],
    idx: usize,
    minified: bool,
) -> Range<usize> {
    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let member = &siblings[idx];
    let first_line = line_of(line_starts, member.key_start);
    let last_line = line_of(line_starts, member.val_end.saturating_sub(1));
    let prev_ends_here =
        idx > 0 && line_of(line_starts, siblings[idx - 1].val_end.saturating_sub(1)) == first_line;
    let next_starts_here = siblings
        .get(idx + 1)
        .is_some_and(|next| line_of(line_starts, next.key_start) == last_line);
    if !minified && !prev_ends_here && !next_starts_here {
        offset(first_line)..offset(last_line + 1)
    } else {
        member.key_start..member.val_end
    }
}

fn decode_json_string_literal(raw: &str, json5: bool) -> Option<String> {
    if !json5 {
        serde_json::from_str::<String>(raw).ok()
    } else {
        decode_json5_string(raw)
    }
}

fn openapi_json_sections(
    text: &str,
    line_starts: &[usize],
    members: &[JsonMember],
    minified: bool,
    json5: bool,
) -> Option<Vec<Section>> {
    let has_spec_version = members.iter().any(|m| {
        matches!(m.name.as_str(), "openapi" | "swagger")
            && text
                .get(m.val_start..m.val_end)
                .and_then(|raw| decode_json_string_literal(raw, json5))
                .is_some_and(|ver| openapi_version_matches(&m.name, &ver))
    });
    let has_api_body = members.iter().any(|m| {
        matches!(
            m.name.as_str(),
            "paths" | "components" | "definitions" | "webhooks"
        )
    });
    if !has_spec_version || !has_api_body {
        return None;
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    for (idx, member) in members.iter().enumerate() {
        let first_line = line_of(line_starts, member.key_start);
        let last_line = line_of(line_starts, member.val_end.saturating_sub(1));
        let bytes = json_member_bytes(text, line_starts, members, idx, minified);
        let header_end = if first_line == last_line && member.val_end - member.key_start > 80 {
            member.val_start.min(bytes.end)
        } else {
            offset(first_line + 1).min(bytes.end)
        };
        out.push(Section {
            name: member.name.clone(),
            kind: "key",
            bytes,
            signature_start: member.key_start,
            header_end,
        });

        match member.name.as_str() {
            "paths" | "webhooks" => {
                let kind = if member.name == "paths" {
                    "path"
                } else {
                    "webhook"
                };
                for (cidx, child) in member.children.iter().enumerate() {
                    let ops = parse_json_object_at(text, child.val_start, child.val_end, json5)
                        .unwrap_or_default();
                    let mut methods = Vec::new();
                    for op in &ops {
                        if let Some(m) = openapi_http_method(&op.name)
                            && !methods.contains(&m)
                        {
                            methods.push(m);
                        }
                    }
                    let label = if methods.is_empty() {
                        child.name.clone()
                    } else {
                        format!("{} [{}]", child.name, methods.join(", "))
                    };
                    let cbytes =
                        json_member_bytes(text, line_starts, &member.children, cidx, minified);
                    out.push(Section {
                        name: clip_label(&label, 96),
                        kind,
                        bytes: cbytes,
                        signature_start: child.key_start,
                        header_end: child.key_start,
                    });
                    for (oidx, op) in ops.iter().enumerate() {
                        let Some(method) = openapi_http_method(&op.name) else {
                            continue;
                        };
                        let op_bytes = json_member_bytes(text, line_starts, &ops, oidx, minified);
                        let op_id = op
                            .children
                            .iter()
                            .find(|c| c.name == "operationId")
                            .and_then(|c| text.get(c.val_start..c.val_end))
                            .and_then(|raw| decode_json_string_literal(raw, json5));
                        let (sig_start, op_header_end) = if !minified
                            && let Some(summary) = op.children.iter().find(|c| c.name == "summary")
                            && line_of(line_starts, summary.key_start)
                                == line_of(line_starts, summary.val_end.saturating_sub(1))
                            && summary.key_start >= op_bytes.start
                            && summary.val_end <= op_bytes.end
                            && text
                                .get(op_bytes.start..summary.val_end)
                                .is_some_and(|slice| {
                                    !assignment_is_sensitive("summary", slice)
                                        && !justless_core::redact::finds_secret(slice)
                                }) {
                            (summary.key_start, summary.val_end)
                        } else {
                            (op.key_start, op.key_start)
                        };
                        out.push(Section {
                            name: openapi_operation_label(method, &child.name, op_id.as_deref()),
                            kind: "operation",
                            bytes: op_bytes,
                            signature_start: sig_start,
                            header_end: op_header_end,
                        });
                    }
                }
            }
            "components" => {
                for (gidx, group) in member.children.iter().enumerate() {
                    let gbytes =
                        json_member_bytes(text, line_starts, &member.children, gidx, minified);
                    out.push(Section {
                        name: format!("components.{}", group.name),
                        kind: "section",
                        bytes: gbytes,
                        signature_start: group.key_start,
                        header_end: group.key_start,
                    });
                    if let Some(items) =
                        parse_json_object_at(text, group.val_start, group.val_end, json5)
                    {
                        for (iidx, item) in items.iter().enumerate() {
                            let ibytes =
                                json_member_bytes(text, line_starts, &items, iidx, minified);
                            let (kind, name) = if group.name == "schemas" {
                                ("schema", item.name.clone())
                            } else {
                                ("component", format!("{}.{}", group.name, item.name))
                            };
                            out.push(Section {
                                name: clip_label(&name, 96),
                                kind,
                                bytes: ibytes,
                                signature_start: item.key_start,
                                header_end: item.key_start,
                            });
                        }
                    }
                }
            }
            "definitions" => {
                for (cidx, child) in member.children.iter().enumerate() {
                    let cbytes =
                        json_member_bytes(text, line_starts, &member.children, cidx, minified);
                    out.push(Section {
                        name: clip_label(&child.name, 96),
                        kind: "schema",
                        bytes: cbytes,
                        signature_start: child.key_start,
                        header_end: child.key_start,
                    });
                }
            }
            _ if json_should_expand(member, line_starts) => {
                for (cidx, child) in member.children.iter().enumerate() {
                    let cfirst = line_of(line_starts, child.key_start);
                    let clast = line_of(line_starts, child.val_end.saturating_sub(1));
                    let cbytes =
                        json_member_bytes(text, line_starts, &member.children, cidx, minified);
                    let cheader = if cfirst == clast && child.val_end - child.key_start > 80 {
                        child.val_start.min(cbytes.end)
                    } else {
                        offset(cfirst + 1).min(cbytes.end)
                    };
                    out.push(Section {
                        name: format!("{}.{}", member.name, child.name),
                        kind: "section",
                        bytes: cbytes,
                        signature_start: child.key_start,
                        header_end: cheader,
                    });
                }
            }
            _ => {}
        }
    }
    (out.len() >= 2).then_some(out)
}

fn json_object_is_k8s_secret(text: &str, members: &[JsonMember], json5: bool) -> bool {
    json_object_is_k8s_secret_depth(text, members, json5, 0)
}

fn json_object_is_k8s_secret_depth(
    text: &str,
    members: &[JsonMember],
    json5: bool,
    depth: usize,
) -> bool {
    let mut is_list = false;
    for m in members {
        if !m.name.eq_ignore_ascii_case("kind") {
            continue;
        }
        match text
            .get(m.val_start..m.val_end)
            .and_then(|raw| decode_json_string_literal(raw, json5))
        {
            None => return true,
            Some(val) => {
                if yaml_kind_is_secret(&val) {
                    return true;
                }
                if val.eq_ignore_ascii_case("list") {
                    is_list = true;
                }
            }
        }
    }
    if is_list {
        if depth >= 4 {
            return true;
        }
        for m in members {
            if !m.name.eq_ignore_ascii_case("items") {
                continue;
            }
            let Some(slice) = text.get(m.val_start..m.val_end) else {
                continue;
            };
            if slice.trim() == "null" {
                continue;
            }
            let mut scanner = JsonScanner::new(slice, json5);
            let Some(JsonRoot::Array(elements)) = scanner.parse_root() else {
                return true;
            };
            for elem in elements {
                let Some(item_slice) = slice.get(elem.start..elem.end) else {
                    continue;
                };
                if let Some(item_members) =
                    parse_json_object_at(item_slice, 0, item_slice.len(), json5)
                    && json_object_is_k8s_secret_depth(item_slice, &item_members, json5, depth + 1)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn json_array_has_k8s_secret(text: &str, elements: &[JsonElement], json5: bool) -> bool {
    elements.iter().any(|elem| {
        text.get(elem.start..elem.end)
            .and_then(|slice| {
                parse_json_object_at(slice, 0, slice.len(), json5).map(|m| (slice, m))
            })
            .is_some_and(|(slice, members)| json_object_is_k8s_secret(slice, &members, json5))
    })
}

#[derive(Clone, Copy)]
struct JsonOutlineCtx<'a> {
    text: &'a str,
    line_starts: &'a [usize],
    minified: bool,
    json5: bool,
}

fn asyncapi_json_channel_sections(
    ctx: JsonOutlineCtx<'_>,
    siblings: &[JsonMember],
    cidx: usize,
    emit_v2_ops: bool,
    out: &mut Vec<Section>,
) {
    let child = &siblings[cidx];
    let props = parse_json_object_at(ctx.text, child.val_start, child.val_end, ctx.json5)
        .unwrap_or_default();
    let mut verbs = Vec::new();
    let mut address: Option<String> = None;
    for prop in &props {
        if let Some(verb) = asyncapi_v2_verb(&prop.name) {
            if !verbs.contains(&verb) {
                verbs.push(verb);
            }
        } else if prop.name == "address"
            && address.is_none()
            && let Some(raw) = ctx.text.get(prop.val_start..prop.val_end)
            && let Some(decoded) = decode_json_string_literal(raw, ctx.json5)
            && let Some(safe) = asyncapi_safe_label_token(&decoded)
            && safe != child.name
        {
            address = Some(safe.to_owned());
        }
    }

    let label = if !verbs.is_empty() {
        format!("{} [{}]", child.name, verbs.join(", "))
    } else if let Some(addr) = address {
        format!("{} [{addr}]", child.name)
    } else {
        child.name.clone()
    };
    let cbytes = json_member_bytes(ctx.text, ctx.line_starts, siblings, cidx, ctx.minified);
    out.push(Section {
        name: clip_label(&label, 120),
        kind: "channel",
        bytes: cbytes,
        signature_start: child.key_start,
        header_end: child.key_start,
    });

    if !emit_v2_ops {
        return;
    }

    for (oidx, op) in props.iter().enumerate() {
        let Some(verb) = asyncapi_v2_verb(&op.name) else {
            continue;
        };
        let op_bytes = json_member_bytes(ctx.text, ctx.line_starts, &props, oidx, ctx.minified);
        let op_id = op
            .children
            .iter()
            .find(|c| c.name == "operationId")
            .and_then(|c| ctx.text.get(c.val_start..c.val_end))
            .and_then(|raw| decode_json_string_literal(raw, ctx.json5));
        let (sig_start, op_header_end) = if !ctx.minified
            && let Some(summary) = op.children.iter().find(|c| c.name == "summary")
            && line_of(ctx.line_starts, summary.key_start)
                == line_of(ctx.line_starts, summary.val_end.saturating_sub(1))
            && summary.key_start >= op_bytes.start
            && summary.val_end <= op_bytes.end
            && ctx
                .text
                .get(op_bytes.start..summary.val_end)
                .is_some_and(|slice| {
                    !assignment_is_sensitive("summary", slice)
                        && !justless_core::redact::finds_secret(slice)
                }) {
            (summary.key_start, summary.val_end)
        } else {
            (op.key_start, op.key_start)
        };
        out.push(Section {
            name: asyncapi_v2_operation_label(verb, &child.name, op_id.as_deref()),
            kind: "operation",
            bytes: op_bytes,
            signature_start: sig_start,
            header_end: op_header_end,
        });
    }
}

fn asyncapi_json_v3_operation_section(
    ctx: JsonOutlineCtx<'_>,
    siblings: &[JsonMember],
    oidx: usize,
) -> Section {
    let op = &siblings[oidx];
    let op_bytes = json_member_bytes(ctx.text, ctx.line_starts, siblings, oidx, ctx.minified);
    let op_props =
        parse_json_object_at(ctx.text, op.val_start, op.val_end, ctx.json5).unwrap_or_default();

    let action = op_props
        .iter()
        .find(|p| p.name == "action")
        .and_then(|p| ctx.text.get(p.val_start..p.val_end))
        .and_then(|raw| decode_json_string_literal(raw, ctx.json5))
        .and_then(|val| asyncapi_v3_action(&val));
    let channel_target = op_props
        .iter()
        .find(|p| p.name == "channel")
        .and_then(|ch| ch.children.iter().find(|c| c.name == "$ref"))
        .and_then(|r| ctx.text.get(r.val_start..r.val_end))
        .and_then(|raw| decode_json_string_literal(raw, ctx.json5))
        .and_then(|val| asyncapi_channel_ref_name(&val));

    let (sig_start, op_header_end) = if !ctx.minified
        && let Some(summary) = op_props.iter().find(|c| c.name == "summary")
        && line_of(ctx.line_starts, summary.key_start)
            == line_of(ctx.line_starts, summary.val_end.saturating_sub(1))
        && summary.key_start >= op_bytes.start
        && summary.val_end <= op_bytes.end
        && ctx
            .text
            .get(op_bytes.start..summary.val_end)
            .is_some_and(|slice| {
                !assignment_is_sensitive("summary", slice)
                    && !justless_core::redact::finds_secret(slice)
            }) {
        (summary.key_start, summary.val_end)
    } else {
        (op.key_start, op.key_start)
    };

    Section {
        name: asyncapi_v3_operation_label(&op.name, action, channel_target.as_deref()),
        kind: "operation",
        bytes: op_bytes,
        signature_start: sig_start,
        header_end: op_header_end,
    }
}

fn asyncapi_json_sections(
    text: &str,
    line_starts: &[usize],
    members: &[JsonMember],
    minified: bool,
    json5: bool,
) -> Option<Vec<Section>> {
    if json_object_is_k8s_secret(text, members, json5) {
        return None;
    }
    let has_spec_version = members.iter().any(|m| {
        m.name == "asyncapi"
            && text
                .get(m.val_start..m.val_end)
                .and_then(|raw| decode_json_string_literal(raw, json5))
                .is_some_and(|ver| asyncapi_version_matches(&ver))
    });
    let has_api_body = members
        .iter()
        .any(|m| matches!(m.name.as_str(), "channels" | "operations" | "components"));
    if !has_spec_version || !has_api_body {
        return None;
    }

    let ctx = JsonOutlineCtx {
        text,
        line_starts,
        minified,
        json5,
    };
    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::new();
    for (idx, member) in members.iter().enumerate() {
        let first_line = line_of(line_starts, member.key_start);
        let last_line = line_of(line_starts, member.val_end.saturating_sub(1));
        let bytes = json_member_bytes(text, line_starts, members, idx, minified);
        let header_end = if first_line == last_line && member.val_end - member.key_start > 80 {
            member.val_start.min(bytes.end)
        } else {
            offset(first_line + 1).min(bytes.end)
        };
        out.push(Section {
            name: member.name.clone(),
            kind: "key",
            bytes,
            signature_start: member.key_start,
            header_end,
        });

        match member.name.as_str() {
            "channels" => {
                for cidx in 0..member.children.len() {
                    asyncapi_json_channel_sections(ctx, &member.children, cidx, true, &mut out);
                }
            }
            "operations" => {
                for oidx in 0..member.children.len() {
                    out.push(asyncapi_json_v3_operation_section(
                        ctx,
                        &member.children,
                        oidx,
                    ));
                }
            }
            "components" => {
                for (gidx, group) in member.children.iter().enumerate() {
                    let gbytes =
                        json_member_bytes(text, line_starts, &member.children, gidx, minified);
                    out.push(Section {
                        name: format!("components.{}", group.name),
                        kind: "section",
                        bytes: gbytes,
                        signature_start: group.key_start,
                        header_end: group.key_start,
                    });
                    if let Some(items) =
                        parse_json_object_at(text, group.val_start, group.val_end, json5)
                    {
                        for (iidx, item) in items.iter().enumerate() {
                            let ibytes =
                                json_member_bytes(text, line_starts, &items, iidx, minified);
                            match group.name.as_str() {
                                "messages" => out.push(Section {
                                    name: clip_label(&item.name, 120),
                                    kind: "message",
                                    bytes: ibytes,
                                    signature_start: item.key_start,
                                    header_end: item.key_start,
                                }),
                                "schemas" => out.push(Section {
                                    name: clip_label(&item.name, 120),
                                    kind: "schema",
                                    bytes: ibytes,
                                    signature_start: item.key_start,
                                    header_end: item.key_start,
                                }),
                                "channels" => asyncapi_json_channel_sections(
                                    ctx, &items, iidx, false, &mut out,
                                ),
                                "operations" => {
                                    out.push(asyncapi_json_v3_operation_section(ctx, &items, iidx))
                                }
                                _ => out.push(Section {
                                    name: clip_label(&format!("{}.{}", group.name, item.name), 120),
                                    kind: "component",
                                    bytes: ibytes,
                                    signature_start: item.key_start,
                                    header_end: item.key_start,
                                }),
                            }
                        }
                    }
                }
            }
            _ if json_should_expand(member, line_starts) => {
                for (cidx, child) in member.children.iter().enumerate() {
                    let cfirst = line_of(line_starts, child.key_start);
                    let clast = line_of(line_starts, child.val_end.saturating_sub(1));
                    let cbytes =
                        json_member_bytes(text, line_starts, &member.children, cidx, minified);
                    let cheader = if cfirst == clast && child.val_end - child.key_start > 80 {
                        child.val_start.min(cbytes.end)
                    } else {
                        offset(cfirst + 1).min(cbytes.end)
                    };
                    out.push(Section {
                        name: format!("{}.{}", member.name, child.name),
                        kind: "section",
                        bytes: cbytes,
                        signature_start: child.key_start,
                        header_end: cheader,
                    });
                }
            }
            _ => {}
        }
    }
    (out.len() >= 2).then_some(out)
}

fn json_array_sections(
    text: &str,
    line_starts: &[usize],
    elements: &[JsonElement],
    hide_values: bool,
) -> Vec<Section> {
    if elements.len() < 2 {
        return Vec::new();
    }

    let distinct_lines: BTreeSet<usize> = elements
        .iter()
        .map(|e| line_of(line_starts, e.start))
        .collect();
    let minified = distinct_lines.len() < 2;
    if minified {
        let has_composite = elements.iter().any(|e| e.is_composite);
        if text.len() <= MINIFIED_THRESHOLD || (!has_composite && text.len() / elements.len() < 16)
        {
            return Vec::new();
        }
    }

    let mut label_counts: BTreeMap<&str, usize> = BTreeMap::new();
    if !hide_values {
        for elem in elements {
            if let Some(label) = elem.label.as_deref() {
                *label_counts.entry(label).or_default() += 1;
            }
        }
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(elements.len());
    for (idx, elem) in elements.iter().enumerate() {
        let first_line = line_of(line_starts, elem.start);
        let last_line = line_of(line_starts, elem.end.saturating_sub(1));
        let prev_ends_here =
            idx > 0 && line_of(line_starts, elements[idx - 1].end.saturating_sub(1)) == first_line;
        let next_starts_here = elements
            .get(idx + 1)
            .is_some_and(|next| line_of(line_starts, next.start) == last_line);

        let bytes = if !minified && !prev_ends_here && !next_starts_here {
            offset(first_line)..offset(last_line + 1)
        } else {
            elem.start..elem.end
        };
        let (signature_start, header_end) = if hide_values {
            (bytes.start, bytes.start)
        } else {
            let header_end = if first_line == last_line && elem.end - elem.start > 100 {
                text.floor_char_boundary(elem.start + 100).min(bytes.end)
            } else {
                offset(first_line + 1).min(bytes.end)
            };
            (elem.start, header_end)
        };
        let name = if hide_values {
            format!("[{idx}]")
        } else {
            match elem.label.as_deref() {
                Some(label) if label_counts.get(label).copied().unwrap_or(0) == 1 => {
                    label.to_owned()
                }
                Some(label) => format!("[{idx}] {label}"),
                None => format!("[{idx}]"),
            }
        };
        out.push(Section {
            name,
            kind: "item",
            bytes,
            signature_start,
            header_end,
        });
    }
    out
}

fn json_should_expand(member: &JsonMember, line_starts: &[usize]) -> bool {
    let count = member.children.len();
    if !(2..=64).contains(&count) {
        return false;
    }
    let mut prev_end = None;
    let mut multiline = 0;
    let mut any_large = false;
    for child in &member.children {
        let first = line_of(line_starts, child.key_start);
        let last = line_of(line_starts, child.val_end.saturating_sub(1));
        if prev_end.is_some_and(|prev| prev >= first) {
            return false;
        }
        prev_end = Some(last);
        let span = last - first + 1;
        if span >= 2 {
            multiline += 1;
        }
        if span >= 4 {
            any_large = true;
        }
    }
    multiline >= 2 || any_large
}

struct JsonScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    json5: bool,
}

impl<'a> JsonScanner<'a> {
    fn new(src: &'a str, json5: bool) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            json5,
        }
    }

    fn parse_root(&mut self) -> Option<JsonRoot> {
        if self.src.starts_with('\u{feff}') {
            self.pos = '\u{feff}'.len_utf8();
        }
        self.skip_ws_and_comments()?;
        let root = match self.peek()? {
            b'{' => JsonRoot::Object(self.parse_object(0)?),
            b'[' => JsonRoot::Array(self.parse_root_array()?),
            _ => return None,
        };
        self.skip_ws_and_comments()?;
        (self.pos == self.bytes.len()).then_some(root)
    }

    fn parse_root_array(&mut self) -> Option<Vec<JsonElement>> {
        if self.peek() != Some(b'[') {
            return None;
        }
        self.pos += 1;
        let mut elements = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Some(elements);
            }
            let start = self.pos;
            let is_composite = matches!(self.peek(), Some(b'{' | b'['));
            let label = if self.peek() == Some(b'{') {
                self.parse_object_label(1)?
            } else {
                self.skip_value(1)?;
                None
            };
            let end = self.pos;
            elements.push(JsonElement {
                label,
                start,
                end,
                is_composite,
            });
            self.skip_ws_and_comments()?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Some(elements);
                }
                _ => return None,
            }
        }
    }

    fn parse_object_label(&mut self, depth: usize) -> Option<Option<String>> {
        if depth > 128 || self.peek() != Some(b'{') {
            return None;
        }
        self.pos += 1;
        let mut best: Option<(u8, String)> = None;
        loop {
            self.skip_ws_and_comments()?;
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Some(best.map(|(_, v)| v));
            }
            let key = self.parse_key()?;
            self.skip_ws_and_comments()?;
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            self.skip_ws_and_comments()?;
            let priority = match key.as_str() {
                "id" => Some(0),
                "name" => Some(1),
                "key" => Some(2),
                "type" => Some(3),
                _ => None,
            };
            let is_string = self.peek() == Some(b'"') || (self.json5 && self.peek() == Some(b'\''));
            if let Some(p) = priority
                && best.as_ref().is_none_or(|(cur, _)| p < *cur)
                && is_string
            {
                let value = self.parse_string()?;
                if !value.is_empty() && value.len() <= 80 && !value.contains('\n') {
                    best = Some((p, value));
                }
            } else {
                self.skip_value(depth + 1)?;
            }
            self.skip_ws_and_comments()?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Some(best.map(|(_, v)| v));
                }
                _ => return None,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws_and_comments(&mut self) -> Option<()> {
        loop {
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
            if self.bytes[self.pos..].starts_with(b"//") {
                self.pos += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            if self.bytes[self.pos..].starts_with(b"/*") {
                self.pos += 2;
                let end = self.src[self.pos..].find("*/")?;
                self.pos += end + 2;
                continue;
            }
            return Some(());
        }
    }

    fn parse_key(&mut self) -> Option<String> {
        match self.peek()? {
            b'"' => self.parse_string(),
            b'\'' if self.json5 => self.parse_string(),
            _ if self.json5 => self.parse_unquoted_key(),
            _ => None,
        }
    }

    fn parse_unquoted_key(&mut self) -> Option<String> {
        let start = self.pos;
        let first = self.src[self.pos..].chars().next()?;
        if !(first.is_alphabetic() || matches!(first, '_' | '$')) {
            return None;
        }
        self.pos += first.len_utf8();
        while self.pos < self.bytes.len() {
            let ch = self.src[self.pos..].chars().next()?;
            if ch.is_alphanumeric() || matches!(ch, '_' | '$') {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        Some(self.src[start..self.pos].to_owned())
    }

    fn parse_object(&mut self, depth: usize) -> Option<Vec<JsonMember>> {
        if depth > 128 || self.peek() != Some(b'{') {
            return None;
        }
        self.pos += 1;
        let mut members = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Some(members);
            }
            let key_start = self.pos;
            let name = self.parse_key()?;
            self.skip_ws_and_comments()?;
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            self.skip_ws_and_comments()?;
            let val_start = self.pos;
            let children = if depth == 0 && self.peek() == Some(b'{') {
                self.parse_object(depth + 1)?
            } else {
                self.skip_value(depth + 1)?;
                Vec::new()
            };
            let val_end = self.pos;
            if depth <= 1 {
                members.push(JsonMember {
                    name,
                    key_start,
                    val_start,
                    val_end,
                    children,
                });
            }
            self.skip_ws_and_comments()?;
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Some(members);
                }
                _ => return None,
            }
        }
    }

    fn skip_value(&mut self, depth: usize) -> Option<()> {
        if depth > 128 {
            return None;
        }
        self.skip_ws_and_comments()?;
        match self.peek()? {
            b'{' => {
                self.parse_object(depth)?;
                Some(())
            }
            b'[' => {
                self.pos += 1;
                loop {
                    self.skip_ws_and_comments()?;
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        return Some(());
                    }
                    self.skip_value(depth + 1)?;
                    self.skip_ws_and_comments()?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'"' => {
                self.skip_string()?;
                Some(())
            }
            b'\'' if self.json5 => {
                self.skip_string()?;
                Some(())
            }
            b't' if self.bytes[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Some(())
            }
            b'f' if self.bytes[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Some(())
            }
            b'n' if self.bytes[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Some(())
            }
            b'I' if self.json5 && self.bytes[self.pos..].starts_with(b"Infinity") => {
                self.pos += 8;
                Some(())
            }
            b'N' if self.json5 && self.bytes[self.pos..].starts_with(b"NaN") => {
                self.pos += 3;
                Some(())
            }
            b'-' | b'0'..=b'9' => self.skip_number(),
            b'+' | b'.' if self.json5 => self.skip_number(),
            _ => None,
        }
    }

    fn skip_number(&mut self) -> Option<()> {
        let start = self.pos;
        if self.peek() == Some(b'-') || (self.json5 && self.peek() == Some(b'+')) {
            self.pos += 1;
        }
        if self.json5 {
            if self.bytes[self.pos..].starts_with(b"Infinity") {
                self.pos += 8;
                return Some(());
            }
            if self.bytes[self.pos..].starts_with(b"NaN") {
                self.pos += 3;
                return Some(());
            }
            if self.bytes[self.pos..].starts_with(b"0x")
                || self.bytes[self.pos..].starts_with(b"0X")
            {
                self.pos += 2;
                let hex_start = self.pos;
                while self.peek().is_some_and(|b| b.is_ascii_hexdigit()) {
                    self.pos += 1;
                }
                return (self.pos > hex_start).then_some(());
            }
        }
        let digits_start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        let has_int = self.pos > digits_start;
        if !(has_int || self.json5 && self.peek() == Some(b'.')) {
            return None;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac = self.pos;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == frac && !(self.json5 && has_int) {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp = self.pos;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
            if self.pos == exp {
                return None;
            }
        }
        (self.pos > start).then_some(())
    }

    fn skip_string(&mut self) -> Option<Range<usize>> {
        let quote = match self.peek()? {
            b'"' => b'"',
            b'\'' if self.json5 => b'\'',
            _ => return None,
        };
        let start = self.pos;
        self.pos += 1;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        return None;
                    }
                    if self.json5
                        && self.bytes[self.pos] == b'\r'
                        && self.bytes.get(self.pos + 1) == Some(&b'\n')
                    {
                        self.pos += 2;
                    } else if self.json5 && matches!(self.bytes[self.pos], b'\n' | b'\r') {
                        self.pos += 1;
                    } else {
                        let ch = self.src[self.pos..].chars().next()?;
                        self.pos += ch.len_utf8();
                    }
                }
                b if b == quote => {
                    self.pos += 1;
                    return Some(start..self.pos);
                }
                b'\n' | b'\r' => return None,
                _ => self.pos += 1,
            }
        }
        None
    }

    fn parse_string(&mut self) -> Option<String> {
        let range = self.skip_string()?;
        let raw = &self.src[range];
        if !self.json5 {
            serde_json::from_str::<String>(raw).ok()
        } else {
            decode_json5_string(raw)
        }
    }
}

fn decode_json5_string(raw: &str) -> Option<String> {
    if raw.len() < 2 {
        return None;
    }
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 1;
            if i >= bytes.len() {
                return None;
            }
            match bytes[i] {
                b'\r' => {
                    i += 1;
                    if bytes.get(i) == Some(&b'\n') {
                        i += 1;
                    }
                }
                b'\n' => i += 1,
                b'n' => {
                    out.push('\n');
                    i += 1;
                }
                b'r' => {
                    out.push('\r');
                    i += 1;
                }
                b't' => {
                    out.push('\t');
                    i += 1;
                }
                b'b' => {
                    out.push('\u{0008}');
                    i += 1;
                }
                b'f' => {
                    out.push('\u{000c}');
                    i += 1;
                }
                b'v' => {
                    out.push('\u{000b}');
                    i += 1;
                }
                b'0' => {
                    out.push('\0');
                    i += 1;
                }
                b'x' => {
                    let hex = inner.get(i + 1..i + 3)?;
                    let val = u8::from_str_radix(hex, 16).ok()?;
                    out.push(val as char);
                    i += 3;
                }
                b'u' => {
                    let hex = inner.get(i + 1..i + 5)?;
                    let val = u32::from_str_radix(hex, 16).ok()?;
                    out.push(char::from_u32(val).unwrap_or('\u{fffd}'));
                    i += 5;
                }
                _ => {
                    let ch = inner[i..].chars().next()?;
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        } else {
            let ch = inner[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Makefile / Justfile
// ---------------------------------------------------------------------------

fn ends_with_odd_backslashes(line: &str) -> bool {
    line.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

fn strip_hash_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' && q == b'"' {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' | b'`' => quote = Some(b),
                b'#' => return &s[..i],
                _ => {}
            },
        }
        i += 1;
    }
    s
}

struct MakeItem {
    kind: &'static str,
    name: String,
    start: usize,
    /// Exclusive line index of the item's own header (including `\` continuations) or `define` block.
    own_end: usize,
    has_sig: bool,
}

fn makefile_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    let mut items: Vec<MakeItem> = Vec::new();
    let mut non_recipe_lines: Vec<usize> = Vec::new();
    let mut define_open: Option<(usize, String)> = None;
    let mut idx = 0usize;

    while idx < line_starts.len() {
        let line = line_text(text, line_starts, idx);
        let trimmed = line.trim();

        if let Some((def_start, def_name)) = &define_open {
            if trimmed == "endef" || trimmed.starts_with("endef ") || trimmed.starts_with("endef\t")
            {
                let start = *def_start;
                let name = def_name.clone();
                define_open = None;
                items.push(MakeItem {
                    kind: "var",
                    name,
                    start,
                    own_end: idx + 1,
                    has_sig: false,
                });
            }
            idx += 1;
            continue;
        }

        // Advance past backslash-continued lines as one logical line.
        let mut cont_end = idx + 1;
        let mut cur_line = line;
        while ends_with_odd_backslashes(cur_line) && cont_end < line_starts.len() {
            cur_line = line_text(text, line_starts, cont_end);
            cont_end += 1;
        }

        if trimmed.is_empty() || trimmed.starts_with('#') || line.starts_with([' ', '\t']) {
            idx = cont_end;
            continue;
        }

        if let Some(def_name) = parse_make_define_name(trimmed) {
            define_open = Some((idx, def_name));
            idx += 1;
            continue;
        }

        if let Some(has_extra) = parse_make_phony(line) {
            items.push(MakeItem {
                kind: "phony",
                name: ".PHONY".into(),
                start: idx,
                own_end: cont_end,
                has_sig: has_extra,
            });
            idx = cont_end;
            continue;
        }

        if let Some((name, has_extra)) = parse_make_target(line) {
            items.push(MakeItem {
                kind: "target",
                name,
                start: idx,
                own_end: cont_end,
                has_sig: has_extra,
            });
            idx = cont_end;
            continue;
        }

        if let Some(name) = parse_make_var(line) {
            let sensitive = assignment_is_sensitive(&name, line);
            items.push(MakeItem {
                kind: "var",
                name,
                start: idx,
                own_end: cont_end,
                has_sig: !sensitive,
            });
            idx = cont_end;
            continue;
        }

        if !make_conditional_directive(trimmed) {
            non_recipe_lines.push(idx);
        }
        idx = cont_end;
    }

    if define_open.is_some() || items.len() < 2 {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(items.len());

    for (pos, item) in items.iter().enumerate() {
        let next_item_line = items.get(pos + 1).map_or(line_starts.len(), |n| n.start);
        let end_line = if item.kind == "target" {
            let boundary = non_recipe_lines
                .iter()
                .copied()
                .find(|&l| l >= item.own_end && l < next_item_line)
                .unwrap_or(next_item_line);
            make_target_body_end(text, line_starts, item.own_end, boundary)
        } else {
            item.own_end
        };
        out.push(Section {
            name: item.name.clone(),
            kind: item.kind,
            bytes: offset(item.start)..offset(end_line),
            signature_start: offset(item.start),
            header_end: if item.has_sig {
                offset(item.start + 1).min(offset(end_line))
            } else {
                offset(item.start)
            },
        });
    }
    out
}

fn make_conditional_directive(trimmed: &str) -> bool {
    let word = trimmed
        .split(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or_default();
    matches!(
        word,
        "ifeq" | "ifneq" | "ifdef" | "ifndef" | "else" | "endif"
    )
}

/// Extend a target's span across its `\t`-indented recipe lines (and conditionals
/// containing recipe lines) while trimming trailing blank and col-0 comment noise.
fn make_target_body_end(text: &str, line_starts: &[usize], own_end: usize, limit: usize) -> usize {
    let mut last_body = own_end;
    let mut cond_depth = 0usize;
    let mut cond_has_recipe = false;
    let mut i = own_end;
    while i < limit {
        let line = line_text(text, line_starts, i);
        let mut cont_end = i + 1;
        let mut cur = line;
        while ends_with_odd_backslashes(cur) && cont_end < limit {
            cur = line_text(text, line_starts, cont_end);
            cont_end += 1;
        }
        let trimmed = line.trim();
        if line.starts_with('\t') {
            last_body = cont_end;
            if cond_depth > 0 {
                cond_has_recipe = true;
            }
        } else if trimmed.is_empty() || trimmed.starts_with('#') {
            // Skip blank/comment noise unless followed by another recipe line.
        } else if make_conditional_directive(trimmed) {
            let word = trimmed
                .split(|c: char| c.is_whitespace() || c == '(')
                .next()
                .unwrap_or_default();
            match word {
                "ifeq" | "ifneq" | "ifdef" | "ifndef" => {
                    cond_depth += 1;
                }
                "endif" => {
                    if cond_depth > 0 {
                        cond_depth -= 1;
                        if cond_has_recipe {
                            last_body = cont_end;
                        }
                        if cond_depth == 0 {
                            cond_has_recipe = false;
                        }
                    } else {
                        break;
                    }
                }
                _ => {}
            }
        } else {
            break;
        }
        i = cont_end;
    }
    last_body
}

fn parse_make_define_name(trimmed: &str) -> Option<String> {
    let mut rest = trimmed;
    for prefix in ["override", "export", "private"] {
        if let Some(tail) = rest.strip_prefix(prefix)
            && tail.starts_with([' ', '\t'])
        {
            rest = tail.trim_start();
        }
    }
    let after = rest
        .strip_prefix("define")
        .filter(|tail| tail.starts_with([' ', '\t']))?
        .trim_start();
    let raw = strip_hash_comment(after).trim();
    let name = raw
        .split(|c: char| c.is_whitespace() || matches!(c, '=' | ':' | '?' | '+' | '!'))
        .next()
        .unwrap_or_default();
    (!name.is_empty()).then(|| name.to_owned())
}

fn parse_make_phony(line: &str) -> Option<bool> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix(".PHONY")?;
    let rest = rest.trim_start();
    let after_colon = rest.strip_prefix(':')?;
    if after_colon.starts_with(['=', ':']) {
        return None;
    }
    let rhs = strip_hash_comment(after_colon).trim();
    Some(!rhs.is_empty())
}

fn parse_make_var(line: &str) -> Option<String> {
    let mut rest = line.trim_start();
    loop {
        let mut stripped = false;
        for prefix in ["override", "export", "private"] {
            if let Some(tail) = rest.strip_prefix(prefix)
                && tail.starts_with([' ', '\t'])
            {
                rest = tail.trim_start();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    if make_directive(rest) {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut op_pos = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'$' if matches!(bytes.get(i + 1), Some(b'(' | b'{')) => {
                depth += 1;
                i += 2;
                continue;
            }
            b')' | b'}' if depth > 0 => depth -= 1,
            b'#' if depth == 0 => return None,
            b'=' if depth == 0 => {
                op_pos = Some(i);
                break;
            }
            b':' if depth == 0 => {
                let mut j = i + 1;
                while bytes.get(j) == Some(&b':') && j - i < 3 {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'=') {
                    op_pos = Some(i);
                    break;
                }
                return None;
            }
            b'?' | b'+' | b'!' if depth == 0 && bytes.get(i + 1) == Some(&b'=') => {
                op_pos = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let op_pos = op_pos?;
    let lhs = rest[..op_pos].trim();
    if lhs.is_empty()
        || lhs.contains(|c: char| c.is_whitespace() || matches!(c, '#' | ';' | '"' | '\'' | ':'))
    {
        return None;
    }
    Some(lhs.to_owned())
}

fn make_directive(trimmed: &str) -> bool {
    let word = trimmed
        .split(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or_default();
    matches!(
        word,
        "ifeq"
            | "ifneq"
            | "ifdef"
            | "ifndef"
            | "else"
            | "endif"
            | "include"
            | "-include"
            | "sinclude"
            | "vpath"
            | "export"
            | "unexport"
            | "override"
            | "private"
            | "define"
            | "endef"
    )
}

fn parse_make_target(line: &str) -> Option<(String, bool)> {
    let trimmed = line.trim_start();
    if make_directive(trimmed) {
        return None;
    }
    let bytes = line.as_bytes();
    let mut depth = 0usize;
    let mut colon = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'$' if matches!(bytes.get(i + 1), Some(b'(' | b'{')) => {
                depth += 1;
                i += 2;
                continue;
            }
            b')' | b'}' if depth > 0 => depth -= 1,
            b'#' if depth == 0 => return None,
            b'=' if depth == 0 => return None,
            b':' if depth == 0 => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let colon = colon?;
    // Reject `:=`, `::=`, `:::=` variable assignments.
    let mut after = colon + 1;
    while bytes.get(after) == Some(&b':') {
        after += 1;
    }
    if bytes.get(after) == Some(&b'=') || after - colon > 2 {
        return None;
    }
    let lhs = line[..colon].trim();
    if lhs.is_empty() || lhs.contains(['#', ';', '"', '\'']) {
        return None;
    }
    // Skip Make's built-in special targets like `.PHONY`, `.DEFAULT_GOAL`, `.SUFFIXES`.
    if lhs.starts_with('.')
        && lhs.len() > 1
        && lhs[1..]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b == b'_')
    {
        return None;
    }
    let rhs = strip_hash_comment(&line[after..]).trim();
    // Skip target-specific variable assignments (`target: CFLAGS += -g`).
    if has_top_level_eq(rhs) {
        return None;
    }
    Some((lhs.to_owned(), !rhs.is_empty()))
}

fn has_top_level_eq(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'$' if matches!(bytes.get(i + 1), Some(b'(' | b'{')) => {
                depth += 1;
                i += 2;
                continue;
            }
            b')' | b'}' if depth > 0 => depth -= 1,
            b'=' if depth == 0 => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

fn justfile_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    // Each entry: (section_start_line, header_line, name, has_extra)
    let mut recipes: Vec<(usize, usize, String, bool)> = Vec::new();
    let mut multiline: Option<&'static str> = None;
    let mut continued = false;
    let mut pending_attr: Option<usize> = None;

    for idx in 0..line_starts.len() {
        let line = line_text(text, line_starts, idx);
        if multiline.is_some() {
            advance_toml_multiline(line, &mut multiline);
            continue;
        }
        let trimmed = line.trim();
        if continued {
            continued = !trimmed.starts_with('#') && ends_with_odd_backslashes(line);
            if !line.starts_with([' ', '\t']) && !trimmed.starts_with('#') {
                advance_toml_multiline(line, &mut multiline);
            }
            continue;
        }
        if trimmed.is_empty() {
            pending_attr = None;
            continue;
        }
        if trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            continue;
        }
        continued = ends_with_odd_backslashes(line);
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            pending_attr.get_or_insert(idx);
            continue;
        }
        if just_directive(trimmed) {
            pending_attr = None;
            advance_toml_multiline(line, &mut multiline);
            continue;
        }
        if let Some((name, has_extra)) = parse_just_recipe(line) {
            let start_line = pending_attr.take().unwrap_or(idx);
            recipes.push((start_line, idx, name, has_extra));
        } else {
            pending_attr = None;
            advance_toml_multiline(line, &mut multiline);
        }
    }

    if multiline.is_some() || recipes.len() < 2 {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(recipes.len() + 1);
    if recipes[0].0 > 0
        && let Some(first_stmt) = (0..recipes[0].0).find(|&i| {
            let t = line_text(text, line_starts, i).trim();
            !t.is_empty() && !t.starts_with('#')
        })
    {
        out.push(Section {
            name: "(root)".into(),
            kind: "section",
            bytes: offset(0)..offset(recipes[0].0),
            signature_start: offset(first_stmt),
            header_end: offset(first_stmt + 1),
        });
    }

    for (pos, (start, header, name, has_extra)) in recipes.iter().enumerate() {
        let end_line = recipes.get(pos + 1).map_or(line_starts.len(), |r| r.0);
        out.push(Section {
            name: name.clone(),
            kind: "recipe",
            bytes: offset(*start)..offset(end_line),
            signature_start: offset(*header),
            header_end: if *has_extra {
                offset(*header + 1)
            } else {
                offset(*header)
            },
        });
    }
    out
}

fn just_directive(trimmed: &str) -> bool {
    let word = trimmed.split_whitespace().next().unwrap_or_default();
    matches!(
        word,
        "set" | "alias" | "export" | "unexport" | "import" | "import?" | "mod" | "mod?"
    )
}

fn parse_just_recipe(line: &str) -> Option<(String, bool)> {
    let (has_at, rest) = match line.strip_prefix('@') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let name_end = bytes
        .iter()
        .position(|&b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
        .unwrap_or(bytes.len());
    let name = &rest[..name_end];
    let tail = &rest[name_end..];
    // Scan for `:` (not `:=`) outside quotes and parens.
    let tbytes = tail.as_bytes();
    let mut quote: Option<u8> = None;
    let mut parens = 0usize;
    let mut colon = None;
    let mut i = 0;
    while i < tbytes.len() {
        let b = tbytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' && q == b'"' {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' | b'`' => quote = Some(b),
                b'(' => parens += 1,
                b')' => parens = parens.saturating_sub(1),
                b'#' if parens == 0 => return None,
                b':' if parens == 0 => {
                    if tbytes.get(i + 1) == Some(&b'=') {
                        return None;
                    }
                    colon = Some(i);
                    break;
                }
                _ => {}
            },
        }
        i += 1;
    }
    let colon = colon?;
    let params = &tail[..colon];
    if !params.is_empty() && !params.starts_with([' ', '\t']) {
        return None;
    }
    if params.contains(';') {
        return None;
    }
    let deps = strip_hash_comment(&tail[colon + 1..]).trim();
    let has_extra = has_at || !params.trim().is_empty() || !deps.is_empty();
    Some((name.to_owned(), has_extra))
}

// ---------------------------------------------------------------------------
// Dockerfile / Containerfile
// ---------------------------------------------------------------------------

fn dockerfile_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    let mut escape = b'\\';
    if let Some(first) = line_starts.first().map(|_| line_text(text, line_starts, 0))
        && let Some(rest) = first.trim().strip_prefix('#')
    {
        let directive = rest.trim();
        if let Some((k, v)) = directive.split_once('=')
            && k.trim().eq_ignore_ascii_case("escape")
            && let Some(&ch) = v.trim().as_bytes().first()
            && matches!(ch, b'\\' | b'`')
        {
            escape = ch;
        }
    }

    let mut stages: Vec<(usize, String)> = Vec::new();
    let mut continued = false;
    let mut heredoc: Option<(String, bool)> = None;

    for idx in 0..line_starts.len() {
        let line = line_text(text, line_starts, idx);
        if let Some((ref delim, strip_tabs)) = heredoc {
            let candidate = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if candidate == delim {
                heredoc = None;
            }
            continue;
        }
        let trimmed = line.trim();
        let next_continued = !trimmed.starts_with('#')
            && line
                .trim_end_matches([' ', '\t'])
                .as_bytes()
                .last()
                .is_some_and(|&b| b == escape);
        if continued {
            continued = next_continued;
            continue;
        }
        continued = next_continued;

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(hd) = dockerfile_heredoc_opener(trimmed) {
            heredoc = Some(hd);
            continued = false;
            continue;
        }
        let mut words = trimmed.split_whitespace();
        let Some(instruction) = words.next() else {
            continue;
        };
        if instruction.eq_ignore_ascii_case("FROM") {
            let Some(name) = parse_dockerfile_from(words) else {
                return Vec::new();
            };
            stages.push((idx, name));
        }
    }

    if heredoc.is_some() || stages.len() < 2 {
        return Vec::new();
    }

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, name) in &stages {
        *counts.entry(name.as_str()).or_default() += 1;
    }
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(stages.len() + 1);
    if stages[0].0 > 0
        && let Some(first_stmt) = (0..stages[0].0).find(|&i| {
            let t = line_text(text, line_starts, i).trim();
            !t.is_empty() && !t.starts_with('#')
        })
    {
        out.push(Section {
            name: "(global)".into(),
            kind: "section",
            bytes: offset(0)..offset(stages[0].0),
            signature_start: offset(first_stmt),
            header_end: offset(first_stmt + 1),
        });
    }

    for (pos, (first, raw_name)) in stages.iter().enumerate() {
        let end_line = stages.get(pos + 1).map_or(line_starts.len(), |s| s.0);
        let name = if counts.get(raw_name.as_str()).copied().unwrap_or(0) > 1 {
            let n = seen.entry(raw_name.clone()).or_default();
            *n += 1;
            format!("{raw_name}:{n}")
        } else {
            raw_name.clone()
        };
        out.push(Section {
            name,
            kind: "stage",
            bytes: offset(*first)..offset(end_line),
            signature_start: offset(*first),
            header_end: offset(*first + 1),
        });
    }
    out
}

fn parse_dockerfile_from<'a>(words: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut image: Option<&str> = None;
    let mut expect_alias = false;
    for word in words {
        if expect_alias {
            return (!word.is_empty()).then(|| word.to_owned());
        }
        if image.is_none() {
            if word.starts_with("--") {
                continue;
            }
            image = Some(word);
        } else if word.eq_ignore_ascii_case("AS") {
            expect_alias = true;
        }
    }
    image.map(str::to_owned)
}

fn dockerfile_heredoc_opener(trimmed: &str) -> Option<(String, bool)> {
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i + 2 <= bytes.len() {
        if &bytes[i..i + 2] == b"<<" && bytes.get(i + 2) != Some(&b'<') {
            let mut j = i + 2;
            let strip_tabs = if bytes.get(j) == Some(&b'-') {
                j += 1;
                true
            } else {
                false
            };
            let rest = &trimmed[j..];
            let token = rest.split_whitespace().next().unwrap_or_default();
            let delim = token.trim_matches(['"', '\'']);
            if !delim.is_empty()
                && delim
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Some((delim.to_owned(), strip_tabs));
            }
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// INI / Conf / EditorConfig / Properties
// ---------------------------------------------------------------------------

fn ini_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    let mut headers: Vec<(usize, String)> = Vec::new();
    for idx in 0..line_starts.len() {
        let line = line_text(text, line_starts, idx);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        if !line.starts_with([' ', '\t']) && trimmed.starts_with('[') {
            let Some(name) = parse_ini_header(trimmed) else {
                return Vec::new();
            };
            headers.push((idx, name));
        }
    }

    if headers.len() < 2 {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(headers.len() + 1);
    if headers[0].0 > 0
        && let Some(first_key) = (0..headers[0].0).find(|&i| {
            let t = line_text(text, line_starts, i).trim();
            !t.is_empty() && !t.starts_with(['#', ';'])
        })
    {
        out.push(Section {
            name: "(root)".into(),
            kind: "section",
            bytes: offset(0)..offset(headers[0].0),
            signature_start: offset(first_key),
            header_end: offset(first_key + 1),
        });
    }

    for (pos, (first, name)) in headers.iter().enumerate() {
        let end_line = headers.get(pos + 1).map_or(line_starts.len(), |h| h.0);
        out.push(Section {
            name: name.clone(),
            kind: "section",
            bytes: offset(*first)..offset(end_line),
            signature_start: offset(*first),
            header_end: offset(*first),
        });
    }
    out
}

fn parse_ini_header(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix('[')?;
    // Allow trailing inline `#` or `;` comments after the closing `]`.
    let mut close = None;
    for (idx, ch) in rest.char_indices() {
        if ch == ']' {
            let after = rest[idx + 1..].trim_start();
            if after.is_empty() || after.starts_with(['#', ';']) {
                close = Some(idx);
            }
        }
    }
    let close = close?;
    let inner = rest[..close].trim();
    if inner.is_empty() || (inner.starts_with('[') && inner.ends_with(']')) {
        return None;
    }
    Some(inner.to_owned())
}

// ---------------------------------------------------------------------------
// CSS / SCSS / Less
// ---------------------------------------------------------------------------

fn css_sections(text: &str, line_starts: &[usize], allow_line_comments: bool) -> Vec<Section> {
    let bytes = text.as_bytes();
    let mut blocks: Vec<(usize, usize, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut stmt_start: Option<usize> = None;
    let mut open_brace = 0usize;
    let mut i = bom_len(text);

    while i < bytes.len() {
        let b = bytes[i];
        // Block comment `/* ... */`
        if bytes[i..].starts_with(b"/*") {
            let Some(end) = text[i + 2..].find("*/") else {
                return Vec::new();
            };
            i += 2 + end + 2;
            continue;
        }
        // Single-line comment `// ...` in SCSS / Less
        if allow_line_comments && bytes[i..].starts_with(b"//") {
            i += 2;
            i = line_end(bytes, i);
            continue;
        }
        // Quoted strings
        if matches!(b, b'"' | b'\'') {
            if depth == 0 {
                stmt_start.get_or_insert(i);
            }
            let Some(next) = skip_quoted(bytes, i, b) else {
                return Vec::new();
            };
            i = next;
            continue;
        }
        // `url(...)` unquoted argument so `https://` never triggers `//`
        if (b == b'u' || b == b'U')
            && bytes.len() >= i + 4
            && bytes[i..i + 4].eq_ignore_ascii_case(b"url(")
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'-'
                    || bytes[i - 1] == b'_'))
        {
            if depth == 0 {
                stmt_start.get_or_insert(i);
            }
            let Some(next) = skip_css_url(bytes, i + 4) else {
                return Vec::new();
            };
            i = next;
            continue;
        }
        // SCSS `#{...}` / Less `@{...}` interpolation inside a selector/prelude
        if allow_line_comments
            && depth == 0
            && matches!(b, b'#' | b'@')
            && bytes.get(i + 1) == Some(&b'{')
        {
            stmt_start.get_or_insert(i);
            let Some(next) = skip_balanced_braces(bytes, i + 1) else {
                return Vec::new();
            };
            i = next;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b';' if depth == 0 => {
                stmt_start = None;
                i += 1;
            }
            b'{' => {
                if depth == 0 {
                    if stmt_start.is_none() {
                        return Vec::new();
                    }
                    open_brace = i;
                }
                depth += 1;
                i += 1;
            }
            b'}' => {
                if depth == 0 {
                    return Vec::new();
                }
                depth -= 1;
                if depth == 0 {
                    let start = stmt_start.take().unwrap();
                    blocks.push((start, open_brace, i + 1));
                }
                i += 1;
            }
            _ => {
                if depth == 0 {
                    stmt_start.get_or_insert(i);
                }
                i += 1;
            }
        }
    }

    if depth != 0 || blocks.len() < 2 {
        return Vec::new();
    }

    let distinct_lines: BTreeSet<usize> = blocks
        .iter()
        .map(|&(start, _, _)| line_of(line_starts, start))
        .collect();
    if distinct_lines.len() < 2 && text.len() <= MINIFIED_THRESHOLD {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(blocks.len());
    for (start, brace, end) in blocks {
        let raw_prelude = text[start..brace].trim_end();
        let cleaned = strip_c_comments(raw_prelude, allow_line_comments);
        let compact = compact_ws(&cleaned);
        if compact.is_empty() {
            continue;
        }
        let (kind, name) = classify_css_prelude(&compact);
        let bytes = whole_line_or_exact(text, line_starts, start, end);
        let sig_end = (start + raw_prelude.len()).min(bytes.end);
        let header_end = if compact == name { start } else { sig_end };
        out.push(Section {
            name,
            kind,
            bytes,
            signature_start: start,
            header_end,
        });
    }
    if out.len() < 2 {
        return Vec::new();
    }
    out
}

fn classify_css_prelude(compact: &str) -> (&'static str, String) {
    if let Some(rest) = compact.strip_prefix('@') {
        let kw_end = rest
            .find(|c: char| c.is_whitespace() || c == '(')
            .unwrap_or(rest.len());
        let kw = rest[..kw_end].to_ascii_lowercase();
        let after = rest[kw_end..].trim();
        match kw.as_str() {
            "keyframes" | "-webkit-keyframes" | "-moz-keyframes" => {
                let name = after
                    .split_whitespace()
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("@keyframes");
                ("keyframes", name.to_owned())
            }
            "layer" => {
                let name = if after.is_empty() {
                    "@layer".to_owned()
                } else {
                    clip_label(after, 80)
                };
                ("layer", name)
            }
            "mixin" => {
                let name = after
                    .split(|c: char| c.is_whitespace() || c == '(')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("@mixin");
                ("mixin", name.to_owned())
            }
            "function" => {
                let name = after
                    .split(|c: char| c.is_whitespace() || c == '(')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("@function");
                ("function", name.to_owned())
            }
            _ => ("at-rule", clip_label(compact, 80)),
        }
    } else {
        ("rule", clip_label(compact, 80))
    }
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
                if i > bytes.len() {
                    return None;
                }
            }
            b if b == quote => return Some(i + 1),
            b'\n' | b'\r' => return None,
            _ => i += 1,
        }
    }
    None
}

fn skip_css_url(bytes: &[u8], mut i: usize) -> Option<usize> {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if matches!(bytes.get(i), Some(b'"' | b'\'')) {
        i = skip_quoted(bytes, i, bytes[i])?;
    }
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
                if i > bytes.len() {
                    return None;
                }
            }
            b')' => return Some(i + 1),
            b'\n' | b'\r' => return None,
            _ => i += 1,
        }
    }
    None
}

fn skip_balanced_braces(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_quoted(bytes, i, bytes[i])?,
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.checked_sub(1)?;
                i += 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn strip_c_comments(input: &str, allow_line_comments: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/*") {
            if let Some(end) = input[i + 2..].find("*/") {
                out.push(' ');
                i += 2 + end + 2;
                continue;
            }
            break;
        }
        if allow_line_comments && bytes[i..].starts_with(b"//") {
            out.push(' ');
            i += 2;
            i = line_end(bytes, i);
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// ---------------------------------------------------------------------------
// IDL Schemas: Protobuf, GraphQL, Prisma
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Eq, PartialEq)]
enum IdlKind {
    Proto,
    GraphQl,
    Prisma,
}

struct IdlDecl {
    kind: &'static str,
    name: String,
    short_name: String,
    start: usize,
    sig_end: usize,
    end: usize,
}

struct IdlScope {
    decl: Option<(&'static str, String, String, usize, usize)>,
    container_name: Option<String>,
    capture_children: bool,
}

fn idl_sections(text: &str, line_starts: &[usize], idl: IdlKind) -> Vec<Section> {
    let bytes = text.as_bytes();
    let mut decls: Vec<IdlDecl> = Vec::new();
    let mut stack: Vec<IdlScope> = Vec::new();
    let mut stmt_start: Option<usize> = None;
    let mut i = bom_len(text);

    let capture_here = |stack: &[IdlScope]| {
        stack.is_empty()
            || (idl == IdlKind::Proto && stack.last().is_some_and(|s| s.capture_children))
    };

    while i < bytes.len() {
        let b = bytes[i];
        // Comments
        match idl {
            IdlKind::Proto | IdlKind::Prisma => {
                if bytes[i..].starts_with(b"//") {
                    i += 2;
                    i = line_end(bytes, i);
                    continue;
                }
                if bytes[i..].starts_with(b"/*") {
                    let Some(end) = text[i + 2..].find("*/") else {
                        return Vec::new();
                    };
                    i += 2 + end + 2;
                    continue;
                }
            }
            IdlKind::GraphQl => {
                if b == b'#' {
                    i += 1;
                    i = line_end(bytes, i);
                    continue;
                }
                if bytes[i..].starts_with(b"\"\"\"") {
                    let Some(end) = skip_graphql_block_string(bytes, i) else {
                        return Vec::new();
                    };
                    i = end;
                    continue;
                }
            }
        }
        // Quoted strings
        if b == b'"' || (idl == IdlKind::Proto && b == b'\'') {
            if capture_here(&stack) {
                stmt_start.get_or_insert(i);
            }
            let Some(next) = skip_quoted(bytes, i, b) else {
                return Vec::new();
            };
            i = next;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // GraphQL brace-less `union` (and `extend union`) at depth 0
        if idl == IdlKind::GraphQl && stack.is_empty() && stmt_start.is_none() {
            if let Some((decl, next_pos)) = parse_graphql_union(text, i) {
                decls.push(decl);
                i = next_pos;
                continue;
            }
            if let Some(next_pos) = skip_graphql_braceless_decl(text, i) {
                i = next_pos;
                continue;
            }
        }

        match b {
            b';' if capture_here(&stack) => {
                stmt_start = None;
                i += 1;
            }
            b'{' => {
                let mut scope = IdlScope {
                    decl: None,
                    container_name: None,
                    capture_children: false,
                };
                if capture_here(&stack)
                    && let Some(start) = stmt_start.take()
                {
                    let raw_head = text[start..i].trim_end();
                    let cleaned = match idl {
                        IdlKind::GraphQl => strip_graphql_trivia(raw_head),
                        IdlKind::Proto | IdlKind::Prisma => strip_c_comments(raw_head, true),
                    };
                    let compact = compact_ws(&cleaned);
                    if let Some((kind, short_name)) =
                        parse_idl_header(idl, &compact, !stack.is_empty())
                    {
                        let parent = stack.iter().rev().find_map(|s| s.container_name.as_deref());
                        let qualified = match parent {
                            Some(p) => format!("{p}.{short_name}"),
                            None => short_name.clone(),
                        };
                        let sig_end = start + raw_head.len();
                        let is_proto_message = idl == IdlKind::Proto && kind == "message";
                        scope = IdlScope {
                            decl: Some((kind, qualified.clone(), short_name, start, sig_end)),
                            container_name: Some(qualified),
                            capture_children: is_proto_message && stack.is_empty(),
                        };
                    }
                }
                stack.push(scope);
                stmt_start = None;
                i += 1;
            }
            b'}' => {
                let Some(scope) = stack.pop() else {
                    return Vec::new();
                };
                if let Some((kind, name, short_name, start, sig_end)) = scope.decl {
                    decls.push(IdlDecl {
                        kind,
                        name,
                        short_name,
                        start,
                        sig_end,
                        end: i + 1,
                    });
                }
                stmt_start = None;
                i += 1;
            }
            _ => {
                if capture_here(&stack) {
                    stmt_start.get_or_insert(i);
                }
                i += 1;
            }
        }
    }

    if !stack.is_empty() || decls.len() < 2 {
        return Vec::new();
    }

    decls.sort_by_key(|d| (d.start, std::cmp::Reverse(d.end)));
    let mut out = Vec::with_capacity(decls.len());
    for decl in decls {
        let bytes = whole_line_or_exact(text, line_starts, decl.start, decl.end);
        let sig_end = decl.sig_end.min(bytes.end);
        let compact = compact_ws(&text[decl.start..sig_end]);
        let trivial =
            compact == format!("{} {}", decl.kind, decl.short_name) || compact == decl.kind;
        let header_end = if trivial { decl.start } else { sig_end };
        out.push(Section {
            name: decl.name,
            kind: decl.kind,
            bytes,
            signature_start: decl.start,
            header_end,
        });
    }
    out
}

fn parse_idl_header(idl: IdlKind, compact: &str, nested: bool) -> Option<(&'static str, String)> {
    let mut parts = compact.split_whitespace();
    let first = parts.next()?;
    match idl {
        IdlKind::Proto => {
            let kind = match first {
                "message" => "message",
                "enum" => "enum",
                "service" if !nested => "service",
                "oneof" if nested => "oneof",
                "extend" if !nested => "extend",
                _ => return None,
            };
            let name = parts.next()?;
            is_idl_ident(name).then(|| (kind, name.to_owned()))
        }
        IdlKind::GraphQl => {
            let keyword = if first == "extend" {
                parts.next()?
            } else {
                first
            };
            if keyword == "schema" {
                return Some(("schema", "schema".to_owned()));
            }
            let kind = match keyword {
                "type" => "type",
                "input" => "input",
                "interface" => "interface",
                "enum" => "enum",
                _ => return None,
            };
            let name = parts.next()?;
            is_idl_ident(name).then(|| (kind, name.to_owned()))
        }
        IdlKind::Prisma => {
            let kind = match first {
                "model" => "model",
                "enum" => "enum",
                "type" => "type",
                "view" => "view",
                "datasource" => "datasource",
                "generator" => "generator",
                _ => return None,
            };
            let name = parts.next()?;
            is_idl_ident(name).then(|| (kind, name.to_owned()))
        }
    }
}

fn is_idl_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

fn skip_graphql_block_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 3;
    while i + 3 <= bytes.len() {
        if bytes[i] == b'\\' && bytes[i + 1..].starts_with(b"\"\"\"") {
            i += 4;
            continue;
        }
        if bytes[i..].starts_with(b"\"\"\"") {
            return Some(i + 3);
        }
        i += 1;
    }
    None
}

fn strip_graphql_trivia(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.lines() {
        let code = line.split('#').next().unwrap_or(line);
        out.push_str(code);
        out.push(' ');
    }
    out
}

fn graphql_starts_keyword(rest: &str, keyword: &str) -> bool {
    rest.strip_prefix(keyword).is_some_and(|after| {
        after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || c == '{')
    })
}

fn graphql_starts_decl(rest: &str) -> bool {
    [
        "type",
        "input",
        "interface",
        "enum",
        "union",
        "scalar",
        "schema",
        "directive",
        "extend",
    ]
    .iter()
    .any(|kw| graphql_starts_keyword(rest, kw))
}

fn parse_graphql_union(text: &str, start: usize) -> Option<(IdlDecl, usize)> {
    let rest = &text[start..];
    let after_kw = if let Some(tail) = rest.strip_prefix("extend")
        && tail.starts_with(char::is_whitespace)
    {
        let tail = tail.trim_start();
        tail.strip_prefix("union")
            .filter(|t| t.starts_with(char::is_whitespace))?
    } else {
        rest.strip_prefix("union")
            .filter(|t| t.starts_with(char::is_whitespace))?
    };
    let name = after_kw
        .split_whitespace()
        .next()
        .filter(|n| is_idl_ident(n))?;
    // Advance line by line through the union definition (handling multi-line `| Member`).
    let mut pos = start;
    let mut last_content_end = start;
    let mut first_line_end = None;
    let mut line_idx = 0usize;
    while pos < text.len() {
        let line_end = text[pos..].find('\n').map_or(text.len(), |n| pos + n);
        let raw_line = text[pos..line_end].trim_end_matches('\r');
        let trimmed = raw_line.trim();
        if line_idx > 0 {
            if trimmed.is_empty() || trimmed.starts_with('#') {
                // Stop if we already saw `=` on an earlier line; comments/blanks end the union.
                if text[start..last_content_end].contains('=') {
                    break;
                }
            } else if trimmed.starts_with("\"\"\"")
                || graphql_starts_decl(trimmed)
                || trimmed.starts_with('{')
            {
                break;
            }
        }
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            last_content_end = pos + raw_line.trim_end().len();
        }
        if first_line_end.is_none() {
            first_line_end = Some(pos + raw_line.trim_end().len());
        }
        pos = (line_end + 1).min(text.len());
        line_idx += 1;
        // Single-line `union X = A | B` ends unless it trails with `=` or `|` or next line starts with `|`.
        if text[start..last_content_end].contains('=') {
            let trimmed_end = text[start..last_content_end].trim_end();
            let next_trimmed = text[pos..].trim_start();
            if !trimmed_end.ends_with(['=', '|']) && !next_trimmed.starts_with('|') {
                break;
            }
        }
    }
    let sig_end = first_line_end
        .unwrap_or(last_content_end)
        .min(last_content_end);
    Some((
        IdlDecl {
            kind: "union",
            name: name.to_owned(),
            short_name: name.to_owned(),
            start,
            sig_end,
            end: last_content_end,
        },
        pos,
    ))
}

fn skip_graphql_braceless_decl(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    if graphql_starts_keyword(rest, "scalar") || graphql_starts_keyword(rest, "directive") {
        let end = text[start..]
            .find('\n')
            .map_or(text.len(), |n| start + n + 1);
        return Some(end);
    }
    None
}

// ---------------------------------------------------------------------------
// XML / HTML / MSBuild (.csproj, .fsproj, .props, .targets, pom.xml)
// ---------------------------------------------------------------------------

struct XmlElem {
    tag: String,
    label: String,
    start: usize,
    open_tag_end: usize,
    end: usize,
    has_attrs: bool,
    parent: Option<usize>,
}

struct XmlOpen {
    elem_idx: usize,
    tag: String,
}

fn is_html_void(tag: &str) -> bool {
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn xml_sections(text: &str, line_starts: &[usize], is_html: bool) -> Vec<Section> {
    let bytes = text.as_bytes();
    let mut elems: Vec<XmlElem> = Vec::new();
    let mut stack: Vec<XmlOpen> = Vec::new();
    let mut i = bom_len(text);

    while i < bytes.len() {
        let Some(rel) = text[i..].find('<') else {
            break;
        };
        i += rel;
        if bytes[i..].starts_with(b"<!--") {
            let Some(end) = text[i + 4..].find("-->") else {
                return Vec::new();
            };
            i += 4 + end + 3;
            continue;
        }
        if bytes[i..].starts_with(b"<![CDATA[") {
            let Some(end) = text[i + 9..].find("]]>") else {
                return Vec::new();
            };
            i += 9 + end + 3;
            continue;
        }
        if bytes[i..].starts_with(b"<?") {
            let Some(end) = text[i + 2..].find("?>") else {
                return Vec::new();
            };
            i += 2 + end + 2;
            continue;
        }
        if bytes[i..].starts_with(b"<!") {
            let Some(next) = skip_xml_declaration(bytes, i + 2) else {
                return Vec::new();
            };
            i = next;
            continue;
        }
        if bytes[i..].starts_with(b"</") {
            let name_start = i + 2;
            let mut j = name_start;
            while j < bytes.len() && is_xml_name_char(bytes[j]) {
                j += 1;
            }
            if j == name_start {
                return Vec::new();
            }
            let close_name = &text[name_start..j];
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) != Some(&b'>') {
                return Vec::new();
            }
            let close_end = j + 1;
            if is_html {
                if let Some(pos) = stack
                    .iter()
                    .rposition(|open| open.tag.eq_ignore_ascii_case(close_name))
                {
                    // Close the matched element (and any unclosed inner elements).
                    while stack.len() > pos {
                        let open = stack.pop().unwrap();
                        elems[open.elem_idx].end = close_end;
                    }
                }
            } else {
                let Some(open) = stack.pop() else {
                    return Vec::new();
                };
                if open.tag != close_name {
                    return Vec::new();
                }
                elems[open.elem_idx].end = close_end;
            }
            i = close_end;
            continue;
        }

        // Opening tag `<tag ...>` or `<tag ... />`
        let tag_start = i;
        let name_start = i + 1;
        if !bytes
            .get(name_start)
            .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_' || b == b':')
        {
            if is_html {
                i += 1;
                continue;
            }
            return Vec::new();
        }
        let mut j = name_start + 1;
        while j < bytes.len() && is_xml_name_char(bytes[j]) {
            j += 1;
        }
        let tag = text[name_start..j].to_owned();
        let Some((open_tag_end, self_closing, has_attrs, label_attr)) =
            scan_xml_open_tag(text, bytes, j)
        else {
            return Vec::new();
        };

        let label = match label_attr {
            Some(attr) => format!("{tag}:{attr}"),
            None => tag.clone(),
        };
        let parent = stack.last().map(|o| o.elem_idx);
        let elem_idx = elems.len();
        let void_or_self = self_closing || (is_html && is_html_void(&tag));

        if is_html
            && !void_or_self
            && (tag.eq_ignore_ascii_case("script") || tag.eq_ignore_ascii_case("style"))
        {
            let Some(close_end) = find_html_raw_close(text, open_tag_end, &tag) else {
                return Vec::new();
            };
            elems.push(XmlElem {
                tag,
                label,
                start: tag_start,
                open_tag_end,
                end: close_end,
                has_attrs,
                parent,
            });
            i = close_end;
            continue;
        }

        elems.push(XmlElem {
            tag: tag.clone(),
            label,
            start: tag_start,
            open_tag_end,
            end: if void_or_self { open_tag_end } else { 0 },
            has_attrs,
            parent,
        });
        if !void_or_self {
            stack.push(XmlOpen { elem_idx, tag });
        }
        i = open_tag_end;
    }

    if !is_html && !stack.is_empty() {
        return Vec::new();
    }

    // Build parent -> completed children map.
    let mut roots = Vec::new();
    let mut children_of: Vec<Vec<usize>> = vec![Vec::new(); elems.len()];
    for (idx, elem) in elems.iter().enumerate() {
        if elem.end <= elem.start {
            continue;
        }
        match elem.parent {
            None => roots.push(idx),
            Some(p) => children_of[p].push(idx),
        }
    }
    if roots.is_empty() {
        return Vec::new();
    }
    if !is_html
        && roots.len() == 1
        && elems[roots[0]].tag == "plist"
        && children_of[roots[0]].len() == 1
    {
        return plist_xml_sections(
            text,
            line_starts,
            &elems,
            &children_of,
            children_of[roots[0]][0],
        );
    }
    let single_svg_wrapper = !is_html
        && roots.len() == 1
        && elems[roots[0]].tag == "svg"
        && children_of[roots[0]].len() == 1
        && children_of[children_of[roots[0]][0]].len() >= 2;
    if roots.len() == 1 && children_of[roots[0]].len() < 2 && !single_svg_wrapper {
        return Vec::new();
    }

    let mut chosen: Vec<(usize, String)> = Vec::new();
    for &root_idx in &roots {
        chosen.push((root_idx, elems[root_idx].label.clone()));
        for &d1_idx in &children_of[root_idx] {
            let d1 = &elems[d1_idx];
            chosen.push((d1_idx, d1.label.clone()));
            let d1_span = line_of(line_starts, d1.end.saturating_sub(1))
                .saturating_sub(line_of(line_starts, d1.start))
                + 1;
            let kids = &children_of[d1_idx];
            if (d1_span >= 10 || single_svg_wrapper)
                && should_expand_xml_children(d1, kids, &elems, line_starts)
            {
                for &d2_idx in kids {
                    chosen.push((d2_idx, format!("{}.{}", d1.label, elems[d2_idx].label)));
                }
            }
        }
    }

    if chosen.len() < 2 {
        return Vec::new();
    }
    let distinct_lines: BTreeSet<usize> = chosen
        .iter()
        .map(|&(idx, _)| line_of(line_starts, elems[idx].start))
        .collect();
    if distinct_lines.len() < 2 && text.len() <= MINIFIED_THRESHOLD {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(chosen.len());
    for (idx, name) in chosen {
        let elem = &elems[idx];
        let bytes = whole_line_or_exact(text, line_starts, elem.start, elem.end);
        let first_line = line_of(line_starts, elem.start);
        let last_line = line_of(line_starts, elem.end.saturating_sub(1));
        let header_end = if first_line == last_line {
            text.floor_char_boundary(elem.start + 120)
                .min(offset(first_line + 1))
                .min(bytes.end)
        } else if elem.has_attrs {
            elem.open_tag_end.min(offset(first_line + 1)).min(bytes.end)
        } else {
            elem.start
        };
        out.push(Section {
            name,
            kind: "element",
            bytes,
            signature_start: elem.start,
            header_end,
        });
    }
    out
}

fn plist_xml_sections(
    text: &str,
    line_starts: &[usize],
    elems: &[XmlElem],
    children_of: &[Vec<usize>],
    body_idx: usize,
) -> Vec<Section> {
    let body = &elems[body_idx];
    let kids = &children_of[body_idx];
    let offset = |line: usize| line_offset(line_starts, text.len(), line);

    if body.tag == "dict" {
        if kids.len() < 4 || !kids.len().is_multiple_of(2) {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(kids.len() / 2);
        for pair in kids.chunks_exact(2) {
            let key_elem = &elems[pair[0]];
            let val_elem = &elems[pair[1]];
            if key_elem.tag != "key" || key_elem.open_tag_end >= key_elem.end {
                return Vec::new();
            }
            let inner = &text[key_elem.open_tag_end..key_elem.end];
            let Some(close_rel) = inner.rfind("</") else {
                return Vec::new();
            };
            let key_name = compact_ws(&inner[..close_rel]);
            if key_name.is_empty() {
                return Vec::new();
            }
            let bytes = whole_line_or_exact(text, line_starts, key_elem.start, val_elem.end);
            let val_first = line_of(line_starts, val_elem.start);
            let val_last = line_of(line_starts, val_elem.end.saturating_sub(1));
            let (signature_start, header_end) = if val_first == val_last {
                let sig_end = text
                    .floor_char_boundary(val_elem.start + 120)
                    .min(val_elem.end)
                    .min(bytes.end);
                let sig = text.get(val_elem.start..sig_end).unwrap_or_default();
                if assignment_is_sensitive(&key_name, sig) {
                    (key_elem.start, key_elem.start)
                } else {
                    (val_elem.start, sig_end)
                }
            } else if assignment_is_sensitive(&key_name, "") {
                (key_elem.start, key_elem.start)
            } else {
                (
                    val_elem.start,
                    val_elem
                        .open_tag_end
                        .min(offset(val_first + 1))
                        .min(bytes.end),
                )
            };
            out.push(Section {
                name: clip_label(&key_name, 80),
                kind: "key",
                bytes,
                signature_start,
                header_end,
            });
        }
        return if out.len() >= 2 { out } else { Vec::new() };
    }

    if body.tag == "array" && kids.len() >= 2 {
        let mut out = Vec::with_capacity(kids.len());
        for (idx, &kid_idx) in kids.iter().enumerate() {
            let elem = &elems[kid_idx];
            let bytes = whole_line_or_exact(text, line_starts, elem.start, elem.end);
            let first = line_of(line_starts, elem.start);
            let last = line_of(line_starts, elem.end.saturating_sub(1));
            let header_end = if first == last {
                text.floor_char_boundary(elem.start + 120)
                    .min(offset(first + 1))
                    .min(bytes.end)
            } else {
                elem.open_tag_end.min(offset(first + 1)).min(bytes.end)
            };
            out.push(Section {
                name: format!("[{idx}] {}", elem.label),
                kind: "element",
                bytes,
                signature_start: elem.start,
                header_end,
            });
        }
        return out;
    }

    Vec::new()
}

fn should_expand_xml_children(
    parent: &XmlElem,
    kids: &[usize],
    elems: &[XmlElem],
    line_starts: &[usize],
) -> bool {
    if kids.is_empty() || kids.len() > 64 {
        return false;
    }
    if kids.len() == 1 {
        let child = &elems[kids[0]];
        let span = line_of(line_starts, child.end.saturating_sub(1))
            .saturating_sub(line_of(line_starts, child.start))
            + 1;
        return span >= 4 && !child.tag.eq_ignore_ascii_case(&parent.tag);
    }
    let distinct_labels: BTreeSet<&str> = kids.iter().map(|&i| elems[i].label.as_str()).collect();
    if distinct_labels.len() < 2 {
        return false;
    }
    let mut multiline = 0usize;
    let mut any_large = false;
    for &kid in kids {
        let elem = &elems[kid];
        let span = line_of(line_starts, elem.end.saturating_sub(1))
            .saturating_sub(line_of(line_starts, elem.start))
            + 1;
        if span >= 2 {
            multiline += 1;
        }
        if span >= 4 {
            any_large = true;
        }
    }
    multiline >= 2 || any_large
}

fn is_xml_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.')
}

fn skip_xml_declaration(bytes: &[u8], mut i: usize) -> Option<usize> {
    let mut bracket_depth = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b'>' if bracket_depth == 0 => return Some(i + 1),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn scan_xml_open_tag(
    text: &str,
    bytes: &[u8],
    mut i: usize,
) -> Option<(usize, bool, bool, Option<String>)> {
    let mut has_attrs = false;
    let mut best_label: Option<(u8, String)> = None;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        if bytes[i] == b'>' {
            return Some((i + 1, false, has_attrs, best_label.map(|(_, v)| v)));
        }
        if bytes[i..].starts_with(b"/>") {
            return Some((i + 2, true, has_attrs, best_label.map(|(_, v)| v)));
        }
        // Attribute name
        let attr_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'>' | b'/')
        {
            i += 1;
        }
        if i == attr_start {
            return None;
        }
        has_attrs = true;
        let attr_name = &text[attr_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            // Boolean HTML attribute (e.g. `disabled`, `defer`)
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if let Some(&q @ (b'"' | b'\'')) = bytes.get(i) {
            let val_start = i + 1;
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            let val = &text[val_start..i];
            i += 1;
            val
        } else {
            let val_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'>' | b'/')
            {
                i += 1;
            }
            &text[val_start..i]
        };
        let priority = if attr_name.eq_ignore_ascii_case("id") {
            Some(0)
        } else if attr_name.eq_ignore_ascii_case("name") {
            Some(1)
        } else if attr_name.eq_ignore_ascii_case("label") {
            Some(2)
        } else if attr_name.eq_ignore_ascii_case("key") {
            Some(3)
        } else {
            None
        };
        if let Some(p) = priority
            && best_label.as_ref().is_none_or(|(cur, _)| p < *cur)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed.len() <= 60 && !trimmed.contains(['\n', '\r']) {
                best_label = Some((p, trimmed.to_owned()));
            }
        }
    }
    None
}

fn find_html_raw_close(text: &str, start: usize, tag: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let rel = text[i..].find("</")?;
        let close_start = i + rel;
        let name_start = close_start + 2;
        let name_end = name_start + tag.len();
        if name_end <= bytes.len()
            && bytes[name_start..name_end].eq_ignore_ascii_case(tag.as_bytes())
        {
            let mut j = name_end;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'>') {
                return Some(j + 1);
            }
        }
        i = close_start + 2;
    }
    None
}

// ---------------------------------------------------------------------------
// Nix (*.nix flakes, modules, derivations, libraries)
// ---------------------------------------------------------------------------

struct NixScan<'a> {
    src: &'a str,
    bytes: &'a [u8],
    /// Maps the opening byte of every `{`, `[`, `(`, `"`, `''`, `#`, `/*` to
    /// its exclusive closing byte (for strings/comments) or exact closing token
    /// byte index (for `{`, `[`, `(`).
    pair_end: BTreeMap<usize, usize>,
    trivia_end: BTreeMap<usize, usize>,
}

/// What the Nix and HCL scanners are inside of: a bracket or string opened at a
/// byte, or a `${`/`%{` interpolation that the next unmatched `}` ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanFrame {
    Brace(usize),
    Bracket(usize),
    Paren(usize),
    DoubleQuote(usize),
    IndentedString(usize),
    Interp,
}

/// Opens a frame for `{`, `[` or `(` at byte `i`, or closes the innermost one
/// for `}`, `]` or `)`, recording a bracket's closing byte as the pair end of
/// its opening byte. A `}` also ends an interpolation. Other bytes change
/// nothing; `None` when a closing byte does not match the innermost frame.
fn scan_bracket(
    byte: u8,
    i: usize,
    stack: &mut Vec<ScanFrame>,
    pair_end: &mut BTreeMap<usize, usize>,
) -> Option<()> {
    match byte {
        b'{' => stack.push(ScanFrame::Brace(i)),
        b'[' => stack.push(ScanFrame::Bracket(i)),
        b'(' => stack.push(ScanFrame::Paren(i)),
        b'}' | b']' | b')' => match (byte, stack.pop()?) {
            (b'}', ScanFrame::Brace(open))
            | (b']', ScanFrame::Bracket(open))
            | (b')', ScanFrame::Paren(open)) => {
                pair_end.insert(open, i);
            }
            (b'}', ScanFrame::Interp) => {}
            _ => return None,
        },
        _ => {}
    }
    Some(())
}

impl<'a> NixScan<'a> {
    fn parse(src: &'a str) -> Option<Self> {
        let bytes = src.as_bytes();
        let mut pair_end = BTreeMap::new();
        let mut trivia_end = BTreeMap::new();
        let mut stack: Vec<ScanFrame> = Vec::new();
        let mut i = bom_len(src);

        while i < bytes.len() {
            match stack.last().copied() {
                Some(ScanFrame::DoubleQuote(str_start)) => match bytes[i] {
                    b'\\' => {
                        i += 2;
                        if i > bytes.len() {
                            return None;
                        }
                    }
                    b'$' if bytes.get(i + 1) == Some(&b'{') => {
                        stack.push(ScanFrame::Interp);
                        i += 2;
                    }
                    b'"' => {
                        stack.pop();
                        i += 1;
                        if stack.is_empty()
                            || matches!(
                                stack.last(),
                                Some(
                                    ScanFrame::Brace(_)
                                        | ScanFrame::Bracket(_)
                                        | ScanFrame::Paren(_)
                                        | ScanFrame::Interp
                                )
                            )
                        {
                            pair_end.insert(str_start, i);
                        }
                    }
                    _ => i += 1,
                },
                Some(ScanFrame::IndentedString(str_start)) => {
                    if bytes[i..].starts_with(b"'''") || bytes[i..].starts_with(b"''$") {
                        i += 3;
                    } else if bytes[i..].starts_with(b"''\\") {
                        i += 3;
                        if i < bytes.len() {
                            i += 1;
                        } else {
                            return None;
                        }
                    } else if bytes[i..].starts_with(b"${") {
                        stack.push(ScanFrame::Interp);
                        i += 2;
                    } else if bytes[i..].starts_with(b"''") {
                        stack.pop();
                        i += 2;
                        pair_end.insert(str_start, i);
                    } else {
                        i += 1;
                    }
                }
                _ => {
                    if bytes[i] == b'#' {
                        let start = i;
                        i += 1;
                        i = line_end(bytes, i);
                        trivia_end.insert(start, i);
                        continue;
                    }
                    if bytes[i..].starts_with(b"/*") {
                        let start = i;
                        let end = src[i + 2..].find("*/")?;
                        i += 2 + end + 2;
                        trivia_end.insert(start, i);
                        continue;
                    }
                    if bytes[i] == b'"' {
                        stack.push(ScanFrame::DoubleQuote(i));
                        i += 1;
                        continue;
                    }
                    if bytes[i..].starts_with(b"''") {
                        stack.push(ScanFrame::IndentedString(i));
                        i += 2;
                        continue;
                    }
                    scan_bracket(bytes[i], i, &mut stack, &mut pair_end)?;
                    i += 1;
                }
            }
        }

        if !stack.is_empty() {
            return None;
        }
        Some(Self {
            src,
            bytes,
            pair_end,
            trivia_end,
        })
    }

    fn skip_trivia(&self, mut pos: usize, limit: usize) -> usize {
        while pos < limit {
            if self.bytes[pos].is_ascii_whitespace() {
                pos += 1;
            } else if let Some(&end) = self.trivia_end.get(&pos) {
                pos = end.min(limit);
            } else {
                break;
            }
        }
        pos
    }

    fn keyword_at(&self, pos: usize, limit: usize, kw: &str) -> Option<usize> {
        let end = pos + kw.len();
        if end > limit || !self.bytes[pos..end].eq(kw.as_bytes()) {
            return None;
        }
        if pos > 0 && is_nix_ident_cont(self.bytes[pos - 1]) {
            return None;
        }
        if end < limit && is_nix_ident_cont(self.bytes[end]) {
            return None;
        }
        Some(end)
    }

    fn read_ident(&self, pos: usize, limit: usize) -> Option<(&'a str, usize)> {
        if pos >= limit || !is_nix_ident_start(self.bytes[pos]) {
            return None;
        }
        let mut end = pos + 1;
        while end < limit && is_nix_ident_cont(self.bytes[end]) {
            end += 1;
        }
        Some((&self.src[pos..end], end))
    }

    /// Advance past one balanced token (comment, string, `{...}`, `[...]`, `(...)`,
    /// identifier, or single byte).
    fn step_balanced(&self, pos: usize, limit: usize) -> usize {
        if pos >= limit {
            return limit;
        }
        if let Some(&end) = self.trivia_end.get(&pos) {
            return end.min(limit);
        }
        match self.bytes[pos] {
            b'{' | b'[' | b'(' => {
                if let Some(&close) = self.pair_end.get(&pos) {
                    return (close + 1).min(limit);
                }
            }
            b'"' => {
                if let Some(&end) = self.pair_end.get(&pos) {
                    return end.min(limit);
                }
            }
            b'\'' if self.bytes[pos..].starts_with(b"''") => {
                if let Some(&end) = self.pair_end.get(&pos) {
                    return end.min(limit);
                }
            }
            _ => {}
        }
        if is_nix_ident_start(self.bytes[pos]) {
            let mut end = pos + 1;
            while end < limit && is_nix_ident_cont(self.bytes[end]) {
                end += 1;
            }
            return end;
        }
        pos + 1
    }

    /// Peel one Nix lambda parameter header (`x:`, `{ a, b, ... }:`,
    /// `{ a, ... }@inputs:`, `inputs@{ a, ... }:`) at `pos`.
    fn peel_lambda_header(&self, pos: usize, limit: usize) -> Option<usize> {
        let p = self.skip_trivia(pos, limit);
        if p >= limit {
            return None;
        }
        if self.bytes[p] == b'{' {
            let close = *self.pair_end.get(&p)?;
            if close >= limit {
                return None;
            }
            let mut after = self.skip_trivia(close + 1, limit);
            if after < limit && self.bytes[after] == b'@' {
                after = self.skip_trivia(after + 1, limit);
                let (_, next) = self.read_ident(after, limit)?;
                after = self.skip_trivia(next, limit);
            }
            if after < limit && self.bytes[after] == b':' {
                return Some(self.skip_trivia(after + 1, limit));
            }
            return None;
        }
        if let Some((ident, next)) = self.read_ident(p, limit) {
            if matches!(
                ident,
                "let" | "in" | "rec" | "with" | "if" | "then" | "else" | "assert" | "inherit"
            ) {
                return None;
            }
            let after = self.skip_trivia(next, limit);
            if after < limit && self.bytes[after] == b':' {
                // Reject URIs like `https://...` or `github:...` where `:` is
                // immediately followed by a non-whitespace path character.
                let next_byte = self.bytes.get(after + 1).copied();
                if matches!(
                    next_byte,
                    None | Some(b' ' | b'\t' | b'\r' | b'\n' | b'#' | b'/' | b'{' | b'(' | b'[')
                ) && !self.bytes[after..].starts_with(b"://")
                {
                    return Some(self.skip_trivia(after + 1, limit));
                }
            }
            if after < limit && self.bytes[after] == b'@' {
                let brace = self.skip_trivia(after + 1, limit);
                if brace < limit && self.bytes[brace] == b'{' {
                    let close = *self.pair_end.get(&brace)?;
                    if close >= limit {
                        return None;
                    }
                    let colon = self.skip_trivia(close + 1, limit);
                    if colon < limit && self.bytes[colon] == b':' {
                        return Some(self.skip_trivia(colon + 1, limit));
                    }
                }
            }
        }
        None
    }

    fn is_lambda(&self, start: usize, end: usize) -> bool {
        self.peel_lambda_header(start, end).is_some()
    }
}

fn is_nix_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_nix_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'\'' | b'-')
}

struct NixBinding {
    name: String,
    start: usize,
    val_start: usize,
    val_end: usize,
    end: usize,
}

fn parse_nix_attrpath(scan: &NixScan<'_>, mut pos: usize, limit: usize) -> Option<(String, usize)> {
    let mut parts = Vec::new();
    loop {
        pos = scan.skip_trivia(pos, limit);
        if pos >= limit {
            return None;
        }
        if scan.bytes[pos] == b'"' {
            let end = *scan.pair_end.get(&pos)?;
            if end > limit {
                return None;
            }
            parts.push(scan.src[pos + 1..end - 1].to_owned());
            pos = end;
        } else if scan.bytes[pos..].starts_with(b"${") {
            let close = *scan.pair_end.get(&(pos + 1))?;
            if close >= limit {
                return None;
            }
            parts.push(compact_ws(&scan.src[pos..=close]));
            pos = close + 1;
        } else if let Some((ident, next)) = scan.read_ident(pos, limit) {
            if parts.is_empty() && matches!(ident, "inherit" | "in" | "let") {
                return None;
            }
            parts.push(ident.to_owned());
            pos = next;
        } else {
            return None;
        }
        let after = scan.skip_trivia(pos, limit);
        if after < limit && scan.bytes[after] == b'.' {
            pos = after + 1;
        } else {
            return Some((parts.join("."), pos));
        }
    }
}

fn find_nix_binding_semi(scan: &NixScan<'_>, mut pos: usize, limit: usize) -> Option<usize> {
    let mut let_depth = 0usize;
    while pos < limit {
        pos = scan.skip_trivia(pos, limit);
        if pos >= limit {
            break;
        }
        if let Some(after) = scan.keyword_at(pos, limit, "let") {
            let_depth += 1;
            pos = after;
            continue;
        }
        if let Some(after) = scan.keyword_at(pos, limit, "in") {
            if let_depth == 0 {
                return None;
            }
            let_depth -= 1;
            pos = after;
            continue;
        }
        if scan.bytes[pos] == b';' && let_depth == 0 {
            return Some(pos);
        }
        pos = scan.step_balanced(pos, limit);
    }
    None
}

fn parse_nix_bindings_until(
    scan: &NixScan<'_>,
    mut pos: usize,
    limit: usize,
    stop_on_in: bool,
) -> Option<(Vec<NixBinding>, usize)> {
    let mut bindings = Vec::new();
    loop {
        pos = scan.skip_trivia(pos, limit);
        if pos >= limit {
            return if stop_on_in {
                None
            } else {
                Some((bindings, pos))
            };
        }
        if stop_on_in && let Some(after_in) = scan.keyword_at(pos, limit, "in") {
            return Some((bindings, after_in));
        }
        if scan.bytes[pos] == b';' {
            pos += 1;
            continue;
        }
        if let Some(after_inherit) = scan.keyword_at(pos, limit, "inherit") {
            let semi = find_nix_binding_semi(scan, after_inherit, limit)?;
            pos = semi + 1;
            continue;
        }
        let binding_start = pos;
        let Some((name, after_path)) = parse_nix_attrpath(scan, pos, limit) else {
            // Skip unrecognized statement up to next `;` or bail cleanly on `let`.
            let semi = find_nix_binding_semi(scan, pos, limit)?;
            pos = semi + 1;
            continue;
        };
        let eq = scan.skip_trivia(after_path, limit);
        if eq >= limit || scan.bytes[eq] != b'=' || scan.bytes.get(eq + 1) == Some(&b'=') {
            return None;
        }
        let val_start = scan.skip_trivia(eq + 1, limit);
        let semi = find_nix_binding_semi(scan, val_start, limit)?;
        let val_end = scan.src[val_start..semi].trim_end().len() + val_start;
        bindings.push(NixBinding {
            name,
            start: binding_start,
            val_start,
            val_end,
            end: semi + 1,
        });
        pos = semi + 1;
    }
}

fn is_nix_major_section(name: &str) -> bool {
    let root = name.split('.').next().unwrap_or(name);
    matches!(
        root,
        "description"
            | "inputs"
            | "outputs"
            | "nixConfig"
            | "options"
            | "config"
            | "imports"
            | "packages"
            | "devShells"
            | "nixosConfigurations"
            | "darwinConfigurations"
            | "homeConfigurations"
            | "nixosModules"
            | "homeModules"
            | "overlays"
            | "checks"
            | "apps"
            | "formatter"
            | "lib"
            | "perSystem"
    )
}

fn is_nix_expandable_parent(name: &str) -> bool {
    if matches!(
        name,
        "packages"
            | "devShells"
            | "nixosConfigurations"
            | "darwinConfigurations"
            | "homeConfigurations"
            | "nixosModules"
            | "homeModules"
            | "overlays"
            | "checks"
            | "apps"
            | "lib"
            | "options"
            | "config"
            | "perSystem"
            | "services"
            | "programs"
    ) {
        return true;
    }
    if let Some((head, tail)) = name.split_once('.') {
        return matches!(head, "packages" | "devShells" | "checks" | "apps")
            && !tail.contains('.')
            && tail.contains('-');
    }
    false
}

fn nix_split_merge_operands(scan: &NixScan<'_>, start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut seg_start = start;
    let mut pos = start;
    let mut let_depth = 0usize;
    while pos < end {
        pos = scan.skip_trivia(pos, end);
        if pos >= end {
            break;
        }
        if let Some(after) = scan.keyword_at(pos, end, "let") {
            let_depth += 1;
            pos = after;
            continue;
        }
        if let Some(after) = scan.keyword_at(pos, end, "in") {
            let_depth = let_depth.saturating_sub(1);
            pos = after;
            continue;
        }
        if let_depth == 0 && pos + 1 < end && &scan.bytes[pos..pos + 2] == b"//" {
            parts.push((seg_start, pos));
            pos += 2;
            seg_start = pos;
            continue;
        }
        pos = scan.step_balanced(pos, end);
    }
    if !parts.is_empty() {
        parts.push((seg_start, end));
    }
    parts
}

fn nix_find_body_expr(scan: &NixScan<'_>, start: usize, end: usize) -> Option<(usize, usize)> {
    let mut pos = scan.skip_trivia(start, end);
    let mut last_brace: Option<(usize, usize)> = None;
    let mut last_paren: Option<(usize, usize)> = None;
    while pos < end {
        pos = scan.skip_trivia(pos, end);
        if pos >= end {
            break;
        }
        if scan.bytes[pos] == b'{'
            && let Some(&close) = scan.pair_end.get(&pos)
            && close < end
        {
            last_brace = Some((pos, close + 1));
            pos = close + 1;
            continue;
        }
        if scan.bytes[pos] == b'('
            && let Some(&close) = scan.pair_end.get(&pos)
            && close < end
        {
            let inner = scan.skip_trivia(pos + 1, close);
            if scan.is_lambda(inner, close)
                || scan.keyword_at(inner, close, "let").is_some()
                || scan.bytes.get(inner) == Some(&b'{')
            {
                last_paren = Some((pos + 1, close));
            }
            pos = close + 1;
            continue;
        }
        pos = scan.step_balanced(pos, end);
    }
    last_paren.or(last_brace)
}

fn emit_nix_binding(
    text: &str,
    line_starts: &[usize],
    b: &NixBinding,
    name: String,
    kind: &'static str,
    out: &mut Vec<Section>,
) {
    let bytes = whole_line_or_exact(text, line_starts, b.start, b.end);
    let first_line = line_of(line_starts, b.start);
    let line_end = line_offset(line_starts, text.len(), first_line + 1).min(bytes.end);
    let first_text = text[b.start..line_end].trim();
    let redundant_open = first_text == format!("{} = {{", b.name)
        || first_text == format!("{} = rec {{", b.name)
        || first_text == format!("{} =", b.name);
    let header_end = if redundant_open || assignment_is_sensitive(&b.name, &text[b.start..line_end])
    {
        b.start
    } else {
        line_end
    };
    out.push(Section {
        name: clip_label(&name, 96),
        kind,
        bytes,
        signature_start: b.start,
        header_end,
    });
}

fn extract_nix_expr(
    scan: &NixScan<'_>,
    line_starts: &[usize],
    span: Range<usize>,
    prefix: Option<&str>,
    depth: usize,
    emit_lets: bool,
    out: &mut Vec<Section>,
) -> Option<()> {
    if depth > 4 {
        return Some(());
    }
    let (mut start, mut end) = (span.start, span.end);
    loop {
        start = scan.skip_trivia(start, end);
        if start >= end {
            return Some(());
        }
        if let Some(after) = scan.peel_lambda_header(start, end) {
            start = after;
            continue;
        }
        if let Some(after_let) = scan.keyword_at(start, end, "let") {
            let (lets, after_in) = parse_nix_bindings_until(scan, after_let, end, true)?;
            if emit_lets {
                for b in &lets {
                    emit_nix_binding(scan.src, line_starts, b, b.name.clone(), "let", out);
                }
            }
            start = after_in;
            continue;
        }
        if let Some(after_with) = scan.keyword_at(start, end, "with") {
            let semi = find_nix_binding_semi(scan, after_with, end)?;
            start = semi + 1;
            continue;
        }
        if scan.bytes[start] == b'('
            && let Some(&close) = scan.pair_end.get(&start)
            && close < end
            && scan.skip_trivia(close + 1, end) >= end
        {
            start += 1;
            end = close;
            continue;
        }
        break;
    }

    let merge_parts = nix_split_merge_operands(scan, start, end);
    if !merge_parts.is_empty() {
        for (pstart, pend) in merge_parts {
            extract_nix_expr(
                scan,
                line_starts,
                pstart..pend,
                prefix,
                depth,
                emit_lets,
                out,
            )?;
        }
        return Some(());
    }

    let brace_pos = if let Some(after_rec) = scan.keyword_at(start, end, "rec") {
        let p = scan.skip_trivia(after_rec, end);
        (p < end && scan.bytes[p] == b'{').then_some(p)
    } else if start < end && scan.bytes[start] == b'{' {
        Some(start)
    } else {
        None
    };

    let Some(open_brace) = brace_pos else {
        if let Some((inner_start, inner_end)) = nix_find_body_expr(scan, start, end) {
            extract_nix_expr(
                scan,
                line_starts,
                inner_start..inner_end,
                prefix,
                depth,
                emit_lets,
                out,
            )?;
        }
        return Some(());
    };

    let close_brace = *scan.pair_end.get(&open_brace)?;
    if close_brace >= end {
        return None;
    }
    let (bindings, _) = parse_nix_bindings_until(scan, open_brace + 1, close_brace, false)?;
    for b in &bindings {
        let full_name = match prefix {
            Some(p) => format!("{p}.{}", b.name),
            None => b.name.clone(),
        };
        let is_fn = scan.is_lambda(b.val_start, b.val_end);
        let kind = if b.name == "outputs" && prefix.is_none() {
            "section"
        } else if is_fn {
            "function"
        } else if prefix.is_none() && is_nix_major_section(&b.name) && !b.name.contains('.') {
            "section"
        } else {
            "attr"
        };
        emit_nix_binding(scan.src, line_starts, b, full_name.clone(), kind, out);

        if b.name == "outputs" && prefix.is_none() {
            extract_nix_expr(
                scan,
                line_starts,
                b.val_start..b.val_end,
                None,
                depth + 1,
                true,
                out,
            )?;
        } else if depth < 2 && !is_fn {
            let span_lines = line_of(line_starts, b.end.saturating_sub(1))
                .saturating_sub(line_of(line_starts, b.start))
                + 1;
            let expandable = is_nix_expandable_parent(&full_name) || span_lines >= 8;
            if expandable {
                let mut child_out = Vec::new();
                if extract_nix_expr(
                    scan,
                    line_starts,
                    b.val_start..b.val_end,
                    Some(&full_name),
                    depth + 1,
                    false,
                    &mut child_out,
                )
                .is_some()
                {
                    let keep = if is_nix_expandable_parent(&full_name) {
                        !child_out.is_empty() && child_out.len() <= 64
                    } else {
                        (2..=64).contains(&child_out.len())
                    };
                    if keep {
                        out.extend(child_out);
                    }
                }
            }
        }
    }
    Some(())
}

fn nix_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    if line_starts.len() < 2 {
        return Vec::new();
    }
    let Some(scan) = NixScan::parse(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if extract_nix_expr(&scan, line_starts, 0..text.len(), None, 0, true, &mut out).is_none() {
        return Vec::new();
    }
    if out.len() < 2 {
        return Vec::new();
    }
    out
}

// ---------------------------------------------------------------------------
// Nginx (nginx.conf, *.nginx, *.conf fallback)
// ---------------------------------------------------------------------------

struct BraceBlock {
    start: usize,
    open_brace: usize,
    end: usize,
    children: Vec<BraceBlock>,
}

fn parse_nginx_blocks(text: &str) -> Option<Vec<BraceBlock>> {
    let bytes = text.as_bytes();
    let mut i = bom_len(text);
    let mut stack: Vec<(usize, usize, Vec<BraceBlock>)> = Vec::new();
    let mut roots: Vec<BraceBlock> = Vec::new();
    let mut stmt_start: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' {
            i = line_end(bytes, i);
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            stmt_start.get_or_insert(i);
            i = skip_quoted(bytes, i, b)?;
            continue;
        }
        if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
            stmt_start.get_or_insert(i);
            i += 2;
            while i < bytes.len() && bytes[i] != b'}' && bytes[i] != b'\n' {
                i += 1;
            }
            if bytes.get(i) == Some(&b'}') {
                i += 1;
            }
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b';' => {
                stmt_start = None;
                i += 1;
            }
            b'{' => {
                let start = stmt_start.take()?;
                stack.push((start, i, Vec::new()));
                i += 1;
            }
            b'}' => {
                close_brace_block(&mut stack, &mut roots, i + 1)?;
                stmt_start = None;
                i += 1;
            }
            _ => {
                stmt_start.get_or_insert(i);
                i += 1;
            }
        }
    }
    if !stack.is_empty() {
        return None;
    }
    Some(roots)
}

fn nginx_clean_prelude(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let stripped = strip_hash_comment(line);
        out.push_str(stripped);
        out.push(' ');
    }
    compact_ws(&out)
}

/// Scan direct (non-nested) simple directives inside an Nginx block body.
fn nginx_direct_directives(text: &str, block: &BraceBlock) -> Vec<(usize, String, String)> {
    let bytes = text.as_bytes();
    let body_start = block.open_brace + 1;
    let body_end = block.end.saturating_sub(1);
    let mut directives = Vec::new();
    let mut i = body_start;
    let mut depth = 0usize;
    let mut stmt_start: Option<usize> = None;

    while i < body_end {
        let b = bytes[i];
        if b == b'#' {
            while i < body_end && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if matches!(b, b'"' | b'\'') {
            if depth == 0 {
                stmt_start.get_or_insert(i);
            }
            let Some(next) = skip_quoted(bytes, i, b) else {
                break;
            };
            i = next.min(body_end);
            continue;
        }
        if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
            if depth == 0 {
                stmt_start.get_or_insert(i);
            }
            i += 2;
            while i < body_end && bytes[i] != b'}' && bytes[i] != b'\n' {
                i += 1;
            }
            if i < body_end && bytes[i] == b'}' {
                i += 1;
            }
            continue;
        }
        match b {
            b'{' => {
                if depth == 0 {
                    stmt_start = None;
                }
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b';' if depth == 0 => {
                if let Some(start) = stmt_start.take() {
                    let clean = nginx_clean_prelude(&text[start..i]);
                    let mut parts = clean.splitn(2, char::is_whitespace);
                    if let Some(kw) = parts.next()
                        && !kw.is_empty()
                    {
                        let args = parts.next().unwrap_or_default().trim().to_owned();
                        directives.push((start, kw.to_ascii_lowercase(), args));
                    }
                }
                i += 1;
            }
            _ => {
                if depth == 0 && !b.is_ascii_whitespace() {
                    stmt_start.get_or_insert(i);
                }
                i += 1;
            }
        }
    }
    directives
}

fn emit_nginx_blocks(
    text: &str,
    line_starts: &[usize],
    blocks: &[BraceBlock],
    server_count: &mut usize,
    out: &mut Vec<Section>,
) {
    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    for block in blocks {
        let prelude = nginx_clean_prelude(&text[block.start..block.open_brace]);
        let mut parts = prelude.splitn(2, char::is_whitespace);
        let kw = parts.next().unwrap_or_default().to_ascii_lowercase();
        let args = parts.next().unwrap_or_default().trim();

        let bytes = whole_line_or_exact(text, line_starts, block.start, block.end);
        let mut sig_start = block.start;
        let mut header_end = block.start;

        let emitted = match kw.as_str() {
            "http" | "events" | "stream" | "mail" | "types" => Some(("block", kw.clone())),
            "upstream" if !args.is_empty() => Some(("upstream", clip_label(args, 80))),
            "server" => {
                *server_count += 1;
                let directives = nginx_direct_directives(text, block);
                let server_name = directives
                    .iter()
                    .find(|(_, d, a)| d == "server_name" && !a.is_empty())
                    .map(|(_, _, a)| a.clone());
                let listen = directives
                    .iter()
                    .find(|(_, d, a)| d == "listen" && !a.is_empty());
                let name = match (server_name, listen) {
                    (Some(sn), Some((lpos, _, _))) => {
                        let lline = line_of(line_starts, *lpos);
                        let ls = offset(lline);
                        let le = offset(lline + 1).min(bytes.end);
                        if ls >= bytes.start && le >= ls {
                            sig_start = ls;
                            header_end = le;
                        }
                        clip_label(&sn, 72)
                    }
                    (Some(sn), None) => clip_label(&sn, 72),
                    (None, Some((_, _, largs))) => clip_label(largs, 72),
                    (None, None) => format!("server-{server_count}"),
                };
                Some(("server", name))
            }
            "location" if !args.is_empty() => {
                let directives = nginx_direct_directives(text, block);
                let target = directives
                    .iter()
                    .find(|(_, d, _)| {
                        matches!(
                            d.as_str(),
                            "proxy_pass" | "grpc_pass" | "fastcgi_pass" | "uwsgi_pass"
                        )
                    })
                    .or_else(|| directives.iter().find(|(_, d, _)| d == "return"))
                    .or_else(|| {
                        directives
                            .iter()
                            .find(|(_, d, _)| matches!(d.as_str(), "try_files" | "alias" | "root"))
                    });
                if let Some((pos, _, _)) = target {
                    let line = line_of(line_starts, *pos);
                    let ls = offset(line);
                    let le = offset(line + 1).min(bytes.end);
                    let safe = text.get(ls..le).is_some_and(|sig| {
                        !justless_core::redact::finds_secret(sig)
                            && !YAML_SECRET_TOKEN.is_match(sig)
                            && !yaml_has_credential_url(sig)
                    });
                    if safe && ls >= bytes.start && le >= ls {
                        sig_start = ls;
                        header_end = le;
                    }
                }
                Some(("location", clip_label(args, 80)))
            }
            "map" | "geo" | "split_clients" | "limit_except" if !args.is_empty() => {
                Some(("block", clip_label(&prelude, 80)))
            }
            _ => None,
        };

        if let Some((kind, name)) = emitted {
            out.push(Section {
                name,
                kind,
                bytes,
                signature_start: sig_start,
                header_end,
            });
        }
        if !block.children.is_empty() {
            emit_nginx_blocks(text, line_starts, &block.children, server_count, out);
        }
    }
}

fn nginx_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    if line_starts.len() < 2 {
        return Vec::new();
    }
    let Some(blocks) = parse_nginx_blocks(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut server_count = 0usize;
    emit_nginx_blocks(text, line_starts, &blocks, &mut server_count, &mut out);
    if out.len() < 2 {
        return Vec::new();
    }
    out
}

// ---------------------------------------------------------------------------
// Caddy (Caddyfile, Caddyfile.*, *.caddyfile, *.caddy)
// ---------------------------------------------------------------------------

fn skip_caddy_heredoc(text: &str, start: usize) -> Option<usize> {
    // `<<MARKER\n...\n<indent>MARKER`
    let after = start + 2;
    let line_end = text[after..].find('\n').map_or(text.len(), |n| after + n);
    let marker = text[after..line_end].trim();
    if marker.is_empty()
        || !marker
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let mut pos = (line_end + 1).min(text.len());
    while pos < text.len() {
        let next_nl = text[pos..].find('\n').map_or(text.len(), |n| pos + n);
        let line = text[pos..next_nl].trim_end_matches('\r');
        if line
            .trim()
            .strip_prefix(marker)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return Some((next_nl + 1).min(text.len()));
        }
        pos = (next_nl + 1).min(text.len());
    }
    None
}

fn is_caddy_block_brace(bytes: &[u8], idx: usize) -> bool {
    let prev_ok = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
    let next_ok = bytes
        .get(idx + 1)
        .is_none_or(|&b| b.is_ascii_whitespace() || b == b'#');
    prev_ok && next_ok
}

fn parse_caddy_blocks(text: &str) -> Option<Vec<BraceBlock>> {
    let bytes = text.as_bytes();
    let mut i = bom_len(text);
    let mut stack: Vec<(usize, usize, Vec<BraceBlock>)> = Vec::new();
    let mut roots: Vec<BraceBlock> = Vec::new();
    let mut stmt_start: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' {
            i = line_end(bytes, i);
            continue;
        }
        if b == b'"' {
            stmt_start.get_or_insert(i);
            i = skip_quoted(bytes, i, b'"')?;
            continue;
        }
        if b == b'`' {
            stmt_start.get_or_insert(i);
            let close = text[i + 1..].find('`')?;
            i += 1 + close + 1;
            continue;
        }
        if bytes[i..].starts_with(b"<<") {
            stmt_start.get_or_insert(i);
            i = skip_caddy_heredoc(text, i)?;
            stmt_start = None;
            continue;
        }
        if b == b'\n' {
            // In Caddyfile, top-level site lists may continue across lines with a
            // trailing comma; otherwise a newline without `{` finishes a single-line
            // directive inside a block.
            if !stack.is_empty() {
                stmt_start = None;
            } else if let Some(start) = stmt_start {
                let prev = text[start..i].trim_end();
                if !prev.ends_with(',') && !prev.ends_with('\\') {
                    // Single-line directive at top level (not a block header) resets
                    // unless the next non-empty line is `{` (not typical in Caddy).
                    stmt_start = None;
                }
            }
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Inline Caddy placeholder like `{http.request.uri}` or `{$PORT}`:
        if b == b'{' && !is_caddy_block_brace(bytes, i) {
            stmt_start.get_or_insert(i);
            i += 1;
            while i < bytes.len() && bytes[i] != b'}' && bytes[i] != b'\n' {
                i += 1;
            }
            if bytes.get(i) == Some(&b'}') {
                i += 1;
            }
            continue;
        }
        if b == b'{' && is_caddy_block_brace(bytes, i) {
            let start = stmt_start.take().unwrap_or(i);
            stack.push((start, i, Vec::new()));
            i += 1;
            continue;
        }
        if b == b'}' && is_caddy_block_brace(bytes, i) {
            close_brace_block(&mut stack, &mut roots, i + 1)?;
            stmt_start = None;
            i += 1;
            continue;
        }
        stmt_start.get_or_insert(i);
        i += 1;
    }

    if !stack.is_empty() {
        return None;
    }
    Some(roots)
}

fn close_brace_block(
    stack: &mut Vec<(usize, usize, Vec<BraceBlock>)>,
    roots: &mut Vec<BraceBlock>,
    end: usize,
) -> Option<()> {
    let (start, open_brace, children) = stack.pop()?;
    let block = BraceBlock {
        start,
        open_brace,
        end,
        children,
    };
    if let Some(parent) = stack.last_mut() {
        parent.2.push(block);
    } else {
        roots.push(block);
    }
    Some(())
}

fn caddy_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    if line_starts.len() < 2 {
        return Vec::new();
    }
    let Some(blocks) = parse_caddy_blocks(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for block in &blocks {
        let prelude = nginx_clean_prelude(&text[block.start..block.open_brace]);
        let bytes = whole_line_or_exact(text, line_starts, block.start, block.end);
        let (kind, name, expand_children) = if prelude.is_empty() {
            ("section", "global".to_owned(), false)
        } else if let Some(inner) = prelude.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
            && !inner.trim().is_empty()
        {
            ("snippet", clip_label(inner.trim(), 72), false)
        } else if let Some(inner) = prelude.strip_prefix("&(").and_then(|s| s.strip_suffix(')'))
            && !inner.trim().is_empty()
        {
            ("route", clip_label(inner.trim(), 72), false)
        } else {
            ("site", clip_label(&prelude, 80), true)
        };
        out.push(Section {
            name,
            kind,
            bytes,
            signature_start: block.start,
            header_end: block.start,
        });

        let span_lines = line_of(line_starts, block.end.saturating_sub(1))
            .saturating_sub(line_of(line_starts, block.start))
            + 1;
        if expand_children && span_lines >= 6 {
            for child in &block.children {
                let cprelude = nginx_clean_prelude(&text[child.start..child.open_brace]);
                let mut parts = cprelude.splitn(2, char::is_whitespace);
                let head = parts.next().unwrap_or_default();
                let args = parts.next().unwrap_or_default().trim();
                let classified = if head.starts_with('@') && head.len() > 1 {
                    Some(("matcher", head.to_owned()))
                } else {
                    match head {
                        "handle" | "handle_path" => Some((
                            "handle",
                            if args.is_empty() {
                                "(default)".to_owned()
                            } else {
                                clip_label(args, 72)
                            },
                        )),
                        "handle_errors" => Some((
                            "handle",
                            if args.is_empty() {
                                "errors".to_owned()
                            } else {
                                clip_label(&format!("errors {args}"), 72)
                            },
                        )),
                        "route" => Some((
                            "route",
                            if args.is_empty() {
                                "(default)".to_owned()
                            } else {
                                clip_label(args, 72)
                            },
                        )),
                        "reverse_proxy" if !args.is_empty() => {
                            Some(("proxy", clip_label(args, 72)))
                        }
                        _ => None,
                    }
                };
                if let Some((ckind, cname)) = classified {
                    let cbytes = whole_line_or_exact(text, line_starts, child.start, child.end);
                    out.push(Section {
                        name: cname,
                        kind: ckind,
                        bytes: cbytes,
                        signature_start: child.start,
                        header_end: child.start,
                    });
                }
            }
        }
    }
    if out.len() < 2 {
        return Vec::new();
    }
    out
}

// ---------------------------------------------------------------------------
// HAProxy (haproxy.cfg, *.haproxy, *.cfg fallback)
// ---------------------------------------------------------------------------

fn parse_haproxy_header(trimmed: &str) -> Option<(&'static str, String, bool)> {
    let clean = strip_hash_comment(trimmed).trim();
    let mut parts = clean.splitn(2, char::is_whitespace);
    let kw = parts.next()?;
    let rest = parts.next().unwrap_or_default().trim();
    match kw {
        "global" if rest.is_empty() => Some(("section", "global".to_owned(), true)),
        "defaults" => {
            if rest.is_empty() {
                Some(("section", "defaults".to_owned(), true))
            } else {
                Some(("defaults", clip_label(rest, 72), true))
            }
        }
        "frontend" if !rest.is_empty() => Some(("frontend", clip_label(rest, 72), true)),
        "backend" if !rest.is_empty() => Some(("backend", clip_label(rest, 72), true)),
        "listen" if !rest.is_empty() => Some(("listen", clip_label(rest, 72), true)),
        "resolvers" | "peers" | "mailers" | "userlist" | "cache" | "ring" | "fcgi-app"
        | "program" | "http-errors" | "crt-store"
            if !rest.is_empty() =>
        {
            Some(("section", clip_label(&format!("{kw} {rest}"), 72), false))
        }
        "traces" if rest.is_empty() => Some(("section", "traces".to_owned(), false)),
        _ => None,
    }
}

fn haproxy_sections(text: &str, line_starts: &[usize], explicit: bool) -> Vec<Section> {
    if line_starts.len() < 2 {
        return Vec::new();
    }
    let mut headers: Vec<(usize, &'static str, String, bool)> = Vec::new();
    let mut saw_first_content = false;

    for idx in 0..line_starts.len() {
        let line = line_text(text, line_starts, idx);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let is_first = !saw_first_content;
        saw_first_content = true;

        if !explicit && trimmed.starts_with('[') {
            return Vec::new();
        }
        if !line.starts_with([' ', '\t']) {
            if let Some((kind, name, is_core)) = parse_haproxy_header(trimmed) {
                headers.push((idx, kind, name, is_core));
            } else if !explicit && is_first {
                return Vec::new();
            }
        } else if !explicit && is_first {
            return Vec::new();
        }
    }

    if headers.len() < 2 || !headers.iter().any(|h| h.3) {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(headers.len());
    for (pos, (first, kind, name, _)) in headers.iter().enumerate() {
        let end_line = headers.get(pos + 1).map_or(line_starts.len(), |h| h.0);
        let sig_line = match *kind {
            "frontend" | "listen" => (*first + 1..end_line).find(|&i| {
                let t = line_text(text, line_starts, i).trim();
                t.starts_with("bind ") || t.starts_with("bind\t")
            }),
            "backend" => (*first + 1..end_line)
                .find(|&i| {
                    let t = line_text(text, line_starts, i).trim();
                    t.starts_with("balance ") || t.starts_with("balance\t")
                })
                .or_else(|| {
                    (*first + 1..end_line).find(|&i| {
                        let t = line_text(text, line_starts, i).trim();
                        t.starts_with("mode ") || t.starts_with("mode\t")
                    })
                }),
            _ => None,
        };
        let (sig_start, header_end) = match sig_line {
            Some(l) => (offset(l), offset(l + 1)),
            None => (offset(*first), offset(*first)),
        };
        out.push(Section {
            name: name.clone(),
            kind,
            bytes: offset(*first)..offset(end_line),
            signature_start: sig_start,
            header_end,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Terraform / OpenTofu / Terragrunt HCL (*.tf, *.tofu, *.hcl, *.tfvars)
// ---------------------------------------------------------------------------

struct HclScan<'a> {
    src: &'a str,
    bytes: &'a [u8],
    /// Maps `{`/`[`/`(` -> closing delimiter byte index, `"` -> exclusive end
    /// after closing `"`, and `<<` -> exclusive end right after heredoc marker.
    pair_end: BTreeMap<usize, usize>,
    /// Maps comment start (`#`, `//`, `/*`) -> exclusive comment end.
    trivia_end: BTreeMap<usize, usize>,
}

fn is_hcl_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_hcl_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// Skip an HCL 2 heredoc (`<<MARKER` or `<<-MARKER`) starting at `start`.
/// Returns the byte offset immediately after the closing marker (before `\r`/`\n`),
/// or `None` if malformed or unterminated.
fn skip_hcl_heredoc(src: &str, start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    if !bytes.get(start..)?.starts_with(b"<<") {
        return None;
    }
    let (indented, m_start) = if bytes.get(start + 2) == Some(&b'-') {
        (true, start + 3)
    } else {
        (false, start + 2)
    };
    if m_start >= bytes.len() || !is_hcl_ident_start(bytes[m_start]) {
        return None;
    }
    let mut m_end = m_start + 1;
    while m_end < bytes.len() && is_hcl_ident_cont(bytes[m_end]) {
        m_end += 1;
    }
    let marker = &src[m_start..m_end];
    let mut after = m_end;
    while after < bytes.len() && matches!(bytes[after], b' ' | b'\t') {
        after += 1;
    }
    if bytes.get(after) == Some(&b'\r') {
        after += 1;
    }
    if bytes.get(after) != Some(&b'\n') {
        return None;
    }

    let mut pos = after + 1;
    while pos < bytes.len() {
        let line_end = src[pos..].find('\n').map_or(src.len(), |n| pos + n);
        let raw_line = src[pos..line_end]
            .strip_suffix('\r')
            .unwrap_or(&src[pos..line_end]);
        let candidate = if indented {
            raw_line.trim_start_matches([' ', '\t'])
        } else {
            raw_line
        };
        if candidate == marker {
            return Some(pos + raw_line.len());
        }
        pos = (line_end + 1).min(src.len());
    }
    None
}

impl<'a> HclScan<'a> {
    fn parse(src: &'a str) -> Option<Self> {
        let bytes = src.as_bytes();
        let mut pair_end = BTreeMap::new();
        let mut trivia_end = BTreeMap::new();
        let mut stack: Vec<ScanFrame> = Vec::new();
        let mut i = bom_len(src);

        while i < bytes.len() {
            if let Some(&ScanFrame::DoubleQuote(str_start)) = stack.last() {
                match bytes[i] {
                    b'\\' => {
                        i += 1;
                        if i >= bytes.len() {
                            return None;
                        }
                        i += src[i..].chars().next().map_or(1, char::len_utf8);
                    }
                    b'\n' => return None,
                    b'$' if bytes[i..].starts_with(b"$$") => i += 2,
                    b'%' if bytes[i..].starts_with(b"%%") => i += 2,
                    b'$' | b'%' if bytes.get(i + 1) == Some(&b'{') => {
                        stack.push(ScanFrame::Interp);
                        i += 2;
                    }
                    b'"' => {
                        stack.pop();
                        i += 1;
                        pair_end.insert(str_start, i);
                    }
                    _ => i += 1,
                }
                continue;
            }

            let b = bytes[i];
            if b == b'#' || bytes[i..].starts_with(b"//") {
                let start = i;
                i = line_end(bytes, i);
                trivia_end.insert(start, i);
                continue;
            }
            if bytes[i..].starts_with(b"/*") {
                let start = i;
                let end = src[i + 2..].find("*/")?;
                i += 2 + end + 2;
                trivia_end.insert(start, i);
                continue;
            }
            if b == b'"' {
                stack.push(ScanFrame::DoubleQuote(i));
                i += 1;
                continue;
            }
            if bytes[i..].starts_with(b"<<") {
                let end = skip_hcl_heredoc(src, i)?;
                pair_end.insert(i, end);
                i = end;
                continue;
            }
            scan_bracket(b, i, &mut stack, &mut pair_end)?;
            i += 1;
        }

        if !stack.is_empty() {
            return None;
        }
        Some(Self {
            src,
            bytes,
            pair_end,
            trivia_end,
        })
    }

    fn skip_trivia(&self, mut pos: usize, limit: usize) -> usize {
        while pos < limit {
            if self.bytes[pos].is_ascii_whitespace() {
                pos += 1;
            } else if let Some(&end) = self.trivia_end.get(&pos) {
                pos = end.min(limit);
            } else {
                break;
            }
        }
        pos
    }

    fn skip_inline_trivia(&self, mut pos: usize, limit: usize) -> usize {
        while pos < limit {
            if matches!(self.bytes[pos], b' ' | b'\t') {
                pos += 1;
            } else if self.bytes[pos..].starts_with(b"/*")
                && let Some(&end) = self.trivia_end.get(&pos)
                && !self.src[pos..end.min(limit)].contains('\n')
            {
                pos = end.min(limit);
            } else {
                break;
            }
        }
        pos
    }

    fn read_ident(&self, pos: usize, limit: usize) -> Option<(&'a str, usize)> {
        if pos >= limit || !is_hcl_ident_start(self.bytes[pos]) {
            return None;
        }
        let mut end = pos + 1;
        while end < limit && is_hcl_ident_cont(self.bytes[end]) {
            end += 1;
        }
        Some((&self.src[pos..end], end))
    }

    fn step_balanced(&self, pos: usize, limit: usize) -> usize {
        if pos >= limit {
            return limit;
        }
        if let Some(&end) = self.trivia_end.get(&pos) {
            return end.min(limit);
        }
        match self.bytes[pos] {
            b'{' | b'[' | b'(' => {
                if let Some(&close) = self.pair_end.get(&pos) {
                    return (close + 1).min(limit);
                }
            }
            b'"' => {
                if let Some(&end) = self.pair_end.get(&pos) {
                    return end.min(limit);
                }
            }
            b'<' if self.bytes[pos..].starts_with(b"<<") => {
                if let Some(&end) = self.pair_end.get(&pos) {
                    return end.min(limit);
                }
            }
            _ => {}
        }
        if is_hcl_ident_start(self.bytes[pos]) {
            let mut end = pos + 1;
            while end < limit && is_hcl_ident_cont(self.bytes[end]) {
                end += 1;
            }
            return end;
        }
        pos + self.src[pos..limit]
            .chars()
            .next()
            .map_or(1, char::len_utf8)
    }
}

struct HclBlock<'a> {
    kind: &'a str,
    labels: Vec<&'a str>,
    start: usize,
    open_brace: usize,
    end: usize,
}

struct HclAttr<'a> {
    name: &'a str,
    start: usize,
    val_start: usize,
    val_end: usize,
    end: usize,
}

enum HclItem<'a> {
    Block(HclBlock<'a>),
    Attr(HclAttr<'a>),
}

fn parse_hcl_body<'a>(scan: &HclScan<'a>, start: usize, limit: usize) -> Option<Vec<HclItem<'a>>> {
    let mut items = Vec::new();
    let mut pos = scan.skip_trivia(start, limit);
    while pos < limit {
        let item_start = pos;
        let (ident, after_ident) = scan.read_ident(pos, limit)?;
        let next = scan.skip_inline_trivia(after_ident, limit);

        if next < limit && scan.bytes[next] == b'=' && scan.bytes.get(next + 1) != Some(&b'=') {
            let val_start = scan.skip_inline_trivia(next + 1, limit);
            if val_start >= limit
                || matches!(scan.bytes[val_start], b'\n' | b'\r' | b'#')
                || scan.bytes[val_start..].starts_with(b"//")
            {
                return None;
            }
            let mut cur = val_start;
            let mut last_expr = None;
            let mut stmt_end = val_start;
            while cur < limit {
                let b = scan.bytes[cur];
                if b == b'\n' {
                    break;
                }
                if (b == b'#' || scan.bytes[cur..].starts_with(b"//"))
                    && let Some(&t_end) = scan.trivia_end.get(&cur)
                {
                    cur = t_end.min(limit);
                    stmt_end = cur;
                    break;
                }
                if let Some(&t_end) = scan.trivia_end.get(&cur) {
                    cur = t_end.min(limit);
                    continue;
                }
                if b.is_ascii_whitespace() {
                    cur += 1;
                    continue;
                }
                let stepped = scan.step_balanced(cur, limit);
                last_expr = Some(stepped);
                stmt_end = stepped;
                cur = stepped;
            }
            let val_end = last_expr?;
            let end = item_start
                + scan.src[item_start..stmt_end]
                    .trim_end_matches([' ', '\t', '\r'])
                    .len();
            items.push(HclItem::Attr(HclAttr {
                name: ident,
                start: item_start,
                val_start,
                val_end,
                end,
            }));
            pos = scan.skip_trivia(cur, limit);
            continue;
        }

        let mut labels = Vec::new();
        let mut cur = next;
        while cur < limit {
            let b = scan.bytes[cur];
            if b == b'{' {
                break;
            }
            if matches!(b, b'\n' | b'\r') {
                return None;
            }
            if b == b'"' {
                let str_end = *scan.pair_end.get(&cur)?;
                if str_end > limit || str_end < cur + 2 {
                    return None;
                }
                labels.push(&scan.src[cur + 1..str_end - 1]);
                cur = scan.skip_inline_trivia(str_end, limit);
            } else if let Some((label, after)) = scan.read_ident(cur, limit) {
                labels.push(label);
                cur = scan.skip_inline_trivia(after, limit);
            } else {
                return None;
            }
        }
        if cur >= limit || scan.bytes[cur] != b'{' {
            return None;
        }
        let close = *scan.pair_end.get(&cur)?;
        if close >= limit {
            return None;
        }
        items.push(HclItem::Block(HclBlock {
            kind: ident,
            labels,
            start: item_start,
            open_brace: cur,
            end: close + 1,
        }));
        pos = scan.skip_trivia(close + 1, limit);
    }
    Some(items)
}

fn hcl_find_attr<'a>(items: &'a [HclItem<'a>], key: &str) -> Option<&'a HclAttr<'a>> {
    items.iter().find_map(|item| match item {
        HclItem::Attr(attr) if attr.name == key => Some(attr),
        _ => None,
    })
}

fn hcl_single_line_attr_sig(
    text: &str,
    attr: &HclAttr<'_>,
    max_len: usize,
    bounds: &Range<usize>,
) -> Option<(usize, usize)> {
    if attr.start >= bounds.start
        && attr.val_end <= bounds.end
        && attr.val_end > attr.start
        && attr.val_end - attr.start <= max_len
        && !text[attr.start..attr.val_end].contains('\n')
    {
        Some((attr.start, attr.val_end))
    } else {
        None
    }
}

fn hcl_block_is_sensitive(text: &str, items: &[HclItem<'_>]) -> bool {
    hcl_find_attr(items, "sensitive").is_some_and(|a| {
        hcl_single_line_value(text, a)
            .map(|v| !unquote(v).eq_ignore_ascii_case("false"))
            .unwrap_or(true)
    })
}

fn hcl_sig_span_is_safe(
    text: &str,
    items: &[HclItem<'_>],
    bounds: &Range<usize>,
    sig: (usize, usize),
    blocked_attrs: &[&str],
) -> bool {
    let (sig_start, sig_end) = sig;
    if sig_start < bounds.start || sig_end > bounds.end || sig_start >= sig_end {
        return false;
    }
    // Reject if any blocked or sensitive attribute starts before `sig_end`, so
    // neither outline rendering nor `--match` on `bounds.start..sig_end` can leak it.
    for item in items {
        if let HclItem::Attr(attr) = item
            && attr.start < sig_end
        {
            if blocked_attrs.contains(&attr.name) {
                return false;
            }
            let attr_slice = text.get(attr.start..attr.val_end).unwrap_or_default();
            if hcl_assignment_is_sensitive(attr.name, attr_slice) {
                return false;
            }
        }
    }
    let prefix = text.get(bounds.start..sig_end).unwrap_or_default();
    !justless_core::redact::finds_secret(prefix)
        && !YAML_SECRET_TOKEN.is_match(prefix)
        && !yaml_has_credential_url(prefix)
}

fn hcl_first_attr_sig(
    text: &str,
    items: &[HclItem<'_>],
    keys: &[&str],
    max_len: usize,
    bounds: &Range<usize>,
    blocked_attrs: &[&str],
) -> Option<(usize, usize)> {
    keys.iter()
        .filter(|k| !blocked_attrs.contains(k))
        .find_map(|k| hcl_find_attr(items, k))
        .and_then(|a| hcl_single_line_attr_sig(text, a, max_len, bounds))
        .filter(|&sig| hcl_sig_span_is_safe(text, items, bounds, sig, blocked_attrs))
}

fn hcl_variable_sig(
    text: &str,
    labels: &[&str],
    items: &[HclItem<'_>],
    bounds: &Range<usize>,
) -> Option<(usize, usize)> {
    let hide_default = hcl_block_is_sensitive(text, items)
        || labels.iter().any(|l| yaml_key_names_credential(l))
        || hcl_find_attr(items, "default").is_some_and(|a| {
            let slice = text.get(a.start..a.val_end).unwrap_or_default();
            hcl_assignment_is_sensitive("default", slice)
        });
    if hide_default {
        return hcl_first_attr_sig(
            text,
            items,
            &["type", "description"],
            120,
            bounds,
            &["default"],
        );
    }
    for pair in items.windows(2) {
        if let [HclItem::Attr(a), HclItem::Attr(b)] = pair
            && matches!((a.name, b.name), ("type", "default") | ("default", "type"))
            && hcl_single_line_attr_sig(text, a, 100, bounds).is_some()
            && hcl_single_line_attr_sig(text, b, 100, bounds).is_some()
            && b.val_end - a.start <= 120
        {
            let span = &text[a.start..b.val_end];
            if !span.contains('#')
                && !span.contains("//")
                && !span.contains("/*")
                && hcl_sig_span_is_safe(text, items, bounds, (a.start, b.val_end), &[])
            {
                return Some((a.start, b.val_end));
            }
        }
    }
    hcl_first_attr_sig(
        text,
        items,
        &["type", "default", "description"],
        120,
        bounds,
        &[],
    )
}

fn hcl_output_sig(
    text: &str,
    labels: &[&str],
    items: &[HclItem<'_>],
    bounds: &Range<usize>,
) -> Option<(usize, usize)> {
    let hide_value = hcl_block_is_sensitive(text, items)
        || labels.iter().any(|l| yaml_key_names_credential(l))
        || hcl_find_attr(items, "value").is_some_and(|a| {
            let slice = text.get(a.start..a.val_end).unwrap_or_default();
            hcl_assignment_is_sensitive("value", slice)
        });
    if hide_value {
        hcl_first_attr_sig(
            text,
            items,
            &["description", "sensitive"],
            120,
            bounds,
            &["value"],
        )
    } else {
        hcl_first_attr_sig(
            text,
            items,
            &["value", "description", "sensitive"],
            120,
            bounds,
            &[],
        )
    }
}

fn hcl_simple_quoted_value<'a>(text: &'a str, attr: &HclAttr<'_>) -> Option<&'a str> {
    let raw = text[attr.val_start..attr.val_end].trim();
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    if !inner.is_empty()
        && !inner.contains("${")
        && !inner.contains('\n')
        && !inner.chars().any(char::is_whitespace)
    {
        Some(inner)
    } else {
        None
    }
}

fn hcl_single_line_value<'a>(text: &'a str, attr: &HclAttr<'_>) -> Option<&'a str> {
    let raw = text[attr.val_start..attr.val_end].trim();
    if !raw.is_empty() && !raw.contains('\n') {
        Some(raw)
    } else {
        None
    }
}

fn hcl_join_labels(prefix: &str, labels: &[&str]) -> String {
    let mut out = String::from(prefix);
    for label in labels {
        if !label.is_empty() {
            if !out.is_empty() {
                out.push('.');
            }
            out.push_str(label);
        }
    }
    if out.is_empty() {
        "block".to_owned()
    } else {
        out
    }
}

fn emit_hcl_attr(
    text: &str,
    line_starts: &[usize],
    attr: &HclAttr<'_>,
    name: String,
    kind: &'static str,
    hide_value: bool,
    out: &mut Vec<Section>,
) {
    let bytes = whole_line_or_exact(text, line_starts, attr.start, attr.end);
    let (sig_start, header_end) = if hide_value {
        (bytes.start, bytes.start)
    } else if attr.val_end > attr.val_start
        && attr.val_end - attr.val_start <= 120
        && !text[attr.val_start..attr.val_end].contains('\n')
        && attr.val_start >= bytes.start
        && attr.val_end <= bytes.end
        && !hcl_assignment_is_sensitive(attr.name, &text[attr.start..attr.val_end])
    {
        (attr.val_start, attr.val_end)
    } else {
        (bytes.start, bytes.start)
    };
    out.push(Section {
        name: clip_label(&name, 128),
        kind,
        bytes,
        signature_start: sig_start,
        header_end,
    });
}

fn emit_hcl_block(
    scan: &HclScan<'_>,
    line_starts: &[usize],
    block: &HclBlock<'_>,
    out: &mut Vec<Section>,
) {
    let text = scan.src;
    let bytes = whole_line_or_exact(text, line_starts, block.start, block.end);
    let inner = parse_hcl_body(scan, block.open_brace + 1, block.end - 1).unwrap_or_default();

    let (kind, name, sig): (&'static str, String, Option<(usize, usize)>) = match block.kind {
        "resource" => {
            let name = if block.labels.len() >= 2
                && !block.labels[0].is_empty()
                && !block.labels[1].is_empty()
            {
                format!("{}.{}", block.labels[0], block.labels[1])
            } else {
                hcl_join_labels("resource", &block.labels)
            };
            let sig = hcl_first_attr_sig(
                text,
                &inner,
                &["for_each", "count", "depends_on"],
                120,
                &bytes,
                &[],
            );
            ("resource", name, sig)
        }
        "data" => (
            "data",
            hcl_join_labels("data", &block.labels),
            hcl_first_attr_sig(
                text,
                &inner,
                &["for_each", "count", "depends_on"],
                120,
                &bytes,
                &[],
            ),
        ),
        "ephemeral" => (
            "ephemeral",
            hcl_join_labels("ephemeral", &block.labels),
            hcl_first_attr_sig(
                text,
                &inner,
                &["for_each", "count", "depends_on"],
                120,
                &bytes,
                &[],
            ),
        ),
        "module" => (
            "module",
            hcl_join_labels("module", &block.labels),
            hcl_first_attr_sig(
                text,
                &inner,
                &["source", "for_each", "count"],
                120,
                &bytes,
                &[],
            ),
        ),
        "variable" => (
            "variable",
            hcl_join_labels("var", &block.labels),
            hcl_variable_sig(text, &block.labels, &inner, &bytes),
        ),
        "output" => (
            "output",
            hcl_join_labels("output", &block.labels),
            hcl_output_sig(text, &block.labels, &inner, &bytes),
        ),
        "provider" => {
            let alias_attr = hcl_find_attr(&inner, "alias");
            let mut name = hcl_join_labels("provider", &block.labels);
            if let Some(alias) = alias_attr.and_then(|a| hcl_simple_quoted_value(text, a))
                && !yaml_value_is_sensitive(alias)
                && !justless_core::redact::finds_secret(alias)
            {
                name.push('.');
                name.push_str(alias);
            }
            let sig = hcl_first_attr_sig(
                text,
                &inner,
                &["alias", "version", "region"],
                120,
                &bytes,
                &[],
            );
            ("provider", name, sig)
        }
        "terraform" => {
            let sig = hcl_first_attr_sig(
                text,
                &inner,
                &["source", "required_version"],
                120,
                &bytes,
                &[],
            )
            .or_else(|| {
                inner.iter().find_map(|item| match item {
                    HclItem::Block(b)
                        if matches!(b.kind, "backend" | "cloud")
                            && b.start >= bytes.start
                            && b.open_brace <= bytes.end =>
                    {
                        let end = b.start
                            + text[b.start..b.open_brace]
                                .trim_end_matches([' ', '\t'])
                                .len();
                        (end > b.start
                            && !text[b.start..end].contains('\n')
                            && hcl_sig_span_is_safe(text, &inner, &bytes, (b.start, end), &[]))
                        .then_some((b.start, end))
                    }
                    _ => None,
                })
            });
            ("terraform", "terraform".to_owned(), sig)
        }
        "locals" => {
            let attrs: Vec<&HclAttr<'_>> = inner
                .iter()
                .filter_map(|item| match item {
                    HclItem::Attr(a) => Some(a),
                    _ => None,
                })
                .collect();
            // A lone local shows on the block's line unless it could be a credential.
            let sig = if attrs.len() == 1 {
                hcl_single_line_attr_sig(text, attrs[0], 120, &bytes)
                    .filter(|&span| hcl_sig_span_is_safe(text, &inner, &bytes, span, &[]))
            } else {
                None
            };
            let (sig_start, header_end) = sig.unwrap_or((bytes.start, bytes.start));
            out.push(Section {
                name: "locals".to_owned(),
                kind: "locals",
                bytes,
                signature_start: sig_start,
                header_end,
            });
            if attrs.len() >= 2 {
                for attr in attrs.into_iter().take(256) {
                    emit_hcl_attr(
                        text,
                        line_starts,
                        attr,
                        format!("local.{}", attr.name),
                        "local",
                        false,
                        out,
                    );
                }
            }
            return;
        }
        "moved" => {
            let from = hcl_find_attr(&inner, "from").and_then(|a| hcl_single_line_value(text, a));
            let to = hcl_find_attr(&inner, "to").and_then(|a| hcl_single_line_value(text, a));
            let name = match (from, to) {
                (Some(f), Some(t)) => format!("{f} -> {t}"),
                (None, Some(t)) => t.to_owned(),
                (Some(f), None) => f.to_owned(),
                (None, None) => "moved".to_owned(),
            };
            ("moved", name, None)
        }
        "import" => {
            let name = hcl_find_attr(&inner, "to")
                .and_then(|a| hcl_single_line_value(text, a))
                .unwrap_or("import")
                .to_owned();
            let sig = hcl_first_attr_sig(text, &inner, &["id"], 120, &bytes, &[]);
            ("import", name, sig)
        }
        "removed" => {
            let name = hcl_find_attr(&inner, "from")
                .and_then(|a| hcl_single_line_value(text, a))
                .unwrap_or("removed")
                .to_owned();
            ("removed", name, None)
        }
        "check" => ("check", hcl_join_labels("check", &block.labels), None),
        "include" => (
            "include",
            hcl_join_labels("include", &block.labels),
            hcl_first_attr_sig(text, &inner, &["path"], 120, &bytes, &[]),
        ),
        "dependency" => (
            "dependency",
            hcl_join_labels("dependency", &block.labels),
            hcl_first_attr_sig(text, &inner, &["config_path"], 120, &bytes, &[]),
        ),
        "dependencies" => (
            "dependencies",
            "dependencies".to_owned(),
            hcl_first_attr_sig(text, &inner, &["paths"], 120, &bytes, &[]),
        ),
        "generate" => (
            "generate",
            hcl_join_labels("generate", &block.labels),
            hcl_first_attr_sig(text, &inner, &["path"], 120, &bytes, &[]),
        ),
        "remote_state" => (
            "remote_state",
            "remote_state".to_owned(),
            hcl_first_attr_sig(text, &inner, &["backend"], 120, &bytes, &[]),
        ),
        other => ("block", hcl_join_labels(other, &block.labels), None),
    };

    let (sig_start, header_end) = sig.unwrap_or((bytes.start, bytes.start));
    out.push(Section {
        name: clip_label(&name, 128),
        kind,
        bytes,
        signature_start: sig_start,
        header_end,
    });
}

fn hcl_sections(text: &str, line_starts: &[usize], is_tfvars: bool) -> Vec<Section> {
    if line_starts.len() < 2 {
        return Vec::new();
    }
    let Some(scan) = HclScan::parse(text) else {
        return Vec::new();
    };
    let start = if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let Some(items) = parse_hcl_body(&scan, start, text.len()) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in &items {
        match item {
            HclItem::Block(block) => {
                if is_tfvars {
                    return Vec::new();
                }
                emit_hcl_block(&scan, line_starts, block, &mut out);
            }
            HclItem::Attr(attr) => {
                let kind = if is_tfvars { "var" } else { "attr" };
                emit_hcl_attr(
                    text,
                    line_starts,
                    attr,
                    attr.name.to_owned(),
                    kind,
                    is_tfvars,
                    &mut out,
                );
            }
        }
    }
    if out.len() < 2 {
        return Vec::new();
    }
    out
}

// ---------------------------------------------------------------------------
// Bazel / Buck2 Starlark (BUILD, BUILD.bazel, WORKSPACE, MODULE.bazel, BUCK, *.bzl)
// ---------------------------------------------------------------------------

fn is_starlark_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_starlark_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn starlark_after_newline(bytes: &[u8], i: usize) -> usize {
    let end = line_end(bytes, i);
    if end < bytes.len() { end + 1 } else { end }
}

/// If `bytes[pos..]` starts a Starlark string literal (`"..."`, `'...'`,
/// `"""..."""`, `'''...'''`, or `r`/`b`-prefixed), return `(quote_start, after_end)`.
fn starlark_string_span(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    let mut i = pos;
    let first = *bytes.get(i)?;
    let quote_start = if matches!(first, b'"' | b'\'') {
        i
    } else if matches!(first, b'r' | b'R' | b'b' | b'B') {
        if pos > 0 && is_starlark_ident_cont(bytes[pos - 1]) {
            return None;
        }
        i += 1;
        if let Some(&second) = bytes.get(i) {
            if matches!(second, b'"' | b'\'') {
                i
            } else if matches!(second, b'r' | b'R' | b'b' | b'B')
                && !first.eq_ignore_ascii_case(&second)
                && matches!(bytes.get(i + 1), Some(b'"' | b'\''))
            {
                i + 1
            } else {
                return None;
            }
        } else {
            return None;
        }
    } else {
        return None;
    };

    let q = bytes[quote_start];
    let triple = bytes.get(quote_start + 1) == Some(&q) && bytes.get(quote_start + 2) == Some(&q);
    if triple {
        let delim = [q, q, q];
        let mut j = quote_start + 3;
        while j < bytes.len() {
            if bytes[j] == b'\\' {
                if j + 1 >= bytes.len() {
                    return None;
                }
                j += 2;
                continue;
            }
            if bytes[j..].starts_with(&delim) {
                return Some((quote_start, j + 3));
            }
            j += 1;
        }
        None
    } else {
        let mut j = quote_start + 1;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' => {
                    if j + 1 >= bytes.len() {
                        return None;
                    }
                    if bytes[j + 1] == b'\r' && bytes.get(j + 2) == Some(&b'\n') {
                        j += 3;
                    } else {
                        j += 2;
                    }
                }
                b if b == q => return Some((quote_start, j + 1)),
                b'\n' | b'\r' => return None,
                _ => j += 1,
            }
        }
        None
    }
}

fn starlark_scan_balanced(bytes: &[u8], open_pos: usize) -> Option<usize> {
    let close = match *bytes.get(open_pos)? {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        _ => return None,
    };
    let mut stack = vec![close];
    let mut i = open_pos + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => i = line_end(bytes, i + 1),
            b'"' | b'\'' => {
                let (_, end) = starlark_string_span(bytes, i)?;
                i = end;
            }
            b'r' | b'R' | b'b' | b'B'
                if (i == 0 || !is_starlark_ident_cont(bytes[i - 1]))
                    && starlark_string_span(bytes, i).is_some() =>
            {
                let (_, end) = starlark_string_span(bytes, i)?;
                i = end;
            }
            b'(' => {
                stack.push(b')');
                i += 1;
            }
            b'[' => {
                stack.push(b']');
                i += 1;
            }
            b'{' => {
                stack.push(b'}');
                i += 1;
            }
            b')' | b']' | b'}' => {
                if stack.pop() != Some(bytes[i]) {
                    return None;
                }
                i += 1;
                if stack.is_empty() {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn starlark_skip_logical_line(bytes: &[u8], start: usize) -> Option<usize> {
    let mut stack: Vec<u8> = Vec::new();
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => {
                i = line_end(bytes, i + 1);
                if stack.is_empty() {
                    return Some(if i < bytes.len() { i + 1 } else { i });
                }
            }
            b'\n' if stack.is_empty() => return Some(i + 1),
            b'\\' if stack.is_empty() => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 2;
                } else if bytes.get(i + 1) == Some(&b'\r') && bytes.get(i + 2) == Some(&b'\n') {
                    i += 3;
                } else {
                    i += 1;
                }
            }
            b'"' | b'\'' => {
                let (_, end) = starlark_string_span(bytes, i)?;
                i = end;
            }
            b'r' | b'R' | b'b' | b'B'
                if (i == 0 || !is_starlark_ident_cont(bytes[i - 1]))
                    && starlark_string_span(bytes, i).is_some() =>
            {
                let (_, end) = starlark_string_span(bytes, i)?;
                i = end;
            }
            b'(' => {
                stack.push(b')');
                i += 1;
            }
            b'[' => {
                stack.push(b']');
                i += 1;
            }
            b'{' => {
                stack.push(b'}');
                i += 1;
            }
            b')' | b']' | b'}' => {
                if stack.pop() != Some(bytes[i]) {
                    return None;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    stack.is_empty().then_some(bytes.len())
}

fn starlark_extract_name_arg(text: &str, open_paren: usize, close_after: usize) -> Option<String> {
    let bytes = text.as_bytes();
    let limit = close_after.saturating_sub(1);
    let mut i = open_paren + 1;

    while i < limit {
        // Skip whitespace and `#` comments before an argument.
        loop {
            while i < limit && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < limit && bytes[i] == b'#' {
                i = line_end(bytes, i + 1).min(limit);
                continue;
            }
            break;
        }
        if i >= limit {
            break;
        }

        // Check for `name = "..."` keyword argument at depth 0 of this call.
        if bytes[i..limit].starts_with(b"name")
            && (i + 4 >= limit || !is_starlark_ident_cont(bytes[i + 4]))
        {
            let mut j = i + 4;
            while j < limit && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'=') && bytes.get(j + 1) != Some(&b'=') {
                j += 1;
                loop {
                    while j < limit && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < limit && bytes[j] == b'#' {
                        j = line_end(bytes, j + 1).min(limit);
                        continue;
                    }
                    break;
                }
                if let Some((q_start, s_end)) = starlark_string_span(bytes, j)
                    && s_end <= limit
                {
                    let q = bytes[q_start];
                    let triple =
                        bytes.get(q_start + 1) == Some(&q) && bytes.get(q_start + 2) == Some(&q);
                    if !triple {
                        let inner = &text[q_start + 1..s_end - 1];
                        if !inner.is_empty() && inner.len() <= 100 && !inner.contains(['\n', '\r'])
                        {
                            return Some(inner.to_owned());
                        }
                    }
                }
            }
        }

        // Skip to the next top-level comma inside this argument list.
        while i < limit {
            match bytes[i] {
                b',' => {
                    i += 1;
                    break;
                }
                b'#' => i = line_end(bytes, i + 1).min(limit),
                b'"' | b'\'' => {
                    let (_, end) = starlark_string_span(bytes, i)?;
                    i = end.min(limit);
                }
                b'r' | b'R' | b'b' | b'B'
                    if (i == 0 || !is_starlark_ident_cont(bytes[i - 1]))
                        && starlark_string_span(bytes, i).is_some() =>
                {
                    let (_, end) = starlark_string_span(bytes, i)?;
                    i = end.min(limit);
                }
                b'(' | b'[' | b'{' => {
                    i = starlark_scan_balanced(bytes, i)?.min(limit);
                }
                _ => i += 1,
            }
        }
    }
    None
}

fn starlark_line_tail_is_trivia(bytes: &[u8], mut i: usize) -> bool {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r') {
        i += 1;
    }
    i >= bytes.len() || matches!(bytes[i], b'\n' | b'#')
}

fn starlark_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    let bytes = text.as_bytes();
    let mut i = bom_len(text);
    let mut out = Vec::new();

    while i < bytes.len() {
        let line_start = i;
        let mut p = i;
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        if p >= bytes.len() {
            break;
        }
        if matches!(bytes[p], b'\n' | b'\r' | b'#') {
            i = starlark_after_newline(bytes, p);
            continue;
        }
        if p > line_start {
            let Some(next) = starlark_skip_logical_line(bytes, line_start) else {
                return Vec::new();
            };
            i = next;
            continue;
        }

        // Top-level `def <name>(...):`
        if bytes[i..].starts_with(b"def")
            && bytes.get(i + 3).is_some_and(|b| matches!(b, b' ' | b'\t'))
        {
            let mut j = i + 3;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if !bytes.get(j).copied().is_some_and(is_starlark_ident_start) {
                return Vec::new();
            }
            let name_start = j;
            j += 1;
            while j < bytes.len() && is_starlark_ident_cont(bytes[j]) {
                j += 1;
            }
            let fn_name = text[name_start..j].to_owned();
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if bytes.get(j) != Some(&b'(') {
                return Vec::new();
            }
            let Some(close_paren_after) = starlark_scan_balanced(bytes, j) else {
                return Vec::new();
            };
            let mut colon = close_paren_after;
            while colon < bytes.len() && matches!(bytes[colon], b' ' | b'\t') {
                colon += 1;
            }
            if bytes.get(colon) != Some(&b':') {
                return Vec::new();
            }
            let after_colon = colon + 1;
            let (def_end, next_i) = if !starlark_line_tail_is_trivia(bytes, after_colon) {
                // Single-line `def f(x): return x`
                let Some(end_after) = starlark_skip_logical_line(bytes, after_colon) else {
                    return Vec::new();
                };
                (end_after, end_after)
            } else {
                let header_next = starlark_after_newline(bytes, after_colon);
                let mut scan = header_next;
                let mut last_body_end = header_next;
                let mut has_body = false;
                while scan < bytes.len() {
                    let mut bp = scan;
                    while bp < bytes.len() && matches!(bytes[bp], b' ' | b'\t') {
                        bp += 1;
                    }
                    if bp >= bytes.len() {
                        break;
                    }
                    if matches!(bytes[bp], b'\n' | b'\r') {
                        scan = starlark_after_newline(bytes, bp);
                        continue;
                    }
                    if bp == scan {
                        if bytes[bp] == b'#' {
                            scan = starlark_after_newline(bytes, bp);
                            continue;
                        }
                        break;
                    }
                    let Some(next) = starlark_skip_logical_line(bytes, scan) else {
                        return Vec::new();
                    };
                    has_body = true;
                    last_body_end = next;
                    scan = next;
                }
                if !has_body {
                    return Vec::new();
                }
                (last_body_end, scan)
            };

            out.push(Section {
                name: fn_name,
                kind: "function",
                bytes: line_start..def_end,
                signature_start: line_start,
                header_end: close_paren_after.min(def_end),
            });
            i = next_i;
            continue;
        }

        // Top-level identifier: direct call `callee(...)` or rule assignment `x = rule(...)`
        if is_starlark_ident_start(bytes[i]) {
            let ident_start = i;
            let mut j = i + 1;
            while j < bytes.len() && is_starlark_ident_cont(bytes[j]) {
                j += 1;
            }
            let first_ident_end = j;
            while bytes.get(j) == Some(&b'.')
                && bytes
                    .get(j + 1)
                    .copied()
                    .is_some_and(is_starlark_ident_start)
            {
                j += 2;
                while j < bytes.len() && is_starlark_ident_cont(bytes[j]) {
                    j += 1;
                }
            }
            let callee_end = j;
            let mut k = callee_end;
            while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                k += 1;
            }

            if bytes.get(k) == Some(&b'(') {
                let Some(close_after) = starlark_scan_balanced(bytes, k) else {
                    return Vec::new();
                };
                if starlark_line_tail_is_trivia(bytes, close_after) {
                    let callee = &text[ident_start..callee_end];
                    let first_line = line_of(line_starts, ident_start);
                    let last_line = line_of(line_starts, close_after.saturating_sub(1));
                    let span = whole_line_or_exact(text, line_starts, ident_start, close_after);
                    if callee == "load" {
                        out.push(Section {
                            name: "import".to_owned(),
                            kind: "import",
                            bytes: span,
                            signature_start: ident_start,
                            header_end: close_after,
                        });
                    } else {
                        let target_name = starlark_extract_name_arg(text, k, close_after);
                        let base = callee.rsplit('.').next().unwrap_or(callee);
                        let is_dep = matches!(
                            base,
                            "bazel_dep"
                                | "http_archive"
                                | "http_file"
                                | "http_jar"
                                | "git_repository"
                                | "local_repository"
                                | "new_local_repository"
                                | "archive_override"
                                | "git_override"
                                | "local_path_override"
                                | "single_version_override"
                                | "multiple_version_override"
                                | "use_extension"
                                | "use_repo"
                                | "maven_install"
                        );
                        let (kind, name) = match &target_name {
                            Some(tname) => (if is_dep { "dep" } else { "target" }, tname.clone()),
                            None => (if is_dep { "dep" } else { "rule" }, callee.to_owned()),
                        };
                        let header_end = if first_line == last_line {
                            close_after
                        } else if target_name.is_some() {
                            callee_end
                        } else {
                            ident_start
                        };
                        out.push(Section {
                            name,
                            kind,
                            bytes: span,
                            signature_start: ident_start,
                            header_end,
                        });
                    }
                    i = starlark_after_newline(bytes, close_after);
                    continue;
                }
            } else if callee_end == first_ident_end
                && bytes.get(k) == Some(&b'=')
                && bytes.get(k + 1) != Some(&b'=')
            {
                let mut rhs = k + 1;
                while rhs < bytes.len() && matches!(bytes[rhs], b' ' | b'\t') {
                    rhs += 1;
                }
                if bytes.get(rhs).copied().is_some_and(is_starlark_ident_start) {
                    let rhs_start = rhs;
                    rhs += 1;
                    while rhs < bytes.len() && is_starlark_ident_cont(bytes[rhs]) {
                        rhs += 1;
                    }
                    let rhs_end = rhs;
                    let rhs_callee = &text[rhs_start..rhs_end];
                    while rhs < bytes.len() && matches!(bytes[rhs], b' ' | b'\t') {
                        rhs += 1;
                    }
                    if matches!(
                        rhs_callee,
                        "rule"
                            | "aspect"
                            | "repository_rule"
                            | "provider"
                            | "module_extension"
                            | "tag_class"
                            | "use_extension"
                    ) && bytes.get(rhs) == Some(&b'(')
                    {
                        let Some(close_after) = starlark_scan_balanced(bytes, rhs) else {
                            return Vec::new();
                        };
                        if starlark_line_tail_is_trivia(bytes, close_after) {
                            let first_line = line_of(line_starts, ident_start);
                            let last_line = line_of(line_starts, close_after.saturating_sub(1));
                            let span =
                                whole_line_or_exact(text, line_starts, ident_start, close_after);
                            out.push(Section {
                                name: text[ident_start..first_ident_end].to_owned(),
                                kind: if rhs_callee == "use_extension" {
                                    "dep"
                                } else {
                                    "rule"
                                },
                                bytes: span,
                                signature_start: ident_start,
                                header_end: if first_line == last_line {
                                    close_after
                                } else {
                                    rhs_end
                                },
                            });
                            i = starlark_after_newline(bytes, close_after);
                            continue;
                        }
                    }
                }
            }
        }

        let Some(next) = starlark_skip_logical_line(bytes, line_start) else {
            return Vec::new();
        };
        i = next;
    }

    if out.len() < 2 {
        return Vec::new();
    }
    out
}

// ---------------------------------------------------------------------------
// CMake (CMakeLists.txt, *.cmake)
// ---------------------------------------------------------------------------

fn cmake_bracket_open(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    if bytes.get(pos) != Some(&b'[') {
        return None;
    }
    let mut eq = 0usize;
    while bytes.get(pos + 1 + eq) == Some(&b'=') {
        eq += 1;
    }
    (bytes.get(pos + 1 + eq) == Some(&b'[')).then_some((eq, pos + 2 + eq))
}

fn cmake_skip_bracket(bytes: &[u8], pos: usize) -> Option<usize> {
    let (eq, mut i) = cmake_bracket_open(bytes, pos)?;
    while i < bytes.len() {
        if bytes[i] == b']' {
            let mut matched = 0usize;
            while matched < eq && bytes.get(i + 1 + matched) == Some(&b'=') {
                matched += 1;
            }
            if matched == eq && bytes.get(i + 1 + eq) == Some(&b']') {
                return Some(i + 2 + eq);
            }
        }
        i += 1;
    }
    None
}

fn cmake_skip_ws_and_comments(bytes: &[u8], mut i: usize) -> Option<usize> {
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) == Some(&b'#') {
            if cmake_bracket_open(bytes, i + 1).is_some() {
                i = cmake_skip_bracket(bytes, i + 1)?;
            } else {
                i = line_end(bytes, i + 1);
            }
            continue;
        }
        return Some(i);
    }
}

fn cmake_scan_args(text: &str, bytes: &[u8], open_paren: usize) -> Option<(usize, Vec<String>)> {
    let mut i = open_paren + 1;
    let mut depth = 1usize;
    let mut args = Vec::new();

    while i < bytes.len() {
        i = cmake_skip_ws_and_comments(bytes, i)?;
        if i >= bytes.len() {
            return None;
        }
        match bytes[i] {
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some((i, args));
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b'"' => {
                let start = i + 1;
                i += 1;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 1;
                        if i >= bytes.len() {
                            return None;
                        }
                        i += 1;
                    } else if bytes[i] == b'"' {
                        if depth == 1 && args.len() < 4 {
                            args.push(text[start..i].replace("\\\"", "\"").replace("\\\\", "\\"));
                        }
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    return None;
                }
            }
            b'[' if cmake_bracket_open(bytes, i).is_some() => {
                let (_, content_start) = cmake_bracket_open(bytes, i)?;
                let delim_len = content_start - i;
                let after = cmake_skip_bracket(bytes, i)?;
                if depth == 1 && args.len() < 4 {
                    args.push(text[content_start..after - delim_len].to_owned());
                }
                i = after;
            }
            _ => {
                let arg_start = i;
                while i < bytes.len() {
                    match bytes[i] {
                        b if b.is_ascii_whitespace() || matches!(b, b'(' | b')' | b'#') => break,
                        b'\\' => {
                            i += 1;
                            if i >= bytes.len() {
                                return None;
                            }
                            i += 1;
                        }
                        b'"' => {
                            i += 1;
                            let mut closed = false;
                            while i < bytes.len() {
                                if bytes[i] == b'\\' {
                                    i += 1;
                                    if i >= bytes.len() {
                                        return None;
                                    }
                                    i += 1;
                                } else if bytes[i] == b'"' {
                                    i += 1;
                                    closed = true;
                                    break;
                                } else {
                                    i += 1;
                                }
                            }
                            if !closed {
                                return None;
                            }
                        }
                        _ => i += 1,
                    }
                }
                if depth == 1 && args.len() < 4 {
                    args.push(text[arg_start..i].to_owned());
                }
            }
        }
    }
    None
}

fn clean_cmake_name(arg: Option<&String>) -> Option<String> {
    let raw = arg?.trim();
    if raw.is_empty() || raw.contains(['\n', '\r']) {
        return None;
    }
    Some(clip_label(raw, 80))
}

struct CmakeBlock {
    is_macro: bool,
    name: String,
    start: usize,
    header_end: usize,
}

fn cmake_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    let bytes = text.as_bytes();
    let mut i = bom_len(text);
    let mut fn_stack: Vec<CmakeBlock> = Vec::new();
    let mut out = Vec::new();

    loop {
        let Some(next) = cmake_skip_ws_and_comments(bytes, i) else {
            return Vec::new();
        };
        i = next;
        if i >= bytes.len() {
            break;
        }
        if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            return Vec::new();
        }
        let cmd_start = i;
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let cmd_name_end = i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if bytes.get(i) != Some(&b'(') {
            return Vec::new();
        }
        let Some((cmd_end, args)) = cmake_scan_args(text, bytes, i) else {
            return Vec::new();
        };
        i = cmd_end;

        let lower_cmd = text[cmd_start..cmd_name_end].to_ascii_lowercase();
        match lower_cmd.as_str() {
            "function" | "macro" => {
                let is_macro = lower_cmd == "macro";
                let name = clean_cmake_name(args.first()).unwrap_or(lower_cmd);
                fn_stack.push(CmakeBlock {
                    is_macro,
                    name,
                    start: cmd_start,
                    header_end: cmd_end,
                });
            }
            "endfunction" | "endmacro" => {
                let is_macro = lower_cmd == "endmacro";
                let Some(top) = fn_stack.pop() else {
                    return Vec::new();
                };
                if top.is_macro != is_macro {
                    return Vec::new();
                }
                if fn_stack.is_empty() {
                    let span = whole_line_or_exact(text, line_starts, top.start, cmd_end);
                    out.push(Section {
                        name: top.name,
                        kind: if is_macro { "macro" } else { "function" },
                        bytes: span.clone(),
                        signature_start: top.start,
                        header_end: top.header_end.min(span.end),
                    });
                }
            }
            _ if fn_stack.is_empty() => {
                let first_line = line_of(line_starts, cmd_start);
                let last_line = line_of(line_starts, cmd_end.saturating_sub(1));
                let short_sig = if first_line == last_line || cmd_end - cmd_start <= 120 {
                    cmd_end
                } else {
                    cmd_name_end
                };
                let target_sig = if first_line == last_line {
                    cmd_end
                } else {
                    cmd_name_end
                };
                let emitted = match lower_cmd.as_str() {
                    "cmake_minimum_required" => {
                        Some(("config", "cmake_minimum_required".to_owned(), short_sig))
                    }
                    "project" => Some((
                        "project",
                        clean_cmake_name(args.first()).unwrap_or_else(|| "project".to_owned()),
                        short_sig,
                    )),
                    "option" => Some((
                        "option",
                        clean_cmake_name(args.first()).unwrap_or_else(|| "option".to_owned()),
                        short_sig,
                    )),
                    "find_package" => Some((
                        "import",
                        clean_cmake_name(args.first()).unwrap_or_else(|| "find_package".to_owned()),
                        short_sig,
                    )),
                    "include" => Some((
                        "import",
                        clean_cmake_name(args.first()).unwrap_or_else(|| "include".to_owned()),
                        short_sig,
                    )),
                    "add_subdirectory" => Some((
                        "module",
                        clean_cmake_name(args.first())
                            .unwrap_or_else(|| "add_subdirectory".to_owned()),
                        short_sig,
                    )),
                    "add_library" => Some((
                        "target",
                        clean_cmake_name(args.first()).unwrap_or_else(|| "add_library".to_owned()),
                        target_sig,
                    )),
                    "add_executable" => Some((
                        "target",
                        clean_cmake_name(args.first())
                            .unwrap_or_else(|| "add_executable".to_owned()),
                        target_sig,
                    )),
                    "add_custom_target" => Some((
                        "target",
                        clean_cmake_name(args.first())
                            .unwrap_or_else(|| "add_custom_target".to_owned()),
                        target_sig,
                    )),
                    "add_test" => {
                        let name =
                            if args.first().is_some_and(|a| a.eq_ignore_ascii_case("NAME")) {
                                clean_cmake_name(args.get(1))
                            } else {
                                clean_cmake_name(args.first())
                            }
                            .unwrap_or_else(|| "add_test".to_owned());
                        Some(("test", name, target_sig))
                    }
                    _ => None,
                };
                if let Some((kind, name, header_end)) = emitted {
                    let span = whole_line_or_exact(text, line_starts, cmd_start, cmd_end);
                    out.push(Section {
                        name,
                        kind,
                        bytes: span.clone(),
                        signature_start: cmd_start,
                        header_end: header_end.min(span.end),
                    });
                }
            }
            _ => {}
        }
    }

    if !fn_stack.is_empty() || out.len() < 2 {
        return Vec::new();
    }
    out
}

// ---------------------------------------------------------------------------
// Secret-safe .env / .env.* / *.env
// ---------------------------------------------------------------------------

fn is_env_border_comment(trimmed: &str) -> bool {
    trimmed.starts_with('#')
        && trimmed
            .bytes()
            .all(|b| matches!(b, b'#' | b'=' | b'-' | b'*' | b'_' | b'~' | b' ' | b'\t'))
}

fn parse_env_section_header(trimmed: &str, framed: bool) -> Option<String> {
    let raw = trimmed.strip_prefix('#')?;
    let has_heading_marker = raw.starts_with('#')
        || raw.trim_start().starts_with("---")
        || raw.trim_start().starts_with("===")
        || raw.trim_start().starts_with("***");
    let body = raw.trim();
    if body.is_empty()
        || body.contains('=')
        || body.contains("://")
        || body.contains(['"', '\'', '`', ';', '{', '}'])
    {
        return None;
    }
    let lower_body = body.to_ascii_lowercase();
    if lower_body.starts_with("export ") || lower_body.starts_with("export\t") {
        return None;
    }
    if YAML_SECRET_TOKEN.is_match(trimmed)
        || justless_core::redact::finds_secret(trimmed)
        || line_may_show_credential(body)
    {
        return None;
    }
    let title = body
        .trim_matches(|c: char| matches!(c, '#' | '=' | '-' | '*' | '_' | '~' | ' ' | '\t'))
        .trim();
    if title.is_empty() || title.len() > 64 {
        return None;
    }
    if !framed
        && !has_heading_marker
        && (title.ends_with('.') || title.split_whitespace().count() > 6)
    {
        return None;
    }
    Some(title.to_owned())
}

fn env_is_valid_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 80
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && !YAML_SECRET_TOKEN.is_match(key)
}

/// Scan a quoted `.env` value starting at `quote_offset` (within `text`) through
/// its closing quote, returning the 0-based line index of the closing quote.
fn env_quoted_value_end_line(
    text: &str,
    line_starts: &[usize],
    quote_offset: usize,
) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = *bytes.get(quote_offset)?;
    let allow_escape = quote != b'\'';
    let mut i = quote_offset + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if allow_escape && b == b'\\' {
            i += 1;
            if i >= bytes.len() {
                return None;
            }
            i += 1;
            continue;
        }
        if b == quote {
            return Some(line_of(line_starts, i));
        }
        i += 1;
    }
    None
}

/// Secret-safe structural outline for `.env` / `.env.*` / `*.env`.
///
/// SECURITY CONTRACT: NEVER emits ANY variable value in any section name or
/// signature. Every emitted `Section` sets `signature_start == header_end == bytes.start`
/// so neither `--outline` nor `--match` can ever surface or probe secret values.
fn env_sections(text: &str, line_starts: &[usize]) -> Vec<Section> {
    let mut headers: Vec<(usize, String)> = Vec::new();
    let mut vars: Vec<(usize, usize, String)> = Vec::new();
    let mut after_blank_or_start = true;
    let mut pending_banner_start: Option<usize> = None;
    let mut header_in_comment_block = false;
    let mut idx = 0usize;

    while idx < line_starts.len() {
        let line_start_byte = line_offset(line_starts, text.len(), idx);
        let raw_full = line_text(text, line_starts, idx);
        let bom_skip = if idx == 0 && raw_full.starts_with('\u{feff}') {
            '\u{feff}'.len_utf8()
        } else {
            0
        };
        let raw = &raw_full[bom_skip..];
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            after_blank_or_start = true;
            pending_banner_start = None;
            header_in_comment_block = false;
            idx += 1;
            continue;
        }

        if trimmed.starts_with('#') {
            if is_env_border_comment(trimmed) {
                if after_blank_or_start {
                    pending_banner_start.get_or_insert(idx);
                }
            } else if !raw.starts_with([' ', '\t'])
                && !header_in_comment_block
                && (after_blank_or_start || pending_banner_start.is_some())
                && let Some(title) =
                    parse_env_section_header(trimmed, pending_banner_start.is_some())
            {
                let start_line = pending_banner_start.take().unwrap_or(idx);
                headers.push((start_line, title));
                header_in_comment_block = true;
            }
            after_blank_or_start = false;
            idx += 1;
            continue;
        }

        after_blank_or_start = false;
        pending_banner_start = None;
        header_in_comment_block = false;

        let lead_ws = raw.len() - raw.trim_start_matches([' ', '\t']).len();
        let after_lead = &raw[lead_ws..];
        let (export_skip, assign) = if let Some(rest) = after_lead
            .strip_prefix("export")
            .filter(|r| r.starts_with([' ', '\t']))
        {
            let trimmed_rest = rest.trim_start_matches([' ', '\t']);
            (after_lead.len() - trimmed_rest.len(), trimmed_rest)
        } else {
            (0, after_lead)
        };
        let Some(eq_rel) = assign.find('=') else {
            return Vec::new();
        };
        let key = assign[..eq_rel].trim_end_matches([' ', '\t']);
        if !env_is_valid_key(key) {
            return Vec::new();
        }
        let rhs = &assign[eq_rel + 1..];
        let rhs_ws = rhs.len() - rhs.trim_start_matches([' ', '\t']).len();
        let rhs_trimmed = &rhs[rhs_ws..];
        let end_line = if rhs_trimmed.starts_with(['"', '\'', '`']) {
            let quote_offset =
                line_start_byte + bom_skip + lead_ws + export_skip + eq_rel + 1 + rhs_ws;
            let Some(end_l) = env_quoted_value_end_line(text, line_starts, quote_offset) else {
                return Vec::new();
            };
            end_l
        } else {
            idx
        };

        vars.push((idx, end_line, key.to_owned()));
        idx = end_line + 1;
    }

    if vars.len() < 2 {
        return Vec::new();
    }

    let offset = |line: usize| line_offset(line_starts, text.len(), line);
    let mut out = Vec::with_capacity(headers.len() + vars.len());

    // Only keep `# Section` headers that precede at least one variable before the next header.
    for (h_pos, (h_start, title)) in headers.iter().enumerate() {
        let next_h = headers
            .get(h_pos + 1)
            .map_or(line_starts.len(), |next| next.0);
        if let Some((_, last_var_end, _)) = vars
            .iter()
            .rfind(|&&(v_first, _, _)| v_first >= *h_start && v_first < next_h)
        {
            let start = offset(*h_start);
            let end = offset(*last_var_end + 1);
            out.push(Section {
                name: title.clone(),
                kind: "section",
                bytes: start..end,
                signature_start: start,
                header_end: start,
            });
        }
    }

    for (first, last, key) in vars {
        let start = offset(first);
        let end = offset(last + 1);
        out.push(Section {
            name: key,
            kind: "var",
            bytes: start..end,
            signature_start: start,
            header_end: start,
        });
    }

    out.sort_by_key(|s| (s.bytes.start, std::cmp::Reverse(s.bytes.end)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_starts(text: &str) -> Vec<usize> {
        let mut lines = vec![0];
        lines.extend(
            text.match_indices('\n')
                .map(|(i, _)| i + 1)
                .filter(|i| *i < text.len()),
        );
        lines
    }

    #[test]
    fn toml_sections_outline_tables_arrays_and_skip_multiline_strings() {
        let text = concat!(
            "# comment\n",
            "edition = \"2024\"\n\n",
            "[package]\n",
            "name = \"demo\"\n",
            "description = \"\"\"\n",
            "[not_a_table]\n",
            "\"\"\"\n\n",
            "[dependencies]\n",
            "serde = \"1\"\n\n",
            "[[bin]]\n",
            "name = \"app\"\n",
            "path = \"src/main.rs\"\n",
        );
        let found = sections("Cargo.toml", text, &line_starts(text));
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names,
            [
                ("section", "(root)"),
                ("table", "package"),
                ("table", "dependencies"),
                ("table", "bin:app"),
            ]
        );
        assert!(text[found[1].bytes.clone()].starts_with("[package]\n"));
        assert!(text[found[1].bytes.clone()].contains("[not_a_table]"));
        assert_eq!(
            &text[found[3].bytes.clone()],
            "[[bin]]\nname = \"app\"\npath = \"src/main.rs\"\n"
        );

        // Flat TOML with no tables stays empty so normal text/pages apply.
        let flat = "a = 1\nb = 2\n";
        assert!(sections("notes.toml", flat, &line_starts(flat)).is_empty());
        // Invalid TOML fails closed.
        let broken = "[package\nname = \"x\"\n[deps]\n";
        assert!(sections("Cargo.toml", broken, &line_starts(broken)).is_empty());
    }

    #[test]
    fn yaml_sections_expand_nested_blocks_handle_block_scalars_and_multi_doc() {
        let ci = concat!(
            "name: CI\n",
            "on:\n",
            "  push:\n",
            "    branches: [main]\n",
            "jobs:\n",
            "  lint:\n",
            "    runs-on: ubuntu-latest\n",
            "    steps:\n",
            "      - run: |\n",
            "          echo \"fake_key: not a section\"\n",
            "          ---\n",
            "          cargo clippy\n",
            "  test:\n",
            "    runs-on: ubuntu-latest\n",
            "    steps:\n",
            "      - run: cargo test\n",
        );
        let found = sections(".github/workflows/ci.yml", ci, &line_starts(ci));
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names,
            [
                ("key", "name"),
                ("key", "on"),
                ("key", "jobs"),
                ("section", "jobs.lint"),
                ("section", "jobs.test"),
            ]
        );
        assert!(ci[found[3].bytes.clone()].contains("cargo clippy"));
        assert!(!ci[found[3].bytes.clone()].contains("cargo test"));
        assert!(ci[found[4].bytes.clone()].starts_with("  test:\n"));

        // Multi-document Kubernetes manifest labels each resource by kind/name.
        let k8s = concat!(
            "---\n",
            "apiVersion: apps/v1\n",
            "kind: Deployment\n",
            "metadata:\n",
            "  name: web\n",
            "spec:\n",
            "  replicas: 3\n",
            "---\n",
            "apiVersion: v1\n",
            "kind: Service\n",
            "metadata:\n",
            "  name: web-svc\n",
        );
        let docs = sections("k8s.yaml", k8s, &line_starts(k8s));
        let doc_names: Vec<_> = docs.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            doc_names,
            [
                ("document", "Deployment/web"),
                ("document", "Service/web-svc")
            ]
        );
    }

    #[test]
    fn json_and_jsonc_sections_outline_keys_and_expand_nested_objects_only_when_multiline() {
        let pkg = r#"{
  // JSONC comment supported for tsconfig/settings
  "name": "demo",
  "dependencies": {
    "a": "1.0.0",
    "b": "2.0.0",
    "c": "3.0.0",
  },
  "targets": {
    "build": {
      "executor": "vite:build",
      "options": {}
    },
    "test": {
      "executor": "vitest:run",
      "options": {}
    }
  }
}
"#;
        let found = sections("project.json", pkg, &line_starts(pkg));
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        // Flat 1-line `dependencies` stays one row; multi-line `targets` expands.
        assert_eq!(
            names,
            [
                ("key", "name"),
                ("key", "dependencies"),
                ("key", "targets"),
                ("section", "targets.build"),
                ("section", "targets.test"),
            ]
        );
        assert!(pkg[found[3].bytes.clone()].contains("vite:build"));
        assert!(pkg[found[4].bytes.clone()].contains("vitest:run"));

        // Minified 1-line JSON (small) and broken JSON stay empty.
        let minified = "{\"a\":1,\"b\":2}\n";
        assert!(sections("min.json", minified, &line_starts(minified)).is_empty());
        let broken = "{\n  \"a\": 1,\n  \"b\": [\n";
        assert!(sections("bad.json", broken, &line_starts(broken)).is_empty());
    }

    #[test]
    fn json_root_arrays_and_large_minified_json_outline_with_exact_spans() {
        let arr = r#"[
  {
    "type": "widget",
    "id": "alpha",
    "value": 1
  },
  {
    "name": "beta",
    "value": 2
  },
  {
    "key": "gamma",
    "value": 3
  },
  {
    "value": 4
  }
]
"#;
        let found = sections("items.json", arr, &line_starts(arr));
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names,
            [
                ("item", "alpha"),
                ("item", "beta"),
                ("item", "gamma"),
                ("item", "[3]"),
            ]
        );
        assert!(arr[found[0].bytes.clone()].contains("\"id\": \"alpha\""));
        assert!(arr[found[3].bytes.clone()].contains("\"value\": 4"));

        // Duplicate labels disambiguate cleanly with `[i] label`.
        let dup = "[\n  {\"type\": \"row\", \"v\": 1},\n  {\"type\": \"row\", \"v\": 2}\n]\n";
        let dup_found = sections("dup.json", dup, &line_starts(dup));
        assert_eq!(
            dup_found
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["[0] row", "[1] row"]
        );

        // Large single-line minified JSON object uses exact `key_start..val_end` spans.
        let big_val = "x".repeat(1200);
        let min_obj =
            format!("{{\"alpha\":{{\"data\":\"{big_val}\"}},\"beta\":{{\"data\":\"{big_val}\"}}}}");
        assert!(min_obj.len() > MINIFIED_THRESHOLD);
        let min_found = sections("bundle.json", &min_obj, &line_starts(&min_obj));
        assert_eq!(
            min_found
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [("key", "alpha"), ("key", "beta")]
        );
        assert_eq!(
            &min_obj[min_found[0].bytes.clone()],
            format!("\"alpha\":{{\"data\":\"{big_val}\"}}")
        );
        assert_eq!(
            &min_obj[min_found[1].bytes.clone()],
            format!("\"beta\":{{\"data\":\"{big_val}\"}}")
        );

        // Large single-line minified JSON root array uses exact element spans.
        let min_arr = format!(
            "[{{\"id\":\"first\",\"payload\":\"{big_val}\"}},{{\"id\":\"second\",\"payload\":\"{big_val}\"}}]"
        );
        let min_arr_found = sections("records.json", &min_arr, &line_starts(&min_arr));
        assert_eq!(
            min_arr_found
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [("item", "first"), ("item", "second")]
        );
        assert_eq!(
            &min_arr[min_arr_found[0].bytes.clone()],
            format!("{{\"id\":\"first\",\"payload\":\"{big_val}\"}}")
        );
        assert_eq!(
            &min_arr[min_arr_found[1].bytes.clone()],
            format!("{{\"id\":\"second\",\"payload\":\"{big_val}\"}}")
        );

        // Tiny 1-line array and malformed array fail closed.
        let tiny_arr = "[{\"id\":\"a\"},{\"id\":\"b\"}]";
        assert!(sections("tiny.json", tiny_arr, &line_starts(tiny_arr)).is_empty());
        let bad_arr = "[\n  {\"id\": \"a\"},\n  {\"id\":\n";
        assert!(sections("bad_arr.json", bad_arr, &line_starts(bad_arr)).is_empty());
    }

    #[test]
    fn makefile_and_justfile_sections_outline_targets_and_recipes() {
        let mk = concat!(
            "CC := gcc\n",
            "CFLAGS = -O2\n\n",
            ".PHONY: all build test clean\n\n",
            "define HELPER\n",
            "not_a_target: foo\n",
            "endef\n\n",
            "build: CFLAGS += -g\n",
            "build: src/main.c\n",
            "\t$(CC) $(CFLAGS) -o app src/main.c\n\n",
            "test: build\n",
            "\t./app --test\n\n",
            "clean:\n",
            "\trm -f app\n",
        );
        for name in ["Makefile", "GNUmakefile", "rules.mk"] {
            let found = sections(name, mk, &line_starts(mk));
            let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                names,
                [
                    ("var", "CC"),
                    ("var", "CFLAGS"),
                    ("phony", ".PHONY"),
                    ("var", "HELPER"),
                    ("target", "build"),
                    ("target", "test"),
                    ("target", "clean"),
                ],
                "{name}"
            );
            assert_eq!(&mk[found[0].bytes.clone()], "CC := gcc\n");
            assert_eq!(
                &mk[found[3].bytes.clone()],
                "define HELPER\nnot_a_target: foo\nendef\n"
            );
            assert_eq!(
                &mk[found[4].bytes.clone()],
                "build: src/main.c\n\t$(CC) $(CFLAGS) -o app src/main.c\n"
            );
            assert_eq!(&mk[found[6].bytes.clone()], "clean:\n\trm -f app\n");
            // Deduplicated signature for bare `clean:` is empty.
            assert_eq!(found[6].signature_start, found[6].header_end);
            // Target with prerequisites keeps header signature.
            assert!(found[4].header_end > found[4].signature_start);
        }
        // Unclosed `define` and single target fail closed.
        assert!(
            sections(
                "Makefile",
                "define X\na:\n\ttrue\nb:\n\ttrue\n",
                &line_starts("define X\na:\n\ttrue\nb:\n\ttrue\n")
            )
            .is_empty()
        );
        assert!(
            sections(
                "Makefile",
                "only:\n\ttrue\n",
                &line_starts("only:\n\ttrue\n")
            )
            .is_empty()
        );

        let just = concat!(
            "set shell := [\"bash\", \"-cu\"]\n",
            "version := \"1.0\"\n\n",
            "[group('dev')]\n",
            "@test *args: build\n",
            "    cargo test {{args}}\n\n",
            "build target=\"debug\":\n",
            "    cargo build\n\n",
            "clean:\n",
            "    rm -rf target\n",
        );
        for name in ["justfile", "Justfile", "ci.just"] {
            let found = sections(name, just, &line_starts(just));
            let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                names,
                [
                    ("section", "(root)"),
                    ("recipe", "test"),
                    ("recipe", "build"),
                    ("recipe", "clean"),
                ],
                "{name}"
            );
            assert!(
                just[found[1].bytes.clone()].starts_with("[group('dev')]\n@test *args: build\n")
            );
            assert_eq!(&just[found[3].bytes.clone()], "clean:\n    rm -rf target\n");
            assert_eq!(found[3].signature_start, found[3].header_end);
        }
    }

    #[test]
    fn dockerfile_and_containerfile_sections_outline_stages() {
        let df = concat!(
            "# syntax=docker/dockerfile:1\n",
            "ARG RUST_VERSION=1.91\n\n",
            "FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION}-slim AS builder\n",
            "WORKDIR /app\n",
            "RUN <<EOF\n",
            "FROM not_a_stage\n",
            "EOF\n",
            "RUN cargo build --release\n\n",
            "FROM debian:bookworm-slim AS runtime\n",
            "COPY --from=builder /app/target/release/app /usr/local/bin/app\n",
            "ENTRYPOINT [\"/usr/local/bin/app\"]\n",
        );
        for name in [
            "Dockerfile",
            "Dockerfile.prod",
            "app.dockerfile",
            "Containerfile",
            "Containerfile.ubi",
        ] {
            let found = sections(name, df, &line_starts(df));
            let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                names,
                [
                    ("section", "(global)"),
                    ("stage", "builder"),
                    ("stage", "runtime"),
                ],
                "{name}"
            );
            assert!(df[found[1].bytes.clone()].contains("FROM not_a_stage"));
            assert!(
                df[found[2].bytes.clone()].starts_with("FROM debian:bookworm-slim AS runtime\n")
            );
        }
        // Single-stage Dockerfile fails closed.
        let single = "FROM alpine:3.20\nRUN echo hi\n";
        assert!(sections("Dockerfile", single, &line_starts(single)).is_empty());
    }

    #[test]
    fn ini_conf_editorconfig_and_properties_sections() {
        let ec = concat!(
            "# EditorConfig\n",
            "root = true\n\n",
            "[*]\n",
            "indent_style = space\n",
            "indent_size = 4\n\n",
            "[*.rs] # Rust files\n",
            "max_line_length = 100\n",
        );
        for name in [
            ".editorconfig",
            "setup.cfg",
            "app.ini",
            "service.conf",
            "app.properties",
        ] {
            let found = sections(name, ec, &line_starts(ec));
            let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                names,
                [("section", "(root)"), ("section", "*"), ("section", "*.rs"),],
                "{name}"
            );
            assert_eq!(found[1].signature_start, found[1].header_end);
        }
        // Flat properties and unclosed header fail closed.
        let flat = "db.host=localhost\ndb.port=5432\n";
        assert!(sections("app.properties", flat, &line_starts(flat)).is_empty());
        let broken = "[unclosed\na = 1\n[ok]\nb = 2\n";
        assert!(sections("bad.ini", broken, &line_starts(broken)).is_empty());
    }

    #[test]
    fn css_scss_and_less_sections_outline_rules_and_at_rules() {
        let scss = concat!(
            "@use 'sass:math';\n",
            "$primary: #09f;\n\n",
            "/* comment with { brace } */\n",
            "@layer base {\n",
            "  body { background: url(https://example.com/bg.png); }\n",
            "}\n\n",
            "@mixin button($bg) {\n",
            "  // line comment\n",
            "  background: $bg;\n",
            "}\n\n",
            "@keyframes fadeIn {\n",
            "  from { opacity: 0; }\n",
            "  to { opacity: 1; }\n",
            "}\n\n",
            ".col-#{$i} {\n",
            "  width: 100%;\n",
            "}\n\n",
            "@media (max-width: 768px) {\n",
            "  .card { display: block; }\n",
            "}\n",
        );
        let found = sections("styles/app.scss", scss, &line_starts(scss));
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names,
            [
                ("layer", "base"),
                ("mixin", "button"),
                ("keyframes", "fadeIn"),
                ("rule", ".col-#{$i}"),
                ("at-rule", "@media (max-width: 768px)"),
            ]
        );
        assert!(scss[found[1].bytes.clone()].starts_with("@mixin button($bg) {\n"));
        assert!(scss[found[3].bytes.clone()].contains("width: 100%;"));

        // Plain CSS and Less extensions work, unbalanced CSS fails closed.
        let css = ":root {\n  --a: 1;\n}\n.btn {\n  color: red;\n}\n";
        assert_eq!(sections("app.css", css, &line_starts(css)).len(), 2);
        assert_eq!(sections("app.less", css, &line_starts(css)).len(), 2);
        let bad = ".a {\n  color: red;\n.b {\n  color: blue;\n}\n";
        assert!(sections("bad.css", bad, &line_starts(bad)).is_empty());
    }

    #[test]
    fn idl_schemas_proto_graphql_and_prisma() {
        let proto = concat!(
            "syntax = \"proto3\";\n",
            "package billing.v1;\n\n",
            "enum Currency {\n",
            "  CURRENCY_UNSPECIFIED = 0;\n",
            "}\n\n",
            "message Order {\n",
            "  string id = 1;\n",
            "  oneof payment {\n",
            "    string card_id = 2;\n",
            "    string bank_id = 3;\n",
            "  }\n",
            "  message LineItem {\n",
            "    string sku = 1;\n",
            "  }\n",
            "}\n\n",
            "service BillingService {\n",
            "  rpc CreateOrder(Order) returns (Order);\n",
            "}\n",
        );
        let p_found = sections("billing.proto", proto, &line_starts(proto));
        assert_eq!(
            p_found
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("enum", "Currency"),
                ("message", "Order"),
                ("oneof", "Order.payment"),
                ("message", "Order.LineItem"),
                ("service", "BillingService"),
            ]
        );
        assert!(proto[p_found[2].bytes.clone()].contains("card_id"));

        let gql = concat!(
            "\"\"\"\n",
            "type FakeInsideDocstring { x: Int }\n",
            "\"\"\"\n",
            "type Order implements Node {\n",
            "  id: ID!\n",
            "}\n\n",
            "input CreateOrderInput {\n",
            "  sku: String!\n",
            "}\n\n",
            "interface Node {\n",
            "  id: ID!\n",
            "}\n\n",
            "union SearchResult =\n",
            "  | Order\n",
            "  | Customer\n\n",
            "enum OrderStatus {\n",
            "  OPEN\n",
            "}\n",
        );
        for ext in ["schema.graphql", "schema.gql"] {
            let g_found = sections(ext, gql, &line_starts(gql));
            assert_eq!(
                g_found
                    .iter()
                    .map(|s| (s.kind, s.name.as_str()))
                    .collect::<Vec<_>>(),
                [
                    ("type", "Order"),
                    ("input", "CreateOrderInput"),
                    ("interface", "Node"),
                    ("union", "SearchResult"),
                    ("enum", "OrderStatus"),
                ],
                "{ext}"
            );
            assert!(gql[g_found[3].bytes.clone()].contains("| Customer"));
        }

        let prisma = concat!(
            "datasource db {\n",
            "  provider = \"postgresql\"\n",
            "}\n\n",
            "generator client {\n",
            "  provider = \"prisma-client-js\"\n",
            "}\n\n",
            "model User {\n",
            "  id Int @id\n",
            "}\n",
        );
        let pr_found = sections("schema.prisma", prisma, &line_starts(prisma));
        assert_eq!(
            pr_found
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("datasource", "db"),
                ("generator", "client"),
                ("model", "User"),
            ]
        );
        // Unbalanced IDL fails closed.
        assert!(
            sections(
                "bad.proto",
                "message A {\n  string x = 1;\n",
                &line_starts("message A {\n  string x = 1;\n")
            )
            .is_empty()
        );
    }

    #[test]
    fn xml_html_csproj_and_pom_sections() {
        let pom = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\n",
            "  <modelVersion>4.0.0</modelVersion>\n",
            "  <dependencies>\n",
            "    <dependency>\n",
            "      <groupId>a</groupId>\n",
            "    </dependency>\n",
            "    <dependency>\n",
            "      <groupId>b</groupId>\n",
            "    </dependency>\n",
            "  </dependencies>\n",
            "  <build>\n",
            "    <plugins>\n",
            "      <plugin>\n",
            "        <artifactId>maven-compiler-plugin</artifactId>\n",
            "      </plugin>\n",
            "      <plugin>\n",
            "        <artifactId>maven-surefire-plugin</artifactId>\n",
            "      </plugin>\n",
            "      <plugin>\n",
            "        <artifactId>maven-jar-plugin</artifactId>\n",
            "      </plugin>\n",
            "    </plugins>\n",
            "  </build>\n",
            "</project>\n",
        );
        let pom_found = sections("pom.xml", pom, &line_starts(pom));
        assert_eq!(
            pom_found
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("element", "project"),
                ("element", "modelVersion"),
                ("element", "dependencies"),
                ("element", "build"),
                ("element", "build.plugins"),
            ]
        );
        assert!(pom[pom_found[4].bytes.clone()].contains("maven-compiler-plugin"));

        let csproj = concat!(
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n",
            "  <PropertyGroup>\n",
            "    <TargetFramework>net8.0</TargetFramework>\n",
            "  </PropertyGroup>\n",
            "  <ItemGroup Label=\"Dependencies\">\n",
            "    <PackageReference Include=\"Serilog\" Version=\"4.0.0\" />\n",
            "  </ItemGroup>\n",
            "  <Target Name=\"PostBuild\">\n",
            "    <Exec Command=\"echo ok\" />\n",
            "  </Target>\n",
            "</Project>\n",
        );
        for name in [
            "App.csproj",
            "Lib.fsproj",
            "Directory.Build.props",
            "Custom.targets",
        ] {
            let found = sections(name, csproj, &line_starts(csproj));
            assert_eq!(
                found.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
                [
                    "Project",
                    "PropertyGroup",
                    "ItemGroup:Dependencies",
                    "Target:PostBuild"
                ],
                "{name}"
            );
        }

        let html = concat!(
            "<!DOCTYPE html>\n",
            "<html lang=\"en\">\n",
            "<head>\n",
            "  <meta charset=\"utf-8\">\n",
            "  <title>Demo</title>\n",
            "  <link rel=\"stylesheet\" href=\"app.css\">\n",
            "</head>\n",
            "<body>\n",
            "  <header id=\"top\">\n",
            "    <h1>Demo</h1>\n",
            "  </header>\n",
            "  <main>\n",
            "    <p>Line 1</p>\n",
            "    <p>Line 2</p>\n",
            "  </main>\n",
            "  <script>\n",
            "    if (a < b && c > d) { console.log('<not-a-tag>'); }\n",
            "  </script>\n",
            "  <footer>\n",
            "    <small>End</small>\n",
            "  </footer>\n",
            "</body>\n",
            "</html>\n",
        );
        for name in ["index.html", "page.htm"] {
            let found = sections(name, html, &line_starts(html));
            assert_eq!(
                found.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
                [
                    "html",
                    "head",
                    "body",
                    "body.header:top",
                    "body.main",
                    "body.script",
                    "body.footer",
                ],
                "{name}"
            );
            assert!(html[found[5].bytes.clone()].contains("if (a < b && c > d)"));
        }

        // Strict XML fails closed on mismatched or unclosed tags, and single-child root.
        let bad_xml = "<project>\n  <a>\n  </b>\n</project>\n";
        assert!(sections("bad.xml", bad_xml, &line_starts(bad_xml)).is_empty());
        let single_xml = "<root>\n  <only/>\n</root>\n";
        assert!(sections("one.xml", single_xml, &line_starts(single_xml)).is_empty());
    }

    #[test]
    fn mdx_routes_to_markdown_sections_and_snapshot_expands_exact_bytes() {
        let mdx = concat!(
            "import { Callout } from './components';\n\n",
            "# Overview\n\n",
            "<Callout>Welcome</Callout>\n\n",
            "## Install\n\n",
            "Run `cargo install`.\n",
        );
        let mut snap = crate::snapshot::Snapshot::from_text("docs/guide.mdx", mdx.to_owned());
        snap.index("docs/guide.mdx").unwrap();
        let syms = snap.symbols();
        assert_eq!(
            syms.iter()
                .map(|(n, k, ..)| (k.as_str(), n.as_str()))
                .collect::<Vec<_>>(),
            [("h1", "Overview"), ("h2", "Install")]
        );
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(page.contains("h1 Overview\n"), "{page}");
        assert!(page.contains("h2 Install\n"), "{page}");
    }

    fn assert_section_invariants(text: &str, secs: &[Section]) {
        for s in secs {
            assert!(!s.name.is_empty(), "empty section name: {s:?}");
            assert!(
                s.bytes.start <= s.bytes.end && s.bytes.end <= text.len(),
                "invalid bytes span: {s:?}"
            );
            assert!(
                s.bytes.start <= s.header_end && s.header_end <= text.len(),
                "header_end out of range for --match: {s:?}"
            );
            assert!(
                s.signature_start <= s.header_end,
                "signature_start > header_end: {s:?}"
            );
            assert!(text.is_char_boundary(s.bytes.start));
            assert!(text.is_char_boundary(s.bytes.end));
            assert!(text.is_char_boundary(s.signature_start));
            assert!(text.is_char_boundary(s.header_end));
        }
    }

    #[test]
    fn nix_flake_and_module_outlines_preserve_exact_balanced_spans() {
        let flake = concat!(
            "{\n",
            "  description = \"Order service flake\";\n\n",
            "  inputs = {\n",
            "    nixpkgs.url = \"github:NixOS/nixpkgs/nixos-unstable\";\n",
            "    flake-utils.url = \"github:numtide/flake-utils\";\n",
            "  };\n\n",
            "  outputs = { self, nixpkgs, flake-utils, ... }@inputs:\n",
            "    let\n",
            "      supportedSystems = [ \"x86_64-linux\" \"aarch64-darwin\" ];\n",
            "      forAllSystems = f: nixpkgs.lib.genAttrs supportedSystems (system: f system);\n",
            "      scriptText = ''\n",
            "        echo \"not a { brace } binding = 1;\"\n",
            "        echo '''escaped quotes'''\n",
            "      '';\n",
            "    in\n",
            "    {\n",
            "      packages = forAllSystems (system: {\n",
            "        default = nixpkgs.legacyPackages.${system}.hello;\n",
            "        cli = nixpkgs.legacyPackages.${system}.ripgrep;\n",
            "      });\n\n",
            "      devShells = forAllSystems (system: {\n",
            "        default = nixpkgs.legacyPackages.${system}.mkShell {\n",
            "          packages = [ nixpkgs.legacyPackages.${system}.rustc ];\n",
            "        };\n",
            "      });\n\n",
            "      nixosConfigurations.prod = nixpkgs.lib.nixosSystem {\n",
            "        system = \"x86_64-linux\";\n",
            "        modules = [ ./configuration.nix ];\n",
            "      };\n\n",
            "      lib.mkService = { name, port }: {\n",
            "        systemd.services.${name} = {\n",
            "          description = \"Service ${name} on ${toString port}\";\n",
            "        };\n",
            "      };\n",
            "    };\n",
            "}\n",
        );

        let found = sections("flake.nix", flake, &line_starts(flake));
        assert_section_invariants(flake, &found);
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names,
            [
                ("section", "description"),
                ("section", "inputs"),
                ("section", "outputs"),
                ("let", "supportedSystems"),
                ("let", "forAllSystems"),
                ("let", "scriptText"),
                ("section", "packages"),
                ("attr", "packages.default"),
                ("attr", "packages.cli"),
                ("section", "devShells"),
                ("attr", "devShells.default"),
                ("attr", "nixosConfigurations.prod"),
                ("function", "lib.mkService"),
            ]
        );
        let prod = found
            .iter()
            .find(|s| s.name == "nixosConfigurations.prod")
            .unwrap();
        assert!(flake[prod.bytes.clone()].contains("./configuration.nix"));
        assert!(flake[prod.bytes.clone()].trim_end().ends_with("};"));
        let mk_svc = found.iter().find(|s| s.name == "lib.mkService").unwrap();
        assert!(flake[mk_svc.bytes.clone()].contains("systemd.services.${name}"));
        assert!(!flake[mk_svc.bytes.clone()].contains("./configuration.nix"));

        // NixOS module with top-level lambda + `let ... in { options; config; }`
        let module = concat!(
            "{ config, lib, pkgs, ... }:\n",
            "let\n",
            "  cfg = config.services.demo;\n",
            "  mkPort = p: toString p;\n",
            "in\n",
            "{\n",
            "  options.services.demo = {\n",
            "    enable = lib.mkEnableOption \"demo\";\n",
            "    port = lib.mkOption { default = 8080; };\n",
            "  };\n\n",
            "  config = lib.mkIf cfg.enable {\n",
            "    services.demo.port = 9090;\n",
            "  };\n",
            "}\n",
        );
        let mod_found = sections("modules/demo.nix", module, &line_starts(module));
        assert_section_invariants(module, &mod_found);
        let mod_names: Vec<_> = mod_found
            .iter()
            .map(|s| (s.kind, s.name.as_str()))
            .collect();
        assert!(mod_names.contains(&("let", "cfg")), "{mod_names:?}");
        assert!(mod_names.contains(&("let", "mkPort")), "{mod_names:?}");
        assert!(
            mod_names.contains(&("attr", "options.services.demo")),
            "{mod_names:?}"
        );
        assert!(mod_names.contains(&("section", "config")), "{mod_names:?}");

        // Snapshot outline + `--match` works cleanly.
        let mut snap = crate::snapshot::Snapshot::from_text("flake.nix", flake.to_owned());
        snap.index("flake.nix").unwrap();
        let page = snap.page("mkService", None, 40, 4096).unwrap().display();
        assert!(page.contains("function lib.mkService"), "{page}");

        // Unbalanced Nix fails closed.
        let bad = "{\n  description = \"broken\";\n  inputs = {\n    nixpkgs.url = \"a\";\n";
        assert!(sections("flake.nix", bad, &line_starts(bad)).is_empty());
        let bad_str = "{\n  a = ''unclosed\n  b = 2;\n}\n";
        assert!(sections("bad.nix", bad_str, &line_starts(bad_str)).is_empty());
    }

    #[test]
    fn github_actions_workflow_outlines_jobs_and_steps() {
        let wf = concat!(
            "name: Build and Test\n",
            "on:\n",
            "  push:\n",
            "    branches: [main]\n",
            "  pull_request:\n",
            "jobs:\n",
            "  build:\n",
            "    runs-on: ubuntu-latest\n",
            "    steps:\n",
            "      - name: Checkout\n",
            "        uses: actions/checkout@v4\n",
            "      - name: Run tests\n",
            "        run: |\n",
            "          # - name: fake step inside script\n",
            "          cargo test --locked\n",
            "      - uses: actions/upload-artifact@v4\n",
            "        with:\n",
            "          name: logs\n",
            "      - run: |\n",
            "          cargo fmt --all -- --check\n",
            "        name: Format check\n",
            "  deploy:\n",
            "    needs: build\n",
            "    uses: ./.github/workflows/release.yml\n",
        );

        let mut snap =
            crate::snapshot::Snapshot::from_text(".github/workflows/ci.yml", wf.to_owned());
        snap.index(".github/workflows/ci.yml").unwrap();
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            page.contains("job build  runs-on: ubuntu-latest\n"),
            "{page}"
        );
        assert!(page.contains("step Checkout\n"), "{page}");
        assert!(page.contains("step Run tests\n"), "{page}");
        assert!(page.contains("step actions/upload-artifact@v4\n"), "{page}");
        assert!(page.contains("step Format check\n"), "{page}");
        assert!(
            page.contains("job deploy  uses: ./.github/workflows/release.yml\n"),
            "{page}"
        );
        assert!(!page.contains("fake step inside script"), "{page}");

        let found = sections(".github/workflows/ci.yml", wf, &line_starts(wf));
        assert_section_invariants(wf, &found);
        let run_step = found.iter().find(|s| s.name == "Run tests").unwrap();
        assert!(wf[run_step.bytes.clone()].contains("cargo test --locked"));
        assert!(!wf[run_step.bytes.clone()].contains("upload-artifact"));

        // Also supports `.yaml` workflow extension and `--match`.
        let matched = snap.page("Run tests", None, 40, 4096).unwrap().display();
        assert!(matched.contains("step Run tests\n"), "{matched}");
        assert!(!sections(".github/workflows/deploy.yaml", wf, &line_starts(wf)).is_empty());
    }

    #[test]
    fn openapi_yaml_and_json_outline_paths_methods_and_schemas() {
        let spec_yaml = concat!(
            "openapi: 3.1.0\n",
            "info:\n",
            "  title: Orders API\n",
            "  version: 1.0.0\n",
            "paths:\n",
            "  /v1/orders:\n",
            "    get:\n",
            "      summary: List orders\n",
            "    post:\n",
            "      summary: Create order\n",
            "  /v1/orders/{id}:\n",
            "    parameters:\n",
            "      - name: id\n",
            "        in: path\n",
            "    get:\n",
            "      summary: Fetch order\n",
            "    delete:\n",
            "      summary: Cancel order\n",
            "components:\n",
            "  schemas:\n",
            "    OrderResponse:\n",
            "      type: object\n",
            "      properties:\n",
            "        id:\n",
            "          type: string\n",
            "    CreateOrderRequest:\n",
            "      type: object\n",
            "  responses:\n",
            "    NotFound:\n",
            "      description: Missing resource\n",
        );

        let y_found = sections("api/openapi.yaml", spec_yaml, &line_starts(spec_yaml));
        assert_section_invariants(spec_yaml, &y_found);
        let y_names: Vec<_> = y_found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            y_names,
            [
                ("key", "openapi"),
                ("key", "info"),
                ("key", "paths"),
                ("path", "/v1/orders [GET, POST]"),
                ("operation", "GET /v1/orders"),
                ("operation", "POST /v1/orders"),
                ("path", "/v1/orders/{id} [GET, DELETE]"),
                ("operation", "GET /v1/orders/{id}"),
                ("operation", "DELETE /v1/orders/{id}"),
                ("key", "components"),
                ("section", "components.schemas"),
                ("schema", "OrderResponse"),
                ("schema", "CreateOrderRequest"),
                ("section", "components.responses"),
                ("component", "responses.NotFound"),
            ]
        );
        let orders_path = y_found
            .iter()
            .find(|s| s.name == "/v1/orders [GET, POST]")
            .unwrap();
        assert!(spec_yaml[orders_path.bytes.clone()].contains("Create order"));
        assert!(!spec_yaml[orders_path.bytes.clone()].contains("Cancel order"));

        let mut y_snap =
            crate::snapshot::Snapshot::from_text("api/openapi.yaml", spec_yaml.to_owned());
        y_snap.index("api/openapi.yaml").unwrap();
        let y_page = y_snap.page("", None, 40, 4096).unwrap().display();
        assert!(y_page.contains("path /v1/orders [GET, POST]\n"), "{y_page}");
        assert!(y_page.contains("schema OrderResponse\n"), "{y_page}");

        // OpenAPI / Swagger JSON (including Swagger 2.0 `definitions`)
        let spec_json = r#"{
  "openapi": "3.0.3",
  "info": {
    "title": "Orders API",
    "version": "1.0.0"
  },
  "paths": {
    "/v1/orders": {
      "get": { "summary": "List" },
      "post": { "summary": "Create" }
    },
    "/v1/health": {
      "get": { "summary": "Health" }
    }
  },
  "components": {
    "schemas": {
      "OrderResponse": {
        "type": "object",
        "properties": { "id": { "type": "string" } }
      },
      "HealthStatus": {
        "type": "object"
      }
    }
  }
}
"#;
        let j_found = sections("api/openapi.json", spec_json, &line_starts(spec_json));
        assert_section_invariants(spec_json, &j_found);
        let j_names: Vec<_> = j_found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            j_names,
            [
                ("key", "openapi"),
                ("key", "info"),
                ("key", "paths"),
                ("path", "/v1/orders [GET, POST]"),
                ("operation", "GET /v1/orders"),
                ("operation", "POST /v1/orders"),
                ("path", "/v1/health [GET]"),
                ("operation", "GET /v1/health"),
                ("key", "components"),
                ("section", "components.schemas"),
                ("schema", "OrderResponse"),
                ("schema", "HealthStatus"),
            ]
        );
        let order_schema = j_found.iter().find(|s| s.name == "OrderResponse").unwrap();
        assert!(spec_json[order_schema.bytes.clone()].contains("\"OrderResponse\""));
        assert!(!spec_json[order_schema.bytes.clone()].contains("\"HealthStatus\""));

        // Swagger 2.0 YAML with `definitions`
        let swagger = concat!(
            "swagger: \"2.0\"\n",
            "paths:\n",
            "  /v1/items:\n",
            "    get:\n",
            "      summary: List items\n",
            "definitions:\n",
            "  Item:\n",
            "    type: object\n",
        );
        let sw_found = sections("swagger.yml", swagger, &line_starts(swagger));
        assert_section_invariants(swagger, &sw_found);
        assert!(
            sw_found
                .iter()
                .any(|s| s.kind == "path" && s.name == "/v1/items [GET]")
        );
        assert!(
            sw_found
                .iter()
                .any(|s| s.kind == "schema" && s.name == "Item")
        );
    }

    #[test]
    fn nginx_caddy_and_haproxy_config_outlines() {
        let nginx = concat!(
            "worker_processes auto;\n\n",
            "events {\n",
            "    worker_connections 1024;\n",
            "}\n\n",
            "http {\n",
            "    upstream api_backend {\n",
            "        server 127.0.0.1:8080;\n",
            "        server 127.0.0.1:8081;\n",
            "    }\n\n",
            "    server {\n",
            "        listen 443 ssl;\n",
            "        server_name api.example.com;\n\n",
            "        location = /health {\n",
            "            return 200 \"ok\";\n",
            "        }\n\n",
            "        location /v1/ {\n",
            "            # comment with { brace }\n",
            "            proxy_pass http://api_backend;\n",
            "        }\n",
            "    }\n",
            "}\n",
        );
        for file in ["nginx.conf", "conf.d/api.nginx", "sites-enabled/api.conf"] {
            let found = sections(file, nginx, &line_starts(nginx));
            assert_section_invariants(nginx, &found);
            let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                names,
                [
                    ("block", "events"),
                    ("block", "http"),
                    ("upstream", "api_backend"),
                    ("server", "api.example.com"),
                    ("location", "= /health"),
                    ("location", "/v1/"),
                ],
                "{file}"
            );
            assert!(nginx[found[5].bytes.clone()].contains("proxy_pass http://api_backend;"));
        }
        let mut n_snap = crate::snapshot::Snapshot::from_text("nginx.conf", nginx.to_owned());
        n_snap.index("nginx.conf").unwrap();
        let n_page = n_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            n_page.contains("server api.example.com  listen 443 ssl;\n"),
            "{n_page}"
        );
        assert!(
            n_page.contains("location /v1/  proxy_pass http://api_backend;\n"),
            "{n_page}"
        );
        // Unbalanced nginx fails closed.
        assert!(
            sections(
                "nginx.conf",
                "http {\n  server {\n    listen 80;\n}\n",
                &line_starts("http {\n  server {\n    listen 80;\n}\n")
            )
            .is_empty()
        );

        let caddy = concat!(
            "{\n",
            "    admin off\n",
            "}\n\n",
            "(cors) {\n",
            "    header Access-Control-Allow-Origin *\n",
            "}\n\n",
            "api.example.com {\n",
            "    import cors\n",
            "    @health {\n",
            "        path /health\n",
            "    }\n",
            "    handle /v1/* {\n",
            "        reverse_proxy {$API_UPSTREAM}:8080\n",
            "    }\n",
            "    handle {\n",
            "        respond <<HTML\n",
            "        <h1>{not a block}</h1>\n",
            "        HTML 200\n",
            "    }\n",
            "}\n",
        );
        for file in ["Caddyfile", "Caddyfile.prod", "edge.caddy"] {
            let found = sections(file, caddy, &line_starts(caddy));
            assert_section_invariants(caddy, &found);
            let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                names,
                [
                    ("section", "global"),
                    ("snippet", "cors"),
                    ("site", "api.example.com"),
                    ("matcher", "@health"),
                    ("handle", "/v1/*"),
                    ("handle", "(default)"),
                ],
                "{file}"
            );
            assert!(caddy[found[4].bytes.clone()].contains("reverse_proxy {$API_UPSTREAM}:8080"));
        }
        // Unbalanced Caddyfile fails closed.
        assert!(
            sections(
                "Caddyfile",
                "example.com {\n  handle {\n    respond 200\n}\n",
                &line_starts("example.com {\n  handle {\n    respond 200\n}\n")
            )
            .is_empty()
        );

        let haproxy = concat!(
            "global\n",
            "    maxconn 4096\n\n",
            "defaults\n",
            "    mode http\n",
            "    timeout connect 5s\n\n",
            "frontend https_in\n",
            "    bind *:443\n",
            "    default_backend api_nodes\n\n",
            "backend api_nodes\n",
            "    balance roundrobin\n",
            "    server app1 10.0.0.1:8080 check\n\n",
            "listen stats\n",
            "    bind *:8404\n",
            "    stats enable\n",
        );
        for file in ["haproxy.cfg", "haproxy.prod.cfg", "lb.cfg"] {
            let found = sections(file, haproxy, &line_starts(haproxy));
            assert_section_invariants(haproxy, &found);
            let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                names,
                [
                    ("section", "global"),
                    ("section", "defaults"),
                    ("frontend", "https_in"),
                    ("backend", "api_nodes"),
                    ("listen", "stats"),
                ],
                "{file}"
            );
            assert!(haproxy[found[3].bytes.clone()].contains("server app1 10.0.0.1:8080"));
        }
        let mut h_snap = crate::snapshot::Snapshot::from_text("haproxy.cfg", haproxy.to_owned());
        h_snap.index("haproxy.cfg").unwrap();
        let h_page = h_snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            h_page.contains("frontend https_in  bind *:443\n"),
            "{h_page}"
        );
        assert!(
            h_page.contains("backend api_nodes  balance roundrobin\n"),
            "{h_page}"
        );
        assert!(h_page.contains("listen stats  bind *:8404\n"), "{h_page}");
    }

    #[test]
    fn hcl_terraform_outlines_blocks_heredocs_interpolations_and_exact_spans() {
        let tf = concat!(
            "# Top comment with { unbalanced brace\n",
            "// Line comment with \"unclosed quote\n",
            "/* Block comment with /* fake <<EOF */\n",
            "terraform {\n",
            "  required_version = \">= 1.6.0\"\n",
            "  backend \"s3\" {\n",
            "    bucket = \"tf-state-prod\"\n",
            "    key    = \"core/terraform.tfstate\"\n",
            "  }\n",
            "}\n\n",
            "provider \"aws\" {\n",
            "  region = var.region\n",
            "}\n\n",
            "provider \"aws\" {\n",
            "  alias  = \"west\"\n",
            "  region = \"us-west-2\"\n",
            "}\n\n",
            "variable \"region\" {\n",
            "  type    = string\n",
            "  default = \"us-east-1\"\n",
            "}\n\n",
            "locals {\n",
            "  env         = \"prod\"\n",
            "  bucket_name = \"${var.prefix}-${lookup(var.names, \"logs\", \"default\")}-$${escaped}\"\n",
            "  policy_json = <<-EOF\n",
            "    {\n",
            "      \"Version\": \"2012-10-17\",\n",
            "      \"Statement\": [{ \"Effect\": \"Allow\", \"Resource\": \"${var.arn}/*\" }]\n",
            "    }\n",
            "  EOF\n",
            "}\n\n",
            "data \"aws_iam_policy_document\" \"read\" {\n",
            "  statement {\n",
            "    actions   = [\"s3:GetObject\"]\n",
            "    resources = [\"arn:aws:s3:::logs/*\"]\n",
            "  }\n",
            "}\n\n",
            "module \"vpc\" {\n",
            "  source  = \"terraform-aws-modules/vpc/aws\"\n",
            "  version = \"5.13.0\"\n",
            "  cidr    = \"10.0.0.0/16\"\n",
            "  azs     = [\"us-east-1a\", \"us-east-1b\"]\n",
            "}\n\n",
            "resource \"aws_s3_bucket\" \"logs\" {\n",
            "  for_each = toset(var.buckets)\n",
            "  bucket   = \"${local.bucket_name}-${each.key}\"\n",
            "  tags = {\n",
            "    Env = local.env\n",
            "  }\n",
            "}\n\n",
            "output \"bucket_arn\" {\n",
            "  value = aws_s3_bucket.logs[\"main\"].arn\n",
            "}\n\n",
            "moved {\n",
            "  from = aws_s3_bucket.old\n",
            "  to   = aws_s3_bucket.logs\n",
            "}\n\n",
            "import {\n",
            "  to = aws_s3_bucket.logs\n",
            "  id = \"prod-logs-bucket\"\n",
            "}\n\n",
            "removed {\n",
            "  from = aws_s3_bucket.legacy\n",
            "  lifecycle {\n",
            "    destroy = false\n",
            "  }\n",
            "}\n\n",
            "check \"health\" {\n",
            "  assert {\n",
            "    condition     = var.region != \"\"\n",
            "    error_message = \"region required\"\n",
            "  }\n",
            "}\n",
        );

        for file in ["infra/main.tf", "infra/main.tofu"] {
            let found = sections(file, tf, &line_starts(tf));
            assert_section_invariants(tf, &found);
            let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                names,
                [
                    ("terraform", "terraform"),
                    ("provider", "provider.aws"),
                    ("provider", "provider.aws.west"),
                    ("variable", "var.region"),
                    ("locals", "locals"),
                    ("local", "local.env"),
                    ("local", "local.bucket_name"),
                    ("local", "local.policy_json"),
                    ("data", "data.aws_iam_policy_document.read"),
                    ("module", "module.vpc"),
                    ("resource", "aws_s3_bucket.logs"),
                    ("output", "output.bucket_arn"),
                    ("moved", "aws_s3_bucket.old -> aws_s3_bucket.logs"),
                    ("import", "aws_s3_bucket.logs"),
                    ("removed", "aws_s3_bucket.legacy"),
                    ("check", "check.health"),
                ],
                "{file}"
            );
            assert_eq!(
                &tf[found[9].bytes.clone()],
                concat!(
                    "module \"vpc\" {\n",
                    "  source  = \"terraform-aws-modules/vpc/aws\"\n",
                    "  version = \"5.13.0\"\n",
                    "  cidr    = \"10.0.0.0/16\"\n",
                    "  azs     = [\"us-east-1a\", \"us-east-1b\"]\n",
                    "}\n",
                )
            );
            assert!(tf[found[7].bytes.clone()].contains("\"Version\": \"2012-10-17\""));
            assert!(tf[found[7].bytes.clone()].ends_with("  EOF\n"));
            assert_eq!(
                compact_ws(&tf[found[2].signature_start..found[2].header_end]),
                "alias = \"west\""
            );
            assert_eq!(
                compact_ws(&tf[found[3].signature_start..found[3].header_end]),
                "type = string default = \"us-east-1\""
            );
            assert_eq!(
                compact_ws(&tf[found[9].signature_start..found[9].header_end]),
                "source = \"terraform-aws-modules/vpc/aws\""
            );
            assert_eq!(
                compact_ws(&tf[found[10].signature_start..found[10].header_end]),
                "for_each = toset(var.buckets)"
            );
        }

        // Measure realistic byte reduction of HCL outlining vs raw `.tf` source.
        let mut large_tf = String::new();
        for i in 0..8 {
            large_tf.push_str(&format!(
                concat!(
                    "resource \"aws_s3_bucket\" \"bucket_{i}\" {{\n",
                    "  for_each = toset(var.envs)\n",
                    "  bucket   = \"acme-logs-{i}-${{each.key}}\"\n",
                    "  tags = {{\n",
                    "    Service     = \"billing-{i}\"\n",
                    "    Environment = each.key\n",
                    "    ManagedBy   = \"terraform\"\n",
                    "    CostCenter  = \"eng-platform-{i}\"\n",
                    "  }}\n",
                    "}}\n\n",
                ),
                i = i
            ));
        }
        let large_lines = line_starts(&large_tf);
        let large_found = sections("infra/storage.tf", &large_tf, &large_lines);
        assert_section_invariants(&large_tf, &large_found);
        assert_eq!(large_found.len(), 8);
        let outline_bytes: usize = large_found
            .iter()
            .enumerate()
            .map(|(idx, s)| {
                let first = line_of(&large_lines, s.bytes.start) + 1;
                let last = line_of(&large_lines, s.bytes.end.saturating_sub(1)) + 1;
                let sig = compact_ws(&large_tf[s.signature_start..s.header_end]);
                format!(
                    "#{} L{first}-{last} {} {}  {sig}\n",
                    idx + 1,
                    s.kind,
                    s.name
                )
                .len()
            })
            .sum();
        assert!(
            outline_bytes * 2 < large_tf.len(),
            "expected >50% HCL outline reduction: {outline_bytes} vs {}",
            large_tf.len()
        );

        // `.terraform.lock.hcl` outlines its provider blocks cleanly.
        let lock = concat!(
            "provider \"registry.terraform.io/hashicorp/aws\" {\n",
            "  version     = \"5.70.0\"\n",
            "  constraints = \"~> 5.0\"\n",
            "  hashes      = [\"h1:abc=\"]\n",
            "}\n\n",
            "provider \"registry.terraform.io/hashicorp/random\" {\n",
            "  version = \"3.6.3\"\n",
            "  hashes  = [\"h1:def=\"]\n",
            "}\n",
        );
        let lock_found = sections(".terraform.lock.hcl", lock, &line_starts(lock));
        assert_section_invariants(lock, &lock_found);
        assert_eq!(
            lock_found
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("provider", "provider.registry.terraform.io/hashicorp/aws"),
                (
                    "provider",
                    "provider.registry.terraform.io/hashicorp/random"
                ),
            ]
        );
    }

    #[test]
    fn hcl_terragrunt_tfvars_and_fail_closed_cases() {
        let tg = concat!(
            "include \"root\" {\n",
            "  path = find_in_parent_folders()\n",
            "}\n\n",
            "terraform {\n",
            "  source = \"git::https://example.com/modules.git//vpc?ref=v1.2.0\"\n",
            "}\n\n",
            "remote_state {\n",
            "  backend = \"s3\"\n",
            "  config = {\n",
            "    bucket = \"org-tfstate\"\n",
            "    region = \"us-east-1\"\n",
            "  }\n",
            "}\n\n",
            "generate \"provider\" {\n",
            "  path      = \"provider.tf\"\n",
            "  if_exists = \"overwrite_terragrunt\"\n",
            "  contents  = <<EOF\n",
            "provider \"aws\" {\n",
            "  region = \"us-east-1\"\n",
            "}\n",
            "EOF\n",
            "}\n\n",
            "dependency \"vpc\" {\n",
            "  config_path = \"../vpc\"\n",
            "}\n\n",
            "inputs = {\n",
            "  vpc_id = dependency.vpc.outputs.vpc_id\n",
            "  env    = \"prod\"\n",
            "}\n",
        );
        let tg_found = sections("envs/prod/app/terragrunt.hcl", tg, &line_starts(tg));
        assert_section_invariants(tg, &tg_found);
        assert_eq!(
            tg_found
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("include", "include.root"),
                ("terraform", "terraform"),
                ("remote_state", "remote_state"),
                ("generate", "generate.provider"),
                ("dependency", "dependency.vpc"),
                ("attr", "inputs"),
            ]
        );
        assert_eq!(
            &tg[tg_found[5].bytes.clone()],
            "inputs = {\n  vpc_id = dependency.vpc.outputs.vpc_id\n  env    = \"prod\"\n}\n"
        );
        assert_eq!(
            compact_ws(&tg[tg_found[2].signature_start..tg_found[2].header_end]),
            "backend = \"s3\""
        );
        assert_eq!(
            compact_ws(&tg[tg_found[4].signature_start..tg_found[4].header_end]),
            "config_path = \"../vpc\""
        );

        let tfvars = concat!(
            "# Production variables\n",
            "region      = \"us-east-1\"\n",
            "multi_az    = true\n",
            "subnet_ids  = [\n",
            "  \"subnet-1\",\n",
            "  \"subnet-2\",\n",
            "]\n",
            "tags = {\n",
            "  Env  = \"prod\"\n",
            "  Team = \"platform\"\n",
            "}\n",
            "user_data = <<EOF\n",
            "#!/bin/bash\n",
            "echo \"{not hcl}\"\n",
            "EOF\n",
        );
        let var_found = sections("prod.auto.tfvars", tfvars, &line_starts(tfvars));
        assert_section_invariants(tfvars, &var_found);
        assert_eq!(
            var_found
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("var", "region"),
                ("var", "multi_az"),
                ("var", "subnet_ids"),
                ("var", "tags"),
                ("var", "user_data"),
            ]
        );
        assert_eq!(
            &tfvars[var_found[4].bytes.clone()],
            "user_data = <<EOF\n#!/bin/bash\necho \"{not hcl}\"\nEOF\n"
        );
        // End-to-end Snapshot: `.tfvars` routes straight into secret-safe `hcl_sections`
        // and emits variable keys ONLY (ZERO value bytes ever printed or probed).
        for sec in &var_found {
            assert_eq!(
                sec.signature_start, sec.header_end,
                "tfvars section {:?} must have empty signature",
                sec.name
            );
            assert_eq!(sec.bytes.start, sec.header_end);
        }
        let mut var_snap =
            crate::snapshot::Snapshot::from_text("prod.auto.tfvars", tfvars.to_owned());
        var_snap.index("prod.auto.tfvars").unwrap();
        let var_page = var_snap.page("", None, 40, 4096).unwrap().display();
        assert!(var_page.contains("var region\n"), "{var_page}");
        assert!(var_page.contains("var multi_az\n"), "{var_page}");
        assert!(var_page.contains("var user_data\n"), "{var_page}");
        assert!(!var_page.contains("us-east-1"), "{var_page}");
        assert!(!var_page.contains("subnet-1"), "{var_page}");
        assert!(!var_page.contains("platform"), "{var_page}");

        // Fail closed on unbalanced braces, unclosed strings/interpolations/heredocs/comments,
        // or malformed syntax.
        for (file, broken) in [
            (
                "main.tf",
                "resource \"a\" \"b\" {\n  x = 1\nresource \"c\" \"d\" {}\n",
            ),
            ("main.tf", "resource \"a\" \"b\" {}\n}\n"),
            (
                "main.tf",
                "variable \"a\" {\n  default = \"unclosed\n}\nvariable \"b\" {}\n",
            ),
            ("main.tf", "locals {\n  a = \"${var.x\"\n  b = 2\n}\n"),
            (
                "main.tf",
                "locals {\n  a = <<EOF\n  never closed\n}\nvariable \"b\" {}\n",
            ),
            (
                "main.tf",
                "locals {\n  a = <<-EOF\n  never closed\n}\nvariable \"b\" {}\n",
            ),
            ("main.tf", "/* unclosed comment\nvariable \"a\" {}\n"),
            ("prod.tfvars", "resource \"a\" \"b\" {}\na = 1\n"),
        ] {
            assert!(
                sections(file, broken, &line_starts(broken)).is_empty(),
                "expected fail-closed for {file}: {broken:?}"
            );
        }
    }

    #[test]
    fn docker_compose_yaml_outlines_services_and_top_level_sections() {
        let compose = concat!(
            "# 🚀 Production stack — 日本語コメント\n",
            "name: acme-stack\n\n",
            "services:\n",
            "  api:\n",
            "    build:\n",
            "      context: ./services/api\n",
            "      dockerfile: Dockerfile.prod\n",
            "    ports:\n",
            "      - \"8080:8080\"\n",
            "      - target: 8443\n",
            "        published: \"8443\"\n",
            "    environment:\n",
            "      API_MASTER_KEY: super_secret_env_never_leak\n",
            "    command: |\n",
            "      #!/bin/sh\n",
            "      # fake_block_svc:\n",
            "      #   image: evil:1\n",
            "      fake_inline_svc:\n",
            "        image: evil:2\n",
            "      exec /app/server\n",
            "    depends_on:\n",
            "      - db\n\n",
            "  db:\n",
            "    image: postgres:16-alpine # primary DB\n",
            "    ports: [\"5432:5432\"]\n",
            "    volumes:\n",
            "      - pgdata:/var/lib/postgresql/data\n\n",
            "  worker:\n",
            "    image: ghcr.io/acme/worker:2.1\n",
            "    entrypoint:\n",
            "      - /bin/sh\n",
            "      - -c\n",
            "      - >-\n",
            "        fake_list_svc:\n",
            "          image: evil:3\n",
            "        exec /app/worker\n",
            "    labels:\n",
            "      note: \"multiline label\n",
            "  fake_quoted_svc:\n",
            "    image: evil:4\n",
            "      done\"\n\n",
            "volumes:\n",
            "  pgdata:\n",
            "    driver: local\n\n",
            "networks:\n",
            "  backend:\n",
            "    driver: bridge\n\n",
            "configs:\n",
            "  nginx_conf:\n",
            "    file: ./nginx.conf\n\n",
            "secrets:\n",
            "  db_password:\n",
            "    file: ./private/db_pass_secret_path.txt\n",
            concat!("  api_to", "ken: literal_secret_token_never_leak\n"),
        );

        for path in ["docker-compose.yml", "compose.prod.yaml", "infra/stack.yml"] {
            let found = sections(path, compose, &line_starts(compose));
            assert_section_invariants(compose, &found);
            let pairs: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                pairs,
                [
                    ("key", "name"),
                    (
                        "service",
                        "service.api [build=./services/api, ports=8080:8080, 8443:8443, depends_on=db]"
                    ),
                    (
                        "service",
                        "service.db [image=postgres:16-alpine, ports=5432:5432]"
                    ),
                    ("service", "service.worker [image=ghcr.io/acme/worker:2.1]"),
                    ("section", "volumes [pgdata]"),
                    ("section", "networks [backend]"),
                    ("section", "configs [nginx_conf]"),
                    ("section", "secrets [db_password, api_token]"),
                ],
                "path={path}"
            );

            // Byte-exact spans for services and top-level sections.
            let api_block = &compose[found[1].bytes.clone()];
            assert!(api_block.starts_with("  api:\n"));
            assert!(api_block.contains("exec /app/server"));
            assert!(!api_block.contains("postgres:16-alpine"));
            let db_block = &compose[found[2].bytes.clone()];
            assert!(db_block.starts_with("  db:\n"));
            assert!(db_block.contains("pgdata:/var/lib/postgresql/data"));
            assert!(!db_block.contains("ghcr.io/acme/worker:2.1"));
            let secrets_block = &compose[found[7].bytes.clone()];
            assert!(secrets_block.starts_with("secrets:\n"));
            assert!(
                secrets_block
                    .ends_with(concat!("api_to", "ken: literal_secret_token_never_leak\n"))
            );
        }

        // End-to-end Snapshot outline, byte reduction, and secret non-leakage.
        let mut snap =
            crate::snapshot::Snapshot::from_text("docker-compose.yml", compose.to_owned());
        snap.index("docker-compose.yml").unwrap();
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            page.contains(
                "service service.api [build=./services/api, ports=8080:8080, 8443:8443, depends_on=db]\n"
            ),
            "{page}"
        );
        assert!(
            page.contains("section secrets [db_password, api_token]\n"),
            "{page}"
        );
        for forbidden in [
            "fake_block_svc",
            "fake_inline_svc",
            "fake_list_svc",
            "fake_quoted_svc",
            "super_secret_env_never_leak",
            "db_pass_secret_path",
            "literal_secret_token_never_leak",
        ] {
            assert!(!page.contains(forbidden), "leaked {forbidden} in:\n{page}");
            let matched = snap.page(forbidden, None, 40, 4096).unwrap().display();
            assert!(
                !matched.contains("service.") && !matched.contains("secrets"),
                "secret/fake {forbidden} matched in:\n{matched}"
            );
        }
        assert!(
            page.len() < compose.len() / 2,
            "expected >50% outline reduction: outline={}B raw={}B",
            page.len(),
            compose.len()
        );
    }

    #[test]
    fn k8s_multi_doc_yaml_outlines_resources_without_leaking_secrets() {
        let manifests = concat!(
            "# ☸️ Production Kubernetes manifests — クラスター設定\n",
            "---\n",
            "apiVersion: apps/v1\n",
            "kind: Deployment\n",
            "metadata:\n",
            "  name: api\n",
            "  namespace: prod\n",
            "spec:\n",
            "  replicas: 3\n",
            "  selector:\n",
            "    matchLabels:\n",
            "      app: api\n",
            "  template:\n",
            "    spec:\n",
            "      containers:\n",
            "        - name: api\n",
            "          image: ghcr.io/acme/api:1.2.0\n",
            "          command:\n",
            "            - /bin/sh\n",
            "            - -c\n",
            "            - |\n",
            "                ---\n",
            "                image: fake-inside-block:0\n",
            "                exec /app/api\n",
            "        - image: envoyproxy/envoy:v1.31\n",
            "          name: proxy\n",
            "---\n",
            "apiVersion: v1\n",
            "kind: Service\n",
            "metadata:\n",
            "  name: api-svc\n",
            "  namespace: prod\n",
            "spec:\n",
            "  type: ClusterIP\n",
            "  ports:\n",
            "    - name: http\n",
            "      port: 80\n",
            "      targetPort: 8080\n",
            "    - port: 443\n",
            "      targetPort: 8443\n",
            "---\n",
            "apiVersion: v1\n",
            "kind: ConfigMap\n",
            "metadata:\n",
            "  name: app-config\n",
            "  namespace: prod\n",
            "data:\n",
            "  LOG_LEVEL: info\n",
            "  banner.txt: |\n",
            "    Welcome 🚀\n",
            "    ---\n",
            "    not_a_doc: true\n",
            "  quoted.txt: \"line one\n",
            "---\n",
            "still inside quoted scalar\"\n",
            "---\n",
            "apiVersion: v1\n",
            "kind: Secret\n",
            "metadata:\n",
            "  name: db-creds\n",
            "  namespace: prod\n",
            "type: Opaque\n",
            "data:\n",
            concat!("  DB_PASSW", "ORD: c3VwZXItc2VjcmV0LXBhc3N3b3Jk\n"),
            "stringData:\n",
            concat!("  API_TO", "KEN: never_leak_value_999\n"),
            "---\n",
            "apiVersion: rbac.authorization.k8s.io/v1\n",
            "kind: ClusterRole\n",
            "metadata:\n",
            "  name: pod-reader\n",
            "rules:\n",
            "  - apiGroups: [\"\"]\n",
            "    resources: [\"pods\"]\n",
            "    verbs: [\"get\", \"list\"]\n",
        );

        let found = sections("k8s/manifests.yaml", manifests, &line_starts(manifests));
        assert_section_invariants(manifests, &found);
        let pairs: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            pairs,
            [
                (
                    "deployment",
                    "prod/api [replicas=3, image=ghcr.io/acme/api:1.2.0 +1]"
                ),
                ("service", "prod/api-svc [ClusterIP, ports=80, 443]"),
                ("configmap", "prod/app-config [3 keys]"),
                (
                    "secret",
                    "prod/db-creds [Opaque, keys: [API_TOKEN, DB_PASSWORD]]"
                ),
                ("clusterrole", "pod-reader [1 rule]"),
            ]
        );

        // Byte-exact spans for every document (exact concatenation reproduces all docs).
        assert!(manifests[found[0].bytes.clone()].starts_with("---\napiVersion: apps/v1\n"));
        assert!(manifests[found[0].bytes.clone()].contains("envoyproxy/envoy:v1.31"));
        assert!(!manifests[found[0].bytes.clone()].contains("kind: Service"));
        assert!(manifests[found[2].bytes.clone()].contains("still inside quoted scalar\""));
        assert!(manifests[found[3].bytes.clone()].contains("never_leak_value_999"));
        assert!(manifests[found[4].bytes.clone()].ends_with("verbs: [\"get\", \"list\"]\n"));
        let first_doc_start = manifests.find("---\n").unwrap();
        let rejoined: String = found.iter().map(|s| &manifests[s.bytes.clone()]).collect();
        assert_eq!(rejoined, &manifests[first_doc_start..]);

        // End-to-end Snapshot outline, byte reduction, and strict Secret non-leakage.
        let mut snap =
            crate::snapshot::Snapshot::from_text("k8s/manifests.yaml", manifests.to_owned());
        snap.index("k8s/manifests.yaml").unwrap();
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            page.contains("deployment prod/api [replicas=3, image=ghcr.io/acme/api:1.2.0 +1]\n"),
            "{page}"
        );
        assert!(
            page.contains("secret prod/db-creds [Opaque, keys: [API_TOKEN, DB_PASSWORD]]\n"),
            "{page}"
        );
        for forbidden in [
            "c3VwZXItc2VjcmV0LXBhc3N3b3Jk",
            "never_leak_value_999",
            "fake-inside-block",
            "not_a_doc",
        ] {
            assert!(!page.contains(forbidden), "leaked {forbidden} in:\n{page}");
            let matched = snap.page(forbidden, None, 40, 4096).unwrap().display();
            for s in &found {
                assert!(
                    !matched.contains(&s.name),
                    "secret/fake {forbidden} matched in:\n{matched}"
                );
            }
        }
        assert!(
            page.len() < manifests.len() / 2,
            "expected >50% outline reduction: outline={}B raw={}B",
            page.len(),
            manifests.len()
        );
    }

    #[test]
    fn config_outline_utf8_safety_and_yaml_fail_closed_fallbacks() {
        // 1. Non-compose YAML with `services:` lacking `image:`/`build:`/`ports:` fails closed
        //    to generic YAML sections.
        let generic_yaml = concat!(
            "app: demo\n",
            "services:\n",
            "  billing:\n",
            "    owner: finance\n",
            "    tier: gold\n",
            "  shipping:\n",
            "    owner: logistics\n",
            "    tier: silver\n",
            "  support:\n",
            "    owner: ops\n",
            "    tier: bronze\n",
        );
        let generic = sections("config/app.yaml", generic_yaml, &line_starts(generic_yaml));
        assert_section_invariants(generic_yaml, &generic);
        assert!(generic.iter().all(|s| s.kind != "service"), "{generic:?}");
        assert!(
            generic
                .iter()
                .any(|s| s.kind == "key" && s.name == "services")
        );

        // 2. Malformed unclosed quote in compose / k8s YAML fails closed to generic YAML.
        let broken_compose = concat!(
            "services:\n",
            "  web:\n",
            "    image: \"unclosed\n",
            "  db:\n",
            "    image: postgres:16\n",
        );
        let bc = sections(
            "docker-compose.yml",
            broken_compose,
            &line_starts(broken_compose),
        );
        assert_section_invariants(broken_compose, &bc);
        assert!(bc.iter().all(|s| s.kind != "service"), "{bc:?}");

        let broken_k8s = concat!(
            "---\n",
            "apiVersion: v1\n",
            "kind: ConfigMap\n",
            "metadata:\n",
            "  name: a\n",
            "data:\n",
            "  msg: \"unclosed\n",
            "---\n",
            "apiVersion: v1\n",
            "kind: Service\n",
            "metadata:\n",
            "  name: b\n",
        );
        let bk = sections("broken-k8s.yaml", broken_k8s, &line_starts(broken_k8s));
        assert_section_invariants(broken_k8s, &bk);
        assert!(
            bk.iter()
                .all(|s| !matches!(s.kind, "resource" | "configmap" | "service")),
            "{bk:?}"
        );

        // 3. Long multi-byte UTF-8 / emoji labels and HTML raw close never panic.
        let long_utf8 = "🚀日本語サービス名前テスト".repeat(6);
        let utf8_compose = format!(
            "services:\n  api:\n    image: registry.example.com/{long_utf8}:latest\n    ports:\n      - \"8080:8080\"\n  db:\n    image: postgres:16\n"
        );
        let uc = sections("compose.yml", &utf8_compose, &line_starts(&utf8_compose));
        assert_section_invariants(&utf8_compose, &uc);
        assert_eq!(uc.len(), 2);
        assert!(uc[0].name.ends_with(']'), "{}", uc[0].name);

        let utf8_html = concat!(
            "<html>\n",
            "  <head>\n",
            "    <script>const x = \"</abc🚀>\";</script>\n",
            "  </head>\n",
            "  <body>\n",
            "    <main id=\"app\"><p>hello</p></main>\n",
            "  </body>\n",
            "</html>\n",
        );
        let uh = sections("index.html", utf8_html, &line_starts(utf8_html));
        assert_section_invariants(utf8_html, &uh);
        assert!(!uh.is_empty());
    }

    /// A fake credential, split so source scans never see it whole.
    const LIVE: &str = concat!("sk", "_live_", "B1SECRETVALUE");
    const TOKEN_KEY: &str = concat!("API", "_TOKEN");

    /// Everything an outline row can show: names and signatures.
    fn shown(file: &str, text: &str) -> String {
        let secs = sections(file, text, &line_starts(text));
        assert_section_invariants(text, &secs);
        let mut last_end = 0;
        for s in secs.iter().filter(|s| s.kind != "section") {
            assert!(s.bytes.start >= last_end, "overlap: {secs:?}");
            last_end = s.bytes.end;
        }
        secs.iter()
            .map(|s| format!("{} | {}\n", s.name, &text[s.signature_start..s.header_end]))
            .collect()
    }

    #[test]
    fn k8s_secret_values_never_reach_yaml_outlines() {
        let head = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\ntype: Opaque\n";
        let inline = format!("{head}stringData: {{{TOKEN_KEY}: \"{LIVE}\"}}\n");
        let mut block = format!("{head}stringData:\n");
        for i in 0..6 {
            block.push_str(&format!("  K{i}: |\n    {LIVE}{i}\n"));
        }
        let no_metadata = format!(
            "apiVersion: v1\nkind: List\nitems: []\n---\nstringData:\n  {TOKEN_KEY}: \"{LIVE}\"\napiVersion: v1\nkind: Secret\n"
        );
        let next_line_kind = format!(
            "apiVersion: v1\nkind:\n  Secret\nmetadata:\n  name: s\nother: {{a: \"{LIVE}\"}}\n"
        );
        let flow = format!("{{\"kind\":\"Secret\",\"stringData\":{{\"pw\":\"{LIVE}\"}}}}");
        let one_key = format!("{}: {LIVE}\n", concat!("pass", "word"));
        for text in [inline, block, no_metadata, next_line_kind, flow, one_key] {
            let out = shown("secret.yaml", &text);
            assert!(!out.contains(LIVE), "leaked:\n{out}\nfrom:\n{text}");
            assert!(!out.is_empty(), "{text}");
        }
        // Control: an ordinary ConfigMap keeps its signatures.
        let cm = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\nimmutable: true\n";
        let out = shown("cm.yaml", cm);
        assert!(
            out.contains("kind: ConfigMap") && out.contains("immutable: true"),
            "{out}"
        );
        // A benign one-key file still falls back to ordinary text pages.
        assert!(sections("a.yaml", "name: x\n", &line_starts("name: x\n")).is_empty());
    }

    #[test]
    fn compose_extension_fields_and_anchored_services_hide_values() {
        let dsn = format!("postgres://u:{}@h/db", concat!("PA", "SS"));
        let text = format!(
            "version: \"3\"\nx-env: {{{TOKEN_KEY}: {LIVE}}}\nx-api-key: \"{LIVE}\"\nx-dsn: \"{dsn}\"\nservices:\n  web:\n    image: nginx\n"
        );
        let out = shown("docker-compose.yml", &text);
        assert!(!out.contains(LIVE) && !out.contains(&dsn), "{out}");
        assert!(
            out.contains("version: \"3\"") && out.contains("image=nginx"),
            "{out}"
        );

        let mut anchored = "services: &svc\n  web:\n    image: nginx\nsecrets:\n".to_owned();
        for i in 0..6 {
            anchored.push_str(&format!("  s{i}: |\n    {LIVE}{i}\n"));
        }
        let out = shown("docker-compose.yml", &anchored);
        assert!(!out.contains(LIVE), "{out}");
        assert!(out.contains("service.web [image=nginx]"), "{out}");
    }

    #[test]
    fn yaml_block_scalars_with_properties_stay_opaque() {
        let doc = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\nspec:\n  template:\n    spec:\n      containers:\n        - name: app\n          image: real:1\n          command: &script |\n            image: fake:2\n          args: !!str |\n            image: fake:3\n";
        let text = format!("{doc}---\n{}", doc.replace("web", "api"));
        let out = shown("k8s.yaml", &text);
        assert!(out.starts_with("web [image=real:1] | "), "{out}");
        assert!(!out.contains("fake"), "{out}");
        assert!(
            yaml_is_block_scalar_indicator("&a |-") && yaml_is_block_scalar_indicator("!!str >")
        );
        assert!(!yaml_is_block_scalar_indicator("&a value"));
    }

    #[test]
    fn yaml_quoted_scalar_opening_on_next_line_hides_its_separator() {
        let text = "a: 1\nnote:\n  \"line one\n---\n  still\"\nb: 2\n";
        assert_eq!(split_yaml_docs(text, &line_starts(text)), vec![(0, 6)]);
        // Control: a real separator still splits.
        let two = "a: 1\nnote: \"x\"\n---\nb: 2\n";
        assert_eq!(split_yaml_docs(two, &line_starts(two)).len(), 2);
    }

    #[test]
    fn k8s_flow_metadata_and_data_keep_names_and_key_counts() {
        let text = "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: cfg, namespace: prod}\ndata: {a: \"1\", \"b\": \"2\"}\n---\napiVersion: v1\nkind: Service\nmetadata:\n  name: svc\nspec:\n  type: ClusterIP\n";
        let out = shown("k8s.yaml", text);
        assert!(out.contains("prod/cfg [2 keys] | "), "{out}");
        assert!(out.contains("svc [ClusterIP] | "), "{out}");
    }

    #[test]
    fn compose_flow_ports_split_only_at_top_level() {
        let text = "services:\n  web:\n    image: nginx\n    ports: [{target: 80, published: 8080}, \"9000:9000\"]\n  db:\n    image: pg\n";
        let out = shown("docker-compose.yml", text);
        assert!(out.contains("ports=8080:80, 9000:9000]"), "{out}");
    }

    #[test]
    fn compose_anchored_flow_build_and_credential_urls_never_leak() {
        let tok = concat!("tok_", "99A_SECRET");
        let pw = concat!("pw_", "99B_SECRET");
        let git_url = format!("https://u:{}@git.io/r.git", pw);
        let img_url = format!("https://u:{}@reg.io/app:1", pw);
        let text = format!(
            "services:\n  api:\n    build: &b {{ args: {{ NPM: {tok} }} }}\n  git_svc:\n    build: {git_url}\n  ctx_svc:\n    build:\n      context: {git_url}\n      dockerfile: Dockerfile.prod\n  img_svc:\n    image: {img_url}\n  ok:\n    build: ./services/ok\n    image: nginx:1.25\n"
        );
        let out = shown("compose.yml", &text);
        for forbidden in [tok, pw, &git_url, &img_url] {
            assert!(!out.contains(forbidden), "leaked {forbidden:?}:\n{out}");
        }
        assert!(
            out.contains("service.ctx_svc [build=Dockerfile.prod]"),
            "{out}"
        );
        assert!(out.contains("service.ok [image=nginx:1.25]"), "{out}");
    }

    #[test]
    fn yaml_secret_evasions_flow_values_and_text_page_fallback_redact() {
        let flow_pass = concat!("RAW_FLOW_", "PASS_F1");
        let live_key = concat!("sk", "_live_", "99X1234567890ABCDEF");

        // 1. Alias kind, tagged next-line kind, tagged key, escaped key, and BOM + tagged data.
        let alias_doc = format!(
            "x-k: &k Secret\napiVersion: v1\nkind: *k\nmetadata:\n  name: s1\nother: {flow_pass}\n"
        );
        let tagged_next = format!(
            "apiVersion: v1\nkind:\n  !!str \"Secret\"\nmetadata:\n  name: s2\nother: {flow_pass}\n"
        );
        let tagged_key = format!(
            "apiVersion: v1\n!!str kind: Secret\nmetadata:\n  name: s3\n!<tag:yaml.org,2002:str> stringData:\n  k: {flow_pass}\nother: {flow_pass}\n"
        );
        let escaped_key = format!(
            "apiVersion: v1\n\"ki\\u006ed\": Secret\nmetadata:\n  name: s4\nother: {flow_pass}\n"
        );
        let bom_secret = format!(
            "\u{feff}kind: Secret\napiVersion: v1\nmetadata:\n  name: s5\n!<tag:yaml.org,2002:str> data: &d\n  k: {flow_pass}\nother: {flow_pass}\n"
        );
        for doc in [alias_doc, tagged_next, tagged_key, escaped_key, bom_secret] {
            let out = shown("secret.yaml", &doc);
            assert!(!out.contains(flow_pass), "leaked:\n{out}\nfrom:\n{doc}");
            assert!(!out.is_empty(), "{doc}");
        }

        // 2. Flow mapping value on a non-credential key (`x-env: { ... }`) in generic YAML.
        let flow_val = format!(
            "name: app\nx-env: {{ DB_PASS: \"{flow_pass}\", STRIPE_KEY: \"{live_key}\" }}\n"
        );
        let out = shown("config.yaml", &flow_val);
        assert!(
            !out.contains(flow_pass) && !out.contains(live_key),
            "leaked flow value:\n{out}"
        );

        // 3. 1-service compose override (>80 lines, no `version:`) falling back to text pages.
        let mut override_yml =
            String::from("services:\n  app:\n    image: nginx\n    environment:\n");
        for i in 0..76 {
            override_yml.push_str(&format!("      - ITEM_{i}=val_{i}\n"));
        }
        override_yml.push_str(&format!("      - STRIPE_LIVE_KEY={live_key}\n"));
        override_yml.push_str("      - TAIL=ok\n");
        let out = shown("docker-compose.override.yaml", &override_yml);
        assert!(
            !out.contains(live_key) && !out.contains("STRIPE_LIVE_KEY"),
            "leaked on text-page fallback:\n{out}"
        );
        assert!(out.contains("lines-1 | services:"), "{out}");
        assert!(out.contains("lines-81 | \n"), "{out}");
    }

    #[test]
    fn yaml_multi_doc_preserves_inline_document_on_separator_line() {
        let leak = concat!("INLINE_", "SECRET_5A");
        let text = format!(
            "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cfg\ndata:\n  a: \"1\"\n  b: \"2\"\n--- {{apiVersion: v1, kind: Secret, metadata: {{name: inline-sec}}, stringData: {{pw: \"{leak}\"}}}}\n---\napiVersion: v1\nkind: Service\nmetadata:\n  name: svc\nspec:\n  type: ClusterIP\n  ports:\n    - port: 80\n"
        );
        let ls = line_starts(&text);
        let docs = split_yaml_docs(&text, &ls);
        assert_eq!(
            docs.len(),
            3,
            "inline doc on `--- ` must not be dropped: {docs:?}"
        );
        assert_eq!(docs[1], (7, 8));
        let secs = sections("multi.yaml", &text, &ls);
        assert_section_invariants(&text, &secs);
        assert_eq!(secs.len(), 3, "{secs:?}");
        let out = shown("multi.yaml", &text);
        assert!(!out.contains(leak), "inline Secret leaked:\n{out}");
        // Comment-only `--- # comment` is still not treated as standalone content.
        let commented = "a: 1\n--- # just a comment\n---\nb: 2\n";
        assert_eq!(split_yaml_docs(commented, &line_starts(commented)).len(), 2);
    }

    #[test]
    fn yaml_explicit_question_key_escaped_data_and_flow_secret_do_not_leak() {
        let q_leak = concat!("RAW_EXPLICIT_", "Q_LEAK");
        let flow_leak = concat!("RAW_FLOW_", "VAL_992817");

        // 3(a): Explicit `? kind\n: Secret` with `"da\x74a":` >= 10 lines must neither leak
        // `other:` nor expand escaped `"da\x74a"` children.
        let mut explicit_q = format!(
            "apiVersion: v1\n? kind\n: Secret\nmetadata:\n  name: prod-db\nother: {q_leak}\n\"da\\x74a\":\n"
        );
        for i in 0..10 {
            explicit_q.push_str(&format!("  master_entry_{i}:\n    nested: {q_leak}_{i}\n"));
        }
        let out = shown("secret.yaml", &explicit_q);
        assert!(!out.contains(q_leak), "leaked explicit ? Secret:\n{out}");
        assert!(
            !out.contains("master_entry_"),
            "expanded escaped data children:\n{out}"
        );

        // Even without `kind: Secret`, an escaped double-quoted key (`"da\x74a":`) must not
        // expand children or leak inline values.
        let mut escaped_only = String::from("name: app\n\"da\\x74a\":\n");
        for i in 0..10 {
            escaped_only.push_str(&format!("  child_{i}:\n    val: {q_leak}_{i}\n"));
        }
        let out = shown("generic.yaml", &escaped_only);
        assert!(
            !out.contains("child_0") && !out.contains(q_leak),
            "expanded escaped double-quoted key:\n{out}"
        );

        // 3(b): >80-line flow Secret with `kind:\n  Secret,` hides text-page fallback headers.
        let mut flow_secret = String::from("{\n  apiVersion: v1,\n  kind:\n    Secret,\n");
        for i in 0..76 {
            flow_secret.push_str(&format!("  item_{i}: val_{i},\n"));
        }
        flow_secret.push_str(&format!("  db_raw_entry: {flow_leak}\n}}\n"));
        let out = shown("flow-secret.yaml", &flow_secret);
        assert!(
            !out.contains(flow_leak) && !out.contains("db_raw_entry"),
            "leaked flow Secret on text-page fallback:\n{out}"
        );
    }

    #[test]
    fn yaml_compose_override_text_page_hides_pem_body_and_signing_key_mapping() {
        let pem_begin = concat!("-----BEGIN RSA ", "PRIVATE KEY-----");
        let pem_body = concat!("MIIEowIBAAKCAQEA", "99887766554433221100");
        let pem_end = concat!("-----END RSA ", "PRIVATE KEY-----");
        let sign_key = concat!("SIGNING_", "KEY");
        let sign_val = concat!("super_raw_", "val_8812");

        // 4(a): 82-line 1-service compose override with PEM body landing on page 2 (L81).
        let mut pem_yml = String::from("services:\n  app:\n    image: nginx\n    environment:\n");
        for i in 0..74 {
            pem_yml.push_str(&format!("      ITEM_{i}: val_{i}\n"));
        }
        pem_yml.push_str(&format!(
            "      TLS_PRIV_KEY: |\n        {pem_begin}\n        {pem_body}\n        {pem_end}\n"
        ));
        let out = shown("docker-compose.override.yaml", &pem_yml);
        assert!(!out.contains(pem_body), "leaked PEM body on L81:\n{out}");
        assert!(out.contains("lines-1 | services:"), "{out}");
        assert!(out.contains("lines-81 | \n"), "{out}");

        // 4(b): 82-line 1-service compose override with `SIGNING_KEY:` mapping on page 2 (L81).
        let mut sign_yml = String::from("services:\n  app:\n    image: nginx\n    environment:\n");
        for i in 0..76 {
            sign_yml.push_str(&format!("      ITEM_{i}: val_{i}\n"));
        }
        sign_yml.push_str(&format!("      {sign_key}: {sign_val}\n      TAIL: ok\n"));
        let out = shown("docker-compose.override.yaml", &sign_yml);
        assert!(
            !out.contains(sign_val) && !out.contains(sign_key),
            "leaked SIGNING_KEY on L81:\n{out}"
        );
        assert!(out.contains("lines-81 | \n"), "{out}");

        // 4(c): Next-line block scalar (`BLOB:\n  |`) and sensitive ancestor (`auth:`) across L81.
        let mut next_block =
            String::from("services:\n  app:\n    image: nginx\n    environment:\n");
        for i in 0..74 {
            next_block.push_str(&format!("      ITEM_{i}: val_{i}\n"));
        }
        next_block.push_str(&format!(
            "      BLOB:\n        |\n        {pem_body}\n        tail\n"
        ));
        let out = shown("docker-compose.override.yaml", &next_block);
        assert!(!out.contains(pem_body), "leaked next-line block:\n{out}");
        assert!(out.contains("lines-81 | \n"), "{out}");

        let mut anc_yml = String::from("services:\n  app:\n    image: nginx\n    auth:\n");
        for i in 0..76 {
            anc_yml.push_str(&format!("      entry_{i}: val_{i}\n"));
        }
        anc_yml.push_str(&format!("      value: {sign_val}\n      tail: ok\n"));
        let out = shown("docker-compose.override.yaml", &anc_yml);
        assert!(
            !out.contains(sign_val),
            "leaked under sensitive ancestor:\n{out}"
        );
        assert!(out.contains("lines-81 | \n"), "{out}");

        // 4(d): Benign mapping keys remain visible.
        let benign = "version: \"3\"\nname: demo\nservice: api\nimage: nginx:1.25\nreplicas: 3\nports: 8080\n";
        let out = shown("benign.yaml", benign);
        for expected in [
            "version: \"3\"",
            "name: demo",
            "service: api",
            "image: nginx:1.25",
            "replicas: 3",
            "ports: 8080",
        ] {
            assert!(out.contains(expected), "lost benign {expected:?}:\n{out}");
        }
    }

    #[test]
    fn yaml_multiline_escaped_key_flow_colon_and_col0_block_do_not_leak() {
        let leak_a = concat!("RAW_ML_ESC_", "VAL_A");
        let leak_b = concat!("RAW_FLOW_COLON_", "VAL_B");
        let leak_c = concat!("RAW_FLOW_TAIL_", "VAL_C");
        let pem_begin = concat!("-----BEGIN ", "PRIVATE KEY-----");
        let pem_body = concat!("MIIEvQIBADANBgkq", "hkiG9w0BAQEFAASCBK");
        let pem_end = concat!("-----END ", "PRIVATE KEY-----");

        // 5(a): Multiline escaped `"` key `"ki\\\nnd": Secret`.
        let ml_esc = format!(
            "apiVersion: v1\n\"ki\\\nnd\": Secret\nmetadata:\n  name: sec\nother: {leak_a}\n"
        );
        let out = shown("secret.yaml", &ml_esc);
        assert!(
            !out.contains(leak_a),
            "leaked multiline escaped key:\n{out}"
        );

        // 5(b): Flow `items: [{\n "kind"\n :"Secret"\n}]` without space after `:`.
        let flow_colon = format!(
            "apiVersion: v1\nkind: List\nitems: [{{\n  \"kind\"\n  :\"Secret\"\n}}]\nother: {leak_b}\n"
        );
        let out = shown("list-colon.yaml", &flow_colon);
        assert!(
            !out.contains(leak_b),
            "leaked JSON-style flow colon:\n{out}"
        );

        // 5(c): `items: [{ apiVersion: v1, kind:\n Secret }]` (and no-comma `items: [{ kind:\n Secret }]`).
        for yaml in [
            format!(
                "apiVersion: v1\nkind: List\nitems: [{{ apiVersion: v1, kind:\n  Secret }}]\nother: {leak_c}\n"
            ),
            format!(
                "apiVersion: v1\nkind: List\nitems: [{{ kind:\n  Secret }}]\nother: {leak_c}\n"
            ),
        ] {
            let out = shown("list-tail.yaml", &yaml);
            assert!(!out.contains(leak_c), "leaked flow tail kind:\n{out}");
        }

        // 5(d): 82-line col-0 top-level `|` (`---\n|\n...` and `--- |\n...`) hides page-2 PEM body.
        for header in ["---\n|\n", "--- |\n"] {
            let mut doc = format!("{header}{pem_begin}\n");
            let pad = if header == "---\n|\n" { 77 } else { 78 };
            for i in 0..pad {
                doc.push_str(&format!("LINE_{i}_PADDING\n"));
            }
            doc.push_str(&format!("{pem_body}\n{pem_end}\n"));
            let out = shown("key.yaml", &doc);
            assert!(!out.contains(pem_body), "leaked col-0 block PEM:\n{out}");
            assert!(
                out.contains("lines-81 | \n"),
                "missing hidden page 2:\n{out}"
            );
        }

        // Benign control: non-Secret List with flow items keeps top-level mapping signatures.
        let benign = "apiVersion: v1\nkind: List\nitems: [{ apiVersion: v1, kind: ConfigMap }]\nlabel: demo\n";
        let out = shown("benign-list.yaml", benign);
        assert!(out.contains("kind: List"), "lost benign kind:\n{out}");
        assert!(out.contains("label: demo"), "lost benign label:\n{out}");
    }

    /// The outline a reader sees for `text`, text pages included.
    fn outline_page(file: &str, text: &str) -> String {
        let mut snap = crate::snapshot::Snapshot::from_text(file, text.to_owned());
        snap.index(file).unwrap();
        snap.page("", None, 400, 1 << 20).unwrap().display()
    }

    #[test]
    fn assignment_outlines_hide_credential_values_like_yaml() {
        let pass = concat!("Zq9xK2", "mW7pL4");
        let token = concat!("gh", "p_", "mYbMOCjhPQfIpGuLh", "bJrKCdAVItnFFNRPFVw");
        let tfvars =
            format!("db_password = \"{pass}\"\nrelease = \"{token}\"\nregion = \"us-east-1\"\n");
        let tf = format!(
            "locals {{\n  db_password = \"{pass}\"\n  bucket = \"logs\"\n}}\n\nresource \"a\" \"b\" {{}}\n"
        );
        let json = format!(
            "{{\n  \"password\": \"{pass}\",\n  \"release\": \"{token}\",\n  \"region\": \"us-east-1\"\n}}\n"
        );
        let inline = format!(
            "locals {{\n  conn = {{ url = \"x\", pw = \"{pass}\" }}\n  tags = {{ env = \"prod\" }}\n}}\n"
        );
        let lone = format!(
            "locals {{ release = \"{token}\" }}\n\ninclude \"root\" {{\n  path = find_in_parent_folders()\n}}\n"
        );
        let nix = format!(
            "{{\n  password = \"{pass}\";\n  release = \"{token}\";\n  region = \"us-east-1\";\n}}\n"
        );
        for (file, text, kept) in [
            ("terragrunt.hcl", &tfvars, "us-east-1"),
            ("terragrunt.hcl", &tf, "\"logs\""),
            // `.tf` takes the Tree-sitter outline, which follows the same rule, also
            // for a key inside an inline object.
            ("main.tf", &tf, "\"logs\""),
            ("main.tf", &inline, "env = \"prod\""),
            ("terragrunt.hcl", &lone, "find_in_parent_folders()"),
            ("settings.json", &json, "us-east-1"),
            ("default.nix", &nix, "us-east-1"),
        ] {
            let page = outline_page(file, text);
            assert!(!page.contains(pass), "{file} shows a password:\n{page}");
            assert!(!page.contains(token), "{file} shows a token:\n{page}");
            assert!(page.contains(kept), "{file} hides a plain value:\n{page}");
        }
        // `.tfvars` is keys-only (like `.env*`): ZERO value bytes ever printed.
        let tfvars_page = outline_page("prod.tfvars", &tfvars);
        assert!(
            !tfvars_page.contains(pass)
                && !tfvars_page.contains(token)
                && !tfvars_page.contains("us-east-1"),
            "prod.tfvars leaked a value:\n{tfvars_page}"
        );
        assert!(
            tfvars_page.contains("var db_password\n")
                && tfvars_page.contains("var release\n")
                && tfvars_page.contains("var region\n"),
            "{tfvars_page}"
        );
    }

    #[test]
    fn plain_text_pages_drop_a_first_line_that_could_show_a_credential() {
        let token = concat!("gh", "p_", "mYbMOCjhPQfIpGuLh", "bJrKCdAVItnFFNRPFVw");
        let pass = concat!("Zq9xK2", "mW7pL4");
        for (file, text) in [
            (".env", format!("API_TOKEN={token}\n")),
            ("env.txt", format!("API_TOKEN={token}\nREGION=us\n")),
            ("server.conf", format!("db_password={pass}\nport=8080\n")),
            ("notes.txt", format!("release {token}\nmore\n")),
        ] {
            let page = outline_page(file, &text);
            assert!(page.contains("lines-1"), "{file}:\n{page}");
            assert!(
                !page.contains(token) && !page.contains(pass),
                "{file}:\n{page}"
            );
        }
        // Prose that only mentions a credential keeps its label.
        for label in [
            "Deploy checklist",
            "Tokenizer benchmark notes",
            "Password reset flow: steps",
        ] {
            let page = outline_page("notes.txt", &format!("{label}\nmore\n"));
            assert!(page.contains(label), "{page}");
        }
        // A page that starts inside a private key leaves its first line out too.
        let body = "MIIEowIBAAKCAQEAu1SU1LfVLPHCozMxH2Mo4lgOEePzNm0tRgeLezV6ffAt0gun";
        let key = format!(
            "{}\n{}\n-----END RSA PRIVATE KEY-----\n",
            concat!("-----BEGIN RSA ", "PRIVATE KEY-----"),
            [body; 4].join("\n"),
        );
        let text = format!("{}{key}", "note\n".repeat(79));
        let page = outline_page("handover.txt", &text);
        assert!(page.contains("lines-81") && !page.contains(body), "{page}");
    }

    #[test]
    fn make_just_and_xml_outlines_hide_credential_values() {
        let pass = concat!("Zq9xK2", "mW7pL4");
        let make = format!("DB_PASSWORD := {pass}\n\nbuild:\n\techo hi\n\ntest:\n\techo t\n");
        let just =
            format!("db_password := \"{pass}\"\n\nbuild:\n    echo hi\n\ntest:\n    echo t\n");
        let xml = format!(
            "<config>\n  <db password=\"{pass}\" host=\"h\"/>\n  <cache size=\"64\"/>\n</config>\n"
        );
        for (file, text, kept) in [
            ("Makefile", &make, "build"),
            ("justfile", &just, "build"),
            ("app.xml", &xml, "size=\"64\""),
        ] {
            let page = outline_page(file, text);
            assert!(!page.contains(pass), "{file} shows a password:\n{page}");
            assert!(page.contains(kept), "{file} hides a plain value:\n{page}");
        }
    }

    #[test]
    fn workflow_step_labels_with_secrets_fall_back_to_their_ordinal() {
        let token = concat!("gh", "p_", "mYbMOCjhPQfIpGuLh", "bJrKCdAVItnFFNRPFVw");
        let password = concat!("Zq9xK2", "mW7pL4");
        let header = concat!("9f86d081884c7d65", "9a2feaa0c55ad015");
        let clone = format!("https://bot:{}@github.com/acme/private-repo", password);
        let auth = format!("Authorization: token {}", header);
        let wf = [
            "name: ci",
            "on: [push]",
            "jobs:",
            "  build:",
            "    runs-on: ubuntu-latest",
            "    steps:",
            "      - uses: actions/checkout@v4",
            &format!("      - run: git clone {clone}"),
            "      - run: |",
            &format!("          echo {token} | docker login ghcr.io -u bot --password-stdin"),
            "          make build",
            &format!("      - run: curl -H \"{auth}\" https://api.github.com/user"),
            &format!("      - name: Login with {token}"),
            "        run: make login",
            "      - name: Create GitHub App token",
            "        uses: actions/create-github-app-token@v1",
            "      - uses: aws-actions/configure-aws-credentials@v4",
            "      - run: echo \"${{ secrets.DEPLOY_TOKEN }}\" | docker login -u bot --password-stdin",
            "",
        ]
        .join("\n");
        let file = ".github/workflows/ci.yml";
        let found = sections(file, &wf, &line_starts(&wf));
        assert_section_invariants(&wf, &found);
        let steps: Vec<&str> = found
            .iter()
            .filter(|s| s.kind == "step")
            .map(|s| s.name.as_str())
            .collect();
        let page = outline_page(file, &wf);
        for secret in [token, password, header] {
            assert!(!steps.iter().any(|s| s.contains(secret)), "{steps:?}");
            assert!(!page.contains(secret), "leaked {secret:?}:\n{page}");
        }
        assert_eq!(
            steps[..7],
            [
                "actions/checkout@v4",
                "step-2",
                "step-3",
                "step-4",
                "step-5",
                "Create GitHub App token",
                "aws-actions/configure-aws-credentials@v4",
            ]
        );
        // A secret reference is no secret, so that label stays.
        assert!(
            steps[7].starts_with("run: echo \"${{ secrets.DEPLOY_TOKEN }}\""),
            "{steps:?}"
        );
    }

    #[test]
    fn camel_case_credential_keys_hide_their_values() {
        let leak = concat!("LEAK_", "CAMEL_77");
        let mut text = String::new();
        for key in [
            "masterKey",
            "erlangCookie",
            "signingKey",
            "replicaSetKey",
            "encryptionKey",
            "licenseKey",
            "sessionKey",
            "hmacKey",
            "HMACKey",
            "aes256Key",
            "tlsCert",
            "passcode",
            "rootPw",
            "admin_pw",
        ] {
            text.push_str(&format!("{key}: {leak}\n"));
        }
        let controls = [
            "replicaCount: 3",
            "imageTag: v1",
            "keyboardLayout: us",
            "monkey: banana",
            "turkey: gobble",
            "hotkeys: enabled",
            "hotKeys: on",
            "keyspace: users",
            "passthrough: true",
        ];
        for control in controls {
            text.push_str(control);
            text.push('\n');
        }
        let out = shown("values.yaml", &text);
        assert!(!out.contains(leak), "leaked a camelCase credential:\n{out}");
        for control in controls {
            assert!(out.contains(control), "hid {control:?}:\n{out}");
        }
        // Nested keys follow the same rule.
        let mut nested = String::from("meilisearch:\n");
        for i in 0..6 {
            nested.push_str(&format!("  extra{i}:\n    a: {i}\n"));
        }
        nested.push_str(&format!("  masterKey: {leak}\n  replicaCount: 2\n"));
        let out = shown("values.yaml", &nested);
        assert!(!out.contains(leak), "leaked a nested camelCase key:\n{out}");
    }

    #[test]
    fn text_pages_hide_untracked_block_and_plain_scalar_bodies() {
        let begin = concat!("-----BEGIN ", "PRIVATE KEY-----");
        let end = concat!("-----END ", "PRIVATE KEY-----");
        let body = concat!("MIIEvQIBADANBgkqhkiG9w0BAQEF", "AASC");
        let cases = [
            (format!(": |\n  {begin}"), "  "),
            (format!("[a, b]: |\n  {begin}"), "  "),
            (format!("- [a, b]: >-\n    {begin}"), "    "),
            (format!("blob: {begin}"), "  "),
            (format!("blob:\n  {begin}"), "  "),
            (format!("-\n  {begin}"), "  "),
        ];
        for (head, indent) in cases {
            let mut doc = format!("{head}\n");
            for i in 0..120 {
                doc.push_str(&format!("{indent}{body}{i:04}\n"));
            }
            doc.push_str(&format!("{indent}{end}\n"));
            let page = outline_page("key.yaml", &doc);
            assert!(
                !page.contains(body),
                "leaked a key body:\n{page}\nfrom {head:?}"
            );
            assert!(page.contains("lines-81"), "{page}");
        }
        // Control: a page that starts after a multi-line plain scalar ends keeps its
        // first line.
        let mut items = String::from("- password: x\n- first\n  continued\n");
        for i in 3..120 {
            items.push_str(&format!("- item {i}\n"));
        }
        let page = outline_page("items.yaml", &items);
        assert!(page.contains("lines-81  - item 80"), "{page}");
    }

    #[test]
    fn starlark_bazel_and_buck2_outlines_extract_loads_defs_targets_and_exact_spans() {
        let build = concat!(
            "# Top-level build file\n",
            "load(\"@rules_rust//rust:defs.bzl\", \"rust_library\", \"rust_test\")\n",
            "load(\"@rules_python//python:defs.bzl\", \"py_test\")\n",
            "load(\n",
            "    \"@rules_go//go:def.bzl\",\n",
            "    \"go_library\",\n",
            ")\n\n",
            "package(default_visibility = [\"//visibility:public\"])\n",
            "exports_files([\"README.md\", \"LICENSE\"])\n\n",
            "rust_library(\n",
            "    name = \"core\",\n",
            "    srcs = glob([\"src/**/*.rs\"]),\n",
            "    crate_features = [\"serde\"], # inline comment with )\n",
            "    deps = [\n",
            "        \"//crates/util\",\n",
            "    ],\n",
            ")\n\n",
            "py_test(\n",
            "    name = 'checkout_test',\n",
            "    srcs = [\"checkout_test.py\"],\n",
            "    data = [r\"fixtures/raw\\\"quote\"],\n",
            ")\n\n",
            "go_library(\n",
            "    name = \"api\",\n",
            "    srcs = [\"api.go\"],\n",
            ")\n",
        );
        for path in ["BUILD", "BUILD.bazel", "BUCK"] {
            let found = sections(path, build, &line_starts(build));
            assert_section_invariants(build, &found);
            let summary: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                summary,
                [
                    ("import", "import"),
                    ("import", "import"),
                    ("import", "import"),
                    ("rule", "package"),
                    ("rule", "exports_files"),
                    ("target", "core"),
                    ("target", "checkout_test"),
                    ("target", "api"),
                ],
                "{path}"
            );
            assert_eq!(
                &build[found[5].bytes.clone()],
                concat!(
                    "rust_library(\n",
                    "    name = \"core\",\n",
                    "    srcs = glob([\"src/**/*.rs\"]),\n",
                    "    crate_features = [\"serde\"], # inline comment with )\n",
                    "    deps = [\n",
                    "        \"//crates/util\",\n",
                    "    ],\n",
                    ")\n",
                )
            );
            assert_eq!(
                &build[found[5].signature_start..found[5].header_end],
                "rust_library"
            );
        }

        // MODULE.bazel + WORKSPACE.bazel dependency calls.
        let module = concat!(
            "module(\n",
            "    name = \"acme\",\n",
            "    version = \"1.0.0\",\n",
            ")\n\n",
            "bazel_dep(name = \"rules_rust\", version = \"0.56.0\")\n",
            "bazel_dep(name = \"rules_python\", version = \"1.0.0\")\n",
            "rust = use_extension(\"@rules_rust//rust:extensions.bzl\", \"rust\")\n",
        );
        let mod_secs = sections("MODULE.bazel", module, &line_starts(module));
        assert_section_invariants(module, &mod_secs);
        assert_eq!(
            mod_secs
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("target", "acme"),
                ("dep", "rules_rust"),
                ("dep", "rules_python"),
                ("dep", "rust"),
            ]
        );

        // `.bzl` macro/function definitions with triple-quoted docstrings containing
        // column-0 text, multi-line params, and rule assignments.
        let bzl = concat!(
            "load(\"@bazel_skylib//lib:paths.bzl\", \"paths\")\n\n",
            "def rust_service(\n",
            "    name,\n",
            "    srcs,\n",
            "    deps = [],\n",
            "):\n",
            "    \"\"\"Builds a service binary.\n",
            "Unindented docstring line should not break def!\n",
            "    \"\"\"\n",
            "    native.rust_binary(\n",
            "        name = name,\n",
            "        srcs = srcs,\n",
            "        deps = deps,\n",
            "    )\n\n",
            "# Next rule\n",
            "my_rule = rule(\n",
            "    implementation = _impl,\n",
            "    attrs = {},\n",
            ")\n",
        );
        let bzl_secs = sections("defs/rust.bzl", bzl, &line_starts(bzl));
        assert_section_invariants(bzl, &bzl_secs);
        assert_eq!(
            bzl_secs
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("import", "import"),
                ("function", "rust_service"),
                ("rule", "my_rule"),
            ]
        );
        assert!(bzl[bzl_secs[1].bytes.clone()].contains("native.rust_binary("));
        assert!(!bzl[bzl_secs[1].bytes.clone()].contains("# Next rule"));
        assert_eq!(
            &bzl[bzl_secs[2].bytes.clone()],
            "my_rule = rule(\n    implementation = _impl,\n    attrs = {},\n)\n"
        );

        // Sensitive signature values in Starlark are hidden.
        let token = concat!("gh", "p_", "mYbMOCjhPQfIpGuLh", "bJrKCdAVItnFFNRPFVw");
        let secret_bzl = format!(
            "genrule(name = \"fetch\", cmd = \"curl -H 'Bearer {token}' https://x\")\ngenrule(name = \"ok\", cmd = \"echo hi\")\n"
        );
        let page = outline_page("BUILD.bazel", &secret_bzl);
        assert!(!page.contains(token), "{page}");
        assert!(page.contains("target fetch\n"), "{page}");
        assert!(page.contains("echo hi"), "{page}");

        // Fail closed on unbalanced parens, unterminated triple strings, or <2 sections.
        let unclosed = "rust_library(\n    name = \"core\",\n";
        assert!(sections("BUILD.bazel", unclosed, &line_starts(unclosed)).is_empty());
        let bad_str = "load(\"a.bzl\", \"x\")\ndef f():\n    \"\"\"unterminated\n";
        assert!(sections("rules.bzl", bad_str, &line_starts(bad_str)).is_empty());
        let single = "package(default_visibility = [\"//visibility:public\"])\n";
        assert!(sections("BUILD", single, &line_starts(single)).is_empty());
    }

    #[test]
    fn cmake_outlines_directives_targets_tests_functions_macros_and_bracket_comments() {
        let secret = concat!("gh", "p_", "mYbMOCjhPQfIpGuLh", "bJrKCdAVItnFFNRPFVw");
        let cmake = format!(
            concat!(
                "#[=[\n",
                "  Fake project(ignored) and add_library(ignored) inside bracket comment!\n",
                "  Nested ]] does not close [=[!\n",
                "]=]\n",
                "cmake_minimum_required(VERSION 3.22)\n",
                "project(order_engine VERSION 1.4.0 LANGUAGES CXX)\n",
                "option(ENABLE_LTO \"Enable LTO\" ON)\n",
                "option(API_TOKEN \"Auth token\" \"{secret}\")\n\n",
                "find_package(Threads REQUIRED)\n",
                "find_package(OpenSSL 3.0 REQUIRED)\n",
                "include(GNUInstallDirs)\n\n",
                "add_subdirectory(crates/ffi)\n\n",
                "add_library(engine STATIC\n",
                "  src/engine.cpp\n",
                "  src/parser.cpp # comment with )\n",
                ")\n\n",
                "add_executable(cli src/main.cpp)\n",
                "add_custom_target(docs COMMAND doxygen \"Doxyfile (v2)\")\n\n",
                "if((BUILD_TESTING) AND (NOT SKIP_TESTS))\n",
                "  add_test(NAME engine_unit COMMAND cli --test)\n",
                "endif()\n\n",
                "function(register_module target_name)\n",
                "  add_library(${{target_name}} OBJECT src/a.cpp)\n",
                "endfunction()\n\n",
                "MACRO(ENABLE_WARNINGS target)\n",
                "  target_compile_options(${{target}} PRIVATE -Wall)\n",
                "ENDMACRO()\n",
            ),
            secret = secret
        );
        for file in ["CMakeLists.txt", "cmake/BuildHelpers.cmake"] {
            let found = sections(file, &cmake, &line_starts(&cmake));
            assert_section_invariants(&cmake, &found);
            let summary: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                summary,
                [
                    ("config", "cmake_minimum_required"),
                    ("project", "order_engine"),
                    ("option", "ENABLE_LTO"),
                    ("option", "API_TOKEN"),
                    ("import", "Threads"),
                    ("import", "OpenSSL"),
                    ("import", "GNUInstallDirs"),
                    ("module", "crates/ffi"),
                    ("target", "engine"),
                    ("target", "cli"),
                    ("target", "docs"),
                    ("test", "engine_unit"),
                    ("function", "register_module"),
                    ("macro", "ENABLE_WARNINGS"),
                ],
                "{file}"
            );
            // Exact byte spans for multi-line library, function, and macro blocks.
            assert_eq!(
                &cmake[found[8].bytes.clone()],
                "add_library(engine STATIC\n  src/engine.cpp\n  src/parser.cpp # comment with )\n)\n"
            );
            assert_eq!(
                &cmake[found[12].bytes.clone()],
                "function(register_module target_name)\n  add_library(${target_name} OBJECT src/a.cpp)\nendfunction()\n"
            );
            assert_eq!(
                &cmake[found[13].bytes.clone()],
                "MACRO(ENABLE_WARNINGS target)\n  target_compile_options(${target} PRIVATE -Wall)\nENDMACRO()\n"
            );
            // Secret value in option signature is hidden; benign option keeps signature.
            let page = outline_page(file, &cmake);
            assert!(!page.contains(secret), "{file} leaked secret:\n{page}");
            assert!(
                page.contains("option ENABLE_LTO  option(ENABLE_LTO \"Enable LTO\" ON)\n"),
                "{page}"
            );
            assert!(page.contains("option API_TOKEN\n"), "{page}");
            assert!(!page.contains("ignored"), "{page}");
        }

        // Fail closed on unclosed function, unclosed bracket comment, or unbalanced parens.
        let unclosed_fn = "project(a)\nfunction(foo)\n  message(STATUS hi)\n";
        assert!(sections("CMakeLists.txt", unclosed_fn, &line_starts(unclosed_fn)).is_empty());
        let unclosed_bc = "#[=[\nproject(a)\nadd_executable(b b.cpp)\n";
        assert!(sections("CMakeLists.txt", unclosed_bc, &line_starts(unclosed_bc)).is_empty());
        let bad_paren = "project(a)\nadd_executable(b b.cpp\n";
        assert!(sections("CMakeLists.txt", bad_paren, &line_starts(bad_paren)).is_empty());
    }

    #[test]
    fn json5_outlines_unquoted_keys_single_quotes_comments_and_trailing_commas() {
        let secret = concat!("Zq9xK2", "mW7pL4");
        let json5 = format!(
            concat!(
                "{{\n",
                "  // Line comment\n",
                "  unquoted: 'single-quoted value',\n",
                "  $hexVal: 0xDEADBEEF,\n",
                "  leadingDot: .5,\n",
                "  trailingDot: 5.,\n",
                "  positiveNum: +42,\n",
                "  inf: Infinity,\n",
                "  nanVal: -NaN,\n",
                "  multiline: 'line1\\\nline2',\n",
                "  api_password: '{secret}',\n",
                "  /* Multi-line nested object */\n",
                "  server: {{\n",
                "    host: '127.0.0.1',\n",
                "    port: 8080,\n",
                "  }},\n",
                "}}\n",
            ),
            secret = secret
        );
        let found = sections("config.json5", &json5, &line_starts(&json5));
        assert_section_invariants(&json5, &found);
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names,
            [
                ("key", "unquoted"),
                ("key", "$hexVal"),
                ("key", "leadingDot"),
                ("key", "trailingDot"),
                ("key", "positiveNum"),
                ("key", "inf"),
                ("key", "nanVal"),
                ("key", "multiline"),
                ("key", "api_password"),
                ("key", "server"),
            ]
        );
        // Secret hidden, benign single-quoted value visible, exact span preserved.
        let page = outline_page("config.json5", &json5);
        assert!(!page.contains(secret), "{page}");
        assert!(page.contains("'single-quoted value'"), "{page}");
        assert_eq!(
            &json5[found[9].bytes.clone()],
            "  server: {\n    host: '127.0.0.1',\n    port: 8080,\n  },\n"
        );

        // Strict `.json` still rejects JSON5 unquoted keys and single quotes!
        assert!(sections("strict.json", &json5, &line_starts(&json5)).is_empty());

        // JSON5 root array with unquoted keys and single-quoted labels.
        let arr = concat!(
            "[\n",
            "  {\n",
            "    name: 'alpha',\n",
            "    weight: +.5,\n",
            "  },\n",
            "  {\n",
            "    name: 'beta',\n",
            "    weight: 0x10,\n",
            "  },\n",
            "]\n",
        );
        let arr_secs = sections("rules.json5", arr, &line_starts(arr));
        assert_section_invariants(arr, &arr_secs);
        assert_eq!(
            arr_secs
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [("item", "alpha"), ("item", "beta")]
        );
    }

    #[test]
    fn plist_and_svg_outlines_preserve_exact_spans_and_hide_secrets() {
        let secret = concat!("Zq9xK2", "mW7pL4");
        let plist = format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\">\n",
                "<dict>\n",
                "  <key>Label</key>\n",
                "  <string>com.example.daemon</string>\n",
                "  <key>ProgramArguments</key>\n",
                "  <array>\n",
                "    <string>/usr/local/bin/daemon</string>\n",
                "    <string>--serve</string>\n",
                "  </array>\n",
                "  <key>API_TOKEN</key>\n",
                "  <string>{secret}</string>\n",
                "  <key>RunAtLoad</key>\n",
                "  <true/>\n",
                "</dict>\n",
                "</plist>\n",
            ),
            secret = secret
        );
        let plist_secs = sections("Info.plist", &plist, &line_starts(&plist));
        assert_section_invariants(&plist, &plist_secs);
        assert_eq!(
            plist_secs
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("key", "Label"),
                ("key", "ProgramArguments"),
                ("key", "API_TOKEN"),
                ("key", "RunAtLoad"),
            ]
        );
        assert_eq!(
            &plist[plist_secs[1].bytes.clone()],
            "  <key>ProgramArguments</key>\n  <array>\n    <string>/usr/local/bin/daemon</string>\n    <string>--serve</string>\n  </array>\n"
        );
        let plist_page = outline_page("Info.plist", &plist);
        assert!(!plist_page.contains(secret), "{plist_page}");
        assert!(
            plist_page.contains("<string>com.example.daemon</string>"),
            "{plist_page}"
        );
        assert!(plist_page.contains("key API_TOKEN\n"), "{plist_page}");

        // SVG with defs, labeled groups, and single-`<g>` wrapper.
        let svg = concat!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 800 400\">\n",
            "  <title>Architecture</title>\n",
            "  <defs>\n",
            "    <clipPath id=\"stage\"><rect x=\"0\" y=\"0\" width=\"800\" height=\"400\"/></clipPath>\n",
            "  </defs>\n",
            "  <g id=\"nodes\">\n",
            "    <rect id=\"box1\" x=\"10\" y=\"10\" width=\"100\" height=\"50\"/>\n",
            "    <rect id=\"box2\" x=\"150\" y=\"10\" width=\"100\" height=\"50\"/>\n",
            "  </g>\n",
            "</svg>\n",
        );
        let svg_secs = sections("diagram.svg", svg, &line_starts(svg));
        assert_section_invariants(svg, &svg_secs);
        assert_eq!(
            svg_secs
                .iter()
                .map(|s| (s.kind, s.name.as_str()))
                .collect::<Vec<_>>(),
            [
                ("element", "svg"),
                ("element", "title"),
                ("element", "defs"),
                ("element", "g:nodes"),
            ]
        );
        assert_eq!(
            &svg[svg_secs[3].bytes.clone()],
            "  <g id=\"nodes\">\n    <rect id=\"box1\" x=\"10\" y=\"10\" width=\"100\" height=\"50\"/>\n    <rect id=\"box2\" x=\"150\" y=\"10\" width=\"100\" height=\"50\"/>\n  </g>\n"
        );

        let wrapped_svg = concat!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\">\n",
            "  <g id=\"root\">\n",
            "    <g id=\"bg\">\n",
            "      <rect width=\"100\" height=\"100\"/>\n",
            "    </g>\n",
            "    <g id=\"fg\">\n",
            "      <circle r=\"20\"/>\n",
            "    </g>\n",
            "  </g>\n",
            "</svg>\n",
        );
        let wrapped_secs = sections("icon.svg", wrapped_svg, &line_starts(wrapped_svg));
        assert_section_invariants(wrapped_svg, &wrapped_secs);
        assert_eq!(
            wrapped_secs
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["svg", "g:root", "g:root.g:bg", "g:root.g:fg"]
        );
    }

    #[test]
    fn env_outlines_group_sections_and_never_leak_any_value() {
        let openai = concat!("sk-proj-", "secretvalue123456");
        let db_url = concat!("postgres://user:", "pass@host/db");
        let pem_body = concat!("MIIEvQIBADANBgkqhkiG9w0BAQEF", "AASCBK=");
        let plain_val = "us-east-1-production-canary";
        let commented_secret = concat!("old_secret_", "value_9999");

        let env = format!(
            concat!(
                "# Copy this file to .env.local\n\n",
                "# ============================\n",
                "# Database\n",
                "# ============================\n",
                "DATABASE_URL={db_url}\n",
                "DATABASE_POOL_SIZE=16\n\n",
                "# OpenAI & Auth\n",
                "# OLD_TOKEN={commented_secret}\n",
                "OPENAI_API_KEY={openai}\n",
                "export APP_REGION=\"{plain_val}\"\n",
                "TLS_PRIVATE_KEY=\"-----BEGIN PRIVATE KEY-----\n",
                "{pem_body}\n",
                "-----END PRIVATE KEY-----\"\n",
            ),
            db_url = db_url,
            commented_secret = commented_secret,
            openai = openai,
            plain_val = plain_val,
            pem_body = pem_body,
        );

        for file in [
            ".env",
            ".env.example",
            ".env.sample",
            ".env.template",
            ".env.local",
            ".env.development",
            ".env.production",
            ".env.test",
            "deploy/prod.env",
        ] {
            let found = sections(file, &env, &line_starts(&env));
            assert_section_invariants(&env, &found);
            let summary: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                summary,
                [
                    ("section", "Database"),
                    ("var", "DATABASE_URL"),
                    ("var", "DATABASE_POOL_SIZE"),
                    ("section", "OpenAI & Auth"),
                    ("var", "OPENAI_API_KEY"),
                    ("var", "APP_REGION"),
                    ("var", "TLS_PRIVATE_KEY"),
                ],
                "{file}"
            );
            // EVERY section MUST have an empty signature slice (signature_start == header_end).
            for sec in &found {
                assert_eq!(
                    sec.signature_start, sec.header_end,
                    "{file} section {:?} has non-empty signature!",
                    sec.name
                );
            }
            // Rendered outline MUST NEVER contain a single character of any value!
            let page = outline_page(file, &env);
            for forbidden in [
                openai,
                "secretvalue123456",
                db_url,
                "pass@host",
                pem_body,
                plain_val,
                commented_secret,
                "16",
                "BEGIN PRIVATE KEY",
            ] {
                assert!(
                    !page.contains(forbidden),
                    "{file} leaked {forbidden:?} in outline:\n{page}"
                );
            }
            assert!(page.contains("var OPENAI_API_KEY\n"), "{page}");
            assert!(page.contains("var DATABASE_URL\n"), "{page}");
            assert!(page.contains("section Database\n"), "{page}");
            assert!(page.contains("section OpenAI & Auth\n"), "{page}");

            // Exact byte spans for `expand` on both section groups and multi-line vars.
            assert_eq!(
                &env[found[1].bytes.clone()],
                format!("DATABASE_URL={db_url}\n")
            );
            assert_eq!(
                &env[found[6].bytes.clone()],
                format!(
                    "TLS_PRIVATE_KEY=\"-----BEGIN PRIVATE KEY-----\n{pem_body}\n-----END PRIVATE KEY-----\"\n"
                )
            );
        }

        // Fail closed on malformed/non-env lines, unclosed quotes, or <2 vars.
        let prose = "not an env line\nALSO_NOT_ENV\n";
        assert!(sections(".env", prose, &line_starts(prose)).is_empty());
        let unclosed = "A=\"unterminated\nB=2\n";
        assert!(sections(".env", unclosed, &line_starts(unclosed)).is_empty());
        let one_var = "ONLY_ONE=secret123\n";
        assert!(sections(".env", one_var, &line_starts(one_var)).is_empty());
        // Even 1-var `.env` fallback to text pages NEVER leaks its value!
        let one_page = outline_page(".env", one_var);
        assert!(!one_page.contains("secret123"), "{one_page}");
        assert!(one_page.contains("lines-1\n"), "{one_page}");
    }

    #[test]
    fn openapi_yaml_and_json_operations_with_ids_summaries_swagger_and_exact_spans() {
        let yaml = concat!(
            "openapi: 3.1.0\n",
            "info:\n",
            "  title: Commerce API\n",
            "  version: 2.0.0\n",
            "paths:\n",
            "  /api/orders:\n",
            "    get:\n",
            "      operationId: listOrders\n",
            "      summary: List all orders\n",
            "      responses:\n",
            "        '200':\n",
            "          description: ok\n",
            "    parameters:\n",
            "      - name: X-Tenant\n",
            "        in: header\n",
            "    post:\n",
            "      operationId: createOrder\n",
            "      summary: Create an order\n",
            "      responses:\n",
            "        '201':\n",
            "          description: created\n",
            "  /api/orders/{id}:\n",
            "    delete:\n",
            "      operationId: cancelOrder\n",
            "      responses:\n",
            "        '204':\n",
            "          description: cancelled\n",
            "components:\n",
            "  schemas:\n",
            "    Order:\n",
            "      type: object\n",
            "      properties:\n",
            "        id:\n",
            "          type: string\n",
            "    LineItem:\n",
            "      type: object\n",
        );
        let found = sections("api/openapi.yaml", yaml, &line_starts(yaml));
        assert_section_invariants(yaml, &found);

        let mut snap = crate::snapshot::Snapshot::from_text("api/openapi.yaml", yaml.to_owned());
        snap.index("api/openapi.yaml").unwrap();
        let rev = snap.revision.clone();
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(
            page.contains("operation GET /api/orders (listOrders)  summary: List all orders\n"),
            "{page}"
        );
        assert!(
            page.contains("operation POST /api/orders (createOrder)  summary: Create an order\n"),
            "{page}"
        );
        assert!(
            page.contains("operation DELETE /api/orders/{id} (cancelOrder)\n"),
            "{page}"
        );
        assert!(page.contains("schema Order\n"), "{page}");
        assert!(page.contains("schema LineItem\n"), "{page}");

        // Exact expand span for GET /api/orders stops before sibling `parameters:`.
        let get_idx = snap
            .entries
            .iter()
            .position(|e| e.name == "GET /api/orders (listOrders)")
            .expect("GET operation");
        let get_span = snap
            .resolve(&format!("{rev}#{}", get_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &snap.text[get_span],
            concat!(
                "    get:\n",
                "      operationId: listOrders\n",
                "      summary: List all orders\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
            )
        );
        // Exact expand span for schema Order does not bleed into LineItem.
        let order_idx = snap
            .entries
            .iter()
            .position(|e| e.kind == "schema" && e.name == "Order")
            .expect("Order schema");
        let order_span = snap
            .resolve(&format!("{rev}#{}", order_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &snap.text[order_span],
            "    Order:\n      type: object\n      properties:\n        id:\n          type: string\n"
        );

        // OpenAPI JSON with operationId, summary, and exact spans.
        let json = r#"{
  "openapi": "3.0.3",
  "paths": {
    "/api/orders": {
      "get": {
        "operationId": "listOrders",
        "summary": "List orders"
      },
      "post": {
        "operationId": "createOrder"
      }
    }
  },
  "components": {
    "schemas": {
      "Order": {
        "type": "object"
      }
    }
  }
}
"#;
        let mut jsnap = crate::snapshot::Snapshot::from_text("api/openapi.json", json.to_owned());
        jsnap.index("api/openapi.json").unwrap();
        let jrev = jsnap.revision.clone();
        let jpage = jsnap.page("", None, 40, 4096).unwrap().display();
        assert!(
            jpage
                .contains("operation GET /api/orders (listOrders)  \"summary\": \"List orders\"\n"),
            "{jpage}"
        );
        assert!(
            jpage.contains("operation POST /api/orders (createOrder)\n"),
            "{jpage}"
        );
        assert!(jpage.contains("schema Order\n"), "{jpage}");
        let jget_idx = jsnap
            .entries
            .iter()
            .position(|e| e.name == "GET /api/orders (listOrders)")
            .expect("JSON GET op");
        let jget_span = jsnap
            .resolve(&format!("{jrev}#{}", jget_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &jsnap.text[jget_span],
            "      \"get\": {\n        \"operationId\": \"listOrders\",\n        \"summary\": \"List orders\"\n      },\n"
        );

        // Swagger 2.0 JSON with definitions + operations.
        let swagger_json = r#"{
  "swagger": "2.0",
  "paths": {
    "/items": {
      "get": {
        "operationId": "getItems"
      }
    }
  },
  "definitions": {
    "Item": {
      "type": "object"
    }
  }
}
"#;
        let sw_found = sections("swagger.json", swagger_json, &line_starts(swagger_json));
        assert_section_invariants(swagger_json, &sw_found);
        assert!(
            sw_found
                .iter()
                .any(|s| s.kind == "operation" && s.name == "GET /items (getItems)")
        );
        assert!(
            sw_found
                .iter()
                .any(|s| s.kind == "schema" && s.name == "Item")
        );

        // Wrong spec version (`openapi: 2.0` or `openapi: true`) must NOT enter OpenAPI mode.
        let bad_ver = "openapi: 2.0\npaths:\n  /a:\n    get:\n      operationId: wrong\n";
        let bad_found = sections("not_oas.yaml", bad_ver, &line_starts(bad_ver));
        assert!(
            !bad_found.iter().any(|s| s.kind == "operation"),
            "invalid openapi version should not use OpenAPI mode: {bad_found:?}"
        );
    }

    #[test]
    fn github_actions_on_triggers_gitlab_ci_and_k8s_secret_safety() {
        // GitHub Actions mapping `on:` summarizes triggers cleanly.
        let wf_map = concat!(
            "name: CI\n",
            "on:\n",
            "  push:\n",
            "    branches: [main]\n",
            "  pull_request:\n",
            "  workflow_dispatch:\n",
            "jobs:\n",
            "  test:\n",
            "    runs-on: ubuntu-latest\n",
            "    steps:\n",
            "      - name: Checkout\n",
            "        uses: actions/checkout@v4\n",
            "      - name: Multiline quoted\n",
            "        env:\n",
            "          NOTE: \"\n",
            "      - name: Fake step inside quote\n",
            "          \"\n",
            "        run: cargo test\n",
        );
        let mut gha =
            crate::snapshot::Snapshot::from_text(".github/workflows/ci.yml", wf_map.to_owned());
        gha.index(".github/workflows/ci.yml").unwrap();
        let gha_rev = gha.revision.clone();
        let gha_page = gha.page("", None, 40, 4096).unwrap().display();
        assert!(
            gha_page.contains("key on [push, pull_request, workflow_dispatch]\n"),
            "{gha_page}"
        );
        assert!(
            gha_page.contains("job test  runs-on: ubuntu-latest\n"),
            "{gha_page}"
        );
        assert!(gha_page.contains("step Checkout\n"), "{gha_page}");
        assert!(gha_page.contains("step Multiline quoted\n"), "{gha_page}");
        assert!(!gha_page.contains("Fake step inside quote"), "{gha_page}");
        let on_idx = gha
            .entries
            .iter()
            .position(|e| e.name == "on [push, pull_request, workflow_dispatch]")
            .expect("on entry");
        let on_span = gha
            .resolve(&format!("{gha_rev}#{}", on_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &gha.text[on_span],
            "on:\n  push:\n    branches: [main]\n  pull_request:\n  workflow_dispatch:\n"
        );

        // GitHub Actions sequence `on:` form.
        let wf_seq = concat!(
            "name: Release\n",
            "on:\n",
            "  - push\n",
            "  - release\n",
            "jobs:\n",
            "  publish:\n",
            "    runs-on: ubuntu-latest\n",
            "    steps:\n",
            "      - uses: actions/checkout@v4\n",
            "      - name: Publish\n",
            "        run: cargo publish\n",
        );
        let seq_page = outline_page(".github/workflows/release.yaml", wf_seq);
        assert!(seq_page.contains("key on [push, release]\n"), "{seq_page}");

        // GitLab CI `.gitlab-ci.yml` with stages, secret-safe variables, templates, and jobs.
        let token = concat!("glpat-", "TopSecretGitLabToken123456");
        let img_pass = concat!("RegPass", "99Secret");
        let gitlab = format!(
            concat!(
                "stages:\n",
                "  - lint\n",
                "  - test\n",
                "  - deploy\n\n",
                "variables:\n",
                "  DEPLOY_TOKEN: \"{token}\"\n",
                "  CARGO_TERM_COLOR: always\n\n",
                ".rust_base:\n",
                "  image: rust:1.91\n",
                "  cache:\n",
                "    paths:\n",
                "      - target/\n\n",
                "lint:\n",
                "  stage: lint\n",
                "  script:\n",
                "    - cargo clippy --locked\n\n",
                "test:unit:\n",
                "  stage: test\n",
                "  extends: .rust_base\n",
                "  script:\n",
                "    - cargo test --locked\n\n",
                "deploy:prod:\n",
                "  image: ",
                "{https_scheme}://bot:{img_pass}@registry.example.com/app:latest\n",
                "  script:\n",
                "    - ./deploy.sh\n",
            ),
            https_scheme = "https",
            token = token,
            img_pass = img_pass,
        );
        for path in [
            ".gitlab-ci.yml",
            "ci/service.gitlab-ci.yaml",
            ".gitlab/ci/build.yml",
        ] {
            let found = sections(path, &gitlab, &line_starts(&gitlab));
            assert_section_invariants(&gitlab, &found);
            let mut snap = crate::snapshot::Snapshot::from_text(path, gitlab.clone());
            snap.index(path).unwrap();
            let rev = snap.revision.clone();
            let page = snap.page("", None, 40, 4096).unwrap().display();
            assert!(
                page.contains("key stages [lint, test, deploy]\n"),
                "{path}:\n{page}"
            );
            assert!(page.contains("key variables\n"), "{path}:\n{page}");
            assert!(
                page.contains("template .rust_base  image: rust:1.91\n"),
                "{path}:\n{page}"
            );
            assert!(page.contains("job lint  stage: lint\n"), "{path}:\n{page}");
            assert!(
                page.contains("job test:unit  stage: test\n"),
                "{path}:\n{page}"
            );
            assert!(page.contains("job deploy:prod\n"), "{path}:\n{page}");
            assert!(!page.contains(token), "{path} leaked DEPLOY_TOKEN:\n{page}");
            assert!(
                !page.contains(img_pass),
                "{path} leaked image password:\n{page}"
            );
            let lint_idx = snap
                .entries
                .iter()
                .position(|e| e.kind == "job" && e.name == "lint")
                .expect("lint job");
            let lint_span = snap
                .resolve(&format!("{rev}#{}", lint_idx + 1), None, true)
                .unwrap();
            assert_eq!(
                &snap.text[lint_span],
                "lint:\n  stage: lint\n  script:\n    - cargo clippy --locked\n\n"
            );
        }

        // Kubernetes Secret YAML even at a CI/workflow path must NEVER leak values.
        let secret_val = concat!("c3VwZXItc2VjcmV0", "LXRva2VuLTAx");
        let k8s_secret = format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: ci-creds\ndata:\n  token: {secret_val}\n"
        );
        for path in [
            ".github/workflows/secret.yml",
            ".gitlab-ci.yml",
            "k8s/secret.yaml",
        ] {
            let page = outline_page(path, &k8s_secret);
            assert!(
                !page.contains(secret_val),
                "{path} leaked k8s Secret:\n{page}"
            );
        }
    }

    #[test]
    fn justfile_dockerfile_and_nginx_polish_and_exact_spans() {
        // Justfile: `# comment \` before recipe and indented `\` + `'''` in body do not break outline.
        let just = concat!(
            "# Trailing backslash in comment \\\n",
            "build target=\"release\":\n",
            "    cargo build \\\n",
            "        --release\n",
            "    echo \"'''\"\n\n",
            "test:\n",
            "    cargo test --locked\n",
        );
        for name in ["Justfile", "Justfile.ci", "tasks.just"] {
            let mut snap = crate::snapshot::Snapshot::from_text(name, just.to_owned());
            snap.index(name).unwrap();
            let rev = snap.revision.clone();
            let page = snap.page("", None, 40, 4096).unwrap().display();
            assert!(
                page.contains("recipe build  build target=\"release\":\n"),
                "{name}:\n{page}"
            );
            assert!(page.contains("recipe test\n"), "{name}:\n{page}");
            let test_idx = snap
                .entries
                .iter()
                .position(|e| e.kind == "recipe" && e.name == "test")
                .expect("test recipe");
            let span = snap
                .resolve(&format!("{rev}#{}", test_idx + 1), None, true)
                .unwrap();
            assert_eq!(&snap.text[span], "test:\n    cargo test --locked\n");
        }

        // Dockerfile: secret ARG in `(global)` is hidden while non-secret stages stay intact.
        let npm_tok = concat!("npm_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789");
        let df = format!(
            "ARG NPM_TOKEN={npm_tok}\nFROM node:20 AS build\nRUN npm ci\nFROM node:20-slim AS runtime\nCMD [\"node\", \"index.js\"]\n"
        );
        let df_page = outline_page("Dockerfile", &df);
        assert!(
            !df_page.contains(npm_tok),
            "Dockerfile leaked ARG secret:\n{df_page}"
        );
        assert!(df_page.contains("stage build"), "{df_page}");
        assert!(df_page.contains("stage runtime"), "{df_page}");

        // Nginx: `${var}` interpolation, SPA `try_files`, and credential URL redaction.
        let nginx_pass = concat!("Nginx", "SecretPass42");
        let nginx = format!(
            concat!(
                "http {{\n",
                "    upstream backend {{\n",
                "        server 127.0.0.1:8080;\n",
                "    }}\n",
                "    server {{\n",
                "        listen 80;\n",
                "        server_name app.example.com;\n",
                "        location /api/ {{\n",
                "            proxy_pass http://${{backend_host}}:8080;\n",
                "        }}\n",
                "        location /internal/ {{\n",
                "            proxy_pass {http_scheme}://admin:{pass}@10.0.0.5:9000;\n",
                "        }}\n",
                "        location / {{\n",
                "            try_files $uri /index.html;\n",
                "        }}\n",
                "    }}\n",
                "}}\n",
            ),
            http_scheme = "http",
            pass = nginx_pass,
        );
        let mut nsnap = crate::snapshot::Snapshot::from_text("nginx.conf", nginx.clone());
        nsnap.index("nginx.conf").unwrap();
        let nrev = nsnap.revision.clone();
        let npage = nsnap.page("", None, 40, 4096).unwrap().display();
        assert!(npage.contains("upstream backend\n"), "{npage}");
        assert!(
            npage.contains("server app.example.com  listen 80;\n"),
            "{npage}"
        );
        assert!(
            npage.contains("location /api/  proxy_pass http://${backend_host}:8080;\n"),
            "{npage}"
        );
        assert!(npage.contains("location /internal/\n"), "{npage}");
        assert!(
            !npage.contains(nginx_pass),
            "nginx leaked password:\n{npage}"
        );
        assert!(
            npage.contains("location /  try_files $uri /index.html;\n"),
            "{npage}"
        );
        let spa_idx = nsnap
            .entries
            .iter()
            .position(|e| e.kind == "location" && e.name == "/")
            .expect("SPA location");
        let spa_span = nsnap
            .resolve(&format!("{nrev}#{}", spa_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &nsnap.text[spa_span],
            "        location / {\n            try_files $uri /index.html;\n        }\n"
        );
    }

    #[test]
    fn asyncapi_2_yaml_outlines_channels_ops_components_exact_spans_and_secret_safety() {
        let broker_pass = concat!("Amqp", "SecretPass99");
        let secret_tok = concat!("sk", "_live_", "AsyncApiLeakGuard987654");
        let spec = format!(
            concat!(
                "asyncapi: 2.6.0\n",
                "info:\n",
                "  title: Orders Events\n",
                "  version: 1.0.0\n",
                "servers:\n",
                "  production:\n",
                "    url: {amqp_scheme}://svc:{broker_pass}@broker.internal:5672\n",
                "    protocol: amqp\n",
                "channels:\n",
                "  orders.created:\n",
                "    description: Order creation events\n",
                "    publish:\n",
                "      operationId: publishOrderCreated\n",
                "      summary: Emit order created event\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "    subscribe:\n",
                "      summary: Consume order created event\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "  user/signedup:\n",
                "    subscribe:\n",
                "      x-secret: {secret_tok}\n",
                "      summary: Should be hidden because prior secret line exists\n",
                "      message:\n",
                "        payload:\n",
                "          type: object\n",
                "components:\n",
                "  messages:\n",
                "    OrderCreated:\n",
                "      name: OrderCreated\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/OrderPayload'\n",
                "  schemas:\n",
                "    OrderPayload:\n",
                "      type: object\n",
                "      properties:\n",
                "        orderId:\n",
                "          type: string\n",
                "  securitySchemes:\n",
                "    saslAuth:\n",
                "      type: scramSha256\n",
            ),
            amqp_scheme = "amqp",
            broker_pass = broker_pass,
            secret_tok = secret_tok,
        );

        let found = sections("events/asyncapi.yaml", &spec, &line_starts(&spec));
        assert_section_invariants(&spec, &found);
        let pairs: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("key", "asyncapi"),
                ("key", "info"),
                ("key", "servers"),
                ("key", "channels"),
                ("channel", "orders.created [publish, subscribe]"),
                ("operation", "publish orders.created (publishOrderCreated)"),
                ("operation", "subscribe orders.created"),
                ("channel", "user/signedup [subscribe]"),
                ("operation", "subscribe user/signedup"),
                ("key", "components"),
                ("section", "components.messages"),
                ("message", "OrderCreated"),
                ("section", "components.schemas"),
                ("schema", "OrderPayload"),
                ("section", "components.securitySchemes"),
                ("component", "securitySchemes.saslAuth"),
            ]
        );

        let mut snap = crate::snapshot::Snapshot::from_text("events/asyncapi.yaml", spec.clone());
        snap.index("events/asyncapi.yaml").unwrap();
        let rev = snap.revision.clone();
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(page.contains("key asyncapi  asyncapi: 2.6.0\n"), "{page}");
        assert!(
            page.contains("channel orders.created [publish, subscribe]\n"),
            "{page}"
        );
        assert!(
            page.contains(
                "operation publish orders.created (publishOrderCreated)  summary: Emit order created event\n"
            ),
            "{page}"
        );
        assert!(
            page.contains(
                "operation subscribe orders.created  summary: Consume order created event\n"
            ),
            "{page}"
        );
        assert!(
            page.contains("operation subscribe user/signedup\n"),
            "{page}"
        );
        assert!(page.contains("message OrderCreated\n"), "{page}");
        assert!(page.contains("schema OrderPayload\n"), "{page}");
        assert!(
            page.contains("component securitySchemes.saslAuth\n"),
            "{page}"
        );

        // Neither broker credentials nor operation secret leak into outline or `--match`.
        for forbidden in [broker_pass, secret_tok] {
            assert!(!page.contains(forbidden), "leaked {forbidden} in:\n{page}");
            let probe = snap.page(forbidden, None, 40, 4096).unwrap().display();
            assert!(
                !probe.contains("operation ") && !probe.contains("servers"),
                "--match leaked {forbidden}:\n{probe}"
            );
        }

        // Exact byte spans for expand.
        let pub_idx = snap
            .entries
            .iter()
            .position(|e| e.name == "publish orders.created (publishOrderCreated)")
            .expect("publish op");
        let pub_span = snap
            .resolve(&format!("{rev}#{}", pub_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &snap.text[pub_span],
            concat!(
                "    publish:\n",
                "      operationId: publishOrderCreated\n",
                "      summary: Emit order created event\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
            )
        );
        let msg_idx = snap
            .entries
            .iter()
            .position(|e| e.kind == "message" && e.name == "OrderCreated")
            .expect("OrderCreated message");
        let msg_span = snap
            .resolve(&format!("{rev}#{}", msg_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &snap.text[msg_span],
            concat!(
                "    OrderCreated:\n",
                "      name: OrderCreated\n",
                "      payload:\n",
                "        $ref: '#/components/schemas/OrderPayload'\n",
            )
        );
        let schema_idx = snap
            .entries
            .iter()
            .position(|e| e.kind == "schema" && e.name == "OrderPayload")
            .expect("OrderPayload schema");
        let schema_span = snap
            .resolve(&format!("{rev}#{}", schema_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &snap.text[schema_span],
            concat!(
                "    OrderPayload:\n",
                "      type: object\n",
                "      properties:\n",
                "        orderId:\n",
                "          type: string\n",
            )
        );

        // Kubernetes Secret with `asyncapi:` must fail closed and NEVER leak data.
        let k8s_sec_val = concat!("c3VwZXItc2VjcmV0", "LWFzeW5jLTAx");
        let k8s_secret = format!(
            concat!(
                "apiVersion: v1\n",
                "kind: Secret\n",
                "asyncapi: 2.6.0\n",
                "channels:\n",
                "  orders.created:\n",
                "    publish:\n",
                "      summary: {k8s_sec_val}\n",
                "data:\n",
                "  token: {k8s_sec_val}\n",
            ),
            k8s_sec_val = k8s_sec_val,
        );
        let sec_page = outline_page("events/secret.yaml", &k8s_secret);
        assert!(
            !sec_page.contains(k8s_sec_val),
            "AsyncAPI k8s Secret leaked:\n{sec_page}"
        );
        assert!(
            !sec_page.contains("channel orders.created"),
            "k8s Secret must not enter AsyncAPI mode:\n{sec_page}"
        );

        // Invalid AsyncAPI version (1.2.0 or 4.0.0) does not enter AsyncAPI mode.
        let bad_ver =
            "asyncapi: 1.2.0\nchannels:\n  orders.created:\n    publish:\n      summary: nope\n";
        let bad_found = sections("old.yaml", bad_ver, &line_starts(bad_ver));
        assert!(
            !bad_found.iter().any(|s| s.kind == "channel"),
            "invalid asyncapi version should not enter AsyncAPI mode: {bad_found:?}"
        );
    }

    #[test]
    fn asyncapi_3_json_and_yaml_outlines_channels_operations_components_and_exact_spans() {
        let secret_tok = concat!("sk", "_live_", "AsyncV3JsonSecret555555");
        let json = format!(
            r##"{{
  "asyncapi": "3.0.0",
  "info": {{
    "title": "Billing Events",
    "version": "1.0.0"
  }},
  "channels": {{
    "orders.created": {{
      "address": "orders.created",
      "description": "Order created events"
    }},
    "userSignedup": {{
      "address": "user/signedup"
    }}
  }},
  "operations": {{
    "publishOrderCreated": {{
      "action": "send",
      "channel": {{
        "$ref": "#/channels/orders.created"
      }},
      "summary": "Send order created event"
    }},
    "receiveUserSignup": {{
      "action": "receive",
      "channel": {{
        "$ref": "#/channels/userSignedup"
      }},
      "x-token": "{secret_tok}",
      "summary": "Hidden due to prior token"
    }}
  }},
  "components": {{
    "channels": {{
      "orderReplies": {{
        "address": "orders/replies"
      }}
    }},
    "operations": {{
      "sendReply": {{
        "action": "send",
        "channel": {{
          "$ref": "#/components/channels/orderReplies"
        }}
      }}
    }},
    "messages": {{
      "OrderCreated": {{
        "payload": {{
          "$ref": "#/components/schemas/OrderPayload"
        }}
      }}
    }},
    "schemas": {{
      "OrderPayload": {{
        "type": "object",
        "properties": {{
          "id": {{ "type": "string" }}
        }}
      }}
    }}
  }}
}}
"##,
            secret_tok = secret_tok,
        );

        let found = sections("events/asyncapi.json", &json, &line_starts(&json));
        assert_section_invariants(&json, &found);
        let pairs: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("key", "asyncapi"),
                ("key", "info"),
                ("key", "channels"),
                ("channel", "orders.created"),
                ("channel", "userSignedup [user/signedup]"),
                ("key", "operations"),
                ("operation", "send orders.created (publishOrderCreated)"),
                ("operation", "receive userSignedup (receiveUserSignup)"),
                ("key", "components"),
                ("section", "components.channels"),
                ("channel", "orderReplies [orders/replies]"),
                ("section", "components.operations"),
                ("operation", "send orderReplies (sendReply)"),
                ("section", "components.messages"),
                ("message", "OrderCreated"),
                ("section", "components.schemas"),
                ("schema", "OrderPayload"),
            ]
        );

        let mut snap = crate::snapshot::Snapshot::from_text("events/asyncapi.json", json.clone());
        snap.index("events/asyncapi.json").unwrap();
        let rev = snap.revision.clone();
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(page.contains("channel orders.created\n"), "{page}");
        assert!(
            page.contains("channel userSignedup [user/signedup]\n"),
            "{page}"
        );
        assert!(
            page.contains(
                "operation send orders.created (publishOrderCreated)  \"summary\": \"Send order created event\"\n"
            ),
            "{page}"
        );
        assert!(
            page.contains("operation receive userSignedup (receiveUserSignup)\n"),
            "{page}"
        );
        assert!(page.contains("message OrderCreated\n"), "{page}");
        assert!(page.contains("schema OrderPayload\n"), "{page}");
        assert!(!page.contains(secret_tok), "JSON secret leaked:\n{page}");
        let probe = snap.page(secret_tok, None, 40, 4096).unwrap().display();
        assert!(
            !probe.contains("receiveUserSignup"),
            "--match leaked JSON secret:\n{probe}"
        );

        // Exact byte spans for expand on JSON channel, operation, message, schema.
        let op_idx = snap
            .entries
            .iter()
            .position(|e| e.name == "send orders.created (publishOrderCreated)")
            .expect("v3 op");
        let op_span = snap
            .resolve(&format!("{rev}#{}", op_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &snap.text[op_span],
            concat!(
                "    \"publishOrderCreated\": {\n",
                "      \"action\": \"send\",\n",
                "      \"channel\": {\n",
                "        \"$ref\": \"#/channels/orders.created\"\n",
                "      },\n",
                "      \"summary\": \"Send order created event\"\n",
                "    },\n",
            )
        );
        let schema_idx = snap
            .entries
            .iter()
            .position(|e| e.kind == "schema" && e.name == "OrderPayload")
            .expect("v3 schema");
        let schema_span = snap
            .resolve(&format!("{rev}#{}", schema_idx + 1), None, true)
            .unwrap();
        assert_eq!(
            &snap.text[schema_span],
            concat!(
                "      \"OrderPayload\": {\n",
                "        \"type\": \"object\",\n",
                "        \"properties\": {\n",
                "          \"id\": { \"type\": \"string\" }\n",
                "        }\n",
                "      }\n",
            )
        );

        // AsyncAPI 3.0 YAML (including flow channel `$ref` and JSON-Pointer `~1` escape).
        let v3_yaml = concat!(
            "asyncapi: 3.0.0\n",
            "channels:\n",
            "  orders/created:\n",
            "    address: orders/created\n",
            "operations:\n",
            "  sendOrder:\n",
            "    action: send\n",
            "    channel: { $ref: '#/channels/orders~1created' }\n",
            "    summary: Send order\n",
            "components:\n",
            "  messages:\n",
            "    OrderCreated:\n",
            "      name: OrderCreated\n",
            "  schemas:\n",
            "    OrderPayload:\n",
            "      type: object\n",
        );
        let y3_found = sections("events/v3.yaml", v3_yaml, &line_starts(v3_yaml));
        assert_section_invariants(v3_yaml, &y3_found);
        assert!(
            y3_found
                .iter()
                .any(|s| s.kind == "operation" && s.name == "send orders/created (sendOrder)"),
            "{y3_found:?}"
        );
        assert!(
            y3_found
                .iter()
                .any(|s| s.kind == "message" && s.name == "OrderCreated")
        );
        assert!(
            y3_found
                .iter()
                .any(|s| s.kind == "schema" && s.name == "OrderPayload")
        );

        // JSON k8s Secret with `asyncapi` key must not enter AsyncAPI mode or leak values.
        let secret_json = format!(
            "{{\n  \"kind\": \"Secret\",\n  \"asyncapi\": \"3.0.0\",\n  \"channels\": {{\n    \"orders.created\": {{}}\n  }},\n  \"api_token\": \"{secret_tok}\"\n}}\n"
        );
        let sj_found = sections("secret.json", &secret_json, &line_starts(&secret_json));
        assert_section_invariants(&secret_json, &sj_found);
        assert!(
            !sj_found.iter().any(|s| s.kind == "channel"),
            "{sj_found:?}"
        );
        let sj_page = outline_page("secret.json", &secret_json);
        assert!(!sj_page.contains(secret_tok), "{sj_page}");
    }

    #[test]
    fn docker_compose_depends_on_forms_k8s_secret_guard_and_command_url_redaction() {
        let cmd_pass = concat!("CmdUrl", "SecretPass77");
        let env_secret = concat!("EnvMap", "SecretValue88");
        let list_secret = concat!("EnvList", "SecretValue99");
        let sec_val = concat!("InlineSecret", "Body42");
        let compose = format!(
            concat!(
                "services:\n",
                "  api:\n",
                "    image: ghcr.io/acme/api:2.0\n",
                "    ports:\n",
                "      - \"8080:8080\"\n",
                "    depends_on:\n",
                "      db:\n",
                "        condition: service_healthy\n",
                "      redis:\n",
                "        condition: service_started\n",
                "    environment:\n",
                "      DATABASE_URL: {pg_scheme}://app:{env_secret}@db:5432/app\n",
                "      JWT_SECRET: {env_secret}\n",
                "    command: [\"sh\", \"-c\", \"curl {https_scheme}://bot:{cmd_pass}@hooks.internal/ready && exec /app\"]\n",
                "  worker:\n",
                "    image: ghcr.io/acme/worker:2.0\n",
                "    depends_on: [db, redis, kafka, nats]\n",
                "    environment:\n",
                "      - API_TOKEN={list_secret}\n",
                "  db:\n",
                "    image: postgres:16-alpine\n",
                "    ports: [\"5432:5432\"]\n",
                "volumes:\n",
                "  pgdata:\n",
                "networks:\n",
                "  internal:\n",
                "configs:\n",
                "  app_cfg:\n",
                "    file: ./app.toml\n",
                "secrets:\n",
                "  signing_key:\n",
                "    environment: {sec_val}\n",
            ),
            pg_scheme = "postgres",
            https_scheme = "https",
            env_secret = env_secret,
            cmd_pass = cmd_pass,
            list_secret = list_secret,
            sec_val = sec_val,
        );

        for path in [
            "docker-compose.yml",
            "docker-compose.override.yaml",
            "compose.yml",
            "compose.prod.yaml",
            "compose-dev.yml",
        ] {
            let found = sections(path, &compose, &line_starts(&compose));
            assert_section_invariants(&compose, &found);
            let pairs: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
            assert_eq!(
                pairs,
                [
                    (
                        "service",
                        "service.api [image=ghcr.io/acme/api:2.0, ports=8080:8080, depends_on=db, redis]"
                    ),
                    (
                        "service",
                        "service.worker [image=ghcr.io/acme/worker:2.0, depends_on=db, redis, kafka, +1]"
                    ),
                    (
                        "service",
                        "service.db [image=postgres:16-alpine, ports=5432:5432]"
                    ),
                    ("section", "volumes [pgdata]"),
                    ("section", "networks [internal]"),
                    ("section", "configs [app_cfg]"),
                    ("section", "secrets [signing_key]"),
                ],
                "{path}"
            );
            let mut snap = crate::snapshot::Snapshot::from_text(path, compose.clone());
            snap.index(path).unwrap();
            let page = snap.page("", None, 40, 4096).unwrap().display();
            for forbidden in [cmd_pass, env_secret, list_secret, sec_val] {
                assert!(
                    !page.contains(forbidden),
                    "{path} leaked {forbidden}:\n{page}"
                );
                let probe = snap.page(forbidden, None, 40, 4096).unwrap().display();
                assert!(
                    !probe.contains("service.") && !probe.contains("secrets"),
                    "{path} --match leaked {forbidden}:\n{probe}"
                );
            }
        }

        // Kubernetes Secret even at `docker-compose.yml` path MUST NOT enter Compose mode.
        let k8s_secret_compose = format!(
            "kind: Secret\nservices:\n  api:\n    image: nginx\ndata:\n  secret: {sec_val}\n"
        );
        let ks_found = sections(
            "docker-compose.yml",
            &k8s_secret_compose,
            &line_starts(&k8s_secret_compose),
        );
        assert_section_invariants(&k8s_secret_compose, &ks_found);
        assert!(
            !ks_found.iter().any(|s| s.kind == "service"),
            "{ks_found:?}"
        );
        let ks_page = outline_page("docker-compose.yml", &k8s_secret_compose);
        assert!(!ks_page.contains(sec_val), "{ks_page}");
    }

    #[test]
    fn terraform_tf_and_tfvars_secret_safety_sensitive_vars_and_keys_only_tfvars() {
        let sensitive_flag_val = concat!("SensitiveFlag", "Secret11");
        let pw_val = concat!("DbPass", "Secret22");
        let tok_val = concat!("ApiTok", "Secret33");
        let sec_val = concat!("JwtSec", "Secret44");
        let api_key_val = concat!("StripeApi", "Secret55");
        let priv_key_val = concat!("SshPriv", "Secret66");
        let mod_pass = concat!("GitMod", "Secret77");
        let prov_key = concat!("AwsKey", "Secret88");
        let out_val = concat!("OutSec", "Secret99");

        let tf = format!(
            concat!(
                "terraform {{\n",
                "  required_version = \">= 1.8.0\"\n",
                "}}\n\n",
                "provider \"aws\" {{\n",
                "  access_key = \"{prov_key}\"\n",
                "  region     = \"us-east-1\"\n",
                "}}\n\n",
                "variable \"region\" {{\n",
                "  type    = string\n",
                "  default = \"us-east-1\"\n",
                "}}\n\n",
                "variable \"feature_flag\" {{\n",
                "  type      = string\n",
                "  default   = \"{sensitive_flag_val}\"\n",
                "  sensitive = true\n",
                "}}\n\n",
                "variable \"db_password\" {{\n",
                "  type    = string\n",
                "  default = \"{pw_val}\"\n",
                "}}\n\n",
                "variable \"auth_token\" {{\n",
                "  default   = \"{tok_val}\"\n",
                "  type      = string\n",
                "  sensitive = true\n",
                "}}\n\n",
                "variable \"jwt_secret\" {{\n",
                "  default = \"{sec_val}\"\n",
                "}}\n\n",
                "variable \"stripe_api_key\" {{\n",
                "  type    = string\n",
                "  default = \"{api_key_val}\"\n",
                "}}\n\n",
                "variable \"ssh_private_key\" {{\n",
                "  default = \"{priv_key_val}\"\n",
                "}}\n\n",
                "module \"private_vpc\" {{\n",
                "  source = \"git::{https_scheme}://bot:{mod_pass}@git.example.com/infra/vpc.git\"\n",
                "}}\n\n",
                "output \"db_secret_dsn\" {{\n",
                "  value     = \"{out_val}\"\n",
                "  sensitive = true\n",
                "}}\n\n",
                "locals {{\n",
                "  env  = \"prod\"\n",
                "  conn = {{ host = \"db\", pw = \"{pw_val}\" }}\n",
                "}}\n",
            ),
            https_scheme = "https",
            prov_key = prov_key,
            sensitive_flag_val = sensitive_flag_val,
            pw_val = pw_val,
            tok_val = tok_val,
            sec_val = sec_val,
            api_key_val = api_key_val,
            priv_key_val = priv_key_val,
            mod_pass = mod_pass,
            out_val = out_val,
        );

        let found = sections("infra/variables.tf", &tf, &line_starts(&tf));
        assert_section_invariants(&tf, &found);

        // Verify exact signatures on config_outline HCL output directly.
        let sig_of = |name: &str| -> String {
            let s = found
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("missing {name} in {found:?}"));
            compact_ws(&tf[s.signature_start..s.header_end])
        };
        assert_eq!(
            sig_of("var.region"),
            "type = string default = \"us-east-1\""
        );
        // `sensitive = true` and secret-named variables show `type = string` when safe,
        // NEVER `default = ...`!
        assert_eq!(sig_of("var.feature_flag"), "type = string");
        assert_eq!(sig_of("var.db_password"), "type = string");
        assert_eq!(sig_of("var.stripe_api_key"), "type = string");
        // When `default` precedes `type`, or no `type` exists, signature is completely empty!
        assert_eq!(sig_of("var.auth_token"), "");
        assert_eq!(sig_of("var.jwt_secret"), "");
        assert_eq!(sig_of("var.ssh_private_key"), "");
        // Provider with prior `access_key`, module with credential URL, sensitive output,
        // and local inline object with `pw` ALL drop signatures!
        assert_eq!(sig_of("provider.aws"), "");
        assert_eq!(sig_of("module.private_vpc"), "");
        assert_eq!(sig_of("output.db_secret_dsn"), "");
        assert_eq!(sig_of("local.env"), "\"prod\"");
        assert_eq!(sig_of("local.conn"), "");

        // Zero secret leakage across ALL section headers AND `bytes.start..header_end` slices!
        let all_headers: String = found
            .iter()
            .map(|s| format!("{} | {}\n", s.name, &tf[s.bytes.start..s.header_end]))
            .collect();
        for forbidden in [
            sensitive_flag_val,
            pw_val,
            tok_val,
            sec_val,
            api_key_val,
            priv_key_val,
            mod_pass,
            prov_key,
            out_val,
        ] {
            assert!(
                !all_headers.contains(forbidden),
                "leaked {forbidden} in HCL headers:\n{all_headers}"
            );
        }

        // `.tfvars`, `*.auto.tfvars`, and `*.tfvars.json` emit variable KEYS ONLY (ZERO values)!
        let plain_val = "plain-prod-region-value";
        let tfvars = format!(
            concat!(
                "region      = \"{plain_val}\"\n",
                "replicas    = 9042\n",
                "db_password = \"{pw_val}\"\n",
                "api_token   = \"{tok_val}\"\n",
            ),
            plain_val = plain_val,
            pw_val = pw_val,
            tok_val = tok_val,
        );
        for file in ["terraform.tfvars", "prod.tfvars", "env/prod.auto.tfvars"] {
            let secs = sections(file, &tfvars, &line_starts(&tfvars));
            assert_section_invariants(&tfvars, &secs);
            assert_eq!(
                secs.iter()
                    .map(|s| (s.kind, s.name.as_str()))
                    .collect::<Vec<_>>(),
                [
                    ("var", "region"),
                    ("var", "replicas"),
                    ("var", "db_password"),
                    ("var", "api_token"),
                ],
                "{file}"
            );
            for sec in &secs {
                assert_eq!(sec.signature_start, sec.header_end, "{file} {:?}", sec.name);
                assert_eq!(sec.bytes.start, sec.header_end, "{file} {:?}", sec.name);
            }
            let page = outline_page(file, &tfvars);
            for forbidden in [plain_val, "9042", pw_val, tok_val] {
                assert!(
                    !page.contains(forbidden),
                    "{file} leaked {forbidden}:\n{page}"
                );
            }
            assert_eq!(
                &tfvars[secs[2].bytes.clone()],
                format!("db_password = \"{pw_val}\"\n")
            );
        }

        // Single-variable `.tfvars` falling back to text pages ALSO hides its value completely!
        let one_tfvars = format!("only_secret = \"{pw_val}\"\n");
        let one_page = outline_page("single.auto.tfvars", &one_tfvars);
        assert!(!one_page.contains(pw_val), "{one_page}");
        assert!(one_page.contains("lines-1\n"), "{one_page}");

        // `*.tfvars.json` ALSO emits keys ONLY with ZERO values!
        let tfvars_json =
            format!("{{\n  \"region\": \"{plain_val}\",\n  \"db_password\": \"{pw_val}\"\n}}\n");
        for file in ["terraform.tfvars.json", "prod.auto.tfvars.json"] {
            let secs = sections(file, &tfvars_json, &line_starts(&tfvars_json));
            assert_section_invariants(&tfvars_json, &secs);
            assert_eq!(
                secs.iter()
                    .map(|s| (s.kind, s.name.as_str()))
                    .collect::<Vec<_>>(),
                [("var", "region"), ("var", "db_password")],
                "{file}"
            );
            let page = outline_page(file, &tfvars_json);
            for forbidden in [plain_val, pw_val] {
                assert!(
                    !page.contains(forbidden),
                    "{file} leaked {forbidden}:\n{page}"
                );
            }
        }
    }

    fn k8s_fixture(eol: &str) -> (String, &'static str, &'static str, &'static str) {
        let b64 = concat!("c3VwZXIt", "c2VjcmV0LXZhbHVl");
        let live = concat!("sk", "_live_", "K8SVALUE0123456789");
        let remote = concat!("prod/vault/", "db-url-remote-ref");
        let doc = [
            "apiVersion: apps/v1",
            "kind: Deployment",
            "metadata:",
            "  name: web",
            "  namespace: prod",
            "spec:",
            "  replicas: 2",
            "  template:",
            "    spec:",
            "      containers:",
            "        - name: web",
            "          image: nginx:1.27",
            "          ports:",
            "            - containerPort: 8080",
            "---",
            "apiVersion: autoscaling/v2",
            "kind: HorizontalPodAutoscaler",
            "metadata:",
            "  name: web",
            "spec:",
            "  scaleTargetRef:",
            "    kind: Deployment",
            "    name: web",
            "  minReplicas: 2",
            "  maxReplicas: 10",
            "---",
            "apiVersion: networking.k8s.io/v1",
            "kind: Ingress",
            "metadata:",
            "  name: web",
            "spec:",
            "  ingressClassName: nginx",
            "  rules:",
            "    - host: shop.example.com",
            "      http:",
            "        paths:",
            "          - path: /api",
            "---",
            "apiVersion: v1",
            "kind: Secret",
            "metadata:",
            "  name: web-env",
            "type: Opaque",
            "data:",
            &format!("  {}: {b64}", concat!("DB_PASS", "WORD")),
            "stringData:",
            &format!("  STRIPE_KEY: \"{live}\""),
            "  multi: |",
            &format!("    {live}"),
            "---",
            "apiVersion: external-secrets.io/v1beta1",
            "kind: ExternalSecret",
            "metadata:",
            "  name: web-ext",
            "spec:",
            "  refreshInterval: 1h",
            "  data:",
            "    - secretKey: DB_URL",
            "      remoteRef:",
            &format!("        key: {remote}"),
            "---",
            "apiVersion: cert-manager.io/v1",
            "kind: Certificate",
            "metadata:",
            "  name: tls",
            "  namespace: prod",
            "spec:",
            "  secretName: tls",
            "",
        ]
        .join(eol);
        (doc, b64, live, remote)
    }

    #[test]
    fn k8s_manifests_kind_rows_secret_key_names_and_crlf_exact_spans() {
        let (lf, b64, live, remote) = k8s_fixture("\n");
        let found = sections("deploy/web.yaml", &lf, &line_starts(&lf));
        assert_section_invariants(&lf, &found);
        let pairs: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            pairs,
            [
                (
                    "deployment",
                    "prod/web [replicas=2, image=nginx:1.27, ports=8080]"
                ),
                ("hpa", "web [target=web, replicas=2..10]"),
                ("ingress", "web [shop.example.com, paths=/api]"),
                (
                    "secret",
                    "web-env [Opaque, keys: [DB_PASSWORD, STRIPE_KEY, multi]]"
                ),
                ("externalsecret", "web-ext [refresh=1h, keys: [DB_URL]]"),
                ("resource", "Certificate/prod/tls"),
            ]
        );
        let shown_rows = shown("deploy/web.yaml", &lf);
        for forbidden in [b64, live, remote] {
            assert!(
                !shown_rows.contains(forbidden),
                "leaked {forbidden}:\n{shown_rows}"
            );
        }
        let rejoined: String = found.iter().map(|s| &lf[s.bytes.clone()]).collect();
        assert_eq!(rejoined, lf);

        // CRLF: same rows, spans still tile the file byte for byte.
        let (crlf, ..) = k8s_fixture("\r\n");
        let crlf_found = sections("deploy/web.yaml", &crlf, &line_starts(&crlf));
        assert_section_invariants(&crlf, &crlf_found);
        let crlf_names: Vec<_> = crlf_found
            .iter()
            .map(|s| (s.kind, s.name.as_str()))
            .collect();
        assert_eq!(crlf_names, pairs);
        let rejoined: String = crlf_found.iter().map(|s| &crlf[s.bytes.clone()]).collect();
        assert_eq!(rejoined, crlf);
        let secret_doc = &crlf[crlf_found[3].bytes.clone()];
        assert!(secret_doc.starts_with("---\r\napiVersion: v1\r\nkind: Secret\r\n"));
        assert!(secret_doc.ends_with(&format!("    {live}\r\n")));

        // Snapshot: `--kind` (with long-name aliases and CRD prefixes), `--filter`,
        // byte-exact expansion, and no value side-channel through `--match`.
        let mut snap = crate::snapshot::Snapshot::from_text("deploy/web.yaml", crlf.clone());
        snap.index("deploy/web.yaml").unwrap();
        let rev = snap.revision.clone();
        let only = |kind: &str| {
            snap.page_filtered("", kind, None, 40, 4096)
                .unwrap()
                .display()
        };
        let hpa = only("HorizontalPodAutoscaler");
        assert!(
            hpa.contains("hpa web [target=web, replicas=2..10]"),
            "{hpa}"
        );
        assert!(!hpa.contains("deployment "), "{hpa}");
        let crd = only("certificate");
        assert!(crd.contains("resource Certificate/prod/tls"), "{crd}");
        assert!(!crd.contains("secret "), "{crd}");
        let secrets = only("secret|externalsecret");
        assert!(secrets.contains("secret web-env"), "{secrets}");
        assert!(secrets.contains("externalsecret web-ext"), "{secrets}");
        assert!(!secrets.contains("ingress "), "{secrets}");
        let filtered = snap
            .page_filtered("web-env", "", None, 40, 4096)
            .unwrap()
            .display();
        assert!(filtered.contains("secret web-env"), "{filtered}");
        for forbidden in [b64, live, remote] {
            let page = snap.page(forbidden, None, 40, 4096).unwrap().display();
            assert!(!page.contains(forbidden), "{page}");
            assert!(!page.contains("web-env"), "{forbidden} probed:\n{page}");
        }
        let span = snap.resolve(&format!("{rev}#4"), None, true).unwrap();
        assert_eq!(&snap.text[span], secret_doc);
    }

    #[test]
    fn k8s_single_documents_and_helm_directives() {
        // One manifest: the resource row plus its top-level keys, and `spec.*`
        // children once `spec` is long enough to navigate.
        let single = concat!(
            "apiVersion: apps/v1\n",
            "kind: StatefulSet\n",
            "metadata:\n",
            "  name: db\n",
            "spec:\n",
            "  serviceName: db\n",
            "  replicas: 1\n",
            "  selector:\n",
            "    matchLabels:\n",
            "      app: db\n",
            "  template:\n",
            "    spec:\n",
            "      containers:\n",
            "        - name: pg\n",
            "          image: postgres:16\n",
            "  volumeClaimTemplates:\n",
            "    - metadata:\n",
            "        name: data\n",
        );
        let found = sections("k8s/db.yaml", single, &line_starts(single));
        assert_section_invariants(single, &found);
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names[0],
            ("statefulset", "db [replicas=1, image=postgres:16]")
        );
        assert!(names.contains(&("section", "metadata")), "{names:?}");
        assert!(names.contains(&("section", "spec")), "{names:?}");
        assert!(names.contains(&("section", "spec.template")), "{names:?}");
        let tmpl = found.iter().find(|s| s.name == "spec.template").unwrap();
        assert!(single[tmpl.bytes.clone()].starts_with("  template:\n"));
        assert!(single[tmpl.bytes.clone()].ends_with("image: postgres:16\n"));
        assert_eq!(&single[found[0].bytes.clone()], single);

        // A single Secret lists its keys but never expands or shows values.
        let live = concat!("sk", "_live_", "SINGLEDOC0123456789");
        let secret = format!(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: api\nstringData:\n  TOKEN: {live}\n  OTHER: {live}\n"
        );
        let out = shown("secret.yaml", &secret);
        assert!(!out.contains(live), "{out}");
        assert!(out.contains("api [keys: [OTHER, TOKEN]]"), "{out}");

        // A plain document with `kind:` but no body keeps the generic YAML view.
        let plain = "kind: Note\nmetadata:\n  name: x\nother: 1\n";
        let found = sections("note.yaml", plain, &line_starts(plain));
        assert!(found.iter().all(|s| s.kind != "resource"), "{found:?}");

        // Helm directive-only chunks between separators are not documents.
        let helm = concat!(
            "{{- if .Values.enabled }}\n",
            "---\n",
            "apiVersion: v1\n",
            "kind: Service\n",
            "metadata:\n",
            "  name: {{ .Release.Name }}-svc\n",
            "spec:\n",
            "  type: ClusterIP\n",
            "---\n",
            "{{- end }}\n",
        );
        let docs = split_yaml_docs(helm, &line_starts(helm));
        assert_eq!(docs, vec![(1, 8)]);
    }

    #[test]
    fn makefile_variables_defines_phony_recipe_extent_and_crlf() {
        let token = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789");
        let mk = format!(
            concat!(
                "# Build rules\n",
                "PREFIX ?= /usr/local\n",
                "export GITHUB_TOKEN := {token}\n",
                "SRCS = a.c \\\n",
                "       b.c\n",
                ".PHONY: all clean\n",
                "\n",
                "all: app\n",
                "\n",
                "app: $(SRCS)\n",
                "\tcc -o $@ $^\n",
                "ifeq ($(DEBUG),1)\n",
                "\tstrip app\n",
                "endif\n",
                "\n",
                "# trailing comment\n",
                "include extra.mk\n",
                "clean:\n",
                "\trm -f app\n",
            ),
            token = token
        );
        let found = sections("build/rules.mk", &mk, &line_starts(&mk));
        assert_section_invariants(&mk, &found);
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names,
            [
                ("var", "PREFIX"),
                ("var", "GITHUB_TOKEN"),
                ("var", "SRCS"),
                ("phony", ".PHONY"),
                ("target", "all"),
                ("target", "app"),
                ("target", "clean"),
            ]
        );
        let text_of = |i: usize| &mk[found[i].bytes.clone()];
        let sig_of = |i: usize| &mk[found[i].signature_start..found[i].header_end];
        assert_eq!(sig_of(0), "PREFIX ?= /usr/local\n");
        // Credential variables keep their name but never their value.
        assert_eq!(sig_of(1), "");
        assert!(!found.iter().any(|s| s.name.contains(token)));
        assert_eq!(text_of(2), "SRCS = a.c \\\n       b.c\n");
        assert_eq!(text_of(4), "all: app\n");
        // The recipe spans a conditional and stops before `include`.
        assert_eq!(
            text_of(5),
            "app: $(SRCS)\n\tcc -o $@ $^\nifeq ($(DEBUG),1)\n\tstrip app\nendif\n"
        );
        assert_eq!(text_of(6), "clean:\n\trm -f app\n");

        let crlf = mk.replace('\n', "\r\n");
        let crlf_found = sections("Makefile", &crlf, &line_starts(&crlf));
        assert_section_invariants(&crlf, &crlf_found);
        let crlf_names: Vec<_> = crlf_found
            .iter()
            .map(|s| (s.kind, s.name.as_str()))
            .collect();
        assert_eq!(crlf_names, names);
        assert_eq!(
            &crlf[crlf_found[5].bytes.clone()],
            text_of(5).replace('\n', "\r\n")
        );

        // Snapshot `--kind target` and exact expansion.
        let mut snap = crate::snapshot::Snapshot::from_text("Makefile", crlf.clone());
        snap.index("Makefile").unwrap();
        let rev = snap.revision.clone();
        let targets = snap
            .page_filtered("", "target", None, 40, 4096)
            .unwrap()
            .display();
        assert!(targets.contains("target app"), "{targets}");
        assert!(!targets.contains("var PREFIX"), "{targets}");
        assert!(!targets.contains(token), "{targets}");
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(!page.contains(token), "{page}");
        let span = snap.resolve(&format!("{rev}#6"), None, true).unwrap();
        assert_eq!(&snap.text[span], &crlf[crlf_found[5].bytes.clone()]);
    }

    fn package_json_fixture() -> String {
        let npm_token = concat!("npm_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789");
        let mut deps = String::new();
        for i in 0..6 {
            deps.push_str(&format!("    \"dep-{i}\": \"^1.{i}.0\",\n"));
        }
        deps.push_str("    \"left-pad\": \"1.3.0\"\n");
        format!(
            concat!(
                "{{\n",
                "  \"name\": \"@acme/shop\",\n",
                "  \"version\": \"2.1.0\",\n",
                "  \"private\": true,\n",
                "  \"type\": \"module\",\n",
                "  \"workspaces\": [\"packages/*\", \"apps/*\"],\n",
                "  \"scripts\": {{\n",
                "    \"build\": \"tsc -b\",\n",
                "    \"test\": \"vitest run\",\n",
                "    \"publish:ci\": \"NPM_TOKEN={npm_token} npm publish\"\n",
                "  }},\n",
                "  \"exports\": {{\n",
                "    \".\": {{\n",
                "      \"import\": \"./dist/index.js\",\n",
                "      \"types\": \"./dist/index.d.ts\"\n",
                "    }},\n",
                "    \"./package.json\": \"./package.json\"\n",
                "  }},\n",
                "  \"dependencies\": {{\n",
                "{deps}",
                "  }},\n",
                "  \"devDependencies\": {{\n",
                "    \"typescript\": \"^5.6.0\"\n",
                "  }}\n",
                "}}\n",
            ),
            npm_token = npm_token,
            deps = deps
        )
    }

    #[test]
    fn package_json_groups_metadata_scripts_exports_and_dependencies() {
        let npm_token = concat!("npm_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789");
        let pkg = package_json_fixture();
        let found = sections("web/package.json", &pkg, &line_starts(&pkg));
        assert_section_invariants(&pkg, &found);
        let names: Vec<_> = found.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(
            names,
            [
                ("section", "metadata [@acme/shop@2.1.0, private, module]"),
                ("section", "workspaces [packages/*, apps/*]"),
                ("section", "scripts [3 scripts]"),
                ("script", "build"),
                ("script", "test"),
                ("script", "publish:ci"),
                ("section", "exports [2 subpaths]"),
                ("export", ". [import, types]"),
                ("export", "./package.json"),
                ("deps", "dependencies [7: dep-0, dep-1, dep-2, +4]"),
                ("deps", "devDependencies [1: typescript]"),
            ]
        );
        let text_of = |name: &str| {
            let s = found.iter().find(|s| s.name == name).unwrap();
            (&pkg[s.bytes.clone()], &pkg[s.signature_start..s.header_end])
        };
        assert_eq!(
            text_of("metadata [@acme/shop@2.1.0, private, module]").0,
            "  \"name\": \"@acme/shop\",\n  \"version\": \"2.1.0\",\n  \"private\": true,\n  \"type\": \"module\",\n"
        );
        assert_eq!(
            text_of("build"),
            ("    \"build\": \"tsc -b\",\n", "\"tsc -b\"")
        );
        let (publish, publish_sig) = text_of("publish:ci");
        assert!(publish.contains(npm_token));
        assert!(!publish_sig.contains(npm_token), "{publish_sig}");
        assert!(
            text_of("devDependencies [1: typescript]")
                .0
                .ends_with("  }\n")
        );
        let shown_rows = shown("web/package.json", &pkg);
        assert!(!shown_rows.contains(npm_token), "{shown_rows}");

        // A non-package JSON file with the same keys keeps the generic JSON outline.
        let other = sections("web/other.json", &pkg, &line_starts(&pkg));
        assert!(other.iter().all(|s| s.kind != "deps"), "{other:?}");

        // CRLF keeps rows, and snapshot `--kind deps`/`dependencies` and expansion are exact.
        let crlf = pkg.replace('\n', "\r\n");
        let crlf_found = sections("package.json", &crlf, &line_starts(&crlf));
        assert_section_invariants(&crlf, &crlf_found);
        let crlf_names: Vec<_> = crlf_found
            .iter()
            .map(|s| (s.kind, s.name.as_str()))
            .collect();
        assert_eq!(crlf_names, names);
        let mut snap = crate::snapshot::Snapshot::from_text("package.json", crlf.clone());
        snap.index("package.json").unwrap();
        let rev = snap.revision.clone();
        for kind in ["deps", "dependencies"] {
            let deps = snap
                .page_filtered("", kind, None, 40, 4096)
                .unwrap()
                .display();
            assert!(deps.contains("deps dependencies [7:"), "{deps}");
            assert!(!deps.contains("script "), "{deps}");
        }
        let scripts = snap
            .page_filtered("test", "script", None, 40, 4096)
            .unwrap()
            .display();
        assert!(scripts.contains("script test"), "{scripts}");
        assert!(!scripts.contains("script build"), "{scripts}");
        let page = snap.page("", None, 40, 4096).unwrap().display();
        assert!(!page.contains(npm_token), "{page}");
        let span = snap.resolve(&format!("{rev}#10"), None, true).unwrap();
        assert_eq!(&snap.text[span], &crlf[crlf_found[9].bytes.clone()]);
        assert!(snap.text[crlf_found[9].bytes.clone()].starts_with("  \"dependencies\": {\r\n"));
    }

    #[test]
    fn k8s_json_secret_and_secret_list_outlines_never_leak_values_and_encrypted_data_is_hidden() {
        let blob_a = concat!("c3VwZXItc2VjcmV0", "LWJsb2ItMDAx");
        let blob_b = concat!("QWdCYkNjRGRFZUZm", "R2dIaElpSmo=");
        let blob_c = concat!("c2VhbGVkLXBheWxv", "YWQtOTk5OQ==");

        // 1. Multiline K8s JSON Secret with innocuous data key names must hide ALL values.
        let k8s_secret_json = format!(
            concat!(
                "{{\n",
                "  \"apiVersion\": \"v1\",\n",
                "  \"kind\": \"Secret\",\n",
                "  \"metadata\": {{\n",
                "    \"name\": \"app-creds\",\n",
                "    \"namespace\": \"prod\"\n",
                "  }},\n",
                "  \"data\": {{\n",
                "    \"CONFIG_BLOB\": \"{blob_a}\",\n",
                "    \"EXTRA_FIELD\": \"{blob_b}\"\n",
                "  }}\n",
                "}}\n"
            ),
            blob_a = blob_a,
            blob_b = blob_b
        );
        let sec_found = sections(
            "k8s/secret.json",
            &k8s_secret_json,
            &line_starts(&k8s_secret_json),
        );
        assert_section_invariants(&k8s_secret_json, &sec_found);
        assert!(
            sec_found.iter().all(|s| s.signature_start == s.header_end),
            "K8s JSON Secret must emit empty signatures: {sec_found:?}"
        );
        let sec_page = outline_page("k8s/secret.json", &k8s_secret_json);
        for forbidden in [blob_a, blob_b] {
            assert!(
                !sec_page.contains(forbidden),
                "leaked {forbidden}:\n{sec_page}"
            );
        }

        // 2. Single-line compact K8s JSON Secret must NOT leak via Snapshot text-page fallback.
        let compact_secret = format!(
            "{{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"data\":{{\"CONFIG_BLOB\":\"{blob_a}\"}}}}\n"
        );
        let compact_page = outline_page("k8s/compact.json", &compact_secret);
        assert!(
            !compact_page.contains(blob_a),
            "compact K8s JSON Secret leaked:\n{compact_page}"
        );

        // 3. K8s JSON SecretList and mixed List containing Secret / ExternalSecret / SealedSecret.
        let secret_list_json = format!(
            concat!(
                "{{\n",
                "  \"apiVersion\": \"v1\",\n",
                "  \"kind\": \"SecretList\",\n",
                "  \"items\": [\n",
                "    {{\n",
                "      \"apiVersion\": \"v1\",\n",
                "      \"kind\": \"Secret\",\n",
                "      \"data\": {{ \"RAW_BLOB\": \"{blob_a}\" }}\n",
                "    }}\n",
                "  ]\n",
                "}}\n"
            ),
            blob_a = blob_a
        );
        let sl_page = outline_page("k8s/secret-list.json", &secret_list_json);
        assert!(!sl_page.contains(blob_a), "SecretList leaked:\n{sl_page}");

        for item_kind in ["Secret", "ExternalSecret", "SealedSecret"] {
            let mixed_list_json = format!(
                concat!(
                    "{{\n",
                    "  \"apiVersion\": \"v1\",\n",
                    "  \"kind\": \"List\",\n",
                    "  \"items\": [\n",
                    "    {{ \"apiVersion\": \"v1\", \"kind\": \"ConfigMap\", \"data\": {{ \"mode\": \"prod\" }} }},\n",
                    "    {{ \"apiVersion\": \"v1\", \"kind\": \"{item_kind}\", \"data\": {{ \"RAW_BLOB\": \"{blob_c}\" }} }}\n",
                    "  ]\n",
                    "}}\n"
                ),
                item_kind = item_kind,
                blob_c = blob_c
            );
            let ml_found = sections(
                "k8s/list.json",
                &mixed_list_json,
                &line_starts(&mixed_list_json),
            );
            assert_section_invariants(&mixed_list_json, &ml_found);
            assert!(
                ml_found.iter().all(|s| s.signature_start == s.header_end),
                "List with {item_kind} must hide all signatures: {ml_found:?}"
            );
            let ml_page = outline_page("k8s/list.json", &mixed_list_json);
            assert!(
                !ml_page.contains(blob_c),
                "List with {item_kind} leaked:\n{ml_page}"
            );
        }

        // Non-secret K8s List keeps normal signatures.
        let plain_list = concat!(
            "{\n",
            "  \"apiVersion\": \"v1\",\n",
            "  \"kind\": \"List\",\n",
            "  \"items\": [\n",
            "    { \"apiVersion\": \"v1\", \"kind\": \"ConfigMap\", \"data\": { \"mode\": \"prod\" } }\n",
            "  ]\n",
            "}\n"
        );
        let pl_found = sections("k8s/plain-list.json", plain_list, &line_starts(plain_list));
        assert!(
            pl_found.iter().any(|s| s.header_end > s.signature_start),
            "plain K8s List should keep non-sensitive signatures: {pl_found:?}"
        );

        // 4. `encryptedData` is treated as a YAML secret data key even outside SealedSecret kind.
        assert!(yaml_is_secret_data_key("encryptedData"));
        let yaml_enc = format!(
            "metadata:\n  name: app\nencryptedData: {{ payload: \"{blob_c}\" }}\nother:\n  enabled: true\n"
        );
        let enc_page = outline_page("k8s/custom.yaml", &yaml_enc);
        assert!(
            !enc_page.contains(blob_c),
            "YAML encryptedData leaked:\n{enc_page}"
        );
    }

    #[test]
    fn env_file_variants_and_vendor_tokens_in_dockerfile_makefile_justfile_never_leak() {
        for path in [
            ".env",
            ".env.local",
            ".env-prod",
            ".env_staging",
            ".envrc",
            "deploy/.ENV-PROD",
            "config/app.env",
        ] {
            assert!(is_env_file(path), "expected is_env_file({path}) == true");
        }
        for path in ["env.txt", "my.envrc.bak", "settings.json"] {
            assert!(!is_env_file(path), "expected is_env_file({path}) == false");
        }

        let env_val = concat!("SuperSecret", "EnvVal8842");
        let env_body = format!("export APP_MODE={env_val}\nexport REGION=us-east-1\n");
        for path in [".env-prod", ".env_local", ".envrc"] {
            let found = sections(path, &env_body, &line_starts(&env_body));
            assert_section_invariants(&env_body, &found);
            let page = outline_page(path, &env_body);
            assert!(!page.contains(env_val), "{path} leaked:\n{page}");
            assert!(page.contains("APP_MODE"), "{path} should list key:\n{page}");
        }

        // Vendor tokens detected by `justless_core::redact::finds_secret` must never leak
        // in Dockerfile, Makefile, or Justfile outlines via `hide_sensitive_signatures`.
        let whsec = concat!("whsec_", "k9Qp3mX7vR2nL8wZ", "4tY6bH1cF5jD9sK2");
        let gsk = concat!(
            "gsk_",
            "k9Qp3mX7vR2nL8wZ",
            "4tY6bH1cF5jD9sK2",
            "uN8pM3qW7rT4vX6z"
        );
        let xai = concat!("xai-", "m4K9pQ2xV7rN1wZ8", "cT5bH3jF6sL0dY9u", "P2qW4eR7");
        for tok in [whsec, gsk, xai] {
            assert!(
                justless_core::redact::finds_secret(tok),
                "test token must trigger finds_secret: {tok}"
            );
        }

        let dockerfile = format!(
            concat!(
                "ENV HOOK_ENDPOINT={whsec}\n",
                "FROM rust:1.85 AS builder\n",
                "RUN cargo build\n",
                "FROM debian:bookworm-slim\n",
                "COPY --from=builder /app /app\n"
            ),
            whsec = whsec
        );
        let df_page = outline_page("Dockerfile", &dockerfile);
        assert!(
            !df_page.contains(whsec),
            "Dockerfile outline leaked whsec token:\n{df_page}"
        );

        let makefile = format!(
            concat!(
                "GROQ_VAL := {gsk}\n",
                "build:\n",
                "\tcargo build\n",
                "test:\n",
                "\tcargo test\n"
            ),
            gsk = gsk
        );
        let mk_page = outline_page("Makefile", &makefile);
        assert!(
            !mk_page.contains(gsk),
            "Makefile outline leaked gsk token:\n{mk_page}"
        );

        let justfile = format!(
            concat!(
                "xai_val := \"{xai}\"\n",
                "build:\n",
                "    cargo build\n",
                "test:\n",
                "    cargo test\n"
            ),
            xai = xai
        );
        let jf_page = outline_page("Justfile", &justfile);
        assert!(
            !jf_page.contains(xai),
            "Justfile outline leaked xai token:\n{jf_page}"
        );
    }
}
