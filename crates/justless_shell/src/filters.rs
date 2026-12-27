//! Command selection and line filters shared by explicit runs and agent hooks.
use crate::wrappers::{EffectiveWords, effective_words};
use justless_core::view_util::{any_eq_ascii_ci, program_name};
use std::borrow::Cow;
use std::ffi::OsString;
use std::path::Path;

use anyhow::{Context, Result};
use regex::Regex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Containers,
    ComposeContainers,
    Pods,
    Deployments,
    StatefulSets,
    DaemonSets,
    ReplicaSets,
    Jobs,
    Nodes,
    JsTests,
    Logs,
    Lint,
    Search,
    Listing,
}

impl Profile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Containers => "docker ps",
            Self::ComposeContainers => "docker compose ps",
            Self::Pods => "kubectl get pods",
            Self::Deployments => "kubectl get deployments",
            Self::StatefulSets => "kubectl get statefulsets",
            Self::DaemonSets => "kubectl get daemonsets",
            Self::ReplicaSets => "kubectl get replicasets",
            Self::Jobs => "kubectl get jobs",
            Self::Nodes => "kubectl get nodes",
            Self::JsTests => "JavaScript tests",
            Self::Logs => "container logs",
            Self::Lint => "lint",
            Self::Search => "search",
            Self::Listing => "listing",
        }
    }

    pub fn inventory(self) -> bool {
        !matches!(
            self,
            Self::JsTests | Self::Logs | Self::Lint | Self::Search | Self::Listing
        )
    }
}

#[inline]
fn split_flag(arg: &str) -> (&str, Option<&str>) {
    arg.split_once('=')
        .map_or((arg, None), |(f, v)| (f, Some(v)))
}

#[inline]
fn flag_name(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(f, _)| f)
}

#[inline]
fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Whether an option has a value that is not another option: the one
/// attached with `=`, or else the next argument, which only then is consumed.
fn valid_opt_value<'a>(inline: Option<&str>, rest: &mut impl Iterator<Item = &'a str>) -> bool {
    inline
        .or_else(|| rest.next())
        .is_some_and(|v| !v.is_empty() && !v.starts_with('-'))
}

// Accept display-oriented options explicitly for resource commands. A new flag or
// custom output format should reach the original command until we understand it.
fn display_options(mut args: &[&str], flags: &[&str], valued: &[&str], names: bool) -> bool {
    while let Some((&arg, rest)) = args.split_first() {
        args = rest;
        let (key, inline) = split_flag(arg);
        if valued.contains(&key) {
            if inline.is_none() {
                let Some((&v, rest)) = args.split_first() else {
                    return false;
                };
                if v.starts_with('-') {
                    return false;
                }
                args = rest;
            }
        } else if !(flags.contains(&arg) || names && !arg.starts_with('-')) {
            return false;
        }
    }
    true
}

/// Valued prefix option matched before a subcommand: exact names (taking the next
/// arg), `--long=VAL` for any `--*` name, and optional attached short prefixes.
struct PrefixValued {
    names: &'static [&'static str],
    attached: &'static [&'static str],
    valid: fn(&str) -> bool,
}

impl PrefixValued {
    const fn new(
        names: &'static [&'static str],
        attached: &'static [&'static str],
        valid: fn(&str) -> bool,
    ) -> Self {
        Self {
            names,
            attached,
            valid,
        }
    }
}

fn strip_prefix_opts<'a, 'b>(
    mut args: &'a [&'b str],
    bools: &[&str],
    valued: &[PrefixValued],
    reject_unknown_flag: bool,
    fail_on_invalid: bool,
) -> Option<&'a [&'b str]> {
    'outer: while let Some((&arg, rest)) = args.split_first() {
        if bools.contains(&arg) {
            args = rest;
            continue;
        }
        for opt in valued {
            let extracted = if opt.names.contains(&arg) {
                let Some((&val, tail)) = rest.split_first() else {
                    return (!fail_on_invalid).then_some(args);
                };
                Some((val, tail))
            } else if let Some((key, val)) = arg.split_once('=')
                && key.starts_with("--")
                && opt.names.contains(&key)
            {
                Some((val, rest))
            } else {
                opt.attached
                    .iter()
                    .find_map(|p| arg.strip_prefix(p).filter(|v| !v.is_empty()))
                    .map(|val| (val, rest))
            };
            if let Some((val, next)) = extracted {
                if !(opt.valid)(val) {
                    return (!fail_on_invalid).then_some(args);
                }
                args = next;
                continue 'outer;
            }
        }
        if reject_unknown_flag && arg.starts_with('-') {
            return None;
        }
        break;
    }
    Some(args)
}

/// Whether `arg` is a safe workspace-relative directory or file path:
/// non-empty, not a flag, not absolute, not under `~`, no `$`, no `..`, and
/// no Windows drive prefix or backslash.
pub fn is_local_dir(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with(['/', '\\', '~'])
        && !arg.contains(['$', '\\'])
        && arg.as_bytes().get(1) != Some(&b':')
        && local_argument(arg)
}

/// Whether `arg` is a safe workspace/package selector for `pnpm -F/--filter`,
/// `npm -w/--workspace`, or `yarn workspace`: non-empty, not a flag, no `$`,
/// and no escaping path (`..`, absolute, or `~`), including inside pnpm `{dir}`
/// braces or `...` graph selectors.
fn is_workspace_filter(arg: &str) -> bool {
    if arg.is_empty() || arg.starts_with('-') || arg.contains(['$', '\\']) {
        return false;
    }
    let trimmed = arg
        .trim_start_matches("...")
        .trim_end_matches("...")
        .trim_start_matches('^')
        .trim_start_matches('!');
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(trimmed);
    !inner.is_empty()
        && !inner.starts_with(['/', '~'])
        && inner.as_bytes().get(1) != Some(&b':')
        && local_argument(inner)
        && local_argument(arg)
}

/// Whether `word` is a safe rustup toolchain selector such as `+nightly`,
/// `+stable`, `+1.91`, or `+nightly-2026-01-01`.
pub fn is_cargo_toolchain(word: &str) -> bool {
    let Some(name) = word.strip_prefix('+') else {
        return false;
    };
    !name.is_empty()
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Cargo arguments after an optional leading rustup `+TOOLCHAIN` selector.
pub fn cargo_args<'a, 'b>(args: &'a [&'b str]) -> &'a [&'b str] {
    match args {
        [toolchain, rest @ ..] if is_cargo_toolchain(toolchain) => rest,
        _ => args,
    }
}

/// Skip safe workspace/filter flags before a `pnpm`, `npm`, or `yarn`
/// subcommand. Returns `None` when a workspace flag has a missing or unsafe
/// value (such as `-C /tmp`, `--dir ../outside`, `--prefix ~/x`, `--cwd /etc`).
pub fn js_workspace_args<'a, 'b>(program: &str, args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    const PNPM: &[PrefixValued] = &[
        PrefixValued::new(&["-F", "--filter"], &["-F"], is_workspace_filter),
        PrefixValued::new(&["-C", "--dir"], &["-C"], is_local_dir),
    ];
    const NPM: &[PrefixValued] = &[
        PrefixValued::new(&["-w", "--workspace"], &[], is_workspace_filter),
        PrefixValued::new(&["--prefix"], &[], is_local_dir),
    ];
    const YARN: &[PrefixValued] = &[PrefixValued::new(&["--cwd"], &[], is_local_dir)];
    match program {
        "pnpm" => strip_prefix_opts(args, &["-r", "--recursive"], PNPM, false, true),
        "npm" => strip_prefix_opts(args, &["--workspaces"], NPM, false, true),
        "yarn" => {
            let rest = strip_prefix_opts(args, &[], YARN, false, true)?;
            match rest {
                ["workspace", after @ ..] => {
                    let (&pkg, tail) = after.split_first()?;
                    if !is_workspace_filter(pkg) {
                        return None;
                    }
                    strip_prefix_opts(tail, &[], YARN, false, true)
                }
                _ => Some(rest),
            }
        }
        _ => Some(args),
    }
}

fn is_compose_name(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.contains("..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Skip safe `docker compose` / `podman compose` global options before the
/// subcommand (`ps`, `logs`, `build`). Enforces `is_local_dir` on `-f`/`--file`,
/// `--project-directory`, and `--env-file` so files outside the workspace stay
/// rejected. Returns `None` on invalid, unsafe, or unknown global options.
pub fn compose_subcommand<'a, 'b>(args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    const OPTS: &[PrefixValued] = &[
        PrefixValued::new(
            &["-f", "--file", "--project-directory", "--env-file"],
            &["-f"],
            is_local_dir,
        ),
        PrefixValued::new(
            &["-p", "--project-name", "--profile"],
            &["-p"],
            is_compose_name,
        ),
        PrefixValued::new(&["--ansi"], &[], |m| {
            matches!(m, "never" | "always" | "auto")
        }),
        PrefixValued::new(&["--progress"], &[], |m| {
            matches!(m, "auto" | "tty" | "plain" | "quiet")
        }),
    ];
    strip_prefix_opts(args, &["--compatibility"], OPTS, true, true)
}

/// Skip package-runner prefixes such as `npx`, `uv run` and `bundle exec` so the
/// tool they launch selects the profile.
pub fn unwrap_tool<'a, 'b>(words: &'a [&'b str]) -> &'a [&'b str] {
    runners(words).0
}

/// Strip only documented boolean prefix flags (plus optional `--`) for a
/// specific package runner, stopping at the first non-matching token.
fn strip_runner_flags<'a, 'b>(mut args: &'a [&'b str], allowed: &[&str]) -> &'a [&'b str] {
    while let Some((&word, rest)) = args.split_first() {
        if word == "--" {
            return rest;
        }
        if allowed.contains(&word) {
            args = rest;
        } else {
            break;
        }
    }
    args
}

/// The tool behind any package-runner prefixes, and whether a prefix may download
/// the tool or install packages before it runs.
fn runners<'a, 'b>(mut words: &'a [&'b str]) -> (&'a [&'b str], bool) {
    let mut fetches = false;
    loop {
        // `uv/pdm/pixi/volta/poetry/pipenv/dotenvx/doppler run`,
        // `fnm/asdf/pyenv/rbenv exec`, `fvm`, and `corepack` sync or switch
        // toolchains or inject environment state.
        let wrapped = match words {
            ["uv", "run", rest @ ..] => Some(crate::wrappers::uv_run_rest(rest)),
            ["pdm", "run", rest @ ..] => Some(crate::wrappers::pdm_run_rest(rest)),
            ["pixi", "run", rest @ ..] => Some(crate::wrappers::pixi_run_rest(rest)),
            ["fvm", "flutter" | "dart", ..] => Some(crate::wrappers::fvm_rest(words)),
            ["corepack", "pnpm" | "yarn" | "npm", ..] => {
                Some(crate::wrappers::corepack_rest(words))
            }
            ["volta", "run", rest @ ..] => Some(crate::wrappers::volta_run_rest(rest)),
            ["mise", "exec" | "x", rest @ ..] => Some(crate::wrappers::mise_exec_rest(rest)),
            ["fnm", "exec", rest @ ..] => Some(crate::wrappers::fnm_exec_rest(rest)),
            ["asdf" | "pyenv" | "rbenv", "exec", rest @ ..] => {
                Some(crate::wrappers::shim_exec_rest(rest))
            }
            ["poetry", "run", rest @ ..] => Some(crate::wrappers::poetry_run_rest(rest)),
            ["pipenv", "run", rest @ ..] => Some(crate::wrappers::pipenv_run_rest(rest)),
            ["dotenvx", "run", rest @ ..] => Some(crate::wrappers::dotenvx_run_rest(rest)),
            ["doppler", "run", rest @ ..] => Some(crate::wrappers::doppler_run_rest(rest)),
            _ => None,
        };
        if let Some(resolved) = wrapped {
            match resolved {
                Some(inner) => {
                    fetches = true;
                    words = inner;
                    continue;
                }
                None => return (words, true),
            }
        }
        let (rest, downloads) = match words {
            ["npx", rest @ ..] => (
                strip_runner_flags(
                    rest,
                    &["-y", "--yes", "-q", "--quiet", "--no", "--no-install"],
                ),
                true,
            ),
            ["bunx", rest @ ..] => (
                strip_runner_flags(rest, &["-y", "--yes", "-q", "--quiet", "--bun"]),
                true,
            ),
            ["pnpx", rest @ ..] | ["pnpm" | "yarn" | "bun", "dlx", rest @ ..] => {
                (strip_runner_flags(rest, &["-q", "--quiet"]), true)
            }
            ["uvx", rest @ ..] => (
                strip_runner_flags(rest, &["-q", "--quiet", "--offline"]),
                true,
            ),
            ["hatch" | "rye", "run", rest @ ..] => (strip_runner_flags(rest, &[]), true),
            ["direnv", "exec", dir, rest @ ..] if is_local_dir(dir) => (rest, true),
            // These run a tool the project already installed; only `--` separates
            // runner options from the command.
            ["pnpm" | "yarn" | "bun", "exec", rest @ ..] | ["bundle", "exec", rest @ ..] => {
                (strip_runner_flags(rest, &[]), false)
            }
            ["pnpm" | "yarn", rest @ ..] => match js_workspace_args(words[0], rest) {
                Some(["exec", tail @ ..]) => (strip_runner_flags(tail, &[]), false),
                _ => return (words, fetches),
            },
            ["python" | "python3", "-m", tool, ..]
                if matches!(
                    *tool,
                    "ruff"
                        | "mypy"
                        | "flake8"
                        | "pylint"
                        | "pyright"
                        | "basedpyright"
                        | "black"
                        | "bandit"
                        | "semgrep"
                        | "checkov"
                        | "pip"
                        | "pipdeptree"
                        | "pip_audit"
                        | "sqlfluff"
                        | "pre_commit"
                        | "yamllint"
                        | "ansiblelint"
                ) =>
            {
                (&words[2..], true)
            }
            _ => return (words, fetches),
        };
        fetches |= downloads;
        // An option such as `uv run --with PKG` or `npx -p PKG` stays with its runner.
        if rest.is_empty() || rest[0].is_empty() || rest[0].starts_with('-') {
            return (words, fetches);
        }
        words = rest;
    }
}

/// A short name for the tool in a lint report, such as `cargo clippy` or `ruff check`.
pub fn tool_label(args: &[OsString]) -> String {
    let words: Vec<_> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    tool_label_words(&words)
}

pub fn tool_label_words(words: &[&str]) -> String {
    let owned_vec;
    let refs_vec;
    let slice: &[&str] = match effective_words(words) {
        Some(EffectiveWords::Borrowed(slice)) => slice,
        Some(EffectiveWords::Owned(owned)) => {
            owned_vec = owned;
            refs_vec = owned_vec.iter().map(String::as_str).collect::<Vec<_>>();
            &refs_vec
        }
        None => words,
    };
    let words = unwrap_tool(slice);
    let Some((program, rest)) = words.split_first() else {
        return "other".into();
    };
    let program = program_name(program);
    // A search or listing argument is a pattern or path, never a subcommand.
    if matches!(
        program,
        "rg" | "grep"
            | "egrep"
            | "fgrep"
            | "ag"
            | "ack"
            | "ack-grep"
            | "find"
            | "ls"
            | "tree"
            | "fd"
            | "fdfind"
    ) {
        return program.to_owned();
    }
    let rest = match program {
        "cargo" => cargo_args(rest),
        "pnpm" | "npm" | "yarn" => js_workspace_args(program, rest).unwrap_or(rest),
        _ => rest,
    };
    match rest.first() {
        Some(sub)
            if sub.starts_with(|c: char| c.is_ascii_lowercase())
                && sub.chars().all(|c| c.is_ascii_lowercase() || c == '-') =>
        {
            format!("{program} {sub}")
        }
        _ => program.to_owned(),
    }
}

fn lint_display(args: &[&str]) -> bool {
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        let (flag, value) = split_flag(arg);
        match flag {
            // ShellCheck's gcc format is one of the recognized shapes.
            "-f" | "--format" if value.or_else(|| args.peek().copied().copied()) == Some("gcc") => {
                if value.is_none() {
                    args.next();
                }
            }
            // Cargo's human and short message formats are recognized shapes;
            // JSON machine formats keep the ordinary preview.
            "--message-format" => {
                let val = value.or_else(|| args.next().copied()).unwrap_or("");
                if !matches!(val, "human" | "short") {
                    return false;
                }
            }
            "-f" | "--format" | "--output-format" | "--formatter" | "--reporter" | "--out"
            | "--output" | "--output-file" | "-o" | "--json" | "-json" | "--watch" | "-w"
            | "--serve" | "--statistics" | "--show-source" | "--pretty" | "-h" | "--help"
            | "--version" => {
                return false;
            }
            _ if flag.eq_ignore_ascii_case("--outfile")
                || flag.eq_ignore_ascii_case("--outdir")
                || flag.eq_ignore_ascii_case("--tsbuildinfofile")
                || flag.eq_ignore_ascii_case("--declarationdir") =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

fn extract_format_value<'a>(
    arg: &'a str,
    short: &str,
    long: &str,
    args: &mut std::iter::Peekable<std::slice::Iter<'a, &'a str>>,
) -> Option<Option<&'a str>> {
    let (flag, inline) = split_flag(arg);
    if flag == long || (!short.is_empty() && flag == short) {
        let val = inline.or_else(|| args.next_if(|next| !next.starts_with('-')).copied());
        return Some(val);
    }
    if !short.is_empty()
        && let Some(attached) = arg.strip_prefix(short)
        && !attached.is_empty()
    {
        return Some(Some(attached));
    }
    None
}

/// Whether `tflint` arguments run a read-only human-readable lint (`default` or
/// `compact` format), leaving `--init`, `--fix`, machine formats, and help/version
/// untouched.
fn tflint_display(args: &[&str]) -> bool {
    let mut iter = args.iter().peekable();
    while let Some(&arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if let Some(val) = extract_format_value(arg, "-f", "--format", &mut iter) {
            if !matches!(val, Some("default" | "compact")) {
                return false;
            }
            continue;
        }
        let (flag, inline) = split_flag(arg);
        if matches!(
            flag,
            "--init"
                | "--fix"
                | "--help"
                | "-h"
                | "--version"
                | "-v"
                | "--output"
                | "-o"
                | "--json"
                | "--sarif"
                | "--watch"
                | "-w"
        ) || (arg.starts_with("-o") && arg.len() > 2)
        {
            return false;
        }
        if inline.is_none()
            && matches!(
                flag,
                "--chdir"
                    | "--config"
                    | "-c"
                    | "--var-file"
                    | "--var"
                    | "--filter"
                    | "--only"
                    | "--enable-rule"
                    | "--disable-rule"
                    | "--enable-plugin"
                    | "--minimum-failure-severity"
                    | "--call-module-type"
                    | "--color"
            )
        {
            let _ = iter.next_if(|next| !next.starts_with('-'));
        }
    }
    true
}

/// Whether `bandit` arguments run a read-only human-readable security scan,
/// leaving non-text `-f`/`--format`, `-o`/`--output`, `--msg-template`, and
/// `--help`/`--version` untouched.
fn bandit_display(args: &[&str]) -> bool {
    let mut iter = args.iter().peekable();
    while let Some(&arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if let Some(val) = extract_format_value(arg, "-f", "--format", &mut iter) {
            if !matches!(val, Some("txt" | "screen")) {
                return false;
            }
            continue;
        }
        let (flag, inline) = split_flag(arg);
        if matches!(
            flag,
            "-o" | "--output"
                | "--msg-template"
                | "--json"
                | "--sarif"
                | "-h"
                | "--help"
                | "--version"
                | "--watch"
                | "-w"
        ) || (arg.starts_with("-o") && arg.len() > 2)
        {
            return false;
        }
        if inline.is_none()
            && matches!(
                flag,
                "--configfile"
                    | "--ini"
                    | "--number"
                    | "--skip"
                    | "--tests"
                    | "--exclude"
                    | "--baseline"
                    | "--aggregate"
                    | "--profile"
            )
        {
            let _ = iter.next_if(|next| !next.starts_with('-'));
            continue;
        }
        // Short option clusters such as `-rf json` or `-ro out.txt`.
        if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            for (idx, ch) in cluster.char_indices() {
                match ch {
                    'h' | 'o' => return false,
                    'f' => {
                        let rest = &cluster[idx + 1..];
                        let val = if rest.is_empty() {
                            iter.next_if(|next| !next.starts_with('-')).copied()
                        } else {
                            Some(rest)
                        };
                        if !matches!(val, Some("txt" | "screen")) {
                            return false;
                        }
                        break;
                    }
                    'c' | 'n' | 's' | 't' | 'x' | 'b' | 'a' | 'p' => {
                        if cluster[idx + 1..].is_empty() {
                            let _ = iter.next_if(|next| !next.starts_with('-'));
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    true
}

/// Whether `semgrep` (`semgrep`, `semgrep scan`, `semgrep ci`) runs a read-only
/// human-readable CLI scan without machine output formats, autofixes, file
/// outputs, or non-scan subcommands (`login`, `logout`, `publish`, etc.).
fn semgrep_display(args: &[&str]) -> bool {
    let rest = match args.first().copied() {
        Some("scan" | "ci") => &args[1..],
        Some(
            "login"
            | "logout"
            | "publish"
            | "install-semgrep-pro"
            | "lsp"
            | "show"
            | "test"
            | "validate"
            | "mcp"
            | "shouldafound",
        ) => return false,
        _ => args,
    };
    let mut iter = rest.iter().peekable();
    while let Some(&arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = split_flag(arg);
        if matches!(
            flag,
            "--json"
                | "--json-output"
                | "--sarif"
                | "--sarif-output"
                | "--gitlab-sast"
                | "--gitlab-sast-output"
                | "--gitlab-secrets"
                | "--gitlab-secrets-output"
                | "--junit-xml"
                | "--junit-xml-output"
                | "--emacs"
                | "--emacs-output"
                | "--vim"
                | "--vim-output"
                | "--text-output"
                | "--files-with-matches"
                | "--autofix"
                | "--dryrun"
                | "--output"
                | "-o"
                | "--help"
                | "-h"
                | "--version"
                | "--test"
                | "--validate"
                | "--dump-command-for-core"
                | "--show-supported-languages"
                | "--login"
                | "--logout"
                | "--publish"
        ) || (arg.starts_with("-o") && arg.len() > 2)
        {
            return false;
        }
        if inline.is_none()
            && matches!(
                flag,
                "--config"
                    | "--pattern"
                    | "--lang"
                    | "--jobs"
                    | "--exclude"
                    | "--include"
                    | "--severity"
                    | "--baseline-commit"
                    | "--metrics"
                    | "--max-memory"
                    | "--timeout"
            )
        {
            let _ = iter.next_if(|next| !next.starts_with('-'));
            continue;
        }
        if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            for (idx, ch) in cluster.char_indices() {
                match ch {
                    'a' | 'o' | 'h' => return false,
                    'c' | 'f' | 'e' | 'l' | 'j' | 'm' => {
                        if cluster[idx + 1..].is_empty() {
                            let _ = iter.next_if(|next| !next.starts_with('-'));
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    true
}

/// Whether `helm lint` arguments run a read-only local chart lint (allowing
/// `-f`/`--values` and rejecting `--help`/`--version`/machine output options).
fn helm_lint_display(args: &[&str]) -> bool {
    let mut iter = args.iter().peekable();
    while let Some(&arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = split_flag(arg);
        if matches!(
            flag,
            "-h" | "--help" | "--version" | "-o" | "--output" | "--json" | "--format"
        ) || (arg.starts_with("-o") && arg.len() > 2)
        {
            return false;
        }
        if inline.is_none()
            && matches!(
                flag,
                "-f" | "--values"
                    | "--set"
                    | "--set-string"
                    | "--set-file"
                    | "--set-json"
                    | "--set-literal"
                    | "-n"
                    | "--namespace"
                    | "--kube-version"
            )
        {
            let _ = iter.next_if(|next| !next.starts_with('-'));
        }
    }
    true
}

/// Whether `cargo deny` arguments run display-mode `check` (rejecting `--format`
/// other than `human`, `-g`/`--graph`, non-`check` subcommands such as `fetch`,
/// `init`, `list`, `repair`, and `--help`/`--version`).
fn cargo_deny_check_display(args: &[&str]) -> bool {
    let mut iter = args.iter().peekable();
    let mut saw_check = false;
    while let Some(&arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if let Some(val) = extract_format_value(arg, "-f", "--format", &mut iter) {
            if val != Some("human") {
                return false;
            }
            continue;
        }
        let (flag, inline) = split_flag(arg);
        if matches!(
            flag,
            "-h" | "--help" | "-V" | "--version" | "--json" | "-o" | "--output" | "-g" | "--graph"
        ) || (arg.starts_with("-o") && arg.len() > 2)
            || (arg.starts_with("-g") && arg.len() > 2)
        {
            return false;
        }
        if inline.is_none()
            && matches!(
                flag,
                "-L" | "--log-level"
                    | "--manifest-path"
                    | "-c"
                    | "--config"
                    | "--feature-depth"
                    | "--target"
                    | "-F"
                    | "--features"
                    | "--color"
                    | "-A"
                    | "--allow"
                    | "-W"
                    | "--warn"
                    | "-D"
                    | "--deny"
            )
        {
            let _ = iter.next_if(|next| !next.starts_with('-'));
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        if !saw_check {
            if arg == "check" {
                saw_check = true;
            } else {
                return false;
            }
        }
    }
    saw_check
}

/// Whether `oxlint` arguments run a read-only human-readable lint (`default`
/// format or no format flag), leaving machine/alternate formats (`json`,
/// `github`, `gitlab`, `unix`, `checkstyle`, `junit`, `stylish`, etc.),
/// `--init`, `--print-config`, `--rules`, `--lsp`, and help/version untouched.
fn oxlint_display(args: &[&str]) -> bool {
    let mut iter = args.iter().peekable();
    while let Some(&arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if let Some(val) = extract_format_value(arg, "-f", "--format", &mut iter) {
            if val != Some("default") {
                return false;
            }
            continue;
        }
        let (flag, inline) = split_flag(arg);
        if matches!(
            flag,
            "--init"
                | "--print-config"
                | "--rules"
                | "--lsp"
                | "--output"
                | "-o"
                | "--json"
                | "--watch"
                | "-w"
                | "-h"
                | "--help"
                | "-V"
                | "--version"
        ) || (arg.starts_with("-o") && arg.len() > 2)
        {
            return false;
        }
        if inline.is_none()
            && matches!(
                flag,
                "-c" | "--config"
                    | "--tsconfig"
                    | "--ignore-path"
                    | "--ignore-pattern"
                    | "--threads"
                    | "-A"
                    | "--allow"
                    | "-W"
                    | "--warn"
                    | "-D"
                    | "--deny"
                    | "--max-warnings"
            )
        {
            let _ = iter.next_if(|next| !next.starts_with('-'));
        }
    }
    true
}

fn lint_profile(program: &str, args: &[&str]) -> bool {
    match program {
        "tflint" => tflint_display(args),
        "bandit" => bandit_display(args),
        "semgrep" => semgrep_display(args),
        "oxlint" => oxlint_display(args),
        "helm" => matches!(args, ["lint", rest @ ..] if helm_lint_display(rest)),
        "cargo" if cargo_args(args).first() == Some(&"deny") => {
            cargo_deny_check_display(&cargo_args(args)[1..])
        }
        // The standalone `cargo-deny` binary takes the same arguments as `cargo deny`
        // and prints the same diagnostics, so it shares the lint report.
        "cargo-deny" => cargo_deny_check_display(args),
        _ => lint_tool(program, args) && lint_display(args),
    }
}

fn lint_tool(program: &str, args: &[&str]) -> bool {
    match (program, args) {
        ("cargo", args) => match cargo_args(args) {
            ["clippy" | "check" | "build", ..] => true,
            ["doc", rest @ ..] => !rest.contains(&"--open"),
            _ => false,
        },
        ("ruff", ["check", ..])
        | ("biome", ["check" | "lint" | "ci", ..])
        | ("ty", ["check", ..])
        | ("golangci-lint", ["run", ..])
        | ("go", ["vet" | "build", ..])
        | ("dotnet", ["build" | "restore", ..])
        | ("swift", ["build", ..])
        | (
            "flake8" | "pylint" | "mypy" | "pyright" | "basedpyright" | "eslint" | "oxlint" | "tsc"
            | "vue-tsc" | "shellcheck" | "rubocop" | "staticcheck" | "swiftlint" | "hadolint",
            _,
        ) => true,
        // Bare `make` keeps no profile so adaptive budgets still treat `make` without
        // a target label (such as `make -j8 lint`) as a generic runner.
        ("make", []) => false,
        ("make" | "gmake", _) => make_build_args(args),
        ("ninja", _) => ninja_build_args(args),
        ("cmake", ["--build", rest @ ..]) => cmake_build_args(rest),
        ("gradle" | "gradlew" | "./gradlew", _) => gradle_build_args(args),
        ("mvn" | "mvnw" | "./mvnw", _) => mvn_build_args(args),
        _ => false,
    }
}

/// Whether a build target name runs tests or another non-compile action rather
/// than compiling code.
fn is_non_build_target(target: &str) -> bool {
    let lower: Cow<'_, str> = if target.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(target.to_ascii_lowercase())
    } else {
        Cow::Borrowed(target)
    };
    if matches!(
        lower.as_ref(),
        "test"
            | "tests"
            | "check"
            | "checks"
            | "ctest"
            | "bench"
            | "benchmark"
            | "benchmarks"
            | "install"
            | "uninstall"
            | "deploy"
            | "publish"
            | "serve"
            | "server"
            | "run"
            | "dev"
            | "start"
            | "stop"
            | "restart"
            | "watch"
            | "fmt"
            | "format"
            | "help"
            | "version"
            | "info"
            | "list"
            | "doc"
            | "docs"
            | "man"
            | "distclean"
            | "mrproper"
            | "clobber"
            | "migrate"
            | "seed"
            | "shell"
            | "repl"
            | "console"
            | "experimental"
            | "nightly"
            | "continuous"
    ) {
        return true;
    }
    lower.split(['-', '_', '/', ':', '.']).any(|part| {
        matches!(
            part,
            "test"
                | "tests"
                | "unittest"
                | "unittests"
                | "ctest"
                | "e2e"
                | "spec"
                | "specs"
                | "bench"
                | "benchmark"
                | "benchmarks"
        )
    })
}

fn build_targets_ok(targets: &[&str]) -> bool {
    targets.is_empty()
        || (targets.iter().any(|t| !t.eq_ignore_ascii_case("clean"))
            && targets.iter().all(|t| !is_non_build_target(t)))
}

fn make_build_args(args: &[&str]) -> bool {
    let mut targets = Vec::new();
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            targets.extend(iter.filter(|a| !a.contains('=')));
            break;
        }
        let (flag, inline) = split_flag(arg);
        if matches!(
            flag,
            "-n" | "--just-print"
                | "--dry-run"
                | "--recon"
                | "-q"
                | "--question"
                | "-p"
                | "--print-data-base"
                | "-v"
                | "--version"
                | "-h"
                | "--help"
        ) {
            return false;
        }
        if matches!(
            flag,
            "-j" | "--jobs" | "-l" | "--load-average" | "--max-load"
        ) {
            if inline.is_none() && iter.peek().is_some_and(|next| is_digits(next)) {
                iter.next();
            }
            continue;
        }
        if matches!(
            flag,
            "-C" | "--directory"
                | "-f"
                | "--file"
                | "--makefile"
                | "-I"
                | "--include-dir"
                | "-o"
                | "--old-file"
                | "--assume-old"
                | "-W"
                | "--what-if"
                | "--new-file"
                | "--assume-new"
                | "--eval"
                | "-O"
                | "--output-sync"
        ) {
            if inline.is_none() {
                iter.next();
            }
            continue;
        }
        if !arg.starts_with('-') && !arg.contains('=') {
            targets.push(arg);
        }
    }
    build_targets_ok(&targets)
}

fn ninja_build_args(args: &[&str]) -> bool {
    let mut targets = Vec::new();
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            targets.extend(iter);
            break;
        }
        if matches!(arg, "-n" | "-h" | "--help" | "--version") || arg.starts_with("-t") {
            return false;
        }
        if matches!(arg, "-C" | "-f" | "-j" | "-k" | "-l" | "-d" | "-w") {
            iter.next();
        } else if !arg.starts_with('-') {
            targets.push(arg);
        }
    }
    build_targets_ok(&targets)
}

fn cmake_build_args(rest: &[&str]) -> bool {
    let Some((&dir, tail)) = rest.split_first() else {
        return false;
    };
    if dir.starts_with('-') {
        return false;
    }
    let mut targets = Vec::new();
    let mut iter = tail.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            return iter
                .filter(|a| !a.starts_with('-') && !a.contains('='))
                .all(|t| !t.eq_ignore_ascii_case("clean") && !is_non_build_target(t));
        }
        let (flag, inline) = split_flag(arg);
        if matches!(flag, "--target" | "-t") {
            if let Some(value) = inline {
                targets.push(value);
            } else {
                while let Some(next) = iter.next_if(|a| !a.starts_with('-')) {
                    targets.push(next);
                }
            }
        } else if matches!(flag, "--config" | "-j" | "--parallel") && inline.is_none() {
            iter.next();
        }
    }
    build_targets_ok(&targets)
}

fn jvm_build_args(
    args: &[&str],
    extra_reject: &[&str],
    valued: &[&str],
    reject_define_test: bool,
    is_build_task: impl Fn(&str) -> bool,
) -> bool {
    let is_test_prop = |prop: &str| matches!(flag_name(prop), "test" | "it.test");
    let mut has_build = false;
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        let (flag, inline) = split_flag(arg);
        if matches!(flag, "--help" | "-h" | "--version" | "-v")
            || extra_reject.contains(&flag)
            || (reject_define_test && arg.strip_prefix("-D").is_some_and(is_test_prop))
        {
            return false;
        }
        if valued.contains(&flag) {
            if inline.is_none() {
                let next = iter.next();
                if reject_define_test
                    && matches!(flag, "-D" | "--define")
                    && next.is_some_and(is_test_prop)
                {
                    return false;
                }
            }
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        let task = if reject_define_test {
            arg
        } else {
            arg.rsplit(':').next().unwrap_or(arg)
        };
        if task == "clean" {
            continue;
        }
        if !is_build_task(task) {
            return false;
        }
        has_build = true;
    }
    has_build
}

fn gradle_build_args(args: &[&str]) -> bool {
    const VALUED: &[&str] = &[
        "-x",
        "--exclude-task",
        "--console",
        "--warning-mode",
        "--max-workers",
        "-b",
        "--build-file",
        "-c",
        "--settings-file",
        "-p",
        "--project-dir",
        "-I",
        "--init-script",
        "-g",
        "--gradle-user-home",
        "-P",
        "--project-prop",
        "-D",
        "--system-prop",
        "--include-build",
        "--priority",
        "--configuration-cache-problems",
        "--dependency-verification",
        "--write-verification-metadata",
    ];
    jvm_build_args(
        args,
        &["--tests", "--continuous", "-t", "--dry-run", "-m"],
        VALUED,
        false,
        |task| {
            matches!(
                task,
                "build"
                    | "assemble"
                    | "classes"
                    | "testClasses"
                    | "jar"
                    | "war"
                    | "ear"
                    | "bootJar"
                    | "bootWar"
                    | "shadowJar"
            ) || task.starts_with("compile")
                || task.starts_with("assemble")
        },
    )
}

fn mvn_build_args(args: &[&str]) -> bool {
    const VALUED: &[&str] = &[
        "-T",
        "--threads",
        "-pl",
        "--projects",
        "-rf",
        "--resume-from",
        "-f",
        "--file",
        "-s",
        "--settings",
        "-gs",
        "--global-settings",
        "-P",
        "--activate-profiles",
        "-l",
        "--log-file",
        "-t",
        "--toolchains",
        "-gt",
        "--global-toolchains",
        "-D",
        "--define",
    ];
    jvm_build_args(args, &[], VALUED, true, |task| {
        matches!(
            task,
            "validate"
                | "compile"
                | "test-compile"
                | "package"
                | "generate-sources"
                | "process-sources"
                | "process-resources"
                | "process-classes"
                | "generate-test-sources"
                | "process-test-sources"
                | "process-test-resources"
                | "prepare-package"
        )
    })
}

const DOCKER_LOG_FLAGS: &[&str] = &[
    "-t",
    "--timestamps",
    "--details",
    "--no-color",
    "--no-log-prefix",
];
const DOCKER_LOG_VALUED: &[&str] = &["--since", "--until", "--tail", "-n"];
const KUBECTL_GET_VALUED: &[&str] = &[
    "-n",
    "--namespace",
    "--context",
    "-l",
    "--selector",
    "--field-selector",
    "--sort-by",
];

/// Skip `kubectl` namespace/context options given before the verb.
fn kubectl_subcommand<'a, 'b>(mut args: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, rest)) = args.split_first() {
        if ["--namespace", "-n", "--context"].contains(&arg)
            && rest.first().is_some_and(|v| !v.starts_with('-'))
        {
            args = &rest[1..];
        } else if arg.starts_with("--namespace=") || arg.starts_with("--context=") {
            args = rest;
        } else {
            break;
        }
    }
    args
}

pub fn profile(words: &[&str]) -> Option<Profile> {
    let unwrapped = crate::wrappers::hook_effective_slice(words)?;
    let words = unwrap_tool(unwrapped);
    if let Some(profile) = crate::search_cli::select(words) {
        return Some(profile);
    }
    let (&program, mut args) = words.split_first()?;
    if lint_profile(program, args) {
        return Some(Profile::Lint);
    }
    if program == "kubectl" {
        args = kubectl_subcommand(args);
    }
    match (program, args) {
        (
            "docker" | "podman",
            ["ps", tail @ ..] | ["container", "ls" | "list" | "ps", tail @ ..],
        ) if display_options(
            tail,
            &["-a", "--all", "--no-trunc", "--latest", "-l"],
            &["-f", "--filter", "-n", "--last"],
            false,
        ) =>
        {
            Some(Profile::Containers)
        }
        ("docker" | "podman", ["compose", rest @ ..]) => match compose_subcommand(rest)? {
            ["ps", tail @ ..]
                if display_options(
                    tail,
                    &["-a", "--all", "--no-trunc", "--orphans"],
                    &["--status", "--filter"],
                    true,
                ) =>
            {
                Some(Profile::ComposeContainers)
            }
            ["logs", tail @ ..]
                if display_options(tail, DOCKER_LOG_FLAGS, DOCKER_LOG_VALUED, true) =>
            {
                Some(Profile::Logs)
            }
            _ => None,
        },
        ("kubectl", ["get", resource, tail @ ..])
            if display_options(tail, &["-A", "--all-namespaces"], KUBECTL_GET_VALUED, true) =>
        {
            match *resource {
                "po" | "pod" | "pods" => Some(Profile::Pods),
                "deploy" | "deployment" | "deployments" | "deployments.apps" => {
                    Some(Profile::Deployments)
                }
                "sts" | "statefulset" | "statefulsets" | "statefulsets.apps" => {
                    Some(Profile::StatefulSets)
                }
                "ds" | "daemonset" | "daemonsets" | "daemonsets.apps" => Some(Profile::DaemonSets),
                "rs" | "replicaset" | "replicasets" | "replicasets.apps" => {
                    Some(Profile::ReplicaSets)
                }
                "job" | "jobs" | "jobs.batch" => Some(Profile::Jobs),
                "no" | "node" | "nodes" => Some(Profile::Nodes),
                _ => None,
            }
        }
        ("docker" | "podman", ["logs", tail @ ..] | ["container", "logs", tail @ ..])
            if display_options(tail, DOCKER_LOG_FLAGS, DOCKER_LOG_VALUED, true) =>
        {
            Some(Profile::Logs)
        }
        ("kubectl" | "oc", ["logs", tail @ ..])
            if display_options(
                tail,
                &[
                    "-p",
                    "--previous",
                    "--timestamps",
                    "--all-containers",
                    "--prefix",
                ],
                &[
                    "--since",
                    "--since-time",
                    "--tail",
                    "-c",
                    "--container",
                    "-n",
                    "--namespace",
                    "--context",
                    "-l",
                    "--selector",
                ],
                true,
            ) =>
        {
            Some(Profile::Logs)
        }
        ("pnpm" | "npm" | "yarn", rest) => match js_workspace_args(program, rest)? {
            sub @ (["test", ..] | ["run", "test", ..]) if js_display(sub) => Some(Profile::JsTests),
            sub @ ["run", script, ..] if is_js_test_script(script) && js_display(sub) => {
                Some(Profile::JsTests)
            }
            sub @ [script, ..]
                if matches!(program, "pnpm" | "yarn")
                    && is_js_test_script(script)
                    && js_display(sub) =>
            {
                Some(Profile::JsTests)
            }
            _ => None,
        },
        ("bun", ["test", ..] | ["run", "test", ..])
        | ("jest", _)
        | ("vitest", ["run", ..])
        | ("node", ["--test", ..])
            if js_display(args) =>
        {
            Some(Profile::JsTests)
        }
        ("bun", ["run", script, ..] | [script, ..])
            if is_js_test_script(script) && js_display(args) =>
        {
            Some(Profile::JsTests)
        }
        ("vitest", rest)
            if !matches!(
                rest.first().copied(),
                Some("watch" | "dev" | "bench" | "init" | "list")
            ) && rest
                .iter()
                .take_while(|a| **a != "--")
                .any(|a| *a == "--run")
                && js_display(args) =>
        {
            Some(Profile::JsTests)
        }
        _ => None,
    }
}

/// Whether `script` names a JS test script variant such as `test:unit`,
/// `test:e2e`, `test-unit`, or `test-integration` (never watch/interactive/UI).
fn is_js_test_script(script: &str) -> bool {
    let Some(rest) = script
        .strip_prefix("test:")
        .or_else(|| script.strip_prefix("test-"))
    else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'))
        && !rest.split([':', '-', '_', '.']).any(|part| {
            matches!(
                part.to_ascii_lowercase().as_str(),
                "watch" | "ui" | "debug" | "inspect" | "interactive" | "dev" | "serve" | "headed"
            )
        })
}

fn js_display(args: &[&str]) -> bool {
    !args.iter().any(|a| {
        matches!(
            flag_name(a),
            "--watch"
                | "--watchAll"
                | "--watch-all"
                | "-w"
                | "--ui"
                | "--interactive"
                | "--inspect"
                | "--inspect-brk"
                | "--debug"
                | "--json"
                | "--reporter"
                | "--reporters"
                | "--test-reporter"
                | "--test-reporter-destination"
                | "--outputFile"
                | "--output-file"
                | "--listTests"
                | "--showConfig"
                | "--updateSnapshot"
                | "-u"
                | "--coverage"
                | "--help"
                | "--version"
        )
    })
}

/// Whether a command only reads and prints JSON for the agent to look at: `gh`
/// list and view commands with `--json`, `gh api` GET requests, `kubectl get -o
/// json`, `docker ps`, `images` and `inspect` in JSON, `cargo metadata` and `npm ls
/// --json`. Its output is shown as JSON tables or compact JSON (see `jsonview`)
/// when that is smaller. Every option must be one these tools document for such a
/// read, so a request that writes, waits, filters the JSON or names a file
/// elsewhere keeps its own form.
pub fn json_output(words: &[&str]) -> bool {
    let Some(unwrapped) = crate::wrappers::hook_effective_slice(words) else {
        return false;
    };
    let words = unwrap_tool(unwrapped);
    let Some((&program, args)) = words.split_first() else {
        return false;
    };
    match (program, args) {
        ("gh", ["api", rest @ ..]) => gh_api(rest),
        ("gh", ["search", kind, rest @ ..]) if !kind.starts_with('-') => gh_json(rest),
        (
            "gh",
            [
                "pr" | "issue" | "repo" | "run" | "release" | "workflow" | "label" | "cache"
                | "codespace",
                "list" | "ls" | "view" | "status" | "checks",
                rest @ ..,
            ],
        ) => gh_json(rest),
        ("kubectl", _) => kubectl_json(args),
        ("docker", _) => docker_json(args),
        ("cargo", args) => match cargo_args(args) {
            ["metadata", rest @ ..] => {
                display_options(
                    rest,
                    &[
                        "--no-deps",
                        "--offline",
                        "--frozen",
                        "--locked",
                        "--all-features",
                        "--no-default-features",
                        "-q",
                        "--quiet",
                    ],
                    &[
                        "--format-version",
                        "--features",
                        "-F",
                        "--filter-platform",
                        "--manifest-path",
                    ],
                    false,
                ) && option_values(rest, &["--format-version"]).all(|version| version == "1")
                    && option_values(rest, &["--manifest-path"]).all(local_argument)
            }
            _ => false,
        },
        ("npm", args) => match js_workspace_args("npm", args) {
            Some(["ls" | "list" | "la" | "ll", rest @ ..]) => {
                rest.contains(&"--json")
                    && display_options(
                        rest,
                        &[
                            "--json",
                            "--all",
                            "-a",
                            "--long",
                            "-l",
                            "--global",
                            "-g",
                            "--link",
                            "--package-lock-only",
                            "--workspaces",
                            "--include-workspace-root",
                        ],
                        &["--depth", "--omit", "--include", "--workspace", "-w"],
                        true,
                    )
            }
            _ => false,
        },
        _ => false,
    }
}

/// The arguments that are neither an option nor the value of one in `valued`.
fn operands<'a>(args: &[&'a str], valued: &[&str]) -> Vec<&'a str> {
    let mut operands = Vec::new();
    let mut words = args.iter();
    while let Some(&arg) = words.next() {
        if valued.contains(&arg) {
            words.next();
        } else if !arg.starts_with('-') {
            operands.push(arg);
        }
    }
    operands
}

/// The values given to any of `names`, as `NAME VALUE` or `NAME=VALUE`.
fn option_values<'a>(args: &'a [&'a str], names: &'a [&str]) -> impl Iterator<Item = &'a str> {
    args.iter()
        .enumerate()
        .filter_map(move |(index, arg)| match arg.split_once('=') {
            Some((name, value)) if names.contains(&name) => Some(value),
            None if names.contains(arg) => args.get(index + 1).copied(),
            _ => None,
        })
}

/// `gh api` options for a GET request to a GitHub endpoint path whose response is
/// printed as it came: no fields or input, which make it a POST, no other method,
/// no full URL, and no `--jq` or `--template`, which print something else.
fn gh_api(args: &[&str]) -> bool {
    const VALUED: &[&str] = &[
        "-H",
        "--header",
        "-X",
        "--method",
        "--cache",
        "-p",
        "--preview",
    ];
    // A full URL could name another host.
    matches!(operands(args, VALUED).as_slice(),
        [endpoint] if *endpoint != "graphql" && !endpoint.contains("://"))
        && display_options(
            args,
            &["--paginate", "--slurp", "-i", "--include"],
            VALUED,
            true,
        )
        && option_values(args, &["-X", "--method"]).all(|method| method.eq_ignore_ascii_case("GET"))
        && option_values(args, &["-H", "--header"]).all(|header| {
            header.split_once(':').is_some_and(|(name, _)| {
                let name = name.trim();
                name.eq_ignore_ascii_case("accept")
                    || name.eq_ignore_ascii_case("x-github-api-version")
            })
        })
}

/// Options of a `gh` list or view command that prints the `--json` fields as they
/// are, without opening a browser or waiting.
fn gh_json(args: &[&str]) -> bool {
    let flags = || args.iter().map(|arg| flag_name(arg));
    flags().any(|flag| flag == "--json")
        && !flags().any(|flag| {
            matches!(
                flag,
                "--web" | "-w" | "--watch" | "--jq" | "-q" | "--template" | "-t"
            )
        })
}

fn is_safe_kubectl_json_resource(kind: &str) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "po" | "pod"
            | "pods"
            | "deploy"
            | "deployment"
            | "deployments"
            | "deployments.apps"
            | "sts"
            | "statefulset"
            | "statefulsets"
            | "statefulsets.apps"
            | "ds"
            | "daemonset"
            | "daemonsets"
            | "daemonsets.apps"
            | "rs"
            | "replicaset"
            | "replicasets"
            | "replicasets.apps"
            | "job"
            | "jobs"
            | "jobs.batch"
            | "no"
            | "node"
            | "nodes"
            | "svc"
            | "service"
            | "services"
            | "ing"
            | "ingress"
            | "ingresses"
            | "pvc"
            | "pvcs"
            | "cj"
            | "cronjob"
            | "cronjobs"
            | "cronjobs.batch"
            | "ev"
            | "event"
            | "events"
    )
}

fn kubectl_json_operands_safe(ops: &[&str]) -> bool {
    let Some((&first, rest)) = ops.split_first() else {
        return false;
    };
    if first.contains('/') {
        ops.iter().all(|op| {
            op.split_once('/').is_some_and(|(kind, name)| {
                !name.is_empty()
                    && !name.contains('/')
                    && !kind.contains(',')
                    && is_safe_kubectl_json_resource(kind)
            })
        })
    } else {
        first
            .split(',')
            .all(|part| !part.is_empty() && is_safe_kubectl_json_resource(part))
            && rest.iter().all(|op| !op.contains('/') && !op.contains(','))
    }
}

/// `kubectl get` with JSON output, an explicit non-secret resource allowlist,
/// and only display options, after any namespace or context given before the verb.
fn kubectl_json(args: &[&str]) -> bool {
    let ["get", rest @ ..] = kubectl_subcommand(args) else {
        return false;
    };
    let mut json = false;
    let mut others = Vec::with_capacity(rest.len());
    let mut words = rest.iter();
    while let Some(&arg) = words.next() {
        let value = match arg {
            "-o" | "--output" => words.next().copied(),
            _ => arg
                .strip_prefix("--output=")
                .or_else(|| arg.strip_prefix("-o="))
                .or_else(|| arg.strip_prefix("-o")),
        };
        match value {
            Some("json") => json = true,
            Some(_) => return false,
            None => others.push(arg),
        }
    }
    let ops = operands(&others, KUBECTL_GET_VALUED);
    json && kubectl_json_operands_safe(&ops)
        && display_options(
            &others,
            &["-A", "--all-namespaces", "--ignore-not-found"],
            KUBECTL_GET_VALUED,
            true,
        )
}

/// `docker ps` and `docker images` with `--format json`, and `docker inspect`,
/// which prints JSON unless given another format.
fn docker_json(args: &[&str]) -> bool {
    let json = |args: &[&str], names: &[&str], default: bool| {
        let mut formats = option_values(args, names).peekable();
        match formats.peek() {
            None => default,
            Some(_) => formats.all(|format| matches!(format, "json" | "{{json .}}")),
        }
    };
    match args {
        ["ps", tail @ ..] | ["container", "ls" | "list" | "ps", tail @ ..] => {
            json(tail, &["--format"], false)
                && display_options(
                    tail,
                    &[
                        "-a",
                        "--all",
                        "--no-trunc",
                        "--latest",
                        "-l",
                        "-s",
                        "--size",
                    ],
                    &["-f", "--filter", "-n", "--last", "--format"],
                    false,
                )
        }
        ["images", tail @ ..] | ["image", "ls" | "list", tail @ ..] => {
            json(tail, &["--format"], false)
                && display_options(
                    tail,
                    &["-a", "--all", "--digests", "--no-trunc"],
                    &["-f", "--filter", "--format"],
                    true,
                )
        }
        ["inspect", tail @ ..]
        | [
            "container" | "image" | "volume" | "network",
            "inspect",
            tail @ ..,
        ] => {
            const VALUED: &[&str] = &["-f", "--format", "--type"];
            json(tail, &["-f", "--format"], true)
                && !operands(tail, VALUED).is_empty()
                && display_options(tail, &["-s", "--size"], VALUED, true)
        }
        _ => false,
    }
}

/// Strict allowlist of harmless display-only `git -c KEY=VALUE` pairs.
/// Never allows `core.fsmonitor`, `core.sshCommand`, `credential.helper`,
/// `diff.external`, `alias.*`, `filter.*`, non-`cat` pagers, or arbitrary keys.
fn is_safe_git_config(spec: &str) -> bool {
    const SAFE: &[(&[&str], &[&str])] = &[
        (
            &["color.ui", "color.status", "color.diff", "color.branch"],
            &["always", "auto", "never", "true", "false"],
        ),
        (
            &["diff.algorithm"],
            &["myers", "default", "minimal", "patience", "histogram"],
        ),
        (
            &["diff.colormoved"],
            &[
                "no",
                "default",
                "plain",
                "blocks",
                "zebra",
                "dimmed-zebra",
                "dimmed_zebra",
                "true",
                "false",
            ],
        ),
        (
            &["log.date"],
            &[
                "relative",
                "local",
                "iso",
                "iso8601",
                "iso-local",
                "iso-strict",
                "iso8601-strict",
                "iso-strict-local",
                "rfc",
                "rfc2822",
                "rfc-local",
                "short",
                "short-local",
                "raw",
                "raw-local",
                "human",
                "human-local",
                "unix",
                "default",
                "default-local",
                "auto:human",
            ],
        ),
        (
            &["status.short", "status.branch"],
            &["true", "false", "yes", "no", "on", "off", "1", "0"],
        ),
    ];
    let Some((key, value)) = spec.split_once('=') else {
        return false;
    };
    if key.eq_ignore_ascii_case("core.pager") {
        return value == "cat";
    }
    SAFE.iter()
        .any(|(keys, values)| any_eq_ascii_ci(key, keys) && any_eq_ascii_ci(value, values))
}

const GIT_GLOBAL_FLAGS: &[&str] = &[
    "--no-pager",
    "-P",
    "--no-optional-locks",
    "--no-replace-objects",
    "--literal-pathspecs",
    "--glob-pathspecs",
    "--noglob-pathspecs",
    "--icase-pathspecs",
];

/// Skip Git global options that only disable pagers/locks, control pathspec
/// matching, or set allowlisted display-only `-c` keys without changing
/// directory or repository.
pub fn git_display_subcommand<'a, 'b>(args: &'a [&'b str]) -> &'a [&'b str] {
    const OPTS: &[PrefixValued] = &[PrefixValued::new(&["-c"], &["-c"], is_safe_git_config)];
    strip_prefix_opts(args, GIT_GLOBAL_FLAGS, OPTS, false, false).unwrap_or(args)
}

/// Like [`git_display_subcommand`], also skipping `-C <LOCAL_DIR>` (strictly
/// workspace-relative via [`is_local_dir`]) for non-auto-approved routing.
/// Returns `None` if a `-C` or `-c` flag has a missing or unsafe value.
fn git_routed_subcommand<'a, 'b>(args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    const OPTS: &[PrefixValued] = &[
        PrefixValued::new(&["-C"], &["-C"], is_local_dir),
        PrefixValued::new(&["-c"], &["-c"], is_safe_git_config),
    ];
    strip_prefix_opts(args, GIT_GLOBAL_FLAGS, OPTS, false, true)
}

fn git_display_match(sub: &[&str]) -> bool {
    match sub {
        ["diff" | "show" | "status" | "log", ..] => true,
        ["branch", branch_args @ ..] => git_branch_display(branch_args),
        ["tag", tag_args @ ..] => git_tag_display(tag_args),
        ["stash", "list", stash_args @ ..] => git_stash_list_display(stash_args),
        ["reflog", reflog_args @ ..] => git_reflog_display(reflog_args),
        ["blame", blame_args @ ..] => git_blame_display(blame_args),
        ["worktree", "list", worktree_args @ ..] => git_worktree_list_display(worktree_args),
        ["submodule", "status", submodule_args @ ..] => {
            git_submodule_status_display(submodule_args)
        }
        _ => false,
    }
}

/// Whether `words` is a read-only Git display command that uses only validated
/// local `-C <LOCAL_DIR>` and/or allowlisted display `-c` options, suitable for
/// ask-mode routing (such as Antigravity CLI Tier 2) without auto-approval.
pub fn git_local_routed(words: &[&str]) -> bool {
    let Some((&program, rest)) = words.split_first() else {
        return false;
    };
    program_name(program) == "git" && git_routed_subcommand(rest).is_some_and(git_display_match)
}

pub fn legacy_hook(words: &[&str]) -> bool {
    let Some(unwrapped) = crate::wrappers::hook_effective_slice(words) else {
        return false;
    };
    match unwrap_tool(unwrapped) {
        ["cargo", rest @ ..] => match cargo_args(rest) {
            ["build" | "check" | "clippy" | "test" | "tree", ..] | ["nextest", "run", ..] => true,
            ["doc", doc_rest @ ..] => !doc_rest.contains(&"--open"),
            _ => false,
        },
        ["make" | "gmake" | "ninja", ..]
        | ["cmake", "--build", ..]
        | ["dotnet", "build" | "test" | "restore", ..]
        | ["swift", "build" | "test", ..]
        | ["go", "test" | "build", ..]
        | ["python" | "python3", "-m", "pytest", ..]
        | ["pytest" | "rg", ..] => true,
        ["gradle" | "gradlew" | "./gradlew", rest @ ..]
            if rest.first() != Some(&"dependencies") =>
        {
            true
        }
        ["mvn" | "mvnw" | "./mvnw", rest @ ..] if rest.first() != Some(&"dependency:tree") => true,
        ["git", rest @ ..] => git_routed_subcommand(rest).is_some_and(git_display_match),
        _ => false,
    }
}

/// Shared scanner for `git tag` and `git branch` display-listing options.
/// Positional operands are allowed only once `-l`/`--list` puts the command in
/// pattern-listing mode.
fn git_list_display(
    args: &[&str],
    bool_longs: &[&str],
    opt_inline_longs: &[&str],
    mut short_ok: impl FnMut(
        &str,
        &mut bool,
        &mut std::iter::Peekable<std::iter::Copied<std::slice::Iter<'_, &str>>>,
    ) -> bool,
) -> bool {
    let mut list = false;
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if let Some(short) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            if !short_ok(short, &mut list, &mut iter) {
                return false;
            }
            continue;
        }
        if arg.starts_with("--") {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--list" if inline.is_none() => list = true,
                _ if inline.is_none() && bool_longs.contains(&flag) => {}
                _ if opt_inline_longs.contains(&flag) => {
                    if inline.is_some_and(str::is_empty) {
                        return false;
                    }
                }
                "--merged" | "--no-merged" => {
                    if inline.is_some_and(str::is_empty) {
                        return false;
                    }
                    if inline.is_none() && iter.peek().is_some_and(|next| !next.starts_with('-')) {
                        iter.next();
                    }
                }
                "--contains" | "--no-contains" | "--points-at" => {
                    if !valid_opt_value(inline, &mut iter) {
                        return false;
                    }
                }
                "--sort" => {
                    if inline
                        .or_else(|| iter.next())
                        .is_none_or(|v| v.is_empty() || v.starts_with("--"))
                    {
                        return false;
                    }
                }
                _ => return false,
            }
            continue;
        }
        if !list {
            return false;
        }
    }
    true
}

/// Whether `git tag` arguments only list tags in display format. Creating,
/// annotating, signing, verifying, deleting and machine-formatted output
/// (`--format`) return `false`.
fn git_tag_display(args: &[&str]) -> bool {
    git_list_display(
        args,
        &["--ignore-case", "--no-color", "--no-column"],
        &["--color", "--column"],
        |short, list, iter| {
            let mut chars = short.chars();
            while let Some(c) = chars.next() {
                match c {
                    'l' => *list = true,
                    'i' => {}
                    'n' => {
                        let rest = chars.as_str();
                        if !rest.is_empty() {
                            if !is_digits(rest) {
                                return false;
                            }
                        } else if iter.peek().is_some_and(|next| is_digits(next)) {
                            iter.next();
                        }
                        break;
                    }
                    _ => return false,
                }
            }
            true
        },
    )
}

const GIT_MACHINE_FLAGS: &[&str] = &[
    "--output",
    "--ext-diff",
    "--textconv",
    "--porcelain",
    "-z",
    "--null",
    "--raw",
];

/// Whether `git stash list` arguments keep display output without external diff
/// helpers, file outputs or machine-oriented flags.
fn git_stash_list_display(args: &[&str]) -> bool {
    !args.iter().any(|arg| {
        let flag = flag_name(arg);
        GIT_MACHINE_FLAGS.contains(&flag)
            || matches!(flag, "--name-only" | "--name-status" | "--numstat")
    })
}

/// Whether `git blame` arguments keep human-readable display output without
/// porcelain, incremental, raw, or file-reading options.
fn git_blame_display(args: &[&str]) -> bool {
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
            let flag = flag_name(arg);
            if GIT_MACHINE_FLAGS.contains(&flag)
                || matches!(
                    flag,
                    "--line-porcelain" | "--incremental" | "--contents" | "--help"
                )
            {
                return false;
            }
            continue;
        }
        if let Some(short) = arg.strip_prefix('-').filter(|s| !s.is_empty())
            && short.chars().any(|c| matches!(c, 'p' | 'z' | 'h'))
        {
            return false;
        }
    }
    true
}

/// Whether `git reflog` arguments only list reflog entries in display format.
/// Mutating subcommands (`expire`, `delete`) and `exists` return `false`.
fn git_reflog_display(args: &[&str]) -> bool {
    let mut subcommand_checked = false;
    for arg in args.iter().copied().take_while(|a| *a != "--") {
        let flag = flag_name(arg);
        if GIT_MACHINE_FLAGS.contains(&flag) || matches!(flag, "--format" | "--pretty") {
            return false;
        }
        if !subcommand_checked && !arg.starts_with('-') {
            subcommand_checked = true;
            if matches!(arg, "expire" | "delete" | "exists") {
                return false;
            }
        }
    }
    true
}

/// Whether `git worktree list` arguments only list worktrees in human-readable
/// display format. Machine formats (`--porcelain`, `-z`), help, and unexpected
/// options or positional arguments return `false`.
fn git_worktree_list_display(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        match arg {
            "-v" | "--verbose" | "--no-verbose" | "--no-porcelain" | "--no-expire" => {}
            _ => {
                let (flag, inline) = split_flag(arg);
                if flag == "--expire" {
                    if !valid_opt_value(inline, &mut iter) {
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

/// Whether `git submodule status` arguments only display submodule status in
/// human-readable format. Quiet, machine, help, and unknown options return `false`.
fn git_submodule_status_display(args: &[&str]) -> bool {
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

/// Whether `git branch` arguments only list or inspect branches in display format.
/// Creating, deleting, renaming, copying, tracking, editing descriptions and
/// machine-formatted output (`--format`) return `false`.
fn git_branch_display(args: &[&str]) -> bool {
    git_list_display(
        args,
        &[
            "--all",
            "--remotes",
            "--verbose",
            "--ignore-case",
            "--show-current",
            "--no-abbrev",
            "--no-color",
            "--no-column",
        ],
        &["--color", "--column", "--abbrev"],
        |short, _, _| short.chars().all(|c| matches!(c, 'a' | 'r' | 'v' | 'i')),
    )
}

/// Option specification for a strictly read-only formatter check/diff mode.
struct FormatSpec {
    trigger: &'static [&'static str],
    bools: &'static [&'static str],
    valued: &'static [&'static str],
    allow_positional: bool,
    positional_triggers: bool,
    shfmt_extras: bool,
}

impl FormatSpec {
    const fn check(
        trigger: &'static [&'static str],
        bools: &'static [&'static str],
        valued: &'static [&'static str],
    ) -> Self {
        Self {
            trigger,
            bools,
            valued,
            allow_positional: true,
            positional_triggers: false,
            shfmt_extras: false,
        }
    }

    const fn flags_only(
        trigger: &'static [&'static str],
        bools: &'static [&'static str],
        valued: &'static [&'static str],
    ) -> Self {
        Self {
            allow_positional: false,
            ..Self::check(trigger, bools, valued)
        }
    }
}

fn scan_format_args(args: &[&str], spec: &FormatSpec, triggered: &mut bool) -> bool {
    let mut positional_only = false;
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if spec.allow_positional {
            if positional_only {
                *triggered |= spec.positional_triggers;
                continue;
            }
            if arg == "--" {
                positional_only = true;
                continue;
            }
            if !arg.starts_with('-') {
                *triggered |= spec.positional_triggers;
                continue;
            }
        }
        let (flag, inline) = split_flag(arg);
        if inline.is_none() && spec.trigger.contains(&flag) {
            *triggered = true;
        } else if inline.is_none() && spec.bools.contains(&flag) {
        } else if spec.valued.contains(&flag) {
            if !valid_opt_value(inline, &mut iter) {
                return false;
            }
        } else if spec.shfmt_extras && inline.is_none() {
            if arg.strip_prefix("-i").is_some_and(is_digits) {
                continue;
            }
            if let Some(cluster) = arg
                .strip_prefix('-')
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
                && cluster
                    .chars()
                    .all(|c| matches!(c, 'd' | 'l' | 's' | 'p' | 'f'))
            {
                *triggered |= cluster.contains(['d', 'l']);
                continue;
            }
            return false;
        } else {
            return false;
        }
    }
    true
}

/// Whether `words` runs a formatter in a strictly read-only check/diff mode with
/// local paths and display/selection options only (no writes, plugins or config
/// overrides). Bare formatter invocations stay unapproved.
fn format_check_only(words: &[&str]) -> bool {
    const BIOME: FormatSpec = FormatSpec {
        positional_triggers: true,
        ..FormatSpec::check(
            &["--changed", "--staged"],
            &[
                "--verbose",
                "--no-errors-on-unmatched",
                "--error-on-warnings",
                "--skip-parse-errors",
                "--vcs-enabled",
                "--vcs-use-ignore-file",
                "--files-ignore-unknown",
            ],
            &[
                "--colors",
                "--indent-style",
                "--indent-width",
                "--line-ending",
                "--line-width",
                "--quote-style",
                "--jsx-quote-style",
                "--semicolons",
                "--trailing-commas",
                "--max-diagnostics",
                "--since",
            ],
        )
    };
    const GOFMT: FormatSpec = FormatSpec::check(&["-l", "-d"], &["-s", "-e"], &[]);
    const SHFMT: FormatSpec = FormatSpec {
        shfmt_extras: true,
        ..FormatSpec::check(
            &["-d", "--diff", "-l", "--list"],
            &[
                "-s",
                "--simplify",
                "-p",
                "--posix",
                "-f",
                "--find",
                "-bn",
                "--binary-next-line",
                "-ci",
                "--case-indent",
                "-sr",
                "--space-redirects",
                "-kp",
                "--keep-padding",
                "-fn",
                "--func-next-line",
                "-mn",
                "--minify",
                "--apply-ignore",
            ],
            &["-i", "--indent", "-ln", "--language-dialect"],
        )
    };
    const BLACK: FormatSpec = FormatSpec::check(
        &["--check", "--diff"],
        &[
            "-q",
            "--quiet",
            "-v",
            "--verbose",
            "--color",
            "--no-color",
            "--fast",
            "--safe",
            "--preview",
            "--unstable",
            "-S",
            "--skip-string-normalization",
            "-C",
            "--skip-magic-trailing-comma",
            "-x",
            "--skip-source-first-line",
            "--pyi",
            "--ipynb",
        ],
        &[
            "-l",
            "--line-length",
            "-t",
            "--target-version",
            "--include",
            "--exclude",
            "--extend-exclude",
            "--force-exclude",
            "--required-version",
        ],
    );
    const RUSTFMT_BOOLS: &[&str] = &[
        "-l",
        "--files-with-diff",
        "-v",
        "--verbose",
        "-q",
        "--quiet",
        "--skip-children",
    ];
    const RUSTFMT: FormatSpec = FormatSpec::check(
        &["--check"],
        RUSTFMT_BOOLS,
        &["--edition", "--color", "--style-edition"],
    );
    const RUFF_FMT: FormatSpec = FormatSpec::check(
        &["--check", "--diff"],
        &[
            "-q",
            "--quiet",
            "-v",
            "--verbose",
            "-s",
            "--silent",
            "--no-cache",
            "--respect-gitignore",
            "--no-respect-gitignore",
            "--force-exclude",
            "--no-force-exclude",
            "--isolated",
            "--preview",
            "--no-preview",
        ],
        &[
            "--color",
            "--line-length",
            "--target-version",
            "--exclude",
            "--extend-exclude",
            "--range",
        ],
    );
    const PRETTIER: FormatSpec = FormatSpec::check(
        &["--check", "-c", "--list-different", "-l"],
        &[
            "--no-color",
            "--no-error-on-unmatched-pattern",
            "--ignore-unknown",
            "-u",
            "--cache",
            "--no-config",
            "--no-editorconfig",
            "--with-node-modules",
        ],
        &["--log-level"],
    );
    const DENO_FMT: FormatSpec = FormatSpec::check(
        &["--check"],
        &[
            "-q",
            "--quiet",
            "--use-tabs",
            "--single-quote",
            "--no-semicolons",
            "--no-config",
        ],
        &["--ignore", "--line-width", "--indent-width", "--prose-wrap"],
    );
    const CARGO_BEFORE: FormatSpec = FormatSpec::flags_only(
        &["--check"],
        &[
            "--all",
            "-v",
            "--verbose",
            "-q",
            "--quiet",
            "--offline",
            "--frozen",
            "--locked",
        ],
        &["-p", "--package", "--manifest-path", "--color"],
    );
    const CARGO_AFTER: FormatSpec =
        FormatSpec::flags_only(&["--check"], RUSTFMT_BOOLS, &["--edition", "--color"]);

    if let ["cargo", rest @ ..] = words {
        let ["fmt", args @ ..] = cargo_args(rest) else {
            return false;
        };
        if !args.iter().all(|arg| local_argument(arg)) {
            return false;
        }
        let (before, after) = match args.iter().position(|arg| *arg == "--") {
            Some(at) => (&args[..at], &args[at + 1..]),
            None => (args, &[][..]),
        };
        let mut check = false;
        return scan_format_args(before, &CARGO_BEFORE, &mut check)
            && scan_format_args(after, &CARGO_AFTER, &mut check)
            && check;
    }
    let (args, spec) = match words {
        ["biome", "format", args @ ..] => (args, &BIOME),
        ["gofmt", args @ ..] => (args, &GOFMT),
        ["shfmt", args @ ..] => (args, &SHFMT),
        ["black", args @ ..] => (args, &BLACK),
        ["rustfmt", args @ ..] => (args, &RUSTFMT),
        ["ruff", "format", args @ ..] => (args, &RUFF_FMT),
        ["prettier", args @ ..] => (args, &PRETTIER),
        ["deno", "fmt", args @ ..] => (args, &DENO_FMT),
        _ => return false,
    };
    if !args.iter().all(|arg| local_argument(arg)) {
        return false;
    }
    let mut triggered = false;
    scan_format_args(args, spec, &mut triggered) && triggered
}

/// Whether a routed command may also run without the client asking, for a client
/// that approves every rewritten command, such as Codex. A package runner that may
/// download the tool, run repo-defined scripts/hooks or switch toolchains, such as
/// `npx`, `uv run`, `poetry run`, `pipenv run` or `asdf exec`, fails at any
/// position, while `bundle exec` and `pnpm`/`yarn`/`bun exec` leave the decision to
/// the tool. Build tools are limited to conventional
/// build and test targets and a few display options. No argument may name a path
/// outside the working tree, so options such as `make -C /elsewhere` or
/// `pytest --basetemp=/tmp/x` fail, and `-f`, `-I` and `--config` fail for the tools
/// that load code from them. Options that run another program or code given on
/// the command line, or load a plugin or module they name, also fail, such as
/// `go vet -vettool`, `pylint --init-hook` or `node --test --import`.
pub fn approvable(words: &[&str]) -> bool {
    let Some(effective) = crate::wrappers::hook_effective_ref(words) else {
        return false;
    };
    // A program named by a path, such as `./tools/rg` or `/usr/bin/env`, may be any
    // program, such as a script the agent just wrote, so only one found on `PATH`
    // runs without asking, behind wrappers and package runners alike. The build
    // wrappers `./gradlew` and `./mvnw` are the exception: their targets are
    // checked below like those of `gradle` and `mvn`.
    let named_by_path =
        |word: &str| word.contains(['/', '\\']) && !matches!(word, "./gradlew" | "./mvnw");
    if effective.env_clears
        || effective.runner_unapprovable
        || effective.named_by_path
        || effective
            .words
            .first()
            .is_some_and(|word| named_by_path(word))
    {
        return false;
    }
    let (tool, fetches) = runners(effective.words);
    if fetches {
        return false;
    }
    let Some((&program, args)) = tool.split_first() else {
        return false;
    };
    if named_by_path(program) {
        return false;
    }
    if !effective.env_assignments.is_empty() {
        let is_make = matches!(program_name(program), "make" | "gmake");
        if is_make
            || !effective
                .env_assignments
                .iter()
                .all(|(name, value)| crate::shell_form::display_assignment(name, value))
        {
            return false;
        }
    }
    // Searches and listings take only the options their spec lists, which only
    // read, so `rg --pre`, `--hostname-bin` and `-z`, which run other programs,
    // fail like any option the spec does not know.
    if let Some(read_only) = crate::search_cli::read_only(tool) {
        return read_only;
    }
    // Only strictly local workspace JSON reads (`cargo metadata` and local
    // `npm ls --json` without `--global`) may auto-approve. Remote-cluster,
    // remote-API, and container JSON reads (`kubectl`, `oc`, `gh`, `docker`)
    // always ask.
    if json_output(tool) {
        return match (program, args) {
            ("cargo", _) => args.iter().all(|arg| local_argument(arg)),
            ("npm", _) => {
                args.iter().all(|arg| local_argument(arg))
                    && !runs_code(program, args)
                    && !args
                        .iter()
                        .any(|arg| matches!(flag_name(arg), "-g" | "--global"))
            }
            _ => false,
        };
    }
    // `git diff --no-index` reads any two files on disk, and like every other
    // argument, a Git path or revision path stays inside the working tree.
    if program == "git" {
        return args
            .iter()
            .all(|arg| *arg != "--no-index" && local_argument(arg))
            && git_display_match(git_display_subcommand(args));
    }
    // A command routed for its preview alone installs, builds or reaches a
    // service, so it runs only when the client asks — except read-only
    // format-check modes (`cargo fmt --check`, `ruff format --check`/`--diff`,
    // `prettier --check`/`--list-different` and `deno fmt --check`).
    if crate::known::listed(tool) {
        return format_check_only(tool);
    }
    if !args.iter().all(|arg| local_argument(arg))
        || runs_code(program, args)
        || rewrites_sources(program, args)
    {
        return false;
    }
    const TARGETS: &[&str] = &["all", "build", "test", "check", "clean"];
    let target = |name: &str| TARGETS.contains(&name);
    match program {
        "make" | "gmake" => build_args(
            args,
            &[
                "-k",
                "--keep-going",
                "-s",
                "--silent",
                "--quiet",
                "--no-print-directory",
                "-n",
                "--dry-run",
                "--just-print",
            ],
            &["-j", "--jobs", "-l", "--load-average"],
            &[],
            target,
        ),
        "ninja" => build_args(
            args,
            &["-v", "--verbose", "-n"],
            &["-j", "-k", "-l"],
            &[],
            target,
        ),
        "cmake" => match args {
            ["--build", directory, rest @ ..] if !directory.starts_with('-') => {
                build_args(
                    rest,
                    &["-v", "--verbose", "--clean-first"],
                    &["-j", "--parallel"],
                    &["--config", "--target", "-t"],
                    |_| false,
                ) && rest
                    .iter()
                    .enumerate()
                    .all(|(i, arg)| match arg.split_once('=') {
                        Some(("--target", name)) => target(name),
                        _ if matches!(*arg, "--target" | "-t") => {
                            rest.get(i + 1).is_some_and(|name| target(name))
                        }
                        _ => true,
                    })
            }
            _ => false,
        },
        "gradle" | "gradlew" | "./gradlew" => build_args(
            args,
            &[
                "-q",
                "--quiet",
                "-i",
                "--info",
                "-s",
                "--stacktrace",
                "-S",
                "--full-stacktrace",
                "--offline",
                "--continue",
                "--parallel",
                "--no-parallel",
                "--daemon",
                "--no-daemon",
                "--build-cache",
                "--no-build-cache",
                "--rerun-tasks",
                "-m",
                "--dry-run",
            ],
            &[],
            &[
                "--console",
                "--warning-mode",
                "-x",
                "--exclude-task",
                "--tests",
                "--max-workers",
            ],
            // A task may be qualified by its project, such as `:app:test`.
            |task| {
                !task.starts_with('-')
                    && matches!(
                        task.rsplit(':').next(),
                        Some("build" | "test" | "check" | "assemble" | "clean")
                    )
            },
        ),
        "mvn" | "mvnw" | "./mvnw" => build_args(
            args,
            &[
                "-q",
                "--quiet",
                "-o",
                "--offline",
                "-B",
                "--batch-mode",
                "-e",
                "--errors",
                "-X",
                "--debug",
                "-ntp",
                "--no-transfer-progress",
                "-am",
                "--also-make",
                "-amd",
                "--also-make-dependents",
                "-ff",
                "--fail-fast",
                "-fae",
                "--fail-at-end",
                "-N",
                "--non-recursive",
            ],
            &[],
            &[
                "-T",
                "--threads",
                "-pl",
                "--projects",
                "-rf",
                "--resume-from",
            ],
            |phase| {
                let property = phase
                    .strip_prefix("-D")
                    .map(|property| property.split_once('=').map_or(property, |(key, _)| key));
                matches!(
                    phase,
                    "clean"
                        | "validate"
                        | "compile"
                        | "test-compile"
                        | "test"
                        | "package"
                        | "verify"
                ) || matches!(
                    property,
                    Some("test" | "it.test" | "skipTests" | "skipITs" | "maven.test.skip")
                )
            },
        ),
        "cargo" => {
            if args
                .first()
                .is_some_and(|arg| arg.starts_with('+') && !is_cargo_toolchain(arg))
            {
                return false;
            }
            let cargo_rest = cargo_args(args);
            !cargo_rest.iter().any(|arg| {
                let flag = flag_name(arg);
                arg.starts_with("-Z")
                    || flag == "--config"
                    || (cargo_rest.first() == Some(&"doc") && *arg == "--open")
                    || (cargo_rest.first() == Some(&"nextest")
                        && matches!(
                            flag,
                            "--config-file"
                                | "--user-config-file"
                                | "--tool-config-file"
                                | "--archive-file"
                                | "--cargo-metadata"
                                | "--workspace-remap"
                                | "--target-dir-remap"
                                | "--remap-path-prefix"
                                | "--target-runner"
                        ))
            }) && (cargo_rest.first() != Some(&"nextest") || cargo_rest.get(1) == Some(&"run"))
                && cargo_rest.first() != Some(&"deny")
                && clippy_lint_levels(cargo_rest)
        }
        "tflint" => {
            tflint_display(args)
                && !args.iter().any(|arg| {
                    matches!(
                        flag_name(arg),
                        "--init" | "--fix" | "--config" | "-c" | "--enable-plugin"
                    )
                })
        }
        "bandit" => bandit_display(args),
        "semgrep" => semgrep_display(args) && args.first() != Some(&"ci"),
        "helm" => matches!(
            args,
            ["lint", rest @ ..]
                if helm_lint_display(rest)
                    && !rest.iter().any(|arg| {
                        matches!(
                            flag_name(arg),
                            "--kubeconfig"
                                | "--kube-token"
                                | "--kube-ca-file"
                                | "--registry-config"
                                | "--repository-config"
                        )
                    })
        ),
        // `-vettool` and `-toolexec` run the program they name, `-gccgoflags` and
        // an `-extld` or `-extldflags` in `-ldflags` choose the compiler's or
        // linker's helper programs, and `-o`, `-c`, profiling, trace and outputdir
        // flags write artifacts to disk.
        "go" => !args.iter().enumerate().any(|(index, arg)| {
            if !arg.starts_with('-') {
                return false;
            }
            let (flag, value) = split_flag(arg);
            let name = flag.trim_start_matches('-');
            let name = name.strip_prefix("test.").unwrap_or(name);
            match name {
                "exec" | "toolexec" | "overlay" | "vettool" | "gccgoflags" | "o" | "c"
                | "cpuprofile" | "memprofile" | "blockprofile" | "mutexprofile"
                | "coverprofile" | "trace" | "outputdir" => true,
                "ldflags" => value
                    .or_else(|| args.get(index + 1).copied())
                    .is_some_and(|value| value.contains("extld")),
                _ => false,
            }
        }),
        // MSBuild targets and properties, such as `-t:Publish` with a publish
        // profile, and package sources can deploy or fetch from elsewhere.
        "dotnet" => args.split_first().is_some_and(|(_, rest)| {
            build_args(
                rest,
                &["--no-restore", "--no-build", "--nologo", "--no-incremental"],
                &[],
                &[
                    "-c",
                    "--configuration",
                    "-f",
                    "--framework",
                    "-v",
                    "--verbosity",
                    "--filter",
                ],
                |project| !project.starts_with('-'),
            )
        }),
        // Standalone `cargo-deny check` fetches advisory databases and git sources
        // into the user's cache, so it runs only when the client asks.
        "cargo-deny" => false,
        // `--install-types` installs packages without asking.
        "mypy" | "dmypy" => !args.iter().any(|arg| flag_name(arg) == "--install-types"),
        // Biome check/lint/ci and oxlint auto-approve only in read-only mode.
        "biome" => !args.iter().any(|arg| {
            matches!(
                flag_name(arg),
                "--write" | "--unsafe" | "--fix" | "--apply" | "--apply-unsafe" | "--config-path"
            )
        }),
        "oxlint" => {
            oxlint_display(args)
                && !args.iter().any(|arg| {
                    let flag = flag_name(arg);
                    flag.starts_with("--fix") || matches!(flag, "--init" | "--lsp")
                })
        }
        // Only standard `test` / `run test` scripts auto-approve; custom
        // `test:*` / `test-*` package scripts always run only when asked.
        "pnpm" | "npm" | "yarn" => matches!(
            js_workspace_args(program, args),
            Some(["test", ..] | ["run", "test", ..])
        ),
        "bun" => matches!(args, ["test", ..] | ["run", "test", ..]),
        "docker" | "podman" => match args {
            ["ps", ..] | ["container", "ls" | "list" | "ps" | "logs", ..] | ["logs", ..] => true,
            ["compose", rest @ ..] => {
                matches!(compose_subcommand(rest), Some(["ps" | "logs", ..]))
            }
            _ => false,
        },
        "kubectl" | "oc" => false,
        "python" | "python3" => matches!(args, ["-m", "pytest", ..]),
        "eslint" | "flake8" | "ruff" => !args.iter().take_while(|arg| **arg != "--").any(|arg| {
            let flag = flag_name(arg);
            matches!(flag, "-o" | "--output" | "--output-file")
                || (arg.starts_with("-o") && !arg.starts_with("--"))
        }),
        "tsc" | "vue-tsc" => tsc_read_only(args),
        "swift" => matches!(args, ["build" | "test", ..]),
        "pytest" | "py.test" => true,
        "ty" => matches!(args, ["check", ..]),
        "golangci-lint" => matches!(args, ["run", ..]),
        "pylint" | "pyright" | "basedpyright" | "shellcheck" | "rubocop" | "staticcheck"
        | "swiftlint" | "hadolint" | "jest" => true,
        "vitest" => {
            matches!(args, ["run", ..])
                || (!matches!(
                    args.first().copied(),
                    Some("watch" | "dev" | "bench" | "init" | "list")
                ) && args
                    .iter()
                    .take_while(|a| **a != "--")
                    .any(|a| *a == "--run"))
        }
        "node" => matches!(args, ["--test", ..]),
        _ => false,
    }
}

/// Whether `tsc` / `vue-tsc` runs strictly in typecheck-only `--noEmit` mode
/// without emitting files, declarations, build info, or traces.
fn tsc_read_only(args: &[&str]) -> bool {
    let mut has_no_emit = false;
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        let (flag, inline) = split_flag(arg);
        if flag.eq_ignore_ascii_case("--noemit") {
            if let Some(val) = inline {
                if !val.eq_ignore_ascii_case("true") {
                    return false;
                }
            } else if let Some(&next) = iter.peek() {
                if next.eq_ignore_ascii_case("false") {
                    return false;
                }
                if next.eq_ignore_ascii_case("true") {
                    iter.next();
                }
            }
            has_no_emit = true;
            continue;
        }
        if matches!(flag, "-b" | "-d" | "-i" | "-w")
            || flag.eq_ignore_ascii_case("--build")
            || flag.eq_ignore_ascii_case("--init")
            || flag.eq_ignore_ascii_case("--watch")
            || flag.eq_ignore_ascii_case("--outfile")
            || flag.eq_ignore_ascii_case("--outdir")
            || flag.eq_ignore_ascii_case("--tsbuildinfofile")
            || flag.eq_ignore_ascii_case("--declaration")
            || flag.eq_ignore_ascii_case("--declarationdir")
            || flag.eq_ignore_ascii_case("--declarationmap")
            || flag.eq_ignore_ascii_case("--emitdeclarationonly")
            || flag.eq_ignore_ascii_case("--incremental")
            || flag.eq_ignore_ascii_case("--generatetrace")
        {
            return false;
        }
    }
    has_no_emit
}

/// Whether a tool's arguments run another program or code given on the command
/// line, or load a plugin or module they name, as these options document:
///
/// - pytest `-p NAME` other than `-p no:NAME`, `--pdbcls` and an `addopts`
///   override that could add them;
/// - pylint `--init-hook` and `--load-plugins`, mypy `--python-executable`,
///   pyright `--pythonpath` and RuboCop `-r`/`--require` and `--plugin`;
/// - npm, pnpm, Yarn and Bun `--script-shell`, `--node-options`, `--userconfig`
///   and `--globalconfig`, which choose the shell or Node options scripts run with;
/// - `node --test` with `-e`/`--eval`, `-p`/`--print`, `-r`/`--require`,
///   `--import` or `--loader`, which also take inline `data:` modules, or with
///   `--env-file`, `--experimental-config-file` or `--run`, which can set them
///   or run a script;
/// - Swift `-X…` options passed to the compilers and linker, `--toolchain`,
///   `--toolset`, `--destination` and `--swift-sdks-path`, which choose them,
///   and `--disable-sandbox`, which runs package plugins unsandboxed;
/// - ESLint `--init` and `--inspect-config`, which run npm or npx, and
///   `--plugin`, `--rulesdir`, `--parser` and `--resolve-plugins-relative-to`;
/// - the module and setup options of the JavaScript test runners that `jest`,
///   `vitest`, `bun test` and a package manager's `test` script may start (see
///   `JS_LOADERS`), and an inline JSON `--config`, which can name them.
fn runs_code(program: &str, args: &[&str]) -> bool {
    let program = program_name(program);
    let named = |names: &[&str]| {
        args.iter()
            .take_while(|arg| **arg != "--")
            .any(|arg| names.iter().any(|name| names_option(arg, name)))
    };
    if matches!(program, "jest" | "vitest" | "npm" | "pnpm" | "yarn" | "bun")
        && js_runner_loads_code(args)
    {
        return true;
    }
    match program {
        "pytest" | "py.test" => return pytest_loads_code(args),
        "python" | "python3" => {
            return matches!(args, ["-m", "pytest", ..]) && pytest_loads_code(&args[2..]);
        }
        "swift" if args.iter().any(|arg| arg.starts_with("-X")) => return true,
        _ => {}
    }
    let blocked: &[&str] = match program {
        "eslint" => &[
            "--init",
            "--inspect-config",
            "--plugin",
            "--rulesdir",
            "--parser",
            "--resolve-plugins-relative-to",
        ],
        "pylint" => &["--init-hook", "--load-plugins"],
        "mypy" | "dmypy" => &["--python-executable"],
        "pyright" | "basedpyright" => &["--pythonpath"],
        "ty" => &["--python", "--venv"],
        "rubocop" => &["-r", "--require", "--plugin"],
        "npm" | "pnpm" | "yarn" | "bun" => &[
            "--script-shell",
            "--node-options",
            "--userconfig",
            "--globalconfig",
        ],
        "node" => &[
            "-e",
            "--eval",
            "-p",
            "--print",
            "-r",
            "--require",
            "--import",
            "--loader",
            "--experimental-loader",
            "--env-file",
            "--env-file-if-exists",
            "--experimental-config-file",
            "--run",
        ],
        "swift" => &[
            "--toolchain",
            "--toolset",
            "--destination",
            "--swift-sdks-path",
            "--disable-sandbox",
        ],
        _ => return false,
    };
    named(blocked)
}

/// Whether a linter's options rewrite the sources it checks, as `biome --write`
/// and `oxlint --fix` do: `eslint --fix`, `ruff check --fix`, `--fix-only` and
/// `--add-noqa`, RuboCop's autocorrect options and `--auto-gen-config`,
/// `cargo clippy --fix`, `golangci-lint run --fix` and `swiftlint --fix`.
fn rewrites_sources(program: &str, args: &[&str]) -> bool {
    let options = || args.iter().take_while(|arg| **arg != "--");
    let flagged = |names: &[&str]| options().any(|arg| names.contains(&flag_name(arg)));
    match program_name(program) {
        "eslint" | "golangci-lint" | "swiftlint" => flagged(&["--fix", "--autocorrect"]),
        "tflint" => flagged(&["--fix"]),
        "semgrep" => {
            flagged(&["--autofix"])
                || options().any(|arg| {
                    arg.strip_prefix('-')
                        .filter(|s| !s.is_empty() && !s.starts_with('-'))
                        .is_some_and(|cluster| {
                            for ch in cluster.chars() {
                                if ch == 'a' {
                                    return true;
                                }
                                if matches!(ch, 'c' | 'f' | 'e' | 'l' | 'j' | 'm' | 'o') {
                                    return false;
                                }
                            }
                            false
                        })
                })
        }
        "ruff" => flagged(&["--fix", "--fix-only", "--add-noqa"]),
        "cargo" => cargo_args(args).first() == Some(&"clippy") && flagged(&["--fix"]),
        "rubocop" => options().any(|arg| {
            [
                "-a",
                "-A",
                "-x",
                "--autocorrect",
                "--autocorrect-all",
                "--auto-correct",
                "--auto-correct-all",
                "--safe-auto-correct",
                "--fix-layout",
                "--auto-gen-config",
                "--regenerate-todo",
            ]
            .iter()
            .any(|name| names_option(arg, name))
        }),
        _ => false,
    }
}

/// Options of Jest, Vitest and Bun's test runner that load a module they name or
/// start a browser or server, in lowercase without `-` or `_`, so Jest's
/// `--setupFiles` and `--setup-files` both match. A test environment such as
/// `--env=jsdom` stays allowed: tests routinely need one, and it names a
/// package the project installed.
const JS_LOADERS: &[&str] = &[
    "testrunner",
    "runner",
    "globalsetup",
    "globalteardown",
    "setupfiles",
    "setupfilesafterenv",
    "transform",
    "resolver",
    "testsequencer",
    "snapshotresolver",
    "testresultsprocessor",
    "preset",
    "watchplugins",
    "preload",
    "browser",
    "api",
    "open",
];

/// Whether `key` (ASCII) matches lowercase `target` after stripping `-`/`_` and
/// ASCII-lowercasing, without allocating.
#[inline]
fn ascii_key_matches(key: &str, target: &str) -> bool {
    let mut kb = key
        .bytes()
        .filter(|&b| !matches!(b, b'-' | b'_'))
        .map(|b| b.to_ascii_lowercase());
    let mut tb = target.bytes();
    loop {
        match (kb.next(), tb.next()) {
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Whether JavaScript test runner arguments, including those a package manager
/// passes to its `test` script after `--`, load code as `JS_LOADERS` lists, or
/// give `--config` as inline JSON, which can name such modules.
fn js_runner_loads_code(args: &[&str]) -> bool {
    args.iter().any(|arg| {
        let Some(option) = arg.strip_prefix("--") else {
            return false;
        };
        let (key, value) = option
            .split_once('=')
            .map_or((option, None), |(key, value)| (key, Some(value)));
        // Vitest reads dotted names such as `--browser.enabled`.
        let key = key.split('.').next().unwrap_or(key);
        if key.is_ascii() {
            JS_LOADERS
                .iter()
                .any(|&loader| ascii_key_matches(key, loader))
                || ascii_key_matches(key, "config")
                    && value.is_some_and(|value| value.trim_start().starts_with('{'))
        } else {
            let key: String = key
                .chars()
                .filter(|c| !matches!(c, '-' | '_'))
                .flat_map(char::to_lowercase)
                .collect();
            JS_LOADERS.contains(&key.as_str())
                || key == "config" && value.is_some_and(|value| value.trim_start().starts_with('{'))
        }
    }) || args
        .windows(2)
        .any(|pair| matches!(pair[0], "--config" | "-c") && pair[1].trim_start().starts_with('{'))
}

/// Whether `arg` gives the option `name`. A long option matches with or without
/// `=VALUE`, with `_` for `-`, and by any abbreviation, which npm, argparse and
/// other parsers accept. A one-letter option matches in any cluster of short
/// options, alone or with its value attached, as in `-r./x`.
fn names_option(arg: &str, name: &str) -> bool {
    if let Some(long) = name.strip_prefix("--") {
        let Some(key) = arg.strip_prefix("--") else {
            return false;
        };
        let key = key.split_once('=').map_or(key, |(key, _)| key);
        !key.is_empty()
            && key.len() <= long.len()
            && key
                .bytes()
                .zip(long.bytes())
                .all(|(a, b)| a == b || (a == b'_' && b == b'-'))
    } else {
        let letter = name.trim_start_matches('-');
        arg.strip_prefix('-')
            .is_some_and(|cluster| !cluster.starts_with('-') && cluster.contains(letter))
    }
}

/// Whether pytest arguments load a plugin by name with `-p`, other than `-p
/// no:NAME`, which turns one off, choose a debugger class, or override `addopts`,
/// which could add either.
fn pytest_loads_code(args: &[&str]) -> bool {
    // One-letter options that take a value, alone or attached.
    const VALUED: &str = "kmcopnrW";
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (key, inline) = long
                .split_once('=')
                .map_or((long, None), |(key, value)| (key, Some(value)));
            if !key.is_empty() && "pdbcls".starts_with(key) {
                return true;
            }
            if !key.is_empty() && "override-ini".starts_with(key) {
                let value = inline.or_else(|| args.next()).unwrap_or("");
                if value.trim_start().starts_with("addopts") {
                    return true;
                }
            }
            continue;
        }
        let Some(cluster) = arg.strip_prefix('-').filter(|cluster| !cluster.is_empty()) else {
            continue;
        };
        for (index, letter) in cluster.char_indices() {
            if !VALUED.contains(letter) {
                continue;
            }
            let rest = &cluster[index + letter.len_utf8()..];
            let value = if rest.is_empty() {
                args.next().unwrap_or("")
            } else {
                rest
            };
            match letter {
                'p' if !value.starts_with("no:") => return true,
                'o' if value.trim_start().starts_with("addopts") => return true,
                _ => {}
            }
            break;
        }
    }
    false
}

/// Whether the arguments `cargo clippy` passes to the compiler after `--`, if
/// any, only set lint levels, such as `-D warnings`. Others, such as `-C linker`
/// or `--extern`, choose programs or libraries the compiler runs.
fn clippy_lint_levels(args: &[&str]) -> bool {
    if args.first() != Some(&"clippy") {
        return true;
    }
    let Some(at) = args.iter().position(|arg| *arg == "--") else {
        return true;
    };
    const LEVELS: &[&str] = &[
        "-W",
        "-A",
        "-D",
        "-F",
        "--warn",
        "--allow",
        "--deny",
        "--forbid",
        "--force-warn",
        "--cap-lints",
    ];
    let mut rest = args[at + 1..].iter();
    while let Some(arg) = rest.next() {
        if LEVELS.contains(arg) {
            if rest.next().is_none_or(|lint| lint.starts_with('-')) {
                return false;
            }
        } else if !LEVELS.iter().any(|level| {
            arg.strip_prefix(level).is_some_and(|value| {
                let value = if level.starts_with("--") {
                    value.strip_prefix('=')
                } else {
                    Some(value)
                };
                value.is_some_and(|lint| !lint.is_empty() && !lint.starts_with('-'))
            })
        }) {
            return false;
        }
    }
    true
}

/// Whether build tool arguments are only the given flags, job counts, options with a
/// value and targets that `target` accepts. A count is taken only when it is a
/// number, so `make -j deploy` still checks `deploy`. A value that looks like an
/// option fails, so `-x --dry-run` cannot hide a flag.
fn build_args(
    mut args: &[&str],
    flags: &[&str],
    counts: &[&str],
    valued: &[&str],
    target: impl Fn(&str) -> bool,
) -> bool {
    while let Some((&arg, rest)) = args.split_first() {
        args = rest;
        let (key, inline) = split_flag(arg);
        if flags.contains(&arg) {
            continue;
        }
        if counts.contains(&key) {
            match inline {
                Some(value) if !is_digits(value) => return false,
                Some(_) => {}
                None if args.first().is_some_and(|value| is_digits(value)) => args = &args[1..],
                None => {}
            }
            continue;
        }
        if counts
            .iter()
            .any(|count| !count.starts_with("--") && arg.strip_prefix(count).is_some_and(is_digits))
        {
            continue;
        }
        if valued.contains(&key) {
            if inline.is_none() {
                match args.split_first() {
                    Some((value, rest)) if !value.starts_with('-') => args = rest,
                    _ => return false,
                }
            }
            continue;
        }
        if arg.starts_with('-') && !arg.starts_with("-D") || !target(arg) {
            return false;
        }
    }
    true
}

#[inline]
fn is_local_value(value: &str) -> bool {
    if value.starts_with('~') {
        return false;
    }
    if !value
        .as_bytes()
        .iter()
        .any(|&b| b == b'/' || b == b'\\' || b == b':')
        && value != ".."
    {
        return true;
    }
    let path = Path::new(value);
    !path.has_root()
        && !path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

/// Whether an argument, and every value inside it, stays inside the working tree:
/// not absolute, not under `~`, and with no `..` component. A value follows any `=`
/// or `:`, a leading `@` or a blank, so nested settings such as
/// `--override-ini=log_file=/abs`, `--cov-report=html:/abs` and `@/abs/args.rsp`
/// are checked too.
fn local_argument(arg: &str) -> bool {
    if !is_local_value(arg) {
        return false;
    }
    for (index, ch) in arg.char_indices() {
        if matches!(ch, '=' | ':' | '@' | ' ' | '\t')
            && !is_local_value(&arg[index + ch.len_utf8()..])
        {
            return false;
        }
    }
    // An attached short option value, such as `-o/tmp/out` or `-I/opt/include`.
    let mut chars = arg.chars();
    !(chars.next() == Some('-')
        && chars.next().is_some_and(|c| c != '-')
        && !is_local_value(chars.as_str()))
}

pub use justless_core::workspace::{
    CompiledOutcome, CompiledRule, DedupeMode, OutcomeRule, ReplaceRule, Rule,
};

#[derive(Clone)]
pub struct Selection {
    pub profile: Option<Profile>,
    pub omit: Option<Regex>,
    pub keep: Option<Regex>,
    pub replace: Vec<(Regex, String)>,
    pub max_line_bytes: Option<usize>,
    pub on_empty: Option<String>,
    pub dedupe: DedupeMode,
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub strip_empty: bool,
    pub on_success: Option<CompiledOutcome>,
    pub on_failure: Option<CompiledOutcome>,
    /// Whether `omit` holds a tool's built-in progress lines, not a rule from the
    /// settings. Such a preview replaces the ordinary one only when it shows
    /// every other line.
    pub built_in: bool,
    /// Whether a project or user `[[filters]]` rule matched this command.
    pub custom: bool,
    /// Whether `on_empty` came explicitly from an `on_failure` sub-table (so it
    /// is permitted to emit on a nonzero exit status).
    pub on_empty_on_failure: bool,
}

impl Selection {
    pub fn for_run(args: &[OsString], rules: &[Rule]) -> Result<Self> {
        let raw: Vec<_> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
        let slice = crate::wrappers::hook_effective_slice(&raw).unwrap_or(&raw);
        fn normalize_first<'a>(input: &[&'a str]) -> Option<Vec<&'a str>> {
            match input.first() {
                Some(&first)
                    if first == ".."
                        || first.as_bytes().iter().any(|&b| b == b'/' || b == b'\\') =>
                {
                    let mut v = input.to_vec();
                    v[0] = Path::new(first)
                        .file_name()
                        .and_then(|p| p.to_str())
                        .unwrap_or("");
                    Some(v)
                }
                _ => None,
            }
        }
        let normalized_vec = normalize_first(slice);
        let words: &[&str] = normalized_vec.as_deref().unwrap_or(slice);
        let unwrapped_raw = unwrap_tool(words);
        let unwrapped_vec = normalize_first(unwrapped_raw);
        let unwrapped: &[&str] = unwrapped_vec.as_deref().unwrap_or(unwrapped_raw);
        let matches_prefix = |haystack: &[&str], prefix: &[String]| {
            haystack.len() >= prefix.len()
                && haystack
                    .iter()
                    .zip(prefix)
                    .all(|(word, expected)| *word == expected.as_str())
        };
        let rule = rules
            .iter()
            .filter_map(|r| {
                if matches_prefix(words, &r.command) {
                    Some((r, r.command.len(), 1u8))
                } else if unwrapped != words && matches_prefix(unwrapped, &r.command) {
                    Some((r, r.command.len(), 0u8))
                } else {
                    None
                }
            })
            .max_by_key(|&(_, len, direct)| (len, direct))
            .map(|(r, _, _)| r);
        // A rule from the settings replaces the tool's built-in progress lines.
        let (compiled, built_in, custom) = match rule {
            Some(rule) => (rule.compile()?, false, true),
            None => {
                let omit = crate::known::progress(words)
                    .map(Regex::new)
                    .transpose()
                    .context("invalid built-in progress rule")?;
                let built_in = omit.is_some();
                (
                    CompiledRule {
                        omit,
                        keep: None,
                        replace: Vec::new(),
                        max_line_bytes: None,
                        on_empty: None,
                        dedupe: DedupeMode::Off,
                        head: None,
                        tail: None,
                        strip_empty: false,
                        on_success: None,
                        on_failure: None,
                    },
                    built_in,
                    false,
                )
            }
        };
        Ok(Self {
            profile: profile(words),
            omit: compiled.omit,
            keep: compiled.keep,
            replace: compiled.replace,
            max_line_bytes: compiled.max_line_bytes,
            on_empty: compiled.on_empty,
            dedupe: compiled.dedupe,
            head: compiled.head,
            tail: compiled.tail,
            strip_empty: compiled.strip_empty,
            on_success: compiled.on_success,
            on_failure: compiled.on_failure,
            built_in,
            custom,
            on_empty_on_failure: false,
        })
    }

    /// Resolve exit-code-specific overrides (`on_success` when `status == 0`,
    /// `on_failure` when `status != 0`). On nonzero exit, a base-level
    /// `on_empty` is suppressed unless explicitly configured under `on_failure`.
    pub fn for_status(&self, status: i32) -> Cow<'_, Self> {
        if !self.custom {
            return Cow::Borrowed(self);
        }
        let outcome = if status == 0 {
            self.on_success.as_ref()
        } else {
            self.on_failure.as_ref()
        };
        let (on_empty, on_empty_on_failure) = if status == 0 {
            (
                outcome
                    .and_then(|o| o.on_empty.clone())
                    .or_else(|| self.on_empty.clone()),
                false,
            )
        } else {
            let explicit = outcome.and_then(|o| o.on_empty.clone());
            let flag = explicit.is_some();
            (explicit, flag)
        };
        let resolved = match outcome {
            Some(sub) => Self {
                profile: self.profile,
                omit: sub.omit.clone().or_else(|| self.omit.clone()),
                keep: sub.keep.clone().or_else(|| self.keep.clone()),
                replace: sub.replace.clone().unwrap_or_else(|| self.replace.clone()),
                max_line_bytes: sub.max_line_bytes.or(self.max_line_bytes),
                on_empty,
                dedupe: sub.dedupe.unwrap_or(self.dedupe),
                head: sub.head.or(self.head),
                tail: sub.tail.or(self.tail),
                strip_empty: sub.strip_empty.unwrap_or(self.strip_empty),
                on_success: None,
                on_failure: None,
                built_in: self.built_in,
                custom: self.custom,
                on_empty_on_failure,
            },
            None => Self {
                profile: self.profile,
                omit: self.omit.clone(),
                keep: self.keep.clone(),
                replace: self.replace.clone(),
                max_line_bytes: self.max_line_bytes,
                on_empty,
                dedupe: self.dedupe,
                head: self.head,
                tail: self.tail,
                strip_empty: self.strip_empty,
                on_success: None,
                on_failure: None,
                built_in: self.built_in,
                custom: self.custom,
                on_empty_on_failure,
            },
        };
        Cow::Owned(resolved)
    }

    /// Whether any line-level filter or profile is active on this selection.
    pub fn has_line_filter(&self) -> bool {
        self.omit.is_some()
            || self.keep.is_some()
            || !self.replace.is_empty()
            || self.max_line_bytes.is_some()
            || self.dedupe != DedupeMode::Off
            || self.head.is_some()
            || self.tail.is_some()
            || self.strip_empty
            || matches!(self.profile, Some(Profile::JsTests | Profile::Logs))
    }
}

// Keep unrecognized evidence. For very large streams retain the first diagnostic and
// its following context independently of the head/tail preview.
pub struct LineFilter<'a> {
    config: &'a Selection,
    limit: usize,
    prefix: String,
    evidence: String,
    tail: std::collections::VecDeque<String>,
    tail_bytes: usize,
    window_head: Vec<(usize, String)>,
    window_head_bytes: usize,
    window_tail: std::collections::VecDeque<(usize, String)>,
    window_tail_bytes: usize,
    retained: usize,
    omitted: usize,
    duplicate: usize,
    transformed: usize,
    last: String,
    evidence_until: usize,
    clipped: bool,
    invalid: bool,
}

impl<'a> LineFilter<'a> {
    pub fn new(config: &'a Selection, limit: usize) -> Self {
        Self {
            config,
            limit,
            prefix: String::new(),
            evidence: String::new(),
            tail: Default::default(),
            tail_bytes: 0,
            window_head: Vec::new(),
            window_head_bytes: 0,
            window_tail: Default::default(),
            window_tail_bytes: 0,
            retained: 0,
            omitted: 0,
            duplicate: 0,
            transformed: 0,
            last: String::new(),
            evidence_until: 0,
            clipped: false,
            invalid: false,
        }
    }

    pub fn observe(&mut self, text: &str, n: usize) {
        if self.invalid || !self.config.has_line_filter() {
            return;
        }
        if text.len() >= 256 * 1024 || text.contains(['\0', '\u{fffd}']) {
            self.invalid = true;
            return;
        }
        let line = text.trim();
        if self.config.strip_empty && line.is_empty() {
            self.omitted += 1;
            return;
        }
        let js = self.config.profile == Some(Profile::JsTests);
        let error = diagnostic(line);
        let context = n <= self.evidence_until;
        if error {
            self.evidence_until = n.saturating_add(4);
        }
        if !error && !context {
            let success = js
                && (line.starts_with("PASS ")
                    || line.starts_with("(pass) ")
                    || line.starts_with("✓ ")
                    || line.starts_with("✔ ")
                    || line.starts_with("√ ")
                    || line.starts_with("ok ")
                        && line[3..].starts_with(|c: char| c.is_ascii_digit()));
            let dropped_by_keep = self.config.keep.as_ref().is_some_and(|r| !r.is_match(line));
            if success
                || dropped_by_keep
                || self.config.omit.as_ref().is_some_and(|r| r.is_match(line))
            {
                self.omitted += 1;
                self.last.clear();
                return;
            }
        }
        let mut owned: Cow<'_, str> = Cow::Borrowed(text);
        let mut replaced_changed = false;
        if !self.config.replace.is_empty() {
            let has_nl = owned.ends_with('\n');
            let body = owned.strip_suffix('\n').unwrap_or(&owned);
            let mut current: Cow<'_, str> = Cow::Borrowed(body);
            for (re, with) in &self.config.replace {
                if let Cow::Owned(replaced) = re.replace_all(&current, with.as_str()) {
                    current = Cow::Owned(replaced);
                    replaced_changed = true;
                }
            }
            if replaced_changed {
                let mut rebuilt = current.into_owned();
                if has_nl {
                    rebuilt.push('\n');
                }
                owned = Cow::Owned(rebuilt);
            }
        }
        let dedup_key: Option<Cow<'_, str>> = match self.config.dedupe {
            DedupeMode::Normalized => Some(normalized_dedup_key(owned.trim())),
            DedupeMode::Exact => Some(Cow::Borrowed(owned.trim())),
            DedupeMode::Off if self.config.profile == Some(Profile::Logs) => {
                Some(Cow::Borrowed(log_dedup_key(owned.trim())))
            }
            DedupeMode::Off => None,
        };
        if let Some(key) = dedup_key {
            if !error && !context && !key.is_empty() && key.as_ref() == self.last {
                self.duplicate += 1;
                return;
            }
            self.last.clear();
            self.last.push_str(key.as_ref());
        }
        if replaced_changed {
            self.transformed += 1;
        }
        if let Some(max_line) = self.config.max_line_bytes {
            let has_nl = owned.ends_with('\n');
            let body = owned.strip_suffix('\n').unwrap_or(&owned);
            let body = body.strip_suffix('\r').unwrap_or(body);
            if body.len() > max_line {
                let ellipsis_len = '…'.len_utf8();
                let mut truncated = String::with_capacity(max_line + usize::from(has_nl));
                if max_line >= ellipsis_len {
                    let cut = body.floor_char_boundary(max_line - ellipsis_len);
                    let cut = rewind_unclosed_marker(body.as_bytes(), cut);
                    truncated.push_str(&body[..cut]);
                    truncated.push('…');
                } else {
                    let cut = body.floor_char_boundary(max_line);
                    let cut = rewind_unclosed_marker(body.as_bytes(), cut);
                    truncated.push_str(&body[..cut]);
                }
                if has_nl {
                    truncated.push('\n');
                }
                owned = Cow::Owned(truncated);
                self.transformed += 1;
            }
        }
        let shown = owned.as_ref();
        self.retained += 1;
        let retained_idx = self.retained;
        if self.config.head.is_some() || self.config.tail.is_some() {
            let window_cap = self.limit.max(4096);
            if let Some(head_limit) = self.config.head
                && self.window_head.len() < head_limit
            {
                if self.window_head_bytes + shown.len() <= window_cap {
                    self.window_head_bytes += shown.len();
                    self.window_head.push((retained_idx, shown.to_owned()));
                } else if self.window_head.is_empty() {
                    let mut item = String::new();
                    append(&mut item, shown, window_cap);
                    if !item.is_empty() {
                        self.window_head_bytes += item.len();
                        self.window_head.push((retained_idx, item));
                    }
                }
            }
            if let Some(tail_limit) = self.config.tail {
                let mut item = String::new();
                append(&mut item, shown, self.limit);
                if !item.is_empty() {
                    self.window_tail_bytes += item.len();
                    self.window_tail.push_back((retained_idx, item));
                    while self.window_tail.len() > tail_limit
                        || (self.window_tail.len() > 1 && self.window_tail_bytes > window_cap)
                    {
                        self.window_tail_bytes -= self.window_tail.pop_front().unwrap().1.len();
                    }
                }
            }
        }
        if !self.clipped && self.prefix.len() + shown.len() <= self.limit {
            self.prefix.push_str(shown);
        } else {
            self.clipped = true;
        }
        if (error || context) && self.evidence.len() < self.limit / 2 {
            let detail = format!("L{n} {}\n", shown.trim());
            append(&mut self.evidence, &detail, self.limit / 2);
        }
        let mut end = String::new();
        append(&mut end, shown, self.limit / 4);
        self.tail_bytes += end.len();
        self.tail.push_back(end);
        while self.tail_bytes > self.limit / 4 || self.tail.len() > 32 {
            self.tail_bytes -= self.tail.pop_front().unwrap().len();
        }
    }

    /// The filtered preview, and whether it shows every line the filter kept.
    /// `status` is the child exit status: `on_empty` is suppressed when
    /// `status != 0` unless explicitly configured under `on_failure`.
    pub fn finish(self, status: i32) -> Option<(Vec<u8>, bool)> {
        if self.invalid {
            return None;
        }
        let has_window = self.config.head.is_some() || self.config.tail.is_some();
        let head_max = self.config.head.unwrap_or(0);
        let tail_max = self.config.tail.unwrap_or(0);
        let window_active = has_window && self.retained > head_max.saturating_add(tail_max);
        if self.omitted + self.duplicate + self.transformed == 0 && !window_active {
            return None;
        }
        if self.retained == 0 && self.omitted > 0 {
            if status == 0 {
                if !self.config.built_in
                    && let Some(empty) = self.config.on_empty.as_deref()
                {
                    let mut out = empty.to_owned();
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    return Some((out.into_bytes(), true));
                }
            } else {
                let failure_empty = if self.config.on_empty_on_failure {
                    self.config.on_empty.as_deref()
                } else {
                    self.config
                        .on_failure
                        .as_ref()
                        .and_then(|f| f.on_empty.as_deref())
                };
                if !self.config.built_in
                    && let Some(empty) = failure_empty
                {
                    let mut out = empty.to_owned();
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    return Some((out.into_bytes(), true));
                }
                // Never mask a failing command's output with an empty filter result.
                return None;
            }
        }
        let mut report = if self.omitted + self.duplicate > 0 {
            format!(
                "[{} retained lines, {} filtered, {} repeats]\n",
                self.retained, self.omitted, self.duplicate
            )
        } else {
            String::new()
        };
        if window_active {
            let last_head_idx = self.window_head.last().map_or(0, |&(idx, _)| idx);
            let tail_items: Vec<&str> = self
                .window_tail
                .iter()
                .filter(|&&(idx, _)| idx > last_head_idx)
                .map(|(_, line)| line.as_str())
                .collect();
            let head_shown = self.window_head.len();
            let tail_shown = tail_items.len();
            let omitted_window = self.retained.saturating_sub(head_shown + tail_shown);
            let marker = if omitted_window == 0 {
                String::new()
            } else if (head_shown > 0 && tail_shown > 0) || (head_shown == 0 && tail_shown == 0) {
                format!("[… {omitted_window} lines omitted …]\n")
            } else if head_shown > 0 {
                format!("[… {omitted_window} more lines omitted …]\n")
            } else {
                format!("[… {omitted_window} earlier lines omitted …]\n")
            };
            if head_shown > 0 && tail_shown > 0 {
                let avail = self.limit.saturating_sub(report.len() + marker.len());
                let tail_target = tail_items
                    .iter()
                    .map(|l| l.len())
                    .sum::<usize>()
                    .min(avail / 2);
                let head_budget = report.len() + avail.saturating_sub(tail_target);
                for (_, line) in &self.window_head {
                    if report.len() >= head_budget {
                        break;
                    }
                    append(&mut report, line, head_budget);
                }
                if !report.is_empty() && !report.ends_with('\n') {
                    report.push('\n');
                }
                report.push_str(&marker);
                append_tail_lines(&mut report, &tail_items, self.limit);
            } else if head_shown > 0 {
                let head_budget = self.limit.saturating_sub(marker.len());
                for (_, line) in &self.window_head {
                    if report.len() >= head_budget {
                        break;
                    }
                    append(&mut report, line, head_budget);
                }
                if !report.is_empty() && !report.ends_with('\n') {
                    report.push('\n');
                }
                report.push_str(&marker);
            } else {
                report.push_str(&marker);
                append_tail_lines(&mut report, &tail_items, self.limit);
            }
            return Some((report.into_bytes(), false));
        }
        let whole = !self.clipped && report.len() + self.prefix.len() <= self.limit;
        if whole {
            report.push_str(&self.prefix);
        } else {
            if !self.evidence.is_empty() {
                report.push_str(&self.evidence);
            }
            append(&mut report, &self.prefix, self.limit * 2 / 3);
            report.push_str("\n[… full stream in log …]\n");
            for line in self.tail {
                append(&mut report, &line, self.limit);
            }
        }
        Some((report.into_bytes(), whole))
    }
}

/// Append the newest suffix of `lines` that fits into `budget` on `out`.
fn append_tail_lines(out: &mut String, lines: &[&str], budget: usize) {
    let room = budget.saturating_sub(out.len());
    if room == 0 || lines.is_empty() {
        return;
    }
    let mut used = 0usize;
    let mut start = lines.len();
    for (idx, line) in lines.iter().enumerate().rev() {
        if used + line.len() > room {
            break;
        }
        used += line.len();
        start = idx;
    }
    if start == lines.len() {
        append(out, lines[lines.len() - 1], budget);
    } else {
        for line in &lines[start..] {
            out.push_str(line);
        }
    }
}

/// Normalized deduplication key: strips leading timestamps and replaces UUIDs,
/// hex addresses, and numbers with `#` so structurally identical progress/log
/// lines fold consecutively under `dedupe = "normalized"`.
fn normalized_dedup_key(line: &str) -> Cow<'_, str> {
    let base = log_dedup_key(line);
    static VOLATILE_TOKEN: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"(?i-u)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|0x[0-9a-f]+|[0-9]+(?:\.[0-9]+)?",
        )
        .unwrap()
    });
    VOLATILE_TOKEN.replace_all(base, "#")
}

/// Key used to detect consecutive repeated lines in `Profile::Logs` (`docker logs`
/// / `kubectl logs`), ignoring a leading timestamp so identical periodic lines
/// (such as health checks) fold even when each line carries a fresh timestamp.
pub fn log_dedup_key(line: &str) -> &str {
    let bytes = line.as_bytes();
    if bytes.len() < 9 {
        return line;
    }
    let start = usize::from(bytes[0] == b'[');
    let head = &bytes[start..];
    if head.len() < 8 {
        return line;
    }
    if head[0].is_ascii() {
        let starts_like_ts = (head[0].is_ascii_digit()
            && head[1].is_ascii_digit()
            && (head[2] == b':' || (head[2].is_ascii_digit() && head[3].is_ascii_digit())))
            || matches!(
                &head[..3],
                b"Jan"
                    | b"Feb"
                    | b"Mar"
                    | b"Apr"
                    | b"May"
                    | b"Jun"
                    | b"Jul"
                    | b"Aug"
                    | b"Sep"
                    | b"Oct"
                    | b"Nov"
                    | b"Dec"
            );
        if !starts_like_ts {
            return line;
        }
    }
    static LEADING_TIMESTAMP: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"^(?-u)(?:\[?(?:[0-9]{4}[-/][0-9]{2}[-/][0-9]{2}[T ][0-9]{2}:[0-9]{2}:[0-9]{2}(?:[.,][0-9]+)?(?:Z|[+-][0-9]{2}:?[0-9]{2})?|(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+[0-9]{1,2}\s+[0-9]{2}:[0-9]{2}:[0-9]{2}|[0-9]{2}:[0-9]{2}:[0-9]{2}(?:[.,][0-9]+)?)\]?\s+)+",
        )
        .unwrap()
    });
    if let Some(found) = LEADING_TIMESTAMP.find(line) {
        let rest = &line[found.end()..];
        if !rest.is_empty() {
            return rest;
        }
    }
    line
}

pub fn diagnostic(line: &str) -> bool {
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        let rem = &bytes[i..];
        let matched = match bytes[i] {
            b'f' | b'F' => {
                rem.len() >= 4 && rem[..4].eq_ignore_ascii_case(b"fail")
                    || rem.len() >= 5 && rem[..5].eq_ignore_ascii_case(b"fatal")
            }
            b'e' | b'E' => {
                rem.len() >= 5 && rem[..5].eq_ignore_ascii_case(b"error")
                    || rem.len() >= 9 && rem[..9].eq_ignore_ascii_case(b"exception")
                    || rem.len() >= 9 && rem[..9].eq_ignore_ascii_case(b"expected:")
            }
            b'p' | b'P' => rem.len() >= 5 && rem[..5].eq_ignore_ascii_case(b"panic"),
            b'w' | b'W' => rem.len() >= 4 && rem[..4].eq_ignore_ascii_case(b"warn"),
            b'r' | b'R' => rem.len() >= 9 && rem[..9].eq_ignore_ascii_case(b"received:"),
            b'n' | b'N' => rem.len() >= 6 && rem[..6].eq_ignore_ascii_case(b"not ok"),
            b'a' | b'A' => rem.len() >= 6 && rem[..6].eq_ignore_ascii_case(b"assert"),
            0xC3 => rem.starts_with("×".as_bytes()),
            0xE2 => rem.starts_with("✗".as_bytes()) || rem.starts_with("❯".as_bytes()),
            _ => false,
        };
        if matched {
            return true;
        }
    }
    false
}

/// Rewind a truncation index before any unclosed `[redacted:...]` marker (or
/// trailing prefix of `[redacted:`) so truncation never chops a redaction tag.
fn rewind_unclosed_marker(bytes: &[u8], end: usize) -> usize {
    const PREFIX: &[u8] = b"[redacted:";
    let slice = &bytes[..end];
    if let Some(open) = slice.iter().rposition(|&b| b == b'[') {
        let tail = &slice[open..];
        let is_marker_prefix = if tail.len() >= PREFIX.len() {
            tail.starts_with(PREFIX) && !tail.contains(&b']')
        } else {
            PREFIX.starts_with(tail)
        };
        if is_marker_prefix {
            return open;
        }
    }
    end
}

/// Append whole lines that fit. A single line that does not fit is cut and ends
/// with `…`, so a fragment never reads as a complete line, while keeping UTF-8
/// boundaries and `[redacted:...]` markers intact.
fn append(out: &mut String, text: &str, budget: usize) {
    let available = budget.saturating_sub(out.len());
    if text.len() <= available {
        out.push_str(text);
        return;
    }
    let fit = &text[..text.floor_char_boundary(available)];
    if let Some(end) = fit.rfind('\n') {
        out.push_str(&fit[..=end]);
    } else if available >= 20 {
        let cut = fit.floor_char_boundary(available - "…\n".len());
        let cut = rewind_unclosed_marker(fit.as_bytes(), cut);
        out.push_str(&fit[..cut]);
        out.push_str("…\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attached_option_value_leaves_the_next_argument_to_be_checked() {
        for (command, approved) in [
            // `--opt=value` carries its value, so the argument after it is an
            // argument of its own: a write flag there is refused ...
            ("shfmt --indent=2 -w -l .", false),
            (
                "prettier --log-level=warn --write --list-different .",
                false,
            ),
            ("black --line-length=100 --code=x --check .", false),
            ("cargo fmt --color=always --unknown --check", false),
            ("cargo fmt --check -- --edition=2021 --emit=files", false),
            ("git branch --contains=HEAD --unset-upstream", false),
            ("git tag --contains=HEAD --no-sign", false),
            // ... and a check flag there still counts.
            ("shfmt --indent=2 -l .", true),
            ("prettier --log-level=warn --list-different .", true),
            ("ruff format --color=never --diff .", true),
            ("deno fmt --indent-width=2 --check", true),
            ("cargo fmt --color=always --check", true),
            ("git branch --contains=HEAD", true),
        ] {
            let words: Vec<&str> = command.split(' ').collect();
            assert_eq!(approvable(&words), approved, "{command}");
        }
    }

    #[test]
    fn approval_reads_each_options_own_syntax() {
        for (command, approved) in [
            // A ripgrep option outside its spec, alone, attached or in a cluster.
            ("rg -n foo", true),
            ("rg -c --stats --no-pre foo", true),
            ("rg --hostname-bin=x foo", false),
            ("rg -nz foo", false),
            ("rg --pre-glob=*.gz foo", false),
            // pytest's `-r` takes a value, so `-rp` reports passes and loads nothing.
            ("pytest -rp", true),
            ("pytest -vp evil", false),
            ("pytest -p no:cacheprovider", true),
            ("pytest --override-ini=addopts=-pevil", false),
            ("pytest -o log_cli=true", true),
            ("pytest --pdbcls=x:Y", false),
            ("python3 -m pytest -pevil", false),
            // npm reads abbreviations and `_` for `-` in its option names.
            ("npm test --script-sh=x", false),
            ("npm test --node_options=x", false),
            ("npm test --silent", true),
            // Arguments for the script after `--` are not npm's own.
            ("npm test -- --script-shell", true),
            ("node --test --require=x", false),
            ("node --test -rx", false),
            ("node --test --test-name-pattern=pre", true),
            ("go test -ldflags=-X=main.v=1 ./...", true),
            ("go test -ldflags -extldflags=-B. ./...", false),
            (
                "cargo clippy -- -D warnings -Wclippy::pedantic --cap-lints=warn",
                true,
            ),
            ("cargo clippy -- -D -C", false),
            ("cargo clippy -- -Clinker=x", false),
            ("cargo test -- --nocapture", true),
            // JavaScript test runners, also behind a package manager's script.
            ("jest --setupFiles=./x.js", false),
            ("jest --setup-files ./x.js", false),
            ("jest --config {\"globalSetup\":\"./x.js\"}", false),
            ("jest --env=jsdom", true),
            ("npm test -- --globalSetup ./x.js", false),
            ("vitest run --browser.enabled", false),
            ("bun test --preload ./x.ts", false),
            ("eslint --init", false),
            ("eslint --plugin x src", false),
            ("eslint src", true),
            // Read-only `cargo fmt --check` is approved; mutating `cargo fmt` is not.
            ("cargo fmt", false),
            ("cargo fmt --all", false),
            ("cargo fmt --check", true),
            ("cargo fmt --all -- --check", true),
            ("cargo fmt -p app -- --check --edition 2021", true),
            (
                "cargo fmt --manifest-path crates/a/Cargo.toml -- --check",
                true,
            ),
            (
                "cargo fmt --manifest-path ../outside/Cargo.toml -- --check",
                false,
            ),
            ("cargo fmt --check --config net.offline=false", false),
            ("cargo fmt -- --check --config-path rustfmt.toml", false),
            ("cargo fmt -- --check --emit=stdout", false),
            // Read-only `cargo tree` is approved with local paths and no `--config`/`-Z`.
            (
                "cargo tree -p app --no-default-features --edges normal",
                true,
            ),
            ("cargo tree --config net.offline=false", false),
            ("cargo tree -Z unstable-options", false),
            ("cargo tree --manifest-path ../outside/Cargo.toml", false),
            // Read-only `git branch` display is approved; mutating or formatted forms are not.
            ("git branch", true),
            ("git branch -a", true),
            ("git branch -avv", true),
            ("git branch -r --sort=-committerdate", true),
            ("git branch --merged main", true),
            ("git branch --no-merged", true),
            ("git branch --contains HEAD", true),
            ("git branch --list feat/*", true),
            ("git branch --show-current", true),
            ("git branch new-branch", false),
            ("git branch -a new-branch", false),
            ("git branch -d old", false),
            ("git branch -D old", false),
            ("git branch -m old new", false),
            ("git branch -c old new", false),
            ("git branch -f main HEAD", false),
            ("git branch -u origin/main", false),
            ("git branch --set-upstream-to=origin/main", false),
            ("git branch --format=%(refname:short)", false),
            ("git branch --list -d old", false),
            ("git branch --contains", false),
            // Safe non-interactive Git global flags (`--no-pager`, `-P`, `--no-optional-locks`)
            // are approved for display subcommands; `-c`, `-C`, `--paginate` stay unapproved.
            ("git --no-pager diff", true),
            ("git -P log -n 20", true),
            ("git --no-pager --no-optional-locks status -sb", true),
            ("git --no-pager branch -a", true),
            ("git --no-pager grep -n foo", true),
            ("git --no-pager ls-files", true),
            ("git --no-pager branch new-branch", false),
            ("git --no-pager push", false),
            ("git -c diff.external=evil diff", false),
            ("git -C /tmp diff", false),
            ("git --paginate diff", false),
            // Read-only `cargo doc` (without `--open`) is approved and uses the lint profile.
            ("cargo doc --no-deps", true),
            ("cargo doc --workspace --no-deps --locked", true),
            ("cargo doc --open", false),
            ("cargo doc --no-deps --open", false),
            ("cargo doc --config net.offline=false", false),
            ("cargo doc -Z unstable-options", false),
            // `cargo nextest run` is approved with local paths and without config/archive overrides.
            ("cargo nextest run", true),
            ("cargo nextest run --workspace --locked -E test(foo)", true),
            ("cargo nextest archive --archive-file out.tar.zst", false),
            ("cargo nextest run --config-file nextest.toml", false),
            ("cargo nextest run --user-config-file=user.toml", false),
            ("cargo nextest run --archive-file tests.tar.zst", false),
            ("cargo nextest run --cargo-metadata meta.json", false),
            ("cargo nextest run --target-runner sh", false),
            ("cargo nextest run --config net.offline=false", false),
            ("cargo nextest run -Z unstable-options", false),
            // Read-only `git tag` display and `git stash list` are approved; mutating or formatted forms are not.
            ("git tag", true),
            ("git tag -l", true),
            ("git tag -l v1.*", true),
            ("git tag --list v1.*", true),
            ("git tag -n", true),
            ("git tag -n3", true),
            ("git tag -n 3", true),
            ("git tag --sort=-v:refname", true),
            ("git tag --merged main", true),
            ("git tag --contains HEAD", true),
            ("git --no-pager tag -l", true),
            ("git tag v1.0.0", false),
            ("git tag -a v1.0.0 -m release", false),
            ("git tag -s v1.0.0", false),
            ("git tag -d v1.0.0", false),
            ("git tag -f v1.0.0", false),
            ("git tag -v v1.0.0", false),
            ("git tag -n v1.0.0", false),
            ("git tag --format=%(refname:short)", false),
            ("git stash list", true),
            ("git stash list -n 10 --stat", true),
            ("git --no-pager stash list", true),
            ("git stash", false),
            ("git stash push", false),
            ("git stash pop", false),
            ("git stash drop", false),
            ("git stash list --output=/tmp/x", false),
            ("git stash list --ext-diff", false),
            // Read-only `git reflog` is approved; `expire`, `delete`, `exists` and machine formats are not.
            ("git reflog", true),
            ("git reflog -n 20", true),
            ("git reflog show main", true),
            ("git --no-pager reflog --oneline", true),
            ("git reflog expire --all", false),
            ("git reflog delete HEAD@{0}", false),
            ("git reflog exists HEAD", false),
            ("git reflog --format=%H", false),
            // Read-only format-check modes are approved; bare formatters and config/plugin overrides are not.
            ("ruff format --check", true),
            ("ruff format --diff src", true),
            ("ruff format --check --line-length 100 src", true),
            ("ruff format", false),
            ("ruff format --check --config ruff.toml", false),
            ("ruff format --check ../other", false),
            ("prettier --check .", true),
            ("prettier --list-different src", true),
            ("prettier -c --ignore-unknown src", true),
            ("prettier src", false),
            ("prettier --check --write src", false),
            ("prettier --check --plugin ./p.js src", false),
            ("prettier --check --config .prettierrc src", false),
            ("deno fmt --check", true),
            ("deno fmt --check --single-quote src", true),
            ("deno fmt", false),
            ("deno fmt --check --config deno.json", false),
            ("biome format .", true),
            ("biome format src/app.ts", true),
            ("biome format --changed", true),
            ("pnpm exec biome format .", true),
            ("biome format", false),
            ("biome format --write .", false),
            ("biome format --unsafe .", false),
            ("biome format --config-path biome.json .", false),
            ("biome format ../other", false),
            ("gofmt -l .", true),
            ("gofmt -d src", true),
            ("gofmt -s -l .", true),
            ("gofmt", false),
            ("gofmt -w .", false),
            ("gofmt -l -w .", false),
            ("gofmt -l ../other", false),
            ("gofmt -l -cpuprofile prof .", false),
            ("shfmt -d .", true),
            ("shfmt -l scripts/", true),
            ("shfmt -sd -i 2 -ci scripts/", true),
            ("shfmt", false),
            ("shfmt -w scripts/", false),
            ("shfmt -d -w scripts/", false),
            ("shfmt -d ../other", false),
            ("black --check .", true),
            ("black --diff src", true),
            ("black --check --line-length 100 src", true),
            ("python3 -m black --check .", false),
            ("black", false),
            ("black src", false),
            ("black --check --config pyproject.toml .", false),
            ("black --check ../other", false),
            ("rustfmt --check src/main.rs", true),
            ("rustfmt --check --edition 2024 src/main.rs", true),
            ("rustfmt", false),
            ("rustfmt src/main.rs", false),
            (
                "rustfmt --check --config-path rustfmt.toml src/main.rs",
                false,
            ),
            ("rustfmt --check --emit=stdout src/main.rs", false),
            ("rustfmt --check ../other.rs", false),
            // `vitest --run` matches `vitest run` for approval and safety checks.
            ("vitest --run", true),
            ("vitest --run src/app.test.ts", true),
            ("vitest --run --browser.enabled", false),
            // `podman ps` and `podman logs` mirror `docker`.
            ("podman ps", true),
            ("podman ps -a", true),
            ("podman logs --tail 50 web", true),
            // Newly routed `known::ROUTED` commands stay unapproved.
            ("python3 -m unittest", false),
            ("python -m unittest discover", false),
            ("bun run typecheck", false),
            ("bazel build //...", false),
            ("bazel test //...", false),
            ("zig build", false),
            ("zig test src/main.zig", false),
            ("podman build .", false),
            ("podman images", false),
            ("podman image ls", false),
            // Safe shell wrappers unwrap for approval, while `env` auto-approves only
            // display/LC_* plain assignments (never before `make`, never `-i`/`-u`).
            ("timeout 60 cargo test", true),
            ("timeout -s KILL 30s cargo clippy -- -D warnings", true),
            ("nice -n 10 cargo test", true),
            ("stdbuf -oL cargo test", true),
            ("env RUST_BACKTRACE=1 cargo test", true),
            ("env LC_ALL=C rg -n foo src", true),
            ("env RUST_BACKTRACE=1 make test", false),
            ("env RUST_BACKTRACE=1 gmake test", false),
            ("env FOO=bar cargo test", false),
            ("env -i cargo test", false),
            ("env -u HOME cargo test", false),
            ("env PATH=/tmp/bin cargo test", false),
            ("env -S cargo test", false),
            ("timeout 60 rg --hostname-bin=./evil.sh foo", false),
            ("timeout --unknown 60 cargo test", false),
        ] {
            let words: Vec<&str> = command.split(' ').collect();
            assert_eq!(approvable(&words), approved, "{command}");
        }
        // Shell (`bash -c`, `sh -c`) and `time` wrappers are never unwrapped for hooks.
        for command in ["bash -c cargo", "sh -c cargo", "time cargo test"] {
            let words: Vec<&str> = command.split(' ').collect();
            assert!(!legacy_hook(&words), "{command}");
            assert_eq!(profile(&words), None, "{command}");
        }
        // Multi-ecosystem build/compile invocations route to `Profile::Lint`, while
        // test commands, non-build targets, bare `make`, and machine formats stay out.
        for command in [
            "make build",
            "make all",
            "make -j8",
            "make -j 4 all",
            "make clean build",
            "gmake",
            "gmake -j4 all",
            "ninja",
            "ninja -C build",
            "cmake --build build",
            "cmake --build build -j 8 --target app",
            "gradle build",
            "gradlew assemble",
            "./gradlew clean build",
            "./gradlew build -x test",
            "./gradlew :app:compileKotlin",
            "mvn compile",
            "mvnw clean compile",
            "./mvnw -B -ntp -T 4 clean package -DskipTests",
            "dotnet build",
            "dotnet build -c Release",
            "dotnet restore",
            "swift build",
            "go build ./...",
        ] {
            let words: Vec<&str> = command.split(' ').collect();
            assert_eq!(profile(&words), Some(Profile::Lint), "{command}");
            assert!(legacy_hook(&words), "{command}");
        }
        for command in [
            "make",
            "make test",
            "make -j test",
            "make -j8 test",
            "make check",
            "make clean",
            "make install",
            "make deploy",
            "make serve",
            "make -n build",
            "gmake test",
            "ninja test",
            "ninja -t compdb",
            "cmake --build build --target test",
            "cmake --build build -t install",
            "cmake -S . -B build",
            "gradle",
            "gradle test",
            "./gradlew :app:test --tests Foo",
            "./gradlew check",
            "./gradlew clean",
            "./gradlew bootRun",
            "mvn",
            "mvn test",
            "mvn clean test",
            "mvn clean verify",
            "mvn verify -Dtest=FooTest",
            "mvn deploy",
            "mvn clean",
            "dotnet test",
            "swift test",
            "go test ./...",
            "go build --json ./...",
        ] {
            let words: Vec<&str> = command.split(' ').collect();
            assert_eq!(profile(&words), None, "{command}");
        }
        // `vitest --run` routes to `Profile::JsTests`, respecting `js_display`.
        for command in [
            "vitest --run",
            "vitest --run src/app.test.ts",
            "vitest src/app.test.ts --run",
        ] {
            let words: Vec<&str> = command.split(' ').collect();
            assert_eq!(profile(&words), Some(Profile::JsTests), "{command}");
        }
        for command in [
            "vitest",
            "vitest --run --watch",
            "vitest --run --json",
            "vitest bench --run",
        ] {
            let words: Vec<&str> = command.split(' ').collect();
            assert_eq!(profile(&words), None, "{command}");
        }
        // `podman ps` / `podman container ls|list|ps` and `podman logs` mirror `docker`.
        for (command, expected) in [
            ("podman ps", Some(Profile::Containers)),
            ("podman ps -a", Some(Profile::Containers)),
            ("podman container ls", Some(Profile::Containers)),
            ("podman container list -a", Some(Profile::Containers)),
            ("podman container ps", Some(Profile::Containers)),
            ("podman logs web", Some(Profile::Logs)),
            ("podman logs --tail 50 -t web", Some(Profile::Logs)),
            ("podman container logs web", Some(Profile::Logs)),
            ("podman compose logs web", Some(Profile::Logs)),
            ("podman logs -f web", None),
            ("podman ps --format json", None),
        ] {
            let words: Vec<&str> = command.split(' ').collect();
            assert_eq!(profile(&words), expected, "{command}");
        }
        // `cargo doc` without `--open` selects the lint profile; `--open` selects none.
        assert_eq!(profile(&["cargo", "doc", "--no-deps"]), Some(Profile::Lint));
        assert_eq!(profile(&["cargo", "doc", "--open"]), None);
        // `legacy_hook` and `approvable` agree on `git branch`, `git tag` and `git stash list`.
        assert!(legacy_hook(&["git", "branch", "-a"]));
        assert!(legacy_hook(&["git", "branch", "--list", "feat/*"]));
        assert!(!legacy_hook(&["git", "branch", "new-branch"]));
        assert!(!legacy_hook(&["git", "branch", "-D", "old"]));
        assert!(!legacy_hook(&["git", "branch", "--format=%(refname)"]));
        assert!(legacy_hook(&["git", "tag", "-l", "v*"]));
        assert!(!legacy_hook(&["git", "tag", "v1.0.0"]));
        assert!(!legacy_hook(&["git", "tag", "-d", "v1.0.0"]));
        assert!(legacy_hook(&["git", "stash", "list"]));
        assert!(!legacy_hook(&["git", "stash", "pop"]));
        assert!(legacy_hook(&["cargo", "nextest", "run", "--workspace"]));
        assert!(!legacy_hook(&["cargo", "nextest", "archive"]));
        assert!(legacy_hook(&["git", "reflog", "-n", "10"]));
        assert!(!legacy_hook(&["git", "reflog", "expire", "--all"]));
        assert!(legacy_hook(&["git", "blame", "src/main.rs"]));
        assert!(legacy_hook(&[
            "git",
            "blame",
            "-L",
            "1,50",
            "-w",
            "src/main.rs"
        ]));
        assert!(!legacy_hook(&[
            "git",
            "blame",
            "--porcelain",
            "src/main.rs"
        ]));
        assert!(!legacy_hook(&[
            "git",
            "blame",
            "--line-porcelain",
            "src/main.rs"
        ]));
        assert!(!legacy_hook(&[
            "git",
            "blame",
            "--incremental",
            "src/main.rs"
        ]));
        assert!(!legacy_hook(&["git", "blame", "-p", "src/main.rs"]));
        assert!(!legacy_hook(&["git", "blame", "--raw", "src/main.rs"]));
        // Biome, oxlint and ty check route as linters and auto-approve only when read-only.
        assert_eq!(profile(&["biome", "check", "."]), Some(Profile::Lint));
        assert_eq!(profile(&["oxlint", "src"]), Some(Profile::Lint));
        assert_eq!(profile(&["ty", "check", "."]), Some(Profile::Lint));
        assert!(approvable(&["biome", "check", "."]));
        assert!(!approvable(&["biome", "check", "--write", "."]));
        assert!(approvable(&["oxlint", "src"]));
        assert!(!approvable(&["oxlint", "--fix", "src"]));
        assert!(approvable(&["ty", "check", "."]));
        assert!(!approvable(&[
            "ty",
            "check",
            "--python",
            "/usr/bin/python3"
        ]));
    }

    #[test]
    fn logs_profile_folds_timestamped_repeats_and_js_filters_bun_passes() {
        let log_args: Vec<OsString> = ["docker", "logs", "web"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let selection = Selection::for_run(&log_args, &[]).unwrap();
        assert_eq!(selection.profile, Some(Profile::Logs));
        let mut filter = LineFilter::new(&selection, 4096);
        let lines = [
            "2026-11-25T14:01:01.100Z INFO healthcheck ok\n",
            "2026-11-25T14:01:02.200Z INFO healthcheck ok\n",
            "2026-11-25T14:01:03.300Z INFO healthcheck ok\n",
            "[2026-11-25 14:01:04] INFO healthcheck ok\n",
            "2026/11/25 14:01:05 worker idle\n",
            "2026/11/25 14:01:06 worker idle\n",
            "Nov 25 14:01:07 worker idle\n",
            "2026-11-25T14:01:08.000Z ERROR database connection refused\n",
            "2026-11-25T14:01:09.000Z ERROR database connection refused\n",
        ];
        for (i, line) in lines.iter().enumerate() {
            filter.observe(line, i + 1);
        }
        let (bytes, whole) = filter.finish(0).unwrap();
        assert!(whole);
        let text = String::from_utf8(bytes).unwrap();
        assert!(
            text.contains("[4 retained lines, 0 filtered, 5 repeats]"),
            "{text}"
        );
        // Both ERROR lines stay verbatim even though their messages match.
        assert_eq!(
            text.matches("ERROR database connection refused").count(),
            2,
            "{text}"
        );
        // Only the first timestamped healthcheck and worker-idle lines are kept.
        assert_eq!(text.matches("INFO healthcheck ok").count(), 1, "{text}");
        assert_eq!(text.matches("worker idle").count(), 1, "{text}");

        let bun_args: Vec<OsString> = ["bun", "test"].into_iter().map(OsString::from).collect();
        let selection = Selection::for_run(&bun_args, &[]).unwrap();
        assert_eq!(selection.profile, Some(Profile::JsTests));
        let mut filter = LineFilter::new(&selection, 4096);
        let bun_lines = [
            "(pass) auth > verifies token [0.42ms]\n",
            "(pass) auth > refreshes session [0.18ms]\n",
            "(fail) billing > charges card [1.05ms]\n",
            " 2 pass\n",
            " 1 fail\n",
        ];
        for (i, line) in bun_lines.iter().enumerate() {
            filter.observe(line, i + 1);
        }
        let (bytes, _) = filter.finish(0).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("2 filtered"), "{text}");
        assert!(text.contains("(fail) billing > charges card"), "{text}");
        assert!(!text.contains("verifies token"), "{text}");
    }

    #[test]
    fn cargo_toolchain_monorepo_compose_git_and_safe_runners_enforce_security_contracts() {
        // 1. Rust toolchain selector (`cargo +TOOLCHAIN`).
        for (cmd, expected_profile, expected_legacy, expected_approvable) in [
            ("cargo +nightly clippy", Some(Profile::Lint), true, true),
            (
                "cargo +nightly clippy -- -D warnings",
                Some(Profile::Lint),
                true,
                true,
            ),
            ("cargo +stable test", None, true, true),
            ("cargo +1.91 check", Some(Profile::Lint), true, true),
            ("cargo +1.91.0 build", Some(Profile::Lint), true, true),
            (
                "cargo +nightly-2026-01-01 doc --no-deps",
                Some(Profile::Lint),
                true,
                true,
            ),
            ("cargo +nightly doc --open", None, false, false),
            ("cargo +nightly fmt --check", None, false, true),
            ("cargo +nightly fmt", None, false, false),
            ("cargo +nightly audit", None, false, false),
            ("cargo +nightly test -Z unstable-options", None, true, false),
            (
                "cargo +nightly clippy -- -Clinker=evil",
                Some(Profile::Lint),
                true,
                false,
            ),
            ("cargo +../evil clippy", None, false, false),
            ("cargo +nightly/foo test", None, false, false),
            ("cargo +nightly;rm test", None, false, false),
            ("cargo + test", None, false, false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), expected_profile, "profile: {cmd}");
            assert_eq!(legacy_hook(&words), expected_legacy, "legacy: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
        }

        // 2. JS/TS monorepo workspace flags (with strict local_argument on dirs).
        for (cmd, expected_profile, expected_approvable) in [
            ("pnpm -F web test", Some(Profile::JsTests), true),
            ("pnpm --filter @acme/web test", Some(Profile::JsTests), true),
            ("pnpm -r test", Some(Profile::JsTests), true),
            ("pnpm --recursive run test", Some(Profile::JsTests), true),
            ("pnpm -C packages/web test", Some(Profile::JsTests), true),
            ("pnpm --dir apps/api test", Some(Profile::JsTests), true),
            ("pnpm -F web exec eslint src", Some(Profile::Lint), true),
            (
                "pnpm -C packages/web exec tsc --noEmit",
                Some(Profile::Lint),
                true,
            ),
            ("npm -w web test", Some(Profile::JsTests), true),
            (
                "npm --workspace @acme/web test",
                Some(Profile::JsTests),
                true,
            ),
            ("npm --workspaces run test", Some(Profile::JsTests), true),
            (
                "npm --prefix packages/api test",
                Some(Profile::JsTests),
                true,
            ),
            ("yarn --cwd packages/web test", Some(Profile::JsTests), true),
            ("yarn workspace web test", Some(Profile::JsTests), true),
            ("yarn workspace web exec jest", Some(Profile::JsTests), true),
            // Reject unsafe or escaping dirs and watch/code-loading options.
            ("pnpm -C /tmp test", None, false),
            ("pnpm --dir ../outside test", None, false),
            ("pnpm --dir ~/app test", None, false),
            ("pnpm -C $DIR test", None, false),
            ("pnpm -F {../outside} test", None, false),
            ("pnpm -C /tmp exec eslint src", None, false),
            (
                "pnpm -F web exec eslint --plugin evil src",
                Some(Profile::Lint),
                false,
            ),
            ("npm --prefix /etc test", None, false),
            ("npm --prefix ../outside test", None, false),
            ("npm -w web test --watch", None, true),
            (
                "npm -w web test --script-shell=/bin/sh",
                Some(Profile::JsTests),
                false,
            ),
            ("yarn --cwd /tmp test", None, false),
            ("yarn --cwd ../outside test", None, false),
            ("yarn --cwd ~/app test", None, false),
            ("yarn workspace ../outside test", None, false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), expected_profile, "profile: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
        }
        assert!(json_output(&["npm", "-w", "web", "ls", "--json"]));
        assert!(json_output(&[
            "npm",
            "--prefix",
            "packages/api",
            "ls",
            "--json"
        ]));
        assert!(!json_output(&["npm", "--prefix", "/tmp", "ls", "--json"]));

        // 3. `git -C <LOCAL_DIR>` (routed, non-approvable) and safe `-c` display keys.
        for (cmd, expected_legacy, expected_approvable, expected_local) in [
            ("git -C subdir status", true, false, true),
            ("git -C packages/web diff", true, false, true),
            ("git -C subdir log -n 10", true, false, true),
            ("git -C subdir blame src/lib.rs", true, false, true),
            ("git -C subdir -c color.ui=always diff", true, false, true),
            ("git -c color.ui=always diff", true, true, true),
            ("git -c color.status=always status", true, true, true),
            ("git -c color.diff=never diff", true, true, true),
            ("git -c color.branch=auto branch -a", true, true, true),
            ("git -c core.pager=cat log -n 5", true, true, true),
            ("git -c diff.algorithm=histogram diff", true, true, true),
            ("git -c diff.colorMoved=zebra diff", true, true, true),
            ("git -c log.date=iso log", true, true, true),
            ("git -c status.short=true status", true, true, true),
            ("git -c status.branch=true status", true, true, true),
            // Unsafe `-C` paths and unsafe `-c` keys stay rejected everywhere.
            ("git -C /tmp status", false, false, false),
            ("git -C ../outside diff", false, false, false),
            ("git -C ~/repo log", false, false, false),
            ("git -C $DIR status", false, false, false),
            ("git -C subdir push", false, false, false),
            ("git -c core.pager=sh diff", false, false, false),
            ("git -c core.fsmonitor=evil status", false, false, false),
            ("git -c core.sshCommand=evil diff", false, false, false),
            ("git -c credential.helper=evil status", false, false, false),
            ("git -c diff.external=evil diff", false, false, false),
            ("git -c alias.st=!evil st", false, false, false),
            ("git -c filter.lfs.smudge=evil diff", false, false, false),
            ("git -c http.extraHeader=x log", false, false, false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(legacy_hook(&words), expected_legacy, "legacy: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
            assert_eq!(git_local_routed(&words), expected_local, "local: {cmd}");
        }

        // 4. `docker compose` global flags before `ps` / `logs`.
        for (cmd, expected_profile, expected_approvable) in [
            (
                "docker compose -f docker-compose.yml -p myproj ps",
                Some(Profile::ComposeContainers),
                true,
            ),
            (
                "docker compose --file compose.prod.yml --profile web logs --tail 50 api",
                Some(Profile::Logs),
                true,
            ),
            (
                "docker compose --project-directory deploy --env-file .env.local ps -a",
                Some(Profile::ComposeContainers),
                true,
            ),
            (
                "podman compose -f compose.yml -p shop logs api",
                Some(Profile::Logs),
                true,
            ),
            // Reject paths escaping workspace and streaming `-f` after `logs`.
            ("docker compose -f /tmp/compose.yml ps", None, false),
            ("docker compose --file ../outside.yml logs", None, false),
            ("docker compose --project-directory /etc ps", None, false),
            ("docker compose --env-file /etc/secrets logs", None, false),
            ("docker compose --env-file ../.env ps", None, false),
            ("docker compose --env-file ~/.env ps", None, false),
            ("docker compose -f compose.yml logs -f", None, true),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), expected_profile, "profile: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
        }

        // 5. Toolchain runner wrappers respect `approvable` safety boundaries.
        for (cmd, expected_legacy, expected_approvable) in [
            ("uv run --frozen pytest", true, false),
            ("uv run --offline --no-sync pytest", true, false),
            (
                "uv run --group dev --directory packages/api pytest",
                true,
                false,
            ),
            ("uv run --with evil pytest", false, false),
            ("uv run --with-requirements req.txt pytest", false, false),
            ("uv run --from pkg pytest", false, false),
            ("uv run --python-fetch automatic pytest", false, false),
            ("uv run --directory /tmp pytest", false, false),
            ("mise exec -- cargo test", true, false),
            ("mise x -- pytest -q", true, false),
            ("mise exec python@3.12 -- pytest", false, false),
            ("asdf exec cargo test", true, false),
            ("asdf exec git status", true, false),
            ("asdf exec pytest -p evil", true, false),
            ("direnv exec . pytest", true, false),
            ("direnv exec packages/api cargo test", true, false),
            ("direnv exec /tmp pytest", false, false),
            ("direnv exec ../other pytest", false, false),
            ("pixi run pytest", true, false),
            ("pixi run --frozen cargo test", true, false),
            ("pixi run deploy", false, false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(legacy_hook(&words), expected_legacy, "legacy: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
        }
    }

    #[test]
    fn modern_wrappers_and_zero_alloc_hot_path_preserve_security_and_matching() {
        for (cmd, expected_profile, expected_legacy, expected_approvable) in [
            (
                "volta run --node 20 jest",
                Some(Profile::JsTests),
                false,
                false,
            ),
            (
                "fnm exec --using=20 -- npm test",
                Some(Profile::JsTests),
                false,
                false,
            ),
            (
                "corepack pnpm -F web test",
                Some(Profile::JsTests),
                false,
                false,
            ),
            ("pyenv exec pytest -q", None, true, false),
            (
                "rbenv exec bundle exec rubocop",
                Some(Profile::Lint),
                false,
                false,
            ),
            (
                "pdm run -p packages/api ruff check .",
                Some(Profile::Lint),
                false,
                false,
            ),
            ("poetry run -q mypy src", Some(Profile::Lint), false, false),
            ("poetry run git status", None, true, false),
            ("pipenv run pytest", None, true, false),
            ("pipenv run git status", None, true, false),
            ("pipenv run -q git status", None, false, false),
            ("volta run --help", None, false, false),
            ("fnm exec npm test", None, false, false),
            ("sudo cargo test", None, false, true),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), expected_profile, "profile: {cmd}");
            assert_eq!(legacy_hook(&words), expected_legacy, "legacy: {cmd}");
            if !cmd.starts_with("sudo ") {
                assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
            }
        }
        assert_eq!(
            tool_label_words(&["fvm", "flutter", "test"]),
            "flutter test"
        );
        assert_eq!(
            tool_label_words(&["fvm", "dart", "analyze"]),
            "dart analyze"
        );
        assert!(!approvable(&["fvm", "flutter", "test"]));

        // Zero-alloc `diagnostic` matches all 13 needles case-insensitively plus symbols.
        for hit in [
            "FAIL test_a",
            "Fatal: crash",
            "ERROR in main",
            "Unhandled Exception",
            "Expected: 1",
            "Received: 2",
            "Panic at line 4",
            "WARNING: deprecated",
            "not ok 3 - fails",
            "AssertionError",
            "✗ failed",
            "× broken",
            "❯ test",
        ] {
            assert!(diagnostic(hit), "diagnostic miss: {hit}");
        }
        for clean in ["", "ok 1 - passes", "PASS src/app.test.ts", "all 42 green"] {
            assert!(!diagnostic(clean), "diagnostic false positive: {clean}");
        }

        // Prefix-guarded `log_dedup_key` strips timestamps and keeps non-timestamped lines intact.
        assert_eq!(log_dedup_key("2026-11-26T12:00:01Z INFO ok"), "INFO ok");
        assert_eq!(log_dedup_key("[12:00:01.25] ping"), "ping");
        assert_eq!(log_dedup_key("Nov 26 12:00:01 worker ok"), "worker ok");
        assert_eq!(log_dedup_key("INFO plain log line"), "INFO plain log line");
        assert_eq!(log_dedup_key("short"), "short");
    }

    #[test]
    fn git_display_approval_keeps_paths_in_the_working_tree() {
        // `--no-index` reads any two files on disk, secrets included.
        for command in [
            "git diff --no-index /dev/null ../outside.txt",
            "git diff --no-index /dev/null .env",
            "git diff --no-index a.txt b.txt",
            "git diff /etc/passwd /dev/null",
            "git log -p -- ../outside",
            "git show HEAD:../x",
        ] {
            let words: Vec<&str> = command.split_whitespace().collect();
            assert!(!approvable(&words), "auto-approved: {command}");
        }
        for command in [
            "git diff",
            "git diff HEAD~1 -- src/main.rs",
            "git show HEAD:src/main.rs",
            "git log --oneline -5",
            "git status",
        ] {
            let words: Vec<&str> = command.split_whitespace().collect();
            assert!(approvable(&words), "not approved: {command}");
        }
    }

    #[test]
    fn linters_auto_approve_only_when_they_leave_the_sources_alone() {
        // Like `biome check --write` and `oxlint --fix`, a linter mode that rewrites
        // the sources, and a RuboCop plugin it loads by name, run only when asked.
        for command in [
            "eslint --fix src",
            "ruff check --fix .",
            "ruff check --fix-only .",
            "ruff check --add-noqa .",
            "rubocop -a",
            "rubocop -A app",
            "rubocop --autocorrect",
            "rubocop --autocorrect-all",
            "rubocop -x",
            "rubocop --auto-gen-config",
            "rubocop --plugin rubocop-performance",
            "rubocop --plugin=./evil.rb",
            "cargo clippy --fix --allow-dirty",
            "golangci-lint run --fix",
            "swiftlint --fix",
            "biome check --apply .",
        ] {
            let words: Vec<&str> = command.split_whitespace().collect();
            assert_eq!(profile(&words), Some(Profile::Lint), "{command}");
            assert!(!approvable(&words), "auto-approved: {command}");
        }
        // Their read-only forms still auto-approve.
        for command in [
            "eslint src",
            "eslint --fix-dry-run src",
            "ruff check --no-fix .",
            "rubocop app",
            "rubocop -D app",
            "cargo clippy -- -D warnings",
            "golangci-lint run",
            "swiftlint",
            "biome check .",
        ] {
            let words: Vec<&str> = command.split_whitespace().collect();
            assert!(approvable(&words), "not approved: {command}");
        }
    }

    #[test]
    fn approval_takes_only_programs_found_on_path() {
        // A program named by a path may be any program, such as a script the agent
        // wrote at `./tools/rg`, so neither it nor a wrapper so named is approved.
        for command in [
            "./evil/rg foo",
            "/work/evil/rg foo",
            "evil/rg foo",
            "./evil/git status",
            "./evil/kubectl get pods -o json",
            "./evil/eslint src",
            "./evil/cargo fmt --check",
            "/usr/bin/env rg foo",
            "env ./evil/rg foo",
            "/work/evil/env rg foo",
            "/work/evil/timeout 5 rg foo",
            "timeout 5 ./evil/rg foo",
            "nice -n 5 /work/evil/rg foo",
            "bundle exec ./evil/rspec",
            "./evil/bundle exec rspec",
            "/work/evil/gradlew build",
            "sub/mvnw test",
            "/usr/bin/timeout 5 ./gradlew build",
            r"evil\rg foo",
        ] {
            let words: Vec<&str> = command.split_whitespace().collect();
            assert!(!approvable(&words), "auto-approved: {command}");
        }
        // The project's own build wrappers keep their checked build and test targets.
        for command in [
            "rg foo src/",
            "env rg foo",
            "timeout 5 rg foo",
            "git status",
            "git diff -- src/main.rs",
            "eslint src",
            "cargo fmt --check",
            "./gradlew build",
            "timeout 600 ./gradlew test",
            "./mvnw -q test",
        ] {
            let words: Vec<&str> = command.split_whitespace().collect();
            assert!(approvable(&words), "not approved: {command}");
        }
    }

    #[test]
    fn custom_filter_supports_keep_replace_max_line_bytes_and_on_empty() {
        let args: Vec<OsString> = ["mytool", "build"].iter().map(OsString::from).collect();
        let rules = [Rule {
            command: vec!["mytool".into(), "build".into()],
            omit: Some("^DEBUG ".into()),
            keep: Some("^(INFO|WARN|Summary)".into()),
            replace: vec![ReplaceRule {
                pattern: "^INFO: ".into(),
                with: "".into(),
            }],
            max_line_bytes: Some(24),
            on_empty: Some("ok".into()),
            ..Default::default()
        }];
        let selection = Selection::for_run(&args, &rules).unwrap();
        let mut filter = LineFilter::new(&selection, 4096);
        filter.observe("DEBUG noise line\n", 1);
        filter.observe("random chatter\n", 2);
        filter.observe(
            "INFO: a very long status message that must be truncated cleanly\n",
            3,
        );
        filter.observe("error: real failure must survive keep\n", 4);
        let (bytes, whole) = filter.finish(0).expect("filtered output");
        assert!(whole);
        let text = String::from_utf8(bytes).unwrap();
        assert!(
            text.starts_with("[2 retained lines, 2 filtered, 0 repeats]\n"),
            "{text}"
        );
        assert!(text.contains("a very long status me…\n"), "{text}");
        assert!(
            text.contains("error: real failure must survive keep\n")
                || text.contains("error: real failure m…\n"),
            "{text}"
        );
        assert!(
            !text.contains("DEBUG") && !text.contains("random chatter"),
            "{text}"
        );

        // When every line is filtered out on exit 0, `on_empty` replaces the empty result.
        let mut empty_filter = LineFilter::new(&selection, 4096);
        empty_filter.observe("DEBUG noise 1\n", 1);
        empty_filter.observe("chatter 2\n", 2);
        let (empty_bytes, empty_whole) = empty_filter.finish(0).expect("on_empty output");
        assert!(empty_whole);
        assert_eq!(String::from_utf8(empty_bytes).unwrap(), "ok\n");

        // On nonzero exit, base `on_empty` MUST be suppressed so failures are never masked.
        let mut failed_empty = LineFilter::new(&selection, 4096);
        failed_empty.observe("DEBUG noise 1\n", 1);
        failed_empty.observe("chatter 2\n", 2);
        assert!(failed_empty.finish(1).is_none());
    }

    #[test]
    fn podman_compose_ps_and_js_test_variant_scripts_respect_profile_and_approval_contracts() {
        for (cmd, expected_profile, expected_approvable) in [
            ("podman compose ps", Some(Profile::ComposeContainers), true),
            (
                "podman compose -f compose.yml ps -a",
                Some(Profile::ComposeContainers),
                true,
            ),
            ("podman compose -f /tmp/compose.yml ps", None, false),
            // `test:*` / `test-*` JS scripts route to `Profile::JsTests` and NEVER auto-approve.
            ("npm run test:unit", Some(Profile::JsTests), false),
            ("npm -w web run test:e2e", Some(Profile::JsTests), false),
            ("npm run test-integration", Some(Profile::JsTests), false),
            ("pnpm test:e2e", Some(Profile::JsTests), false),
            ("pnpm run test:unit", Some(Profile::JsTests), false),
            ("pnpm -F web test:unit", Some(Profile::JsTests), false),
            ("pnpm test-unit", Some(Profile::JsTests), false),
            ("yarn test:unit", Some(Profile::JsTests), false),
            ("yarn workspace web test:e2e", Some(Profile::JsTests), false),
            ("yarn run test-unit", Some(Profile::JsTests), false),
            ("bun run test:unit", Some(Profile::JsTests), false),
            ("bun test:e2e", Some(Profile::JsTests), false),
            // Standard `test` still auto-approves as before.
            ("npm test", Some(Profile::JsTests), true),
            ("pnpm test", Some(Profile::JsTests), true),
            ("yarn test", Some(Profile::JsTests), true),
            ("bun test", Some(Profile::JsTests), true),
            // Watch/UI/machine variants stay unrouted.
            ("npm run test:watch", None, false),
            ("pnpm test:ui", None, false),
            ("yarn test-watch", None, false),
            ("npm run test:unit -- --watch", None, false),
            ("pnpm test:e2e --json", None, false),
            ("npm test:unit", None, false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), expected_profile, "profile: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
        }
    }

    #[test]
    fn custom_filter_matches_after_unwrap_tool_and_supports_exit_outcomes_dedupe_head_tail() {
        let rules = [Rule {
            command: vec!["mytool".into()],
            omit: Some("^TRACE ".into()),
            strip_empty: true,
            on_empty: Some("all green".into()),
            on_success: Some(OutcomeRule {
                dedupe: Some(DedupeMode::Normalized),
                head: Some(2),
                ..Default::default()
            }),
            on_failure: Some(OutcomeRule {
                dedupe: Some(DedupeMode::Off),
                tail: Some(2),
                on_empty: Some("failed with trace only".into()),
                ..Default::default()
            }),
            ..Default::default()
        }];

        // Matches behind `uv run`, `npx`, `pnpm exec`, `pnpm -F web exec`.
        for invoked in [
            &["mytool", "run"][..],
            &["uv", "run", "mytool", "run"][..],
            &["npx", "mytool", "run"][..],
            &["pnpm", "exec", "mytool", "run"][..],
            &["pnpm", "-F", "web", "exec", "mytool", "run"][..],
        ] {
            let args: Vec<OsString> = invoked.iter().map(OsString::from).collect();
            let sel = Selection::for_run(&args, &rules).unwrap();
            assert!(sel.custom, "expected rule match for {invoked:?}");
            assert!(!sel.built_in);
            assert!(sel.omit.is_some());
        }

        let args: Vec<OsString> = ["uv", "run", "mytool"].iter().map(OsString::from).collect();
        let sel = Selection::for_run(&args, &rules).unwrap();

        // Exit 0 applies `on_success`: normalized dedupe + head = 2 + strip_empty.
        let ok_sel = sel.for_status(0);
        assert_eq!(ok_sel.dedupe, DedupeMode::Normalized);
        assert_eq!(ok_sel.head, Some(2));
        assert_eq!(ok_sel.tail, None);
        let mut ok_filter = LineFilter::new(&ok_sel, 4096);
        for (idx, line) in [
            "TRACE init\n",
            "\n",
            "2026-11-25T10:00:01Z INFO synced item 1 in 10ms\n",
            "2026-11-25T10:00:02Z INFO synced item 2 in 12ms\n",
            "2026-11-25T10:00:03Z INFO synced item 3 in 14ms\n",
            "INFO step alpha\n",
            "INFO step beta\n",
            "INFO step gamma\n",
        ]
        .iter()
        .enumerate()
        {
            ok_filter.observe(line, idx + 1);
        }
        let (ok_bytes, ok_whole) = ok_filter.finish(0).expect("success filter output");
        assert!(!ok_whole);
        let ok_text = String::from_utf8(ok_bytes).unwrap();
        assert!(
            ok_text.contains("[4 retained lines, 2 filtered, 2 repeats]"),
            "{ok_text}"
        );
        assert!(ok_text.contains("synced item 1"), "{ok_text}");
        assert!(ok_text.contains("INFO step alpha"), "{ok_text}");
        assert!(!ok_text.contains("INFO step gamma"), "{ok_text}");
        assert!(ok_text.contains("[… 2 more lines omitted …]"), "{ok_text}");

        // Exit 1 applies `on_failure`: dedupe = Off + tail = 2.
        let fail_sel = sel.for_status(1);
        assert_eq!(fail_sel.dedupe, DedupeMode::Off);
        assert_eq!(fail_sel.head, None);
        assert_eq!(fail_sel.tail, Some(2));
        let mut fail_filter = LineFilter::new(&fail_sel, 4096);
        for (idx, line) in [
            "step 1\n",
            "step 1\n",
            "step 2\n",
            "step 3\n",
            "fatal crash\n",
        ]
        .iter()
        .enumerate()
        {
            fail_filter.observe(line, idx + 1);
        }
        let (fail_bytes, _) = fail_filter.finish(1).expect("failure filter output");
        let fail_text = String::from_utf8(fail_bytes).unwrap();
        assert!(
            fail_text.contains("[… 3 earlier lines omitted …]"),
            "{fail_text}"
        );
        assert!(
            fail_text.contains("step 3\nfatal crash\n"),
            "expected last 2 lines:\n{fail_text}"
        );
        assert!(!fail_text.contains("step 1"), "{fail_text}");

        // Explicit `on_failure.on_empty` IS emitted on exit 1.
        let mut explicit_fail_empty = LineFilter::new(&fail_sel, 4096);
        explicit_fail_empty.observe("TRACE only\n", 1);
        let (bytes, whole) = explicit_fail_empty
            .finish(1)
            .expect("explicit on_failure.on_empty");
        assert!(whole);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "failed with trace only\n"
        );

        // Exact dedupe collapses identical consecutive lines without collapsing different numbers.
        let exact_rules = [Rule {
            command: vec!["pinger".into()],
            dedupe: Some(DedupeMode::Exact),
            ..Default::default()
        }];
        let pinger_args: Vec<OsString> = ["pinger"].iter().map(OsString::from).collect();
        let exact_sel = Selection::for_run(&pinger_args, &exact_rules).unwrap();
        let mut exact_filter = LineFilter::new(&exact_sel, 4096);
        exact_filter.observe("ping 1\n", 1);
        exact_filter.observe("ping 1\n", 2);
        exact_filter.observe("ping 2\n", 3);
        let (bytes, whole) = exact_filter.finish(0).expect("exact dedupe");
        assert!(whole);
        let exact_text = String::from_utf8(bytes).unwrap();
        assert!(
            exact_text.contains("[2 retained lines, 0 filtered, 1 repeats]\nping 1\nping 2\n"),
            "{exact_text}"
        );

        // Combined `head` + `tail` keeps both ends without overlap when over window,
        // and leaves short output untouched when `retained <= head + tail`.
        let both_rules = [Rule {
            command: vec!["win".into()],
            head: Some(2),
            tail: Some(2),
            ..Default::default()
        }];
        let win_args: Vec<OsString> = ["win"].iter().map(OsString::from).collect();
        let win_sel = Selection::for_run(&win_args, &both_rules).unwrap();
        let mut short_win = LineFilter::new(&win_sel, 4096);
        for i in 1..=4 {
            short_win.observe(&format!("line {i}\n"), i);
        }
        assert!(short_win.finish(0).is_none());

        let mut long_win = LineFilter::new(&win_sel, 4096);
        for i in 1..=10 {
            long_win.observe(&format!("line {i:02}\n"), i);
        }
        let (win_bytes, win_whole) = long_win.finish(0).expect("head+tail window");
        assert!(!win_whole);
        assert_eq!(
            String::from_utf8(win_bytes).unwrap(),
            "line 01\nline 02\n[… 6 lines omitted …]\nline 09\nline 10\n"
        );
    }

    #[test]
    fn security_and_iac_linters_route_display_modes_and_reject_machine_or_mutating_flags() {
        // 1. Display-oriented invocations route to `Profile::Lint`.
        for (cmd, expected_approvable) in [
            ("tflint", true),
            ("tflint --recursive", true),
            ("tflint --format default", true),
            ("tflint --format=compact", true),
            ("tflint -f compact", true),
            ("tflint --chdir modules/vpc", true),
            ("tflint --chdir /tmp", false),
            ("tflint --config .tflint.hcl", false),
            ("bandit -r src", true),
            ("bandit src/app.py", true),
            ("bandit -ll -ii -r src", true),
            ("bandit -f txt -r src", true),
            ("bandit --format screen -r src", true),
            ("python -m bandit -r src", false),
            ("python3 -m bandit -r src", false),
            ("uv run bandit -r src", false),
            ("semgrep", true),
            ("semgrep scan", true),
            ("semgrep scan --config rules.yaml src", true),
            ("semgrep -f rules.yaml src", true),
            ("semgrep ci", false),
            ("helm lint", true),
            ("helm lint ./chart", true),
            ("helm lint -f values.yaml --strict ./charts/api", true),
            ("cargo deny check", false),
            ("cargo +nightly deny check", false),
            (
                "cargo deny --offline --locked check advisories licenses",
                false,
            ),
            ("cargo deny -f human check", false),
            (
                "cargo deny check --format human --hide-inclusion-graph",
                false,
            ),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), Some(Profile::Lint), "profile: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
        }

        // 2. Machine formats, mutating flags, help/version, and non-lint subcommands stay unrouted.
        for rejected in [
            "tflint --init",
            "tflint --fix",
            "tflint --format json",
            "tflint --format=json",
            "tflint -f json",
            "tflint -fjson",
            "tflint --format checkstyle",
            "tflint --format junit",
            "tflint --format sarif",
            "tflint --help",
            "tflint --version",
            "bandit -f json -r src",
            "bandit --format=json -r src",
            "bandit -fcsv -r src",
            "bandit -f xml -r src",
            "bandit -f yaml -r src",
            "bandit -f html -r src",
            "bandit -f sarif -r src",
            "bandit -f custom -r src",
            "bandit -rf json src",
            "bandit -o report.txt -r src",
            "bandit --output report.txt -r src",
            "bandit --output=report.txt -r src",
            "bandit -oreport.txt -r src",
            "bandit -ro report.txt src",
            "bandit --msg-template {path}:{line} -r src",
            "bandit --help",
            "bandit --version",
            "python -m bandit -f json -r src",
            "uv run bandit -o out.txt -r src",
            "semgrep --json src",
            "semgrep scan --sarif src",
            "semgrep scan --gitlab-sast src",
            "semgrep scan --gitlab-secrets src",
            "semgrep scan --junit-xml src",
            "semgrep scan --emacs src",
            "semgrep scan --vim src",
            "semgrep scan --autofix src",
            "semgrep scan -a src",
            "semgrep scan -o out.txt src",
            "semgrep scan --output=out.txt src",
            "semgrep login",
            "semgrep logout",
            "semgrep publish",
            "semgrep install-semgrep-pro",
            "semgrep --help",
            "semgrep --version",
            "helm lint --help",
            "helm lint -h",
            "helm lint --version",
            "helm install web ./chart",
            "helm template web ./chart",
            "cargo deny",
            "cargo deny check --format json",
            "cargo deny check --format=json",
            "cargo deny check -f json",
            "cargo deny --format json check",
            "cargo deny -f json check",
            "cargo deny -g graph.dot check",
            "cargo deny fetch",
            "cargo deny init",
            "cargo deny list",
            "cargo deny repair",
            "cargo deny --help",
            "cargo deny check --help",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert_eq!(profile(&words), None, "must stay unrouted: {rejected}");
        }
    }

    #[test]
    fn git_worktree_list_and_submodule_status_route_safely_and_block_mutating_or_machine_modes() {
        for (cmd, expected_legacy, expected_approvable, expected_local) in [
            ("git worktree list", true, true, true),
            ("git worktree list -v", true, true, true),
            ("git worktree list --verbose", true, true, true),
            ("git worktree list --expire=2.weeks.ago", true, true, true),
            ("git worktree list --expire now", true, true, true),
            ("git --no-pager worktree list", true, true, true),
            ("git -P worktree list -v", true, true, true),
            ("git -c color.ui=never worktree list", true, true, true),
            ("git -C subdir worktree list", true, false, true),
            ("git submodule status", true, true, true),
            ("git submodule status --cached", true, true, true),
            ("git submodule status --recursive", true, true, true),
            (
                "git submodule status --cached --recursive vendor/foo",
                true,
                true,
                true,
            ),
            ("git submodule status -- vendor/foo", true, true, true),
            ("git --no-pager submodule status", true, true, true),
            ("git -C subdir submodule status", true, false, true),
            // Local-path check blocks parent traversal on auto-approval.
            ("git submodule status ../outside", true, false, true),
            // Machine formats, help, quiet, bare submodule, and mutating commands stay rejected.
            ("git worktree list --porcelain", false, false, false),
            ("git worktree list --porcelain -z", false, false, false),
            ("git worktree list -z", false, false, false),
            ("git worktree list --help", false, false, false),
            ("git worktree list -h", false, false, false),
            ("git worktree list --expire", false, false, false),
            ("git worktree list extra", false, false, false),
            ("git worktree", false, false, false),
            ("git worktree add ../wt main", false, false, false),
            ("git worktree remove wt", false, false, false),
            ("git worktree prune", false, false, false),
            ("git worktree move wt1 wt2", false, false, false),
            ("git worktree lock wt", false, false, false),
            ("git worktree unlock wt", false, false, false),
            ("git worktree repair", false, false, false),
            ("git -C /tmp worktree list", false, false, false),
            ("git submodule", false, false, false),
            ("git submodule status --help", false, false, false),
            ("git submodule status -h", false, false, false),
            ("git submodule status -q", false, false, false),
            ("git submodule status --quiet", false, false, false),
            ("git submodule status --porcelain", false, false, false),
            ("git submodule status -z", false, false, false),
            ("git submodule --quiet status", false, false, false),
            ("git submodule init", false, false, false),
            ("git submodule update", false, false, false),
            (
                "git submodule update --init --recursive",
                false,
                false,
                false,
            ),
            (
                "git submodule add https://example.com/r.git",
                false,
                false,
                false,
            ),
            ("git submodule deinit --all", false, false, false),
            ("git submodule sync", false, false, false),
            ("git submodule foreach echo", false, false, false),
            ("git submodule summary", false, false, false),
            ("git -C /tmp submodule status", false, false, false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(legacy_hook(&words), expected_legacy, "legacy: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
            assert_eq!(git_local_routed(&words), expected_local, "local: {cmd}");
            assert_eq!(profile(&words), None, "profile: {cmd}");
        }

        // Container stats and network/volume inventories never auto-approve.
        for cmd in [
            "docker stats",
            "docker stats --no-stream",
            "docker container stats",
            "docker container stats --no-stream",
            "podman stats",
            "podman stats --no-stream",
            "podman container stats --no-stream",
            "docker network ls",
            "docker volume ls",
            "podman network ls",
            "podman volume ls",
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert!(!approvable(&words), "must never auto-approve: {cmd}");
        }
    }

    #[test]
    fn lint_display_gates_cargo_message_format_json_while_allowing_human_and_short() {
        for allowed in [
            "cargo clippy",
            "cargo clippy --message-format=short",
            "cargo clippy --message-format short",
            "cargo check --message-format=human",
            "cargo build --message-format=short",
            "tsc --noEmit",
            "go build ./...",
            "go vet ./...",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert_eq!(profile(&words), Some(Profile::Lint), "allowed: {allowed}");
        }

        for rejected in [
            "cargo clippy --message-format=json",
            "cargo clippy --message-format json",
            "cargo check --message-format=json-render-diagnostics",
            "cargo build --message-format=json-diagnostic-short",
            "cargo clippy --message-format",
            "cargo clippy -h",
            "cargo clippy --help",
            "tsc --version",
            "tsc -h",
            "go build -json ./...",
            "go vet -json ./...",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert_eq!(profile(&words), None, "rejected: {rejected}");
        }
    }

    #[test]
    fn oxlint_display_gating_and_wave19_27_runner_unwrapping_preserve_contracts() {
        // 1. `oxlint` default human output (and explicit `default` format) routes to `Profile::Lint`.
        for (cmd, expected_approvable) in [
            ("oxlint", true),
            ("oxlint src", true),
            ("oxlint -D correctness src", true),
            ("oxlint --format default src", true),
            ("oxlint --format=default src", true),
            ("oxlint -f default src", true),
            ("oxlint -fdefault src", true),
            ("oxlint --fix src", false),
            ("oxlint --fix-suggestions src", false),
            ("oxlint --fix-dangerously src", false),
            ("npx oxlint", false),
            ("npx -y -q oxlint src", false),
            ("npx --no-install oxlint src", false),
            ("pnpm exec oxlint", true),
            ("pnpm exec -- oxlint src", true),
            ("pnpm -F web exec oxlint src", true),
            ("pnpm exec oxlint --fix src", false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), Some(Profile::Lint), "profile: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
            let label = tool_label_words(&words);
            assert!(
                label == "oxlint" || label.starts_with("oxlint "),
                "label for {cmd}: {label}"
            );
        }

        // Machine/alternate formats, mutating `--init`, config dumps, LSP, and help/version stay unrouted.
        for rejected in [
            "oxlint --format json src",
            "oxlint --format=json src",
            "oxlint -f json src",
            "oxlint -fjson src",
            "oxlint --format github src",
            "oxlint --format=github src",
            "oxlint -fgithub src",
            "oxlint --format gitlab src",
            "oxlint --format=gitlab src",
            "oxlint --format unix src",
            "oxlint --format=unix src",
            "oxlint --format checkstyle src",
            "oxlint --format=checkstyle src",
            "oxlint --format junit src",
            "oxlint --format=junit src",
            "oxlint --format stylish src",
            "oxlint --format",
            "oxlint --init",
            "oxlint --print-config",
            "oxlint --rules",
            "oxlint --lsp",
            "oxlint -V",
            "oxlint --version",
            "oxlint -h",
            "oxlint --help",
            "oxlint -o report.txt src",
            "oxlint -oreport.txt src",
            "oxlint --watch src",
            "npx oxlint --format json src",
            "pnpm exec oxlint --format=github src",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert_eq!(profile(&words), None, "must stay unrouted: {rejected}");
            assert!(!approvable(&words), "must never auto-approve: {rejected}");
        }

        // 2. Modern Wave 19-27 tools behind runners unwrap cleanly and respect approval bounds.
        for (cmd, expected_label, expected_approvable) in [
            ("npx oxlint", "oxlint", false),
            ("pnpm exec oxlint", "oxlint", true),
            ("uv run pytest", "pytest", false),
            ("poetry run bandit -r .", "bandit", false),
            ("bundle exec rails test", "rails test", false),
            ("bundle exec -- rails test", "rails test", false),
            ("npx mocha test/", "mocha", false),
            ("cargo +nightly clippy", "cargo clippy", true),
            ("cargo +nightly deny check", "cargo deny", false),
            ("dotenvx run -- pytest", "pytest", false),
            ("doppler run -p api -c dev -- pytest", "pytest", false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(tool_label_words(&words), expected_label, "label: {cmd}");
            assert_eq!(approvable(&words), expected_approvable, "approvable: {cmd}");
            let routed =
                profile(&words).is_some() || legacy_hook(&words) || crate::known::routes(&words);
            assert!(routed, "must route: {cmd}");
        }

        // 3. Flag-eating traps: runners NEVER eat undocumented flags or option values as commands.
        for ununwrapped in [
            "bundle exec -y rspec",
            "bundle exec -q rails test",
            "pnpm exec -y oxlint",
            "pnpm exec -q eslint src",
            "yarn exec -y jest",
            "bun exec -q jest",
            "python3 -m -y ruff check .",
            "python3 -m -q bandit -r .",
            "mise exec -- -y cargo test",
            "direnv exec . -y pytest",
            "npx -p evil oxlint",
            "npx --package=evil oxlint",
            "npx -c evil",
            "uvx --from evil ruff check .",
            "pnpm dlx -y oxlint",
        ] {
            let words: Vec<&str> = ununwrapped.split(' ').collect();
            assert_eq!(profile(&words), None, "must not unwrap: {ununwrapped}");
            assert!(!legacy_hook(&words), "must not legacy-route: {ununwrapped}");
            assert!(
                !crate::known::routes(&words),
                "must not known-route: {ununwrapped}"
            );
        }
    }

    #[test]
    fn line_filter_max_line_bytes_preserves_utf8_and_redaction_markers_and_on_empty_safety() {
        let selection_with_max = |max_line: usize| -> Selection {
            if max_line >= 16 {
                let rules = [Rule {
                    command: vec!["mytool".into()],
                    max_line_bytes: Some(max_line),
                    ..Default::default()
                }];
                let args: Vec<OsString> = ["mytool"].iter().map(OsString::from).collect();
                Selection::for_run(&args, &rules).unwrap()
            } else {
                Selection {
                    profile: None,
                    omit: None,
                    keep: None,
                    replace: Vec::new(),
                    max_line_bytes: Some(max_line),
                    on_empty: None,
                    dedupe: DedupeMode::Off,
                    head: None,
                    tail: None,
                    strip_empty: false,
                    on_success: None,
                    on_failure: None,
                    built_in: false,
                    custom: true,
                    on_empty_on_failure: false,
                }
            }
        };

        // 1. Multi-byte UTF-8 safety across every tiny and mid-sized `max_line_bytes`.
        let utf8_samples = [
            "🦀🦀🦀🦀🦀🦀\n",
            "日本語テスト文字列\r\n",
            "🚀αβγδεζηθικλμν\n",
            "abcdef\n",
        ];
        for sample in utf8_samples {
            let raw_body = sample.trim_end_matches(['\r', '\n']);
            for max_line in 0..=raw_body.len() + 2 {
                let sel = selection_with_max(max_line);
                let mut filter = LineFilter::new(&sel, 4096);
                filter.observe(sample, 1);
                if raw_body.len() > max_line {
                    let (bytes, whole) = filter.finish(0).expect("truncated");
                    assert!(whole);
                    let out = String::from_utf8(bytes).expect("valid utf8");
                    let out_body = out.strip_suffix('\n').unwrap_or(&out);
                    assert!(
                        out_body.len() <= max_line,
                        "sample={sample:?} max={max_line} got={out_body:?} ({} bytes)",
                        out_body.len()
                    );
                } else {
                    assert!(filter.finish(0).is_none());
                }
            }
        }

        // 2. `[redacted:...]` marker integrity across EVERY possible `max_line_bytes` cut point.
        let redacted_samples = [
            "token=[redacted:github-token:4f1c] trailing text\n",
            "🦀 key=[redacted:url-password:01be] suffix\n",
            "[redacted:secret:abcd] after\n",
        ];
        for sample in redacted_samples {
            let raw_body = sample.trim_end_matches('\n');
            for max_line in 0..=raw_body.len() {
                let sel = selection_with_max(max_line);
                let mut filter = LineFilter::new(&sel, 4096);
                filter.observe(sample, 1);
                if let Some((bytes, _)) = filter.finish(0) {
                    let out = String::from_utf8(bytes).expect("valid utf8");
                    let out_body = out.strip_suffix('\n').unwrap_or(&out);
                    assert!(
                        out_body.len() <= max_line,
                        "max={max_line} out={out_body:?}"
                    );
                    if let Some(open) = out_body.rfind('[') {
                        let tail = &out_body[open..];
                        let partial_prefix = b"[redacted:"
                            .starts_with(tail.trim_end_matches('…').as_bytes())
                            && !tail.trim_end_matches('…').is_empty();
                        let unclosed_marker = tail.starts_with("[redacted:") && !tail.contains(']');
                        assert!(
                            !partial_prefix && !unclosed_marker,
                            "chopped redaction marker at max={max_line}: {out_body:?}"
                        );
                    }
                }
            }
        }

        // 3. `append()` also keeps `[redacted:...]` markers intact when clipping a long single line.
        let mut buf = String::new();
        let long = "prefix value [redacted:github-token:4f1c] trailing payload\n";
        for budget in 20..long.len() {
            buf.clear();
            append(&mut buf, long, budget);
            if let Some(open) = buf.rfind('[') {
                let tail = buf[open..].trim_end_matches(['\n', '…']);
                let partial_prefix = b"[redacted:".starts_with(tail.as_bytes()) && !tail.is_empty();
                let unclosed_marker = tail.starts_with("[redacted:") && !tail.contains(']');
                assert!(
                    !partial_prefix && !unclosed_marker,
                    "append chopped marker at budget={budget}: {buf:?}"
                );
            }
        }

        // 4. `on_empty` only fires when output becomes empty AFTER filtering (never on 0 input
        // lines, never when a diagnostic/error survives, and never on exit != 0 unless under `on_failure`).
        let rules = [Rule {
            command: vec!["mytool".into()],
            omit: Some("^INFO ".into()),
            on_empty: Some("nothing to report".into()),
            ..Default::default()
        }];
        let args: Vec<OsString> = ["mytool"].iter().map(OsString::from).collect();
        let sel = Selection::for_run(&args, &rules).unwrap();

        // Already-empty stream (0 lines observed): `finish` returns None.
        let zero = LineFilter::new(&sel, 4096);
        assert!(zero.finish(0).is_none());

        // Diagnostic/error line survives `omit` and prevents `on_empty`.
        let mut with_err = LineFilter::new(&sel, 4096);
        with_err.observe("INFO starting\n", 1);
        with_err.observe("INFO error: disk full\n", 2);
        let (bytes, _) = with_err.finish(0).expect("filtered");
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("INFO error: disk full"), "{text}");
        assert!(!text.contains("nothing to report"), "{text}");

        // Oversized first line with `head = 1` keeps clipped line 1 instead of skipping to line 2.
        let head_rules = [Rule {
            command: vec!["big".into()],
            head: Some(1),
            ..Default::default()
        }];
        let big_args: Vec<OsString> = ["big"].iter().map(OsString::from).collect();
        let big_sel = Selection::for_run(&big_args, &head_rules).unwrap();
        let mut big_filter = LineFilter::new(&big_sel, 256);
        let huge = format!("FIRST_LINE {}\n", "x".repeat(5000));
        big_filter.observe(&huge, 1);
        big_filter.observe("SECOND_LINE\n", 2);
        let (bytes, _) = big_filter.finish(0).expect("windowed");
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("FIRST_LINE"), "{text}");
        assert!(!text.contains("SECOND_LINE"), "{text}");
    }

    #[test]
    fn wave34_wrappers_and_display_routes_never_auto_approve_and_preserve_json_reads() {
        // `mise exec -q --` / `mise x -C <local> --` unwrap through `unwrap_tool` and
        // route via profile/legacy_hook while staying strictly non-approvable.
        for (cmd, expected_profile, expected_legacy) in [
            ("mise exec -q -- cargo clippy", Some(Profile::Lint), true),
            (
                "mise x -C packages/api -- cargo deny check",
                Some(Profile::Lint),
                false,
            ),
            (
                "mise x --cd=apps/web -- vitest run",
                Some(Profile::JsTests),
                false,
            ),
            ("asdf exec cargo clippy", Some(Profile::Lint), true),
            ("volta run --node 20 jest", Some(Profile::JsTests), false),
            ("cargo-deny check", Some(Profile::Lint), false),
            ("mise exec -- cargo-deny check", Some(Profile::Lint), false),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), expected_profile, "profile: {cmd}");
            assert_eq!(legacy_hook(&words), expected_legacy, "legacy: {cmd}");
            assert!(!approvable(&words), "must never auto-approve: {cmd}");
        }

        // New display-only DevOps/security routes never auto-approve and never leak into
        // `profile` or `legacy_hook`.
        for cmd in [
            "kubectl events",
            "kubectl events -A",
            "kubectl get events",
            "kubectl get ev -n prod",
            "oc events",
            "cargo audit",
            "cargo +nightly audit",
            "gh run list",
            "gh pr list",
            "gh issue list",
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert!(!approvable(&words), "must never auto-approve: {cmd}");
            assert_eq!(profile(&words), None, "must not select profile: {cmd}");
            assert!(!legacy_hook(&words), "must not select legacy_hook: {cmd}");
        }

        // JSON read routes remain intact for `kubectl get events -o json` and `gh ... list --json`
        // while `kubectl events -o json` and `gh ... list --json --jq ...` stay gated.
        assert!(json_output(&["kubectl", "get", "events", "-o", "json"]));
        assert!(json_output(&["gh", "run", "list", "--json", "databaseId"]));
        assert!(json_output(&["gh", "pr", "list", "--json", "number,title"]));
        assert!(json_output(&["gh", "issue", "list", "--json", "number"]));
        assert!(!json_output(&["kubectl", "events", "-o", "json"]));
        assert!(!json_output(&[
            "gh",
            "run",
            "list",
            "--json",
            "databaseId",
            "--jq",
            ".[].databaseId"
        ]));
        assert!(!json_output(&[
            "gh", "pr", "list", "--json", "number", "--web"
        ]));

        // Standalone `cargo-deny check` shares `cargo deny check`'s lint gate, so machine
        // formats, graphs and help keep the ordinary preview, and never runs unasked.
        for cmd in [
            "cargo-deny check --format json",
            "cargo-deny check -fjson",
            "cargo-deny check --json",
            "cargo-deny check -g graph.dot",
            "cargo-deny check --help",
            "cargo-deny fetch",
            "cargo-deny init",
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), None, "must not select profile: {cmd}");
            assert!(!legacy_hook(&words), "must not select legacy_hook: {cmd}");
            assert!(!crate::known::routes(&words), "must not route: {cmd}");
        }
        for cmd in ["cargo-deny check", "cargo-deny -L warn check bans"] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), Some(Profile::Lint), "{cmd}");
            assert!(!approvable(&words), "must never auto-approve: {cmd}");
        }
    }

    #[test]
    fn p0_security_hardening_python_m_kubectl_gh_docker_go_lint_tsc_and_cargo_deny() {
        // 1. `python`/`python3 -m` unwraps only real Python CLI modules and NEVER auto-approves.
        for cmd in [
            "python3 -m git status",
            "python -m git diff",
            "python3 -m cargo test",
            "python3 -m rg foo",
            "python3 -m evil_module",
            "python3 -c print(1)",
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), None, "must not unwrap: {cmd}");
            assert!(!legacy_hook(&words), "must not legacy-route: {cmd}");
            assert!(!approvable(&words), "must never auto-approve: {cmd}");
        }
        for (cmd, expected_profile) in [
            ("python3 -m ruff check .", Some(Profile::Lint)),
            ("python3 -m mypy app", Some(Profile::Lint)),
            ("python3 -m flake8 src", Some(Profile::Lint)),
            ("python3 -m pylint src", Some(Profile::Lint)),
            ("python3 -m pyright src", Some(Profile::Lint)),
            ("python3 -m basedpyright src", Some(Profile::Lint)),
            ("python3 -m bandit -r src", Some(Profile::Lint)),
            ("python3 -m semgrep scan src", Some(Profile::Lint)),
            ("python3 -m black --check .", None),
            ("python3 -m checkov -d .", None),
            ("python3 -m pip install -r req.txt", None),
            ("python3 -m pipdeptree", None),
            ("python3 -m sqlfluff lint .", None),
            ("python3 -m yamllint .", None),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(profile(&words), expected_profile, "profile: {cmd}");
            assert!(
                !approvable(&words),
                "python -m resolves from CWD and must never auto-approve: {cmd}"
            );
        }

        // 2. `kubectl_json` enforces explicit non-secret resource allowlist and never auto-approves.
        for allowed_json in [
            "kubectl get pods -o json",
            "kubectl -n prod get deploy api -ojson",
            "kubectl get pod/api-0 -o json",
            "kubectl get pods,deploy -o json",
            "kubectl get sts -o json",
            "kubectl get ds -o json",
            "kubectl get rs -o json",
            "kubectl get jobs -o json",
            "kubectl get nodes -o json",
            "kubectl get svc -o json",
            "kubectl get ing -o json",
            "kubectl get pvc -o json",
            "kubectl get cj -o json",
            "kubectl get events -o json",
        ] {
            let words: Vec<&str> = allowed_json.split(' ').collect();
            assert!(json_output(&words), "expected json_output: {allowed_json}");
            assert!(
                !approvable(&words),
                "cluster JSON read must never auto-approve: {allowed_json}"
            );
        }
        for rejected_json in [
            "kubectl get secret -o json",
            "kubectl get secrets -o json",
            "kubectl get Secret db -o json",
            "kubectl get secret/db -o json",
            "kubectl get pods,secrets -o json",
            "kubectl get pod/api-0 secret/db -o json",
            "kubectl get pods secret/db -o json",
            "kubectl get externalsecret -o json",
            "kubectl get externalsecrets -o json",
            "kubectl get sealedsecret -o json",
            "kubectl get sealedsecrets -o json",
            "kubectl get configmap -o json",
            "kubectl get configmaps -o json",
            "kubectl get cm -o json",
            "kubectl get all -o json",
            "kubectl get serviceaccounts -o json",
        ] {
            let words: Vec<&str> = rejected_json.split(' ').collect();
            assert!(
                !json_output(&words),
                "secret/unlisted resource must be rejected: {rejected_json}"
            );
            assert!(
                !approvable(&words),
                "must never auto-approve: {rejected_json}"
            );
        }

        // 3. `gh` secret/variable and `--hostname` are rejected; remote `gh`/`docker inspect` never auto-approve.
        for rejected_gh in [
            "gh secret list --json name",
            "gh variable list --json name,value",
            "gh api --hostname evil.example.com repos/acme/ledger",
            "gh api --hostname=evil.example.com repos/acme/ledger",
        ] {
            let words: Vec<&str> = rejected_gh.split(' ').collect();
            assert!(!json_output(&words), "must reject: {rejected_gh}");
            assert!(
                !approvable(&words),
                "must never auto-approve: {rejected_gh}"
            );
        }
        for non_approvable_json in [
            "gh pr list --json number,title",
            "gh api repos/acme/ledger/issues",
            "docker inspect api-1",
            "docker container inspect --size api-1",
            "docker ps -a --format json",
            "npm ls --json --global",
            "npm ls --json -g",
        ] {
            let words: Vec<&str> = non_approvable_json.split(' ').collect();
            assert!(
                json_output(&words),
                "expected json_output: {non_approvable_json}"
            );
            assert!(
                !approvable(&words),
                "must never auto-approve: {non_approvable_json}"
            );
        }
        for local_approvable_json in [
            "cargo metadata --format-version 1 --no-deps",
            "npm ls --json --all",
            "npm -w web ls --json",
        ] {
            let words: Vec<&str> = local_approvable_json.split(' ').collect();
            assert!(
                json_output(&words),
                "expected json_output: {local_approvable_json}"
            );
            assert!(
                approvable(&words),
                "local workspace JSON read should stay approvable: {local_approvable_json}"
            );
        }

        // 4. Cluster reads/logs, `cargo deny`, `go` file-writing flags, lint `--output-file`, and emitting `tsc`.
        for non_approvable in [
            "kubectl get pods",
            "kubectl logs api-0",
            "oc logs api-0",
            "cargo deny check",
            "cargo +nightly deny check",
            "cargo-deny check",
            "go build -o app ./...",
            "go build -o=app ./...",
            "go test -c ./...",
            "go test -cpuprofile=cpu.out ./...",
            "go test -memprofile mem.out ./...",
            "go test -blockprofile b.out ./...",
            "go test -mutexprofile m.out ./...",
            "go test -coverprofile=cov.out ./...",
            "go test -trace t.out ./...",
            "go test -outputdir out ./...",
            "go test -test.coverprofile=cov.out ./...",
            "eslint --output-file report.txt src",
            "eslint --output-file=report.txt src",
            "eslint -o report.txt src",
            "flake8 --output-file report.txt",
            "ruff check --output-file report.txt .",
            "tsc",
            "vue-tsc",
            "tsc -p tsconfig.json",
            "tsc --noEmit false",
            "tsc --noEmit=false",
            "tsc --noEmit --outDir dist",
            "tsc --noEmit --outFile bundle.js",
            "tsc --noEmit --tsBuildInfoFile a.tsbuildinfo",
            "tsc --noEmit --declarationDir types",
            "tsc --noEmit --emitDeclarationOnly",
            "tsc --noEmit --incremental",
            "tsc -b",
        ] {
            let words: Vec<&str> = non_approvable.split(' ').collect();
            assert!(
                !approvable(&words),
                "must never auto-approve: {non_approvable}"
            );
        }
        for rejected_lint_display in [
            "eslint --output-file report.txt src",
            "flake8 --output-file=report.txt",
            "ruff check --output-file report.txt .",
            "tsc --noEmit --outFile bundle.js",
            "tsc --noEmit --outDir dist",
            "tsc --noEmit --tsBuildInfoFile a.tsbuildinfo",
            "tsc --noEmit --declarationDir types",
        ] {
            let words: Vec<&str> = rejected_lint_display.split(' ').collect();
            assert_eq!(
                profile(&words),
                None,
                "lint_display must reject: {rejected_lint_display}"
            );
        }
        for still_approvable in [
            "go build ./...",
            "go test ./...",
            "go test -v -run TestFoo ./...",
            "tsc --noEmit",
            "tsc --noEmit -p tsconfig.json",
            "vue-tsc --noEmit",
            "eslint src",
            "flake8 src",
            "ruff check .",
        ] {
            let words: Vec<&str> = still_approvable.split(' ').collect();
            assert!(
                approvable(&words),
                "safe read-only invocation should stay approvable: {still_approvable}"
            );
        }
    }
}
