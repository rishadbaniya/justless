//! Paths in Git's patch headers, which Git quotes with C-style escapes when a
//! name holds a control byte, a double quote, a backslash or, unless
//! `core.quotepath=false`, a non-ASCII byte.

/// Reads a path Git printed in double quotes with C-style escapes, as it does
/// for any name holding a tab, newline, double quote, backslash or other control
/// byte whatever `core.quotepath` says. Returns the name and the text after it.
pub fn take_git_quoted(text: &str) -> Option<(String, &str)> {
    let body = text.strip_prefix('"')?;
    let mut bytes = Vec::new();
    let mut chars = body.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => {
                return Some((
                    String::from_utf8_lossy(&bytes).into_owned(),
                    &body[at + 1..],
                ));
            }
            '\\' => {
                let byte = match chars.next()?.1 {
                    'a' => 0x07,
                    'b' => 0x08,
                    't' => b'\t',
                    'n' => b'\n',
                    'v' => 0x0b,
                    'f' => 0x0c,
                    'r' => b'\r',
                    '"' => b'"',
                    '\\' => b'\\',
                    first @ '0'..='3' => {
                        let mut value = first as u8 - b'0';
                        for _ in 0..2 {
                            let digit = chars.next()?.1;
                            if !('0'..='7').contains(&digit) {
                                return None;
                            }
                            value = value * 8 + (digit as u8 - b'0');
                        }
                        value
                    }
                    _ => return None,
                };
                bytes.push(byte);
            }
            _ => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    None
}

/// Whether a name Git unquoted is safe to print in a summary line. Git quotes a
/// name holding a control byte, which would break the line or forge one after it,
/// so a caller shows such a name as Git printed it. Bidirectional overrides,
/// which reorder the text around them, count too.
pub fn printable(name: &str) -> bool {
    !name.chars().any(|c| {
        c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
}

/// A path Git printed, unquoted for a summary unless the name is not
/// [`printable`], when it stays as Git printed it.
pub fn shown_path(text: &str) -> String {
    let path = git_header_path(text);
    if printable(&path) {
        path
    } else {
        text.to_owned()
    }
}

/// A path on a `rename from` or `rename to` line, unquoted when Git quoted it.
pub fn git_header_path(text: &str) -> String {
    match take_git_quoted(text) {
        Some((path, "")) => path,
        _ => text.to_owned(),
    }
}

/// The old and new paths of a `diff --git a/OLD b/NEW` line, unquoted, without
/// their `a/` and `b/` prefixes. A name may hold ` b/` itself, as in a
/// `plan b/` folder.
pub fn diff_git_paths(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("diff --git ")?;
    let (old, new) = if rest.starts_with('"') {
        let (old, tail) = take_git_quoted(rest)?;
        (old, tail.strip_prefix(' ')?.to_owned())
    } else if let Some(at) = rest.find(" \"") {
        // An unquoted name holds no double quote, so the first one opens the new name.
        (rest[..at].to_owned(), rest[at + 1..].to_owned())
    } else {
        // Both unquoted. The names are equal unless the file was renamed, and a
        // rename's own lines name both, so split in the middle when that fits:
        // a name may hold " b/" itself.
        let names = rest.strip_prefix("a/")?;
        let half = names.len().checked_sub(3)? / 2;
        if let (Some(old), Some(tail)) = (names.get(..half), names.get(half..))
            && tail.strip_prefix(" b/") == Some(old)
        {
            return Some((old.to_owned(), old.to_owned()));
        }
        let (old, new) = names.rsplit_once(" b/")?;
        return Some((old.to_owned(), new.to_owned()));
    };
    let new = if new.starts_with('"') {
        git_header_path(&new)
    } else {
        new
    };
    Some((
        old.strip_prefix("a/")?.to_owned(),
        new.strip_prefix("b/")?.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_and_spaced_names_in_diff_headers() {
        assert_eq!(
            diff_git_paths(r#"diff --git "a/caf\303\251.rs" "b/caf\303\251.rs""#),
            Some(("café.rs".to_owned(), "café.rs".to_owned()))
        );
        assert_eq!(
            diff_git_paths("diff --git a/plan b/x.md b/plan b/x.md"),
            Some(("plan b/x.md".to_owned(), "plan b/x.md".to_owned()))
        );
        assert_eq!(
            diff_git_paths(r#"diff --git a/old.rs "b/tab\there.rs""#),
            Some(("old.rs".to_owned(), "tab\there.rs".to_owned()))
        );
        assert_eq!(git_header_path(r#""caf\303\251.rs""#), "café.rs");
        assert!(printable("café.rs") && printable("plan b/x.md"));
        assert!(!printable("evil\n=== fake.rs") && !printable("esc\u{1b}[31m.rs"));
        assert!(!printable("txt.\u{202e}sr.exe"));
        assert_eq!(shown_path(r#""caf\303\251.rs""#), "café.rs");
        assert_eq!(shown_path(r#""evil\n.rs""#), r#""evil\n.rs""#);
        assert_eq!(git_header_path("plain.rs"), "plain.rs");
    }
}
