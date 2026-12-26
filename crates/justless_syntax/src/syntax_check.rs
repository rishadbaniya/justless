//! Whether an edit leaves a file that its language's parser rejects. Rust files
//! are parsed whole with syn, as the index parses them, and the other languages
//! with their Tree-sitter grammar, whose ERROR and MISSING nodes mark the text
//! it could not fit.
//!
//! syn follows stable Rust, so an error it finds is certain, unless the crate
//! enables unstable features with `#![feature(…)]` and may use syntax syn does
//! not know, such as `super let` or `gen` blocks. There only an unclosed or
//! unmatched delimiter is certain, since no Rust accepts one. syn reads the
//! arguments of a macro call as tokens, so it finds no error in them, such as
//! `vec![1,, 2]`, as long as their delimiters pair up. A bundled Tree-sitter
//! grammar can lag behind its language, such as TypeScript variance annotations
//! or Kotlin context parameters, and reports an ERROR node for valid newer
//! syntax. An error is certain there only when a token is missing or the edit
//! leaves brackets that no longer pair up, which no version of the language
//! accepts. Other errors are reported, and the edit is not blocked.

use std::cell::RefCell;
use std::ops::{ControlFlow, Range};
use std::path::Path;
use std::time::{Duration, Instant};

use tree_sitter::{ParseOptions, ParseState, Parser, Tree};

use crate::polyglot::Grammar;

thread_local! {
    static PARSER_CACHE: RefCell<(Parser, Option<Grammar>)> = RefCell::new((Parser::new(), None));
}

/// The most problems collected from one file.
const MAX_PROBLEMS: usize = 16;
/// How long one Tree-sitter parse may run before the check gives up on the file.
const PARSE_LIMIT: Duration = Duration::from_millis(400);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub bytes: Range<usize>,
    pub message: String,
    /// The grammar needed a token that is not there, such as a closing `)`.
    pub missing: bool,
    /// The message names an unclosed or unmatched bracket.
    pub bracket: bool,
}

/// What one parse of a text found.
struct Parse {
    problems: Vec<Problem>,
    /// Tree-sitter trees paired with their byte ranges in the outer file. Empty
    /// for Rust files and components with no JavaScript or TypeScript blocks.
    trees: Vec<(Range<usize>, Tree)>,
}

impl Parse {
    fn clean() -> Self {
        Self {
            problems: Vec::new(),
            trees: Vec::new(),
        }
    }

    /// Opening minus closing `(`, `[` and `{` among the grammar's punctuation
    /// tokens. Tokens such as `${`, `#{` and `\(` count their bracket, and text in
    /// strings and comments counts nothing. `None` when error recovery skipped
    /// text with a bracket in it, which may be in a string or a comment, so the
    /// count proves nothing.
    fn brackets(&self, text: &str) -> Option<[isize; 3]> {
        let mut all_known = true;
        for (range, tree) in &self.trees {
            let slice = text.get(range.clone()).unwrap_or_default();
            match brackets(tree, slice) {
                Some([0, 0, 0]) => {}
                Some(unbalanced) => return Some(unbalanced),
                None => all_known = false,
            }
        }
        all_known.then_some([0; 3])
    }
}

/// One replaced span of an edit: its bytes before the edit and after it.
#[derive(Clone, Debug)]
pub struct Change {
    pub before: Range<usize>,
    pub after: Range<usize>,
}

impl Change {
    /// The one span that differs between `before` and `after`, between their
    /// common prefix and suffix.
    pub fn between(before: &str, after: &str) -> Self {
        let prefix = before
            .bytes()
            .zip(after.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let room = before.len().min(after.len()) - prefix;
        let suffix = before
            .bytes()
            .rev()
            .zip(after.bytes().rev())
            .take(room)
            .take_while(|(a, b)| a == b)
            .count();
        Self {
            before: prefix..before.len() - suffix,
            after: prefix..after.len() - suffix,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The file parses after the edit, and before it too when that was asked.
    Clean,
    /// The edit introduced this problem: the file parsed before the edit, or
    /// the problem starts in text the edit wrote and was not there before.
    Introduced {
        problem: Problem,
        parsed_before: bool,
        /// The file parsed before, and the problem is one that no version of the
        /// language accepts: a syn error outside a crate that enables unstable
        /// features, an unpaired Rust delimiter, a missing token, or brackets the
        /// edit left unpaired. Only a certain problem blocks an edit.
        certain: bool,
        /// The edit changed how the file's brackets pair up.
        unbalanced: bool,
    },
    /// The file did not parse before the edit and does now.
    Fixed { was: Problem },
    /// The file did not parse before the edit and still fails where it did.
    Unchanged { problem: Problem },
    /// The file did not parse before the edit and now fails elsewhere, outside
    /// the text the edit wrote.
    Moved { was: Problem, now: Problem },
    /// A parse ran past `PARSE_LIMIT`, so the edit was not checked.
    GaveUp,
}

fn grammar_parser_name(grammar: Grammar) -> Option<&'static str> {
    Some(match grammar {
        Grammar::Sql => return None,
        Grammar::C => "C",
        Grammar::Cpp => "C++",
        Grammar::Bash => "Bash",
        Grammar::JavaScript => "JavaScript",
        Grammar::TypeScript => "TypeScript",
        Grammar::Tsx => "TSX",
        Grammar::Python => "Python",
        Grammar::Go => "Go",
        Grammar::Java => "Java",
        Grammar::CSharp => "C#",
        Grammar::Ruby => "Ruby",
        Grammar::Php => "PHP",
        Grammar::Kotlin => "Kotlin",
        Grammar::Swift => "Swift",
        Grammar::Scala => "Scala",
        Grammar::Dart => "Dart",
        Grammar::Hcl => "HCL",
        Grammar::Lua => "Lua",
        Grammar::Zig => "Zig",
        Grammar::Elixir => "Elixir",
        Grammar::ObjectiveC => "Objective-C",
        Grammar::PowerShell => "PowerShell",
        Grammar::Julia => "Julia",
        Grammar::Groovy => "Groovy",
        Grammar::Vue => "Vue",
        Grammar::Svelte => "Svelte",
        Grammar::Astro => "Astro",
    })
}

/// The parser that checks `file`, named for messages, or `None` when edits to
/// this kind of file are not checked. SQL is left out because its one grammar
/// rejects much of each dialect's syntax.
pub fn parser_name(file: &str) -> Option<&'static str> {
    if file.ends_with(".rs") {
        return Some("Rust");
    }
    grammar_parser_name(Grammar::for_file(file)?)
}

fn grammar_blocks(grammar: Option<Grammar>) -> bool {
    !matches!(
        grammar,
        Some(
            Grammar::C
                | Grammar::Cpp
                | Grammar::Bash
                | Grammar::ObjectiveC
                | Grammar::PowerShell
                | Grammar::Julia
                | Grammar::Groovy
        )
    )
}

/// Whether a certain problem in `file` blocks an edit. The C, C++ and Bash
/// grammars reject valid code, such as macros, Objective-C headers and the
/// POSIX `for NAME do` loop, so their problems are only reported. In a scan of
/// the local Cargo registry, Homebrew's Cellar and its Python packages, they
/// found errors in 2,532 of 4,000 C files, 404 of 938 C++ files and 1 of 257
/// shell scripts, against 4 of 2,854 Ruby files and none of 4,000 Rust, 470
/// Python, 212 Lua, 84 JavaScript and 45 Java files.
/// The grammars added later were measured on downloaded releases and the
/// few local files: Elixir 1.17.3, Phoenix 1.7.14 without its EEx generator
/// templates, Ecto 3.12.4 and Absinthe 1.7.8 gave errors in none of 1,376
/// Elixir files, so Elixir blocks. The others only report: Objective-C found
/// errors in 48 of 614 `.m` files from AFNetworking, SDWebImage,
/// CocoaLumberjack, FMDB, Mantle, MMKV, Texture and Realm; PowerShell in 133 of
/// 441 files, mostly from Pester, posh-git and PSScriptAnalyzer; Julia in 130
/// of 766 files, nearly all from Julia 1.11.1; and Groovy in 527 of 3,174 files
/// from Groovy 4.0.23 and Spock 2.3, Gradle scripts included.
pub fn blocks(file: &str) -> bool {
    grammar_blocks(Grammar::for_file(file).filter(|grammar| grammar.is_available()))
}

/// The parse problems in `text` read as `file`, in source order, or `None`
/// when no parser checks this kind of file or the parse gave up.
#[cfg(all(test, any(feature = "lang-core", feature = "lang-all")))]
fn problems(file: &str, text: &str) -> Option<Vec<Problem>> {
    parse(file, text).map(|parse| parse.problems)
}

fn parse_with_tree_sitter(grammar: Grammar, text: &str) -> Option<Tree> {
    let run = |parser: &mut Parser, cached: &mut Option<Grammar>| -> Option<Tree> {
        if *cached != Some(grammar) {
            *cached = None;
            let language = grammar.language()?;
            parser.set_language(&language).ok()?;
            *cached = Some(grammar);
        }
        parser.reset();
        let started = Instant::now();
        let mut progress = |_: &ParseState| {
            if started.elapsed() > PARSE_LIMIT {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        let bytes = text.as_bytes();
        let tree = parser.parse_with_options(
            &mut |offset, _| bytes.get(offset..).unwrap_or_default(),
            None,
            Some(ParseOptions::new().progress_callback(&mut progress)),
        );
        if tree.is_none() {
            parser.reset();
        }
        tree
    };
    PARSER_CACHE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            let (parser, cached) = &mut *guard;
            run(parser, cached)
        } else {
            let mut parser = Parser::new();
            let mut cached = None;
            run(&mut parser, &mut cached)
        }
    })
}

fn collect_tree_problems(tree: &Tree, offset: usize, found: &mut Vec<Problem>) {
    if !tree.root_node().has_error() || found.len() >= MAX_PROBLEMS {
        return;
    }
    let mut cursor = tree.walk();
    'walk: loop {
        let node = cursor.node();
        let descend = if node.is_missing() {
            let at = node.start_byte() + offset;
            found.push(Problem {
                bytes: at..at,
                message: format!("missing {}", describe(node.kind(), node.is_named())),
                missing: true,
                bracket: false,
            });
            false
        } else if node.is_error() {
            let mut problem = error_node(node);
            problem.bytes = (problem.bytes.start + offset)..(problem.bytes.end + offset);
            found.push(problem);
            false
        } else {
            node.has_error()
        };
        if found.len() >= MAX_PROBLEMS {
            break;
        }
        if descend && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
}

/// Byte ranges of the JS/TS `<script>` blocks (and Astro frontmatter) in `text`,
/// and whether any block uses JSX/TSX. Every range slices `text` directly at
/// its original byte offsets.
fn component_script_blocks(text: &str, frontmatter: bool) -> (bool, Vec<Range<usize>>) {
    let (masked, jsx) = justless_core::components::scripts(text, frontmatter);
    let src = text.as_bytes();
    let blanked = masked.as_bytes();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < blanked.len() {
        if src[i] != blanked[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < blanked.len() && src[i] == blanked[i] {
            i += 1;
        }
        let end = i;
        if masked[start..end].bytes().any(|b| !b.is_ascii_whitespace()) {
            blocks.push(start..end);
        }
    }
    (jsx, blocks)
}

fn parse(file: &str, text: &str) -> Option<Parse> {
    if file.ends_with(".rs") {
        let error = crate::rust_syntax::first_error(text);
        return Some(Parse {
            problems: error
                .map(|(bytes, message)| Problem {
                    bytes,
                    bracket: message.starts_with("unclosed") || message.starts_with("unmatched"),
                    message,
                    missing: false,
                })
                .into_iter()
                .collect(),
            trees: Vec::new(),
        });
    }
    let grammar = Grammar::for_file(file)?;
    grammar_parser_name(grammar)?;
    if matches!(grammar, Grammar::Vue | Grammar::Svelte | Grammar::Astro) {
        let (jsx, blocks) = component_script_blocks(text, grammar == Grammar::Astro);
        let script_grammar = if jsx {
            Grammar::Tsx
        } else {
            Grammar::TypeScript
        };
        let mut found = Vec::new();
        let mut trees = Vec::with_capacity(blocks.len());
        for range in blocks {
            let block = text.get(range.clone()).unwrap_or_default();
            let tree = parse_with_tree_sitter(script_grammar, block)?;
            collect_tree_problems(&tree, range.start, &mut found);
            trees.push((range, tree));
        }
        return Some(Parse {
            problems: found,
            trees,
        });
    }
    let tree = parse_with_tree_sitter(grammar, text)?;
    let mut found = Vec::new();
    collect_tree_problems(&tree, 0, &mut found);
    Some(Parse {
        problems: found,
        trees: vec![(0..text.len(), tree)],
    })
}

fn has_ascii_bracket(slice: &str) -> bool {
    slice
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}'))
}

/// Opening minus closing brackets among the punctuation tokens of `tree`, a
/// parse of `text`. See [`Parse::brackets`].
fn brackets(tree: &Tree, text: &str) -> Option<[isize; 3]> {
    let mut count = [0; 3];
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if node.is_error() {
            // Error recovery can skip text without making tokens of it. Its
            // brackets may be in a string or a comment, so they cannot be counted.
            let mut at = node.start_byte();
            let mut children = node.walk();
            for child in node.children(&mut children) {
                if let Some(gap) = text.get(at..child.start_byte())
                    && has_ascii_bracket(gap)
                {
                    return None;
                }
                at = child.end_byte();
            }
            if let Some(gap) = text.get(at..node.end_byte())
                && has_ascii_bracket(gap)
            {
                return None;
            }
        } else if node.child_count() == 0 && !node.is_named() && !node.is_missing() {
            for &b in node.kind().as_bytes() {
                match b {
                    b'(' => count[0] += 1,
                    b')' => count[0] -= 1,
                    b'[' => count[1] += 1,
                    b']' => count[1] -= 1,
                    b'{' => count[2] += 1,
                    b'}' => count[2] -= 1,
                    _ => {}
                }
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(count);
            }
        }
    }
}

/// An ERROR node as a problem. A bracket among its tokens that is never closed,
/// or a closing one never opened, is the likeliest cause, so the problem points
/// at it. Otherwise it names the first token the grammar could not fit. Only
/// grammar names and keywords appear in the message, never the file's own text.
fn error_node(node: tree_sitter::Node) -> Problem {
    let mut open: Vec<tree_sitter::Node> = Vec::new();
    let mut unmatched = None;
    let mut first = None;
    let mut cursor = node.walk();
    let mut seen = 0;
    'walk: loop {
        let leaf = cursor.node();
        if leaf.child_count() == 0 && leaf.id() != node.id() {
            first.get_or_insert(leaf);
            match leaf.kind() {
                "(" | "[" | "{" => open.push(leaf),
                close @ (")" | "]" | "}") => {
                    let opener = match close {
                        ")" => "(",
                        "]" => "[",
                        _ => "{",
                    };
                    match open.iter().rposition(|node| node.kind() == opener) {
                        Some(index) => open.truncate(index),
                        None => {
                            unmatched.get_or_insert(leaf);
                        }
                    }
                }
                _ => {}
            }
            seen += 1;
            if seen > 4096 {
                break;
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() || cursor.node().id() == node.id() {
                break 'walk;
            }
        }
    }
    let bracket = |leaf: tree_sitter::Node, what: &str| Problem {
        bytes: leaf.byte_range(),
        message: format!("{what} `{}`", leaf.kind()),
        missing: false,
        bracket: true,
    };
    if let Some(leaf) = open.first() {
        return bracket(*leaf, "unclosed");
    }
    if let Some(leaf) = unmatched {
        return bracket(leaf, "unmatched");
    }
    Problem {
        bytes: node.byte_range(),
        message: match first {
            Some(leaf) => format!("syntax error at {}", describe(leaf.kind(), leaf.is_named())),
            None => "syntax error".to_owned(),
        },
        missing: false,
        bracket: false,
    }
}

fn describe(kind: &str, named: bool) -> String {
    if named {
        kind.replace('_', " ")
    } else {
        format!("`{}`", kind.escape_debug())
    }
}

/// Where `position` in the file before the edit is after it, or `None` when
/// the edit replaced that byte. `changes` are in order and do not overlap.
fn mapped(position: usize, changes: &[Change]) -> Option<usize> {
    let mut shift = 0isize;
    for change in changes {
        if position < change.before.start {
            break;
        }
        if position < change.before.end {
            return None;
        }
        shift += change.after.len() as isize - change.before.len() as isize;
    }
    position.checked_add_signed(shift)
}

/// Judges an edit of `file`, a path within the workspace at `root`, from
/// `before`, or from no file, to `after`. Returns `None` when the file's kind is
/// not checked. With `need_before` false, a file that parses after the edit is
/// `Clean` without parsing the text before it. With it true, both texts are
/// parsed at once.
pub fn judge(
    root: &Path,
    file: &str,
    before: Option<&str>,
    after: &str,
    changes: &[Change],
    need_before: bool,
) -> Option<Verdict> {
    let is_rust = file.ends_with(".rs");
    let grammar = if is_rust {
        None
    } else {
        let g = Grammar::for_file(file)?;
        grammar_parser_name(g)?;
        // MATLAB and Octave use `.m` too: a `.m` file is Objective-C only when its
        // text says so, as the index decides.
        if g == Grammar::ObjectiveC && Grammar::detect(file, after).is_none() {
            return None;
        }
        Some(g)
    };
    let parsed = match before {
        Some(before) if need_before => both(file, before, after),
        _ => parse(file, after).and_then(|now| {
            if now.problems.is_empty() && !need_before {
                return Some((now, None));
            }
            let was = match before {
                Some(before) => parse(file, before)?,
                None => Parse::clean(),
            };
            Some((now, Some(was)))
        }),
    };
    let Some((now, was)) = parsed else {
        return Some(Verdict::GaveUp);
    };
    let Some(was) = was else {
        return Some(Verdict::Clean);
    };
    let Some(first_was) = was.problems.first() else {
        let Some(first) = now.problems.first() else {
            return Some(Verdict::Clean);
        };
        // A missing token, or a bracket claim that the counts confirm, says more
        // than the first error does.
        let unbalanced = match (
            now.brackets(after),
            was.brackets(before.unwrap_or_default()),
        ) {
            (Some(now), Some(was)) => now != was,
            _ => false,
        };
        let problem = now
            .problems
            .iter()
            .find(|problem| problem.missing || unbalanced && problem.bracket)
            .unwrap_or(first)
            .clone();
        let certain = grammar_blocks(grammar)
            && if is_rust {
                problem.bracket || !unstable_rust(root, file, after)
            } else {
                problem.missing || unbalanced
            };
        return Some(Verdict::Introduced {
            problem,
            parsed_before: true,
            certain,
            unbalanced,
        });
    };
    let Some(first_now) = now.problems.first() else {
        return Some(Verdict::Fixed {
            was: first_was.clone(),
        });
    };
    let old = |problem: &Problem| {
        was.problems
            .iter()
            .any(|earlier| mapped(earlier.bytes.start, changes) == Some(problem.bytes.start))
    };
    let written = |problem: &Problem| {
        changes.iter().any(|change| {
            !change.after.is_empty()
                && change.after.start <= problem.bytes.start
                && problem.bytes.start <= change.after.end
        })
    };
    if let Some(problem) = now
        .problems
        .iter()
        .find(|problem| written(problem) && !old(problem))
    {
        // A file that did not parse before is never blocked.
        return Some(Verdict::Introduced {
            problem: problem.clone(),
            parsed_before: false,
            certain: false,
            unbalanced: false,
        });
    }
    Some(match now.problems.iter().find(|problem| !old(problem)) {
        None => Verdict::Unchanged {
            problem: first_now.clone(),
        },
        Some(problem) => Verdict::Moved {
            was: first_was.clone(),
            now: problem.clone(),
        },
    })
}

/// Whether the Rust file `file` is in a crate that enables unstable features:
/// its text `after`, or a `lib.rs` or `main.rs` in a directory above it within
/// its package, such as the crate root `src/lib.rs` of `src/net/tcp.rs`, holds
/// `#![feature(…)]`. syn parses stable Rust, so such a crate may use syntax it
/// rejects. Guard patterns, for one, need `#![feature(guard_patterns)]`, and
/// stable rustc rejects them as experimental, so outside such a crate a syn
/// error stays certain.
fn unstable_rust(root: &Path, file: &str, after: &str) -> bool {
    if enables_features(after) {
        return true;
    }
    let path = Path::new(file);
    for directory in path.ancestors().skip(1) {
        let unstable = ["lib.rs", "main.rs"].iter().any(|name| {
            let root_file = directory.join(name);
            root_file != path
                && justless_core::text::read_regular_to_string(&root.join(&root_file))
                    .is_ok_and(|text| enables_features(&text))
        });
        if unstable {
            return true;
        }
        if root.join(directory).join("Cargo.toml").is_file() {
            break;
        }
    }
    false
}

/// Whether `text` holds an inner attribute `#![feature(…)]` at the start of a
/// line, so a mention in a comment or a string does not count.
fn enables_features(text: &str) -> bool {
    text.match_indices("#!").any(|(at, _)| {
        let line = text[..at].rfind('\n').map_or(0, |end| end + 1);
        text[line..at]
            .trim_start_matches('\u{feff}')
            .trim()
            .is_empty()
            && text[at + 2..]
                .trim_start()
                .strip_prefix('[')
                .and_then(|rest| rest.trim_start().strip_prefix("feature"))
                .is_some_and(|rest| rest.trim_start().starts_with('('))
    })
}

/// The parses after and before an edit, run on two threads so that the check
/// takes about as long as one parse, or `None` when either gave up. The second
/// thread gets the main thread's stack, which deeply nested source needs.
fn both(file: &str, before: &str, after: &str) -> Option<(Parse, Option<Parse>)> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .stack_size(justless_core::text::STACK_BYTES)
            .spawn_scoped(scope, || parse(file, before));
        let now = parse(file, after);
        let was = match worker {
            Ok(worker) => worker.join().ok().flatten(),
            Err(_) => parse(file, before),
        };
        Some((now?, Some(was?)))
    })
}

/// The 1-based line and column, in characters, of `offset` in `text`.
pub fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let bytes = text.as_bytes();
    let start = bytes[..offset]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    (
        bytes[..start].iter().filter(|&&b| b == b'\n').count() + 1,
        text[start..offset].chars().count() + 1,
    )
}

/// `FILE:LINE:COLUMN: MESSAGE (PARSER parser)` for a problem in `text`.
pub fn located(file: &str, text: &str, problem: &Problem) -> String {
    let (line, column) = line_column(text, problem.bytes.start);
    let parser = parser_name(file).unwrap_or("language");
    format!(
        "{file}:{line}:{column}: {} ({parser} parser)",
        problem.message
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A workspace root that holds no crate root for `judge` to read.
    #[cfg(any(feature = "lang-core", feature = "lang-all"))]
    const NO_ROOT: &str = "/nonexistent-justless-workspace";

    #[test]
    fn inner_feature_attributes_mark_unstable_rust() {
        for text in [
            "#![feature(super_let)]\nfn a() {}\n",
            "//! Docs.\n#! [ feature (gen_blocks, yeet_expr) ]\n",
            "\u{feff}#![feature(never_type)]\n",
        ] {
            assert!(enables_features(text), "{text}");
        }
        for text in [
            "#![cfg_attr(docsrs, feature(doc_cfg))]\n",
            "#[feature(x)]\nfn a() {}\n",
            "#![features(x)]\n",
            "#!/usr/bin/env run\nfn a() {}\n",
            "//! Enable it with `#![feature(x)]`.\nfn a() {}\n",
            "const A: &str = \"#![feature(x)]\";\n",
        ] {
            assert!(!enables_features(text), "{text}");
        }
    }

    /// The first problem as `LINE:COLUMN message`.
    #[cfg(feature = "lang-core")]
    fn first(file: &str, text: &str) -> Option<String> {
        let found = problems(file, text).expect("a checked language");
        found.first().map(|problem| {
            let (line, column) = line_column(text, problem.bytes.start);
            format!("{line}:{column} {}", problem.message)
        })
    }

    /// Judges replacing the first `old` in `before` with `new`.
    #[cfg(feature = "lang-core")]
    fn edit(file: &str, before: &str, old: &str, new: &str) -> (String, Option<Verdict>) {
        let start = before.find(old).unwrap();
        let after = format!("{}{new}{}", &before[..start], &before[start + old.len()..]);
        let change = Change {
            before: start..start + old.len(),
            after: start..start + new.len(),
        };
        let verdict = judge(
            Path::new(NO_ROOT),
            file,
            Some(before),
            &after,
            &[change],
            true,
        );
        (after, verdict)
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn problems_name_the_cause_and_where_it_starts() {
        for (file, text, expected) in [
            (
                "a.rs",
                "pub fn a() -> u32 {\n    1 +\n",
                "1:19 unclosed `{`",
            ),
            ("a.rs", "fn a() {}}\n", "1:10 unmatched `}`"),
            ("a.rs", "fn a() {}\n\"open", "2:1 unterminated string"),
            (
                "a.rs",
                "fn a() {}\n/* open",
                "2:1 unterminated block comment",
            ),
            (
                "a.rs",
                "fn a() {\n    let x = ;\n}\n",
                "2:13 expected an expression",
            ),
            (
                "a.rs",
                "fn a() -> u32 {\n    1 +\n}\n",
                "3:1 unexpected end of input, expected an expression",
            ),
            // A byte order mark, shebang and CRLF keep their places in the text.
            (
                "a.rs",
                "\u{feff}#!/usr/bin/env run\r\nfn a() {\r\n    let é = ;\r\n}\r\n",
                "3:13 expected an expression",
            ),
            ("a.py", "def f(:\n    return 1\n", "1:7 missing `)`"),
            ("a.py", "def f():\n    return (1\n", "2:12 unclosed `(`"),
            ("a.py", "def f():\n    return 1)\n", "2:13 unmatched `)`"),
            (
                "a.ts",
                "export function f(a: number {\n  return a;\n}\n",
                "1:28 missing `)`",
            ),
            ("a.go", "package main\nfunc f() {\n", "2:10 unclosed `{`"),
        ] {
            assert_eq!(
                first(file, text).as_deref(),
                Some(expected),
                "{file} {text:?}"
            );
        }
        for (file, text) in [
            ("a.rs", "\u{feff}#!/usr/bin/env run\nfn a() -> u32 { 1 }\n"),
            ("a.py", "def f():\n    return (1,\n            2)\n"),
            ("a.tsx", "export const A = () => <div>{1}</div>;\n"),
        ] {
            assert_eq!(first(file, text), None, "{file}");
        }
        // SQL, whose grammar rejects most dialects, and unknown kinds are not
        // checked. C, C++ and Bash are, though their problems never block.
        for file in ["a.sql", "a.txt", "Makefile"] {
            assert_eq!(problems(file, "int f( {"), None, "{file}");
        }
        for file in ["a.c", "a.h", "a.cpp", "a.sh"] {
            assert!(!problems(file, "int f( {").unwrap().is_empty(), "{file}");
        }
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn messages_quote_grammar_tokens_not_source_text() {
        let text = "def f():\n    secret_token_value = [1, 2\n";
        let found = problems("a.py", text).unwrap();
        assert!(!found.is_empty());
        for problem in found {
            assert!(!problem.message.contains("secret"), "{}", problem.message);
        }
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn an_edit_that_breaks_a_parsing_file_is_introduced() {
        let before = "pub fn a() -> u32 {\n    1\n}\n\npub fn b() -> u32 {\n    2\n}\n";
        let (_, verdict) = edit("lib.rs", before, "    1\n}\n", "    1 +\n");
        let Some(Verdict::Introduced {
            problem,
            parsed_before: true,
            certain: true,
            ..
        }) = verdict
        else {
            panic!("{verdict:?}");
        };
        assert_eq!(problem.message, "unclosed `{`");
        // A clean edit is clean, and an unchecked kind of file is not judged.
        assert_eq!(
            edit("lib.rs", before, "1\n", "10\n").1,
            Some(Verdict::Clean)
        );
        assert_eq!(edit("a.sql", "SELECT 1;\n", "1;", "(1;").1, None);
        assert_eq!(edit("a.txt", "a\n", "a", "(").1, None);
        // A new file counts as parsing before.
        assert!(matches!(
            judge(Path::new(NO_ROOT), "new.py", None, "def f(:\n", &[], false),
            Some(Verdict::Introduced {
                parsed_before: true,
                ..
            })
        ));
        assert_eq!(
            judge(Path::new(NO_ROOT), "new.py", None, "x = 1\n", &[], false),
            Some(Verdict::Clean)
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn a_file_that_did_not_parse_reports_its_state() {
        /// The verdict on an edit to a file that did not parse.
        fn state(file: &str, before: &str, old: &str, new: &str) -> &'static str {
            match edit(file, before, old, new).1 {
                Some(Verdict::Fixed { .. }) => "fixed",
                Some(Verdict::Unchanged { .. }) => "unchanged",
                Some(Verdict::Moved { .. }) => "moved",
                Some(Verdict::Introduced {
                    parsed_before: false,
                    ..
                }) => "new",
                other => panic!("{other:?}"),
            }
        }
        let before = "def f(:\n    return 1\n\ndef g():\n    return 2\n";
        assert_eq!(state("a.py", before, "def f(:", "def f():"), "fixed");
        // An edit elsewhere leaves the error where it was.
        assert_eq!(state("a.py", before, "return 2", "return 3"), "unchanged");
        // So does an edit that changes the line count before it.
        let below = "x = 1\n\ndef g(:\n    return 2\n";
        let lines = "x = 1\ny = 2\nz = 3\n";
        assert_eq!(state("a.py", below, "x = 1\n", lines), "unchanged");
        // A new error in the written text is introduced, though the file did not parse.
        let (after, verdict) = edit("a.py", before, "return 2", "return (2");
        let Some(Verdict::Introduced {
            problem,
            parsed_before: false,
            certain: false,
            ..
        }) = verdict
        else {
            panic!("{verdict:?}");
        };
        assert_eq!(line_column(&after, problem.bytes.start), (5, 12));
        // Rust reports only the first error. One in the written text is new.
        let rust = "fn a() {\n    1\n}\nfn b() {\n    let = 2;\n}\n";
        assert_eq!(state("a.rs", rust, "    1\n", "    let = 1;\n"), "new");
        let more = "let x = 2;\n    let = 3;\n}\nfn c() {";
        assert_eq!(state("a.rs", rust, "let = 2;", more), "new");
        // Fixing the first error shows the next one, outside the written text: a
        // change of state, not a new error.
        let two = "fn a() {}\nfn b() { let = 2; }\nfn c() { let = 3; }\n";
        assert_eq!(state("a.rs", two, "let = 2;", "let x = 2;"), "moved");
    }

    /// How an edit from `before` to `after` is judged: "clean", "certain" for a
    /// problem that blocks it, "reported" for one that does not.
    #[cfg(feature = "lang-all")]
    fn judged(file: &str, before: &str, after: &str) -> &'static str {
        let change = Change::between(before, after);
        match judge(
            Path::new(NO_ROOT),
            file,
            Some(before),
            after,
            &[change],
            true,
        ) {
            Some(Verdict::Clean) => "clean",
            Some(Verdict::Introduced { certain: true, .. }) => "certain",
            Some(Verdict::Introduced { certain: false, .. }) => "reported",
            other => panic!("{file}: {other:?}"),
        }
    }

    #[cfg(feature = "lang-all")]
    #[test]
    fn only_missing_tokens_and_unpaired_brackets_block_tree_sitter_languages() {
        // Valid syntax newer than the bundled grammar, written into a file that
        // parsed: reported, never blocked, even where the grammar's error names a
        // bracket that the counts show is paired.
        for (file, before, after) in [
            (
                "a.ts",
                "interface Box<T> {\n  value: T;\n}\n",
                "interface Box<in out T> {\n  value: T;\n}\n",
            ),
            (
                "a.py",
                "print(m[0], end=\"\")\n",
                "print(m[*[0]], end=\"\")\n",
            ),
            (
                "a.py",
                "def f[T](x: T) -> T:\n    return x\n",
                "def f[T = int](x: T) -> T:\n    return x\n",
            ),
            (
                "a.kt",
                "fun f() {\n    log()\n}\n",
                "context(logger: Logger)\nfun f() {\n    logger.info(\"x\")\n}\n",
            ),
            // Brackets in strings and comments that the grammar skipped.
            (
                "a.kt",
                "fun f() {\n    log()\n}\n",
                "context(logger: Logger)\nfun f() {\n    logger.info(\"(x\")\n}\n",
            ),
            (
                "a.kt",
                "fun f() {\n    log()\n}\n",
                "context(logger: Logger) // (\nfun f() {\n    logger.info(\"x\")\n}\n",
            ),
            (
                "a.kt",
                "fun f(x: Any) = when (x) {\n    is String -> 0\n    else -> 1\n}\n",
                "fun f(x: Any) = when (x) {\n    is String if x.isEmpty() -> 0\n    else -> 1\n}\n",
            ),
            (
                "a.kt",
                "val s = \"x\"\n",
                "val s = $$\"\"\"{\"name\": \"$$name\"}\"\"\"\n",
            ),
            (
                "A.java",
                "class A {}\n",
                "import module java.base;\nclass A {}\n",
            ),
            (
                "a.cs",
                "static class E { }\n",
                "static class E { extension(string s) { public bool Empty => s.Length == 0; } }\n",
            ),
            (
                "a.js",
                "class A {\n  x = 1;\n}\n",
                "class A {\n  accessor x = 1;\n}\n",
            ),
        ] {
            assert_eq!(judged(file, before, after), "reported", "{after}");
        }
        // Breakage that no version of the language accepts blocks the edit.
        for (file, before, after) in [
            (
                "a.py",
                "def f():\n    return (1)\n",
                "def f():\n    return (1\n",
            ),
            (
                "a.js",
                "function f() {\n  return 1;\n}\n",
                "function f() {\n  return 1;\n}\n}\n",
            ),
            (
                "a.ts",
                "export function f(a: number) {\n  if (a) {\n    return 1;\n  }\n}\n",
                "export function f(a: number) {\n  if (a) {\n    return 1;\n}\n",
            ),
            (
                "A.java",
                "class A { void f() { int x = 1; } }\n",
                "class A { void f() { int x = 1 } }\n",
            ),
            (
                "a.kt",
                "fun f() { println(\"x\") }\n",
                "fun f() { println(\"x\" }\n",
            ),
            (
                "a.swift",
                "func f() { print(\"x\") }\n",
                "func f() { print(\"x\" }\n",
            ),
            (
                "a.cs",
                "class A { void F() { if (true) { } } }\n",
                "class A { void F() { if (true) { } }\n",
            ),
            (
                "a.go",
                "package p\n\nfunc f() {\n}\n",
                "package p\n\nfunc f() {\n",
            ),
            ("a.rb", "def f\n  g(1)\nend\n", "def f\n  g(1\nend\n"),
            (
                "a.ex",
                "defmodule A do\n  def f, do: g(1)\nend\n",
                "defmodule A do\n  def f, do: g(1\nend\n",
            ),
            (
                "a.rs",
                "fn a() {\n    let x = 1;\n}\n",
                "fn a() {\n    let x = ;\n}\n",
            ),
        ] {
            assert_eq!(judged(file, before, after), "certain", "{after}");
        }
        // Other errors in a Tree-sitter language are reported without blocking, and
        // C, C++, Bash, Objective-C, PowerShell, Julia and Groovy never block.
        for (file, before, after) in [
            (
                "a.m",
                "#import <A/A.h>\nint f(void) { return g(1); }\n",
                "#import <A/A.h>\nint f(void) { return g(1; }\n",
            ),
            ("a.ps1", "function f { g(1) }\n", "function f { g(1 }\n"),
            ("a.jl", "f() = g(1)\n", "f() = g(1\n"),
            ("a.groovy", "def f() { g(1) }\n", "def f() { g(1 }\n"),
            ("a.rb", "def f\n  1\nend\n", "def f\n  1\n"),
            (
                "a.py",
                "def f():\n    return 1\n",
                "def f()\n    return 1\n",
            ),
            (
                "a.php",
                "<?php\n$x = 1;\n$y = 2;\n",
                "<?php\n$x = 1\n$y = 2;\n",
            ),
            (
                "a.c",
                "int f(void) { return 0; }\n",
                "int f(void) { return (0; }\n",
            ),
            ("a.cpp", "int f() { return 0; }\n", "int f() { return 0; \n"),
            ("a.sh", "f() {\n  echo a\n}\n", "f() {\n  echo a\n"),
        ] {
            assert_eq!(judged(file, before, after), "reported", "{after}");
        }
        // MATLAB uses `.m` too, and its code is not checked as Objective-C.
        let matlab = "function y = f(x)\n  y = x * 2;\nend\n";
        let change = Change::between(matlab, "function y = f(x\n");
        assert_eq!(
            judge(
                Path::new(NO_ROOT),
                "f.m",
                Some(matlab),
                "function y = f(x\n",
                &[change],
                true
            ),
            None
        );
    }

    #[test]
    fn positions_map_across_replacements_and_insertions() {
        let changes = [
            Change {
                before: 2..4,
                after: 2..7,
            },
            Change {
                before: 10..10,
                after: 13..15,
            },
        ];
        // Text at an insertion point (10) moves past the inserted text.
        let at = [1, 2, 3, 4, 9, 10].map(|at| mapped(at, &changes));
        assert_eq!(at, [Some(1), None, None, Some(7), Some(12), Some(15)]);
        for (before, after, expected) in [
            ("abcXYdef", "abcQdef", (3..5, 3..4)),
            ("aaa", "aaaa", (3..3, 3..4)),
            ("same", "same", (4..4, 4..4)),
        ] {
            let change = Change::between(before, after);
            assert_eq!((change.before, change.after), expected, "{after}");
        }
        assert_eq!(line_column("é\nab", 4), (2, 2));
        assert_eq!(line_column("éa", 1), (1, 1));
    }

    /// Every fixture in `fixtures/parse_check` is valid code in a checked language,
    /// with macros, decorators, templates and recent syntax, so the check must find
    /// nothing in it.
    #[cfg(feature = "lang-all")]
    #[test]
    fn valid_code_in_every_checked_language_has_no_problems() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/parse_check");
        let mut failures = Vec::new();
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let text = std::fs::read_to_string(&path).unwrap();
            let Some(parse) = parse(&name, &text) else {
                continue;
            };
            checked += 1;
            // Punctuation tokens such as `${` and `#[` pair up in valid code.
            if parse.brackets(&text) != Some([0; 3]) {
                failures.push(format!("{name}: brackets {:?}", parse.brackets(&text)));
            }
            let found = parse.problems;
            for problem in found {
                let (line, column) = line_column(&text, problem.bytes.start);
                let source = text.lines().nth(line - 1).unwrap_or_default();
                failures.push(format!(
                    "{name}:{line}:{column}: {} | {source}",
                    problem.message
                ));
            }
        }
        assert!(checked >= 18, "{checked}");
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn vue_svelte_and_astro_scripts_are_checked_at_outer_file_lines() {
        assert_eq!(parser_name("App.vue"), Some("Vue"));
        assert_eq!(parser_name("Widget.svelte"), Some("Svelte"));
        assert_eq!(parser_name("Page.astro"), Some("Astro"));
        assert!(blocks("App.vue"));
        assert!(blocks("Widget.svelte"));
        assert!(blocks("Page.astro"));

        // Valid single- and multi-block SFCs (including scriptless templates) parse cleanly.
        for (file, text) in [
            (
                "App.vue",
                "<template>\n  <p>{{ count }}</p>\n</template>\n<script setup lang=\"ts\">\nimport { helper } from './helper';\nconst count: number = helper(1);\n</script>\n<style>.p { color: red; }</style>\n",
            ),
            ("Pure.vue", "<template>\n  <p>hi</p>\n</template>\n"),
            (
                "Widget.svelte",
                "<script context=\"module\" lang=\"ts\">\nexport const tag = 'w';\n</script>\n<script lang=\"ts\">\nimport { calc } from './calc';\nexport let count = 0;\n$: doubled = calc(count);\n</script>\n<button>{doubled}</button>\n",
            ),
            (
                "Page.astro",
                "---\nimport Card from './Card.astro';\nconst title: string = 'Home';\n---\n<Card title={title} />\n<script>\nimport { init } from './init';\ninit();\n</script>\n",
            ),
            // Two script tags on the same line parse independently without ASI errors.
            (
                "Inline.svelte",
                "<script>const a = 1</script><script>const b = 2</script>\n",
            ),
            // TSX script block.
            (
                "Jsx.vue",
                "<script lang=\"tsx\">\nexport const El = () => <div>ok</div>;\n</script>\n",
            ),
        ] {
            let parsed = parse(file, text).expect("component should parse");
            assert!(parsed.problems.is_empty(), "{file}: {:?}", parsed.problems);
            assert_eq!(parsed.brackets(text), Some([0; 3]), "{file}");
        }

        // Broken JS/TS inside <script> and Astro frontmatter reports outer-file line & column.
        let vue_broken = "<template>\n  <p>{{ count }}</p>\n</template>\n<script setup lang=\"ts\">\nfunction bad(a: number {\n  return a;\n}\n</script>\n";
        assert_eq!(
            first("App.vue", vue_broken).as_deref(),
            Some("5:23 missing `)`")
        );

        let svelte_broken = "<script context=\"module\">\nexport const ok = 1;\n</script>\n<script lang=\"ts\">\nconst value = (1 + 2;\n</script>\n";
        assert_eq!(
            first("Widget.svelte", svelte_broken).as_deref(),
            Some("5:21 missing `)`")
        );

        let astro_frontmatter_broken =
            "---\nimport Card from './Card.astro';\nconst bad = [1, 2;\n---\n<Card />\n";
        assert_eq!(
            first("Page.astro", astro_frontmatter_broken).as_deref(),
            Some("3:18 missing `]`")
        );

        let astro_script_broken = "---\nimport Card from './Card.astro';\n---\n<Card />\n<script>\nfunction init( {\n}\n</script>\n";
        assert_eq!(
            first("Page.astro", astro_script_broken).as_deref(),
            Some("6:14 unclosed `(`")
        );

        // Unbalanced brackets in separate script blocks must not cancel each other out.
        let split_unbalanced = "<script>\nfunction a() {\n</script>\n<script>\n}\n</script>\n";
        let parsed = parse("Split.svelte", split_unbalanced).unwrap();
        assert!(!parsed.problems.is_empty());
        assert_ne!(parsed.brackets(split_unbalanced), Some([0; 3]));

        // `judge` accepts clean script edits and blocks edits that break script syntax.
        let vue_before = "<template><p>ok</p></template>\n<script setup lang=\"ts\">\nimport { a } from './old';\nexport const b = a;\n</script>\n";
        assert_eq!(
            edit("App.vue", vue_before, "./old", "./new").1,
            Some(Verdict::Clean)
        );
        let (_, broken_verdict) = edit("App.vue", vue_before, "./old", "./new' + (");
        let Some(Verdict::Introduced {
            problem,
            parsed_before: true,
            certain: true,
            ..
        }) = broken_verdict
        else {
            panic!("expected blocking Introduced verdict, got {broken_verdict:?}");
        };
        assert!(
            located(
                "App.vue",
                &vue_before.replace("./old", "./new' + ("),
                &problem
            )
            .starts_with("App.vue:3:")
        );
    }
}
