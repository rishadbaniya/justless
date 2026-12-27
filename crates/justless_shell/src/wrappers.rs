//! Command wrappers that stand in front of a tool call.
//!
//! `effective` removes assignments, `env`/`time`/`nohup`/`command`/`nice`/
//! `timeout`/`stdbuf`, `bash -c` and git's global options so output can be
//! classified. It is never used to replay a command: the recorded words keep
//! the wrappers.

/// A shell variable assignment such as `NAME=value`.
pub fn assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let bytes = name.as_bytes();
    bytes
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn slice_tail<'a, 'b>(words: &'a [&'b str], n: usize) -> Option<&'a [&'b str]> {
    (words.len() > n).then(|| &words[n..])
}

fn env_rest_slice<'a, 'b>(words: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let mut i = 1;
    let mut saw_assignment = false;
    while let Some(&word) = words.get(i) {
        if saw_assignment {
            if word == "--" {
                i += 1;
                break;
            }
            if assignment(word) {
                i += 1;
                continue;
            }
            if word.starts_with('-') {
                return None;
            }
            break;
        }
        match word {
            "-i" | "--ignore-environment" | "-0" | "--null" => i += 1,
            "-u" | "--unset" => {
                let &var = words.get(i + 1)?;
                if var.is_empty() || var.starts_with('-') {
                    return None;
                }
                i += 2;
            }
            "--" => {
                i += 1;
                break;
            }
            word if word.starts_with("--unset=") => {
                let var = &word["--unset=".len()..];
                if var.is_empty() || var.starts_with('-') {
                    return None;
                }
                i += 1;
            }
            word if word.starts_with("-u") && word.len() > 2 => {
                let var = &word[2..];
                if var.starts_with('-') {
                    return None;
                }
                i += 1;
            }
            word if assignment(word) => {
                saw_assignment = true;
                i += 1;
            }
            word if word.starts_with('-') => return None,
            _ => break,
        }
    }
    let tail = slice_tail(words, i)?;
    (!tail[0].is_empty()).then_some(tail)
}

fn timeout_rest_slice<'a, 'b>(refs: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let mut i = 1;
    while let Some(&word) = refs.get(i) {
        match word {
            "--" => {
                i += 1;
                break;
            }
            "-s" | "--signal" => {
                if !refs.get(i + 1).is_some_and(|sig| is_timeout_signal(sig)) {
                    return None;
                }
                i += 2;
            }
            "-k" | "--kill-after" => {
                if !refs.get(i + 1).is_some_and(|dur| is_timeout_duration(dur)) {
                    return None;
                }
                i += 2;
            }
            "--preserve-status" | "--foreground" | "-v" | "--verbose" => i += 1,
            _ if word.starts_with("--signal=") => {
                if !is_timeout_signal(&word["--signal=".len()..]) {
                    return None;
                }
                i += 1;
            }
            _ if word.starts_with("--kill-after=") => {
                if !is_timeout_duration(&word["--kill-after=".len()..]) {
                    return None;
                }
                i += 1;
            }
            _ if word.starts_with("-s") && word.len() > 2 => {
                if !is_timeout_signal(&word[2..]) {
                    return None;
                }
                i += 1;
            }
            _ if word.starts_with("-k") && word.len() > 2 => {
                if !is_timeout_duration(&word[2..]) {
                    return None;
                }
                i += 1;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    let duration = refs.get(i)?;
    if !is_timeout_duration(duration) {
        return None;
    }
    let tail = slice_tail(refs, i + 1)?;
    (!tail[0].is_empty()).then_some(tail)
}

fn nice_rest_slice<'a, 'b>(refs: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let mut i = 1;
    while let Some(&word) = refs.get(i) {
        match word {
            "--" => {
                i += 1;
                break;
            }
            "-n" | "--adjustment" => {
                if !refs.get(i + 1).is_some_and(|n| is_signed_int(n)) {
                    return None;
                }
                i += 2;
            }
            _ if word.starts_with("--adjustment=") => {
                if !is_signed_int(&word["--adjustment=".len()..]) {
                    return None;
                }
                i += 1;
            }
            _ if word.starts_with("-n") && word.len() > 2 => {
                if !is_signed_int(&word[2..]) {
                    return None;
                }
                i += 1;
            }
            _ if word
                .strip_prefix('-')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
            {
                i += 1;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    let tail = slice_tail(refs, i)?;
    (!tail[0].is_empty()).then_some(tail)
}

fn stdbuf_rest_slice<'a, 'b>(refs: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let mut i = 1;
    let mut saw_mode = false;
    while let Some(&word) = refs.get(i) {
        match word {
            "--" => {
                i += 1;
                break;
            }
            "-i" | "-o" | "-e" | "--input" | "--output" | "--error" => {
                if !refs.get(i + 1).is_some_and(|mode| is_stdbuf_mode(mode)) {
                    return None;
                }
                saw_mode = true;
                i += 2;
            }
            _ if word
                .strip_prefix("--input=")
                .or_else(|| word.strip_prefix("--output="))
                .or_else(|| word.strip_prefix("--error="))
                .is_some_and(is_stdbuf_mode) =>
            {
                saw_mode = true;
                i += 1;
            }
            _ if word
                .strip_prefix("-i")
                .or_else(|| word.strip_prefix("-o"))
                .or_else(|| word.strip_prefix("-e"))
                .filter(|rest| !rest.is_empty())
                .is_some_and(is_stdbuf_mode) =>
            {
                saw_mode = true;
                i += 1;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    if !saw_mode {
        return None;
    }
    let tail = slice_tail(refs, i)?;
    (!tail[0].is_empty()).then_some(tail)
}

/// Information about safe wrappers unwrapped by [`hook_effective_detail`] so
/// approval checks can enforce stricter rules on `env` flags and assignments,
/// and prevent auto-approval behind toolchain runners that may sync packages
/// or run environment hooks.
#[cfg_attr(not(test), allow(dead_code))]
pub struct HookEffective {
    pub words: Vec<String>,
    /// Whether an `env` wrapper passed `-i`/`--ignore-environment` or `-u`/`--unset`.
    pub env_clears: bool,
    /// `NAME=VALUE` assignments carried by any unwrapped `env` wrapper.
    pub env_assignments: Vec<(String, String)>,
    /// Whether an unwrapped toolchain runner (`uv run`, `mise exec`/`x`,
    /// `asdf exec`, `direnv exec`, `pixi run`, `fvm`, `volta run`, `fnm exec`,
    /// `pyenv`/`rbenv exec`, `pdm run`, `poetry run`, `pipenv run`, `corepack`)
    /// or container exec wrapper (`docker`/`podman` `exec` and `compose exec`)
    /// may sync tools, evaluate `.env`/`.envrc`/hooks, run repo-defined scripts,
    /// switch toolchains, or execute outside the client workspace, so
    /// auto-approving clients must ask first.
    pub runner_unapprovable: bool,
}

/// Zero-allocation borrowed counterpart of [`HookEffective`] for hot-path hook
/// checks (`filters::approvable`, `filters::profile`, `shell_form::Form::approvable`).
pub struct HookEffectiveRef<'a, 'b> {
    pub words: &'a [&'b str],
    pub env_clears: bool,
    pub env_assignments: Vec<(&'b str, &'b str)>,
    pub runner_unapprovable: bool,
    /// Whether an unwrapped wrapper is named by a path, such as `/usr/bin/timeout`,
    /// which may name any program.
    pub named_by_path: bool,
}

/// Borrowed-or-owned result of [`effective_words`], avoiding `Vec<String>` clones
/// on the common path where no `git` flag stripping or `bash -c` splitting occurs.
pub enum EffectiveWords<'a, 'b> {
    Borrowed(&'a [&'b str]),
    Owned(Vec<String>),
}

impl EffectiveWords<'_, '_> {
    fn into_owned(self) -> Vec<String> {
        match self {
            Self::Borrowed(slice) => slice.iter().map(|w| (*w).to_owned()).collect(),
            Self::Owned(vec) => vec,
        }
    }
}

fn program_name(first: &str) -> &str {
    if !first.as_bytes().iter().any(|&b| b == b'/' || b == b'\\') {
        return first;
    }
    let path = std::path::Path::new(first);
    if path.is_absolute() {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(first)
    } else {
        first
    }
}

fn is_timeout_duration(text: &str) -> bool {
    let num = text.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(text);
    if num.is_empty() {
        return false;
    }
    let (mut digits, mut dots) = (0usize, 0usize);
    for byte in num.bytes() {
        if byte.is_ascii_digit() {
            digits += 1;
        } else if byte == b'.' {
            dots += 1;
        } else {
            return false;
        }
    }
    digits > 0 && dots <= 1
}

fn is_timeout_signal(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_signed_int(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_stdbuf_mode(text: &str) -> bool {
    if matches!(text, "0" | "L") {
        return true;
    }
    let split = text
        .bytes()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(text.len());
    if split == 0 {
        return false;
    }
    matches!(
        &text[split..],
        "" | "K"
            | "M"
            | "G"
            | "T"
            | "P"
            | "E"
            | "k"
            | "m"
            | "g"
            | "KB"
            | "MB"
            | "GB"
            | "TB"
            | "KiB"
            | "MiB"
            | "GiB"
            | "TiB"
    )
}

fn is_safe_runner_name(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.contains("..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Remaining command words after `uv run` and any validated read-only/project-local
/// flags. Rejects package-fetching/execution flags such as `--with`,
/// `--with-requirements`, `--from`, `--python-fetch`, `--script`, and non-local
/// `--directory`/`--project` paths.
pub fn uv_run_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                break;
            }
            "--frozen" | "--offline" | "--no-sync" | "--locked" | "--no-dev" | "--dev"
            | "--all-extras" | "-q" | "--quiet" => args = rest,
            "--group" | "--extra" => {
                let (&value, tail) = rest.split_first()?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = tail;
            }
            "--directory" | "--project" => {
                let (&value, tail) = rest.split_first()?;
                if !crate::filters::is_local_dir(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--group=") || word.starts_with("--extra=") => {
                let (_, value) = word.split_once('=')?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = rest;
            }
            _ if word.starts_with("--directory=") || word.starts_with("--project=") => {
                let (_, value) = word.split_once('=')?;
                if !crate::filters::is_local_dir(value) {
                    return None;
                }
                args = rest;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    (!args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-')).then_some(args)
}

/// Remaining command words after `pixi run` and safe read-only/env-selection flags.
pub fn pixi_run_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                break;
            }
            "--frozen" | "--locked" | "--no-install" | "--clean-env" | "-q" | "--quiet" => {
                args = rest;
            }
            "-e" | "--environment" => {
                let (&value, tail) = rest.split_first()?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--environment=") => {
                let (_, value) = word.split_once('=')?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = rest;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    (!args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-')).then_some(args)
}

/// Remaining command words after `fvm` (`fvm flutter ...` / `fvm dart ...`),
/// keeping `"flutter"` or `"dart"` as the unwrapped program and rejecting bare
/// or `--help`/`-h`/`--version`/`-V` invocations.
pub fn fvm_rest<'a, 'b>(words: &'a [&'b str]) -> Option<&'a [&'b str]> {
    match words {
        [_, "flutter" | "dart", arg, ..]
            if !matches!(*arg, "-h" | "--help" | "-V" | "--version") =>
        {
            Some(&words[1..])
        }
        _ => None,
    }
}

/// Remaining command words after `corepack` (`corepack pnpm|yarn|npm ...`),
/// keeping the package manager as the unwrapped program and rejecting bare or
/// `--help`/`-h`/`--version`/`-V` invocations.
pub fn corepack_rest<'a, 'b>(words: &'a [&'b str]) -> Option<&'a [&'b str]> {
    match words {
        [_, "pnpm" | "yarn" | "npm", arg, ..]
            if !matches!(*arg, "-h" | "--help" | "-V" | "--version") =>
        {
            Some(&words[1..])
        }
        _ => None,
    }
}

/// Remaining command words after `mise exec` / `mise x` and validated
/// read-only/local-directory flags (`-q`/`--quiet`, local `-C`/`--cd`),
/// requiring `--` before the command. Rejects `tool@version` specs (which
/// may download/install runtimes), non-local `-C`/`--cd` paths, `-E`/`--env`,
/// help, unknown flags, and empty/flag inner commands.
pub fn mise_exec_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let mut saw_sep = false;
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                saw_sep = true;
                break;
            }
            "-q" | "--quiet" => args = rest,
            "-C" | "--cd" => {
                let (&value, tail) = rest.split_first()?;
                if !crate::filters::is_local_dir(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--cd=") => {
                let (_, value) = word.split_once('=')?;
                if !crate::filters::is_local_dir(value) {
                    return None;
                }
                args = rest;
            }
            _ => return None,
        }
    }
    (saw_sep && !args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-'))
        .then_some(args)
}

/// Remaining command words after `volta run` and safe toolchain version selectors
/// (`--node`, `--npm`, `--yarn`, `--pnpm`, `--bundled-npm`, `--no-yarn`, `--quiet`,
/// `--verbose`). Rejects `--env`, `--help`/`-h`, and unknown flags.
pub fn volta_run_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                break;
            }
            "--bundled-npm" | "--no-yarn" | "--quiet" | "--verbose" => args = rest,
            "--node" | "--npm" | "--yarn" | "--pnpm" => {
                let (&value, tail) = rest.split_first()?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--node=")
                || word.starts_with("--npm=")
                || word.starts_with("--yarn=")
                || word.starts_with("--pnpm=") =>
            {
                let (_, value) = word.split_once('=')?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = rest;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    (!args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-')).then_some(args)
}

/// Remaining command words after `fnm exec [--using=X | --using X] -- CMD...`.
/// Requires `--` before the command and rejects `--help`/`-h` and unknown flags.
pub fn fnm_exec_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let mut saw_sep = false;
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                saw_sep = true;
                break;
            }
            "--using" => {
                let (&value, tail) = rest.split_first()?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--using=") => {
                let (_, value) = word.split_once('=')?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = rest;
            }
            _ => return None,
        }
    }
    (saw_sep && !args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-'))
        .then_some(args)
}

/// Remaining command words after shim-exec wrappers (`asdf exec`, `pyenv exec`,
/// `rbenv exec`), requiring a non-empty bare command name with no leading `-`,
/// `/` or `\`.
pub fn shim_exec_rest<'a, 'b>(args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    args.first()
        .is_some_and(|cmd| !cmd.is_empty() && !cmd.starts_with('-') && !cmd.contains(['/', '\\']))
        .then_some(args)
}

/// Remaining command words after `pdm run` and safe quiet/local-project/venv flags.
/// Rejects `--list`/`-l`, `--help`/`-h`, non-local `-p`/`--project`, and unknown flags.
pub fn pdm_run_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                break;
            }
            "-q" | "--quiet" => args = rest,
            "-p" | "--project" => {
                let (&value, tail) = rest.split_first()?;
                if !crate::filters::is_local_dir(value) {
                    return None;
                }
                args = tail;
            }
            "--venv" => {
                let (&value, tail) = rest.split_first()?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--project=") => {
                let (_, value) = word.split_once('=')?;
                if !crate::filters::is_local_dir(value) {
                    return None;
                }
                args = rest;
            }
            _ if word.starts_with("--venv=") => {
                let (_, value) = word.split_once('=')?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = rest;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    (!args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-')).then_some(args)
}

/// Remaining command words after `dotenvx run` and safe quiet/local-env-file
/// flags, requiring `--` before the command.
pub fn dotenvx_run_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let mut saw_sep = false;
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                saw_sep = true;
                break;
            }
            "-q" | "--quiet" | "--overload" | "--strict" => args = rest,
            "-f" | "--env-file" => {
                let (&value, tail) = rest.split_first()?;
                if !crate::filters::is_local_dir(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--env-file=") => {
                let (_, value) = word.split_once('=')?;
                if !crate::filters::is_local_dir(value) {
                    return None;
                }
                args = rest;
            }
            _ => return None,
        }
    }
    (saw_sep && !args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-'))
        .then_some(args)
}

/// Remaining command words after `doppler run` and safe project/config/mode
/// flags, requiring `--` before the command (never `--command`, `--mount`,
/// `--token`, or `--fallback`).
pub fn doppler_run_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let mut saw_sep = false;
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                saw_sep = true;
                break;
            }
            "--silent" | "--preserve-env" | "--no-fallback" | "--fallback-only" => {
                args = rest;
            }
            "-p" | "--project" | "-c" | "--config" => {
                let (&value, tail) = rest.split_first()?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--project=") || word.starts_with("--config=") => {
                let (_, value) = word.split_once('=')?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = rest;
            }
            _ => return None,
        }
    }
    (saw_sep && !args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-'))
        .then_some(args)
}

/// Remaining command words after `poetry run`, skipping only `-q`/`--quiet`
/// and `--` while rejecting `-h`/`--help` and unknown flags.
pub fn poetry_run_rest<'a, 'b>(mut args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                break;
            }
            "-q" | "--quiet" => args = rest,
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    (!args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-')).then_some(args)
}

/// Remaining command words after `pipenv run`, allowing only an optional `--`
/// separator before a non-flag command. (`-q`/`--quiet` is a global Pipenv
/// flag before `run`, not a `run` subcommand option.)
pub fn pipenv_run_rest<'a, 'b>(args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    let rest = match args {
        ["--", tail @ ..] => tail,
        _ => args,
    };
    (!rest.is_empty() && !rest[0].is_empty() && !rest[0].starts_with('-')).then_some(rest)
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_safe_container_env(spec: &str) -> bool {
    let Some((key, val)) = spec.split_once('=') else {
        return false;
    };
    if !assignment(spec) || crate::shell_form::steers(key) {
        return false;
    }
    crate::shell_form::display_assignment(key, val)
        || (key == "CI" && matches!(val, "0" | "1" | "true" | "false"))
}

/// Whether the unwrapped inner command of `docker`/`podman` `exec` or
/// `compose exec` is an allowlisted direct test runner with a structured
/// Justless report (never a shell wrapper or remote-infra mutator).
fn is_container_exec_test_command(command: &[&str]) -> bool {
    let tool = crate::filters::unwrap_tool(command);
    let Some((&program, args)) = tool.split_first() else {
        return false;
    };
    let Some(base) = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    match (base, args) {
        ("playwright", ["test", ..]) => true,
        ("pytest", _) => true,
        ("python" | "python3", ["-m", "pytest" | "unittest", ..]) => true,
        ("jest", _) => true,
        ("vitest", ["run", ..]) => true,
        ("vitest", rest)
            if !matches!(
                rest.first().copied(),
                Some("watch" | "dev" | "bench" | "init" | "list")
            ) && rest
                .iter()
                .take_while(|a| **a != "--")
                .any(|a| *a == "--run") =>
        {
            true
        }
        ("bun", ["test", ..]) => true,
        ("node", ["--test", ..]) => true,
        ("go", ["test", ..]) => true,
        ("cargo", rest) => matches!(
            crate::filters::cargo_args(rest),
            ["test", ..] | ["nextest", "run", ..]
        ),
        ("rspec" | "phpunit" | "paratest" | "pest" | "ctest", _) => true,
        ("php", ["artisan", "test", ..]) => true,
        ("mix" | "deno" | "dotnet" | "swift", ["test", ..]) => true,
        _ => false,
    }
}

/// Recognize allowlisted direct test invocations under `docker exec`,
/// `podman exec`, `docker compose exec`, and `podman compose exec` without
/// interpreting a container shell or allowing interactive/detached/privileged
/// sessions.
fn container_exec_rest<'a, 'b>(mut args: &'a [&'b str], is_compose: bool) -> Option<&'a [&'b str]> {
    let valid_dir = |path: &str| !path.is_empty() && !path.starts_with('-');
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                break;
            }
            "-T" | "--no-TTY" if is_compose => args = rest,
            "--index" if is_compose => {
                let (&value, tail) = rest.split_first()?;
                if !is_digits(value) {
                    return None;
                }
                args = tail;
            }
            _ if is_compose && word.strip_prefix("--index=").is_some_and(is_digits) => {
                args = rest;
            }
            "-w" | "--workdir" => {
                let (&path, tail) = rest.split_first()?;
                if !valid_dir(path) {
                    return None;
                }
                args = tail;
            }
            _ if word.strip_prefix("--workdir=").is_some_and(valid_dir) => args = rest,
            _ if word
                .strip_prefix("-w")
                .filter(|path| !path.is_empty() && !path.starts_with('='))
                .is_some_and(valid_dir) =>
            {
                args = rest;
            }
            "-e" | "--env" => {
                let (&spec, tail) = rest.split_first()?;
                if !is_safe_container_env(spec) {
                    return None;
                }
                args = tail;
            }
            _ if word
                .strip_prefix("--env=")
                .is_some_and(is_safe_container_env) =>
            {
                args = rest;
            }
            _ if word
                .strip_prefix("-e")
                .filter(|spec| !spec.is_empty())
                .is_some_and(is_safe_container_env) =>
            {
                args = rest;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }

    let (&container, command) = args.split_first()?;
    if container.is_empty() || container.starts_with('-') {
        return None;
    }
    is_container_exec_test_command(command).then_some(command)
}

/// Strictly unwrap ONLY `timeout`, `nice`, `stdbuf`, `env`, and validated
/// toolchain runner wrappers (`uv run`, `mise exec`/`x`, `asdf exec`,
/// `direnv exec`, `pixi run`, `fvm flutter`/`dart`, `volta run`, `fnm exec`,
/// `pyenv`/`rbenv exec`, `pdm run`, `poetry run`, `pipenv run`, `corepack`)
/// and allowlisted direct test commands under `docker`/`podman` `exec` and
/// `compose exec` for routing and profile selection.
/// Never unwraps `bash -c`, `sh -c`, `time`, `nohup`, `command`, `sudo`, `su`,
/// `eval`, `exec`, `make`, `just`, `task`, or relative scripts.
pub fn hook_effective(words: &[&str]) -> Option<Vec<String>> {
    hook_effective_slice(words).map(|slice| slice.iter().map(|w| (*w).to_owned()).collect())
}

/// Zero-allocation borrowed counterpart of [`hook_effective`].
pub fn hook_effective_slice<'a, 'b>(words: &'a [&'b str]) -> Option<&'a [&'b str]> {
    unwrap_hook_slice(words, false).map(|detail| detail.words)
}

/// Zero-allocation borrowed counterpart of [`hook_effective_detail`].
pub fn hook_effective_ref<'a, 'b>(words: &'a [&'b str]) -> Option<HookEffectiveRef<'a, 'b>> {
    unwrap_hook_slice(words, true)
}

/// Like [`hook_effective`], also reporting `env` options/assignments and
/// whether an unwrapped toolchain runner requires client approval so
/// `filters::approvable` can keep auto-approved clients strictly safe.
#[cfg_attr(not(test), allow(dead_code))]
pub fn hook_effective_detail(words: &[&str]) -> Option<HookEffective> {
    let detail = hook_effective_ref(words)?;
    Some(HookEffective {
        words: detail.words.iter().map(|w| (*w).to_owned()).collect(),
        env_clears: detail.env_clears,
        env_assignments: detail
            .env_assignments
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
        runner_unapprovable: detail.runner_unapprovable,
    })
}

fn unwrap_hook_slice<'a, 'b>(
    mut refs: &'a [&'b str],
    collect_env: bool,
) -> Option<HookEffectiveRef<'a, 'b>> {
    let mut env_clears = false;
    let mut env_assignments = Vec::new();
    let mut runner_unapprovable = false;
    let mut named_by_path = false;
    loop {
        let &first = refs.first()?;
        let program = program_name(first);
        let rest = match program {
            "docker" | "podman" if refs.get(1) == Some(&"exec") => {
                // A container can run code outside the client workspace.
                runner_unapprovable = true;
                container_exec_rest(&refs[2..], false)?
            }
            "docker" | "podman" if refs.get(1) == Some(&"compose") => {
                let Some(["exec", tail @ ..]) = crate::filters::compose_subcommand(&refs[2..])
                else {
                    break;
                };
                // A container can run code outside the client workspace.
                runner_unapprovable = true;
                container_exec_rest(tail, true)?
            }
            "timeout" => timeout_rest_slice(refs)?,
            "nice" => nice_rest_slice(refs)?,
            "stdbuf" => stdbuf_rest_slice(refs)?,
            "env" => {
                let mut i = 1;
                let mut saw_assignment = false;
                while let Some(&word) = refs.get(i) {
                    if saw_assignment {
                        if word == "--" {
                            i += 1;
                            break;
                        }
                        if assignment(word) {
                            let (name, value) = word.split_once('=')?;
                            if crate::shell_form::steers(name) {
                                return None;
                            }
                            if collect_env {
                                env_assignments.push((name, value));
                            }
                            i += 1;
                            continue;
                        }
                        if word.starts_with('-') {
                            return None;
                        }
                        break;
                    }
                    match word {
                        "--" => {
                            i += 1;
                            break;
                        }
                        "-i" | "--ignore-environment" => {
                            env_clears = true;
                            i += 1;
                        }
                        "-u" | "--unset" => {
                            let &var = refs.get(i + 1)?;
                            if var.is_empty()
                                || var.starts_with('-')
                                || crate::shell_form::steers(var)
                            {
                                return None;
                            }
                            env_clears = true;
                            i += 2;
                        }
                        _ if word.starts_with("--unset=") => {
                            let var = &word["--unset=".len()..];
                            if var.is_empty()
                                || var.starts_with('-')
                                || crate::shell_form::steers(var)
                            {
                                return None;
                            }
                            env_clears = true;
                            i += 1;
                        }
                        _ if word.starts_with("-u") && word.len() > 2 => {
                            let var = &word[2..];
                            if var.starts_with('-') || crate::shell_form::steers(var) {
                                return None;
                            }
                            env_clears = true;
                            i += 1;
                        }
                        _ if assignment(word) => {
                            let (name, value) = word.split_once('=')?;
                            if crate::shell_form::steers(name) {
                                return None;
                            }
                            if collect_env {
                                env_assignments.push((name, value));
                            }
                            saw_assignment = true;
                            i += 1;
                        }
                        _ if word.starts_with('-') => return None,
                        _ => break,
                    }
                }
                let tail = slice_tail(refs, i)?;
                (!tail[0].is_empty()).then_some(tail)?
            }
            "uv" if refs.get(1) == Some(&"run") => {
                runner_unapprovable = true;
                uv_run_rest(&refs[2..])?
            }
            "mise" if matches!(refs.get(1), Some(&"exec" | &"x")) => {
                runner_unapprovable = true;
                mise_exec_rest(&refs[2..])?
            }
            "asdf" | "pyenv" | "rbenv" if refs.get(1) == Some(&"exec") => {
                runner_unapprovable = true;
                shim_exec_rest(&refs[2..])?
            }
            "direnv" if refs.get(1) == Some(&"exec") => {
                if !refs
                    .get(2)
                    .is_some_and(|dir| crate::filters::is_local_dir(dir))
                    || refs
                        .get(3)
                        .is_none_or(|cmd| cmd.is_empty() || cmd.starts_with('-'))
                {
                    return None;
                }
                runner_unapprovable = true;
                slice_tail(refs, 3)?
            }
            "dotenvx" if refs.get(1) == Some(&"run") => {
                runner_unapprovable = true;
                dotenvx_run_rest(&refs[2..])?
            }
            "doppler" if refs.get(1) == Some(&"run") => {
                runner_unapprovable = true;
                doppler_run_rest(&refs[2..])?
            }
            "pixi" if refs.get(1) == Some(&"run") => {
                runner_unapprovable = true;
                pixi_run_rest(&refs[2..])?
            }
            "fvm" if matches!(refs.get(1), Some(&"flutter" | &"dart")) => {
                runner_unapprovable = true;
                fvm_rest(refs)?
            }
            "volta" if refs.get(1) == Some(&"run") => {
                runner_unapprovable = true;
                volta_run_rest(&refs[2..])?
            }
            "fnm" if refs.get(1) == Some(&"exec") => {
                runner_unapprovable = true;
                fnm_exec_rest(&refs[2..])?
            }
            "pdm" if refs.get(1) == Some(&"run") => {
                runner_unapprovable = true;
                pdm_run_rest(&refs[2..])?
            }
            "poetry" if refs.get(1) == Some(&"run") => {
                runner_unapprovable = true;
                poetry_run_rest(&refs[2..])?
            }
            "pipenv" if refs.get(1) == Some(&"run") => {
                runner_unapprovable = true;
                pipenv_run_rest(&refs[2..])?
            }
            "corepack" if matches!(refs.get(1), Some(&"pnpm" | &"yarn" | &"npm")) => {
                runner_unapprovable = true;
                corepack_rest(refs)?
            }
            _ => break,
        };
        named_by_path |= first.contains(['/', '\\']);
        refs = rest;
    }
    Some(HookEffectiveRef {
        words: refs,
        env_clears,
        env_assignments,
        runner_unapprovable,
        named_by_path,
    })
}

/// The command a wrapper actually runs, or `None` for a wrapper option this
/// does not know.
pub fn effective(words: &[&str]) -> Option<Vec<String>> {
    effective_words(words).map(EffectiveWords::into_owned)
}

/// Zero-allocation fast-path counterpart of [`effective`], returning a borrowed
/// subslice whenever no `git` flag stripping or `bash -c` splitting occurs.
pub fn effective_words<'a, 'b>(mut refs: &'a [&'b str]) -> Option<EffectiveWords<'a, 'b>> {
    loop {
        while let Some((&first, rest)) = refs.split_first() {
            if assignment(first) {
                refs = rest;
            } else {
                break;
            }
        }
        let &first = refs.first()?;
        let program = program_name(first);
        let rest = match program {
            "docker" | "podman" if refs.get(1) == Some(&"exec") => {
                container_exec_rest(&refs[2..], false)?
            }
            "docker" | "podman" if refs.get(1) == Some(&"compose") => {
                let Some(["exec", tail @ ..]) = crate::filters::compose_subcommand(&refs[2..])
                else {
                    break;
                };
                container_exec_rest(tail, true)?
            }
            "env" => env_rest_slice(refs)?,
            "time" | "command" => {
                let mut i = 1;
                while let Some(&word) = refs.get(i) {
                    match word {
                        "-p" => i += 1,
                        "--" => {
                            i += 1;
                            break;
                        }
                        _ if word.starts_with('-') => return None,
                        _ => break,
                    }
                }
                let tail = slice_tail(refs, i)?;
                (!tail[0].is_empty() && !tail[0].starts_with('-')).then_some(tail)?
            }
            "nohup" => {
                let i = match refs.get(1).copied() {
                    Some("--") => 2,
                    Some(word) if word.starts_with('-') => return None,
                    _ => 1,
                };
                let tail = slice_tail(refs, i)?;
                (!tail[0].is_empty() && !tail[0].starts_with('-')).then_some(tail)?
            }
            "nice" => nice_rest_slice(refs)?,
            "timeout" => timeout_rest_slice(refs)?,
            "stdbuf" => stdbuf_rest_slice(refs)?,
            "bash" | "sh" | "zsh" | "dash" => {
                let mut i = 1;
                let mut found = false;
                while let Some(&word) = refs.get(i) {
                    if word == "-c" {
                        found = true;
                        i += 1;
                        break;
                    }
                    if word == "-o" || word == "+o" {
                        if refs.get(i + 1).is_none_or(|opt| opt.starts_with('-')) {
                            return None;
                        }
                        i += 2;
                        continue;
                    }
                    if word.starts_with("--") || !word.starts_with('-') {
                        return None;
                    }
                    if let Some(flags) = word.strip_prefix('-')
                        && !flags.is_empty()
                        && flags.contains('c')
                    {
                        found = true;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if !found || refs.len() != i + 1 || refs[i].contains(['`', '\n', '\r']) {
                    return None;
                }
                let inner = shlex::split(refs[i])?;
                if inner
                    .iter()
                    .any(|w| w.contains([';', '|', '&', '>', '<', '(', ')']))
                {
                    return None;
                }
                let inner_refs: Vec<&str> = inner.iter().map(String::as_str).collect();
                return Some(EffectiveWords::Owned(effective(&inner_refs)?));
            }
            "git" => {
                let mut i = 1;
                while let Some(&word) = refs.get(i) {
                    match word {
                        "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
                        | "--exec-path" | "--config-env" => {
                            refs.get(i + 1)?;
                            i += 2;
                        }
                        "--no-pager"
                        | "-P"
                        | "--paginate"
                        | "-p"
                        | "--bare"
                        | "--literal-pathspecs"
                        | "--glob-pathspecs"
                        | "--noglob-pathspecs"
                        | "--icase-pathspecs"
                        | "--no-replace-objects"
                        | "--no-optional-locks" => i += 1,
                        word if word.starts_with("--git-dir=")
                            || word.starts_with("--work-tree=")
                            || word.starts_with("--namespace=")
                            || word.starts_with("--exec-path=")
                            || word.starts_with("--config-env=") =>
                        {
                            i += 1;
                        }
                        word if word.starts_with("-C") && word.len() > 2 => i += 1,
                        word if word.starts_with('-') => return None,
                        _ => break,
                    }
                }
                if i == 1 && first == "git" {
                    return Some(EffectiveWords::Borrowed(refs));
                }
                let mut out = Vec::with_capacity(1 + refs.len().saturating_sub(i));
                out.push("git".to_owned());
                out.extend(refs[i..].iter().map(|w| (*w).to_owned()));
                return Some(EffectiveWords::Owned(out));
            }
            "uv" if refs.get(1) == Some(&"run") => uv_run_rest(&refs[2..])?,
            "mise" if matches!(refs.get(1), Some(&"exec" | &"x")) => mise_exec_rest(&refs[2..])?,
            "asdf" | "pyenv" | "rbenv" if refs.get(1) == Some(&"exec") => {
                shim_exec_rest(&refs[2..])?
            }
            "direnv" if refs.get(1) == Some(&"exec") => {
                if !refs
                    .get(2)
                    .is_some_and(|dir| crate::filters::is_local_dir(dir))
                    || refs
                        .get(3)
                        .is_none_or(|cmd| cmd.is_empty() || cmd.starts_with('-'))
                {
                    return None;
                }
                slice_tail(refs, 3)?
            }
            "dotenvx" if refs.get(1) == Some(&"run") => dotenvx_run_rest(&refs[2..])?,
            "doppler" if refs.get(1) == Some(&"run") => doppler_run_rest(&refs[2..])?,
            "pixi" if refs.get(1) == Some(&"run") => pixi_run_rest(&refs[2..])?,
            "fvm" if matches!(refs.get(1), Some(&"flutter" | &"dart")) => fvm_rest(refs)?,
            "volta" if refs.get(1) == Some(&"run") => volta_run_rest(&refs[2..])?,
            "fnm" if refs.get(1) == Some(&"exec") => fnm_exec_rest(&refs[2..])?,
            "pdm" if refs.get(1) == Some(&"run") => pdm_run_rest(&refs[2..])?,
            "poetry" if refs.get(1) == Some(&"run") => poetry_run_rest(&refs[2..])?,
            "pipenv" if refs.get(1) == Some(&"run") => pipenv_run_rest(&refs[2..])?,
            "corepack" if matches!(refs.get(1), Some(&"pnpm" | &"yarn" | &"npm")) => {
                corepack_rest(refs)?
            }
            _ => break,
        };
        refs = rest;
    }
    Some(EffectiveWords::Borrowed(refs))
}

#[cfg(test)]
mod tests {
    use super::effective;

    fn effective_words(command: &str) -> Option<Vec<String>> {
        let words = shlex::split(command)?;
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        effective(&refs)
    }

    #[test]
    fn wrappers_are_looked_through() {
        assert_eq!(
            effective_words("timeout 5 sed -n 1,2p f").unwrap(),
            ["sed", "-n", "1,2p", "f"]
        );
        assert_eq!(effective_words("env -u HOME cat f").unwrap(), ["cat", "f"]);
        assert_eq!(effective_words("nice -n 5 cat f").unwrap(), ["cat", "f"]);
        assert_eq!(
            effective_words("bash -c 'sed -n 1,2p f'").unwrap(),
            ["sed", "-n", "1,2p", "f"]
        );
        assert_eq!(effective_words("git -C . diff").unwrap(), ["git", "diff"]);
    }

    #[test]
    fn wrapper_options_are_looked_through() {
        assert_eq!(
            effective_words("timeout -s KILL 5 cat f").unwrap(),
            ["cat", "f"]
        );
        assert_eq!(
            effective_words("timeout --signal=KILL --kill-after=1 5 cat f").unwrap(),
            ["cat", "f"]
        );
        assert_eq!(effective_words("env -i cat f").unwrap(), ["cat", "f"]);
        assert_eq!(effective_words("command -p cat f").unwrap(), ["cat", "f"]);
        assert_eq!(effective_words("time -p cat f").unwrap(), ["cat", "f"]);
        assert_eq!(effective_words("stdbuf -oL cat f").unwrap(), ["cat", "f"]);
        assert_eq!(
            effective_words("stdbuf -o L -e 0 cat f").unwrap(),
            ["cat", "f"]
        );
        assert_eq!(
            effective_words("stdbuf --output L -- cat f").unwrap(),
            ["cat", "f"]
        );
        assert_eq!(effective_words("bash -lc 'cat f'").unwrap(), ["cat", "f"]);
        assert_eq!(
            effective_words("git --no-pager -C . diff").unwrap(),
            ["git", "diff"]
        );
        assert_eq!(
            effective_words("/usr/bin/git --no-pager diff").unwrap(),
            ["git", "diff"]
        );
        assert_eq!(
            effective_words("/usr/bin/env -u HOME /usr/bin/timeout 5 /usr/bin/git -P show")
                .unwrap(),
            ["git", "show"]
        );
        // Relative scripts with wrapper names are never unwrapped.
        assert_eq!(
            effective_words("./git --no-pager diff").unwrap(),
            ["./git", "--no-pager", "diff"]
        );
        assert_eq!(
            effective_words("scripts/env cat f").unwrap(),
            ["scripts/env", "cat", "f"]
        );
        assert_eq!(effective_words("LC_ALL=C cat f").unwrap(), ["cat", "f"]);
    }

    #[test]
    fn container_exec_recognizes_direct_test_runners_without_granting_auto_approval() {
        // Known-routed test runners under docker/podman exec and compose exec.
        for (command, expected_label) in [
            ("docker exec web playwright test", "playwright test"),
            (
                "docker exec -w /development web pnpm exec playwright test",
                "playwright test",
            ),
            (
                "docker exec -w/app -- web node_modules/.bin/playwright test",
                "playwright test",
            ),
            (
                "docker exec --workdir=/app -e CI=1 -e NO_COLOR=1 --env FORCE_COLOR=0 --env=TERM=dumb -eLC_ALL=C.UTF-8 web playwright test",
                "playwright test",
            ),
            (
                "podman exec -w /app -e CI=true web npx playwright test --project=chromium",
                "playwright test",
            ),
            (
                "docker compose exec -T -w /app web pnpm exec playwright test",
                "playwright test",
            ),
            (
                "docker compose -f compose.yml -p myproj --profile test --ansi never exec --no-TTY --index 2 -w /app -e CI=0 web playwright test",
                "playwright test",
            ),
            (
                "podman compose -f compose.yml exec -T --index=1 -- web playwright test",
                "playwright test",
            ),
            ("docker exec web bundle exec rspec", "rspec"),
            ("podman exec -w /srv/app web vendor/bin/phpunit", "phpunit"),
            ("docker compose exec -T web ./vendor/bin/pest", "pest"),
            ("docker compose exec -T web paratest", "paratest"),
            ("docker exec web php artisan test", "php artisan"),
            ("docker compose exec -T web mix test", "mix test"),
            ("podman exec web deno test", "deno test"),
            ("docker exec web python3 -m unittest discover", "python3"),
            ("docker exec web ctest --output-on-failure", "ctest"),
            (
                "timeout 60 docker compose exec -T -w /app web pnpm exec playwright test",
                "playwright test",
            ),
        ] {
            let words = shlex::split(command).unwrap();
            let refs: Vec<_> = words.iter().map(String::as_str).collect();
            let detail = super::hook_effective_detail(&refs).expect(command);
            assert!(detail.runner_unapprovable, "{command}");
            assert!(crate::known::routes(&refs), "{command}");
            assert!(!crate::filters::approvable(&refs), "{command}");
            assert_eq!(effective_words(command), hook_effective_words(command));
            assert_eq!(
                crate::filters::tool_label_words(&refs),
                expected_label,
                "{command}"
            );
        }

        // Legacy-hook test runners under docker/podman exec and compose exec.
        for (command, expected_label) in [
            ("docker exec web pytest", "pytest"),
            (
                "docker exec -w /app -e PYTHONUNBUFFERED=1 web python3 -m pytest -q",
                "python3",
            ),
            ("docker exec web python -m pytest", "python"),
            ("podman exec -w/app web uv run pytest", "pytest"),
            (
                "docker compose exec -T -w /app web poetry run pytest tests/",
                "pytest",
            ),
            ("docker compose exec -T web go test ./...", "go test"),
            (
                "podman compose -f compose.yml exec -T -e RUST_BACKTRACE=1 web cargo test",
                "cargo test",
            ),
            (
                "docker exec web cargo +nightly nextest run",
                "cargo nextest",
            ),
            ("docker exec web dotnet test", "dotnet test"),
            ("docker exec web swift test", "swift test"),
            ("env NO_COLOR=1 docker compose exec -T web pytest", "pytest"),
        ] {
            let words = shlex::split(command).unwrap();
            let refs: Vec<_> = words.iter().map(String::as_str).collect();
            let detail = super::hook_effective_detail(&refs).expect(command);
            assert!(detail.runner_unapprovable, "{command}");
            assert!(crate::filters::legacy_hook(&refs), "{command}");
            assert!(!crate::filters::approvable(&refs), "{command}");
            assert_eq!(effective_words(command), hook_effective_words(command));
            assert_eq!(
                crate::filters::tool_label_words(&refs),
                expected_label,
                "{command}"
            );
        }

        // Profile::JsTests runners under docker/podman exec and compose exec.
        for (command, expected_label) in [
            ("docker exec web jest", "jest"),
            ("docker exec -w /app web pnpm exec jest", "jest"),
            ("docker compose exec -T web vitest run", "vitest run"),
            ("docker compose exec -T web vitest --run", "vitest"),
            ("podman exec web bun test", "bun test"),
            ("docker exec -e CI=false web node --test", "node"),
        ] {
            let words = shlex::split(command).unwrap();
            let refs: Vec<_> = words.iter().map(String::as_str).collect();
            let detail = super::hook_effective_detail(&refs).expect(command);
            assert!(detail.runner_unapprovable, "{command}");
            assert_eq!(
                crate::filters::profile(&refs),
                Some(crate::filters::Profile::JsTests),
                "{command}"
            );
            assert!(!crate::filters::approvable(&refs), "{command}");
            assert_eq!(effective_words(command), hook_effective_words(command));
            assert_eq!(
                crate::filters::tool_label_words(&refs),
                expected_label,
                "{command}"
            );
        }

        // Non-exec compose subcommands keep their normal profiles and labels.
        assert_eq!(
            crate::filters::profile(&["docker", "compose", "-f", "compose.yml", "ps"]),
            Some(crate::filters::Profile::ComposeContainers)
        );
        assert_eq!(
            crate::filters::profile(&["podman", "compose", "logs", "web"]),
            Some(crate::filters::Profile::Logs)
        );
        assert!(crate::known::routes(&[
            "docker",
            "compose",
            "-f",
            "compose.yml",
            "build"
        ]));

        // Rejected exec options, shells, non-test commands, and non-display modes.
        for command in [
            "docker exec secret-svc env",
            "docker exec secret-svc bash",
            "docker exec secret-svc cat /etc/passwd",
            "docker compose exec -T secret-svc env",
            "podman exec secret-svc env",
            "podman compose exec -T secret-svc bash",
            "docker exec -i web playwright test",
            "docker exec -t web playwright test",
            "docker exec -it web playwright test",
            "docker exec -ti web pytest",
            "docker exec --interactive web pytest",
            "docker exec --tty web pytest",
            "docker compose exec -it web pytest",
            "docker compose exec -Ti web pytest",
            "docker exec -d web playwright test",
            "docker exec --detach web pytest",
            "docker compose exec -d web pytest",
            "docker exec --privileged web playwright test",
            "docker compose exec --privileged web pytest",
            "docker exec -u root web pytest",
            "docker exec --user=root web pytest",
            "docker exec --env-file .env web pytest",
            "docker exec --env-file=.env web playwright test",
            "docker compose exec --env-file .env web pytest",
            "docker exec --unknown web pytest",
            "docker exec -T web pytest",
            "docker exec --no-TTY web pytest",
            "docker exec --index 1 web pytest",
            "podman exec -T web pytest",
            "docker compose exec --index abc web pytest",
            "docker compose exec --index=-1 web pytest",
            "docker compose exec --index= web pytest",
            "docker compose exec --index web",
            "docker exec --workdir web",
            "docker exec -w -it web pytest",
            "docker exec --workdir= web pytest",
            "docker exec --workdir=-bad web pytest",
            "docker exec -w-bad web pytest",
            "docker exec -w=/app web pytest",
            "docker exec -e SECRET=abc web pytest",
            "docker exec --env API_KEY=123 web pytest",
            "docker exec --env=DATABASE_URL=postgres://x web pytest",
            "docker exec -e PATH=/tmp web pytest",
            "docker exec -e LD_PRELOAD=/tmp/x.so web pytest",
            "docker exec -e DYLD_INSERT_LIBRARIES=/tmp/x.dylib web pytest",
            "docker exec -e JUSTLESS_DISABLE=1 web pytest",
            "docker exec -e NODE_OPTIONS=--require=/x.js web jest",
            "docker exec -e PYTEST_ADDOPTS=-p web pytest",
            "docker exec -e CI web pytest",
            "docker exec -e NO_COLOR web pytest",
            "docker exec -e CI=secret web pytest",
            "docker exec -e=CI=1 web pytest",
            "docker exec --env=TERM=dumb;id web pytest",
            "docker exec -- -web pytest",
            "docker exec web sh -c 'playwright test'",
            "docker exec web bash -c 'pytest'",
            "docker compose exec -T web sh -c 'pytest'",
            "docker exec web vitest",
            "docker exec web vitest watch",
            "docker exec web vitest dev --run",
            "docker exec web vitest -- --run",
            "docker exec web node script.js",
            "docker exec web python3 -c 'import pytest'",
            "docker exec web npm test",
            "docker exec web cargo build",
            "docker exec web docker exec web2 pytest",
            "docker exec web uv run --with evil pytest",
            "docker compose -f ../outside.yml exec -T web pytest",
            "docker compose --project-directory /etc exec -T web pytest",
            "./docker exec web pytest",
            "./podman exec web pytest",
            "docker exec web playwright test --ui",
            "docker exec web playwright test --debug",
            "docker exec web playwright test --headed",
            "docker compose exec -T web playwright test --ui",
            "docker exec web jest --watch",
            "docker exec web jest --json",
            "docker exec web vitest run --watch",
            "docker exec web bun test --watch",
            "docker exec web node --test --watch",
        ] {
            let words = shlex::split(command).unwrap();
            let refs: Vec<_> = words.iter().map(String::as_str).collect();
            assert!(!crate::known::routes(&refs), "{command}");
            assert!(!crate::filters::legacy_hook(&refs), "{command}");
            assert_eq!(crate::filters::profile(&refs), None, "{command}");
            assert!(!crate::filters::approvable(&refs), "{command}");
            let label = crate::filters::tool_label_words(&refs);
            assert!(
                !label.contains("secret-svc") && !label.contains("/app"),
                "label leaked container/workdir for {command}: {label}"
            );
        }

        // Non-matching container exec returns None from hook_effective & effective_words.
        for raw_none in [
            "docker exec web env",
            "docker exec web bash",
            "docker compose exec web sh -c 'pytest'",
            "docker exec -it web pytest",
            "docker exec -d web playwright test",
            "docker exec --privileged web playwright test",
            "podman exec -it web pytest",
            "podman compose exec -T web env",
        ] {
            assert_eq!(hook_effective_words(raw_none), None, "{raw_none}");
            assert_eq!(effective_words(raw_none), None, "effective: {raw_none}");
        }
    }

    #[test]
    fn unwrapped_commands_are_unchanged() {
        assert_eq!(effective_words("cat f").unwrap(), ["cat", "f"]);
        assert_eq!(
            effective_words("rg -n needle src").unwrap(),
            ["rg", "-n", "needle", "src"]
        );
    }

    #[test]
    fn unsafe_wrappers_are_not_unwrapped() {
        assert_eq!(effective_words("command -v cat"), None);
        assert_eq!(effective_words("time -v cat"), None);
        assert_eq!(effective_words("bash -c 'cargo test; rm -rf /'"), None);
    }

    fn hook_effective_words(command: &str) -> Option<Vec<String>> {
        let words = shlex::split(command)?;
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        super::hook_effective(&refs)
    }

    #[test]
    fn hook_effective_unwraps_only_safe_validated_wrappers() {
        assert_eq!(
            hook_effective_words("timeout 60 cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words(
                "timeout -s KILL -k 5s --preserve-status --foreground -v 1.5m cargo test"
            )
            .unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("timeout --signal=TERM --kill-after=10 -- 30s pytest").unwrap(),
            ["pytest"]
        );
        assert_eq!(
            hook_effective_words("/usr/bin/timeout 60 /usr/bin/cargo test").unwrap(),
            ["/usr/bin/cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("nice cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("nice -n 10 cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("nice -n-5 cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("nice --adjustment=+5 cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("nice -10 cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("stdbuf -oL cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("stdbuf -i 0 -o L -e 4K cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("stdbuf --output=1MiB -- cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("env RUST_BACKTRACE=1 cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("env -i -u HOME FOO=bar -- cargo test").unwrap(),
            ["cargo", "test"]
        );
        assert_eq!(
            hook_effective_words("timeout 60 nice -n 5 stdbuf -oL env LC_ALL=C cargo clippy")
                .unwrap(),
            ["cargo", "clippy"]
        );

        // `bash -c`, `sh -c`, `time`, `nohup`, `command`, relative scripts stay untouched.
        for untouched in [
            "bash -c 'cargo test'",
            "sh -c 'cargo test'",
            "time cargo test",
            "nohup cargo test",
            "command cargo test",
            "./timeout 60 cargo test",
            "scripts/env RUST_LOG=1 cargo test",
        ] {
            let words = shlex::split(untouched).unwrap();
            assert_eq!(hook_effective_words(untouched), Some(words), "{untouched}");
        }

        // Unsafe or unknown wrapper flags and steering variables fail with None.
        for rejected in [
            "env -S 'cargo test'",
            "env --split-string='cargo test'",
            "env -C /tmp cargo test",
            "env --chdir=/tmp cargo test",
            "env --argv0=evil cargo test",
            "env PATH=/tmp/bin cargo test",
            "env path=/tmp/bin cargo test",
            "env LD_PRELOAD=./x.so cargo test",
            "env DYLD_INSERT_LIBRARIES=./x.dylib cargo test",
            "env JUSTLESS_DISABLE=1 cargo test",
            "env -u PATH cargo test",
            "env --unset=LD_LIBRARY_PATH cargo test",
            "env -uJUSTLESS_SESSION cargo test",
            "timeout --unknown 60 cargo test",
            "timeout -x 60 cargo test",
            "timeout abc cargo test",
            "timeout -k nope 60 cargo test",
            "timeout -s -bad 60 cargo test",
            "timeout 60",
            "nice -x cargo test",
            "nice -n bad cargo test",
            "stdbuf cargo test",
            "stdbuf -oX cargo test",
            "stdbuf -z cargo test",
            "uv run",
            "uv run --frozen",
            "uv run --with evil pytest",
            "uv run --with=evil pytest",
            "uv run -w evil pytest",
            "uv run --with-requirements req.txt pytest",
            "uv run --from evil pytest",
            "uv run --python-fetch automatic pytest",
            "uv run --directory /tmp pytest",
            "uv run --directory ../outside pytest",
            "uv run --project ~/app pytest",
            "uv run --group ../bad pytest",
            "mise exec python@3.12 -- pytest",
            "mise x -C /tmp -- pytest",
            "mise exec cargo test",
            "mise exec --",
            "asdf exec",
            "asdf exec --bad cargo",
            "asdf exec ./evil.sh",
            "direnv exec /tmp pytest",
            "direnv exec ../outside pytest",
            "direnv exec ~/app pytest",
            "direnv exec .",
            "pixi run",
            "pixi run --manifest-path /tmp/pixi.toml pytest",
        ] {
            assert_eq!(hook_effective_words(rejected), None, "{rejected}");
        }

        // Validated toolchain runner wrappers unwrap with expected approval flags.
        for (command, expected, unapprovable) in [
            ("uv run pytest -q", &["pytest", "-q"][..], true),
            (
                "uv run --frozen --offline --no-sync pytest",
                &["pytest"][..],
                true,
            ),
            (
                "uv run --locked --no-dev --group lint --extra test --directory packages/api ruff check .",
                &["ruff", "check", "."][..],
                true,
            ),
            (
                "uv run --dev --all-extras --project=apps/web -- mypy src",
                &["mypy", "src"][..],
                true,
            ),
            ("mise exec -- cargo test", &["cargo", "test"][..], true),
            ("mise x -- pytest -q", &["pytest", "-q"][..], true),
            ("asdf exec cargo test", &["cargo", "test"][..], true),
            ("direnv exec . pytest", &["pytest"][..], true),
            (
                "direnv exec packages/api cargo test",
                &["cargo", "test"][..],
                true,
            ),
            ("pixi run pytest", &["pytest"][..], true),
            (
                "pixi run --frozen -e test ruff check .",
                &["ruff", "check", "."][..],
                true,
            ),
            ("timeout 60 uv run --frozen pytest", &["pytest"][..], true),
        ] {
            let words = shlex::split(command).unwrap();
            let refs: Vec<&str> = words.iter().map(String::as_str).collect();
            let detail = super::hook_effective_detail(&refs).expect(command);
            assert_eq!(detail.words, expected, "{command}");
            assert_eq!(detail.runner_unapprovable, unapprovable, "{command}");
            assert_eq!(effective_words(command).unwrap(), expected, "{command}");
        }

        // Non-runner subcommands and relative scripts stay untouched.
        for untouched in [
            "uv sync",
            "mise ls",
            "asdf list",
            "direnv status",
            "pixi install",
            "./uv run pytest",
            "./mise exec -- cargo test",
            "./asdf exec cargo test",
            "./direnv exec . pytest",
            "./pixi run pytest",
        ] {
            let words = shlex::split(untouched).unwrap();
            assert_eq!(hook_effective_words(untouched), Some(words), "{untouched}");
        }
    }

    #[test]
    fn modern_toolchain_wrappers_unwrap_safely_and_reject_unsafe_wrappers() {
        for (command, expected, unapprovable) in [
            ("fvm flutter test", &["flutter", "test"][..], true),
            (
                "fvm dart pub deps --no-dev",
                &["dart", "pub", "deps", "--no-dev"][..],
                true,
            ),
            (
                "fvm dart analyze lib/",
                &["dart", "analyze", "lib/"][..],
                true,
            ),
            ("volta run jest", &["jest"][..], true),
            (
                "volta run --node 20 --npm 10 --yarn=4 --pnpm=9 npm test",
                &["npm", "test"][..],
                true,
            ),
            (
                "volta run --bundled-npm --no-yarn -- vitest run",
                &["vitest", "run"][..],
                true,
            ),
            ("fnm exec -- npm test", &["npm", "test"][..], true),
            ("fnm exec --using=20 -- jest", &["jest"][..], true),
            (
                "fnm exec --using v20.11.0 -- pnpm test",
                &["pnpm", "test"][..],
                true,
            ),
            ("pyenv exec pytest -q", &["pytest", "-q"][..], true),
            ("rbenv exec rspec", &["rspec"][..], true),
            (
                "rbenv exec bundle exec rubocop",
                &["bundle", "exec", "rubocop"][..],
                true,
            ),
            ("pdm run pytest", &["pytest"][..], true),
            (
                "pdm run -q -p packages/api --venv test ruff check .",
                &["ruff", "check", "."][..],
                true,
            ),
            ("poetry run pytest", &["pytest"][..], true),
            ("poetry run -q -- mypy src", &["mypy", "src"][..], true),
            ("pipenv run pytest", &["pytest"][..], true),
            ("pipenv run -- pytest", &["pytest"][..], true),
            ("corepack pnpm test", &["pnpm", "test"][..], true),
            ("corepack yarn build", &["yarn", "build"][..], true),
            ("corepack npm test", &["npm", "test"][..], true),
            (
                "timeout 60 volta run --node 20 corepack pnpm test",
                &["pnpm", "test"][..],
                true,
            ),
        ] {
            let words = shlex::split(command).unwrap();
            let refs: Vec<&str> = words.iter().map(String::as_str).collect();
            let detail = super::hook_effective_detail(&refs).expect(command);
            assert_eq!(detail.words, expected, "{command}");
            assert_eq!(detail.runner_unapprovable, unapprovable, "{command}");
            assert_eq!(effective_words(command).unwrap(), expected, "{command}");
        }

        let env_detail = super::hook_effective_detail(&[
            "env",
            "-i",
            "RUST_BACKTRACE=1",
            "volta",
            "run",
            "jest",
        ])
        .expect("env + volta");
        assert!(env_detail.env_clears);
        assert_eq!(
            env_detail.env_assignments,
            vec![("RUST_BACKTRACE".to_owned(), "1".to_owned())]
        );
        assert_eq!(env_detail.words, ["jest"]);
        assert!(env_detail.runner_unapprovable);

        // Wrapper --help/-h, invalid flags, missing targets, and escaping paths fail closed.
        for rejected in [
            "fvm flutter",
            "fvm flutter --help",
            "fvm dart -h",
            "fvm flutter --version",
            "volta run",
            "volta run --help",
            "volta run -h",
            "volta run --env PATH=/tmp jest",
            "volta run --node ../bad jest",
            "fnm exec npm test",
            "fnm exec --help",
            "fnm exec --using=../bad -- npm test",
            "fnm exec --",
            "pyenv exec",
            "pyenv exec --help",
            "pyenv exec ./evil.sh",
            "pyenv exec ''",
            "pyenv exec 'foo\\bar'",
            "asdf exec ''",
            "asdf exec 'foo\\bar'",
            "rbenv exec -h",
            "rbenv exec /tmp/evil",
            "pdm run",
            "pdm run --help",
            "pdm run --list",
            "pdm run -p ../outside pytest",
            "pdm run --project=/tmp pytest",
            "poetry run",
            "poetry run --help",
            "poetry run --unknown pytest",
            "pipenv run",
            "pipenv run -h",
            "pipenv run -q git status",
            "pipenv run --quiet pytest",
            "pipenv run --",
            "pipenv run -- -q",
            "corepack pnpm",
            "corepack pnpm --help",
            "corepack npm -V",
        ] {
            assert_eq!(hook_effective_words(rejected), None, "{rejected}");
            assert_eq!(effective_words(rejected), None, "effective: {rejected}");
        }

        // Unsafe eval/escalation wrappers, task runners, non-wrapper subcommands, and
        // relative paths are never unwrapped in hook mode.
        for untouched in [
            "sudo cargo test",
            "su -c 'cargo test'",
            "eval 'cargo test'",
            "exec cargo test",
            "bash -c 'cargo test'",
            "sh -c 'cargo test'",
            "make test",
            "just test",
            "task build",
            "fvm list",
            "fvm --help",
            "volta install node",
            "fnm use 20",
            "pyenv versions",
            "rbenv versions",
            "pdm install",
            "poetry install",
            "pipenv lock",
            "corepack enable",
            "./fvm flutter test",
            "./volta run jest",
            "./fnm exec -- npm test",
            "./pyenv exec pytest",
            "./corepack pnpm test",
        ] {
            let words = shlex::split(untouched).unwrap();
            assert_eq!(hook_effective_words(untouched), Some(words), "{untouched}");
        }
        // `sudo`, `eval`, `exec`, `make`, `just`, `task` also stay untouched in `effective`.
        for untouched in [
            "sudo cargo test",
            "eval 'cargo test'",
            "exec cargo test",
            "make test",
            "just test",
            "task build",
        ] {
            let words = shlex::split(untouched).unwrap();
            assert_eq!(effective_words(untouched), Some(words), "{untouched}");
        }
    }

    #[test]
    fn env_secret_runners_and_wrapper_option_traps_fail_closed_consistently() {
        // `dotenvx run --` and `doppler run --` unwrap cleanly with `runner_unapprovable = true`.
        for (command, expected) in [
            ("dotenvx run -- pytest -q", &["pytest", "-q"][..]),
            (
                "dotenvx run -f .env.test --quiet --overload -- cargo test",
                &["cargo", "test"][..],
            ),
            (
                "dotenvx run --env-file=config/.env.local --strict -- oxlint src",
                &["oxlint", "src"][..],
            ),
            ("doppler run -- pytest", &["pytest"][..]),
            (
                "doppler run -p api -c dev --silent --preserve-env -- cargo test",
                &["cargo", "test"][..],
            ),
            (
                "doppler run --project=web --config=stg --no-fallback -- poetry run bandit -r .",
                &["bandit", "-r", "."][..],
            ),
            (
                "timeout 60 poetry run bandit -r .",
                &["bandit", "-r", "."][..],
            ),
            (
                "timeout 60 cargo +nightly clippy -- -D warnings",
                &["cargo", "+nightly", "clippy", "--", "-D", "warnings"][..],
            ),
            (
                "timeout 60 cargo +nightly deny check",
                &["cargo", "+nightly", "deny", "check"][..],
            ),
            ("env NO_COLOR=1 uv run pytest", &["pytest"][..]),
        ] {
            let words = shlex::split(command).unwrap();
            let refs: Vec<&str> = words.iter().map(String::as_str).collect();
            let detail = super::hook_effective_detail(&refs).expect(command);
            assert_eq!(detail.words, expected, "{command}");
            if command.contains("dotenvx")
                || command.contains("doppler")
                || command.contains("poetry")
                || command.contains("uv")
            {
                assert!(detail.runner_unapprovable, "{command}");
                assert!(!crate::filters::approvable(&refs), "{command}");
            }
            assert_eq!(effective_words(command).unwrap(), expected, "{command}");
        }

        // Reject unsafe `dotenvx`/`doppler` flags, missing `--`, escaping paths, and
        // wrapper option traps in BOTH `hook_effective` and `effective`.
        for rejected in [
            "dotenvx run pytest",
            "dotenvx run --",
            "dotenvx run -- ''",
            "dotenvx run -- -q",
            "dotenvx run -f /etc/passwd -- pytest",
            "dotenvx run -f ../.env -- pytest",
            "dotenvx run --env-file=/tmp/.env -- pytest",
            "dotenvx run --env-keys-file .env.keys -- pytest",
            "dotenvx run --help -- pytest",
            "doppler run pytest",
            "doppler run --",
            "doppler run -- ''",
            "doppler run -- -q",
            "doppler run --command 'pytest'",
            "doppler run --mount secrets.json -- pytest",
            "doppler run --token dp.st.secret -- pytest",
            "doppler run --fallback /tmp/f -- pytest",
            "doppler run -p ../bad -- pytest",
            "doppler run -c ../bad -- pytest",
            "doppler run --help -- pytest",
            // Options after NAME=VALUE fail closed (only `--` ends assignments).
            "env FOO=1 -u HOME cargo test",
            "env FOO=1 -i cargo test",
            "env -S 'cargo test'",
            "env -C /tmp cargo test",
            "env --unknown cargo test",
            "env FOO=1 ''",
            // Validated `nice`, `timeout`, `stdbuf` fail closed identically in `effective`.
            "nice --help cat",
            "nice -x cargo test",
            "nice -n bad cargo test",
            "nice ''",
            "timeout --unknown 60 cargo test",
            "timeout -s -bad 60 cargo test",
            "timeout 60 ''",
            "stdbuf cargo test",
            "stdbuf -z cargo test",
            "stdbuf -oX cargo test",
            // Empty command targets after runners fail closed.
            "uv run -- ''",
            "mise exec -- ''",
            "direnv exec . ''",
            "pdm run -- ''",
            "pixi run -- ''",
            "volta run -- ''",
            "fnm exec -- ''",
        ] {
            assert_eq!(hook_effective_words(rejected), None, "hook: {rejected}");
            assert_eq!(effective_words(rejected), None, "effective: {rejected}");
        }

        // `effective`-only wrapper edge cases: no panics on missing git option values,
        // strict `nohup`/`command`/`time` option parsing, and `bash` script/option traps.
        assert_eq!(effective(&["git", "-C"]), None);
        assert_eq!(effective(&["git", "-c"]), None);
        assert_eq!(effective(&["git", "--git-dir"]), None);
        assert_eq!(effective(&["git", "--work-tree"]), None);
        assert_eq!(effective_words("nohup -p cat f"), None);
        assert_eq!(effective_words("nohup -- cat f").unwrap(), ["cat", "f"]);
        assert_eq!(
            effective_words("command -p -- cat f").unwrap(),
            ["cat", "f"]
        );
        assert_eq!(effective_words("time -p -- cat f").unwrap(), ["cat", "f"]);
        assert_eq!(effective_words("command -p -v cat"), None);
        assert_eq!(effective_words("time -p -v cat"), None);
        assert_eq!(effective_words("bash script.sh -c 'cat f'"), None);
        assert_eq!(effective_words("bash -o -c 'cat f'"), None);
        assert_eq!(effective_words("bash -c 'echo `id`'"), None);
        assert_eq!(effective(&["bash", "-c", "cargo test\nrm -rf /"]), None);
        assert_eq!(
            effective_words("bash -o errexit -c 'cat f'").unwrap(),
            ["cat", "f"]
        );

        // Non-`run` subcommands and relative paths stay untouched.
        for untouched in [
            "dotenvx get FOO",
            "doppler secrets",
            "./dotenvx run -- pytest",
            "./doppler run -- pytest",
        ] {
            let words = shlex::split(untouched).unwrap();
            assert_eq!(hook_effective_words(untouched), Some(words), "{untouched}");
        }
    }

    #[test]
    fn mise_asdf_and_volta_wrappers_route_safe_commands_reject_mutations_and_never_auto_approve() {
        // 1. Validated `mise exec`/`mise x` flags (`-q`/`--quiet`, local `-C`/`--cd`),
        //    `asdf exec`, and `volta run` unwrap identically in `hook_effective` and `effective`,
        //    always mark `runner_unapprovable`, and never pass `filters::approvable`.
        for (command, expected, expected_label) in [
            (
                "mise exec -- cargo test",
                &["cargo", "test"][..],
                "cargo test",
            ),
            (
                "mise exec -q -- cargo audit",
                &["cargo", "audit"][..],
                "cargo audit",
            ),
            (
                "mise exec --quiet -C packages/api -- pytest -q",
                &["pytest", "-q"][..],
                "pytest",
            ),
            ("mise x --cd=apps/web -- jest", &["jest"][..], "jest"),
            (
                "mise x --cd packages/core -- cargo deny check",
                &["cargo", "deny", "check"][..],
                "cargo deny",
            ),
            (
                "timeout 60 mise exec -q -- cargo test",
                &["cargo", "test"][..],
                "cargo test",
            ),
            (
                "env NO_COLOR=1 asdf exec pytest -q",
                &["pytest", "-q"][..],
                "pytest",
            ),
            (
                "asdf exec cargo audit",
                &["cargo", "audit"][..],
                "cargo audit",
            ),
            (
                "asdf exec kubectl get events",
                &["kubectl", "get", "events"][..],
                "kubectl get",
            ),
            (
                "volta run --node 20 --quiet -- vitest run",
                &["vitest", "run"][..],
                "vitest run",
            ),
            (
                "volta run --node=20.18.0 --npm=10 --bundled-npm -- npm audit",
                &["npm", "audit"][..],
                "npm audit",
            ),
            (
                "timeout 30 volta run --node 20 --no-yarn jest",
                &["jest"][..],
                "jest",
            ),
        ] {
            let words = shlex::split(command).unwrap();
            let refs: Vec<&str> = words.iter().map(String::as_str).collect();
            let detail = super::hook_effective_detail(&refs).expect(command);
            assert_eq!(detail.words, expected, "{command}");
            assert!(detail.runner_unapprovable, "{command}");
            assert!(
                !crate::filters::approvable(&refs),
                "never auto-approve: {command}"
            );
            assert_eq!(effective_words(command).unwrap(), expected, "{command}");
            assert_eq!(
                crate::filters::tool_label_words(&refs),
                expected_label,
                "{command}"
            );
            assert!(
                crate::known::routes(&refs)
                    || crate::filters::legacy_hook(&refs)
                    || crate::filters::profile(&refs).is_some(),
                "expected wrapped command to route: {command}"
            );
        }

        // 2. Unsafe `mise` / `asdf` / `volta` wrapper options fail closed in BOTH
        //    `hook_effective` and `effective`.
        for rejected in [
            "mise exec python@3.12 -- pytest",
            "mise x node@20 -- npm test",
            "mise exec -q python@3.12 -- pytest",
            "mise exec -C /tmp -- pytest",
            "mise exec -C ../outside -- pytest",
            "mise x --cd /etc -- cargo test",
            "mise x --cd=../outside -- cargo test",
            "mise x --cd ~/project -- cargo test",
            "mise exec -E prod -- cargo test",
            "mise exec --env prod -- cargo test",
            "mise exec --help -- cargo test",
            "mise exec cargo test",
            "mise x pytest",
            "mise exec -q --",
            "mise exec -- -v cargo test",
            "asdf exec",
            "asdf exec -- cargo test",
            "asdf exec --help",
            "asdf exec ./local-script.sh",
            "asdf exec /usr/bin/cargo test",
            "volta run",
            "volta run --env NODE_OPTIONS=--require=x.js jest",
            "volta run --env=PATH=/tmp jest",
            "volta run --node ../20 jest",
            "volta run --node /tmp/node jest",
            "volta run --unknown jest",
            "volta run --help",
            "volta run -- -v",
        ] {
            assert_eq!(hook_effective_words(rejected), None, "hook: {rejected}");
            assert_eq!(effective_words(rejected), None, "effective: {rejected}");
        }

        // 3. Mutating, remote, or arbitrary commands behind `mise exec --`, `mise x --`,
        //    `asdf exec`, or `volta run` MUST NEVER route and MUST NEVER auto-approve.
        for blocked in [
            "mise exec -- terraform apply",
            "mise exec -- kubectl delete pod web",
            "mise exec -- git push origin main",
            "mise exec -- cargo audit fix",
            "mise exec -- cargo audit fetch",
            "mise x -- npm publish",
            "mise x -q -- rm -rf /tmp/x",
            "asdf exec terraform apply",
            "asdf exec kubectl delete pod web",
            "asdf exec cargo audit fix",
            "asdf exec git push",
            "asdf exec rm -rf /tmp/x",
            "volta run --node 20 npm publish",
            "volta run --node 20 npm audit fix",
            "volta run --node 20 rm -rf dist",
        ] {
            let words = shlex::split(blocked).unwrap();
            let refs: Vec<&str> = words.iter().map(String::as_str).collect();
            assert!(!crate::known::routes(&refs), "must not route: {blocked}");
            assert!(
                !crate::filters::legacy_hook(&refs),
                "must not legacy_hook: {blocked}"
            );
            assert_eq!(
                crate::filters::profile(&refs),
                None,
                "must not profile: {blocked}"
            );
            assert!(
                !crate::filters::approvable(&refs),
                "must not approve: {blocked}"
            );
        }
    }
}
