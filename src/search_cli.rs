//! CLI option specs, read-only approval checks, and profile selection for
//! search and directory-listing tools (`rg`, `grep`, `git grep`, `ag`, `ack`,
//! `ls`, `tree`, `fd`, `find`, `git ls-files`).
//!
//! Lives in the shell layer (`justless_shell`) so `filters` and `known` never
//! depend on the output grouper in `search`.
use std::path::Path;

use crate::filters::Profile;

/// Accepted options for one tool. Any other option selects no profile, so a new
/// flag or output format reaches the ordinary preview.
/// Each field is a space-separated list.
pub(crate) struct Spec {
    flags: &'static str,
    valued: &'static str,
    /// Options accepted bare or with `=value`, such as grep's `--color`.
    optional: &'static str,
    /// Options that print file names instead of matching lines.
    lists: &'static str,
}

pub(crate) const RG: Spec = Spec {
    flags: "-i --ignore-case -s --case-sensitive -S --smart-case -w --word-regexp -x \
        --line-regexp -F --fixed-strings --no-fixed-strings -n --line-number -N --no-line-number \
        -H --with-filename --hidden --no-hidden -. -u --unrestricted --no-ignore --no-ignore-vcs \
        --no-ignore-parent --no-ignore-dot --no-ignore-global --no-ignore-exclude \
        --no-ignore-files --no-ignore-messages --no-require-git --require-git --ignore \
        --ignore-dot --ignore-exclude --ignore-files --ignore-global --ignore-messages \
        --ignore-parent --ignore-vcs --messages --glob-case-insensitive \
        --ignore-file-case-insensitive -L --follow --no-follow -U --multiline --no-multiline \
        --multiline-dotall --no-multiline-dotall -P --pcre2 --no-pcre2 --auto-hybrid-regex \
        --no-auto-hybrid-regex --unicode --no-unicode -o --only-matching --no-only-matching \
        -v --invert-match --no-invert-match --column -a --text --no-text --no-heading --heading \
        --no-messages --trim --no-trim --crlf --no-crlf --sort-files --no-sort-files --binary \
        --no-binary --no-config --one-file-system --no-one-file-system --vimgrep \
        --max-columns-preview --no-max-columns-preview -l --files-with-matches \
        --files-without-match --files",
    valued: "-e --regexp -f --file -g --glob --iglob -t --type -T --type-not --type-add -m \
        --max-count -A --after-context -B --before-context -C --context -d --max-depth \
        -M --max-columns -j --threads -E --encoding --engine --max-filesize --sort \
        --sortr --ignore-file -r --replace --color --colors",
    optional: "",
    lists: "-l --files-with-matches --files-without-match --files",
};

/// Every ripgrep 15 option, as `rg --help` lists it with the `--no-` forms that
/// turn one off, except those that run another program: `--pre` and
/// `--pre-glob`, which run a preprocessor on each file, `-z`/`--search-zip`, which
/// runs decompression programs, and `--hostname-bin`. Hooks route ripgrep with
/// any option, so a client that approves the rewrite checks it against this list.
const RG_READS: Spec = Spec {
    flags: "-s --case-sensitive --crlf -F --fixed-strings -i --ignore-case -v --invert-match \
        -x --line-regexp --mmap -U --multiline --multiline-dotall --no-unicode --unicode \
        --null-data -P --pcre2 -S --smart-case --stop-on-nonmatch -a --text -w --word-regexp \
        --auto-hybrid-regex --no-pcre2-unicode --pcre2-unicode --binary -L --follow \
        --glob-case-insensitive -. --hidden --ignore-file-case-insensitive --no-ignore \
        --no-ignore-dot --no-ignore-exclude --no-ignore-files --no-ignore-global \
        --no-ignore-parent --no-ignore-vcs --no-require-git --one-file-system -u \
        --unrestricted --block-buffered -b --byte-offset --column --heading -h --help \
        --include-zero --line-buffered -n --line-number -N --no-line-number \
        --max-columns-preview -0 --null -o --only-matching --passthru -p --pretty -q --quiet \
        --trim --vimgrep -H --with-filename -I --no-filename --sort-files -c --count \
        --count-matches -l --files-with-matches --files-without-match --json --debug \
        --no-ignore-messages --no-messages --stats --trace --files --no-config \
        --pcre2-version --type-list -V --version --ignore --ignore-dot --ignore-exclude \
        --ignore-files --ignore-global --ignore-messages --ignore-parent --ignore-vcs \
        --messages --require-git --no-auto-hybrid-regex --no-binary --no-block-buffered \
        --no-byte-offset --no-column --no-context-separator --no-crlf --no-encoding \
        --no-fixed-strings --no-follow --no-glob-case-insensitive --no-heading --no-hidden \
        --no-ignore-file-case-insensitive --no-include-zero --no-invert-match --no-json \
        --no-line-buffered --no-max-columns-preview --no-mmap --no-multiline \
        --no-multiline-dotall --no-one-file-system --no-pcre2 --no-pre --no-search-zip \
        --no-sort-files --no-stats --no-text --no-trim",
    valued: "-e --regexp -f --file --dfa-size-limit -E --encoding --engine -m --max-count \
        --regex-size-limit -j --threads -g --glob --iglob --ignore-file -d --max-depth \
        --max-filesize -t --type -T --type-not --type-add --type-clear -A --after-context -B \
        --before-context --color --colors -C --context --context-separator \
        --field-context-separator --field-match-separator --hyperlink-format -M --max-columns \
        --path-separator -r --replace --sort --sortr --generate",
    optional: "",
    lists: "",
};

pub(crate) const GREP: Spec = Spec {
    flags: "-r -R --recursive --dereference-recursive -n --line-number -i --ignore-case \
        --no-ignore-case -y -w --word-regexp -x --line-regexp -v --invert-match -E \
        --extended-regexp -F --fixed-strings -G --basic-regexp -P --perl-regexp -o \
        --only-matching -s --no-messages -I -a --text -H --with-filename -b \
        --byte-offset -U --binary --line-buffered -l --files-with-matches -L \
        --files-without-match",
    valued: "-e --regexp -f --file -m --max-count -A --after-context -B --before-context -C \
        --context --include --exclude --exclude-dir --exclude-from -d --directories -D \
        --devices --binary-files",
    optional: "--color --colour",
    lists: "-l --files-with-matches -L --files-without-match",
};

pub(crate) const GIT_GREP: Spec = Spec {
    flags: "-n --line-number -i --ignore-case -w --word-regexp -v --invert-match -E \
        --extended-regexp -F --fixed-strings -G --basic-regexp -P --perl-regexp -I -a \
        --text --untracked --cached --exclude-standard --recurse-submodules -o \
        --only-matching --column --full-name -r --recursive --and --or --not --all-match \
        --no-color -l --files-with-matches --name-only -L --files-without-match",
    valued: "-e -f -A --after-context -B --before-context -C --context --max-depth -m \
        --max-count --threads",
    optional: "--color",
    lists: "-l --files-with-matches --name-only -L --files-without-match",
};

pub(crate) const AG: Spec = Spec {
    flags: "-i --ignore-case -s --case-sensitive -S --smart-case -w --word-regexp -Q \
        --literal -v --invert-match -o --only-matching -u --unrestricted -U \
        --skip-vcs-ignores --hidden -a --all-types -t --all-text -f --follow --color \
        --nocolor --noheading --nogroup --numbers --column --vimgrep --search-binary -l \
        --files-with-matches -L --files-without-matches",
    valued: "-A --after -B --before -C --context -G --file-search-regex -g --ignore \
        --ignore-dir --depth -m --max-count -p --path-to-ignore",
    optional: "",
    lists: "-l --files-with-matches -L --files-without-matches -g",
};

pub(crate) const ACK: Spec = Spec {
    flags: "-i --ignore-case -I --no-ignore-case -S --smart-case -w --word-regexp -x \
        --line-regexp -Q --literal -v --invert-match -o -H --with-filename --nocolor \
        --nogroup --noheading --column -k --known-types -r -R --recurse -s --follow \
        --nofollow --nopager --noenv -l --files-with-matches -L --files-without-matches \
        -f",
    valued: "-A --after-context -B --before-context -C --context -m --max-count -g --type \
        --ignore-dir --noignore-dir --ignore-file --match",
    optional: "--color",
    lists: "-l --files-with-matches -L --files-without-matches -f -g",
};

pub(crate) const LS: Spec = Spec {
    flags: "-a -A -l -R -h -F -p -t -S -r -1 -U -c -u -G -d -n -L -s -i --all --almost-all \
        --recursive --human-readable --classify --reverse --full-time \
        --group-directories-first",
    valued: "--sort --time-style",
    optional: "--color",
    lists: "",
};

const TREE: Spec = Spec {
    flags: "-a -d -f -F -C -n -l -x -v -t -r -c -U -h -s --dirsfirst --filesfirst --noreport \
        --gitignore --prune --matchdirs --ignore-case",
    valued: "-L -I -P --filelimit --charset --sort",
    optional: "",
    lists: "",
};

const FD: Spec = Spec {
    flags: "-H --hidden -I --no-ignore --no-ignore-vcs -u --unrestricted -s --case-sensitive \
        -i --ignore-case -g --glob --regex -F --fixed-strings -a --absolute-path -L \
        --follow -p --full-path --strip-cwd-prefix --prune --one-file-system \
        --show-errors --no-require-git",
    valued: "-d --max-depth --min-depth --exact-depth -t --type -e --extension -E --exclude \
        -S --size --changed-within --changed-before -o --owner --max-results -j \
        --threads --base-directory --search-path -c --color --ignore-file",
    optional: "",
    lists: "",
};

const LS_FILES: Spec = Spec {
    flags: "-c --cached -o --others -i --ignored --exclude-standard -m --modified -d \
        --deleted -k --killed --directory --no-empty-directory --full-name \
        --recurse-submodules --error-unmatch --deduplicate",
    valued: "-x --exclude -X --exclude-from --exclude-per-directory",
    optional: "",
    lists: "",
};

#[derive(Default)]
pub(crate) struct Parsed<'a> {
    pub(crate) seen: Vec<(&'static str, Option<&'a str>)>,
    pub positional: Vec<&'a str>,
}

impl Parsed<'_> {
    pub fn has(&self, names: &[&str]) -> bool {
        self.seen.iter().any(|(flag, _)| names.contains(flag))
    }

    pub(crate) fn has_any(&self, list: &str) -> bool {
        list.split_whitespace().any(|name| self.has(&[name]))
    }

    pub(crate) fn value(&self, names: &[&str]) -> Option<&str> {
        self.seen
            .iter()
            .find(|(flag, _)| names.contains(flag))
            .and_then(|(_, value)| *value)
    }
}

/// Parse options against a spec, including short clusters such as `-rnI` and `-A3`.
pub(crate) fn parse<'a>(args: &[&'a str], spec: &Spec) -> Option<Parsed<'a>> {
    let known = |name: &str, list: &'static str| list.split_whitespace().find(|f| *f == name);
    let mut parsed = Parsed {
        seen: Vec::with_capacity(args.len()),
        positional: Vec::with_capacity(args.len().min(4)),
    };
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        if arg == "--" {
            parsed.positional.extend(args);
            break;
        }
        if arg.starts_with("--") {
            let (key, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(k, v)| (k, Some(v)));
            if let Some(flag) = known(key, spec.valued) {
                let value = match inline {
                    Some(value) => value,
                    None => args.next()?,
                };
                parsed.seen.push((flag, Some(value)));
            } else {
                let flag = known(key, spec.optional)
                    .or_else(|| inline.is_none().then(|| known(key, spec.flags)).flatten())?;
                parsed.seen.push((flag, inline));
            }
        } else if arg.len() > 1 && arg.starts_with('-') {
            let body = &arg[1..];
            let mut buf = [0u8; 5];
            buf[0] = b'-';
            for (i, c) in body.char_indices() {
                let n = c.encode_utf8(&mut buf[1..]).len();
                let flag = std::str::from_utf8(&buf[..1 + n]).ok()?;
                if let Some(flag) = known(flag, spec.valued) {
                    let rest = &body[i + c.len_utf8()..];
                    let value = if rest.is_empty() { args.next()? } else { rest };
                    parsed.seen.push((flag, Some(value)));
                    break;
                }
                parsed.seen.push((known(flag, spec.flags)?, None));
            }
        } else {
            parsed.positional.push(arg);
        }
    }
    Some(parsed)
}

pub(crate) fn basename(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(|p| p.to_str())
        .unwrap_or(program)
}

/// The option spec of a search or listing and its arguments after any
/// subcommand, `Some((None, args))` for `find`, which has its own allow list, or
/// `None` for any other program.
fn spec<'w, 'a>(words: &'w [&'a str]) -> Option<(Option<&'static Spec>, &'w [&'a str])> {
    let (&program, args) = words.split_first()?;
    Some(match (basename(program), args) {
        ("rg", _) => (Some(&RG), args),
        ("grep" | "egrep" | "fgrep", _) => (Some(&GREP), args),
        ("git", rest) => match crate::filters::git_display_subcommand(rest) {
            ["grep", tail @ ..] => (Some(&GIT_GREP), tail),
            ["ls-files", tail @ ..] => (Some(&LS_FILES), tail),
            _ => return None,
        },
        ("ag", _) => (Some(&AG), args),
        ("ack" | "ack-grep", _) => (Some(&ACK), args),
        ("ls", _) => (Some(&LS), args),
        ("tree", _) => (Some(&TREE), args),
        ("fd" | "fdfind", _) => (Some(&FD), args),
        ("find", _) => (None, args),
        _ => return None,
    })
}

/// Whether a search or listing passes only options its spec lists, or `None` for
/// any other program. Every listed option only selects, matches or formats what
/// the tool reads and prints, so any other option fails, such as ripgrep's
/// `--pre`, `--hostname-bin` and `-z`, which run other programs, `fd --exec` or
/// `find -exec`. Hooks route ripgrep with any option, so it is checked against
/// all of its options that only read (see `RG_READS`); the others are routed
/// only with the display options of their spec.
pub fn read_only(words: &[&str]) -> Option<bool> {
    let (spec, args) = spec(words)?;
    let rg = words
        .first()
        .is_some_and(|program| basename(program) == "rg");
    Some(match spec {
        Some(_) if rg => parse(args, &RG_READS).is_some(),
        Some(spec) => parse(args, spec).is_some(),
        None => find_display(args),
    })
}

/// Select the search or listing profile for display-oriented invocations only.
/// Machine formats, counts, NUL separators and side effects select nothing.
pub fn select(words: &[&str]) -> Option<Profile> {
    let (spec, args) = spec(words)?;
    let Some(spec) = spec else {
        return find_display(args).then_some(Profile::Listing);
    };
    let parsed = parse(args, spec)?;
    if spec.lists.is_empty() {
        return Some(Profile::Listing);
    }
    if std::ptr::eq(spec, &GREP) {
        // grep prints file names only when it recurses or reads several files.
        let recursive = parsed.has(&["-r", "-R", "--recursive", "--dereference-recursive"])
            || parsed.value(&["-d", "--directories"]) == Some("recurse");
        let explicit = parsed.has(&["-e", "--regexp", "-f", "--file"]);
        let files = parsed.positional.len() - usize::from(!explicit).min(parsed.positional.len());
        // One file's numbered lines with context still read as blocks.
        let blocks = parsed.has(CONTEXT) && parsed.has(&["-n", "--line-number"]);
        if !(recursive
            || files >= 2
            || files == 1 && (blocks || parsed.has(&["-H", "--with-filename"])))
        {
            return None;
        }
    }
    // rg prints file names as headings only on request, and only numbered blocks
    // read them.
    if parsed.has(&["--heading"]) && !(parsed.has(CONTEXT) && parsed.has(&["-n", "--line-number"]))
    {
        return None;
    }
    Some(if parsed.has_any(spec.lists) {
        Profile::Listing
    } else {
        Profile::Search
    })
}

/// Options that print lines around each match.
pub(crate) const CONTEXT: &[&str] = &[
    "-A",
    "-B",
    "-C",
    "--after-context",
    "--before-context",
    "--context",
    "--after",
    "--before",
];

/// A search tool's spec and options, unless it lists file names, such as
/// `rg --files .`, which prints no lines and may have no pattern.
pub(crate) fn searched<'a>(words: &[&'a str]) -> Option<(&'static Spec, Parsed<'a>)> {
    let (&program, args) = words.split_first()?;
    let (spec, args) = match (basename(program), args) {
        ("rg", _) => (&RG, args),
        ("grep" | "egrep" | "fgrep", _) => (&GREP, args),
        ("git", rest) => match crate::filters::git_display_subcommand(rest) {
            ["grep", tail @ ..] => (&GIT_GREP, tail),
            _ => return None,
        },
        ("ag", _) => (&AG, args),
        ("ack" | "ack-grep", _) => (&ACK, args),
        _ => return None,
    };
    let parsed = parse(args, spec).filter(|parsed| !parsed.has_any(spec.lists))?;
    Some((spec, parsed))
}

/// The patterns and the path operands of a search.
pub(crate) fn operands<'p, 'a>(parsed: &'p Parsed<'a>) -> (Vec<&'a str>, &'p [&'a str]) {
    let explicit: Vec<&str> = parsed
        .seen
        .iter()
        .filter(|(flag, _)| matches!(*flag, "-e" | "--regexp"))
        .filter_map(|(_, value)| *value)
        .collect();
    if explicit.is_empty() && !parsed.has(&["-f", "--file"]) {
        let pattern = usize::from(!parsed.positional.is_empty());
        let (pattern, paths) = parsed.positional.split_at(pattern);
        (pattern.to_vec(), paths)
    } else {
        (explicit, &parsed.positional)
    }
}

/// Whether a search prints lines around its matches, such as `grep -A5`. Its
/// report shows blocks rather than matching lines.
pub(crate) fn prints_context(words: &[&str]) -> bool {
    searched(words).is_some_and(|(_, parsed)| parsed.has(CONTEXT))
}

/// Whether a search pattern matches every line, such as `grep -rn "" file`. The
/// agent asked for those lines, and a report grouped by file would show only a few.
pub(crate) fn matches_every_line(words: &[&str]) -> bool {
    const EVERY_LINE: &[&str] = &["", "^", "$", ".", ".*", "^.*", ".*$", "^.*$"];
    searched(words).is_some_and(|(_, parsed)| {
        operands(&parsed)
            .0
            .iter()
            .any(|pattern| EVERY_LINE.contains(pattern))
    })
}

// `find` options are single-dash words, so it has its own allow list. Actions such
// as -exec and -delete and formats such as -print0, -printf and -ls select nothing.
fn find_display(args: &[&str]) -> bool {
    let mut args = args.iter().copied().peekable();
    while args.next_if(|a| matches!(*a, "-H" | "-L" | "-P")).is_some() {}
    while args
        .next_if(|a| !a.starts_with('-') && !matches!(*a, "(" | ")" | "!" | ","))
        .is_some()
    {}
    while let Some(arg) = args.next() {
        match arg {
            "-name" | "-iname" | "-path" | "-ipath" | "-wholename" | "-iwholename" | "-regex"
            | "-iregex" | "-regextype" | "-type" | "-xtype" | "-maxdepth" | "-mindepth"
            | "-mtime" | "-mmin" | "-atime" | "-amin" | "-ctime" | "-cmin" | "-newer"
            | "-newermt" | "-newerct" | "-size" | "-perm" | "-user" | "-group" | "-uid"
            | "-gid" | "-links" | "-inum" | "-samefile" => {
                if args.next().is_none() {
                    return false;
                }
            }
            "("
            | ")"
            | "!"
            | "-not"
            | "-a"
            | "-and"
            | "-o"
            | "-or"
            | "-prune"
            | "-print"
            | "-empty"
            | "-follow"
            | "-xdev"
            | "-mount"
            | "-depth"
            | "-d"
            | "-true"
            | "-false"
            | "-readable"
            | "-writable"
            | "-executable"
            | "-nouser"
            | "-nogroup"
            | "-daystart"
            | "-noleaf"
            | "-ignore_readdir_race" => {}
            _ => return false,
        }
    }
    true
}

/// Whether a command hook should route this command, or `None` when it is not a
/// search or listing. A plain `ls` is usually short, so only `ls -l` and `ls -R` go.
pub fn route(words: &[&str]) -> Option<bool> {
    let unwrapped = crate::wrappers::hook_effective(words)?;
    let refs: Vec<&str> = unwrapped.iter().map(String::as_str).collect();
    let words = crate::filters::unwrap_tool(&refs);
    select(words)?;
    if basename(words[0]) == "ls" {
        return Some(parse(&words[1..], &LS)?.has(&["-l", "--full-time", "-R", "--recursive"]));
    }
    Some(true)
}

/// An option that keeps a recursive search out of Justless's own state directory.
/// grep and ack read hidden directories, so they would match archived logs and,
/// without an input-is-output check, the stdout file of the run itself. ripgrep and
/// ag skip hidden directories unless asked to search them.
pub fn exclude_state(words: &[&str]) -> Option<&'static str> {
    let (&program, args) = words.split_first()?;
    let spec = match basename(program) {
        "grep" | "egrep" | "fgrep" => &GREP,
        "ack" | "ack-grep" => &ACK,
        "ag" => &AG,
        "rg" => &RG,
        _ => return None,
    };
    // Searching inside the state directory on purpose keeps it. A pattern or option
    // value that mentions it does not. Unknown options count every word as a path.
    let operands = match parse(args, spec) {
        Some(parsed) => {
            let explicit = parsed.has(&["-e", "--regexp", "-f", "--file"]);
            let pattern = usize::from(!explicit).min(parsed.positional.len());
            parsed.positional[pattern..].to_vec()
        }
        None => args.to_vec(),
    };
    if operands
        .iter()
        .any(|path| path.split('/').any(|part| part == ".justless"))
    {
        return None;
    }
    let hidden = || {
        args.iter().any(|a| {
            matches!(*a, "--hidden" | "--unrestricted")
                || a.starts_with('-') && !a.starts_with("--") && a.contains(['u', '.'])
        })
    };
    match basename(program) {
        "grep" | "egrep" | "fgrep" => Some("--exclude-dir=.justless"),
        "ack" | "ack-grep" => Some("--ignore-dir=.justless"),
        "ag" if hidden() => Some("--ignore=.justless"),
        "rg" if hidden() => Some("--glob=!.justless"),
        _ => None,
    }
}
