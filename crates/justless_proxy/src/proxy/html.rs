//! Deterministic, zero-dependency HTML and browser DOM snapshot compactor.
//!
//! Strips non-semantic HTML bloat (`<script>`, `<style>`, `<noscript>`,
//! `<template>`, decorative `<svg>`, HTML comments, `<meta>`/`<link>` head
//! noise, inline `data:*;base64,...` URIs, inline `style="..."`, long Tailwind
//! utility `class="..."` chains > 40 chars, and noisy `data-*` attributes)
//! while preserving `<title>`, headings `<h1>`-`<h6>`, semantic landmarks
//! (`<main>`, `<nav>`, `<header>`, `<footer>`, `<article>`, `<section>`),
//! links (`href`), forms/inputs/buttons (`id`, `name`, `type`, `placeholder`,
//! `value`, `aria-label`, `role`, `data-testid`, `data-test`), tables,
//! error/alert banners, and readable text cleanly formatted within budget.
//!
//! Strictly fail-closed: returns `None` on XML, standalone SVG, JSX/TSX source
//! code, Rust/C++/TS generics, Markdown, plain prose, binary payloads, or when
//! the compacted DOM does not save at least 25% of original bytes within budget.

use std::borrow::Cow;
use std::fmt::Write as _;

/// Upper bound on HTML payload inspected (matches `compact::MAX_STRUCTURED_BYTES`).
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
/// Minimum HTML payload size eligible for DOM compaction.
const MIN_HTML_BYTES: usize = 256;
/// Minimum percentage of bytes that must be saved to accept HTML compaction.
const MIN_HTML_SAVED_PERCENT: usize = 25;
/// Maximum normalized length of a preserved `class="..."` attribute.
const MAX_CLASS_LEN: usize = 40;
/// Maximum normalized length of any preserved attribute value.
const MAX_ATTR_VALUE_LEN: usize = 160;
/// Maximum open-element nesting depth to prevent pathological stack growth.
const MAX_NESTING_DEPTH: usize = 96;
/// Maximum inline element line width before wrapping children across lines.
const MAX_INLINE_LINE_BYTES: usize = 140;
/// Maximum visual indentation depth (in 2-space steps).
const MAX_INDENT_LEVEL: usize = 6;
/// Maximum bytes scanned for a single HTML tag before treating it as unclosed.
const MAX_TAG_SCAN_BYTES: usize = 64 * 1024;

const HTML_HEADER: &str = "[html: compact DOM]\n";

/// Compacts an unambiguous HTML document or browser DOM snapshot cleanly within
/// `budget` bytes. Returns `None` if `text` is not unambiguous HTML or if the
/// compacted output cannot save at least 25% while fitting strictly in `budget`.
pub(super) fn compact_html(text: &str, budget: usize) -> Option<String> {
    if text.len() < MIN_HTML_BYTES
        || text.len() > MAX_HTML_BYTES
        || budget < 128
        || text.contains('\0')
    {
        return None;
    }
    if !looks_like_html(text) {
        return None;
    }

    let mut nodes = parse_html(text);
    prune_nodes(&mut nodes, false);
    collapse_adjacent_text(&mut nodes);
    if nodes.is_empty() {
        return None;
    }

    let mut rendered_body = String::with_capacity(budget.min(text.len()));
    render_nodes(&nodes, 0, &mut rendered_body);
    let rendered_body = rendered_body.trim();
    if rendered_body.is_empty() {
        return None;
    }

    let full = format!("{HTML_HEADER}{rendered_body}\n");
    let final_out = if full.len() <= budget {
        full
    } else {
        bound_html_output(rendered_body, budget)?
    };

    if final_out.len() > budget || final_out.len() >= text.len() {
        return None;
    }
    if final_out.len().saturating_mul(100) > text.len().saturating_mul(100 - MIN_HTML_SAVED_PERCENT)
    {
        return None;
    }
    Some(final_out)
}

// ---------------------------------------------------------------------------
// Strict fail-closed HTML/DOM detection

/// Returns `true` only for unambiguous HTML documents or HTML DOM fragments.
/// Rejects XML, standalone SVG, JSX/TSX source code, Rust/C++ generics,
/// Markdown documents, and plain prose.
pub(super) fn looks_like_html(text: &str) -> bool {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    if trimmed.is_empty() {
        return false;
    }

    // Immediate rejection of XML declarations, standalone SVG, and common code/doc preambles.
    let probe_end = trimmed.floor_char_boundary(trimmed.len().min(64));
    let head = &trimmed[..probe_end];
    let head_lower = head.to_ascii_lowercase();
    if head_lower.starts_with("<?xml")
        || head_lower.starts_with("<svg")
        || head_lower.starts_with("<rss")
        || head_lower.starts_with("<feed")
        || head_lower.starts_with("<soap:")
        || head_lower.starts_with("<project")
        || head_lower.starts_with("<plist")
        || head_lower.starts_with("<manifest")
        || head_lower.starts_with("<configuration")
        || starts_with_code_preamble(trimmed)
    {
        return false;
    }

    // Skip optional leading HTML comments when checking for `<!doctype html` / `<html`.
    let after_comments = skip_leading_comments_and_ws(trimmed);
    let after_lower = after_comments
        [..after_comments.floor_char_boundary(after_comments.len().min(20))]
        .to_ascii_lowercase();
    let has_doc_preamble = starts_with_doctype_html(&after_lower)
        || (after_lower.starts_with("<html")
            && after_comments
                .as_bytes()
                .get(5)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/'));

    // Fragments without `<!doctype html>` or `<html>` MUST start with `<`.
    if !has_doc_preamble && !after_comments.starts_with('<') {
        return false;
    }

    // Single fast scan over tags (skipping `<script>` / `<style>` / comments) to
    // gather tag statistics and detect JSX/TSX/XML/generics syntax.
    let bytes = after_comments.as_bytes();
    let mut i = 0usize;
    let mut known_tags = 0usize;
    let mut closing_known_tags = 0usize;
    let mut structural_tags = 0usize;
    let mut unknown_tags = 0usize;
    let mut pascal_tags = 0usize;
    let mut tag_bytes = 0usize;
    let mut jsx_signals = 0usize;
    let mut scanned_tags = 0usize;
    let mut unclosed_tags = 0usize;

    while i < bytes.len() && scanned_tags < 400 {
        let Some(rel_lt) = memchr_byte(&bytes[i..], b'<') else {
            break;
        };
        let lt = i + rel_lt;

        // Check non-tag text gap before `<` for top-level JS/TS statements on fragments.
        if !has_doc_preamble && lt > i {
            let text_gap = &after_comments[i..lt];
            if has_code_statement_line(text_gap) {
                return false;
            }
        }

        if bytes[lt..].starts_with(b"<!--") {
            if let Some(end) = find_comment_end(bytes, lt) {
                i = end;
            } else {
                break;
            }
            continue;
        }
        if bytes[lt..].starts_with(b"<!") || bytes[lt..].starts_with(b"<?") {
            if let Some(end) = find_tag_end(bytes, lt) {
                i = end;
            } else {
                break;
            }
            continue;
        }

        let mut p = lt + 1;
        let is_closing = bytes.get(p) == Some(&b'/');
        if is_closing {
            p += 1;
        }
        // Empty JSX fragment `<>` or `</>`.
        if bytes.get(p) == Some(&b'>') {
            return false;
        }
        let name_start = p;
        while p < bytes.len()
            && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'-' | b':' | b'_'))
        {
            p += 1;
        }
        if p == name_start || !bytes[name_start].is_ascii_alphabetic() {
            i = lt + 1;
            continue;
        }
        let raw_name = &after_comments[name_start..p];
        let Some(tag_end) = find_tag_end(bytes, lt) else {
            scanned_tags += 1;
            unclosed_tags += 1;
            if lt.saturating_add(MAX_TAG_SCAN_BYTES) >= bytes.len()
                || unclosed_tags >= 8
                || memchr_byte(&bytes[lt + 1..], b'>').is_none()
            {
                break;
            }
            i = lt + 1;
            continue;
        };
        let raw_tag = &after_comments[lt..tag_end];
        let lower_name = raw_name.to_ascii_lowercase();

        // Detect PascalCase JSX/XML component names (`<MyButton>`, `<PropertyGroup>`).
        if is_pascal_case_tag(raw_name) {
            pascal_tags += 1;
        }

        // Detect unambiguous JSX attribute syntax (`className=`, `onClick={`, `{...props}`).
        if !is_closing && has_jsx_tag_syntax(raw_tag) {
            jsx_signals += 1;
        }

        if is_known_html_tag(&lower_name) {
            known_tags += 1;
            if is_closing {
                closing_known_tags += 1;
            }
            if is_structural_html_tag(&lower_name) {
                structural_tags += 1;
            }
        } else if is_custom_web_component(&lower_name) {
            // Valid HTML5 custom element (`<app-root>`, `<turbo-frame>`).
            known_tags += 1;
            if is_closing {
                closing_known_tags += 1;
            }
        } else {
            unknown_tags += 1;
        }

        tag_bytes += tag_end - lt;
        scanned_tags += 1;
        i = tag_end;

        // Skip raw `<script>` / `<style>` bodies and inline `<svg>` subtrees so
        // JS code or SVG child tags (`<path>`, `<linearGradient>`, etc.) never
        // trigger JSX/XML heuristics inside real HTML DOM fragments.
        if !is_closing && !raw_tag.ends_with("/>") {
            if matches!(lower_name.as_str(), "script" | "style") {
                i = skip_until_close_tag(bytes, i, &lower_name);
            } else if lower_name == "svg" {
                i = skip_nested_tag(bytes, i, "svg");
            }
        }
    }

    if has_doc_preamble {
        // Explicit `<!doctype html>` or `<html>` with real HTML closing tags and
        // without JSX syntax.
        return jsx_signals == 0 && known_tags >= 3 && closing_known_tags >= 1;
    }

    // Fragment without `<!doctype html>` / `<html>`: require strict HTML purity.
    if jsx_signals > 0 || pascal_tags > 0 {
        return false;
    }
    if known_tags < 6 || closing_known_tags < 2 || structural_tags == 0 {
        return false;
    }
    // At least 80% of tags must be standard HTML5 / web-component tags (rejects XML/SOAP).
    if unknown_tags.saturating_mul(4) > known_tags {
        return false;
    }
    // Ensure meaningful markup density in the scanned slice (rejects prose with a few tags).
    let scanned_span = i.max(1);
    tag_bytes.saturating_mul(20) >= scanned_span
}

fn starts_with_doctype_html(lower: &str) -> bool {
    let Some(rest) = lower.strip_prefix("<!doctype") else {
        return false;
    };
    let rest = rest.trim_start();
    rest.starts_with("html")
        && rest
            .as_bytes()
            .get(4)
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>')
}

fn starts_with_code_preamble(s: &str) -> bool {
    [
        "import ",
        "export ",
        "const ",
        "let ",
        "var ",
        "function ",
        "async function ",
        "class ",
        "interface ",
        "type ",
        "declare ",
        "pub ",
        "fn ",
        "use ",
        "mod ",
        "struct ",
        "enum ",
        "impl ",
        "def ",
        "from ",
        "package ",
        "#include",
        "//",
        "/*",
        "'use client'",
        "\"use client\"",
        "'use server'",
        "\"use server\"",
    ]
    .iter()
    .any(|prefix| s.starts_with(prefix))
}

fn has_code_statement_line(text: &str) -> bool {
    text.lines().any(|line| {
        let t = line.trim_start();
        [
            "import ",
            "export default ",
            "export function ",
            "export const ",
            "export class ",
            "export interface ",
            "export type ",
            "function ",
            "const ",
            "interface ",
            "pub fn ",
            "impl ",
        ]
        .iter()
        .any(|kw| t.starts_with(kw))
    })
}

fn is_pascal_case_tag(raw_name: &str) -> bool {
    let bytes = raw_name.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_uppercase()
        && bytes[1..].iter().any(u8::is_ascii_lowercase)
}

fn has_jsx_tag_syntax(raw_tag: &str) -> bool {
    // Scan attributes outside quoted strings for JSX-only patterns:
    // `className=`, `attr={...}`, or `{...props}`.
    let bytes = raw_tag.as_bytes();
    let mut i = 1usize;
    // Skip tag name.
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
        i += 1;
    }
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'{' => {
                // `{...spread}` or `attr={expr}` outside quotes inside a tag is JSX.
                if bytes[i..].starts_with(b"{...") {
                    return true;
                }
                let before = raw_tag[..i].trim_end();
                if before.ends_with('=') {
                    return true;
                }
            }
            b'c' if bytes[i..].starts_with(b"className") => {
                let prev_ws = i > 0 && bytes[i - 1].is_ascii_whitespace();
                let next_eq = raw_tag[i + 9..].trim_start().starts_with('=');
                if prev_ws && next_eq {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn skip_leading_comments_and_ws(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if s.starts_with("<!--") {
            if let Some(end) = find_comment_end(s.as_bytes(), 0) {
                s = &s[end..];
                continue;
            }
            return "";
        }
        return s;
    }
}

fn is_custom_web_component(lower: &str) -> bool {
    lower.contains('-')
        && !lower.contains(':')
        && lower.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && lower
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_structural_html_tag(lower: &str) -> bool {
    matches!(
        lower,
        "html"
            | "head"
            | "body"
            | "div"
            | "main"
            | "section"
            | "article"
            | "nav"
            | "header"
            | "footer"
            | "aside"
            | "form"
            | "table"
            | "ul"
            | "ol"
            | "dialog"
    )
}

fn is_known_html_tag(lower: &str) -> bool {
    matches!(
        lower,
        "a" | "abbr"
            | "address"
            | "area"
            | "article"
            | "aside"
            | "audio"
            | "b"
            | "base"
            | "bdi"
            | "bdo"
            | "blockquote"
            | "body"
            | "br"
            | "button"
            | "canvas"
            | "caption"
            | "cite"
            | "code"
            | "col"
            | "colgroup"
            | "data"
            | "datalist"
            | "dd"
            | "del"
            | "details"
            | "dfn"
            | "dialog"
            | "div"
            | "dl"
            | "dt"
            | "em"
            | "embed"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hgroup"
            | "hr"
            | "html"
            | "i"
            | "iframe"
            | "img"
            | "input"
            | "ins"
            | "kbd"
            | "label"
            | "legend"
            | "li"
            | "link"
            | "main"
            | "map"
            | "mark"
            | "menu"
            | "meta"
            | "meter"
            | "nav"
            | "noscript"
            | "object"
            | "ol"
            | "optgroup"
            | "option"
            | "output"
            | "p"
            | "param"
            | "picture"
            | "pre"
            | "progress"
            | "q"
            | "rp"
            | "rt"
            | "ruby"
            | "s"
            | "samp"
            | "script"
            | "search"
            | "section"
            | "select"
            | "slot"
            | "small"
            | "source"
            | "span"
            | "strong"
            | "style"
            | "sub"
            | "summary"
            | "sup"
            | "svg"
            | "table"
            | "tbody"
            | "td"
            | "template"
            | "textarea"
            | "tfoot"
            | "th"
            | "thead"
            | "time"
            | "title"
            | "tr"
            | "track"
            | "u"
            | "ul"
            | "var"
            | "video"
            | "wbr"
    )
}

fn is_void_tag(lower: &str) -> bool {
    matches!(
        lower,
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

fn is_dropped_void_tag(lower: &str) -> bool {
    matches!(
        lower,
        "area"
            | "base"
            | "col"
            | "embed"
            | "hr"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_block_tag(lower: &str) -> bool {
    matches!(
        lower,
        "html"
            | "head"
            | "body"
            | "title"
            | "div"
            | "main"
            | "section"
            | "article"
            | "nav"
            | "header"
            | "footer"
            | "aside"
            | "search"
            | "form"
            | "fieldset"
            | "legend"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "caption"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "p"
            | "blockquote"
            | "pre"
            | "details"
            | "summary"
            | "dialog"
            | "figure"
            | "figcaption"
            | "address"
            | "select"
            | "optgroup"
            | "option"
            | "textarea"
            | "input"
            | "button"
            | "label"
    )
}

fn is_inline_unwrap_tag(lower: &str) -> bool {
    matches!(
        lower,
        "span" | "b" | "i" | "u" | "em" | "strong" | "small" | "mark" | "bdi" | "bdo" | "picture"
    )
}

// ---------------------------------------------------------------------------
// Lightweight iterative HTML DOM parser

#[derive(Debug)]
enum Node {
    Element(Element),
    Text(String),
}

#[derive(Debug)]
struct Element {
    tag: String,
    attrs: Vec<(String, Option<String>)>,
    children: Vec<Node>,
    void: bool,
}

impl Element {
    fn is_interactive(&self) -> bool {
        if matches!(
            self.tag.as_str(),
            "a" | "button" | "summary" | "label" | "option"
        ) {
            return true;
        }
        self.attrs.iter().any(|(k, v)| {
            k == "role"
                && v.as_deref().is_some_and(|role| {
                    matches!(
                        role.to_ascii_lowercase().as_str(),
                        "button" | "link" | "menuitem" | "tab" | "checkbox" | "radio" | "switch"
                    )
                })
        })
    }
}

fn parse_html(text: &str) -> Vec<Node> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bytes = text.as_bytes();
    let mut root: Vec<Node> = Vec::new();
    let mut stack: Vec<Element> = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(rel_lt) = memchr_byte(&bytes[i..], b'<') else {
            push_text(&mut root, &mut stack, &text[i..]);
            break;
        };
        let lt = i + rel_lt;
        if lt > i {
            push_text(&mut root, &mut stack, &text[i..lt]);
        }

        // Comment `<!-- ... -->`
        if bytes[lt..].starts_with(b"<!--") {
            i = find_comment_end(bytes, lt).unwrap_or(bytes.len());
            continue;
        }
        // DOCTYPE / declaration / processing instruction
        if bytes[lt..].starts_with(b"<!") || bytes[lt..].starts_with(b"<?") {
            i = find_tag_end(bytes, lt).unwrap_or(bytes.len());
            continue;
        }

        let mut p = lt + 1;
        let is_closing = bytes.get(p) == Some(&b'/');
        if is_closing {
            p += 1;
        }
        let name_start = p;
        while p < bytes.len()
            && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'-' | b':' | b'_'))
        {
            p += 1;
        }
        if p == name_start || !bytes[name_start].is_ascii_alphabetic() {
            // Stray `<` in text content.
            push_text(&mut root, &mut stack, "<");
            i = lt + 1;
            continue;
        }
        let Some(tag_end) = find_tag_end(bytes, lt) else {
            push_text(&mut root, &mut stack, &text[lt..]);
            break;
        };
        let tag = text[name_start..p].to_ascii_lowercase();

        if is_closing {
            close_element(&mut root, &mut stack, &tag);
            i = tag_end;
            continue;
        }

        let raw_inner = &text[p..tag_end - 1];
        let self_closing = raw_inner.trim_end().ends_with('/');
        let attr_slice = if self_closing {
            raw_inner.trim_end().strip_suffix('/').unwrap_or(raw_inner)
        } else {
            raw_inner
        };

        // Raw noise blocks: skip entire body until closing tag.
        if matches!(tag.as_str(), "script" | "style" | "noscript" | "template") {
            i = if self_closing {
                tag_end
            } else {
                skip_until_close_tag(bytes, tag_end, &tag)
            };
            continue;
        }

        // `<svg>`: replace with `[svg]` if inside an interactive element, else drop.
        if tag == "svg" {
            if stack.iter().any(Element::is_interactive) {
                push_text(&mut root, &mut stack, " [svg] ");
            }
            i = if self_closing {
                tag_end
            } else {
                skip_nested_tag(bytes, tag_end, "svg")
            };
            continue;
        }

        // `<br>` becomes a whitespace separator instead of empty line clutter.
        if tag == "br" {
            push_text(&mut root, &mut stack, " ");
            i = tag_end;
            continue;
        }

        if is_dropped_void_tag(&tag) {
            i = tag_end;
            continue;
        }

        // Handle HTML5 implicit optional closing tags (`<li>`, `<td>`, `<th>`, `<tr>`, `<p>`, `<option>`).
        implicit_auto_close(&mut root, &mut stack, &tag);

        let attrs = parse_filtered_attrs(attr_slice);
        let void = is_void_tag(&tag) || self_closing;
        let elem = Element {
            tag,
            attrs,
            children: Vec::new(),
            void,
        };

        if void || stack.len() >= MAX_NESTING_DEPTH {
            push_node(&mut root, &mut stack, Node::Element(elem));
        } else {
            stack.push(elem);
        }
        i = tag_end;
    }

    while let Some(elem) = stack.pop() {
        push_node(&mut root, &mut stack, Node::Element(elem));
    }
    root
}

fn push_node(root: &mut Vec<Node>, stack: &mut [Element], node: Node) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else {
        root.push(node);
    }
}

fn push_text(root: &mut Vec<Node>, stack: &mut [Element], raw: &str) {
    if raw.is_empty() {
        return;
    }
    let scrubbed = replace_base64_data_uris(raw);
    let normalized = normalize_text(&scrubbed);
    if normalized.is_empty() {
        return;
    }
    let target = stack.last_mut().map_or(root, |parent| &mut parent.children);
    if let Some(Node::Text(prev)) = target.last_mut() {
        if !prev.ends_with(' ') && !normalized.starts_with(' ') {
            prev.push(' ');
        }
        prev.push_str(normalized.trim_start());
    } else {
        target.push(Node::Text(normalized));
    }
}

fn close_element(root: &mut Vec<Node>, stack: &mut Vec<Element>, tag: &str) {
    let search_floor = stack.len().saturating_sub(16);
    let Some(pos) = stack[search_floor..]
        .iter()
        .rposition(|el| el.tag == tag)
        .map(|rel| search_floor + rel)
    else {
        return;
    };
    while stack.len() > pos {
        if let Some(elem) = stack.pop() {
            push_node(root, stack, Node::Element(elem));
        }
    }
}

fn implicit_auto_close(root: &mut Vec<Node>, stack: &mut Vec<Element>, next_tag: &str) {
    let Some(top) = stack.last() else {
        return;
    };
    let should_close = match next_tag {
        "li" => top.tag == "li",
        "option" => top.tag == "option",
        "p" => top.tag == "p",
        "td" | "th" => matches!(top.tag.as_str(), "td" | "th"),
        "tr" => matches!(top.tag.as_str(), "td" | "th" | "tr"),
        "dt" | "dd" => matches!(top.tag.as_str(), "dt" | "dd"),
        _ => false,
    };
    if should_close {
        if next_tag == "tr" && matches!(top.tag.as_str(), "td" | "th") {
            close_element(root, stack, "tr");
        } else if let Some(elem) = stack.pop() {
            push_node(root, stack, Node::Element(elem));
        }
    }
}

// ---------------------------------------------------------------------------
// Attribute parsing & filtering

fn parse_filtered_attrs(raw: &str) -> Vec<(String, Option<String>)> {
    let mut attrs: Vec<(String, Option<String>)> = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'>' | b'/')
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name = raw[name_start..i].to_ascii_lowercase();

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                let val = &raw[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(val)
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                Some(&raw[val_start..i])
            }
        } else {
            None
        };

        if attrs.iter().any(|(existing, _)| existing == &name) {
            continue;
        }
        if let Some(filtered) = filter_attr(&name, value) {
            attrs.push((name, filtered));
        }
    }
    attrs
}

fn filter_attr(name: &str, raw_value: Option<&str>) -> Option<Option<String>> {
    // Boolean semantic attributes kept even without an explicit value.
    if is_boolean_attr(name) {
        let Some(val) = raw_value else {
            return Some(None);
        };
        let norm = normalize_ws(val);
        if norm.is_empty() || norm.eq_ignore_ascii_case(name) || norm.eq_ignore_ascii_case("true") {
            return Some(None);
        }
        if norm.eq_ignore_ascii_case("false") {
            return None;
        }
        return Some(Some(truncate_attr(&norm, MAX_ATTR_VALUE_LEN)));
    }

    if name == "class" {
        let norm = normalize_ws(raw_value?);
        if norm.is_empty() || norm.len() > MAX_CLASS_LEN {
            return None;
        }
        return Some(Some(norm));
    }

    if !is_preserved_attr(name) {
        return None;
    }

    let raw = raw_value?;
    let scrubbed = replace_base64_data_uris(raw);
    let norm = normalize_ws(&scrubbed);
    if norm.is_empty() {
        return None;
    }
    Some(Some(truncate_attr(&norm, MAX_ATTR_VALUE_LEN)))
}

fn is_boolean_attr(name: &str) -> bool {
    matches!(
        name,
        "disabled" | "checked" | "selected" | "required" | "readonly" | "multiple"
    )
}

fn is_preserved_attr(name: &str) -> bool {
    matches!(
        name,
        "id" | "data-testid"
            | "data-test"
            | "role"
            | "aria-label"
            | "aria-labelledby"
            | "aria-describedby"
            | "aria-live"
            | "aria-invalid"
            | "aria-errormessage"
            | "aria-expanded"
            | "aria-selected"
            | "aria-checked"
            | "aria-current"
            | "aria-disabled"
            | "aria-pressed"
            | "href"
            | "src"
            | "alt"
            | "title"
            | "name"
            | "type"
            | "placeholder"
            | "value"
            | "action"
            | "method"
            | "for"
            | "colspan"
            | "rowspan"
            | "scope"
    )
}

fn truncate_attr(val: &str, max_bytes: usize) -> String {
    if val.len() <= max_bytes {
        return val.to_owned();
    }
    let cut = val.floor_char_boundary(max_bytes.saturating_sub(3));
    format!("{}…", &val[..cut])
}

/// Replaces inline `data:<media>;base64,<payload>` URIs with `[data-uri]`.
fn replace_base64_data_uris(input: &str) -> Cow<'_, str> {
    if !contains_ascii_ci(input.as_bytes(), b";base64,") {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len().min(512));
    let mut cursor = 0usize;
    let mut pos = 0usize;

    while pos + 5 < bytes.len() {
        if bytes[pos..].len() >= 5 && bytes[pos..pos + 5].eq_ignore_ascii_case(b"data:") {
            let search_end = (pos + 96).min(bytes.len());
            if let Some(rel_b64) = find_ascii_ci(&bytes[pos + 5..search_end], b";base64,") {
                let header = &bytes[pos + 5..pos + 5 + rel_b64];
                let valid_media = header.iter().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'/' | b'+' | b'-' | b'.' | b';' | b'=')
                });
                if valid_media {
                    let mut end = pos + 5 + rel_b64 + b";base64,".len();
                    while end < bytes.len() && is_data_uri_payload_byte(bytes[end]) {
                        end += 1;
                    }
                    out.push_str(&input[cursor..pos]);
                    out.push_str("[data-uri]");
                    cursor = end;
                    pos = end;
                    continue;
                }
            }
        }
        pos += 1;
    }
    if cursor == 0 {
        return Cow::Borrowed(input);
    }
    out.push_str(&input[cursor..]);
    Cow::Owned(out)
}

fn is_data_uri_payload_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_' | b'%' | b'\r' | b'\n')
}

// ---------------------------------------------------------------------------
// DOM tree pruning & unwrapping

fn prune_nodes(nodes: &mut Vec<Node>, inside_head: bool) {
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes.drain(..) {
        match node {
            Node::Text(text) => {
                if !inside_head && !text.is_empty() {
                    out.push(Node::Text(text));
                }
            }
            Node::Element(mut elem) => {
                let tag = elem.tag.as_str();
                // Inside `<head>`, keep only `<title>`.
                if inside_head {
                    if tag == "title" {
                        prune_nodes(&mut elem.children, false);
                        collapse_adjacent_text(&mut elem.children);
                        if !elem.children.is_empty() {
                            out.push(Node::Element(elem));
                        }
                    }
                    continue;
                }

                if tag == "head" {
                    prune_nodes(&mut elem.children, true);
                    out.extend(elem.children);
                    continue;
                }

                prune_nodes(&mut elem.children, false);
                collapse_adjacent_text(&mut elem.children);

                // Unwrap document root wrappers `<html>` and `<body>`.
                if matches!(tag, "html" | "body") {
                    out.extend(elem.children);
                    continue;
                }

                // Unwrap attribute-less inline presentation wrappers (`<span>`, `<b>`, etc.).
                if elem.attrs.is_empty() && is_inline_unwrap_tag(tag) {
                    out.extend(elem.children);
                    continue;
                }

                // Unwrap attribute-less `<div>` when all its children are block elements.
                if elem.attrs.is_empty()
                    && tag == "div"
                    && !elem.children.is_empty()
                    && elem
                        .children
                        .iter()
                        .all(|child| matches!(child, Node::Element(e) if is_block_tag(&e.tag)))
                {
                    out.extend(elem.children);
                    continue;
                }

                // Drop empty non-void, non-interactive, attribute-less containers.
                let keep_empty = elem.void
                    || !elem.attrs.is_empty()
                    || matches!(
                        tag,
                        "textarea" | "select" | "button" | "td" | "th" | "iframe"
                    );
                if elem.children.is_empty() && !keep_empty {
                    continue;
                }

                // Drop bare `<img>` with no semantic metadata or src.
                if tag == "img" && elem.attrs.is_empty() {
                    continue;
                }

                out.push(Node::Element(elem));
            }
        }
    }
    *nodes = out;
}

fn collapse_adjacent_text(nodes: &mut Vec<Node>) {
    let mut out: Vec<Node> = Vec::with_capacity(nodes.len());
    for node in nodes.drain(..) {
        match node {
            Node::Text(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(Node::Text(prev)) = out.last_mut() {
                    if !prev.ends_with(' ') {
                        prev.push(' ');
                    }
                    prev.push_str(trimmed);
                } else {
                    out.push(Node::Text(trimmed.to_owned()));
                }
            }
            other => out.push(other),
        }
    }
    *nodes = out;
}

// ---------------------------------------------------------------------------
// Clean deterministic rendering

fn render_nodes(nodes: &[Node], depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth.min(MAX_INDENT_LEVEL));
    for node in nodes {
        match node {
            Node::Text(text) => {
                let t = text.trim();
                if !t.is_empty() {
                    out.push_str(&indent);
                    out.push_str(t);
                    out.push('\n');
                }
            }
            Node::Element(elem) => render_element(elem, depth, out),
        }
    }
}

fn render_element(elem: &Element, depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth.min(MAX_INDENT_LEVEL));
    let open = format_open_tag(elem);
    if elem.void {
        out.push_str(&indent);
        out.push_str(&open);
        out.push('\n');
        return;
    }
    if elem.children.is_empty() {
        let _ = writeln!(out, "{indent}{open}</{}>", elem.tag);
        return;
    }
    if let Some(inline) = try_render_inline(elem, &open, MAX_INLINE_LINE_BYTES) {
        out.push_str(&indent);
        out.push_str(&inline);
        out.push('\n');
        return;
    }
    out.push_str(&indent);
    out.push_str(&open);
    out.push('\n');
    render_nodes(&elem.children, depth + 1, out);
    let _ = writeln!(out, "{indent}</{}>", elem.tag);
}

fn format_open_tag(elem: &Element) -> String {
    let mut s = String::with_capacity(elem.tag.len() + elem.attrs.len() * 20 + 2);
    s.push('<');
    s.push_str(&elem.tag);
    for (k, v) in &elem.attrs {
        s.push(' ');
        s.push_str(k);
        if let Some(val) = v {
            s.push_str("=\"");
            for ch in val.chars() {
                if ch == '"' {
                    s.push_str("&quot;");
                } else {
                    s.push(ch);
                }
            }
            s.push('"');
        }
    }
    s.push('>');
    s
}

/// Attempts to render a short leaf/inline element (or a compact `<tr>` row of
/// `<td>`/`<th>` cells) onto a single clean line within `max_bytes`.
fn try_render_inline(elem: &Element, open: &str, max_bytes: usize) -> Option<String> {
    let is_compact_row = elem.tag == "tr"
        && elem
            .children
            .iter()
            .all(|c| matches!(c, Node::Element(e) if matches!(e.tag.as_str(), "td" | "th")));
    if !is_compact_row && has_block_child(&elem.children) {
        return None;
    }
    let mut buf = String::with_capacity(open.len() + 64);
    buf.push_str(open);
    append_inline_children(&elem.children, &mut buf, max_bytes)?;
    buf.push_str("</");
    buf.push_str(&elem.tag);
    buf.push('>');
    (buf.len() <= max_bytes).then_some(buf)
}

fn has_block_child(nodes: &[Node]) -> bool {
    nodes
        .iter()
        .any(|n| matches!(n, Node::Element(e) if is_block_tag(&e.tag)))
}

fn append_inline_children(nodes: &[Node], buf: &mut String, max_bytes: usize) -> Option<()> {
    for (idx, node) in nodes.iter().enumerate() {
        if buf.len() > max_bytes {
            return None;
        }
        match node {
            Node::Text(text) => {
                let t = text.trim();
                if t.is_empty() {
                    continue;
                }
                if idx > 0 && !buf.ends_with(['>', ' ']) {
                    buf.push(' ');
                }
                buf.push_str(t);
            }
            Node::Element(el) => {
                if el
                    .children
                    .iter()
                    .any(|c| matches!(c, Node::Element(inner) if is_block_tag(&inner.tag)))
                {
                    return None;
                }
                if idx > 0 && !matches!(el.tag.as_str(), "td" | "th") && !buf.ends_with(['>', ' '])
                {
                    buf.push(' ');
                }
                buf.push_str(&format_open_tag(el));
                if !el.void {
                    append_inline_children(&el.children, buf, max_bytes)?;
                    buf.push_str("</");
                    buf.push_str(&el.tag);
                    buf.push('>');
                }
            }
        }
    }
    (buf.len() <= max_bytes).then_some(())
}

// ---------------------------------------------------------------------------
// Priority-preserving bounded truncation when cleaned DOM still exceeds budget

fn bound_html_output(body: &str, budget: usize) -> Option<String> {
    const SEP_RESERVE: usize = 48;
    if budget <= HTML_HEADER.len() + SEP_RESERVE + 33 {
        return None;
    }
    // Reserve 1 byte for the guaranteed trailing newline after trimmed `body`.
    let usable_total = budget - HTML_HEADER.len() - 1;
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    if lines.len() < 4 {
        let cut = body.floor_char_boundary(usable_total.saturating_sub(24));
        if cut < 32 {
            return None;
        }
        let combined = format!("{HTML_HEADER}{}\n[… truncated …]\n", &body[..cut]);
        return (combined.len() <= budget).then_some(combined);
    }

    let mut prefix = Vec::with_capacity(lines.len() + 1);
    prefix.push(0usize);
    for l in &lines {
        prefix.push(prefix.last().copied().unwrap_or(0) + l.len());
    }

    // Reserve ~45% for head (<title>, <header>, <nav>, <h1>, leading content),
    // ~20% for tail (summary/<footer>), and ~35% for high-signal middle elements
    // (alerts, errors, forms, headings, data-testid controls).
    let head_cap = usable_total * 45 / 100;
    let tail_cap = usable_total * 20 / 100;

    let mut head_end = 0usize;
    let mut head_bytes = 0usize;
    for line in &lines {
        if head_bytes + line.len() > head_cap {
            break;
        }
        head_bytes += line.len();
        head_end += 1;
    }
    if head_end == 0 && lines[0].len() + SEP_RESERVE < usable_total / 2 {
        head_end = 1;
    }

    let mut tail_start = lines.len();
    let mut tail_bytes = 0usize;
    for idx in (head_end..lines.len()).rev() {
        if tail_bytes + lines[idx].len() > tail_cap {
            break;
        }
        tail_bytes += lines[idx].len();
        tail_start = idx;
    }

    let mut selected: Vec<(usize, usize)> = Vec::new();
    if head_end > 0 {
        selected.push((0, head_end));
    }
    if tail_start < lines.len() {
        selected.push((tail_start, lines.len()));
    }
    selected = merge_ranges(selected);

    // Pull in high-signal middle lines (alerts, errors, headings, forms, testids).
    for (idx, line) in lines.iter().enumerate().take(tail_start).skip(head_end) {
        if !is_high_signal_html_line(line) {
            continue;
        }
        let s = idx.max(head_end);
        let e = (idx + 2).min(tail_start);
        let mut candidate = selected.clone();
        candidate.push((s, e));
        let merged = merge_ranges(candidate);
        if rendered_html_ranges_len(&lines, &prefix, &merged) <= usable_total {
            selected = merged;
        } else {
            // Try just the single marked line.
            let mut single = selected.clone();
            single.push((idx, idx + 1));
            let merged_single = merge_ranges(single);
            if rendered_html_ranges_len(&lines, &prefix, &merged_single) <= usable_total {
                selected = merged_single;
            }
        }
    }

    // Fill any remaining room in head so we never under-utilize budget unnecessarily.
    if let Some(first_range) = selected.first().copied() {
        let limit = selected.get(1).map_or(lines.len(), |&(next_s, _)| next_s);
        let mut cur_end = first_range.1;
        while cur_end < limit {
            let mut cand = selected.clone();
            cand[0].1 = cur_end + 1;
            let merged = merge_ranges(cand);
            if rendered_html_ranges_len(&lines, &prefix, &merged) <= usable_total {
                selected = merged;
                cur_end += 1;
            } else {
                break;
            }
        }
    }

    if selected.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(budget);
    out.push_str(HTML_HEADER);
    render_html_ranges(&lines, &prefix, &selected, &mut out);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    (out.len() <= budget).then_some(out)
}

fn is_high_signal_html_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "role=\"alert\"",
        "role=\"status\"",
        "aria-invalid=\"true\"",
        "class=\"error",
        "class=\"alert",
        "<h1",
        "<h2",
        "<h3",
        "<form",
        "<button",
        "<input",
        "data-testid=",
        "data-test=",
        "error:",
        "failed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.retain(|(s, e)| s < e);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    merged
}

fn html_gap_sep(omitted: usize, prev_ends_nl: bool) -> String {
    let prefix = if prev_ends_nl { "" } else { "\n" };
    let word = if omitted == 1 { "line" } else { "lines" };
    format!("{prefix}[… omitted {omitted} {word} …]\n")
}

fn rendered_html_ranges_len(lines: &[&str], prefix: &[usize], ranges: &[(usize, usize)]) -> usize {
    let mut total = 0usize;
    let mut prev_end: Option<usize> = None;
    for &(s, e) in ranges {
        if let Some(pe) = prev_end
            && s > pe
        {
            let prev_nl = pe > 0 && lines[pe - 1].ends_with('\n');
            total += html_gap_sep(s - pe, prev_nl).len();
        }
        total += prefix[e] - prefix[s];
        prev_end = Some(e);
    }
    total
}

fn render_html_ranges(
    lines: &[&str],
    _prefix: &[usize],
    ranges: &[(usize, usize)],
    out: &mut String,
) {
    let mut prev_end: Option<usize> = None;
    for &(s, e) in ranges {
        if let Some(pe) = prev_end
            && s > pe
        {
            let prev_nl = pe > 0 && lines[pe - 1].ends_with('\n');
            out.push_str(&html_gap_sep(s - pe, prev_nl));
        }
        for line in &lines[s..e] {
            out.push_str(line);
        }
        prev_end = Some(e);
    }
}

// ---------------------------------------------------------------------------
// Low-level byte scanning & whitespace normalization helpers

fn memchr_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    haystack.iter().position(|&b| b == needle)
}

fn find_ascii_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    find_ascii_ci(haystack, needle).is_some()
}

fn find_comment_end(bytes: &[u8], start: usize) -> Option<usize> {
    let from = (start + 4).min(bytes.len());
    bytes[from..]
        .windows(3)
        .position(|w| w == b"-->")
        .map(|rel| from + rel + 3)
}

/// Finds the byte index strictly past the closing `>` of a tag starting at `lt`,
/// ignoring `>` characters inside single- or double-quoted attribute values,
/// bounded to [`MAX_TAG_SCAN_BYTES`] bytes to prevent O(N^2) scans on malformed
/// inputs lacking closing `>` delimiters.
fn find_tag_end(bytes: &[u8], lt: usize) -> Option<usize> {
    let mut i = lt + 1;
    let limit = bytes.len().min(lt.saturating_add(MAX_TAG_SCAN_BYTES));
    let mut quote: Option<u8> = None;
    while i < limit {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(i + 1),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

/// Advances past the matching closing `</tag>` for raw elements (`script`, `style`, etc.).
fn skip_until_close_tag(bytes: &[u8], mut i: usize, tag: &str) -> usize {
    let needle = tag.as_bytes();
    while i < bytes.len() {
        let Some(rel_lt) = memchr_byte(&bytes[i..], b'<') else {
            return bytes.len();
        };
        let lt = i + rel_lt;
        let close_start = lt + 2;
        if bytes.get(lt + 1) == Some(&b'/')
            && close_start + needle.len() <= bytes.len()
            && bytes[close_start..close_start + needle.len()].eq_ignore_ascii_case(needle)
        {
            let after = close_start + needle.len();
            if bytes
                .get(after)
                .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
            {
                return memchr_byte(&bytes[after..], b'>')
                    .map_or(bytes.len(), |rel| after + rel + 1);
            }
        }
        i = lt + 1;
    }
    bytes.len()
}

/// Advances past the matching closing `</tag>` while tracking nested `<tag>` opens (for `<svg>`).
fn skip_nested_tag(bytes: &[u8], mut i: usize, tag: &str) -> usize {
    let needle = tag.as_bytes();
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        let Some(rel_lt) = memchr_byte(&bytes[i..], b'<') else {
            return bytes.len();
        };
        let lt = i + rel_lt;
        if bytes[lt..].starts_with(b"<!--") {
            i = find_comment_end(bytes, lt).unwrap_or(bytes.len());
            continue;
        }
        let is_closing = bytes.get(lt + 1) == Some(&b'/');
        let name_start = lt + 1 + usize::from(is_closing);
        if name_start + needle.len() <= bytes.len()
            && bytes[name_start..name_start + needle.len()].eq_ignore_ascii_case(needle)
        {
            let after = name_start + needle.len();
            if bytes
                .get(after)
                .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
            {
                let Some(tag_end) = find_tag_end(bytes, lt) else {
                    return bytes.len();
                };
                let self_closing =
                    !is_closing && bytes[lt..tag_end - 1].trim_ascii_end().ends_with(b"/");
                if is_closing {
                    depth = depth.saturating_sub(1);
                } else if !self_closing {
                    depth += 1;
                }
                i = tag_end;
                continue;
            }
        }
        i = lt + 1;
    }
    i
}

fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() || ch == '\u{00a0}' {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn normalize_text(s: &str) -> String {
    // Normalize `&nbsp;` runs to spaces before collapsing whitespace.
    let replaced: Cow<'_, str> = if s.contains("&nbsp;") {
        Cow::Owned(s.replace("&nbsp;", " "))
    } else {
        Cow::Borrowed(s)
    };
    normalize_ws(&replaced)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn realistic_playwright_html() -> String {
        let mut html = String::from(
            r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta property="og:title" content="Billing Dashboard">
  <link rel="stylesheet" href="/assets/app-8f92a1.css" integrity="sha384-abc" crossorigin="anonymous">
  <title>Billing Dashboard — Acme Corp</title>
  <style>
    .hero { display: flex; background: linear-gradient(90deg, #111, #333); }
"#,
        );
        for i in 0..80 {
            html.push_str(&format!(
                "    .tw-generated-utility-{i:03} {{ padding: {i}px; margin: {i}px; color: #123456; }}\n"
            ));
        }
        html.push_str("  </style>\n  <script>\n");
        for i in 0..80 {
            html.push_str(&format!(
                "    window.__CHUNK_{i:03}__ = function(a, b) {{ return a < b ? a + {i} : b; }};\n"
            ));
        }
        let base64_blob = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJ".repeat(60);
        html.push_str(&format!(
            r#"  </script>
</head>
<body class="min-h-screen bg-slate-950 text-slate-100 antialiased selection:bg-indigo-500">
  <!-- Server-rendered hydration payload comment -->
  <noscript>Please enable JavaScript to use this dashboard.</noscript>
  <div class="flex flex-col min-h-screen w-full max-w-7xl mx-auto px-4 sm:px-6 lg:px-8" style="background: #0f172a; padding: 24px;" data-hydration-id="h-99182" data-analytics-region="shell">
    <header class="flex items-center justify-between border-b border-slate-800 py-4 px-6 bg-slate-900/80">
      <div class="flex items-center gap-3">
        <img alt="Acme Logo" src="data:image/png;base64,{base64_blob}" class="h-8 w-8 rounded-full shadow-sm border border-slate-700" width="32" height="32">
        <h1>Billing Dashboard</h1>
      </div>
      <nav aria-label="Primary navigation" class="flex items-center gap-6 text-sm font-medium text-slate-300">
        <a href="/invoices" data-testid="nav-invoices" data-track-click="nav_inv">Invoices</a>
        <a href="/settings" data-testid="nav-settings">Settings</a>
      </nav>
    </header>
    <main class="flex-1 py-8 space-y-6 bg-slate-950 text-slate-100">
      <div role="alert" class="error-banner" data-testid="payment-error" style="color: red; border: 1px solid red;">
        <svg viewBox="0 0 24 24" width="20" height="20"><path d="M12 2L2 22h20L12 2zm1 14h-2v2h2v-2zm0-8h-2v6h2V8z"/></svg>
        Payment failed: card ending in 4242 was declined.
      </div>
      <section class="rounded-xl border border-slate-800 bg-slate-900 p-6 shadow-lg">
        <h2>Retry Payment</h2>
        <form action="/api/pay" method="post" data-testid="retry-form">
          <label for="card-email">Billing email</label>
          <input id="card-email" name="email" type="email" value="ops@acme.test" placeholder="you@acme.test" aria-label="Billing email" data-testid="email-input" required>
          <button type="submit" data-testid="retry-submit" aria-label="Retry payment now" class="inline-flex items-center gap-2 rounded-md bg-indigo-600 px-4 py-2 text-sm font-semibold text-white hover:bg-indigo-500">
            <svg viewBox="0 0 16 16"><path d="M1 8h14M9 2l6 6-6 6"/></svg>
            <span>Retry Payment</span>
          </button>
        </form>
      </section>
      <section>
        <h2>Recent Invoices</h2>
        <table>
          <thead><tr><th>ID</th><th>Amount</th><th>Status</th></tr></thead>
          <tbody>
            <tr><td>INV-101</td><td>$120.00</td><td>Declined</td></tr>
            <tr><td>INV-102</td><td>$85.00</td><td>Paid</td></tr>
          </tbody>
        </table>
      </section>
    </main>
    <footer><p>Acme Billing v4.2</p></footer>
  </div>
</body>
</html>
"#
        ));
        html
    }

    #[test]
    fn compacts_playwright_html_over_70_percent_while_preserving_semantics() {
        let html = realistic_playwright_html();
        assert!(html.len() > 12_000, "fixture too small: {}", html.len());

        let compacted = compact_html(&html, 3800).expect("should compact Playwright HTML");
        let saved_pct = (html.len() - compacted.len()) * 100 / html.len();
        assert!(
            saved_pct >= 70,
            "expected >= 70% savings, got {saved_pct}% ({} -> {})",
            html.len(),
            compacted.len()
        );
        assert!(compacted.len() <= 3800);

        // Stripped noise must be gone.
        assert!(!compacted.contains("__CHUNK_000__"));
        assert!(!compacted.contains("tw-generated-utility-"));
        assert!(!compacted.contains("Please enable JavaScript"));
        assert!(!compacted.contains("Server-rendered hydration"));
        assert!(!compacted.contains("iVBORw0KGgo"));
        assert!(!compacted.contains("data-hydration-id"));
        assert!(!compacted.contains("data-track-click"));
        assert!(!compacted.contains("style="));
        assert!(!compacted.contains("bg-slate-950"));
        assert!(!compacted.contains("<path"));

        // Preserved semantic content & selectors must stay intact.
        assert!(compacted.contains("<title>Billing Dashboard — Acme Corp</title>"));
        assert!(compacted.contains("<h1>Billing Dashboard</h1>"));
        assert!(compacted.contains("<h2>Retry Payment</h2>"));
        assert!(compacted.contains("aria-label=\"Primary navigation\""));
        assert!(compacted.contains("href=\"/invoices\""));
        assert!(compacted.contains("data-testid=\"nav-invoices\""));
        assert!(compacted.contains("role=\"alert\""));
        assert!(compacted.contains("class=\"error-banner\""));
        assert!(compacted.contains("data-testid=\"payment-error\""));
        assert!(compacted.contains("Payment failed: card ending in 4242 was declined."));
        assert!(compacted.contains("data-testid=\"retry-form\""));
        assert!(compacted.contains("name=\"email\""));
        assert!(compacted.contains("type=\"email\""));
        assert!(compacted.contains("placeholder=\"you@acme.test\""));
        assert!(compacted.contains("value=\"ops@acme.test\""));
        assert!(compacted.contains("aria-label=\"Billing email\""));
        assert!(compacted.contains("data-testid=\"email-input\""));
        assert!(compacted.contains("required"));
        assert!(compacted.contains("data-testid=\"retry-submit\""));
        // SVG inside interactive `<button>` becomes `[svg]`, while decorative SVG in `<div role="alert">` is dropped.
        assert!(compacted.contains("[svg] Retry Payment"), "{compacted}");
        // Inline base64 data URI replaced with `[data-uri]`.
        assert!(compacted.contains("src=\"[data-uri]\""), "{compacted}");
        assert!(compacted.contains("alt=\"Acme Logo\""), "{compacted}");
        assert!(compacted.contains("INV-101"));
        assert!(compacted.contains("Acme Billing v4.2"));
    }

    #[test]
    fn compacts_dom_fragment_without_doctype_and_bounds_huge_tables() {
        let mut frag = String::from(
            "<div id=\"app\" class=\"min-h-screen flex flex-col bg-white text-gray-900 p-8\">\n\
             <header><h1>Orders</h1></header>\n\
             <main>\n\
             <table>\n",
        );
        for i in 0..240 {
            if i == 120 {
                frag.push_str(
                    "<tr role=\"alert\" data-testid=\"row-err\"><td>ORD-120</td><td>ERROR: payment timeout</td></tr>\n",
                );
            } else {
                frag.push_str(&format!(
                    "<tr class=\"border-b border-gray-200 hover:bg-gray-50 transition-colors duration-150\" data-row-index=\"{i}\"><td style=\"padding: 8px;\">ORD-{i:03}</td><td style=\"padding: 8px;\">fulfilled</td></tr>\n"
                ));
            }
        }
        frag.push_str("</table>\n</main>\n<footer>End of report</footer>\n</div>\n");
        assert!(frag.len() > 25_000);

        let compacted = compact_html(&frag, 2400).expect("should compact large DOM fragment");
        assert!(compacted.len() <= 2400);
        assert!(compacted.contains("<h1>Orders</h1>"));
        assert!(compacted.contains("data-testid=\"row-err\""));
        assert!(compacted.contains("ERROR: payment timeout"));
        assert!(compacted.contains("End of report"));
        assert!(!compacted.contains("data-row-index"));
        assert!(!compacted.contains("style="));
    }

    #[test]
    fn never_misclassifies_rust_generics_jsx_tsx_xml_or_plain_prose_as_html() {
        // 1. Rust generics
        let mut rust_code = String::new();
        for i in 0..40 {
            rust_code.push_str(&format!(
                "pub fn transform_{i}<T: Clone + Send>(input: Vec<Option<Result<HashMap<String, Box<T>>, Error>>>) -> Option<Vec<T>> {{\n    let _ = input;\n    None\n}}\n"
            ));
        }
        assert!(!looks_like_html(&rust_code));
        assert!(compact_html(&rust_code, 2000).is_none());

        // 2. Full TSX React component
        let mut tsx_code = String::from(
            "import React, { useState } from 'react';\n\nexport function BillingView({ items }: Props) {\n  const [err, setErr] = useState<string | null>(null);\n  return (\n    <main className=\"flex flex-col p-6\">\n      <h1>Billing</h1>\n",
        );
        for i in 0..30 {
            tsx_code.push_str(&format!(
                "      <div key={{item_{i}}} className=\"row\" onClick={{() => handle({i})}}><Card title={{title_{i}}} /></div>\n"
            ));
        }
        tsx_code.push_str("    </main>\n  );\n}\n");
        assert!(!looks_like_html(&tsx_code));
        assert!(compact_html(&tsx_code, 2000).is_none());

        // 3. Bare JSX fragment (no `import`/`export`, starts directly with `<div`)
        let mut bare_jsx = String::from(
            "<div className=\"min-h-screen flex flex-col\">\n  <Header title={appTitle} />\n  <main>\n",
        );
        for i in 0..25 {
            bare_jsx.push_str(&format!(
                "    <section><button onClick={{() => select({i})}}>Item {i}</button></section>\n"
            ));
        }
        bare_jsx.push_str("  </main>\n</div>\n");
        assert!(!looks_like_html(&bare_jsx));
        assert!(compact_html(&bare_jsx, 2000).is_none());

        // 4. XML / Maven pom.xml / .csproj / standalone SVG
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<project><dependencies>{}</dependencies></project>",
            "<dependency><groupId>org.example</groupId><artifactId>core</artifactId></dependency>"
                .repeat(20)
        );
        assert!(!looks_like_html(&xml));
        assert!(compact_html(&xml, 2000).is_none());

        let csproj = format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup>{}</ItemGroup></Project>",
            "<PackageReference Include=\"Newtonsoft.Json\" Version=\"13.0.3\" />".repeat(20)
        );
        assert!(!looks_like_html(&csproj));
        assert!(compact_html(&csproj, 2000).is_none());

        let standalone_svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 100\">{}</svg>",
            "<path d=\"M0 0 L10 10 L20 0 Z\" fill=\"#333\"/>".repeat(30)
        );
        assert!(!looks_like_html(&standalone_svg));
        assert!(compact_html(&standalone_svg, 2000).is_none());

        // 5. Plain prose mentioning HTML tags
        let prose = "In modern web development, semantic elements like <main>, <nav>, <section>, and <article> help screen readers understand layout. Avoid wrapping everything in <div> and <span> when a <button> or <form> is clearer.\n".repeat(15);
        assert!(!looks_like_html(&prose));
        assert!(compact_html(&prose, 2000).is_none());
    }

    #[test]
    fn handles_inline_svg_fragments_nested_svg_class_boundary_and_data_test() {
        let mut frag =
            String::from("<div id=\"dashboard\" data-test=\"dash-root\" data-noise=\"drop-me\">\n");
        frag.push_str("<main>\n<h1>Metrics</h1>\n");
        // Short class (exact 40 chars) kept; 41-char Tailwind chain dropped.
        let class_40 = "a".repeat(40);
        let class_41 = "b".repeat(41);
        frag.push_str(&format!(
            "<section class=\"{class_40}\"><p class=\"{class_41}\">Active tenants: 42</p></section>\n"
        ));
        // Interactive button with nested `<svg>` (including PascalCase `<linearGradient>`).
        let big_svg_paths = "<g><linearGradient id=\"g1\"></linearGradient><path d=\"M0 0 L100 100 L50 20 Z\"/></g>".repeat(30);
        frag.push_str(&format!(
            "<button type=\"button\" data-test=\"refresh-btn\" aria-label=\"Refresh\"><svg viewBox=\"0 0 24 24\"><svg>{big_svg_paths}</svg></svg>Refresh</button>\n"
        ));
        // Decorative non-interactive SVG outside buttons is dropped cleanly.
        frag.push_str(&format!(
            "<div class=\"card\"><svg viewBox=\"0 0 64 64\">{big_svg_paths}</svg><p>Revenue: $9,120</p></div>\n"
        ));
        // Boolean attributes + inline svg+xml base64 URI.
        let b64 = "PHN2Zz48L3N2Zz4=".repeat(120);
        frag.push_str(&format!(
            "<form><input type=\"checkbox\" name=\"agree\" checked disabled><img alt=\"Badge\" src=\"data:image/svg+xml;base64,{b64}\"></form>\n"
        ));
        frag.push_str("</main>\n</div>\n");
        assert!(frag.len() > 6_000);

        let compacted =
            compact_html(&frag, 2000).expect("fragment with inline SVGs should compact");
        assert!(compacted.len() <= 2000);
        assert!(compacted.contains("data-test=\"dash-root\""));
        assert!(!compacted.contains("data-noise"));
        assert!(compacted.contains(&format!("class=\"{class_40}\"")));
        assert!(!compacted.contains(&class_41));
        assert!(compacted.contains("data-test=\"refresh-btn\""));
        assert!(compacted.contains("[svg] Refresh"));
        assert!(compacted.contains("Revenue: $9,120"));
        assert!(!compacted.contains("linearGradient"));
        assert!(compacted.contains("checked disabled"));
        assert!(compacted.contains("alt=\"Badge\" src=\"[data-uri]\""));
        assert!(!compacted.contains("PHN2Zz4"));
    }

    #[test]
    fn unclosed_tag_dos_completes_within_50ms() {
        let one_mib_unclosed = "<div".repeat(250_000);
        assert_eq!(one_mib_unclosed.len(), 1_000_000);

        let start = std::time::Instant::now();
        assert!(!looks_like_html(&one_mib_unclosed));
        assert!(compact_html(&one_mib_unclosed, 2000).is_none());
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "1 MiB unclosed <div scan took {elapsed:?}"
        );

        let mut with_tail_gt = one_mib_unclosed;
        with_tail_gt.push('>');
        let start2 = std::time::Instant::now();
        assert!(!looks_like_html(&with_tail_gt));
        let elapsed2 = start2.elapsed();
        assert!(
            elapsed2 < std::time::Duration::from_millis(50),
            "1 MiB unclosed <div + '>' scan took {elapsed2:?}"
        );

        let svg_dos = format!("<!doctype html><html><svg>{}", "<svg".repeat(250_000));
        let start3 = std::time::Instant::now();
        assert!(!looks_like_html(&svg_dos));
        let elapsed3 = start3.elapsed();
        assert!(
            elapsed3 < std::time::Duration::from_millis(50),
            "1 MiB unclosed nested <svg scan took {elapsed3:?}"
        );
    }
}
