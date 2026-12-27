//! Find shell commands that agents ran in this workspace without Justless.
//!
//! Scans local session transcripts read-only across Claude Code, Codex
//! ([`crate::rollouts`]), Antigravity CLI ([`crate::agy_sessions`]), Gemini CLI,
//! OpenCode, Cursor, Cline, and Roo Code when present. Only command labels such
//! as `cargo test` and byte counts are reported — never full command lines,
//! arguments, secrets, or raw output text.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use justless_core::workspace::Workspace;
use justless_hooks::agents::Agent;
use justless_hooks::rewrite::Exclusions;
use justless_state::history::{estimated_tokens, human_bytes, now_ms, utc_date};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    ThroughJustless,
    SupportedNotRouted,
    /// A supported command that the Claude Code hook leaves as written under the
    /// current permission rules and the session's mode.
    LeftByPermissions,
    /// A supported command that the Claude Code hook leaves as written because its
    /// session ran in `auto` mode, which refuses a call whose input a hook changed.
    LeftInAutoMode,
    /// A supported command that the project's `exclude_commands` keeps from the
    /// hooks, or for Claude Code a supported tool in a pass-through form or a
    /// read, which it keeps from the post-run hook.
    Excluded,
    /// A command the Claude Code post-run hook would compact after it ran: a
    /// read, a read list, a supported tool in a pass-through form over the
    /// context budget, or an unsupported command over its floor.
    CompactedAfterRunning,
    /// A supported tool in a form the hooks pass through whole, such as a pipe,
    /// or a read the post-run hook keeps whole because it is small.
    PassedThrough,
    NotSupported,
}

impl Route {
    fn title(self) -> &'static str {
        match self {
            Self::ThroughJustless => "Through Justless",
            Self::SupportedNotRouted => "Supported, not routed",
            Self::LeftByPermissions => "Supported, left to Claude Code's permission rules",
            Self::LeftInAutoMode => "Supported, left as written in auto mode",
            Self::Excluded => "Supported, excluded by exclude_commands",
            Self::CompactedAfterRunning => "Compacted after running",
            Self::PassedThrough => "Supported, passed through whole",
            Self::NotSupported => "Not supported yet",
        }
    }

    /// How a hook that routes a command when `routes` says so treats a command
    /// that did not go through Justless, under the project's `exclude_commands`:
    /// `SupportedNotRouted` when it would route it now. With `post_run`, the
    /// client's post-run hook compacts the forms the command hook passes through,
    /// unless an entry names them.
    pub fn unrouted(
        command: &str,
        label: &str,
        exclusions: &Exclusions,
        post_run: bool,
        routes: impl Fn(&str, &Exclusions) -> bool,
    ) -> Self {
        if command_disables_justless(command) {
            return Self::Excluded;
        }
        let none = Exclusions::default();
        if routes(command, exclusions) {
            Self::SupportedNotRouted
        } else if routes(command, &none) {
            Self::Excluded
        } else if !routes(label, &none)
            && !has_routable_segment(command, &routes)
            && !has_supported_tool_prefix(command, &routes)
        {
            Self::NotSupported
        } else if post_run && excluded_stage(exclusions, command) {
            Self::Excluded
        } else {
            Self::PassedThrough
        }
    }
}

fn is_shell_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn disables_justless_assignment(word: &str) -> bool {
    word.strip_prefix("JUSTLESS_DISABLE=")
        .is_some_and(|value| !value.is_empty() && value != "0")
}

/// Whether `command` explicitly disables Justless via a leading
/// `JUSTLESS_DISABLE=<non-empty, non-0>` assignment, `export`, or wrapper
/// (`env`, `time`, `nohup`, `command`, `nice`, `timeout`) in any top-level
/// shell stage. Commands that merely mention `JUSTLESS_DISABLE=1` as a data
/// argument (such as `rg 'JUSTLESS_DISABLE=1' src`) or set `JUSTLESS_DISABLE=0`
/// return `false`.
fn words_disable_justless(words: &[String], depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let mut rest: &[String] = words;
    loop {
        let Some(first) = rest.first() else {
            return false;
        };
        if disables_justless_assignment(first) {
            return true;
        }
        rest = match first.as_str() {
            word if is_shell_assignment(word) => &rest[1..],
            "env" => {
                let mut i = 1;
                while let Some(arg) = rest.get(i) {
                    if arg == "--" {
                        i += 1;
                        break;
                    } else if matches!(arg.as_str(), "-S" | "--split-string") {
                        if let Some(spec) = rest.get(i + 1)
                            && let Some(mut split) = shlex::split(spec)
                        {
                            split.extend(rest.get(i + 2..).unwrap_or(&[]).iter().cloned());
                            if words_disable_justless(&split, depth + 1) {
                                return true;
                            }
                        }
                        i += 2;
                    } else if let Some(spec) = arg
                        .strip_prefix("--split-string=")
                        .or_else(|| arg.strip_prefix("-S").filter(|s| !s.is_empty()))
                    {
                        if let Some(mut split) = shlex::split(spec) {
                            split.extend(rest.get(i + 1..).unwrap_or(&[]).iter().cloned());
                            if words_disable_justless(&split, depth + 1) {
                                return true;
                            }
                        }
                        i += 1;
                    } else if matches!(
                        arg.as_str(),
                        "-u" | "--unset" | "-C" | "--chdir" | "-a" | "--argv0"
                    ) {
                        i += 2;
                    } else if arg.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                rest.get(i..).unwrap_or(&[])
            }
            "export" | "time" | "nohup" => &rest[1..],
            "command" if rest.get(1).is_some_and(|w| !w.starts_with('-')) => &rest[1..],
            "nice" => match rest.get(1).map(String::as_str) {
                Some("-n") => rest.get(3..).unwrap_or(&[]),
                Some(w) if w.starts_with('-') => rest.get(2..).unwrap_or(&[]),
                _ => &rest[1..],
            },
            "sudo" | "doas" => {
                let mut i = 1;
                while let Some(arg) = rest.get(i) {
                    if arg == "--" {
                        i += 1;
                        break;
                    } else if matches!(
                        arg.as_str(),
                        "-u" | "-g"
                            | "-h"
                            | "-p"
                            | "-C"
                            | "-D"
                            | "--user"
                            | "--group"
                            | "--host"
                            | "--prompt"
                            | "--chdir"
                            | "--close-from"
                    ) {
                        i += 2;
                    } else if arg.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                rest.get(i..).unwrap_or(&[])
            }
            "timeout" => {
                let mut i = 1;
                while let Some(option) = rest.get(i).filter(|w| w.starts_with('-')) {
                    i += if matches!(option.as_str(), "-s" | "--signal" | "-k" | "--kill-after") {
                        2
                    } else {
                        1
                    };
                }
                rest.get(i + 1..).unwrap_or(&[])
            }
            _ => return false,
        };
    }
}

pub fn command_disables_justless(command: &str) -> bool {
    if !command.contains("JUSTLESS_DISABLE=") {
        return false;
    }
    split_shell_stages(command).into_iter().any(|stage| {
        // Subshells and brace groups: `(JUSTLESS_DISABLE=1 git status)`, `{ ...; }`.
        let stage = stage.trim_start_matches(|c: char| c == '(' || c == '{' || c.is_whitespace());
        let Some(words) = shlex::split(stage) else {
            return false;
        };
        words_disable_justless(&words, 0)
    })
}

/// Split `command` into trimmed top-level stages on `\n`, `;`, `&&`, `||`, `|&`,
/// `|`, and `&` outside single/double quotes and backslash escapes, keeping fd
/// duplications like `2>&1` attached to their stage so single-quoted regexes
/// (`'foo|bar'`) and merged pipes (`cmd 2>&1 | head`) stay intact.
fn split_shell_stages(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut stages = Vec::new();
    let mut start = 0;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(b'\'') => {
                if b == b'\'' {
                    quote = None;
                }
                i += 1;
            }
            Some(b'"') => {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else {
                    if b == b'"' {
                        quote = None;
                    }
                    i += 1;
                }
            }
            Some(_) => i += 1,
            None => match b {
                b'\\' if i + 1 < bytes.len() => i += 2,
                b'\'' | b'"' => {
                    quote = Some(b);
                    i += 1;
                }
                // A comment runs to the end of the line and holds no stages.
                b'#' if i == 0
                    || bytes[i - 1].is_ascii_whitespace()
                    || b";&|(".contains(&bytes[i - 1]) =>
                {
                    let part = command[start..i].trim();
                    if !part.is_empty() {
                        stages.push(part);
                    }
                    i = bytes[i..]
                        .iter()
                        .position(|&c| c == b'\n')
                        .map_or(bytes.len(), |p| i + p);
                    start = i;
                }
                // Keep fd duplications (`2>&1`, `1>&2`) inside the current stage.
                b'>' if bytes.get(i + 1) == Some(&b'&')
                    && bytes.get(i + 2).is_some_and(u8::is_ascii_digit) =>
                {
                    i += 3;
                }
                b'\n' | b';' => {
                    let part = command[start..i].trim();
                    if !part.is_empty() {
                        stages.push(part);
                    }
                    i += 1;
                    start = i;
                }
                b'&' | b'|' => {
                    let part = command[start..i].trim();
                    if !part.is_empty() {
                        stages.push(part);
                    }
                    if bytes.get(i + 1) == Some(&b)
                        || (b == b'|' && bytes.get(i + 1) == Some(&b'&'))
                    {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    start = i;
                }
                _ => i += 1,
            },
        }
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        stages.push(tail);
    }
    stages
}

/// Whether any top-level segment of `command` would be routed on its own. This
/// keeps chains such as `cargo fmt --all -- --check && python3 x.py`,
/// `ls -la | grep foo`, or `rg 'foo|bar' src | wc -l` in `PassedThrough` when
/// the bare command label alone (`cargo fmt`, `ls`, `rg`) is not routed.
fn has_routable_segment(command: &str, routes: &impl Fn(&str, &Exclusions) -> bool) -> bool {
    let none = Exclusions::default();
    split_shell_stages(command)
        .into_iter()
        .any(|part| routes(part, &none))
}

/// Allowlisted Kubernetes resource nouns kept as a third word of `kubectl get …`
/// / `oc get …` labels without ever exposing arbitrary names, namespaces or secrets.
const DISCOVER_KUBECTL_RESOURCES: &[&str] = &[
    "pods",
    "po",
    "deployments",
    "deploy",
    "statefulsets",
    "sts",
    "daemonsets",
    "ds",
    "replicasets",
    "rs",
    "jobs",
    "nodes",
    "no",
    "events",
    "event",
    "ev",
    "svc",
    "services",
    "ing",
    "ingresses",
    "pvc",
    "pvcs",
    "cj",
    "cronjobs",
];

fn skip_kubectl_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(
            arg,
            "-n" | "--namespace" | "--context" | "--kubeconfig" | "--cluster"
        ) && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else if matches!(arg, "--insecure-skip-tls-verify")
            || arg.starts_with("--namespace=")
            || arg.starts_with("--context=")
            || arg.starts_with("--kubeconfig=")
            || arg.starts_with("--cluster=")
        {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn skip_gh_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(arg, "-R" | "--repo" | "--hostname")
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else if arg.starts_with("--repo=")
            || arg.starts_with("--hostname=")
            || (arg.starts_with("-R") && arg.len() > 2)
        {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn skip_git_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    loop {
        let stripped = justless_shell::filters::git_display_subcommand(rest);
        rest = stripped;
        match rest {
            ["-C", dir, tail @ ..] if !dir.is_empty() && !dir.starts_with('-') => rest = tail,
            [flag, tail @ ..] if flag.starts_with("-C") && flag.len() > 2 => rest = tail,
            _ => return rest,
        }
    }
}

fn skip_cargo_flags<'a, 'b>(args: &'a [&'b str]) -> &'a [&'b str] {
    let mut rest = justless_shell::filters::cargo_args(args);
    loop {
        match rest {
            [
                "-q" | "--quiet" | "-v" | "-vv" | "--verbose" | "--locked" | "--frozen"
                | "--offline",
                tail @ ..,
            ] => rest = tail,
            ["--color", when, tail @ ..] if matches!(*when, "auto" | "always" | "never") => {
                rest = tail;
            }
            [flag, tail @ ..]
                if matches!(*flag, "--color=auto" | "--color=always" | "--color=never") =>
            {
                rest = tail;
            }
            ["-Z", value, tail @ ..] if !value.is_empty() && !value.starts_with('-') => {
                rest = tail;
            }
            [flag, tail @ ..] if flag.starts_with("-Z") && flag.len() > 2 => rest = tail,
            _ => return rest,
        }
    }
}

fn skip_docker_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(arg, "-H" | "--host" | "--context" | "-c" | "--config")
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else if matches!(arg, "-D" | "--debug")
            || arg.starts_with("--host=")
            || arg.starts_with("--context=")
            || arg.starts_with("--config=")
        {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn skip_poetry_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(
            arg,
            "--no-ansi"
                | "--ansi"
                | "-n"
                | "--no-interaction"
                | "-q"
                | "--quiet"
                | "-v"
                | "-vv"
                | "-vvv"
                | "--verbose"
                | "--no-plugins"
                | "--no-cache"
        ) || arg.starts_with("--directory=")
        {
            rest = tail;
        } else if matches!(arg, "-C" | "--directory")
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else {
            break;
        }
    }
    rest
}

fn skip_composer_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(
            arg,
            "--no-ansi"
                | "--ansi"
                | "-n"
                | "--no-interaction"
                | "-q"
                | "--quiet"
                | "-v"
                | "-vv"
                | "-vvv"
                | "--verbose"
                | "--no-plugins"
                | "--no-scripts"
                | "--no-cache"
                | "--profile"
        ) || arg.starts_with("--working-dir=")
        {
            rest = tail;
        } else if matches!(arg, "-d" | "--working-dir")
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else {
            break;
        }
    }
    rest
}

fn has_tree_flag(tail: &[&str]) -> bool {
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i];
        if arg == "--" {
            break;
        }
        if matches!(arg, "--tree" | "-t") {
            return true;
        }
        if matches!(
            arg,
            "-C" | "--directory"
                | "-d"
                | "--working-dir"
                | "-f"
                | "--format"
                | "--only"
                | "--with"
                | "--without"
        ) {
            i += 2;
            continue;
        }
        if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| s.len() > 1 && !s.starts_with('-'))
        {
            for ch in cluster.chars() {
                if ch == 't' {
                    return true;
                }
                if matches!(ch, 'C' | 'd' | 'f') {
                    break;
                }
            }
        }
        i += 1;
    }
    false
}

fn cargo_deny_has_check(tail: &[&str]) -> bool {
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i];
        if arg == "--" {
            break;
        }
        if matches!(
            arg,
            "-f" | "--format"
                | "-L"
                | "--log-level"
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
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return arg == "check";
    }
    false
}

fn swift_package_is_show_deps(tail: &[&str]) -> bool {
    let mut rest = tail;
    while let Some((&arg, next)) = rest.split_first() {
        if arg == "show-dependencies" {
            return true;
        }
        if matches!(
            arg,
            "-v" | "--verbose" | "--very-verbose" | "-q" | "--quiet" | "--disable-sandbox"
        ) || arg.starts_with("--package-path=")
            || arg.starts_with("--scratch-path=")
            || arg.starts_with("--build-path=")
        {
            rest = next;
        } else if matches!(arg, "--package-path" | "--scratch-path" | "--build-path")
            && next.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &next[1..];
        } else {
            return false;
        }
    }
    false
}

fn skip_bazel_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(
            arg,
            "--batch"
                | "--noworkspace_rc"
                | "--nohome_rc"
                | "--nosystem_rc"
                | "--ignore_all_rc_files"
        ) || arg.starts_with("--output_base=")
            || arg.starts_with("--output_user_root=")
            || arg.starts_with("--bazelrc=")
        {
            rest = tail;
        } else if matches!(arg, "--output_base" | "--output_user_root" | "--bazelrc")
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else {
            break;
        }
    }
    rest
}

fn skip_helm_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(arg, "-n" | "--namespace" | "--kube-context")
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else if arg.starts_with("--namespace=") || arg.starts_with("--kube-context=") {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn skip_trivy_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(arg, "-c" | "--config" | "--cache-dir" | "--timeout")
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else if matches!(
            arg,
            "-q" | "--quiet" | "-d" | "--debug" | "--no-progress" | "--insecure"
        ) || arg.starts_with("--config=")
            || arg.starts_with("--cache-dir=")
            || arg.starts_with("--timeout=")
        {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn skip_terraform_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(arg, "-chdir" | "--terragrunt-working-dir" | "--working-dir")
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else if arg.starts_with("-chdir=")
            || arg.starts_with("--terragrunt-working-dir=")
            || arg.starts_with("--working-dir=")
        {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn skip_gcloud_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if matches!(
            arg,
            "--project"
                | "--configuration"
                | "--account"
                | "--impersonate-service-account"
                | "--billing-project"
                | "--verbosity"
                | "--zone"
                | "--region"
                | "--location"
        ) && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            rest = &tail[1..];
        } else if matches!(arg, "-q" | "--quiet")
            || arg.starts_with("--project=")
            || arg.starts_with("--configuration=")
            || arg.starts_with("--account=")
            || arg.starts_with("--impersonate-service-account=")
            || arg.starts_with("--billing-project=")
            || arg.starts_with("--verbosity=")
            || arg.starts_with("--zone=")
            || arg.starts_with("--region=")
            || arg.starts_with("--location=")
        {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn skip_az_flags<'a, 'b>(mut rest: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&arg, tail)) = rest.split_first() {
        if arg == "--subscription" && tail.first().is_some_and(|v| !v.starts_with('-')) {
            rest = &tail[1..];
        } else if matches!(arg, "--only-show-errors" | "--no-wait")
            || arg.starts_with("--subscription=")
        {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

/// Strictly allowlisted command family label for a single unwrapped shell stage
/// covering Waves 10–31 multi-word, dotted, and flag-preceded CLIs without ever
/// exposing arguments, paths, namespaces, container names, or secrets.
pub(crate) fn refine_stage_label(words: &[&str]) -> Option<String> {
    let unwrapped = justless_shell::wrappers::effective(words);
    let effective: Vec<&str> = match &unwrapped {
        Some(inner) => inner.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = justless_shell::filters::unwrap_tool(&effective);
    let (&raw_program, rest) = tool.split_first()?;
    let program = Path::new(raw_program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw_program);
    let program = if program == "composer.phar" {
        "composer"
    } else {
        program
    };
    match program {
        "python" | "python3" => match rest {
            ["-m", module @ ("pytest" | "unittest"), ..] => Some(format!("{program} -m {module}")),
            _ => None,
        },
        "bazel" | "bazelisk" => match skip_bazel_flags(rest) {
            [sub @ ("test" | "build"), ..] => Some(format!("{program} {sub}")),
            _ => None,
        },
        "rails" => match rest {
            [sub, ..] if *sub == "test" || sub.starts_with("test:") => Some("rails test".into()),
            _ => None,
        },
        "rake" => match rest {
            [sub, ..] if *sub == "test" || sub.starts_with("test:") => Some("rake test".into()),
            _ => None,
        },
        "zig" => match rest {
            ["build", "test", ..] => Some("zig build test".into()),
            ["build", ..] => Some("zig build".into()),
            ["test", ..] => Some("zig test".into()),
            _ => None,
        },
        "semgrep" => match rest {
            [
                sub @ ("scan" | "ci" | "login" | "logout" | "publish" | "lsp" | "show" | "test"
                | "validate" | "mcp"),
                ..,
            ] => Some(format!("semgrep {sub}")),
            _ => None,
        },
        "helm" => match skip_helm_flags(rest) {
            [
                sub @ ("lint" | "list" | "status" | "history" | "template" | "get" | "dependency"
                | "dep"),
                ..,
            ] => Some(format!("helm {sub}")),
            _ => None,
        },
        "cargo" => match skip_cargo_flags(rest) {
            ["deny", tail @ ..] if cargo_deny_has_check(tail) => Some("cargo deny check".into()),
            ["deny", ..] => Some("cargo deny".into()),
            [sub, ..]
                if sub.starts_with(|c: char| c.is_ascii_lowercase())
                    && sub.chars().all(|c| c.is_ascii_lowercase() || c == '-') =>
            {
                Some(format!("cargo {sub}"))
            }
            _ => None,
        },
        "cargo-deny" => {
            if cargo_deny_has_check(rest) {
                Some("cargo-deny check".into())
            } else {
                Some("cargo-deny".into())
            }
        }
        "gh" => match skip_gh_flags(rest) {
            [sub @ ("pr" | "issue" | "run"), "list" | "ls", ..] => Some(format!("gh {sub} list")),
            [sub @ ("pr" | "issue" | "run"), ..] => Some(format!("gh {sub}")),
            _ => None,
        },
        "poetry" => match skip_poetry_flags(rest) {
            ["show", tail @ ..] if has_tree_flag(tail) => Some("poetry show --tree".into()),
            ["show", ..] => Some("poetry show".into()),
            [sub @ ("install" | "lock" | "update"), ..] => Some(format!("poetry {sub}")),
            _ => None,
        },
        "composer" => match skip_composer_flags(rest) {
            ["show", tail @ ..] if has_tree_flag(tail) => Some("composer show --tree".into()),
            ["show", ..] => Some("composer show".into()),
            [sub @ ("install" | "update" | "require"), ..] => Some(format!("composer {sub}")),
            _ => None,
        },
        "mix" => match rest {
            [sub @ ("deps.tree" | "deps.get"), ..] => Some(format!("mix {sub}")),
            _ => None,
        },
        "swift" => match rest {
            ["package", tail @ ..] if swift_package_is_show_deps(tail) => {
                Some("swift package show-dependencies".into())
            }
            _ => None,
        },
        "dotnet" => match rest {
            ["list", "package", ..] => Some("dotnet list package".into()),
            ["list", proj, "package", ..] if !proj.starts_with('-') => {
                Some("dotnet list package".into())
            }
            _ => None,
        },
        "kubectl" | "oc" => match skip_kubectl_flags(rest) {
            ["get", resource, ..] if DISCOVER_KUBECTL_RESOURCES.contains(resource) => {
                Some(format!("{program} get {resource}"))
            }
            ["get", ..] => Some(format!("{program} get")),
            ["top", ..] => Some(format!("{program} top")),
            ["rollout", sub @ ("history" | "status"), ..] => {
                Some(format!("{program} rollout {sub}"))
            }
            [
                sub @ ("describe" | "diff" | "events" | "logs" | "rollout" | "status"),
                ..,
            ] => Some(format!("{program} {sub}")),
            _ => None,
        },
        "pip-audit" => Some("pip-audit".into()),
        "bundle-audit" | "bundler-audit" => Some("bundle-audit".into()),
        "bundle" | "bundler" => match rest {
            ["audit", ..] => Some("bundle audit".into()),
            _ => None,
        },
        "trivy" => match skip_trivy_flags(rest) {
            [sub @ ("fs" | "config" | "repo"), ..] => Some(format!("trivy {sub}")),
            _ => None,
        },
        "checkov" => Some("checkov".into()),
        "detekt" => Some("detekt".into()),
        "gitleaks" => match rest {
            [sub @ ("detect" | "protect"), ..] => Some(format!("gitleaks {sub}")),
            _ => None,
        },
        "oxlint" => Some("oxlint".into()),
        "terraform" | "tofu" => match skip_terraform_flags(rest) {
            ["state", "list", ..] => Some(format!("{program} state list")),
            [sub @ ("validate" | "plan" | "init" | "fmt"), ..] => Some(format!("{program} {sub}")),
            _ => None,
        },
        "terragrunt" => match skip_terraform_flags(rest) {
            ["run-all", sub @ ("plan" | "validate" | "init"), ..] => {
                Some(format!("terragrunt run-all {sub}"))
            }
            ["state", "list", ..] => Some("terragrunt state list".into()),
            [sub @ ("validate" | "plan" | "init" | "hclfmt"), ..] => {
                Some(format!("terragrunt {sub}"))
            }
            _ => None,
        },
        "gcloud" => match skip_gcloud_flags(rest) {
            [
                sub @ ("run" | "sql" | "compute" | "container" | "redis" | "functions" | "builds"
                | "projects"),
                ..,
            ] => Some(format!("gcloud {sub}")),
            _ => None,
        },
        "az" => match skip_az_flags(rest) {
            [
                sub @ ("aks" | "webapp" | "vm" | "functionapp" | "containerapp" | "container"
                | "group" | "resource" | "network"),
                ..,
            ] => Some(format!("az {sub}")),
            _ => None,
        },
        "docker" | "podman" => match skip_docker_flags(rest) {
            ["stats", ..] | ["container", "stats", ..] => Some(format!("{program} stats")),
            ["compose", compose_rest @ ..] => {
                if let Some([sub, ..]) = justless_shell::filters::compose_subcommand(compose_rest)
                    && matches!(
                        *sub,
                        "build"
                            | "config"
                            | "down"
                            | "exec"
                            | "images"
                            | "logs"
                            | "ls"
                            | "ps"
                            | "pull"
                            | "restart"
                            | "run"
                            | "start"
                            | "stop"
                            | "up"
                    )
                {
                    Some(format!("{program} compose {sub}"))
                } else {
                    None
                }
            }
            _ => None,
        },
        "git" => match skip_git_flags(rest) {
            ["worktree", "list", ..] => Some("git worktree list".into()),
            ["submodule", "status", ..] => Some("git submodule status".into()),
            ["stash", "list", ..] => Some("git stash list".into()),
            [
                sub @ ("diff" | "show" | "status" | "log" | "branch" | "tag" | "reflog" | "blame"
                | "grep" | "worktree" | "submodule"),
                ..,
            ] => Some(format!("git {sub}")),
            _ => None,
        },
        _ => None,
    }
}

/// Whether any top-level stage starts with a multi-word supported command prefix
/// (such as `kubectl get events`, `kubectl get svc`, `python3 -m unittest`,
/// `docker compose ps`, `podman image ls`, `cargo deny check`, `mix deps.tree`,
/// `poetry show --tree`, `composer show --tree`, `swift package show-dependencies`,
/// `dotnet list package`, `docker stats --no-stream`, `git worktree list`, or
/// `gh pr list`) behind optional assignments and wrappers (`timeout`, `nice`,
/// `stdbuf`, `env`). Keeps watch modes, streaming forms, and machine formats
/// (`-w`, `-o yaml`, `--format json`, `--porcelain`) in `PassedThrough` instead
/// of `NotSupported`, while leaving unsupported commands like `kubectl get
/// secrets`, `poetry show`, `git worktree add`, `syft`, and `grype` in
/// `NotSupported`.
fn has_supported_tool_prefix(command: &str, routes: &impl Fn(&str, &Exclusions) -> bool) -> bool {
    let none = Exclusions::default();
    let is_subword = |word: &str| {
        word.starts_with(|c: char| c.is_ascii_lowercase())
            && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
    };
    split_shell_stages(command).into_iter().any(|stage| {
        let text = justless_shell::shell_form::parse(stage)
            .and_then(|form| stage.get(form.command))
            .unwrap_or(stage);
        let Some(words) = shlex::split(text) else {
            return false;
        };
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        let unwrapped = justless_shell::wrappers::effective(&refs);
        let effective: Vec<&str> = match &unwrapped {
            Some(inner) => inner.iter().map(String::as_str).collect(),
            None => refs.clone(),
        };
        let tool = justless_shell::filters::unwrap_tool(&effective);
        let Some((&raw_program, rest)) = tool.split_first() else {
            return false;
        };
        let program = Path::new(raw_program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(raw_program);
        let mut candidates: Vec<String> = Vec::new();
        if let Some(refined) = refine_stage_label(&refs) {
            if refined == "docker stats" {
                candidates.push("docker stats --no-stream".into());
            } else if refined == "podman stats" {
                candidates.push("podman stats --no-stream".into());
            } else {
                candidates.push(refined);
            }
        }
        if matches!(program, "python" | "python3")
            && let ["-m", module, ..] = rest
            && is_subword(module)
        {
            candidates.push(format!("{program} -m {module}"));
        }
        let normalized_rest = match program {
            "git" => skip_git_flags(rest),
            "cargo" => skip_cargo_flags(rest),
            "kubectl" | "oc" => skip_kubectl_flags(rest),
            "docker" | "podman" => skip_docker_flags(rest),
            "helm" => skip_helm_flags(rest),
            "bazel" | "bazelisk" => skip_bazel_flags(rest),
            "trivy" => skip_trivy_flags(rest),
            "terraform" | "tofu" | "terragrunt" => skip_terraform_flags(rest),
            "gcloud" => skip_gcloud_flags(rest),
            "az" => skip_az_flags(rest),
            "gh" => skip_gh_flags(rest),
            _ => rest,
        };
        if let [a, b, c, ..] = normalized_rest
            && is_subword(a)
            && is_subword(b)
            && is_subword(c)
        {
            candidates.push(format!("{program} {a} {b} {c}"));
        }
        if let [a, b, ..] = normalized_rest
            && is_subword(a)
            && is_subword(b)
        {
            candidates.push(format!("{program} {a} {b}"));
        }
        if let [a, ..] = normalized_rest
            && is_subword(a)
        {
            candidates.push(format!("{program} {a}"));
        }
        candidates.into_iter().any(|prefix| routes(&prefix, &none))
    })
}

/// Whether an entry names the line, a command in it, or a command of a pipe
/// after its assignments and wrappers such as `env` or `timeout`, as the post-run
/// hook checks it.
fn excluded_stage(exclusions: &Exclusions, command: &str) -> bool {
    exclusions.any(command).is_some()
        || split_shell_stages(command).into_iter().any(|stage| {
            let text = justless_shell::shell_form::parse(stage)
                .and_then(|form| stage.get(form.command))
                .unwrap_or(stage);
            let words = shlex::split(text).unwrap_or_default();
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            justless_shell::wrappers::effective(&words)
                .is_some_and(|words| exclusions.matching(&words.join(" ")).is_some())
        })
}

/// What the Claude Code post-run hook would make of a result that the command hook
/// leaves as `route`, with the hook's own parsers and limits: compacted, kept
/// whole as a handled command, or left as `route`. `rules` holds the project's exclusions,
/// context budget and `read_outline_lines`, and is `None` while the settings fail to load, when the
/// hook leaves every result. `entry` is the transcript line holding `part`, and
/// `root` the workspace root.
fn after_running(
    route: Route,
    command: &str,
    entry: &Value,
    part: &Value,
    rules: Option<&(Exclusions, (usize, u64))>,
    root: &Path,
) -> Route {
    let Some((exclusions, budget)) = rules else {
        return route;
    };
    // A failed command fires PostToolUseFailure, which cannot rewrite a result.
    if !matches!(
        route,
        Route::LeftByPermissions
            | Route::LeftInAutoMode
            | Route::PassedThrough
            | Route::NotSupported
    ) || part["is_error"] == true
    {
        return route;
    }
    // Claude Code records the tool's own result beside the message; it is the
    // hook's input, but names one result only when the line holds one.
    let results = entry["message"]["content"].as_array().map_or(0, |parts| {
        parts.iter().filter(|p| p["type"] == "tool_result").count()
    });
    let response = if results == 1 && entry["toolUseResult"].is_object() {
        &entry["toolUseResult"]
    } else {
        &Value::Null
    };
    if response["interrupted"] == true
        || response["isImage"] == true
        || ["backgroundTaskId", "timedOutAfterMs", "structuredContent"]
            .iter()
            .any(|key| !response[*key].is_null())
    {
        return route;
    }
    let output = match response["stdout"].as_str() {
        Some(stdout) => stdout.to_owned(),
        None => text(&part["content"]),
    };
    let persisted = response["persistedOutputPath"]
        .is_string()
        .then(|| response["persistedOutputSize"].as_u64().unwrap_or(u64::MAX));
    // The hook runs where the session was.
    let cwd = entry["cwd"].as_str().map_or(root, Path::new);
    let judge = |exclusions| {
        let place = (root, cwd);
        justless_hooks::postroute::after_run(
            command, place, exclusions, &output, persisted, *budget,
        )
    };
    match judge(exclusions) {
        Some(justless_hooks::postroute::AfterRun::Compacts) => Route::CompactedAfterRunning,
        Some(justless_hooks::postroute::AfterRun::KeepsWhole) if route == Route::NotSupported => {
            Route::PassedThrough
        }
        // An entry keeps a command from the post-run hook that would handle it.
        None if route == Route::NotSupported && judge(&Exclusions::default()).is_some() => {
            Route::Excluded
        }
        _ => route,
    }
}

/// The footer `justless run` prints on its own line after a captured command:
/// `[justless run-ID] exit N · …` when a person runs it, and the bracketed
/// `[justless run-ID · exit N]`, `[justless run-ID · 2.0 KB of 9.1 KB shown]` or
/// `[justless run-ID · stderr after stdout]` markers of a hook-routed run, which
/// can also count redacted secrets, as in `[justless run-ID · 1 secret redacted]`.
static FOOTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^\[justless run-[A-Za-z0-9]+(?:\] exit -?[0-9]+| · (?:[^\]\n]+ shown|[0-9]+ secrets? redacted|stderr after stdout|exit -?[0-9]+)(?: · (?:[0-9]+ secrets? redacted|stderr after stdout|exit -?[0-9]+))*\]$)",
    )
    .unwrap()
});
/// The first line of `justless read` output (whole or windowed), which the hooks
/// substitute for `cat FILE` and shell range reads (`head`, `tail`, `sed -n`).
static OUTLINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Arevision [0-9a-f]+ · [0-9]+ lines(?: · window L[0-9]+-[0-9]+)?\n").unwrap()
});

#[derive(Default, Serialize, PartialEq, Debug)]
pub struct Group {
    pub commands: u64,
    pub output_bytes: u64,
    pub labels: BTreeMap<String, (u64, u64)>,
}

/// Commands by how they were routed.
pub type Groups = BTreeMap<Route, Group>;

impl Group {
    fn add(groups: &mut Groups, route: Route, label: &str, commands: u64, bytes: u64) {
        let group = groups.entry(route).or_default();
        group.commands += commands;
        group.output_bytes += bytes;
        match group.labels.get_mut(label) {
            Some(entry) => *entry = (entry.0 + commands, entry.1 + bytes),
            None => {
                group.labels.insert(label.to_owned(), (commands, bytes));
            }
        }
    }
}

/// The commands of a session that ran in one folder: the session, and the folder
/// as `normalized` gives it, or `None` where the transcript records none.
pub type Part = (String, Option<PathBuf>);

/// Count one command toward `groups`, and toward the part of its session that ran
/// in `place` in `parts`, so `discover --all` can credit each command to the
/// project it ran in.
pub fn count(
    groups: &mut Groups,
    parts: &mut BTreeMap<Part, Groups>,
    (session, place): (&str, Option<&Path>),
    (route, label, bytes): (Route, &str, u64),
) {
    Group::add(groups, route, label, 1, bytes);
    let part = parts
        .entry((session.to_owned(), place.map(Path::to_path_buf)))
        .or_default();
    Group::add(part, route, label, 1, bytes);
}

/// Add every command in `from` to `into`.
fn merge(into: &mut Groups, from: &Groups) {
    for (route, group) in from {
        for (label, &(commands, bytes)) in &group.labels {
            Group::add(into, *route, label, commands, bytes);
        }
    }
}

struct Call {
    command: String,
    date: String,
    /// The permission mode the transcript last recorded before the call.
    mode: Option<String>,
    /// Where the call ran, as `normalized` gives the folder its line records.
    place: Option<PathBuf>,
}

/// Claude Code's configuration folder: `CLAUDE_CONFIG_DIR`, or `~/.claude`.
fn claude_home() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
}

pub fn transcript_dir(root: &Path) -> Option<PathBuf> {
    let base = claude_home()?;
    let slug: String = root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    Some(base.join("projects").join(slug))
}

/// Whether `name` is one plain file name, which names an entry of the folder it is
/// joined to: no separator, not `.` or `..`, and not empty or absolute.
fn is_plain_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) && !name.contains(['/', '\\'])
}

fn is_regular_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

pub fn transcripts(dir: &Path, since: SystemTime, depth: usize, out: &mut Vec<PathBuf>) {
    if !is_regular_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // `symlink_metadata` never follows symlinks, skipping linked files and directories.
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() && depth > 0 && path.file_name().is_some_and(|n| n != "memory") {
            transcripts(&path, since, depth - 1, out);
        } else if meta.is_file()
            // Every reader streams these line by line with a per-line cap, so a long
            // session is never skipped for its size.
            && path.extension().is_some_and(|e| e == "jsonl")
            && meta.modified().is_ok_and(|m| m >= since)
        {
            out.push(path);
        }
    }
}

/// Upper bound on a JSON file read whole, and on any single JSONL line. Streamed
/// JSONL transcripts have no file-size limit, so the longest sessions still count.
pub const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
const READER_CAPACITY: usize = 64 * 1024;
const MAX_RETAINED_LINE_BUF: usize = 256 * 1024;
/// Claude Code `api-request-blob` lines replay earlier API payloads without a cwd or timestamp.
const CLAUDE_BLOB_PREFIX: &str = "{\"type\":\"api-request-blob\"";

/// Whether `id` contains only plain ASCII characters that JSON serializers emit
/// verbatim, making raw-line substring prefiltering lossless for pending call IDs.
pub fn is_plain_json_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
}

/// Whether `line` can possibly reference any pending call ID in `ids`.
pub fn ids_may_match<'a>(mut ids: impl Iterator<Item = &'a str>, len: usize, line: &str) -> bool {
    if len == 0 {
        return false;
    }
    if len > 8 {
        return true;
    }
    ids.any(|id| !is_plain_json_id(id) || line.contains(id))
}

/// Read one `\n`-terminated line up to `max_line_bytes` without allocating past
/// the cap. Returns `Ok(Some(true))` when the line fit within `max_line_bytes`,
/// `Ok(Some(false))` when the line was oversized and discarded up to `\n`/EOF,
/// and `Ok(None)` at EOF.
fn read_bounded_line(
    reader: &mut BufReader<File>,
    buf: &mut Vec<u8>,
    max_line_bytes: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut read_any = false;
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(read_any.then_some(!oversized));
        }
        read_any = true;
        let (consume, done) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        if !oversized {
            if buf.len().saturating_add(consume) <= max_line_bytes {
                buf.extend_from_slice(&available[..consume]);
            } else {
                oversized = true;
                buf.clear();
            }
        }
        reader.consume(consume);
        if done {
            return Ok(Some(!oversized));
        }
    }
}

/// Stream a JSONL file line-by-line into a reusable byte buffer (zero per-line
/// heap allocation on steady-state lines), safely skipping symlinks, non-UTF8,
/// or oversized files and lines. Stops early when `f` returns `false`.
pub fn for_each_jsonl_line(
    path: &Path,
    max_file_bytes: Option<u64>,
    mut f: impl FnMut(usize, &str) -> bool,
) {
    // Reject symlinks, special files and oversized files before opening.
    let Ok(sym_meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !sym_meta.is_file() || max_file_bytes.is_some_and(|limit| sym_meta.len() > limit) {
        return;
    }
    let Ok(file) = justless_core::text::open_regular_nofollow(path) else {
        return;
    };
    if file
        .metadata()
        .is_ok_and(|m| !m.is_file() || max_file_bytes.is_some_and(|limit| m.len() > limit))
    {
        return;
    }
    let max_line_bytes = max_file_bytes
        .unwrap_or(MAX_TRANSCRIPT_BYTES)
        .min(MAX_TRANSCRIPT_BYTES) as usize;
    let mut reader = BufReader::with_capacity(READER_CAPACITY, file);
    let mut buf = Vec::with_capacity(4096);
    let mut index = 0usize;
    loop {
        match read_bounded_line(&mut reader, &mut buf, max_line_bytes) {
            Ok(None) | Err(_) => break,
            Ok(Some(fit)) => {
                if fit && let Ok(raw) = std::str::from_utf8(&buf) {
                    let line = raw.trim_end_matches(['\r', '\n']);
                    if !f(index, line) {
                        break;
                    }
                }
                if buf.capacity() > MAX_RETAINED_LINE_BUF {
                    buf = Vec::with_capacity(4096);
                }
                index += 1;
            }
        }
    }
}

/// Read a UTF-8 regular file up to `max_bytes`, failing silently on symlinks,
/// missing, oversized, or non-UTF8 files.
fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let sym_meta = fs::symlink_metadata(path).ok()?;
    if !sym_meta.is_file() || sym_meta.len() > max_bytes {
        return None;
    }
    let file = justless_core::text::open_regular_nofollow(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len().min(1024 * 1024) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn collect_files_with_ext(
    dir: &Path,
    since: SystemTime,
    depth: usize,
    ext: &str,
    max_bytes: u64,
    out: &mut Vec<PathBuf>,
) {
    if !is_regular_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() && depth > 0 {
            collect_files_with_ext(&path, since, depth - 1, ext, max_bytes, out);
        } else if meta.is_file()
            && meta.len() <= max_bytes
            && path.extension().is_some_and(|e| e == ext)
            && meta.modified().is_ok_and(|m| m >= since)
        {
            out.push(path);
        }
    }
}

use justless_core::workspace::user_home;

fn env_non_empty(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `path` as it compares with a project root, which is canonical: canonical itself
/// where it exists, else, where it is gone, its nearest existing folder made
/// canonical with the rest resolved by name, as none of the rest exists to be a
/// symlink. `None` where it cannot be compared safely: a relative path, whose
/// meaning depends on where it was used, or one that leads through a broken or
/// looping symlink, a file or a folder that cannot be read.
pub fn normalized(path: &Path) -> Option<PathBuf> {
    use std::io::ErrorKind::NotFound;
    use std::path::Component;
    if !path.is_absolute() {
        return None;
    }
    match path.canonicalize() {
        Ok(canonical) => return Some(canonical),
        Err(error) if error.kind() != NotFound => return None,
        Err(_) => {}
    }
    for existing in path.ancestors().skip(1) {
        match fs::symlink_metadata(existing) {
            Err(error) if error.kind() == NotFound => continue,
            Err(_) => return None,
            Ok(_) => {}
        }
        let mut resolved = existing.canonicalize().ok()?;
        for component in path.strip_prefix(existing).ok()?.components() {
            match component {
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Normal(name) => resolved.push(name),
                _ => {}
            }
        }
        return Some(resolved);
    }
    None
}

/// A folder a client recorded, as `normalized` gives it.
fn recorded_place(candidate: &str) -> Option<PathBuf> {
    let trimmed = candidate.trim();
    normalized(Path::new(
        trimmed.strip_prefix("file://").unwrap_or(trimmed),
    ))
}

/// Where the folder `candidate` a client recorded lies, by `recorded_place`, when
/// that is `root` or inside it. A recorded `..` or symlink never places a folder
/// in a project it is not really in.
fn place_in(candidate: &str, root: &Path) -> Option<PathBuf> {
    recorded_place(candidate).filter(|place| place.starts_with(root))
}

/// Where a session ran, when it ran in `root`: of the folders a client recorded
/// for it, the first, by `recorded_place`, when any of them lies in `root`. Every
/// project's scan that finds the session gives it the same place, so `discover
/// --all` credits it once.
fn session_place<'a>(folders: impl IntoIterator<Item = &'a str>, root: &Path) -> Option<PathBuf> {
    let mut first = None;
    for place in folders.into_iter().filter_map(recorded_place) {
        let inside = place.starts_with(root);
        let start = first.get_or_insert(place);
        if inside {
            return Some(start.clone());
        }
    }
    None
}

fn normalize_slug_exact(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_owned()
}

fn normalize_slug_collapsed(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = true;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    if out.ends_with('-') {
        out.pop();
    }
    out
}

fn slug_matches_workspace(dir_name: &str, root: &Path) -> bool {
    let root_str = root.to_string_lossy();
    if dir_name.is_empty() || root_str.is_empty() {
        return false;
    }
    let exact_dir = normalize_slug_exact(dir_name);
    let exact_root = normalize_slug_exact(&root_str);
    if !exact_dir.is_empty() && exact_dir == exact_root {
        return true;
    }
    let col_dir = normalize_slug_collapsed(dir_name);
    let col_root = normalize_slug_collapsed(&root_str);
    !col_dir.is_empty() && col_dir == col_root
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn parse_iso_with_offset(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 25 {
        return None;
    }
    let split = bytes.len() - 6;
    let sign = bytes[split];
    if !matches!(sign, b'+' | b'-') || bytes[split + 3] != b':' {
        return None;
    }
    let hh: u64 = text.get(split + 1..split + 3)?.parse().ok()?;
    let mm: u64 = text.get(split + 4..split + 6)?.parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    let utc_like = format!("{}Z", &text[..split]);
    let base_ms = crate::learn::events::parse_timestamp(&utc_like)?;
    let offset_ms = (hh * 3600 + mm * 60) * 1000;
    if sign == b'+' {
        base_ms.checked_sub(offset_ms)
    } else {
        base_ms.checked_add(offset_ms)
    }
}

fn parse_any_timestamp_ms(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => {
            let raw = n
                .as_u64()
                .or_else(|| n.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))?;
            Some(if raw < 100_000_000_000 {
                raw.saturating_mul(1000)
            } else {
                raw
            })
        }
        Value::String(s) => {
            let trimmed = s.trim();
            crate::learn::events::parse_timestamp(trimmed)
                .or_else(|| parse_iso_with_offset(trimmed))
                .or_else(|| {
                    trimmed.parse::<u64>().ok().map(|n| {
                        if n < 100_000_000_000 {
                            n.saturating_mul(1000)
                        } else {
                            n
                        }
                    })
                })
        }
        _ => None,
    }
}

fn text_bytes(content: &Value) -> u64 {
    match content {
        Value::String(text) => text.len() as u64,
        Value::Array(parts) => parts
            .iter()
            .map(|p| p["text"].as_str().map_or(0, |t| t.len() as u64))
            .sum(),
        _ => 0,
    }
}

fn text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        _ => String::new(),
    }
}

fn text_matches(content: &Value, pattern: &Regex) -> bool {
    match content {
        Value::String(text) => pattern.is_match(text),
        Value::Array(parts) => parts
            .iter()
            .any(|p| p["text"].as_str().is_some_and(|t| pattern.is_match(t))),
        _ => false,
    }
}

/// Whether a command ran through Justless: its output has a run footer, its
/// labelled command is a `justless` binary at any path, or it is a shell file
/// read (`cat FILE`, `head`, `tail`, `sed -n`) whose result is the outline the
/// hooks substitute.
pub fn routed(command: &str, label: &str, content: &Value) -> bool {
    if text_matches(content, &FOOTER) {
        return true;
    }
    let invokes_justless = label == "justless"
        || label.starts_with("justless ")
        || split_shell_stages(command).into_iter().any(|stage| {
            let text = justless_shell::shell_form::parse(stage)
                .and_then(|form| stage.get(form.command))
                .unwrap_or(stage);
            text.split_whitespace()
                .next()
                .is_some_and(|prog| Path::new(prog).file_name().is_some_and(|n| n == "justless"))
        });
    let words: Vec<_> = command.split_whitespace().collect();
    let bare_cat = matches!(words.as_slice(), ["cat", file]
        if !file.starts_with('-') && !file.contains(|c: char| "|;&<>$`*?(){}[]!#~\\\"'".contains(c)));
    let shell_read =
        bare_cat || (!cfg!(windows) && justless_hooks::shellread::parse(command).is_some());
    let first = match content {
        Value::Array(parts) => parts.first().and_then(|p| p["text"].as_str()),
        other => other.as_str(),
    };
    invokes_justless || shell_read && first.is_some_and(|text| OUTLINE.is_match(text))
}

fn is_uuid_like(bytes: &[u8]) -> bool {
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, &b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
}

fn is_long_hex(bytes: &[u8]) -> bool {
    if bytes.len() < 24 {
        return false;
    }
    let (mut digit, mut alpha, mut seen, mut unique) = (false, false, [false; 128], 0usize);
    for &b in bytes {
        if !b.is_ascii_hexdigit() {
            return false;
        }
        digit |= b.is_ascii_digit();
        alpha |= matches!(b, b'a'..=b'f' | b'A'..=b'F');
        if !seen[b as usize] {
            seen[b as usize] = true;
            unique += 1;
        }
    }
    digit && alpha && unique >= 8
}

/// Whether `word` looks like a pasted credential token: matches a shape-checked
/// secret prefix (ASCII case-insensitively), a UUID, or a long high-entropy
/// token, without falsely collapsing real CLI tool names (`aida64`, `pypi-server`,
/// `hf_transfer`, `sk-check`).
fn looks_like_secret_label_word(word: &str) -> bool {
    const AWS_KEY_PREFIXES: &[&str] = &[
        "akia", "asia", "abia", "acca", "aida", "aipa", "anpa", "anva", "aroa",
    ];
    const LONG_SECRET_PREFIXES: &[&str] = &[
        "github_pat_",
        "sk_live_",
        "sk_test_",
        "sk_prod_",
        "pk_live_",
        "pk_test_",
        "rk_live_",
        "rk_test_",
        "whsec_",
        "dop_v1_",
        "sq0atp-",
        "sq0csp-",
        "shpat_",
        "shpca_",
        "shppa_",
        "shpss_",
        "sntrys_",
        "glpat-",
        "glrt-",
        "gldt-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxe-",
        "xoxs-",
        "xoxr-",
        "xapp-",
        "aiza",
    ];
    const SHORT_TOKEN_PREFIXES: &[&str] = &[
        "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "sk-", "hf_", "npm_", "pypi-", "sbp_", "eyj",
    ];
    let bytes = word.as_bytes();
    if is_uuid_like(bytes) {
        return true;
    }
    if bytes.len() == 20
        && bytes[4..].iter().all(u8::is_ascii_alphanumeric)
        && AWS_KEY_PREFIXES
            .iter()
            .any(|prefix| bytes[..4].eq_ignore_ascii_case(prefix.as_bytes()))
    {
        return true;
    }
    if LONG_SECRET_PREFIXES.iter().any(|prefix| {
        bytes.len() >= prefix.len() + 8
            && bytes[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    }) {
        return true;
    }
    for &prefix in SHORT_TOKEN_PREFIXES {
        if bytes.len() >= prefix.len() + 12
            && bytes[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        {
            let tail = &bytes[prefix.len()..];
            let token_chars = tail
                .iter()
                .any(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
                || is_long_hex(tail);
            if matches!(prefix, "ghp_" | "gho_" | "ghu_" | "ghs_" | "ghr_" | "eyj") || token_chars {
                return true;
            }
        }
    }
    if let Some((_, tail)) = word.split_once(['_', '-'])
        && is_long_hex(tail.as_bytes())
    {
        return true;
    }
    // A long unbroken run of letters and digits in what a label would show, as in
    // a lowercase key, `key-…` or a hex digest with a suffix. Real program names
    // keep theirs short between separators (`x86_64-linux-gnu-gcc`), and a label
    // shows only a path's last part, so a hashed folder on the way to a program
    // (`/nix/store/<hash>-python3/bin/python3`) never shows.
    // Also catch all built-in provider token prefixes in `justless_core::redact`.
    let shown = word.rsplit('/').next().unwrap_or(word);
    if justless_core::redact::finds_secret(shown) {
        return true;
    }
    if shown
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|run| {
            let bytes = run.as_bytes();
            let digit = bytes.iter().any(u8::is_ascii_digit);
            let letter = bytes.iter().any(u8::is_ascii_alphabetic);
            (bytes.len() >= 20 && digit && letter) || bytes.len() >= 24
        })
    {
        return true;
    }
    // High-entropy token without a known prefix (raw API keys, AWS secrets with
    // internal `/`, all-caps+digit keys, alternating-case base64url, hex digests).
    let is_path_like = word.starts_with('/') || word.starts_with("./") || word.starts_with("../");
    if bytes.len() >= 20 && !is_path_like {
        let mut upper = false;
        let mut lower = false;
        let mut digit = false;
        let mut seen = [false; 128];
        let mut unique = 0usize;
        let mut case_switches = 0usize;
        let mut prev_case: Option<bool> = None;
        for &b in bytes {
            upper |= b.is_ascii_uppercase();
            lower |= b.is_ascii_lowercase();
            digit |= b.is_ascii_digit();
            if b.is_ascii_alphabetic() {
                let is_up = b.is_ascii_uppercase();
                if prev_case.is_some_and(|p| p != is_up) {
                    case_switches += 1;
                }
                prev_case = Some(is_up);
            }
            if (b as usize) < 128 && !seen[b as usize] {
                seen[b as usize] = true;
                unique += 1;
            }
        }
        let has_slash = word.contains('/');
        if !has_slash {
            if (upper && lower && digit && unique >= 10)
                || (upper && lower && unique >= 12 && case_switches >= 6)
                || (upper && digit && !lower && unique >= 10)
                || is_long_hex(bytes)
            {
                return true;
            }
        } else if bytes.len() >= 32 && upper && lower && digit && unique >= 16 {
            return true;
        }
    }
    false
}

/// Collapses any label that looks like a pasted token or oversized identifier
/// to `"other"` so `discover` never emits secrets even when an agent invokes a
/// malformed command starting with a credential token.
pub fn sanitize_discover_label(label: String) -> String {
    if label.is_empty()
        || label.len() > 48
        || label.chars().any(char::is_control)
        || label.split(' ').any(looks_like_secret_label_word)
    {
        return "other".into();
    }
    label
}

/// Command label for `discover`: delegates to `agents::command_label` +
/// `history::label`, and preserves allowlisted 3-word labels (`python3 -m
/// unittest`, `python -m unittest`, `kubectl get events|svc|pods|…`,
/// `docker compose ps|logs|…`, `podman compose …`) and Cargo global-flag
/// subcommands without ever exposing arguments, paths, namespaces or patterns.
pub fn discover_label(command: &str) -> String {
    let words = justless_hooks::agents::command_label(command);
    if words.split(' ').any(looks_like_secret_label_word) {
        return "other".into();
    }
    let base = justless_state::history::label(&words.split(' ').collect::<Vec<_>>());
    // Catch base64/AWS secrets containing `/` (e.g. `wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY`)
    // even behind `cd`, `env`, or quoted assignments, before `Path::file_name()` trims them
    // below the entropy length threshold.
    let base_prog = base.split(' ').next().unwrap_or("");
    if !base_prog.is_empty() {
        let base_suspicious_tail =
            base_prog.bytes().any(|b| b.is_ascii_uppercase()) || base_prog.len() >= 12;
        let token_matches_secret = |tok: &str| {
            if !tok.contains('/')
                || Path::new(tok).file_name().and_then(|n| n.to_str()) != Some(base_prog)
            {
                return false;
            }
            if looks_like_secret_label_word(tok) {
                return true;
            }
            // Strip repeated `/`, `./`, `../` prefixes so `../wJalr...`, `//wJalr...`,
            // `././wJalr...`, and `/wJalr.../bpxrficyexamplekey` are screened without
            // collapsing normal paths to short lowercase binaries like `/Users/Dev1/bin/cargo`.
            let mut stripped = tok;
            while let Some(rest) = stripped
                .strip_prefix("../")
                .or_else(|| stripped.strip_prefix("./"))
                .or_else(|| stripped.strip_prefix('/'))
            {
                stripped = rest;
            }
            base_suspicious_tail && looks_like_secret_label_word(stripped)
        };
        let mut scripts = vec![command.to_owned()];
        let mut idx = 0;
        let mut stage_secret = false;
        while idx < scripts.len() && idx < 8 && !stage_secret {
            let current = scripts[idx].clone();
            idx += 1;
            for stage in split_shell_stages(&current) {
                let stage_words = shlex::split(stage).unwrap_or_else(|| {
                    stage
                        .split_whitespace()
                        .map(|w| w.replace(['\'', '"'], ""))
                        .collect()
                });
                if stage_words.iter().any(|tok| token_matches_secret(tok)) {
                    stage_secret = true;
                    break;
                }
                // Unwrap any single-dash shell `-c` flag bundle (`-c`, `-ce`, `-euc`,
                // `-lc`, `-uc`, `-ic`) matching `wrappers.rs` so secrets inside subshell
                // strings are screened before `file_name()` trims them.
                let mut wi = 0;
                while wi < stage_words.len() {
                    let w = stage_words[wi].as_str();
                    if w.starts_with('-')
                        && !w.starts_with("--")
                        && w[1..].contains('c')
                        && let Some(script) = stage_words.get(wi + 1)
                        && scripts.len() < 8
                    {
                        scripts.push(script.clone());
                        wi += 2;
                    } else {
                        wi += 1;
                    }
                }
            }
        }
        if stage_secret {
            return "other".into();
        }
    }
    // Collapse secret-bearing and rejected dev-env wrapper subcommands so
    // `discover` never exposes credential-adjacent nouns or wrapper arguments.
    let collapse_private = |label: String| match label.as_str() {
        "gh auth" | "gh secret" | "gh ssh-key" | "gh gpg-key" => "gh".to_owned(),
        "mise set" | "mise env" | "mise exec" | "mise x" => "mise".to_owned(),
        "volta run" => "volta".to_owned(),
        "asdf exec" => "asdf".to_owned(),
        _ => label,
    };
    let base = collapse_private(base);
    let needs_refine = matches!(
        base.as_str(),
        "python"
            | "python3"
            | "kubectl"
            | "kubectl get"
            | "kubectl rollout"
            | "oc"
            | "oc rollout"
            | "docker"
            | "docker compose"
            | "docker container"
            | "podman"
            | "podman compose"
            | "podman container"
            | "cargo"
            | "cargo deny"
            | "cargo-deny"
            | "gh"
            | "gh pr"
            | "gh issue"
            | "gh run"
            | "bazel"
            | "bazelisk"
            | "rails"
            | "rake"
            | "zig"
            | "zig build"
            | "semgrep"
            | "helm"
            | "poetry"
            | "poetry show"
            | "composer"
            | "composer show"
            | "mix"
            | "swift"
            | "swift package"
            | "dotnet"
            | "dotnet list"
            | "git"
            | "git worktree"
            | "git submodule"
            | "git stash"
            | "trivy"
            | "gitleaks"
            | "bundle"
            | "bundler"
            | "bundler-audit"
            | "terraform"
            | "terraform state"
            | "tofu"
            | "tofu state"
            | "terragrunt"
            | "terragrunt state"
            | "gcloud"
            | "az"
    );
    if !needs_refine {
        return sanitize_discover_label(base);
    }
    let base_head = base.split(' ').next().unwrap_or("");
    for stage in split_shell_stages(command) {
        let text = justless_shell::shell_form::parse(stage)
            .and_then(|form| stage.get(form.command))
            .unwrap_or(stage);
        let Some(stage_words) = shlex::split(text) else {
            continue;
        };
        let refs: Vec<&str> = stage_words.iter().map(String::as_str).collect();
        if let Some(refined) = refine_stage_label(&refs)
            && (refined == base
                || refined
                    .strip_prefix(&base)
                    .is_some_and(|rest| rest.starts_with(' '))
                || (matches!(base.as_str(), "docker container" | "podman container")
                    && refined == format!("{base_head} stats"))
                || (base == "bundler-audit" && refined == "bundle-audit")
                || (base == "bundler" && refined == "bundle audit"))
        {
            return sanitize_discover_label(refined);
        }
        let refined = collapse_private(justless_state::history::label(&refs));
        if refined
            .strip_prefix(&base)
            .is_some_and(|rest| rest.starts_with(' '))
        {
            return sanitize_discover_label(refined);
        }
    }
    sanitize_discover_label(base)
}

#[derive(Default)]
struct PlanEntry {
    commands: u64,
    bytes: u64,
    now_commands: u64,
    now_bytes: u64,
    left_commands: u64,
    left_bytes: u64,
    auto_commands: u64,
    auto_bytes: u64,
    after_commands: u64,
    after_bytes: u64,
}

/// Coverage for an agent discovered from local session transcripts.
/// Only aggregate command counts, byte totals, session counts, and command-family
/// labels are retained — never full command lines or raw output text.
pub struct AgentCoverage {
    pub key: &'static str,
    pub name: &'static str,
    pub install_hint: Option<&'static str>,
    pub hook_based: bool,
    pub root: Option<PathBuf>,
    pub sessions: BTreeSet<String>,
    /// Each session's commands by the folder each ran in.
    pub parts: BTreeMap<Part, Groups>,
    pub groups: Groups,
}

/// A command a transcript shows, with what no project's settings change: its
/// label, and whether its output shows that it ran through Justless.
struct Seen {
    command: String,
    label: String,
    through: bool,
    bytes: u64,
}

impl Seen {
    /// `None` for an empty command or one that turns Justless off.
    fn of(command: &str, content: &Value, bytes: u64) -> Option<Self> {
        let trimmed = command.trim();
        if trimmed.is_empty() || command_disables_justless(trimmed) {
            return None;
        }
        let label = discover_label(trimmed);
        Some(Self {
            through: routed(trimmed, &label, content),
            command: trimmed.to_owned(),
            label,
            bytes,
        })
    }
}

impl AgentCoverage {
    fn new(
        key: &'static str,
        name: &'static str,
        install_hint: Option<&'static str>,
        hook_based: bool,
        root: Option<PathBuf>,
    ) -> Self {
        Self {
            key,
            name,
            install_hint,
            hook_based,
            root,
            sessions: BTreeSet::new(),
            parts: BTreeMap::new(),
            groups: Groups::new(),
        }
    }

    pub fn commands(&self) -> u64 {
        self.groups.values().map(|g| g.commands).sum()
    }

    pub fn bytes(&self) -> u64 {
        self.groups.values().map(|g| g.output_bytes).sum()
    }

    pub fn json(&self) -> Value {
        serde_json::json!({
            "transcripts": self.root,
            "sessions": self.sessions.len(),
            "commands": self.commands(),
            "output_bytes": self.bytes(),
            "groups": groups_json(&self.groups),
        })
    }

    /// Count `command`, which ran in `place` during `session`.
    fn record(
        &mut self,
        at: (&str, Option<&Path>),
        command: &str,
        content: &Value,
        bytes: u64,
        exclusions: &Exclusions,
        routes: impl Fn(&str, &Exclusions) -> bool,
    ) {
        if let Some(seen) = Seen::of(command, content, bytes) {
            self.count_seen(at, &seen, exclusions, routes);
        }
    }

    /// Count a command already seen, with the project's own settings.
    fn count_seen(
        &mut self,
        at: (&str, Option<&Path>),
        seen: &Seen,
        exclusions: &Exclusions,
        routes: impl Fn(&str, &Exclusions) -> bool,
    ) {
        let route = if seen.through {
            Route::ThroughJustless
        } else {
            Route::unrouted(&seen.command, &seen.label, exclusions, false, routes)
        };
        self.sessions.insert(at.0.to_owned());
        let counted = (route, seen.label.as_str(), seen.bytes);
        count(&mut self.groups, &mut self.parts, at, counted);
    }
}

fn is_shell_tool_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "bash"
            | "shell"
            | "exec"
            | "run_shell_command"
            | "run_command"
            | "execute_command"
            | "run_terminal_cmd"
            | "run_terminal_command"
            | "terminal"
    )
}

/// Fast substring prefilter matching every tool name accepted by
/// [`is_shell_tool_name`] (plus Cline/Roo XML `<execute_command>` tags) without
/// allocating a lowercased copy of a transcript.
fn text_may_mention_shell_tool(raw: &str) -> bool {
    raw.contains("run_shell_command")
        || raw.contains("execute_command")
        || raw.contains("run_command")
        || raw.contains("run_terminal_cmd")
        || raw.contains("run_terminal_command")
        || raw.contains("\"bash\"")
        || raw.contains("\"Bash\"")
        || raw.contains("\"BASH\"")
        || raw.contains("\"shell\"")
        || raw.contains("\"Shell\"")
        || raw.contains("\"SHELL\"")
        || raw.contains("\"exec\"")
        || raw.contains("\"Exec\"")
        || raw.contains("\"EXEC\"")
        || raw.contains("\"terminal\"")
        || raw.contains("\"Terminal\"")
        || raw.contains("\"TERMINAL\"")
}

fn extract_command_from_args(args: &Value) -> Option<String> {
    match args {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{')
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                return extract_command_from_args(&parsed);
            }
            None
        }
        Value::Object(obj) => {
            for key in ["command", "cmd", "commandLine", "CommandLine"] {
                match obj.get(key) {
                    Some(Value::String(text)) if !text.trim().is_empty() => {
                        return Some(text.clone());
                    }
                    Some(Value::Array(words)) => {
                        let strs: Option<Vec<&str>> = words.iter().map(Value::as_str).collect();
                        if let Some(strs) = strs
                            && !strs.is_empty()
                        {
                            return Some(
                                shlex::try_join(strs.iter().copied())
                                    .unwrap_or_else(|_| strs.join(" ")),
                            );
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_output_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(s) = extract_output_text(item) {
                    parts.push(s);
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        Value::Object(obj) => {
            if let Some(fr) = obj.get("functionResponse")
                && let Some(resp) = fr.get("response")
            {
                return extract_output_text(resp);
            }
            for key in ["output", "result", "text", "content"] {
                if let Some(val) = obj.get(key)
                    && let Some(s) = extract_output_text(val)
                {
                    return Some(s);
                }
            }
            let stdout = obj.get("stdout").and_then(Value::as_str);
            let stderr = obj.get("stderr").and_then(Value::as_str);
            match (stdout, stderr) {
                (Some(out), Some(err)) if !err.is_empty() => Some(format!("{out}{err}")),
                (Some(out), _) => Some(out.to_owned()),
                (None, Some(err)) => Some(err.to_owned()),
                (None, None) => None,
            }
        }
        _ => None,
    }
}

/// Locate Gemini CLI's home (`$GEMINI_CLI_HOME`, checking `.gemini/tmp` vs `tmp`,
/// or `~/.gemini`).
fn gemini_home() -> Option<PathBuf> {
    if let Some(home) = env_non_empty("GEMINI_CLI_HOME") {
        if home.join(".gemini/tmp").is_dir() {
            return Some(home.join(".gemini"));
        }
        return Some(home);
    }
    user_home().map(|home| home.join(".gemini"))
}

fn gemini_coverage(
    workspace: &Workspace,
    exclusions: &Exclusions,
    since: SystemTime,
    since_ms: u64,
) -> AgentCoverage {
    let Some(base) = gemini_home() else {
        return AgentCoverage::new(
            "gemini",
            "Gemini CLI",
            Some("init --hooks --agent gemini"),
            true,
            None,
        );
    };
    scan_gemini_in(&base, workspace, exclusions, since, since_ms)
}

/// The workspace root paths Gemini CLI's optional `projects.json` names each
/// short project folder name for.
fn gemini_projects(base: &Path) -> HashMap<String, Vec<String>> {
    let mut project_map: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(raw) = read_bounded_utf8(&base.join("projects.json"), 4 * 1024 * 1024)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = val["projects"].as_object()
    {
        for (path, name) in obj {
            if let Some(name) = name.as_str() {
                project_map
                    .entry(name.to_owned())
                    .or_default()
                    .push(path.clone());
            }
        }
    }
    project_map
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirMatch {
    Matched,
    Rejected,
    InspectFile,
}

/// A Gemini CLI function call waiting for its response: its id, its command, when
/// it was made, and, when it ran in the workspace, where if the chat records it.
type PendingCall = (Option<String>, String, Option<u64>, Option<Option<PathBuf>>);

fn scan_gemini_in(
    base: &Path,
    workspace: &Workspace,
    exclusions: &Exclusions,
    since: SystemTime,
    since_ms: u64,
) -> AgentCoverage {
    let tmp_dir = base.join("tmp");
    let mut cov = AgentCoverage::new(
        "gemini",
        "Gemini CLI",
        Some("init --hooks --agent gemini"),
        true,
        Some(tmp_dir.clone()),
    );
    if !is_regular_dir(&tmp_dir) {
        return cov;
    }
    let Ok(project_entries) = fs::read_dir(&tmp_dir) else {
        return cov;
    };
    let root_str = workspace.root.to_string_lossy();
    let root_hash = sha256_hex(&root_str);

    let project_map = gemini_projects(base);

    for entry in project_entries.flatten() {
        let proj_dir = entry.path();
        if !is_regular_dir(&proj_dir) {
            continue;
        }
        let chats_dir = proj_dir.join("chats");
        if !is_regular_dir(&chats_dir) {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        // Where the project folder lies when it records one in the workspace; one
        // named after the workspace records none.
        let named = |place: Option<PathBuf>| match place {
            Some(place) => (DirMatch::Matched, Some(place)),
            None => (DirMatch::Rejected, None),
        };
        let (dir_match, dir_place) =
            if let Some(proj_root) = read_bounded_utf8(&proj_dir.join(".project_root"), 4096) {
                named(place_in(&proj_root, &workspace.root))
            } else if dir_name.eq_ignore_ascii_case(&root_hash) {
                (DirMatch::Matched, None)
            } else if dir_name.len() == 64 && dir_name.bytes().all(|b| b.is_ascii_hexdigit()) {
                (DirMatch::Rejected, None)
            } else if let Some(paths) = project_map.get(&dir_name) {
                named(session_place(
                    paths.iter().map(String::as_str),
                    &workspace.root,
                ))
            } else if slug_matches_workspace(&dir_name, &workspace.root) {
                (DirMatch::Matched, None)
            } else {
                (DirMatch::InspectFile, None)
            };
        if dir_match == DirMatch::Rejected {
            continue;
        }

        let Ok(chat_entries) = fs::read_dir(&chats_dir) else {
            continue;
        };
        for chat in chat_entries.flatten() {
            let path = chat.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let name = chat.file_name();
            let name_str = name.to_string_lossy();
            if !meta.is_file()
                || meta.len() > MAX_TRANSCRIPT_BYTES
                || !name_str.starts_with("session-")
                || !name_str.ends_with(".json")
                || !meta.modified().is_ok_and(|m| m >= since)
            {
                continue;
            }
            let Some(raw) = read_bounded_utf8(&path, MAX_TRANSCRIPT_BYTES) else {
                continue;
            };
            // Fast prefilter before parsing JSON.
            if !text_may_mention_shell_tool(&raw) {
                continue;
            }
            let Ok(session_val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            // Whether the session ran in the workspace, and where when its project
            // folder or the chat records it: the folder `discover --all` records for
            // the project folder, else the first the chat records, the same in every
            // project's scan that finds it.
            let own = || {
                ["cwd", "workingDirectory", "workspace", "projectRoot"]
                    .iter()
                    .filter_map(|key| session_val[*key].as_str())
            };
            let session_at = (dir_match == DirMatch::Matched
                || (session_val["projectHash"].as_str())
                    .is_some_and(|h| h.eq_ignore_ascii_case(&root_hash))
                || session_place(own(), &workspace.root).is_some())
            .then(|| dir_place.clone().or_else(|| own().find_map(recorded_place)));
            let session_id = session_val["sessionId"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
            let session_ts = parse_any_timestamp_ms(&session_val["lastUpdated"])
                .or_else(|| parse_any_timestamp_ms(&session_val["startTime"]));
            let Some(messages) = session_val["messages"].as_array() else {
                continue;
            };

            let mut pending_fc: VecDeque<PendingCall> = VecDeque::new();
            for msg in messages {
                let msg_ts = parse_any_timestamp_ms(&msg["timestamp"]).or(session_ts);
                // Format A: Gemini CLI `toolCalls` array on assistant messages.
                if let Some(tool_calls) = msg["toolCalls"].as_array() {
                    for tc in tool_calls {
                        let tool_name = tc["name"].as_str().unwrap_or_default();
                        if !is_shell_tool_name(tool_name) {
                            continue;
                        }
                        let Some(command) = extract_command_from_args(&tc["args"]) else {
                            continue;
                        };
                        let call_dir = tc["args"]["directory"]
                            .as_str()
                            .or_else(|| tc["args"]["dir_path"].as_str())
                            .or_else(|| tc["args"]["cwd"].as_str());
                        let at = match call_dir {
                            Some(dir) if Path::new(dir).is_absolute() => {
                                place_in(dir, &workspace.root).map(Some)
                            }
                            _ => session_at.clone(),
                        };
                        let Some(place) = at else {
                            continue;
                        };
                        let ts = parse_any_timestamp_ms(&tc["timestamp"]).or(msg_ts);
                        if ts.is_some_and(|t| t < since_ms) {
                            continue;
                        }
                        let output = extract_output_text(&tc["result"])
                            .or_else(|| tc["resultDisplay"].as_str().map(str::to_owned));
                        let Some(output) = output else {
                            continue;
                        };
                        let bytes = output.len() as u64;
                        let content = Value::String(output);
                        cov.record(
                            (&session_id, place.as_deref()),
                            &command,
                            &content,
                            bytes,
                            exclusions,
                            justless_hooks::agents::agy_would_route,
                        );
                    }
                }
                // Format B: GenAI `parts` with `functionCall` / `functionResponse`.
                let parts = msg["parts"]
                    .as_array()
                    .or_else(|| msg["content"].as_array());
                if let Some(parts) = parts {
                    for part in parts {
                        if let Some(fc) = part.get("functionCall")
                            && let Some(name) = fc["name"].as_str()
                            && is_shell_tool_name(name)
                            && let Some(command) = extract_command_from_args(&fc["args"])
                        {
                            let call_dir = fc["args"]["directory"]
                                .as_str()
                                .or_else(|| fc["args"]["dir_path"].as_str())
                                .or_else(|| fc["args"]["cwd"].as_str());
                            let at = match call_dir {
                                Some(dir) if Path::new(dir).is_absolute() => {
                                    place_in(dir, &workspace.root).map(Some)
                                }
                                _ => session_at.clone(),
                            };
                            let id = fc["id"].as_str().map(str::to_owned);
                            pending_fc.push_back((id, command, msg_ts, at));
                        } else if let Some(fr) = part.get("functionResponse")
                            && !pending_fc.is_empty()
                        {
                            let resp_id = fr["id"].as_str();
                            let idx = resp_id
                                .and_then(|rid| {
                                    pending_fc
                                        .iter()
                                        .position(|(id, _, _, _)| id.as_deref() == Some(rid))
                                })
                                .or_else(|| {
                                    fr["name"]
                                        .as_str()
                                        .filter(|n| is_shell_tool_name(n))
                                        .map(|_| 0)
                                });
                            if let Some(idx) = idx
                                && let Some((_, command, call_ts, at)) = pending_fc.remove(idx)
                            {
                                let ts = msg_ts.or(call_ts);
                                let Some(place) = at.filter(|_| ts.is_none_or(|t| t >= since_ms))
                                else {
                                    continue;
                                };
                                let output =
                                    extract_output_text(&fr["response"]).unwrap_or_default();
                                let bytes = output.len() as u64;
                                let content = Value::String(output);
                                cov.record(
                                    (&session_id, place.as_deref()),
                                    &command,
                                    &content,
                                    bytes,
                                    exclusions,
                                    justless_hooks::agents::agy_would_route,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    cov
}

/// Locate OpenCode storage (`$OPENCODE_DATA_DIR`, `$XDG_DATA_HOME/opencode/storage`,
/// or `~/.local/share/opencode/storage`).
fn opencode_storage_dir() -> Option<PathBuf> {
    if let Some(dir) = env_non_empty("OPENCODE_DATA_DIR") {
        if dir.join("storage").is_dir() {
            return Some(dir.join("storage"));
        }
        return Some(dir);
    }
    if let Some(xdg) = env_non_empty("XDG_DATA_HOME") {
        return Some(xdg.join("opencode/storage"));
    }
    user_home().map(|home| home.join(".local/share/opencode/storage"))
}

fn opencode_coverage(
    workspace: &Workspace,
    exclusions: &Exclusions,
    since: SystemTime,
    since_ms: u64,
) -> AgentCoverage {
    let Some(storage) = opencode_storage_dir() else {
        return AgentCoverage::new(
            "opencode",
            "OpenCode",
            Some("init --hooks --agent opencode"),
            true,
            None,
        );
    };
    scan_opencode_in(&storage, workspace, exclusions, since, since_ms)
}

fn scan_opencode_in(
    storage: &Path,
    workspace: &Workspace,
    exclusions: &Exclusions,
    since: SystemTime,
    since_ms: u64,
) -> AgentCoverage {
    let mut cov = AgentCoverage::new(
        "opencode",
        "OpenCode",
        Some("init --hooks --agent opencode"),
        true,
        Some(storage.to_path_buf()),
    );
    if !is_regular_dir(storage) {
        return cov;
    }

    // 1. Identify matching OpenCode project IDs from `storage/project/*.json`,
    // each with where its folder lies in the workspace.
    let mut matching_projects = HashMap::new();
    let project_dir = storage.join("project");
    if is_regular_dir(&project_dir)
        && let Ok(entries) = fs::read_dir(&project_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            if let Some(raw) = read_bounded_utf8(&path, 1024 * 1024)
                && let Ok(val) = serde_json::from_str::<Value>(&raw)
            {
                let keys = ["worktree", "directory", "path", "cwd"];
                let at = session_place(
                    keys.iter().filter_map(|k| val[*k].as_str()),
                    &workspace.root,
                );
                if let Some(place) = at
                    && let Some(id) = val["id"]
                        .as_str()
                        .or_else(|| path.file_stem().and_then(|s| s.to_str()))
                {
                    matching_projects.insert(id.to_owned(), place);
                }
            }
        }
    }

    // 2. Identify workspace sessions from `storage/session/`, each with where it ran.
    let mut matching_sessions = HashMap::new();
    let mut other_sessions = HashSet::new();
    let mut session_files = Vec::new();
    collect_files_with_ext(
        &storage.join("session"),
        SystemTime::UNIX_EPOCH,
        2,
        "json",
        2 * 1024 * 1024,
        &mut session_files,
    );
    for file in &session_files {
        if let Some(raw) = read_bounded_utf8(file, 2 * 1024 * 1024)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
        {
            let sid = val["id"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| file.file_stem().map(|s| s.to_string_lossy().into_owned()));
            let Some(sid) = sid else {
                continue;
            };
            let own = || {
                ["directory", "cwd", "worktree", "path"]
                    .iter()
                    .filter_map(|k| val[*k].as_str())
            };
            let project = (val["projectID"].as_str()).and_then(|pid| matching_projects.get(pid));
            if session_place(own(), &workspace.root).is_some() || project.is_some() {
                // The first folder the session records, else its project's, the same
                // in every project's scan that finds it.
                let place = own().find_map(recorded_place).or_else(|| project.cloned());
                matching_sessions.insert(sid, place);
            } else {
                other_sessions.insert(sid);
            }
        }
    }

    // 3. Collect candidate part JSON files, scoped to matching sessions via `message/<sid>/`
    // when available so parts from unrelated projects are never opened.
    let part_root = storage.join("part");
    if !is_regular_dir(&part_root) {
        return cov;
    }
    let message_root = storage.join("message");
    let mut part_files = Vec::new();
    // Where the session of each part collected through its messages ran.
    let mut scoped_places = HashMap::new();
    let mut scoped_by_message = false;
    if is_regular_dir(&message_root) && !matching_sessions.is_empty() {
        for (sid, place) in &matching_sessions {
            // A session id names its folder under `message/`, so only a plain file
            // name stays inside the storage.
            if !is_plain_name(sid) {
                continue;
            }
            let msg_dir = message_root.join(sid);
            if !is_regular_dir(&msg_dir) {
                continue;
            }
            let Ok(entries) = fs::read_dir(&msg_dir) else {
                continue;
            };
            scoped_by_message = true;
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_file()
                    || path.extension().is_none_or(|e| e != "json")
                    || !meta.modified().is_ok_and(|m| m >= since)
                {
                    continue;
                }
                if let Some(mid) = path.file_stem() {
                    let before = part_files.len();
                    collect_files_with_ext(
                        &part_root.join(mid),
                        since,
                        1,
                        "json",
                        MAX_TRANSCRIPT_BYTES,
                        &mut part_files,
                    );
                    for file in &part_files[before..] {
                        scoped_places.insert(file.clone(), place.clone());
                    }
                }
            }
        }
    }
    if !scoped_by_message && (!matching_sessions.is_empty() || !is_regular_dir(&message_root)) {
        collect_files_with_ext(
            &part_root,
            since,
            2,
            "json",
            MAX_TRANSCRIPT_BYTES,
            &mut part_files,
        );
    }
    part_files.sort();

    for file in part_files {
        let Some(raw) = read_bounded_utf8(&file, MAX_TRANSCRIPT_BYTES) else {
            continue;
        };
        // Fast prefilter before parsing part JSON.
        if !(raw.contains("\"tool\"") || raw.contains("\"tool-invocation\""))
            || !text_may_mention_shell_tool(&raw)
        {
            continue;
        }
        let Ok(part) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let kind = part["type"].as_str().unwrap_or_default();
        if !matches!(kind, "tool" | "tool-invocation") {
            continue;
        }
        let tool_name = part["tool"]
            .as_str()
            .or_else(|| part["toolName"].as_str())
            .unwrap_or_default();
        if !is_shell_tool_name(tool_name) {
            continue;
        }
        let sid = part["sessionID"]
            .as_str()
            .or_else(|| part["sessionId"].as_str())
            .unwrap_or_default();
        if !sid.is_empty() && other_sessions.contains(sid) {
            continue;
        }
        // Whether the command ran in the workspace, and where: its session's place,
        // or the first folder the part records.
        let at = (!sid.is_empty())
            .then(|| matching_sessions.get(sid).cloned())
            .flatten()
            .or_else(|| scoped_places.get(&file).cloned())
            .or_else(|| {
                let input = ["workdir", "cwd", "directory"].map(|k| &part["state"]["input"][k]);
                let folders = input
                    .into_iter()
                    .chain(["directory", "cwd"].map(|k| &part[k]));
                session_place(folders.filter_map(Value::as_str), &workspace.root).map(Some)
            });
        let Some(place) = at else {
            continue;
        };
        let state = &part["state"];
        let input = if state["input"].is_object() {
            &state["input"]
        } else {
            &part["input"]
        };
        let Some(command) = extract_command_from_args(input) else {
            continue;
        };
        let ts = parse_any_timestamp_ms(&state["time"]["end"])
            .or_else(|| parse_any_timestamp_ms(&state["time"]["start"]))
            .or_else(|| parse_any_timestamp_ms(&part["time"]["created"]));
        if ts.is_some_and(|t| t < since_ms) {
            continue;
        }
        let output = extract_output_text(&state["output"])
            .or_else(|| extract_output_text(&state["metadata"]["output"]))
            .or_else(|| extract_output_text(&part["output"]));
        let Some(output) = output else {
            continue;
        };
        if matches!(state["status"].as_str(), Some("pending" | "running")) && output.is_empty() {
            continue;
        }
        let session_label = if !sid.is_empty() {
            sid.to_owned()
        } else {
            file.parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let bytes = output.len() as u64;
        let content = Value::String(output);
        cov.record(
            (&session_label, place.as_deref()),
            &command,
            &content,
            bytes,
            exclusions,
            justless_hooks::agents::agy_would_route,
        );
    }
    cov
}

/// Locate Cursor's home (`$CURSOR_HOME`, or `~/.cursor`).
fn cursor_home() -> Option<PathBuf> {
    env_non_empty("CURSOR_HOME").or_else(|| user_home().map(|home| home.join(".cursor")))
}

fn cursor_coverage(
    workspace: &Workspace,
    exclusions: &Exclusions,
    since: SystemTime,
    since_ms: u64,
) -> AgentCoverage {
    let Some(base) = cursor_home() else {
        return AgentCoverage::new(
            "cursor",
            "Cursor",
            Some("init --hooks --agent cursor"),
            true,
            None,
        );
    };
    scan_cursor_in(&base, workspace, exclusions, since, since_ms)
}

fn cursor_line_wanted(line: &str, has_pending: bool) -> bool {
    let may_start = (line.contains("\"tool_use\"")
        || line.contains("\"tool_calls\"")
        || line.contains("\"tool_call\"")
        || line.contains("\"toolFormerData\"")
        || line.contains("\"function_call\""))
        && (text_may_mention_shell_tool(line)
            || line.contains("terminal")
            || line.contains("Terminal")
            || line.contains("command")
            || line.contains("Command"));
    let may_finish = has_pending
        && (line.contains("\"tool_result\"")
            || line.contains("\"tool_call_id\"")
            || line.contains("\"tool_output\"")
            || line.contains("\"role\":\"tool\"")
            || line.contains("\"role\": \"tool\"")
            || line.contains("\"output\""));
    may_start || may_finish
}

/// A Cursor shell call waiting for its result: its command, when it was made, and,
/// when it ran in the workspace, where if the transcript records it.
type CursorCall = (String, Option<u64>, Option<Option<PathBuf>>);

fn scan_cursor_in(
    base: &Path,
    workspace: &Workspace,
    exclusions: &Exclusions,
    since: SystemTime,
    since_ms: u64,
) -> AgentCoverage {
    let projects_dir = base.join("projects");
    let mut cov = AgentCoverage::new(
        "cursor",
        "Cursor",
        Some("init --hooks --agent cursor"),
        true,
        Some(projects_dir.clone()),
    );
    let mut files = Vec::new();
    let mut require_explicit_cwd = false;
    if is_regular_dir(&projects_dir)
        && let Ok(entries) = fs::read_dir(&projects_dir)
    {
        for entry in entries.flatten() {
            let proj_dir = entry.path();
            if !is_regular_dir(&proj_dir) {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            if !slug_matches_workspace(&dir_name, &workspace.root) {
                continue;
            }
            let transcripts_dir = proj_dir.join("agent-transcripts");
            if is_regular_dir(&transcripts_dir) {
                collect_files_with_ext(&transcripts_dir, since, 3, "jsonl", u64::MAX, &mut files);
            }
        }
    } else if is_regular_dir(&base.join("agent-transcripts")) {
        require_explicit_cwd = !base
            .file_name()
            .is_some_and(|n| slug_matches_workspace(&n.to_string_lossy(), &workspace.root));
        collect_files_with_ext(
            &base.join("agent-transcripts"),
            since,
            3,
            "jsonl",
            u64::MAX,
            &mut files,
        );
    }
    files.sort();

    for file in files {
        let session = file
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut pending: HashMap<String, CursorCall> = HashMap::new();
        let mut anonymous: VecDeque<CursorCall> = VecDeque::new();
        for_each_jsonl_line(&file, None, |_, line| {
            let has_pending = !pending.is_empty() || !anonymous.is_empty();
            if !cursor_line_wanted(line, has_pending) {
                return true;
            }
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                return true;
            };
            let line_cwd = entry["cwd"]
                .as_str()
                .or_else(|| entry["workingDirectory"].as_str())
                .or_else(|| entry["working_directory"].as_str());
            // Whether the line's commands ran in the workspace, and where when the
            // line records it.
            let line_place = match line_cwd {
                Some(cwd) if Path::new(cwd).is_absolute() => {
                    place_in(cwd, &workspace.root).map(Some)
                }
                _ => (!require_explicit_cwd).then_some(None),
            };
            let line_ts = parse_any_timestamp_ms(&entry["timestamp"])
                .or_else(|| parse_any_timestamp_ms(&entry["createdAt"]));

            let check_call_cwd = |args: &Value| -> Option<Option<PathBuf>> {
                let arg_cwd = args["working_directory"]
                    .as_str()
                    .or_else(|| args["workingDirectory"].as_str())
                    .or_else(|| args["cwd"].as_str());
                match arg_cwd {
                    Some(cwd) if Path::new(cwd).is_absolute() => {
                        place_in(cwd, &workspace.root).map(Some)
                    }
                    _ => line_place.clone(),
                }
            };

            // Shape 1: Anthropic-style content blocks under `message.content` or `content`.
            if let Some(parts) = entry["message"]["content"]
                .as_array()
                .or_else(|| entry["content"].as_array())
            {
                for part in parts {
                    match part["type"].as_str() {
                        Some("tool_use")
                            if part["name"].as_str().is_some_and(is_shell_tool_name) =>
                        {
                            if let Some(command) = extract_command_from_args(&part["input"]) {
                                let at = check_call_cwd(&part["input"]);
                                if let Some(id) = part["id"].as_str() {
                                    pending.insert(id.to_owned(), (command, line_ts, at));
                                } else {
                                    anonymous.push_back((command, line_ts, at));
                                }
                            }
                        }
                        Some("tool_result") => {
                            let matched = match part["tool_use_id"].as_str() {
                                Some(id) => pending.remove(id),
                                None => anonymous.pop_front(),
                            };
                            if let Some((command, call_ts, at)) = matched {
                                let ts = line_ts.or(call_ts);
                                let Some(place) = at.filter(|_| ts.is_none_or(|t| t >= since_ms))
                                else {
                                    continue;
                                };
                                let content_owned;
                                let (record_content, bytes) = match &part["content"] {
                                    Value::String(s) => (&part["content"], s.len() as u64),
                                    Value::Array(_) => {
                                        (&part["content"], text_bytes(&part["content"]))
                                    }
                                    other => {
                                        let text = extract_output_text(other).unwrap_or_default();
                                        let len = text.len() as u64;
                                        content_owned = Value::String(text);
                                        (&content_owned, len)
                                    }
                                };
                                cov.record(
                                    (&session, place.as_deref()),
                                    &command,
                                    record_content,
                                    bytes,
                                    exclusions,
                                    cursor_would_route,
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }

            // Shape 2: OpenAI-style `tool_calls` + `role: "tool"`.
            if let Some(tool_calls) = entry["tool_calls"]
                .as_array()
                .or_else(|| entry["message"]["tool_calls"].as_array())
            {
                for tc in tool_calls {
                    let name = tc["function"]["name"]
                        .as_str()
                        .or_else(|| tc["name"].as_str())
                        .unwrap_or_default();
                    if !is_shell_tool_name(name) {
                        continue;
                    }
                    let args_val = if !tc["function"]["arguments"].is_null() {
                        &tc["function"]["arguments"]
                    } else if !tc["arguments"].is_null() {
                        &tc["arguments"]
                    } else {
                        &tc["args"]
                    };
                    if let Some(command) = extract_command_from_args(args_val) {
                        let parsed_args = match args_val {
                            Value::String(s) => {
                                serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
                            }
                            other => other.clone(),
                        };
                        let at = check_call_cwd(&parsed_args);
                        if let Some(id) = tc["id"].as_str() {
                            pending.insert(id.to_owned(), (command, line_ts, at));
                        } else {
                            anonymous.push_back((command, line_ts, at));
                        }
                    }
                }
            }
            let role = entry["role"]
                .as_str()
                .or_else(|| entry["message"]["role"].as_str());
            if role == Some("tool") {
                let id = entry["tool_call_id"]
                    .as_str()
                    .or_else(|| entry["message"]["tool_call_id"].as_str());
                let matched = match id {
                    Some(id) => pending.remove(id),
                    None => anonymous.pop_front(),
                };
                if let Some((command, call_ts, at)) = matched {
                    let ts = line_ts.or(call_ts);
                    if let Some(place) = at.filter(|_| ts.is_none_or(|t| t >= since_ms)) {
                        let content = if !entry["content"].is_null() {
                            &entry["content"]
                        } else {
                            &entry["message"]["content"]
                        };
                        let output = extract_output_text(content).unwrap_or_default();
                        record_cursor_output(
                            &mut cov,
                            &session,
                            place.as_deref(),
                            &command,
                            output,
                            exclusions,
                        );
                    }
                }
            }

            // Shape 3: Flat Cursor `tool_call` / `tool_use` / `tool_result` event lines.
            match entry["type"].as_str() {
                Some("tool_call" | "tool_use") => {
                    let name = entry["tool"]
                        .as_str()
                        .or_else(|| entry["name"].as_str())
                        .unwrap_or_default();
                    if is_shell_tool_name(name) {
                        let args_val = if !entry["args"].is_null() {
                            &entry["args"]
                        } else if !entry["input"].is_null() {
                            &entry["input"]
                        } else {
                            &entry["arguments"]
                        };
                        if let Some(command) = extract_command_from_args(args_val) {
                            let at = check_call_cwd(args_val);
                            let immediate = extract_output_text(&entry["output"])
                                .or_else(|| extract_output_text(&entry["result"]));
                            if let Some(output) = immediate {
                                if let Some(place) = at
                                    .as_ref()
                                    .filter(|_| line_ts.is_none_or(|t| t >= since_ms))
                                {
                                    record_cursor_output(
                                        &mut cov,
                                        &session,
                                        place.as_deref(),
                                        &command,
                                        output,
                                        exclusions,
                                    );
                                }
                            } else if let Some(id) =
                                entry["id"].as_str().or_else(|| entry["call_id"].as_str())
                            {
                                pending.insert(id.to_owned(), (command, line_ts, at));
                            } else {
                                anonymous.push_back((command, line_ts, at));
                            }
                        }
                    }
                }
                Some("tool_result" | "tool_output") => {
                    let id = entry["tool_use_id"]
                        .as_str()
                        .or_else(|| entry["call_id"].as_str())
                        .or_else(|| entry["id"].as_str());
                    let matched = match id {
                        Some(id) => pending.remove(id),
                        None => anonymous.pop_front(),
                    };
                    if let Some((command, call_ts, at)) = matched {
                        let ts = line_ts.or(call_ts);
                        if let Some(place) = at.filter(|_| ts.is_none_or(|t| t >= since_ms)) {
                            let output = extract_output_text(&entry["output"])
                                .or_else(|| extract_output_text(&entry["result"]))
                                .or_else(|| extract_output_text(&entry["content"]))
                                .unwrap_or_default();
                            record_cursor_output(
                                &mut cov,
                                &session,
                                place.as_deref(),
                                &command,
                                output,
                                exclusions,
                            );
                        }
                    }
                }
                _ => {}
            }

            // Shape 4: Embedded `toolFormerData` record.
            if let Some(tfd) = entry.get("toolFormerData").filter(|v| v.is_object())
                && let Some(name) = tfd["name"].as_str()
                && is_shell_tool_name(name)
            {
                let args_val = if !tfd["rawArgs"].is_null() {
                    &tfd["rawArgs"]
                } else {
                    &tfd["params"]
                };
                if let Some(command) = extract_command_from_args(args_val)
                    && let Some(place) = &line_place
                    && line_ts.is_none_or(|t| t >= since_ms)
                    && let Some(output) = extract_output_text(&tfd["result"])
                {
                    record_cursor_output(
                        &mut cov,
                        &session,
                        place.as_deref(),
                        &command,
                        output,
                        exclusions,
                    );
                }
            }
            true
        });
    }
    cov
}

/// Whether the Cursor `preToolUse` hook would route `command`: Tier 1
/// auto-allow or Tier 2 ask-safe single-line command/chain, matching
/// `justless_hooks::agents::client_command` (`script: false`, `mixed: true`,
/// `ask_safe: true`, `pipes: true`).
fn cursor_would_route(command: &str, exclusions: &Exclusions) -> bool {
    !command.contains('\n') && justless_hooks::agents::agy_would_route(command, exclusions)
}

fn record_cursor_output(
    cov: &mut AgentCoverage,
    session: &str,
    place: Option<&Path>,
    command: &str,
    output: String,
    exclusions: &Exclusions,
) {
    let bytes = output.len() as u64;
    let content_val = Value::String(output);
    cov.record(
        (session, place),
        command,
        &content_val,
        bytes,
        exclusions,
        cursor_would_route,
    );
}

fn vscode_extension_task_dirs(env_override: &str, extension_id: &str) -> Vec<PathBuf> {
    if let Some(dir) = env_non_empty(env_override) {
        return vec![dir];
    }
    let mut roots = Vec::new();
    if let Some(xdg) = env_non_empty("XDG_CONFIG_HOME") {
        roots.push(xdg);
    }
    if let Some(home) = user_home() {
        roots.push(home.join(".config"));
        roots.push(home.join("Library/Application Support"));
    }
    if let Some(appdata) = env_non_empty("APPDATA") {
        roots.push(appdata);
    }
    let mut dirs = Vec::new();
    for base in roots {
        for editor in ["Code", "Code - Insiders", "Cursor"] {
            let candidate = base
                .join(editor)
                .join("User/globalStorage")
                .join(extension_id)
                .join("tasks");
            if is_regular_dir(&candidate) && !dirs.contains(&candidate) {
                dirs.push(candidate);
            }
        }
    }
    dirs
}

fn cline_coverage(
    tasks: &mut Tasks,
    workspace: &Workspace,
    exclusions: &Exclusions,
    since: SystemTime,
    since_ms: u64,
) -> AgentCoverage {
    let dirs = vscode_extension_task_dirs("CLINE_TASKS_DIR", "saoudrizwan.claude-dev");
    let client = ("cline", "Cline", Some("init --agent cline"));
    scan_cline_like_in(
        tasks,
        &dirs,
        client,
        workspace,
        exclusions,
        (since, since_ms),
    )
}

fn roo_coverage(
    tasks: &mut Tasks,
    workspace: &Workspace,
    exclusions: &Exclusions,
    since: SystemTime,
    since_ms: u64,
) -> AgentCoverage {
    let dirs = vscode_extension_task_dirs("ROO_TASKS_DIR", "rooveterinaryinc.roo-cline");
    let client = ("roo", "Roo Code", Some("init --agent roo"));
    scan_cline_like_in(
        tasks,
        &dirs,
        client,
        workspace,
        exclusions,
        (since, since_ms),
    )
}

fn extract_cline_cwd_from_text(text: &str) -> Option<&str> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# Current Working Directory (")
            && let Some(path) = rest.strip_suffix(')')
        {
            return Some(path.trim());
        }
        if let Some(rest) = trimmed.strip_prefix("Current Working Directory:") {
            return Some(rest.trim());
        }
    }
    None
}

/// The folders a Cline or Roo Code conversation records working in, in order:
/// each message's `cwd` and `workspace`, then the working directory its text names.
fn cline_folders(messages: &[Value]) -> impl Iterator<Item = &str> {
    messages.iter().flat_map(|msg| {
        let keys = ["cwd", "workspace"]
            .into_iter()
            .filter_map(move |key| msg[key].as_str());
        let texts: Box<dyn Iterator<Item = &str>> = match &msg["content"] {
            Value::String(text) => Box::new(std::iter::once(text.as_str())),
            Value::Array(parts) => Box::new(parts.iter().filter_map(|p| p["text"].as_str())),
            _ => Box::new(std::iter::empty()),
        };
        keys.chain(texts.filter_map(extract_cline_cwd_from_text))
    })
}

fn extract_xml_commands(text: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut rest = text;
    while let Some((_, after_open)) = rest.split_once("<execute_command>") {
        let Some((block, after_close)) = after_open.split_once("</execute_command>") else {
            break;
        };
        if let Some((_, after_cmd)) = block.split_once("<command>")
            && let Some((cmd, _)) = after_cmd.split_once("</command>")
        {
            let trimmed = cmd.trim();
            if !trimmed.is_empty() {
                commands.push(trimmed.to_owned());
            }
        }
        rest = after_close;
    }
    commands
}

/// The Cline and Roo Code task conversations one run has read, each read and
/// parsed once however many projects `discover --all` scans.
#[derive(Default)]
pub struct Tasks(HashMap<PathBuf, Option<TaskRead>>);

/// What a task's conversation holds for `discover`.
struct TaskRead {
    /// The folders it records working in, in order, or `None` when it was not
    /// parsed because it names no shell tool.
    folders: Option<Vec<String>>,
    /// Its shell commands in the window.
    calls: Vec<Seen>,
}

impl Tasks {
    /// The conversation in `history`, read once. `folders` asks for the folders of
    /// one that names no shell tool too; `None` when it cannot be read or parsed.
    fn read(&mut self, history: &Path, since_ms: u64, folders: bool) -> Option<&TaskRead> {
        let unread = self
            .0
            .get(history)
            .is_none_or(|read| folders && read.as_ref().is_some_and(|read| read.folders.is_none()));
        if unread {
            let read = TaskRead::load(history, since_ms, folders);
            self.0.insert(history.to_path_buf(), read);
        }
        self.0.get(history)?.as_ref()
    }
}

impl TaskRead {
    fn load(history: &Path, since_ms: u64, folders: bool) -> Option<Self> {
        let raw = read_bounded_utf8(history, MAX_TRANSCRIPT_BYTES)?;
        // Fast prefilter before JSON parsing.
        let shell = text_may_mention_shell_tool(&raw);
        if !shell && !folders {
            return Some(Self {
                folders: None,
                calls: Vec::new(),
            });
        }
        let Ok(Value::Array(messages)) = serde_json::from_str::<Value>(&raw) else {
            return None;
        };
        let calls = if shell {
            task_calls(&messages, since_ms)
        } else {
            Vec::new()
        };
        Some(Self {
            folders: Some(cline_folders(&messages).map(str::to_owned).collect()),
            calls,
        })
    }
}

/// The shell commands a Cline or Roo Code conversation ran at or after `since_ms`,
/// in order.
fn task_calls(messages: &[Value], since_ms: u64) -> Vec<Seen> {
    let mut calls = Vec::new();
    let mut pending_structured: HashMap<String, String> = HashMap::new();
    let mut pending_xml: VecDeque<String> = VecDeque::new();
    for msg in messages {
        if let Some(ts) =
            parse_any_timestamp_ms(&msg["ts"]).or_else(|| parse_any_timestamp_ms(&msg["timestamp"]))
            && ts < since_ms
        {
            continue;
        }
        let role = msg["role"].as_str().unwrap_or_default();
        match &msg["content"] {
            Value::String(s) => {
                if role == "assistant" {
                    for cmd in extract_xml_commands(s) {
                        pending_xml.push_back(cmd);
                    }
                } else if role == "user"
                    && !pending_xml.is_empty()
                    && (s.contains("[execute_command") || s.contains("Command executed"))
                    && let Some(cmd) = pending_xml.pop_front()
                {
                    let bytes = s.len() as u64;
                    let content = Value::String(s.clone());
                    calls.extend(Seen::of(&cmd, &content, bytes));
                }
            }
            Value::Array(parts) => {
                for part in parts {
                    match part["type"].as_str() {
                        Some("tool_use")
                            if part["name"].as_str().is_some_and(is_shell_tool_name) =>
                        {
                            if let (Some(id), Some(cmd)) = (
                                part["id"].as_str(),
                                extract_command_from_args(&part["input"]),
                            ) {
                                pending_structured.insert(id.to_owned(), cmd);
                            }
                        }
                        Some("tool_result") => {
                            if let Some(cmd) = part["tool_use_id"]
                                .as_str()
                                .and_then(|id| pending_structured.remove(id))
                            {
                                let content = &part["content"];
                                let bytes = text_bytes(content);
                                calls.extend(Seen::of(&cmd, content, bytes));
                            }
                        }
                        Some("text") => {
                            if let Some(s) = part["text"].as_str() {
                                if role == "assistant" {
                                    for cmd in extract_xml_commands(s) {
                                        pending_xml.push_back(cmd);
                                    }
                                } else if role == "user"
                                    && !pending_xml.is_empty()
                                    && (s.contains("[execute_command")
                                        || s.contains("Command executed"))
                                    && let Some(cmd) = pending_xml.pop_front()
                                {
                                    let bytes = s.len() as u64;
                                    let content = Value::String(s.to_owned());
                                    calls.extend(Seen::of(&cmd, &content, bytes));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    calls
}

/// The commands of the Cline or Roo Code (`client`: key, name and setup hint)
/// tasks under `tasks_dirs` that ran in `workspace`, each task's conversation read
/// once per run through `tasks`.
fn scan_cline_like_in(
    tasks: &mut Tasks,
    tasks_dirs: &[PathBuf],
    (key, name, install_hint): (&'static str, &'static str, Option<&'static str>),
    workspace: &Workspace,
    exclusions: &Exclusions,
    (since, since_ms): (SystemTime, u64),
) -> AgentCoverage {
    let mut cov = AgentCoverage::new(key, name, install_hint, false, tasks_dirs.first().cloned());
    for tasks_dir in tasks_dirs {
        if !is_regular_dir(tasks_dir) {
            continue;
        }
        let Ok(task_entries) = fs::read_dir(tasks_dir) else {
            continue;
        };
        for task_entry in task_entries.flatten() {
            let task_dir = task_entry.path();
            if !is_regular_dir(&task_dir) {
                continue;
            }
            let hist_path = task_dir.join("api_conversation_history.json");
            let Ok(meta) = fs::symlink_metadata(&hist_path) else {
                continue;
            };
            if !meta.is_file()
                || meta.len() > MAX_TRANSCRIPT_BYTES
                || !meta.modified().is_ok_and(|m| m >= since)
            {
                continue;
            }
            let task_id = task_entry.file_name().to_string_lossy().into_owned();
            // Optional `task_metadata.json` lets us reject unrelated workspaces early,
            // and says where in the workspace the task ran.
            let mut ws_match = DirMatch::InspectFile;
            let mut place = None;
            if let Some(meta_raw) =
                read_bounded_utf8(&task_dir.join("task_metadata.json"), 1024 * 1024)
                && let Ok(meta_val) = serde_json::from_str::<Value>(&meta_raw)
            {
                let explicit: Vec<&str> = ["cwd", "workspace", "root", "projectRoot"]
                    .iter()
                    .filter_map(|k| meta_val[*k].as_str())
                    .collect();
                if !explicit.is_empty() {
                    place = session_place(explicit, &workspace.root);
                    ws_match = if place.is_some() {
                        DirMatch::Matched
                    } else {
                        DirMatch::Rejected
                    };
                }
            }
            if ws_match == DirMatch::Rejected {
                continue;
            }
            let Some(read) = tasks.read(&hist_path, since_ms, false) else {
                continue;
            };
            if read.calls.is_empty() {
                continue;
            }
            if ws_match == DirMatch::InspectFile {
                let folders = read.folders.iter().flatten().map(String::as_str);
                place = session_place(folders, &workspace.root);
            }
            let Some(place) = place else {
                continue;
            };
            for seen in &read.calls {
                let at = (task_id.as_str(), Some(place.as_path()));
                cov.count_seen(
                    at,
                    seen,
                    exclusions,
                    justless_hooks::agents::agy_would_route,
                );
            }
        }
    }
    cov
}

fn claude_line_wanted(line: &str, calls: &HashMap<String, Call>) -> bool {
    if line.starts_with(CLAUDE_BLOB_PREFIX) {
        return false;
    }
    line.contains("\"permissionMode\"")
        || (line.contains("\"tool_use\"") && line.contains("\"Bash\""))
        || (!calls.is_empty()
            && line.contains("\"tool_result\"")
            && ids_may_match(calls.keys().map(String::as_str), calls.len(), line))
}

struct ClaudeScanContext<'a> {
    workspace: &'a Workspace,
    first_date: &'a str,
    plan: bool,
    exclusions: &'a Exclusions,
    post_run: Option<&'a (Exclusions, (usize, u64))>,
    rules: Option<justless_hooks::claude_permissions::Rules>,
    session_modes: HashMap<String, BTreeSet<String>>,
    groups: Groups,
    unrouted: BTreeMap<String, PlanEntry>,
    sessions: BTreeSet<String>,
    /// Each session's commands by the folder each ran in.
    parts: BTreeMap<Part, Groups>,
    /// Where each folder a line records lies in the project, `None` when outside it.
    places: HashMap<String, Option<PathBuf>>,
}

impl ClaudeScanContext<'_> {
    /// Where the recorded folder `cwd` lies in the project, `None` when it lies
    /// outside, worked out once per folder.
    fn place(&mut self, cwd: &str) -> Option<PathBuf> {
        if let Some(known) = self.places.get(cwd) {
            return known.clone();
        }
        let place = place_in(cwd, &self.workspace.root);
        self.places.insert(cwd.to_owned(), place.clone());
        place
    }
}

fn scan_claude_file(
    ctx: &mut ClaudeScanContext<'_>,
    file: &Path,
    session: &str,
    own: bool,
    use_prefilter: bool,
    mut parsed_lines: Option<&mut usize>,
) {
    // A subagent takes its session's mode when the session recorded only one.
    let mut mode = ctx
        .session_modes
        .get(session)
        .filter(|modes| modes.len() == 1)
        .and_then(|modes| modes.first().cloned());
    let mut calls: HashMap<String, Call> = HashMap::new();
    for_each_jsonl_line(file, None, |_, line| {
        if use_prefilter && !claude_line_wanted(line, &calls) {
            return true;
        }
        if let Some(count) = parsed_lines.as_deref_mut() {
            *count += 1;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return true;
        };
        if let Some(recorded) = entry["permissionMode"].as_str() {
            mode = Some(recorded.to_owned());
            if own {
                ctx.session_modes
                    .entry(session.to_owned())
                    .or_default()
                    .insert(recorded.to_owned());
            }
        }
        // A line in a folder outside the project is another project's, by the
        // folder's real path, so one reached through a symlink or `..` counts where
        // it is.
        let place = match entry["cwd"].as_str() {
            Some(cwd) => match ctx.place(cwd) {
                None => return true,
                place => place,
            },
            None => None,
        };
        let date = entry["timestamp"]
            .as_str()
            .unwrap_or("")
            .get(..10)
            .unwrap_or("");
        let Some(parts) = entry["message"]["content"].as_array() else {
            return true;
        };
        for part in parts {
            match part["type"].as_str() {
                Some("tool_use") if part["name"] == "Bash" => {
                    if let (Some(id), Some(command)) =
                        (part["id"].as_str(), part["input"]["command"].as_str())
                    {
                        calls.insert(
                            id.to_owned(),
                            Call {
                                command: command.to_owned(),
                                date: date.to_owned(),
                                mode: mode.clone(),
                                place: place.clone(),
                            },
                        );
                    }
                }
                Some("tool_result") => {
                    let Some(call) = part["tool_use_id"].as_str().and_then(|id| calls.remove(id))
                    else {
                        continue;
                    };
                    if call.date.as_str() < ctx.first_date
                        || command_disables_justless(&call.command)
                    {
                        continue;
                    }
                    let content = &part["content"];
                    // Keep only the program and a known subcommand.
                    let label = discover_label(&call.command);
                    let route = if routed(&call.command, &label, content) {
                        Route::ThroughJustless
                    } else {
                        let route = Route::unrouted(
                            &call.command,
                            &label,
                            ctx.exclusions,
                            true,
                            justless_hooks::agents::would_route,
                        );
                        // Without a recorded mode the hook rewrites as it always has.
                        let left = route == Route::SupportedNotRouted
                            && call.mode.as_deref().is_some_and(|mode| {
                                let rules = ctx.rules.get_or_insert_with(|| {
                                    let root = &ctx.workspace.root;
                                    justless_hooks::claude_permissions::load(
                                        &justless_hooks::claude_permissions::Sources::locate(
                                            root, root,
                                        ),
                                    )
                                });
                                justless_hooks::agents::left_by_permissions(
                                    &call.command,
                                    mode,
                                    rules,
                                )
                            });
                        // In auto mode the hook leaves every command, whatever the rules.
                        let route = match call.mode.as_deref() {
                            _ if !left => route,
                            Some("auto") => Route::LeftInAutoMode,
                            _ => Route::LeftByPermissions,
                        };
                        after_running(
                            route,
                            &call.command,
                            &entry,
                            part,
                            ctx.post_run,
                            &ctx.workspace.root,
                        )
                    };
                    let bytes = text_bytes(content);
                    // Excluded commands stay as written by choice.
                    if ctx.plan && !matches!(route, Route::ThroughJustless | Route::Excluded) {
                        let entry = ctx.unrouted.entry(label.clone()).or_default();
                        entry.commands += 1;
                        entry.bytes += bytes;
                        if route == Route::LeftByPermissions {
                            entry.left_commands += 1;
                            entry.left_bytes += bytes;
                        }
                        if route == Route::LeftInAutoMode {
                            entry.auto_commands += 1;
                            entry.auto_bytes += bytes;
                        }
                        if route == Route::CompactedAfterRunning {
                            entry.after_commands += 1;
                            entry.after_bytes += bytes;
                        }
                        // The command hook would route it, or the post-run hook would compact it.
                        if matches!(
                            route,
                            Route::SupportedNotRouted | Route::CompactedAfterRunning
                        ) {
                            entry.now_commands += 1;
                            entry.now_bytes += bytes;
                        }
                    }
                    ctx.sessions.insert(session.to_owned());
                    count(
                        &mut ctx.groups,
                        &mut ctx.parts,
                        (session, call.place.as_deref().or(place.as_deref())),
                        (route, &label, bytes),
                    );
                }
                _ => {}
            }
        }
        true
    });
}

struct DiscoverReport {
    claude_dir: Option<PathBuf>,
    claude_sessions: BTreeSet<String>,
    claude_parts: BTreeMap<Part, Groups>,
    claude_groups: Groups,
    claude_unrouted: BTreeMap<String, PlanEntry>,
    claude_unreadable_permissions: bool,
    codex: crate::rollouts::Coverage,
    agy: crate::agy_sessions::Coverage,
    agents: Vec<AgentCoverage>,
}

impl DiscoverReport {
    fn all_clients(&self) -> Vec<(&'static str, &BTreeMap<Route, Group>)> {
        let mut clients: Vec<(&'static str, &BTreeMap<Route, Group>)> = vec![
            ("claude", &self.claude_groups),
            ("codex", &self.codex.groups),
            ("agy", &self.agy.groups),
        ];
        for agent in &self.agents {
            clients.push((agent.key, &agent.groups));
        }
        clients
    }

    fn to_json(&self, days: u64, plan: bool) -> Value {
        let total: u64 = self.claude_groups.values().map(|g| g.commands).sum();
        let output: u64 = self.claude_groups.values().map(|g| g.output_bytes).sum();
        let clients = self.all_clients();
        let mut report = serde_json::json!({
            "days": days,
            "transcripts": self.claude_dir,
            "sessions": self.claude_sessions.len(),
            "commands": total,
            "output_bytes": output,
            "token_estimate": format!(
                "UTF-8 bytes / {:.2}, the bytes per token measured for command output",
                justless_core::tokens_core::Content::Logs.bytes_per_token()
            ),
            "plan": plan.then(|| {
                let mut entries: Vec<_> = self.claude_unrouted.iter().collect();
                entries.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then(a.0.cmp(b.0)));
                entries.into_iter().map(|(label, e)| serde_json::json!({
                    "label": label,
                    "commands": e.commands,
                    "output_bytes": e.bytes,
                    "compactable_now_commands": e.now_commands,
                    "compactable_now_bytes": e.now_bytes,
                    "compacted_after_running_commands": e.after_commands,
                    "compacted_after_running_bytes": e.after_bytes,
                    "left_by_permissions_commands": e.left_commands,
                    "left_by_permissions_bytes": e.left_bytes,
                    "left_in_auto_mode_commands": e.auto_commands,
                    "left_in_auto_mode_bytes": e.auto_bytes,
                })).collect::<Vec<_>>()
            }),
            "groups": groups_json(&self.claude_groups),
            "what_if": what_if_json(&self.claude_groups),
            "top_opportunities": opportunities_json_for(&clients),
            "codex": self.codex.json(),
            "agy": self.agy.json(),
        });
        if plan && let Some(obj) = report.as_object_mut() {
            obj.insert(
                "unsupported_opportunities".to_owned(),
                Value::Array(unsupported_opportunities_json_for(&clients)),
            );
        }
        if let Some(obj) = report.as_object_mut() {
            for agent in &self.agents {
                obj.insert(agent.key.to_owned(), agent.json());
            }
        }
        report
    }

    fn to_text(&self, workspace: &Workspace, days: u64, plan: bool) -> String {
        let mut out = String::new();
        let total: u64 = self.claude_groups.values().map(|g| g.commands).sum();
        let output: u64 = self.claude_groups.values().map(|g| g.output_bytes).sum();
        let clients = self.all_clients();

        if total == 0 {
            if let Some(dir) = &self.claude_dir {
                let _ = writeln!(
                    out,
                    "No Claude Code shell commands found for this workspace in the last {days} day(s) under {}.",
                    dir.display()
                );
            } else {
                let _ = writeln!(
                    out,
                    "No Claude Code shell commands found for this workspace in the last {days} day(s)."
                );
            }
        } else {
            let _ = writeln!(
                out,
                "Claude Code ran {total} shell command(s) here in the last {days} day(s), across {} session(s), returning {} of output.",
                self.claude_sessions.len(),
                human_bytes(output)
            );
            write_groups(&mut out, &self.claude_groups);
            write_what_if(&mut out, &self.claude_groups);
            if plan {
                let mut entries: Vec<_> = self.claude_unrouted.iter().collect();
                entries.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then(a.0.cmp(b.0)));
                let _ = writeln!(
                    out,
                    "\nUnrouted output by command family, largest first (labels only, no commands):"
                );
                for (label, entry) in entries.iter().take(12) {
                    let after = if entry.after_bytes > 0 {
                        format!(", {} of it after running", human_bytes(entry.after_bytes))
                    } else {
                        String::new()
                    };
                    let mut left = if entry.left_bytes > 0 {
                        format!(
                            " · {} left to permission rules",
                            human_bytes(entry.left_bytes)
                        )
                    } else {
                        String::new()
                    };
                    if entry.auto_bytes > 0 {
                        let _ = write!(
                            left,
                            " · {} left in auto mode",
                            human_bytes(entry.auto_bytes)
                        );
                    }
                    let now = if entry.now_bytes > 0 {
                        format!(
                            " · {} would compact now with a hook or `run --`{after}",
                            human_bytes(entry.now_bytes)
                        )
                    } else {
                        String::new()
                    };
                    let _ = writeln!(
                        out,
                        "  {label} ×{} ({}){now}{left}",
                        entry.commands,
                        human_bytes(entry.bytes)
                    );
                }
            }
            if self.claude_groups.contains_key(&Route::SupportedNotRouted)
                || self
                    .claude_groups
                    .contains_key(&Route::CompactedAfterRunning)
            {
                let _ = writeln!(
                    out,
                    "\nSupported commands reached the agent unfiltered. Install or refresh hooks with `{} init --hooks --agent claude`, then start a new session.",
                    workspace.justless()
                );
            }
            if self.claude_groups.contains_key(&Route::LeftByPermissions) {
                let _ = writeln!(
                    out,
                    "\nThe command hook leaves a supported command for Claude Code to judge when an ask or deny rule might match it, and in default, acceptEdits and dontAsk modes when no allow rule covers it. Allow the commands you run, such as Bash(cargo test *), rather than Bash(justless …), to route them.{}",
                    if self.claude_unreadable_permissions {
                        " A Claude Code settings file cannot be read, so the hook leaves every command; `justless doctor` names it."
                    } else {
                        ""
                    }
                );
            }
            if self.claude_groups.contains_key(&Route::LeftInAutoMode) {
                let _ = writeln!(
                    out,
                    "\nIn auto mode the command hook leaves every command as written, since auto mode refuses a call whose input a hook changed, together with the other calls of the same response. The post-run hook compacts long successful output instead, and a build or test typed as `{} run -- CMD` is compacted whether it passes or fails.",
                    workspace.justless()
                );
            }
        }
        write_codex(&mut out, workspace, &self.codex, days, plan);
        write_agy(&mut out, workspace, &self.agy, days, plan);
        for agent in &self.agents {
            write_agent(&mut out, workspace, agent, days, plan);
        }
        if plan {
            write_top_opportunities(&mut out, &workspace.justless(), &clients);
        }
        out
    }
}

/// The transcripts `discover` reads: those written in the last `days` days.
struct Window {
    since: SystemTime,
    since_ms: u64,
    first_date: String,
}

impl Window {
    fn new(days: u64) -> Self {
        let since_ms = now_ms().saturating_sub(days.saturating_mul(86_400_000));
        Self {
            since: SystemTime::now()
                .checked_sub(Duration::from_secs(days.saturating_mul(86_400)))
                .unwrap_or(SystemTime::UNIX_EPOCH),
            since_ms,
            first_date: utc_date(since_ms),
        }
    }
}

/// What `discover` finds for `workspace` in `window`: Claude Code sessions from the
/// transcript folders `claude_dirs`, and every other client's sessions there, with
/// the Cline and Roo Code tasks read once per run through `tasks`.
fn scan(
    workspace: &Workspace,
    window: &Window,
    plan: bool,
    claude_dirs: Vec<PathBuf>,
    tasks: &mut Tasks,
) -> DiscoverReport {
    let (since, since_ms) = (window.since, window.since_ms);
    let exclusions = Exclusions::of(workspace).unwrap_or_default();
    let codex = crate::rollouts::coverage(workspace, since_ms);
    let agy = crate::agy_sessions::coverage(workspace, since_ms);
    let agents = vec![
        gemini_coverage(workspace, &exclusions, since, since_ms),
        opencode_coverage(workspace, &exclusions, since, since_ms),
        cursor_coverage(workspace, &exclusions, since, since_ms),
        cline_coverage(tasks, workspace, &exclusions, since, since_ms),
        roo_coverage(tasks, workspace, &exclusions, since, since_ms),
    ];

    // The post-run hook leaves every result while either fails to load.
    let post_run = Exclusions::of(workspace).ok().zip(
        workspace
            .settings()
            .ok()
            .map(|settings| (settings.context_budget, settings.read_outline_lines)),
    );
    let mut ctx = ClaudeScanContext {
        workspace,
        first_date: &window.first_date,
        plan,
        exclusions: &exclusions,
        post_run: post_run.as_ref(),
        rules: None,
        session_modes: HashMap::new(),
        groups: BTreeMap::new(),
        unrouted: BTreeMap::new(),
        sessions: BTreeSet::new(),
        parts: BTreeMap::new(),
        places: HashMap::new(),
    };
    for dir in &claude_dirs {
        // Sessions keep subagent transcripts under <session>/subagents/, and workflow
        // subagents one level deeper under subagents/workflows/<run>/.
        let mut files = Vec::new();
        transcripts(dir, since, 6, &mut files);
        // Each session's own transcript first, so its subagents can take its mode.
        files.sort_by_cached_key(|file| (file.parent() != Some(dir.as_path()), file.clone()));
        for file in &files {
            // <session>.jsonl and everything under <session>/ belong to one session.
            let session = file
                .strip_prefix(dir)
                .ok()
                .and_then(|relative| relative.components().next())
                .map(|first| {
                    let name = first.as_os_str().to_string_lossy();
                    name.strip_suffix(".jsonl").unwrap_or(&name).to_owned()
                })
                .unwrap_or_default();
            let own = file.parent() == Some(dir.as_path());
            scan_claude_file(&mut ctx, file, &session, own, true, None);
        }
    }

    DiscoverReport {
        claude_dir: claude_dirs.into_iter().next(),
        claude_sessions: ctx.sessions,
        claude_parts: ctx.parts,
        claude_groups: ctx.groups,
        claude_unrouted: ctx.unrouted,
        claude_unreadable_permissions: ctx.rules.as_ref().is_some_and(|r| !r.broken().is_empty()),
        codex,
        agy,
        agents,
    }
}

pub fn discover(workspace: &Workspace, days: u64, as_json: bool, plan: bool) -> Result<()> {
    let window = Window::new(days);
    let claude_dir = transcript_dir(&workspace.root);
    let claude_dirs = claude_dir.into_iter().collect();
    let report = scan(workspace, &window, plan, claude_dirs, &mut Tasks::default());
    let any_agent_home = report.claude_dir.is_some()
        || report.codex.scan.home.is_some()
        || report.agy.scan.home.is_some()
        || report.agents.iter().any(|a| a.root.is_some());
    if !any_agent_home {
        anyhow::bail!("cannot locate the Claude Code configuration directory");
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report.to_json(days, plan))?
        );
    } else {
        print!("{}", report.to_text(workspace, days, plan));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `discover --all`

/// A folder a client recorded a session working in, as it wrote it, and the
/// Claude Code transcript folder it came from.
type Recorded = (String, Option<PathBuf>);

/// The first string a line of the JSONL transcript `file` holds under one of
/// `keys`, skipping Claude Code's replayed API payloads.
fn first_recorded(file: &Path, keys: &[&str]) -> Option<String> {
    let needles: Vec<String> = keys.iter().map(|key| format!("\"{key}\"")).collect();
    let mut found = None;
    for_each_jsonl_line(file, None, |_, line| {
        if line.starts_with(CLAUDE_BLOB_PREFIX) || !needles.iter().any(|n| line.contains(n)) {
            return true;
        }
        found = serde_json::from_str::<Value>(line).ok().and_then(|entry| {
            keys.iter()
                .find_map(|key| entry[*key].as_str().map(str::to_owned))
        });
        found.is_none()
    });
    found
}

/// The folders agents recorded sessions working in during `window`, from each
/// client's own record of a session, never from a tool call's arguments or
/// command text: Claude Code's and Cursor's transcript `cwd`, where Codex threads
/// started, Antigravity CLI's conversation workspaces, Gemini CLI's
/// `.project_root` and `projects.json`, OpenCode's session `directory`, and the
/// folder of each Cline and Roo Code task, read through `tasks`. Reads only, and
/// never through a symlinked transcript folder or file.
fn recorded_folders(window: &Window, tasks: &mut Tasks) -> Vec<Recorded> {
    let since = window.since;
    let mut found: Vec<Recorded> = Vec::new();
    let entries = |dir: &Path| {
        is_regular_dir(dir)
            .then(|| fs::read_dir(dir).ok())
            .flatten()
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_regular_dir(path))
            .collect::<Vec<_>>()
    };
    if let Some(projects) = claude_home().map(|home| home.join("projects")) {
        for dir in entries(&projects) {
            // A session belongs where it started, which its own transcript records
            // first; a subagent's may start in a worktree.
            let mut files = Vec::new();
            transcripts(&dir, since, 0, &mut files);
            for file in files {
                found.extend(first_recorded(&file, &["cwd"]).map(|cwd| (cwd, Some(dir.clone()))));
            }
        }
    }
    let mut add = |folder: String| found.push((folder, None));
    crate::rollouts::started(window.since_ms)
        .into_iter()
        .for_each(&mut add);
    crate::agy_sessions::workspaces(window.since_ms)
        .into_iter()
        .for_each(&mut add);
    if let Some(base) = gemini_home() {
        let names = gemini_projects(&base);
        for project in entries(&base.join("tmp")) {
            let mut chats = Vec::new();
            let chats_dir = project.join("chats");
            collect_files_with_ext(
                &chats_dir,
                since,
                0,
                "json",
                MAX_TRANSCRIPT_BYTES,
                &mut chats,
            );
            if chats.is_empty() {
                continue;
            }
            match read_bounded_utf8(&project.join(".project_root"), 4096) {
                Some(root) => add(root),
                None => {
                    let name = project.file_name().unwrap_or_default().to_string_lossy();
                    names
                        .get(&*name)
                        .into_iter()
                        .flatten()
                        .cloned()
                        .for_each(&mut add);
                }
            }
        }
    }
    if let Some(storage) = opencode_storage_dir().filter(|dir| is_regular_dir(dir)) {
        let mut sessions = Vec::new();
        let limit = 2 * 1024 * 1024;
        collect_files_with_ext(
            &storage.join("session"),
            since,
            2,
            "json",
            limit,
            &mut sessions,
        );
        for file in sessions {
            let session = read_bounded_utf8(&file, limit)
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .unwrap_or_default();
            ["directory", "cwd", "worktree", "path"]
                .iter()
                .find_map(|key| session[*key].as_str().map(str::to_owned))
                .into_iter()
                .for_each(&mut add);
        }
    }
    if let Some(home) = cursor_home() {
        for project in entries(&home.join("projects")) {
            let mut files = Vec::new();
            let dir = project.join("agent-transcripts");
            collect_files_with_ext(&dir, since, 3, "jsonl", u64::MAX, &mut files);
            for file in files {
                let keys = ["cwd", "workingDirectory", "working_directory"];
                first_recorded(&file, &keys).into_iter().for_each(&mut add);
            }
        }
    }
    for (variable, extension) in [
        ("CLINE_TASKS_DIR", "saoudrizwan.claude-dev"),
        ("ROO_TASKS_DIR", "rooveterinaryinc.roo-cline"),
    ] {
        for dir in vscode_extension_task_dirs(variable, extension) {
            for task in entries(&dir) {
                let history = task.join("api_conversation_history.json");
                if !fs::symlink_metadata(&history)
                    .is_ok_and(|meta| meta.is_file() && meta.modified().is_ok_and(|m| m >= since))
                {
                    continue;
                }
                let recorded = read_bounded_utf8(&task.join("task_metadata.json"), 1024 * 1024)
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|meta| {
                        ["cwd", "workspace", "root", "projectRoot"]
                            .iter()
                            .find_map(|key| meta[*key].as_str().map(str::to_owned))
                    })
                    .or_else(|| {
                        let read = tasks.read(&history, window.since_ms, true)?;
                        read.folders.as_ref()?.first().cloned()
                    });
                recorded.into_iter().for_each(&mut add);
            }
        }
    }
    found
}

/// The project a recorded folder belongs to, as a `justless` started there finds
/// it: its Git checkout or other marked root, else the folder itself. `None` for a
/// relative path, or for a folder that is gone, is a file or is a symlink.
fn project_root(recorded: &str) -> Option<PathBuf> {
    let recorded = recorded.trim();
    let folder = Path::new(recorded.strip_prefix("file://").unwrap_or(recorded));
    if !folder.is_absolute() || !is_regular_dir(folder) {
        return None;
    }
    Some(justless_core::workspace::found_root(&folder.canonicalize().ok()?).to_path_buf())
}

/// Where the commands run in `folder`, which no project scan starts from, lie: a
/// folder that is gone where it was, or the project a symlinked folder leads to.
fn unscanned(folder: &Path) -> Option<PathBuf> {
    match fs::symlink_metadata(folder) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => normalized(folder),
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = folder
                .canonicalize()
                .ok()
                .filter(|target| target.is_dir())?;
            Some(justless_core::workspace::found_root(&target).to_path_buf())
        }
        _ => None,
    }
}

/// The projects `discover --all` scans and the folders it leaves out.
struct Roots {
    /// Each project to scan, with the Claude Code transcript folders of the
    /// sessions started in it.
    scan: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    /// How many projects agents worked in are in temporary folders and left out.
    temporary: usize,
    /// The folders whose commands no project is credited with, though a project
    /// around them is scanned: the temporary folders and projects left out, and the
    /// folders agents worked in that are gone or are symlinks.
    left_out: BTreeSet<PathBuf>,
}

/// The projects agents worked in during `window` and the registered ones, with
/// the Cline and Roo Code tasks read through `tasks`.
fn project_roots(window: &Window, include_temp: bool, tasks: &mut Tasks) -> Roots {
    let mut roots: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut left_out = BTreeSet::new();
    for (folder, transcripts) in recorded_folders(window, tasks) {
        if let Some(root) = project_root(&folder) {
            roots.entry(root).or_default().extend(transcripts);
            continue;
        }
        let folder = folder.trim();
        let folder = Path::new(folder.strip_prefix("file://").unwrap_or(folder));
        if folder.is_absolute() {
            left_out.extend(unscanned(folder));
        }
    }
    let worked = roots.len();
    let temporary = justless_core::registry::temporary_folders();
    if !include_temp {
        let held = |root: &PathBuf| temporary.iter().any(|folder| root.starts_with(folder));
        left_out.extend(roots.keys().filter(|root| held(root)).cloned());
        left_out.extend(temporary.iter().cloned());
        roots.retain(|root, _| !held(root));
    }
    let temporary_left_out = worked - roots.len();
    for entry in justless_core::registry::projects() {
        if is_regular_dir(&entry.root)
            && let Ok(root) = entry.root.canonicalize()
            && (include_temp || !temporary.iter().any(|folder| root.starts_with(folder)))
        {
            roots.entry(root).or_default();
        } else if entry.root.is_absolute() {
            left_out.extend(unscanned(&entry.root));
        }
    }
    for (root, dirs) in &mut roots {
        dirs.extend(transcript_dir(root).filter(|dir| is_regular_dir(dir)));
    }
    left_out.retain(|folder| !roots.contains_key(folder));
    Roots {
        scan: roots,
        temporary: temporary_left_out,
        left_out,
    }
}

/// Whether Justless reaches a client in a project.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Hooks {
    /// The project's own hook files run Justless's hooks.
    Project,
    /// `init --global` hooks serve the project.
    Global,
    /// The client has no hooks, and the project instructions name Justless.
    Instructions,
    None,
}

impl Hooks {
    fn of(key: &str, workspace: &Workspace, served: bool, global: &[Agent]) -> Self {
        let Ok(agent) = Agent::parse(key) else {
            return Self::None;
        };
        let root = &workspace.root;
        if !agent.has_hooks() {
            let (start, _, _) = justless_hooks::agents::instruction_block();
            let file = root.join(agent.instructions_for(root));
            return match justless_hooks::global::read_project_file(&file) {
                Some(text) if text.contains(start) => Self::Instructions,
                _ => Self::None,
            };
        }
        if justless_hooks::global::hooked_at(agent, root) {
            Self::Project
        } else if served && global.contains(&agent) {
            Self::Global
        } else {
            Self::None
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Project => "project hooks",
            Self::Global => "global hooks",
            Self::Instructions => "instructions",
            Self::None => "no hooks",
        }
    }
}

/// One client's commands in a project.
struct Used {
    key: &'static str,
    name: &'static str,
    sessions: usize,
    groups: Groups,
    hooks: Hooks,
}

/// A row of `discover --all`: the commands of the sessions credited to a project.
struct Project {
    root: PathBuf,
    /// Whether `init --global` hooks would serve the project.
    served: bool,
    /// The home folder, the filesystem root or a client's configuration folder,
    /// where project hooks would be the user's own settings.
    outside: bool,
    agents: Vec<Used>,
    share: Share,
    fixes: Vec<String>,
}

/// Commands and their output bytes by how they reached the agent.
#[derive(Default, Clone, Copy)]
struct Share {
    commands: u64,
    output_bytes: u64,
    routed: (u64, u64),
    excluded: (u64, u64),
    unrouted: (u64, u64),
    now: (u64, u64),
}

impl Share {
    fn add(&mut self, groups: &Groups) {
        for (route, group) in groups {
            let part = match route {
                Route::ThroughJustless => &mut self.routed,
                // Commands left as written by `exclude_commands` stay that way by choice.
                Route::Excluded => &mut self.excluded,
                _ => &mut self.unrouted,
            };
            part.0 += group.commands;
            part.1 += group.output_bytes;
            // The command hook would route it, or the post-run hook would compact it.
            if matches!(
                route,
                Route::SupportedNotRouted | Route::CompactedAfterRunning
            ) {
                self.now.0 += group.commands;
                self.now.1 += group.output_bytes;
            }
            self.commands += group.commands;
            self.output_bytes += group.output_bytes;
        }
    }

    fn of<'a>(groups: impl IntoIterator<Item = &'a Groups>) -> Self {
        let mut share = Self::default();
        groups.into_iter().for_each(|groups| share.add(groups));
        share
    }

    fn json(&self) -> serde_json::Map<String, Value> {
        let json = serde_json::json!({
            "commands": self.commands,
            "output_bytes": self.output_bytes,
            "routed_commands": self.routed.0,
            "routed_output_bytes": self.routed.1,
            "excluded_commands": self.excluded.0,
            "excluded_output_bytes": self.excluded.1,
            "unrouted_commands": self.unrouted.0,
            "unrouted_output_bytes": self.unrouted.1,
            "unrouted_estimated_tokens": estimated_tokens(self.unrouted.1),
            "compact_now_commands": self.now.0,
            "compact_now_output_bytes": self.now.1,
            "compact_now_estimated_tokens": estimated_tokens(self.now.1),
        });
        json.as_object().cloned().unwrap_or_default()
    }
}

impl DiscoverReport {
    /// Each client's key, name and commands by the part of each session that ran
    /// in one folder.
    fn by_part(&self) -> Vec<(&'static str, &'static str, &BTreeMap<Part, Groups>)> {
        let mut clients = vec![
            ("claude", "Claude Code", &self.claude_parts),
            ("codex", "Codex", &self.codex.parts),
            ("agy", "Antigravity CLI", &self.agy.parts),
        ];
        clients.extend(self.agents.iter().map(|a| (a.key, a.name, &a.parts)));
        clients
    }
}

/// The rows of `discover --all`, largest unrouted output first. A project's scan
/// also finds the commands run in the projects inside it, so each command is
/// credited to the project it ran in: the deepest scanned project around the
/// folder it ran in, and none when a folder in `left_out` lies closer around it.
/// A command whose folder its transcript does not record goes to the deepest
/// project whose scan found it. Either way no command counts twice. `global`
/// lists the clients with `init --global` hooks.
fn projects(
    scanned: &[(Workspace, DiscoverReport)],
    left_out: &BTreeSet<PathBuf>,
    global: &[Agent],
) -> Vec<Project> {
    let depth = |path: &Path| path.components().count();
    let mut order: Vec<usize> = (0..scanned.len()).collect();
    order.sort_by_key(|&i| depth(&scanned[i].0.root));
    // The scans that found each part of each client's sessions, deepest last.
    let mut found: BTreeMap<(&str, &Part), Vec<(usize, &Groups)>> = BTreeMap::new();
    for &i in &order {
        for (key, _, parts) in scanned[i].1.by_part() {
            for (part, groups) in parts {
                found.entry((key, part)).or_default().push((i, groups));
            }
        }
    }
    // The project credited with the commands run in `place`: the deepest one
    // holding it, none when a left-out folder lies closer, and, when neither holds
    // it, as when a session's first folder is no project's, the deepest scan that
    // found them.
    let holder = |place: &Path, deepest: usize| {
        let project = (order.iter().rev()).find(|&&i| place.starts_with(&scanned[i].0.root));
        let closer = (left_out.iter())
            .filter(|folder| place.starts_with(folder))
            .map(|folder| depth(folder))
            .max();
        match (project.copied(), closer) {
            (Some(i), Some(closer)) if depth(&scanned[i].0.root) <= closer => None,
            (Some(i), _) => Some(i),
            (None, Some(_)) => None,
            (None, None) => Some(deepest),
        }
    };
    let size = |groups: &Groups| {
        (groups.values()).fold((0, 0), |(commands, bytes), group| {
            (commands + group.commands, bytes + group.output_bytes)
        })
    };
    // Each project's commands and sessions by client.
    let mut credited: HashMap<(usize, &str), (Groups, BTreeSet<&str>)> = HashMap::new();
    for ((key, (session, place)), finders) in &found {
        let Some(&(deepest, _)) = finders.last() else {
            continue;
        };
        let owner = match place {
            None => deepest,
            Some(place) => match holder(place, deepest) {
                Some(owner) => owner,
                None => continue,
            },
        };
        // The fullest count, from the scan closest to the folder on a tie, so the
        // project's own settings route the commands where they can: a scan reads
        // only the Codex threads started in its project, so a scan further out
        // can find more of a session's commands in the same folder.
        let Some(&(_, groups)) = finders.iter().max_by_key(|(_, groups)| size(groups)) else {
            continue;
        };
        let (into, sessions) = credited.entry((owner, *key)).or_default();
        merge(into, groups);
        sessions.insert(session);
    }
    let mut projects = Vec::new();
    for (i, (workspace, report)) in scanned.iter().enumerate() {
        let served = justless_hooks::global::leaves(&workspace.root, workspace).is_none();
        let mut agents = Vec::new();
        for (key, name, _) in report.by_part() {
            if let Some((groups, sessions)) = credited.remove(&(i, key)) {
                let hooks = Hooks::of(key, workspace, served, global);
                agents.push(Used {
                    key,
                    name,
                    sessions: sessions.len(),
                    groups,
                    hooks,
                });
            }
        }
        if !agents.is_empty() {
            projects.push(Project {
                root: workspace.root.clone(),
                served,
                outside: justless_hooks::global::outside(&workspace.root),
                share: Share::of(agents.iter().map(|used| &used.groups)),
                agents,
                fixes: Vec::new(),
            });
        }
    }
    projects.sort_by(|a, b| {
        b.share
            .unrouted
            .1
            .cmp(&a.share.unrouted.1)
            .then_with(|| a.root.cmp(&b.root))
    });
    projects
}

/// `path` quoted for a fix line: as `shell_quote` quotes it, or in ANSI-C `$'…'`
/// quotes when it holds control characters, which then print as `\xHH` escapes
/// that the shell turns back into the same bytes, never raw on the terminal.
fn fix_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    if !text.chars().any(char::is_control) {
        return justless_core::workspace::shell_quote(path);
    }
    let mut quoted = String::from("$'");
    // A hex digit right after an escape is escaped too, so no shell reads it as
    // part of the escape.
    let mut escaped = false;
    for c in text.chars() {
        match c {
            '\\' | '\'' => {
                quoted.push('\\');
                quoted.push(c);
                escaped = false;
            }
            c if c.is_control() || (escaped && c.is_ascii_hexdigit()) => {
                for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                    let _ = write!(quoted, "\\x{byte:02x}");
                }
                escaped = true;
            }
            c => {
                quoted.push(c);
                escaped = false;
            }
        }
    }
    quoted.push('\'');
    quoted
}

/// The setup that would bring Justless to each client that ran without it: one
/// `init --global` for a client with user-level hooks when they would serve two or
/// more projects that lack Justless, else `init --hooks` in each project (`init`
/// for a client that only reads instructions). A folder that holds the user's own
/// settings, such as the home folder, gets none: hooks there would be the user's.
fn fixes(projects: &mut [Project]) -> Vec<String> {
    let mut wanting: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, project) in projects.iter().enumerate() {
        for used in &project.agents {
            if used.hooks == Hooks::None
                && project.served
                && Agent::parse(used.key)
                    .is_ok_and(|a| justless_hooks::global::CLIENTS.contains(&a))
            {
                wanting.entry(used.key).or_default().push(i);
            }
        }
    }
    wanting.retain(|_, projects| projects.len() > 1);
    let mut all = Vec::new();
    for (key, indices) in &wanting {
        let fix = format!("justless init --global --agent {key}");
        for &i in indices {
            projects[i].fixes.push(fix.clone());
        }
        all.push(fix);
    }
    for (i, project) in projects.iter_mut().enumerate() {
        if project.outside {
            continue;
        }
        let root = fix_quote(&project.root);
        for used in &project.agents {
            if used.hooks != Hooks::None || wanting.get(used.key).is_some_and(|w| w.contains(&i)) {
                continue;
            }
            let hooks = if Agent::parse(used.key).is_ok_and(Agent::has_hooks) {
                " --hooks"
            } else {
                ""
            };
            let fix = format!("justless --root {root} init{hooks} --agent {}", used.key);
            project.fixes.push(fix.clone());
            all.push(fix);
        }
    }
    all
}

/// A project's unrouted command families, largest output first: label, commands,
/// output bytes and the bytes that would compact now.
fn families(agents: &[Used]) -> Vec<(&str, u64, u64, u64)> {
    let mut ranked: BTreeMap<&str, (u64, u64, u64)> = BTreeMap::new();
    for used in agents {
        for (route, group) in &used.groups {
            if matches!(route, Route::ThroughJustless | Route::Excluded) {
                continue;
            }
            let now = matches!(
                route,
                Route::SupportedNotRouted | Route::CompactedAfterRunning
            );
            for (label, &(commands, bytes)) in &group.labels {
                let entry = ranked.entry(label).or_default();
                entry.0 += commands;
                entry.1 += bytes;
                if now {
                    entry.2 += bytes;
                }
            }
        }
    }
    let mut families: Vec<_> = ranked
        .into_iter()
        .map(|(label, (commands, bytes, now))| (label, commands, bytes, now))
        .collect();
    families.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(b.0)));
    families
}

/// The `discover --all` report and the projects it ranks.
struct AllReport {
    days: u64,
    include_temp: bool,
    scanned: usize,
    left_out: usize,
    projects: Vec<Project>,
    fixes: Vec<String>,
}

impl AllReport {
    fn totals(&self) -> Share {
        Share::of(
            self.projects
                .iter()
                .flat_map(|project| project.agents.iter().map(|used| &used.groups)),
        )
    }

    fn to_json(&self, plan: bool) -> Value {
        let mut total = serde_json::Map::new();
        total.insert("projects".into(), self.projects.len().into());
        total.extend(self.totals().json());
        let projects: Vec<Value> = self
            .projects
            .iter()
            .map(|project| {
                let mut row = serde_json::Map::new();
                row.insert("root".into(), project.root.to_string_lossy().into());
                row.extend(project.share.json());
                let agents = project.agents.iter().map(|used| {
                    let mut agent = serde_json::Map::new();
                    agent.insert("agent".into(), used.key.into());
                    agent.insert("hooks".into(), serde_json::json!(used.hooks));
                    agent.insert("sessions".into(), used.sessions.into());
                    agent.extend(Share::of([&used.groups]).json());
                    Value::Object(agent)
                });
                row.insert("agents".into(), agents.collect());
                row.insert("fixes".into(), project.fixes.clone().into());
                if plan {
                    let families = families(&project.agents).into_iter().take(5).map(
                        |(label, commands, bytes, now)| {
                            serde_json::json!({
                                "label": label,
                                "commands": commands,
                                "unrouted_output_bytes": bytes,
                                "unrouted_estimated_tokens": estimated_tokens(bytes),
                                "compact_now_output_bytes": now,
                            })
                        },
                    );
                    row.insert("families".into(), families.collect());
                }
                Value::Object(row)
            })
            .collect();
        serde_json::json!({
            "days": self.days,
            "include_temp": self.include_temp,
            "projects_scanned": self.scanned,
            "temporary_projects_left_out": self.left_out,
            "token_estimate": format!(
                "UTF-8 bytes / {:.2}, the bytes per token measured for command output",
                justless_core::tokens_core::Content::Logs.bytes_per_token()
            ),
            "totals": total,
            "fixes": self.fixes,
            "projects": projects,
        })
    }

    fn to_text(&self, plan: bool) -> String {
        let mut out = String::new();
        let days = self.days;
        if self.projects.is_empty() {
            let _ = writeln!(
                out,
                "No agent shell commands found in any project in the last {days} day(s)."
            );
        } else {
            let _ = writeln!(
                out,
                "Unrouted shell output by project, last {days} day(s), largest first (labels and byte counts only):\n"
            );
            let rows: Vec<[String; 5]> = self
                .projects
                .iter()
                .map(|project| {
                    let share = &project.share;
                    let agents: Vec<String> = project
                        .agents
                        .iter()
                        .map(|used| format!("{} ({})", used.name, used.hooks.label()))
                        .collect();
                    [
                        human_bytes(share.unrouted.1),
                        human_bytes(share.now.1),
                        format!("{}/{}", share.unrouted.0, share.commands),
                        justless_core::workspace::display_path(&project.root.to_string_lossy())
                            .into_owned(),
                        agents.join(", "),
                    ]
                })
                .collect();
            let header = [
                "unrouted",
                "compact now",
                "unrouted/all",
                "project",
                "agents",
            ];
            let width = |column: usize| {
                rows.iter()
                    .map(|row| row[column].chars().count())
                    .chain([header[column].len()])
                    .max()
                    .unwrap_or(0)
            };
            let (a, b, c, d) = (width(0), width(1), width(2), width(3).min(60));
            let line = |row: [&str; 5]| {
                format!(
                    "  {:>a$}  {:>b$}  {:>c$}  {:<d$}  {}",
                    row[0], row[1], row[2], row[3], row[4]
                )
            };
            let _ = writeln!(out, "{}", line(header));
            for (project, row) in self.projects.iter().zip(&rows) {
                let _ = writeln!(out, "{}", line(row.each_ref().map(String::as_str)));
                if plan {
                    let shown: Vec<String> = families(&project.agents)
                        .into_iter()
                        .take(3)
                        .map(|(label, commands, bytes, _)| {
                            format!("{label} ×{commands} ({})", human_bytes(bytes))
                        })
                        .collect();
                    if !shown.is_empty() {
                        let _ = writeln!(out, "      {}", shown.join(" · "));
                    }
                }
            }
            let totals = self.totals();
            let _ = writeln!(
                out,
                "\nTotal: {} unrouted of {} output (≈{} tokens, estimated) in {} of {} command(s) across {} project(s); {} would compact now through hooks or `justless run --`.",
                human_bytes(totals.unrouted.1),
                human_bytes(totals.output_bytes),
                estimated_tokens(totals.unrouted.1),
                totals.unrouted.0,
                totals.commands,
                self.projects.len(),
                human_bytes(totals.now.1),
            );
        }
        if !self.fixes.is_empty() {
            let _ = writeln!(
                out,
                "\nTo route these agents through Justless, run, then start new sessions:"
            );
            for fix in &self.fixes {
                let _ = writeln!(out, "  {fix}");
            }
        }
        if self.left_out > 0 {
            let _ = writeln!(
                out,
                "\nLeft out {} project(s) in temporary folders. Add --include-temp to count them.",
                self.left_out
            );
        }
        out
    }
}

/// `discover --all`: every project agents worked in on this machine in the last
/// `days` days, and every registered one, ranked by the shell output that reached
/// the agents without Justless. Reads only: it creates no `.justless/`, leaves the
/// registry alone and writes to no project.
pub fn discover_all(days: u64, as_json: bool, plan: bool, include_temp: bool) -> Result<()> {
    let window = Window::new(days);
    // Each Cline and Roo Code task is read once in the run, not once per project.
    let mut tasks = Tasks::default();
    let roots = project_roots(&window, include_temp, &mut tasks);
    let scanned: Vec<(Workspace, DiscoverReport)> = (roots.scan.into_iter())
        .filter(|(root, _)| root.is_dir())
        .map(|(root, claude_dirs)| {
            // From the canonical root alone: a scan needs no current folder, which
            // may be gone.
            let workspace = Workspace {
                cwd: root.clone(),
                state: root.join(".justless"),
                origin: PathBuf::new(),
                root,
            };
            let claude_dirs = claude_dirs.into_iter().collect();
            let report = scan(&workspace, &window, false, claude_dirs, &mut tasks);
            (workspace, report)
        })
        .collect();
    let global: Vec<Agent> = justless_hooks::global::installed()
        .into_iter()
        .filter(|installed| installed.global > 0)
        .map(|installed| installed.agent)
        .collect();
    let mut projects = projects(&scanned, &roots.left_out, &global);
    let fixes = fixes(&mut projects);
    let report = AllReport {
        days,
        include_temp,
        scanned: scanned.len(),
        left_out: roots.temporary,
        projects,
        fixes,
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report.to_json(plan))?);
    } else {
        print!("{}", report.to_text(plan));
    }
    Ok(())
}

pub fn groups_json(groups: &BTreeMap<Route, Group>) -> Vec<Value> {
    groups
        .iter()
        .map(|(route, g)| {
            serde_json::json!({
                "route": route,
                "commands": g.commands,
                "output_bytes": g.output_bytes,
                "estimated_tokens": estimated_tokens(g.output_bytes),
                "labels": g.labels.iter().map(|(label, (n, b))| serde_json::json!({
                    "label": label, "commands": n, "output_bytes": b
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// The commands that did not go through Justless, as the current build would
/// treat them: routed before running, compacted after, or left as written. Each
/// part is a command count and its output bytes.
fn what_if(groups: &BTreeMap<Route, Group>) -> [(u64, u64); 3] {
    let mut parts = [(0, 0); 3];
    for (route, group) in groups {
        let part = match route {
            Route::ThroughJustless => continue,
            Route::SupportedNotRouted => 0,
            Route::CompactedAfterRunning => 1,
            _ => 2,
        };
        parts[part].0 += group.commands;
        parts[part].1 += group.output_bytes;
    }
    parts
}

fn what_if_json(groups: &BTreeMap<Route, Group>) -> Value {
    let [routed, compacted, written] = what_if(groups);
    let part = |(commands, bytes): (u64, u64)| serde_json::json!({"commands": commands, "output_bytes": bytes});
    serde_json::json!({
        "commands": routed.0 + compacted.0 + written.0,
        "output_bytes": routed.1 + compacted.1 + written.1,
        "routed_before_running": part(routed),
        "compacted_after_running": part(compacted),
        "as_written": part(written),
        "basis": "output bytes of the commands that did not go through Justless, as the current build's hooks would treat them; not savings",
    })
}

fn write_what_if(out: &mut String, groups: &BTreeMap<Route, Group>) {
    let [routed, compacted, written] = what_if(groups);
    let commands = routed.0 + compacted.0 + written.0;
    if commands == 0 {
        return;
    }
    let part = |(commands, bytes): (u64, u64)| format!("{commands} ({})", human_bytes(bytes));
    let _ = writeln!(
        out,
        "\nWith the current build, of the {commands} command(s) that did not go through Justless ({} output): the command hook would route {}, the post-run hook would compact {}, and {} would reach the agent as written. These are output sizes, not savings.",
        human_bytes(routed.1 + compacted.1 + written.1),
        part(routed),
        part(compacted),
        part(written),
    );
}

fn write_groups(out: &mut String, groups: &BTreeMap<Route, Group>) {
    for (route, group) in groups {
        let _ = writeln!(
            out,
            "\n{}: {} command(s) · {} output · ≈{} tokens",
            route.title(),
            group.commands,
            human_bytes(group.output_bytes),
            estimated_tokens(group.output_bytes)
        );
        let mut labels: Vec<_> = group.labels.iter().collect();
        labels.sort_by(|a, b| b.1.1.cmp(&a.1.1).then(a.0.cmp(b.0)));
        let shown: Vec<_> = labels
            .iter()
            .take(8)
            .map(|(label, (n, bytes))| format!("{label} ×{n} ({})", human_bytes(*bytes)))
            .collect();
        let _ = writeln!(out, "  {}", shown.join(" · "));
        if labels.len() > 8 {
            let _ = writeln!(out, "  +{} more command type(s)", labels.len() - 8);
        }
    }
}

/// The Codex part of the report, when Codex threads started in this workspace.
fn write_codex(
    out: &mut String,
    workspace: &Workspace,
    codex: &crate::rollouts::Coverage,
    days: u64,
    plan: bool,
) {
    let scan = &codex.scan;
    if scan.files == 0 {
        return;
    }
    let total = codex.commands();
    let _ = writeln!(
        out,
        "\nCodex ran {total} shell command(s) here in the last {days} day(s), across {} session(s), returning {} of output.",
        scan.sessions.len(),
        human_bytes(codex.bytes())
    );
    if codex.nested > 0 {
        let _ = writeln!(
            out,
            "{} of them ran inside code-mode scripts, which received {} of that output.",
            codex.nested,
            human_bytes(codex.nested_bytes)
        );
    }
    if scan.scripts > 0 {
        let _ = writeln!(
            out,
            "Code-mode scripts returned {} to the model in {} result(s){}.",
            human_bytes(scan.script_bytes),
            scan.scripts,
            if codex.nested == 0 {
                "; this Codex did not record the commands they ran"
            } else {
                ""
            }
        );
    }
    write_groups(out, &codex.groups);
    write_client_what_if(out, "Codex", true, &codex.groups);
    if plan {
        write_unrouted_plan(
            out,
            &codex.groups,
            "Unrouted Codex output by command family, largest first (labels only, no commands):",
        );
    }
    if codex.groups.contains_key(&Route::SupportedNotRouted) {
        let _ = writeln!(
            out,
            "\nSupported commands reached Codex unfiltered. Install or refresh hooks with `{} init --hooks --agent codex`, trust them with /hooks in Codex, then start a new session.",
            workspace.justless()
        );
    }
}

/// The Antigravity CLI part of the report, when Antigravity CLI sessions ran in this workspace.
fn write_agy(
    out: &mut String,
    workspace: &Workspace,
    agy: &crate::agy_sessions::Coverage,
    days: u64,
    plan: bool,
) {
    let total = agy.commands();
    if total == 0 {
        return;
    }
    let _ = writeln!(
        out,
        "\nAntigravity CLI ran {total} shell command(s) here in the last {days} day(s), across {} session(s), returning {} of output.",
        agy.scan.sessions.len(),
        human_bytes(agy.bytes())
    );
    write_groups(out, &agy.groups);
    write_client_what_if(out, "Antigravity CLI", true, &agy.groups);
    if plan {
        write_unrouted_plan(
            out,
            &agy.groups,
            "Unrouted Antigravity CLI output by command family, largest first (labels only, no commands):",
        );
    }
    if agy.groups.contains_key(&Route::SupportedNotRouted) {
        let _ = writeln!(
            out,
            "\nSupported commands reached Antigravity CLI unfiltered. Install or refresh hooks with `{} init --hooks --agent agy` (or `{} init --global --agent agy`), then start a new session.",
            workspace.justless(),
            workspace.justless()
        );
    }
}

/// Report section for Gemini CLI, OpenCode, Cursor, Cline, or Roo Code when present.
fn write_agent(
    out: &mut String,
    workspace: &Workspace,
    agent: &AgentCoverage,
    days: u64,
    plan: bool,
) {
    let total = agent.commands();
    if total == 0 {
        return;
    }
    let _ = writeln!(
        out,
        "\n{} ran {total} shell command(s) here in the last {days} day(s), across {} session(s), returning {} of output.",
        agent.name,
        agent.sessions.len(),
        human_bytes(agent.bytes())
    );
    write_groups(out, &agent.groups);
    write_client_what_if(out, agent.name, agent.hook_based, &agent.groups);
    if plan {
        let heading = format!(
            "Unrouted {} output by command family, largest first (labels only, no commands):",
            agent.name
        );
        write_unrouted_plan(out, &agent.groups, &heading);
    }
    if agent.groups.contains_key(&Route::SupportedNotRouted)
        && let Some(hint) = agent.install_hint
    {
        if agent.hook_based {
            let _ = writeln!(
                out,
                "\nSupported commands reached {} unfiltered. Install or refresh hooks with `{} {hint}`, then start a new session.",
                agent.name,
                workspace.justless()
            );
        } else {
            let _ = writeln!(
                out,
                "\nSupported commands reached {} unfiltered. Install project instructions with `{} {hint}` so it runs commands through `justless run --`.",
                agent.name,
                workspace.justless()
            );
        }
    }
}

/// What-if split for clients without a post-run Bash hook (Codex, Antigravity CLI,
/// Gemini CLI, OpenCode, Cursor, Cline, Roo Code).
fn write_client_what_if(
    out: &mut String,
    client: &str,
    hook_based: bool,
    groups: &BTreeMap<Route, Group>,
) {
    let [routed, compacted, written] = what_if(groups);
    let commands = routed.0 + compacted.0 + written.0;
    if commands == 0 {
        return;
    }
    let part = |(commands, bytes): (u64, u64)| format!("{commands} ({})", human_bytes(bytes));
    let route_verb = if hook_based {
        "hooks would route"
    } else {
        "`justless run --` would compact"
    };
    let _ = writeln!(
        out,
        "\nWith the current build, of the {commands} {client} command(s) that did not go through Justless ({} output): {route_verb} {}, and {} would reach {client} as written. These are output sizes, not savings.",
        human_bytes(routed.1 + compacted.1 + written.1),
        part(routed),
        part((written.0 + compacted.0, written.1 + compacted.1)),
    );
}

#[derive(Default)]
struct Opportunity {
    commands: u64,
    output_bytes: u64,
    clients: BTreeSet<&'static str>,
}

fn collect_opportunities(
    clients: &[(&'static str, &BTreeMap<Route, Group>)],
    predicate: impl Fn(Route) -> bool,
) -> Vec<(String, Opportunity)> {
    let mut map: BTreeMap<String, Opportunity> = BTreeMap::new();
    for &(client, groups) in clients {
        for (&route, group) in groups {
            if !predicate(route) {
                continue;
            }
            for (label, &(commands, bytes)) in &group.labels {
                let entry = map.entry(label.clone()).or_default();
                entry.commands += commands;
                entry.output_bytes += bytes;
                entry.clients.insert(client);
            }
        }
    }
    let mut ranked: Vec<_> = map.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.output_bytes
            .cmp(&a.1.output_bytes)
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked
}

fn opportunities_json_for(clients: &[(&'static str, &BTreeMap<Route, Group>)]) -> Vec<Value> {
    collect_opportunities(clients, |route| {
        matches!(
            route,
            Route::SupportedNotRouted | Route::CompactedAfterRunning
        )
    })
    .into_iter()
    .take(10)
    .map(|(label, opp)| {
        let clients: Vec<&str> = opp.clients.into_iter().collect();
        serde_json::json!({
            "label": label,
            "commands": opp.commands,
            "output_bytes": opp.output_bytes,
            "estimated_tokens": estimated_tokens(opp.output_bytes),
            "clients": clients,
        })
    })
    .collect()
}

#[cfg(test)]
fn opportunities_json(
    claude: &BTreeMap<Route, Group>,
    codex: &BTreeMap<Route, Group>,
    agy: &BTreeMap<Route, Group>,
) -> Vec<Value> {
    opportunities_json_for(&[("claude", claude), ("codex", codex), ("agy", agy)])
}

/// Whether `label` is a safe, read-oriented/build/lint/test command family to
/// cite in `discover --plan` hints (`justless filters eject -- <label>` or
/// `route_commands` in `.justless.toml`). Rejects `"other"`, shell builtins,
/// `justless`, credential/network/secret tools, mutating operations, and any
/// non-allowlisted characters so suggestions are always safe and leak-free.
fn is_safe_plan_suggestion_label(label: &str) -> bool {
    if label.is_empty()
        || label == "other"
        || label.len() > 48
        || sanitize_discover_label(label.to_owned()) != label
    {
        return false;
    }
    let words: Vec<&str> = label.split(' ').collect();
    if words.is_empty() || words.len() > 3 {
        return false;
    }
    let valid_word = |w: &str, idx: usize| {
        !w.is_empty()
            && !w.starts_with('.')
            && (idx > 0 || !w.starts_with('-'))
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
    };
    if !words.iter().enumerate().all(|(idx, w)| valid_word(w, idx)) {
        return false;
    }
    let head = words[0];
    const DISALLOWED_HEADS: &[&str] = &[
        "justless",
        "sh",
        "bash",
        "zsh",
        "dash",
        "fish",
        "ksh",
        "cd",
        "export",
        "set",
        "unset",
        "alias",
        "eval",
        "exec",
        "source",
        "for",
        "while",
        "until",
        "if",
        "case",
        "echo",
        "printf",
        "read",
        "shift",
        "trap",
        "exit",
        "return",
        "true",
        "false",
        "test",
        "sudo",
        "doas",
        "su",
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
        "vault",
        "op",
        "gpg",
        "pass",
        "security",
        "openssl",
        "ssh-add",
        "ssh-keygen",
        "rm",
        "mv",
        "cp",
        "chmod",
        "chown",
        "dd",
        "kill",
        "pkill",
        "killall",
    ];
    if DISALLOWED_HEADS.contains(&head) {
        return false;
    }
    const DISALLOWED_LABELS: &[&str] = &[
        "git add",
        "git checkout",
        "git clean",
        "git commit",
        "git merge",
        "git pull",
        "git push",
        "git rebase",
        "git reset",
        "git restore",
        "git revert",
        "git rm",
        "git switch",
        "git worktree",
        "git submodule",
        "docker login",
        "docker push",
        "docker rm",
        "docker rmi",
        "podman login",
        "podman push",
        "kubectl apply",
        "kubectl create",
        "kubectl delete",
        "kubectl edit",
        "kubectl exec",
        "kubectl get",
        "kubectl patch",
        "kubectl replace",
        "oc apply",
        "oc delete",
        "oc exec",
        "oc get",
        "helm install",
        "helm upgrade",
        "helm uninstall",
        "helm delete",
        "terraform apply",
        "terraform destroy",
        "tofu apply",
        "tofu destroy",
        "terragrunt apply",
        "terragrunt destroy",
        "pulumi up",
        "pulumi destroy",
        "npm publish",
        "pnpm publish",
        "yarn publish",
        "cargo publish",
        "semgrep login",
        "semgrep logout",
        "semgrep publish",
        "aws",
        "gcloud",
        "az",
        "gh",
        "gh auth",
        "gh secret",
        "mise",
        "mise set",
        "mise env",
        "mise exec",
        "mise x",
        "volta",
        "volta run",
        "asdf",
        "asdf exec",
        "kubectl rollout",
        "oc rollout",
        "gitleaks",
    ];
    !DISALLOWED_LABELS.contains(&label)
}

fn unsupported_opportunities_json_for(
    clients: &[(&'static str, &BTreeMap<Route, Group>)],
) -> Vec<Value> {
    collect_opportunities(clients, |route| route == Route::NotSupported)
        .into_iter()
        .filter(|(_, opp)| opp.output_bytes > 0)
        .take(10)
        .map(|(label, opp)| {
            let clients: Vec<&str> = opp.clients.into_iter().collect();
            let mut entry = serde_json::json!({
                "label": label,
                "commands": opp.commands,
                "output_bytes": opp.output_bytes,
                "estimated_tokens": estimated_tokens(opp.output_bytes),
                "clients": clients,
            });
            if is_safe_plan_suggestion_label(&label)
                && let Some(obj) = entry.as_object_mut()
            {
                obj.insert(
                    "suggested_filter_eject".to_owned(),
                    Value::String(format!("justless filters eject -- {label}")),
                );
                obj.insert("suggested_route_command".to_owned(), Value::String(label));
            }
            entry
        })
        .collect()
}

fn write_top_opportunities(
    out: &mut String,
    justless: &str,
    clients: &[(&'static str, &BTreeMap<Route, Group>)],
) {
    let compactable = collect_opportunities(clients, |route| {
        matches!(
            route,
            Route::SupportedNotRouted | Route::CompactedAfterRunning
        )
    });
    if !compactable.is_empty() {
        let _ = writeln!(out, "\nTop opportunities (would compact now, labels only):");
        for (label, opp) in compactable.into_iter().take(5) {
            let clients: Vec<&str> = opp.clients.into_iter().collect();
            let _ = writeln!(
                out,
                "  {label} ×{} ({}, ≈{} tokens est.) [{}]",
                opp.commands,
                human_bytes(opp.output_bytes),
                estimated_tokens(opp.output_bytes),
                clients.join(", ")
            );
        }
    }
    let unsupported: Vec<_> = collect_opportunities(clients, |route| route == Route::NotSupported)
        .into_iter()
        .filter(|(_, opp)| opp.output_bytes > 0)
        .collect();
    if !unsupported.is_empty() {
        let _ = writeln!(out, "\nLargest unsupported command families (labels only):");
        for (label, opp) in unsupported.into_iter().take(3) {
            let clients: Vec<&str> = opp.clients.into_iter().collect();
            let _ = writeln!(
                out,
                "  {label} ×{} ({}, ≈{} tokens est.) [{}]",
                opp.commands,
                human_bytes(opp.output_bytes),
                estimated_tokens(opp.output_bytes),
                clients.join(", ")
            );
            if is_safe_plan_suggestion_label(&label) {
                let _ = writeln!(
                    out,
                    "    next: `{justless} filters eject -- {label}` (starter [[filters]] rule) or add \"{label}\" to route_commands in .justless.toml"
                );
            }
        }
    }
}

fn write_unrouted_plan(out: &mut String, groups: &BTreeMap<Route, Group>, heading: &str) {
    let mut ranked: BTreeMap<&str, (u64, u64, u64)> = BTreeMap::new();
    for (route, group) in groups {
        if matches!(route, Route::ThroughJustless | Route::Excluded) {
            continue;
        }
        for (label, &(n, bytes)) in &group.labels {
            let entry = ranked.entry(label.as_str()).or_default();
            entry.0 += n;
            entry.1 += bytes;
            if *route == Route::SupportedNotRouted {
                entry.2 += bytes;
            }
        }
    }
    if ranked.is_empty() {
        return;
    }
    let mut entries: Vec<_> = ranked.into_iter().collect();
    entries.sort_by(|a, b| b.1.1.cmp(&a.1.1).then(a.0.cmp(b.0)));
    let _ = writeln!(out, "\n{heading}");
    for (label, (commands, bytes, now_bytes)) in entries.into_iter().take(12) {
        let now = if now_bytes > 0 {
            format!(
                " · {} would compact now with a hook or `run --`",
                human_bytes(now_bytes)
            )
        } else {
            String::new()
        };
        let _ = writeln!(out, "  {label} ×{commands} ({}){now}", human_bytes(bytes));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::Value;

    use super::{
        FOOTER, Group, Route, discover_label, opportunities_json, routed, split_shell_stages,
    };

    #[test]
    fn footers_with_secret_counts_and_split_streams_count_as_routed() {
        for line in [
            "[justless run-Ab1] exit 0 · 10 of 20 output bytes · justless log run-Ab1",
            "[justless run-Ab1 · exit 2]",
            "[justless run-Ab1 · 2.0 KB of 9.1 KB shown]",
            "[justless run-Ab1 · 2.0 KB of 9.1 KB shown · exit 101]",
            "[justless run-Ab1 · 1 secret redacted]",
            "[justless run-Ab1 · 2 secrets redacted · exit 1]",
            "[justless run-Ab1 · 2.0 KB of 9.1 KB shown · 1 secret redacted · exit 2]",
            "[justless run-Ab1 · stderr after stdout]",
            "[justless run-Ab1 · 1 secret redacted · stderr after stdout · exit 2]",
        ] {
            assert!(FOOTER.is_match(&format!("output\n{line}")), "{line}");
        }
        for line in [
            "[justless run-Ab1 · stderr after stdout here]",
            "[justless run-Ab1 · secrets redacted]",
            "see [justless run-Ab1 · exit 2]",
        ] {
            assert!(!FOOTER.is_match(&format!("output\n{line}")), "{line}");
        }
    }

    #[test]
    fn split_shell_stages_preserves_quotes_escapes_and_fd_merges() {
        assert_eq!(
            split_shell_stages("rg 'foo|bar' src | wc -l"),
            vec!["rg 'foo|bar' src", "wc -l"]
        );
        assert_eq!(
            split_shell_stages("rg 'a;b' src && echo ok"),
            vec!["rg 'a;b' src", "echo ok"]
        );
        assert_eq!(
            split_shell_stages("cargo test 2>&1 | head -n 20"),
            vec!["cargo test 2>&1", "head -n 20"]
        );
        assert_eq!(
            split_shell_stages("RUST_LOG=1 timeout 60 cargo build 2>&1 | tail -n 30"),
            vec!["RUST_LOG=1 timeout 60 cargo build 2>&1", "tail -n 30"]
        );
        assert_eq!(
            split_shell_stages(r#"rg "a|b\"|c" src | sort"#),
            vec![r#"rg "a|b\"|c" src"#, "sort"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn unrouted_chains_with_routable_segments_count_as_passed_through() {
        let none = justless_hooks::rewrite::Exclusions::default();
        assert_eq!(
            Route::unrouted(
                "cargo fmt --all -- --check && python3 scripts/check.py",
                "cargo fmt",
                &none,
                false,
                justless_hooks::agents::codex_would_route,
            ),
            Route::PassedThrough
        );
        assert_eq!(
            Route::unrouted(
                "cargo fmt && python3 scripts/check.py",
                "cargo fmt",
                &none,
                false,
                justless_hooks::agents::codex_would_route,
            ),
            Route::NotSupported
        );
        assert_eq!(
            Route::unrouted(
                "ls -la | grep foo",
                "ls",
                &none,
                false,
                justless_hooks::agents::codex_would_route,
            ),
            Route::PassedThrough
        );
    }

    #[cfg(unix)]
    #[test]
    fn wave2_routing_rules_classify_accurately_across_claude_codex_and_agy() {
        let none = justless_hooks::rewrite::Exclusions::default();
        let claude = |cmd: &str| {
            let label = discover_label(cmd);
            Route::unrouted(
                cmd,
                &label,
                &none,
                true,
                justless_hooks::agents::would_route,
            )
        };
        let codex = |cmd: &str| {
            let label = discover_label(cmd);
            Route::unrouted(
                cmd,
                &label,
                &none,
                false,
                justless_hooks::agents::codex_would_route,
            )
        };
        let agy = |cmd: &str| {
            let label = discover_label(cmd);
            Route::unrouted(
                cmd,
                &label,
                &none,
                false,
                justless_hooks::agents::agy_would_route,
            )
        };

        // Single-quoted regexes: direct invocations route across all 3 clients;
        // `rg 'foo|bar' src` is left by Claude's command hook to `after-bash` as a
        // read list (PassedThrough before `after_running`) while Codex & Agy route it;
        // piped to an unsupported consumer stays PassedThrough (never NotSupported).
        for cmd in [
            r"rg '\bfoo\b' src",
            "rg 'foo$' src",
            r"git grep '\bTODO\b'",
            "go test ./... -run '^TestFoo$'",
        ] {
            assert_eq!(claude(cmd), Route::SupportedNotRouted, "claude {cmd}");
            assert_eq!(codex(cmd), Route::SupportedNotRouted, "codex {cmd}");
            assert_eq!(agy(cmd), Route::SupportedNotRouted, "agy {cmd}");
        }
        assert_eq!(claude("rg 'foo|bar' src"), Route::PassedThrough);
        assert_eq!(codex("rg 'foo|bar' src"), Route::SupportedNotRouted);
        assert_eq!(agy("rg 'foo|bar' src"), Route::SupportedNotRouted);
        assert_eq!(claude("rg 'foo|bar' src | wc -l"), Route::PassedThrough);
        assert_eq!(codex("rg 'foo|bar' src | wc -l"), Route::PassedThrough);
        assert_eq!(agy("rg 'foo|bar' src | wc -l"), Route::PassedThrough);
        assert_eq!(
            codex("rg 'foo|bar' src | head -n 20"),
            Route::SupportedNotRouted
        );
        assert_eq!(
            agy("rg 'foo|bar' src | head -n 20"),
            Route::SupportedNotRouted
        );

        // `2>&1 | head` and scoped `| tail`: Codex & Agy route build/test/lint;
        // search behind `| tail` stays PassedThrough.
        for cmd in [
            "cargo test 2>&1 | head -n 40",
            "cargo test 2>&1 | tail -n 40",
            "timeout 60 cargo test 2>&1 | tail -n 20",
        ] {
            assert_eq!(claude(cmd), Route::PassedThrough, "claude {cmd}");
            assert_eq!(codex(cmd), Route::SupportedNotRouted, "codex {cmd}");
            assert_eq!(agy(cmd), Route::SupportedNotRouted, "agy {cmd}");
        }
        assert_eq!(codex("rg foo src | tail -n 20"), Route::PassedThrough);
        assert_eq!(agy("rg foo src | tail -n 20"), Route::PassedThrough);

        // Safe Wave-2 wrappers (`timeout`, `nice`, `stdbuf`, `env`).
        for cmd in [
            "timeout 60 cargo test",
            "nice -n 5 cargo test",
            "stdbuf -oL cargo test",
            "env RUST_BACKTRACE=1 cargo test",
        ] {
            assert_eq!(claude(cmd), Route::SupportedNotRouted, "claude {cmd}");
            assert_eq!(codex(cmd), Route::SupportedNotRouted, "codex {cmd}");
            assert_eq!(agy(cmd), Route::SupportedNotRouted, "agy {cmd}");
        }
        assert_eq!(claude("env FOO=bar cargo test"), Route::SupportedNotRouted);
        assert_eq!(agy("env FOO=bar cargo test"), Route::SupportedNotRouted);
        assert_eq!(codex("env FOO=bar cargo test"), Route::PassedThrough);

        // Wave-2 tools (`kubectl get events|svc`, `podman`, `bazel`, `zig`, `unittest`).
        for cmd in [
            "kubectl get events",
            "kubectl get svc",
            "podman images",
            "podman build .",
            "bazel test //...",
            "zig build",
            "python3 -m unittest discover",
        ] {
            assert_eq!(claude(cmd), Route::SupportedNotRouted, "claude {cmd}");
            assert_eq!(agy(cmd), Route::SupportedNotRouted, "agy {cmd}");
        }

        // Watch/machine-format/redirect pass-throughs of multi-word supported tools
        // count as PassedThrough rather than NotSupported; unsupported secrets stay NotSupported.
        for cmd in [
            "kubectl get events -w",
            "kubectl get svc -o yaml",
            "timeout 30 kubectl get events -w",
            "python3 -m unittest discover > out.log",
            "podman build --push .",
            "podman image ls > out.txt",
        ] {
            assert_eq!(claude(cmd), Route::PassedThrough, "claude {cmd}");
            assert_eq!(agy(cmd), Route::PassedThrough, "agy {cmd}");
        }
        assert_eq!(claude("kubectl get secrets"), Route::NotSupported);
        assert_eq!(codex("kubectl get secrets"), Route::NotSupported);
        assert_eq!(agy("kubectl get secrets"), Route::NotSupported);

        // Exclusion still matches wrapped single-quoted piped commands.
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join(".justless.toml"),
            "exclude_commands = [\"rg\"]\n",
        )
        .unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(dir.path())).unwrap();
        let excl = justless_hooks::rewrite::Exclusions::of(&ws).unwrap();
        assert_eq!(
            Route::unrouted(
                "timeout 30 rg 'foo|bar' src | wc -l",
                "rg",
                &excl,
                true,
                justless_hooks::agents::would_route,
            ),
            Route::Excluded
        );
    }

    #[cfg(unix)]
    #[test]
    fn routed_detects_windowed_shell_read_outlines() {
        let windowed = Value::String(
            "revision a1b2c3d4e5f60718 · 500 lines · window L10-500\n#1 L10-40 function main\n"
                .into(),
        );
        assert!(routed("sed -n '10,$p' src/big.rs", "sed", &windowed));
        assert!(routed("head -n200 src/big.rs", "head", &windowed));
        let plain = Value::String("fn main() {}\n".into());
        assert!(!routed("sed -n '10,$p' src/big.rs", "sed", &plain));
    }

    #[test]
    fn discover_label_refines_allowlisted_commands_without_leaking_arguments() {
        assert_eq!(
            discover_label("python3 -m unittest discover -s secret_dir"),
            "python3 -m unittest"
        );
        assert_eq!(
            discover_label("timeout 30 python3 -m unittest tests/test_secret.py"),
            "python3 -m unittest"
        );
        assert_eq!(
            discover_label("kubectl get events -n prod-secret"),
            "kubectl get events"
        );
        assert_eq!(
            discover_label("kubectl get svc my-secret-service"),
            "kubectl get svc"
        );
        assert_eq!(
            discover_label("kubectl get secrets my-secret"),
            "kubectl get"
        );
        assert_eq!(discover_label("python3 secret_script.py"), "python3");
    }

    #[test]
    fn opportunities_json_ranks_compactable_families_across_clients_with_labels_only() {
        let mut claude = BTreeMap::new();
        claude.insert(
            Route::SupportedNotRouted,
            Group {
                commands: 2,
                output_bytes: 8_000,
                labels: BTreeMap::from([("cargo test".into(), (2, 8_000))]),
            },
        );
        claude.insert(
            Route::CompactedAfterRunning,
            Group {
                commands: 1,
                output_bytes: 12_000,
                labels: BTreeMap::from([("sed".into(), (1, 12_000))]),
            },
        );
        claude.insert(
            Route::NotSupported,
            Group {
                commands: 5,
                output_bytes: 50_000,
                labels: BTreeMap::from([("python3".into(), (5, 50_000))]),
            },
        );

        let mut codex = BTreeMap::new();
        codex.insert(
            Route::SupportedNotRouted,
            Group {
                commands: 3,
                output_bytes: 10_000,
                labels: BTreeMap::from([("cargo test".into(), (3, 10_000))]),
            },
        );

        let mut agy = BTreeMap::new();
        agy.insert(
            Route::SupportedNotRouted,
            Group {
                commands: 1,
                output_bytes: 5_000,
                labels: BTreeMap::from([("bazel test".into(), (1, 5_000))]),
            },
        );

        let opps = opportunities_json(&claude, &codex, &agy);
        assert_eq!(opps.len(), 3, "{opps:?}");
        assert_eq!(opps[0]["label"], "cargo test");
        assert_eq!(opps[0]["commands"], 5);
        assert_eq!(opps[0]["output_bytes"], 18_000);
        assert_eq!(opps[0]["clients"], serde_json::json!(["claude", "codex"]));
        assert!(opps[0]["estimated_tokens"].as_u64().unwrap() > 0);
        assert_eq!(opps[1]["label"], "sed");
        assert_eq!(opps[2]["label"], "bazel test");
    }

    #[cfg(unix)]
    #[test]
    fn mixed_var_chains_classify_as_supported_not_routed_for_claude_and_agy() {
        let none = justless_hooks::rewrite::Exclusions::default();
        let claude = |cmd: &str| {
            let label = discover_label(cmd);
            Route::unrouted(
                cmd,
                &label,
                &none,
                true,
                justless_hooks::agents::would_route,
            )
        };
        let codex = |cmd: &str| {
            let label = discover_label(cmd);
            Route::unrouted(
                cmd,
                &label,
                &none,
                false,
                justless_hooks::agents::codex_would_route,
            )
        };
        let agy = |cmd: &str| {
            let label = discover_label(cmd);
            Route::unrouted(
                cmd,
                &label,
                &none,
                false,
                justless_hooks::agents::agy_would_route,
            )
        };

        for cmd in [
            "cargo fmt --all && cargo fmt --all -- --check && cargo clippy --locked --all-targets -- -D warnings && tmp=/var/tmp/justless-test-tmp && mkdir -p \"$tmp\" && trap 'rm -rf \"$tmp\"' EXIT && TMPDIR=\"$tmp\" cargo test --locked",
            r#"cargo build && ./target/debug/app "$ARG""#,
            r#"git status && echo "branch=$BRANCH""#,
            "cargo test && git diff > /tmp/out.patch",
        ] {
            assert_eq!(claude(cmd), Route::SupportedNotRouted, "claude: {cmd}");
            assert_eq!(agy(cmd), Route::SupportedNotRouted, "agy: {cmd}");
            assert_eq!(codex(cmd), Route::PassedThrough, "codex: {cmd}");
        }

        // Unsafe chains remain PassedThrough everywhere.
        for rejected in [
            r#"cd "$dir" && cargo test"#,
            r#"PATH="$x" cargo test"#,
            r#"export PATH="$x" && cargo test"#,
            "FOO=$(id) cargo test",
            r#"cargo test && eval "$x""#,
        ] {
            assert_eq!(claude(rejected), Route::PassedThrough, "claude: {rejected}");
            assert_eq!(agy(rejected), Route::PassedThrough, "agy: {rejected}");
            assert_eq!(codex(rejected), Route::PassedThrough, "codex: {rejected}");
        }

        // A rewritten mixed chain whose first segment is not `justless` still
        // counts as routed even without a footer.
        let rewritten = r#"tmp=/var/tmp/x && mkdir -p "$tmp" && TMPDIR="$tmp" justless run --hook -- cargo test --locked"#;
        let label = discover_label(rewritten);
        assert!(routed(rewritten, &label, &Value::String("ok\n".into())));
    }

    #[test]
    fn gemini_and_opencode_sessions_discover_labels_and_bytes() {
        use std::time::{Duration, SystemTime};

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("repo");
        let other = temp.path().join("other");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(&root)).unwrap();
        let exclusions = justless_hooks::rewrite::Exclusions::default();
        let since = SystemTime::now() - Duration::from_secs(3600);
        let since_ms = justless_state::history::now_ms().saturating_sub(3_600_000);

        // 1. Synthetic Gemini CLI sessions: hashed project + unrelated project.
        let gemini_home = temp.path().join("gemini");
        let proj_hash = super::sha256_hex(&ws.root.to_string_lossy());
        let other_hash = super::sha256_hex(&other.to_string_lossy());
        let chats = gemini_home.join("tmp").join(&proj_hash).join("chats");
        let other_chats = gemini_home.join("tmp").join(&other_hash).join("chats");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::create_dir_all(&other_chats).unwrap();
        let cargo_out = "test alpha ... ok\n".repeat(120);
        let routed_out = "ok\n[justless run-Gm1 · exit 0]";
        std::fs::write(
            chats.join("session-2099-01-01.json"),
            serde_json::json!({
                "sessionId": "gem-s1",
                "projectHash": proj_hash,
                "startTime": "2099-01-01T00:00:00.000Z",
                "lastUpdated": "2099-01-01T00:05:00.000Z",
                "messages": [
                    {
                        "id": "m1",
                        "timestamp": "2099-01-01T00:01:00.000Z",
                        "type": "gemini",
                        "toolCalls": [
                            {
                                "id": "tc1",
                                "name": "run_shell_command",
                                "args": {"command": "cargo test --locked"},
                                "result": [{"functionResponse": {"response": {"output": cargo_out}}}],
                                "status": "success"
                            },
                            {
                                "id": "tc2",
                                "name": "run_shell_command",
                                "args": {"command": "git diff HEAD~1"},
                                "result": [{"functionResponse": {"response": {"output": routed_out}}}],
                                "status": "success"
                            },
                            {
                                "id": "tc3",
                                "name": "read_file",
                                "args": {"path": "src/main.rs"},
                                "result": "ignored non-shell"
                            }
                        ]
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        // Unrelated Gemini project must be skipped.
        std::fs::write(
            other_chats.join("session-other.json"),
            serde_json::json!({
                "sessionId": "gem-other",
                "projectHash": other_hash,
                "messages": [{
                    "timestamp": "2099-01-01T00:01:00.000Z",
                    "toolCalls": [{
                        "name": "run_shell_command",
                        "args": {"command": "pytest"},
                        "result": [{"functionResponse": {"response": {"output": "x".repeat(5000)}}}]
                    }]
                }]
            })
            .to_string(),
        )
        .unwrap();

        let gemini = super::scan_gemini_in(&gemini_home, &ws, &exclusions, since, since_ms);
        assert_eq!(gemini.sessions.len(), 1);
        assert_eq!(gemini.commands(), 2);
        let unrouted_gem = gemini.groups.get(&Route::SupportedNotRouted).unwrap();
        assert_eq!(unrouted_gem.commands, 1);
        assert_eq!(unrouted_gem.output_bytes, cargo_out.len() as u64);
        assert_eq!(
            unrouted_gem.labels.get("cargo test"),
            Some(&(1, cargo_out.len() as u64))
        );
        let routed_gem = gemini.groups.get(&Route::ThroughJustless).unwrap();
        assert_eq!(routed_gem.commands, 1);
        assert_eq!(routed_gem.output_bytes, routed_out.len() as u64);

        // 2. Synthetic OpenCode storage: session + message + part JSONs (+ unrelated project).
        let oc_storage = temp.path().join("opencode/storage");
        std::fs::create_dir_all(oc_storage.join("session/proj-1")).unwrap();
        std::fs::create_dir_all(oc_storage.join("session/proj-other")).unwrap();
        std::fs::create_dir_all(oc_storage.join("message/ses-1")).unwrap();
        std::fs::create_dir_all(oc_storage.join("part/msg-1")).unwrap();
        std::fs::create_dir_all(oc_storage.join("part/msg-other")).unwrap();

        std::fs::write(
            oc_storage.join("session/proj-1/ses-1.json"),
            serde_json::json!({"id": "ses-1", "projectID": "proj-1", "directory": ws.root})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            oc_storage.join("session/proj-other/ses-other.json"),
            serde_json::json!({"id": "ses-other", "projectID": "proj-other", "directory": other})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            oc_storage.join("message/ses-1/msg-1.json"),
            serde_json::json!({"id": "msg-1", "sessionID": "ses-1", "role": "assistant"})
                .to_string(),
        )
        .unwrap();
        let pytest_out = "3 passed in 0.42s\n".repeat(80);
        std::fs::write(
            oc_storage.join("part/msg-1/prt-1.json"),
            serde_json::json!({
                "id": "prt-1",
                "sessionID": "ses-1",
                "messageID": "msg-1",
                "type": "tool",
                "tool": "bash",
                "state": {
                    "status": "completed",
                    "input": {"command": "pytest tests/unit"},
                    "output": pytest_out,
                    "time": {"start": 4_000_000_000_000u64, "end": 4_000_000_001_000u64}
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            oc_storage.join("part/msg-other/prt-other.json"),
            serde_json::json!({
                "id": "prt-other",
                "sessionID": "ses-other",
                "type": "tool",
                "tool": "bash",
                "state": {
                    "status": "completed",
                    "input": {"command": "cargo build"},
                    "output": "z".repeat(4000),
                    "time": {"end": 4_000_000_001_000u64}
                }
            })
            .to_string(),
        )
        .unwrap();

        let opencode = super::scan_opencode_in(&oc_storage, &ws, &exclusions, since, since_ms);
        assert_eq!(opencode.sessions.len(), 1);
        assert_eq!(opencode.commands(), 1);
        let unrouted_oc = opencode.groups.get(&Route::SupportedNotRouted).unwrap();
        assert_eq!(unrouted_oc.output_bytes, pytest_out.len() as u64);
        assert_eq!(
            unrouted_oc.labels.get("pytest"),
            Some(&(1, pytest_out.len() as u64))
        );
    }

    #[test]
    fn opencode_session_ids_never_name_folders_outside_its_storage() {
        use std::time::{Duration, SystemTime};

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(&root)).unwrap();
        let exclusions = justless_hooks::rewrite::Exclusions::default();
        let since = SystemTime::now() - Duration::from_secs(3600);
        let since_ms = justless_state::history::now_ms().saturating_sub(3_600_000);
        let storage = temp.path().join("opencode");
        for dir in ["session/proj", "message", "part/msg-out"] {
            std::fs::create_dir_all(storage.join(dir)).unwrap();
        }
        // A message folder outside the storage, holding one message.
        let outside = temp.path().join("outside/msgs");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("msg-out.json"), "{}").unwrap();
        let part = serde_json::json!({"type": "tool", "tool": "bash", "sessionID": "",
            "state": {"status": "completed", "input": {"command": "cargo test"},
                "output": "o".repeat(4321),
                "time": {"start": 4_000_000_000_000u64, "end": 4_000_000_001_000u64}}});
        std::fs::write(storage.join("part/msg-out/prt-1.json"), part.to_string()).unwrap();
        // Session ids that are an absolute path or climb out of `message/`.
        let absolute = outside.to_string_lossy().into_owned();
        for id in [absolute.as_str(), "../../outside/msgs"] {
            let session = serde_json::json!({"id": id, "directory": root});
            let file = storage.join("session/proj/ses-1.json");
            std::fs::write(&file, session.to_string()).unwrap();
            let opencode = super::scan_opencode_in(&storage, &ws, &exclusions, since, since_ms);
            assert_eq!(opencode.commands(), 0, "{id}");
        }
    }

    #[test]
    fn cursor_jsonl_transcripts_discover_labels_and_bytes() {
        use std::time::{Duration, SystemTime};

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("my_cursor_repo");
        std::fs::create_dir_all(&root).unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(&root)).unwrap();
        let exclusions = justless_hooks::rewrite::Exclusions::default();
        let since = SystemTime::now() - Duration::from_secs(3600);
        let since_ms = justless_state::history::now_ms().saturating_sub(3_600_000);

        let cursor_home = temp.path().join("cursor");
        let slug = super::normalize_slug_collapsed(&ws.root.to_string_lossy());
        let transcripts = cursor_home
            .join("projects")
            .join(&slug)
            .join("agent-transcripts");
        let nested = transcripts.join("nested-session");
        let unrelated = cursor_home
            .join("projects")
            .join("some-other-repo")
            .join("agent-transcripts");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();

        let diff_out = "+fn cursor_saved() {}\n".repeat(150);
        let clippy_out = "warning: unused variable\n".repeat(60);
        let routed_out = "ok\n[justless run-Cur1 · exit 0]";

        // Flat transcript using Anthropic-style `Shell` tool_use/tool_result + noise lines.
        let s1 = [
            serde_json::json!({"role":"user","message":{"content":[{"type":"text","text":"check diff"}]}}).to_string(),
            serde_json::json!({"role":"assistant","timestamp":"2099-01-01T00:00:00Z","message":{"content":[
                {"type":"tool_use","id":"c1","name":"Read","input":{"path":"src/lib.rs"}},
                {"type":"tool_use","id":"c2","name":"Shell","input":{"command":"git diff src/main.rs"}}
            ]}}).to_string(),
            serde_json::json!({"role":"user","timestamp":"2099-01-01T00:00:01Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c1","content":"read noise".repeat(200)},
                {"type":"tool_result","tool_use_id":"c2","content":diff_out}
            ]}}).to_string(),
            serde_json::json!({"role":"assistant","timestamp":"2099-01-01T00:00:02Z","message":{"content":[
                {"type":"tool_use","id":"c3","name":"Shell","input":{"command":"cargo test"}}
            ]}}).to_string(),
            serde_json::json!({"role":"user","timestamp":"2099-01-01T00:00:03Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c3","content":routed_out}
            ]}}).to_string(),
        ]
        .join("\n");
        std::fs::write(transcripts.join("s1.jsonl"), s1).unwrap();

        // Nested `<id>/<id>.jsonl` transcript using OpenAI-style `run_terminal_cmd` tool_calls.
        let s2 = [
            serde_json::json!({
                "role": "assistant",
                "timestamp": "2099-01-01T00:01:00Z",
                "tool_calls": [{
                    "id": "call_clippy",
                    "type": "function",
                    "function": {
                        "name": "run_terminal_cmd",
                        "arguments": "{\"command\":\"cargo clippy --all-targets\"}"
                    }
                }]
            })
            .to_string(),
            serde_json::json!({
                "role": "tool",
                "timestamp": "2099-01-01T00:01:02Z",
                "tool_call_id": "call_clippy",
                "content": clippy_out
            })
            .to_string(),
        ]
        .join("\n");
        std::fs::write(nested.join("nested-session.jsonl"), s2).unwrap();

        // Unrelated Cursor project must not be counted.
        std::fs::write(
            unrelated.join("other.jsonl"),
            serde_json::json!({
                "type": "tool_use",
                "name": "Shell",
                "input": {"command": "npm test"},
                "output": "noise".repeat(500)
            })
            .to_string(),
        )
        .unwrap();

        let cursor = super::scan_cursor_in(&cursor_home, &ws, &exclusions, since, since_ms);
        assert_eq!(cursor.sessions.len(), 2);
        assert_eq!(cursor.commands(), 3);
        let unrouted = cursor.groups.get(&Route::SupportedNotRouted).unwrap();
        assert_eq!(unrouted.commands, 2);
        assert_eq!(
            unrouted.output_bytes,
            (diff_out.len() + clippy_out.len()) as u64
        );
        assert_eq!(
            unrouted.labels.get("git diff"),
            Some(&(1, diff_out.len() as u64))
        );
        assert_eq!(
            unrouted.labels.get("cargo clippy"),
            Some(&(1, clippy_out.len() as u64))
        );
        let routed_group = cursor.groups.get(&Route::ThroughJustless).unwrap();
        assert_eq!(routed_group.commands, 1);
        assert_eq!(routed_group.output_bytes, routed_out.len() as u64);

        let opps = super::opportunities_json_for(&[("cursor", &cursor.groups)]);
        assert_eq!(opps.len(), 2);
        assert_eq!(opps[0]["label"], "git diff");
        assert_eq!(opps[0]["clients"], serde_json::json!(["cursor"]));
    }

    #[test]
    fn discover_output_never_leaks_arguments_secrets_or_raw_output() {
        use std::time::{Duration, SystemTime};

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("privacy_repo");
        std::fs::create_dir_all(&root).unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(&root)).unwrap();
        let exclusions = justless_hooks::rewrite::Exclusions::default();
        let since = SystemTime::now() - Duration::from_secs(3600);
        let since_ms = justless_state::history::now_ms().saturating_sub(3_600_000);

        let secret_arg = "SECRET_ARG_TOKEN_ghp_99887766";
        let secret_path = "secrets/payroll_2099.sql";
        let secret_stdout = "AWS_SECRET_ACCESS_KEY=SUPER_SENSITIVE_RAW_STDOUT_LINE\n";

        // Cursor transcript with secret arguments and secret raw output.
        let cursor_home = temp.path().join("cursor");
        let slug = super::normalize_slug_collapsed(&ws.root.to_string_lossy());
        let cursor_dir = cursor_home
            .join("projects")
            .join(&slug)
            .join("agent-transcripts");
        std::fs::create_dir_all(&cursor_dir).unwrap();
        std::fs::write(
            cursor_dir.join("sess.jsonl"),
            [
                serde_json::json!({"role":"assistant","timestamp":"2099-01-01T00:00:00Z","message":{"content":[
                    {"type":"tool_use","id":"s1","name":"Shell","input":{"command":format!("rg {secret_arg} {secret_path}")}}
                ]}}).to_string(),
                serde_json::json!({"role":"user","timestamp":"2099-01-01T00:00:01Z","message":{"content":[
                    {"type":"tool_result","tool_use_id":"s1","content":secret_stdout.repeat(20)}
                ]}}).to_string(),
            ]
            .join("\n"),
        )
        .unwrap();

        // Cline task with XML `<execute_command>` containing secret args and stdout.
        let cline_tasks = temp.path().join("cline_tasks");
        let task_dir = cline_tasks.join("1999999999000");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(
            task_dir.join("api_conversation_history.json"),
            serde_json::json!([
                {
                    "role": "user",
                    "content": [{"type": "text", "text": format!("<environment_details>\n# Current Working Directory ({})\n</environment_details>", ws.root.display())}]
                },
                {
                    "role": "assistant",
                    "content": [{"type": "text", "text": format!("<execute_command>\n<command>cargo test -- {secret_arg}</command>\n</execute_command>")}]
                },
                {
                    "role": "user",
                    "content": [{"type": "text", "text": format!("[execute_command for 'cargo test -- {secret_arg}'] Result:\nCommand executed.\nOutput:\n{}", secret_stdout.repeat(10))}]
                }
            ])
            .to_string(),
        )
        .unwrap();

        let cursor = super::scan_cursor_in(&cursor_home, &ws, &exclusions, since, since_ms);
        let cline = super::scan_cline_like_in(
            &mut super::Tasks::default(),
            std::slice::from_ref(&cline_tasks),
            ("cline", "Cline", Some("init --agent cline")),
            &ws,
            &exclusions,
            (since, since_ms),
        );
        assert_eq!(cursor.commands(), 1);
        assert_eq!(cline.commands(), 1);

        let report = super::DiscoverReport {
            claude_dir: Some(temp.path().join("claude_empty")),
            claude_sessions: BTreeSet::new(),
            claude_parts: BTreeMap::new(),
            claude_groups: BTreeMap::new(),
            claude_unrouted: BTreeMap::new(),
            claude_unreadable_permissions: false,
            codex: crate::rollouts::Coverage::default(),
            agy: crate::agy_sessions::Coverage::default(),
            agents: vec![cursor, cline],
        };
        let json_out = serde_json::to_string_pretty(&report.to_json(30, true)).unwrap();
        let text_out = report.to_text(&ws, 30, true);

        // Expected labels and client sections appear.
        assert!(text_out.contains("Cursor ran 1 shell command(s)"));
        assert!(text_out.contains("Cline ran 1 shell command(s)"));
        assert!(text_out.contains("cargo test"));
        assert!(text_out.contains("rg"));
        assert!(json_out.contains("\"cursor\""));
        assert!(json_out.contains("\"cline\""));

        // Neither JSON nor plain-text output ever leaks arguments, paths, or stdout.
        for forbidden in [
            secret_arg,
            "ghp_99887766",
            secret_path,
            "payroll_2099",
            "AWS_SECRET_ACCESS_KEY",
            "SUPER_SENSITIVE_RAW_STDOUT_LINE",
        ] {
            assert!(
                !json_out.contains(forbidden),
                "leaked `{forbidden}` in JSON:\n{json_out}"
            );
            assert!(
                !text_out.contains(forbidden),
                "leaked `{forbidden}` in text:\n{text_out}"
            );
        }
    }

    #[test]
    fn streaming_prefilter_preserves_exact_results_for_claude_codex_and_agy() {
        use std::collections::HashMap;

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("prefilter_repo");
        std::fs::create_dir_all(&root).unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(&root)).unwrap();
        let root_str = ws.root.to_string_lossy().into_owned();
        let exclusions = justless_hooks::rewrite::Exclusions::default();
        let since_ms = 1_700_000_000_000u64;

        // 1. Claude Code transcript with noise, non-Bash Read/Edit tools, orphaned Bash call,
        // api-request-blob, and permissionMode transitions.
        let claude_file = temp.path().join("claude_session.jsonl");
        let mut claude_lines = vec![
            serde_json::json!({"type":"permission-mode","permissionMode":"bypassPermissions"}).to_string(),
            serde_json::json!({"type":"api-request-blob","payload":"{\"tool_use\":\"Bash\",\"tool_result\":\"noise\"}".repeat(20)}).to_string(),
            serde_json::json!({"type":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:00Z","message":{"content":[
                {"type":"tool_use","id":"orphan_bash","name":"Bash","input":{"command":"cargo build"}}
            ]}}).to_string(),
        ];
        for i in 0..25 {
            claude_lines.push(serde_json::json!({"type":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:01Z","message":{"content":[
                {"type":"tool_use","id":format!("read_{i}"),"name":"Read","input":{"file_path":"src/lib.rs"}}
            ]}}).to_string());
            claude_lines.push(serde_json::json!({"type":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:02Z","message":{"content":[
                {"type":"tool_result","tool_use_id":format!("read_{i}"),"content":"file body ".repeat(100)}
            ]}}).to_string());
        }
        claude_lines.push(serde_json::json!({"type":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:03Z","message":{"content":[
            {"type":"tool_use","id":"bash_1","name":"Bash","input":{"command":"cargo test"}}
        ]}}).to_string());
        claude_lines.push(serde_json::json!({"type":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:04Z","message":{"content":[
            {"type":"tool_result","tool_use_id":"bash_1","content":"running 4 tests\n".repeat(40)}
        ]}}).to_string());
        std::fs::write(&claude_file, claude_lines.join("\n")).unwrap();

        let run_claude = |prefilter: bool| {
            let mut ctx = super::ClaudeScanContext {
                workspace: &ws,
                first_date: "2020-01-01",
                plan: true,
                exclusions: &exclusions,
                post_run: None,
                rules: None,
                session_modes: HashMap::new(),
                groups: BTreeMap::new(),
                unrouted: BTreeMap::new(),
                sessions: BTreeSet::new(),
                parts: BTreeMap::new(),
                places: HashMap::new(),
            };
            let mut parsed = 0usize;
            super::scan_claude_file(
                &mut ctx,
                &claude_file,
                "s1",
                true,
                prefilter,
                Some(&mut parsed),
            );
            (ctx.groups, ctx.sessions, parsed)
        };
        let (cl_fast, cl_sess_fast, cl_parsed_fast) = run_claude(true);
        let (cl_full, cl_sess_full, cl_parsed_full) = run_claude(false);
        assert_eq!(
            super::groups_json(&cl_fast),
            super::groups_json(&cl_full),
            "Claude prefilter changed grouped results"
        );
        assert_eq!(cl_sess_fast, cl_sess_full);
        assert!(
            cl_parsed_fast * 4 < cl_parsed_full,
            "expected Claude prefilter to skip noise: fast={cl_parsed_fast}, full={cl_parsed_full}"
        );

        // 2. Codex rollout with apply_patch noise, direct exec_command, and code-mode script.
        let codex_file = temp.path().join("rollout-2099-s1.jsonl");
        let mut codex_lines = vec![
            serde_json::json!({"timestamp":"2099-01-01T00:00:00Z","type":"session_meta","payload":{"session_id":"codex-1","cwd":&root_str}}).to_string(),
        ];
        for i in 0..25 {
            codex_lines.push(serde_json::json!({"timestamp":"2099-01-01T00:00:01Z","type":"response_item","payload":{"type":"function_call","name":"apply_patch","call_id":format!("p_{i}"),"arguments":"{}"}}).to_string());
            codex_lines.push(serde_json::json!({"timestamp":"2099-01-01T00:00:01Z","type":"response_item","payload":{"type":"function_call_output","call_id":format!("p_{i}"),"output":"patched ".repeat(80)}}).to_string());
        }
        codex_lines.push(serde_json::json!({"timestamp":"2099-01-01T00:00:02Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"sh_1","arguments":"{\"cmd\":\"git status\"}"}}).to_string());
        codex_lines.push(serde_json::json!({"timestamp":"2099-01-01T00:00:03Z","type":"response_item","payload":{"type":"function_call_output","call_id":"sh_1","output":"Process exited with code 0\nOutput:\nM src/lib.rs\n"}}).to_string());
        codex_lines.push(serde_json::json!({"timestamp":"2099-01-01T00:00:04Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"scr_1"}}).to_string());
        codex_lines.push(serde_json::json!({"timestamp":"2099-01-01T00:00:05Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"scr_1","output":"script done"}}).to_string());
        std::fs::write(&codex_file, codex_lines.join("\n")).unwrap();

        let (cx_scan_fast, cx_fast, cx_parsed_fast) =
            crate::rollouts::read_for_test(&codex_file, &ws.root, since_ms, true);
        let (cx_scan_full, cx_full, cx_parsed_full) =
            crate::rollouts::read_for_test(&codex_file, &ws.root, since_ms, false);
        assert_eq!(cx_fast.len(), cx_full.len());
        assert_eq!(cx_fast.len(), 1);
        assert_eq!(cx_fast[0].command, cx_full[0].command);
        assert_eq!(cx_fast[0].bytes, cx_full[0].bytes);
        assert_eq!(cx_scan_fast.scripts, cx_scan_full.scripts);
        assert_eq!(cx_scan_fast.script_bytes, cx_scan_full.script_bytes);
        assert!(
            cx_parsed_fast * 4 < cx_parsed_full,
            "expected Codex prefilter to skip noise: fast={cx_parsed_fast}, full={cx_parsed_full}"
        );

        // 3. Antigravity transcript with many non-shell read_file turns + mixed shell + bg task.
        let agy_file = temp.path().join("transcript_full.jsonl");
        let mut agy_lines = Vec::new();
        for i in 0..25 {
            agy_lines.push(
                serde_json::json!({"type":"USER_INPUT","content":format!("turn {i}")}).to_string(),
            );
            agy_lines.push(serde_json::json!({"type":"PLANNER_RESPONSE","created_at":"2099-01-01T00:00:00Z","tool_calls":[
                {"name":"read_file","args":{"Path":"src/main.rs"}}
            ]}).to_string());
            agy_lines.push(serde_json::json!({"type":"GENERIC","created_at":"2099-01-01T00:00:01Z","content":"big file ".repeat(100)}).to_string());
        }
        agy_lines.push(serde_json::json!({"type":"PLANNER_RESPONSE","created_at":"2099-01-01T00:01:00Z","tool_calls":[
            {"name":"read_file","args":{"Path":"Cargo.toml"}},
            {"name":"run_command","args":{"CommandLine":"cargo check"}},
            {"name":"read_file","args":{"Path":"README.md"}}
        ]}).to_string());
        agy_lines.push(serde_json::json!({"type":"GENERIC","created_at":"2099-01-01T00:01:01Z","content":"cargo toml text"}).to_string());
        agy_lines.push(serde_json::json!({"type":"GENERIC","created_at":"2099-01-01T00:01:02Z","content":"Command exited with code 0.\n\nCommand output:\nFinished dev\n"}).to_string());
        agy_lines.push(serde_json::json!({"type":"GENERIC","created_at":"2099-01-01T00:01:03Z","content":"trailing readme skipped"}).to_string());
        std::fs::write(&agy_file, agy_lines.join("\n")).unwrap();

        let (ag_scan_fast, ag_fast, ag_parsed_fast) =
            crate::agy_sessions::read_for_test(&agy_file, "agy-1", false, since_ms, true);
        let (ag_scan_full, ag_full, ag_parsed_full) =
            crate::agy_sessions::read_for_test(&agy_file, "agy-1", false, since_ms, false);
        assert_eq!(ag_fast.len(), ag_full.len());
        assert_eq!(ag_fast.len(), 1);
        assert_eq!(ag_fast[0].command, ag_full[0].command);
        assert_eq!(ag_fast[0].bytes, ag_full[0].bytes);
        assert_eq!(ag_scan_fast.sessions, ag_scan_full.sessions);
        assert!(
            ag_parsed_fast * 4 < ag_parsed_full,
            "expected Agy prefilter to skip noise: fast={ag_parsed_fast}, full={ag_parsed_full}"
        );
    }

    #[test]
    fn cursor_unmatched_tool_use_id_never_steals_anonymous_shell_call() {
        use std::time::{Duration, SystemTime};

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("cursor_anon_repo");
        std::fs::create_dir_all(&root).unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(&root)).unwrap();
        let exclusions = justless_hooks::rewrite::Exclusions::default();
        let since = SystemTime::now() - Duration::from_secs(3600);
        let since_ms = justless_state::history::now_ms().saturating_sub(3_600_000);

        let cursor_home = temp.path().join("cursor");
        let slug = super::normalize_slug_collapsed(&ws.root.to_string_lossy());
        let cursor_dir = cursor_home
            .join("projects")
            .join(&slug)
            .join("agent-transcripts");
        std::fs::create_dir_all(&cursor_dir).unwrap();

        let non_shell_payload = "FILE_CONTENTS_FROM_READ_TOOL\n".repeat(40);
        let shell_payload = "real shell output\n".repeat(10);
        std::fs::write(
            cursor_dir.join("anon.jsonl"),
            [
                // Anonymous shell tool_use (no `id`) queued in `anonymous`.
                serde_json::json!({"role":"assistant","timestamp":"2099-01-01T00:00:00Z","message":{"content":[
                    {"type":"tool_use","name":"Shell","input":{"command":"git status"}}
                ]}}).to_string(),
                // Non-shell tool_result with an explicit unmatched `tool_use_id` MUST NOT pop `anonymous`.
                serde_json::json!({"role":"user","timestamp":"2099-01-01T00:00:01Z","message":{"content":[
                    {"type":"tool_result","tool_use_id":"read_file_42","content":non_shell_payload}
                ]}}).to_string(),
                // Anonymous tool_result (no `tool_use_id`) matches the queued anonymous shell call.
                serde_json::json!({"role":"user","timestamp":"2099-01-01T00:00:02Z","message":{"content":[
                    {"type":"tool_result","content":shell_payload}
                ]}}).to_string(),
            ]
            .join("\n"),
        )
        .unwrap();

        let cursor = super::scan_cursor_in(&cursor_home, &ws, &exclusions, since, since_ms);
        assert_eq!(cursor.commands(), 1);
        let unrouted = cursor.groups.get(&Route::SupportedNotRouted).unwrap();
        assert_eq!(
            unrouted.labels.get("git status"),
            Some(&(1, shell_payload.len() as u64))
        );
    }

    #[test]
    fn justless_disable_commands_symlinks_and_oversized_files_skip_cleanly_with_zero_leaks() {
        use std::collections::HashMap;
        use std::time::{Duration, SystemTime};

        let none = justless_hooks::rewrite::Exclusions::default();

        // 1. Direct `Route::unrouted` classifies `JUSTLESS_DISABLE=<non-0>` as Excluded
        //    (never SupportedNotRouted), while `JUSTLESS_DISABLE=0` and data arguments still route.
        for disabled_cmd in [
            "JUSTLESS_DISABLE=1 cargo test",
            "FOO=1 JUSTLESS_DISABLE=true git status",
            "env JUSTLESS_DISABLE=1 cargo clippy",
            "env -i JUSTLESS_DISABLE=1 rg foo src",
            "export JUSTLESS_DISABLE=1 && cargo test",
            "timeout 30 JUSTLESS_DISABLE=1 cargo build",
        ] {
            assert!(
                super::command_disables_justless(disabled_cmd),
                "{disabled_cmd}"
            );
            assert_eq!(
                Route::unrouted(
                    disabled_cmd,
                    "cargo test",
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::Excluded,
                "{disabled_cmd}"
            );
        }
        for active_cmd in [
            "JUSTLESS_DISABLE=0 cargo test",
            "JUSTLESS_DISABLE= cargo test",
            "rg 'JUSTLESS_DISABLE=1' src",
            "cargo test",
        ] {
            assert!(
                !super::command_disables_justless(active_cmd),
                "{active_cmd}"
            );
        }

        // 2. Claude & Cursor scanners skip `JUSTLESS_DISABLE=1` commands cleanly while keeping
        //    `JUSTLESS_DISABLE=0` and never leaking secrets (even when pasted as a command token).
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("disable_repo");
        std::fs::create_dir_all(&root).unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(&root)).unwrap();
        let root_str = ws.root.to_string_lossy().into_owned();
        let since = SystemTime::now() - Duration::from_secs(3600);
        let since_ms = justless_state::history::now_ms().saturating_sub(3_600_000);

        let secret_token = concat!("ghp", "_99887766554433221100aabbccddeeff00");
        let secret_stdout = "TOKEN=SUPER_SECRET_DISABLE_STDOUT_VALUE\n";

        let claude_file = temp.path().join("claude_disable.jsonl");
        let claude_lines = [
            serde_json::json!({"type":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:00Z","message":{"content":[
                {"type":"tool_use","id":"d1","name":"Bash","input":{"command":format!("JUSTLESS_DISABLE=1 cargo test -- {secret_token}")}}
            ]}}).to_string(),
            serde_json::json!({"type":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:01Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"d1","content":secret_stdout}
            ]}}).to_string(),
            serde_json::json!({"type":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:02Z","message":{"content":[
                {"type":"tool_use","id":"d2","name":"Bash","input":{"command":"env JUSTLESS_DISABLE=true git status"}}
            ]}}).to_string(),
            serde_json::json!({"type":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:03Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"d2","content":"M src/lib.rs\n"}
            ]}}).to_string(),
            serde_json::json!({"type":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:04Z","message":{"content":[
                {"type":"tool_use","id":"a1","name":"Bash","input":{"command":format!("JUSTLESS_DISABLE=0 git status -- {secret_token}")}}
            ]}}).to_string(),
            serde_json::json!({"type":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:05Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"a1","content":secret_stdout}
            ]}}).to_string(),
            serde_json::json!({"type":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:06Z","message":{"content":[
                {"type":"tool_use","id":"t1","name":"Bash","input":{"command":secret_token}}
            ]}}).to_string(),
            serde_json::json!({"type":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:07Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"t1","content":secret_stdout}
            ]}}).to_string(),
        ];
        std::fs::write(&claude_file, claude_lines.join("\n")).unwrap();

        let mut ctx = super::ClaudeScanContext {
            workspace: &ws,
            first_date: "2020-01-01",
            plan: true,
            exclusions: &none,
            post_run: None,
            rules: None,
            session_modes: HashMap::new(),
            groups: BTreeMap::new(),
            unrouted: BTreeMap::new(),
            sessions: BTreeSet::new(),
            parts: BTreeMap::new(),
            places: HashMap::new(),
        };
        super::scan_claude_file(&mut ctx, &claude_file, "s1", true, true, None);
        let total_claude: u64 = ctx.groups.values().map(|g| g.commands).sum();
        assert_eq!(
            total_claude, 2,
            "only JUSTLESS_DISABLE=0 and token cmd counted"
        );
        assert!(
            !ctx.groups
                .values()
                .any(|g| g.labels.contains_key("cargo test")),
            "JUSTLESS_DISABLE=1 cargo test must be skipped"
        );
        assert_eq!(discover_label(secret_token), "other");

        // 3. Cursor skips `JUSTLESS_DISABLE=1`, invalid UTF-8 lines, oversized files, and symlinks.
        let cursor_home = temp.path().join("cursor");
        let slug = super::normalize_slug_collapsed(&ws.root.to_string_lossy());
        let cursor_dir = cursor_home
            .join("projects")
            .join(&slug)
            .join("agent-transcripts");
        std::fs::create_dir_all(&cursor_dir).unwrap();
        let mut cursor_bytes = Vec::new();
        cursor_bytes.extend_from_slice(
            serde_json::json!({"role":"assistant","timestamp":"2099-01-01T00:00:00Z","message":{"content":[
                {"type":"tool_use","id":"c1","name":"Shell","input":{"command":"JUSTLESS_DISABLE=1 cargo test"}}
            ]}}).to_string().as_bytes(),
        );
        cursor_bytes.push(b'\n');
        // Invalid UTF-8 line must be skipped without aborting the file scan.
        cursor_bytes.extend_from_slice(&[0xff, 0xfe, b'{', b'}', b'\n']);
        cursor_bytes.extend_from_slice(
            serde_json::json!({"role":"user","timestamp":"2099-01-01T00:00:01Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c1","content":secret_stdout}
            ]}}).to_string().as_bytes(),
        );
        cursor_bytes.push(b'\n');
        cursor_bytes.extend_from_slice(
            serde_json::json!({"role":"assistant","timestamp":"2099-01-01T00:00:02Z","message":{"content":[
                {"type":"tool_use","id":"c2","name":"Shell","input":{"command":format!("cargo test -- {secret_token}")}}
            ]}}).to_string().as_bytes(),
        );
        cursor_bytes.push(b'\n');
        cursor_bytes.extend_from_slice(
            serde_json::json!({"role":"user","timestamp":"2099-01-01T00:00:03Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c2","content":secret_stdout}
            ]}}).to_string().as_bytes(),
        );
        cursor_bytes.push(b'\n');
        std::fs::write(cursor_dir.join("real.jsonl"), &cursor_bytes).unwrap();

        // Symlinked transcript pointing outside must be ignored cleanly.
        #[cfg(unix)]
        {
            let outside = temp.path().join("outside.jsonl");
            std::fs::write(&outside, &cursor_bytes).unwrap();
            std::os::unix::fs::symlink(&outside, cursor_dir.join("linked.jsonl")).unwrap();
            assert!(
                super::read_bounded_utf8(&cursor_dir.join("linked.jsonl"), 1024 * 1024).is_none()
            );
            let mut seen = 0usize;
            super::for_each_jsonl_line(
                &cursor_dir.join("linked.jsonl"),
                Some(1024 * 1024),
                |_, _| {
                    seen += 1;
                    true
                },
            );
            assert_eq!(seen, 0, "symlinked jsonl must never be read");
        }

        // Oversized file limit enforced cleanly by `for_each_jsonl_line` and `read_bounded_utf8`.
        let small = temp.path().join("capped.jsonl");
        std::fs::write(&small, "1234567890\n").unwrap();
        assert!(super::read_bounded_utf8(&small, 5).is_none());
        let mut seen = 0usize;
        super::for_each_jsonl_line(&small, Some(5), |_, _| {
            seen += 1;
            true
        });
        assert_eq!(seen, 0, "oversized file must be skipped");

        let cursor = super::scan_cursor_in(&cursor_home, &ws, &none, since, since_ms);
        assert_eq!(
            cursor.commands(),
            1,
            "only non-disabled command in real.jsonl"
        );

        let report = super::DiscoverReport {
            claude_dir: Some(temp.path().join("claude_empty")),
            claude_sessions: ctx.sessions,
            claude_parts: ctx.parts,
            claude_groups: ctx.groups,
            claude_unrouted: ctx.unrouted,
            claude_unreadable_permissions: false,
            codex: crate::rollouts::Coverage::default(),
            agy: crate::agy_sessions::Coverage::default(),
            agents: vec![cursor],
        };
        let json_out = serde_json::to_string_pretty(&report.to_json(30, true)).unwrap();
        let text_out = report.to_text(&ws, 30, true);
        for forbidden in [secret_token, "SUPER_SECRET_DISABLE_STDOUT_VALUE"] {
            assert!(
                !json_out.contains(forbidden),
                "leaked `{forbidden}` in JSON:\n{json_out}"
            );
            assert!(
                !text_out.contains(forbidden),
                "leaked `{forbidden}` in text:\n{text_out}"
            );
        }
    }
}

#[cfg(test)]
mod label_secret_tests {
    use super::sanitize_discover_label;

    #[test]
    fn token_shaped_labels_collapse_to_other() {
        let webhook = ["whsec", "_1234567890abcdef1234567890abcdef"].concat();
        let jwt = ["eyJ", "hbGciOiJIUzI1NiJ9"].concat();
        let upper_gh = ["GHP", "_a1B2c3D4e5F6g7H8i9J0"].concat();
        let lower_aws = ["akia", "1234567890abcdef"].concat();
        let aws_abia = ["ABIA", "1234567890ABCDEF"].concat();
        let stripe_prod = ["sk_prod", "_1234567890abcdef"].concat();
        let slack_app = ["xapp", "-1-A0123456789-abcdef"].concat();
        let random_blob = ["Zx8Qk2Lp9Vr4Tn7W", "m3Yb6Hc1Jk5Nm9Pq"].concat();
        let alt_b64 = ["aBcDeFgHiJkLmNoP", "qRsTuVwXyZ-_aBcDeFgH"].concat();
        let caps_key = ["K9X4M2P7Q8R5T1W", "3V6N0Y2B4C8"].concat();
        let supa = ["sbp_", "a1b2c3d4e5f6789012345678901234567890"].concat();
        let uuid = "deadbeef-1234-5678-9abc-def012345678".to_owned();
        for token in [
            webhook,
            jwt,
            upper_gh,
            lower_aws,
            aws_abia,
            stripe_prod,
            slack_app,
            random_blob,
            alt_b64,
            caps_key,
            supa,
            uuid,
        ] {
            assert_eq!(sanitize_discover_label(token.clone()), "other", "{token}");
        }
        let aws_secret = ["wJalrXUtnFEMI/", "K7MDENG/", "bPxRfiCYEXAMPLEKEY --foo"].concat();
        assert_eq!(super::discover_label(&aws_secret), "other");
        let aws_tok = ["wJalrXUtnFEMI/", "K7MDENG/", "bPxRfiCYEXAMPLEKEY"].concat();
        let aws_dq = ["wJalrXUtnFEMI/", "K7MDENG/", "\"bPxRfiCYEXAMPLEKEY\""].concat();
        let aws_sq = ["wJalrXUtnFEMI/", "'K7MDENG'/", "bPxRfiCYEXAMPLEKEY"].concat();
        for wrapped in [
            format!("cd sub && {aws_tok}"),
            format!("env {aws_tok}"),
            format!(r#"FOO="a b" {aws_tok}"#),
            aws_dq.clone(),
            aws_sq.clone(),
            format!("cd sub && {aws_dq}"),
            format!("env {aws_sq}"),
            format!("bash -c '{aws_tok} arg'"),
            format!("sh -c '{aws_tok} arg'"),
            format!("sh -ce '{aws_tok} arg'"),
            format!("bash -euc '{aws_tok} arg'"),
            format!("/{aws_tok}"),
            format!("./{aws_tok}"),
            format!("../{aws_tok}"),
            format!("//{aws_tok}"),
            format!("././{aws_tok}"),
            format!(
                "/{}",
                aws_tok.replace("bPxRfiCYEXAMPLEKEY", "bpxrficyexamplekey")
            ),
        ] {
            assert_eq!(super::discover_label(&wrapped), "other", "{wrapped}");
        }
        assert_eq!(
            super::discover_label("/Users/Dev1/Workspace99/bin/cargo test"),
            "cargo test"
        );
        // Benign CLI names — including tools sharing short prefixes — must stay intact.
        for safe in [
            "cargo test",
            "golangci-lint",
            "python3 -m unittest",
            "pypi-server",
            "aida64",
            "hf_transfer",
            "sk-check",
        ] {
            assert_eq!(sanitize_discover_label(safe.into()), safe, "{safe}");
        }
    }

    #[test]
    fn discover_label_refines_compose_cargo_toolchains_and_js_workspaces() {
        for (command, expected) in [
            ("docker compose ps -a", "docker compose ps"),
            (
                "docker compose -f compose.yml -p myproj logs --tail 50 secret-svc",
                "docker compose logs",
            ),
            ("podman compose up -d secret-svc", "podman compose up"),
            ("docker compose -f ../outside.yml ps", "docker compose"),
            ("docker compose secret-service", "docker compose"),
            ("cargo +nightly fmt --all -- --check", "cargo fmt"),
            ("cargo --color always fmt", "cargo fmt"),
            ("cargo --version && cargo-nextest run", "cargo"),
            ("pnpm --filter @org/web test", "pnpm test"),
            ("npm --prefix web test", "npm test"),
            ("yarn --cwd app build", "yarn build"),
            ("jj status", "jj status"),
            ("glab mr list", "glab mr"),
        ] {
            assert_eq!(super::discover_label(command), expected, "{command}");
        }
    }

    #[test]
    fn credential_shaped_program_words_collapse_but_real_tools_keep_labels() {
        let lower_digits = concat!("yyshnhx7kptkxjy", "px61ljyy0mrjx2iyh");
        let lower = concat!("mrienriwnlvmhecfehv", "hapsfijaenrltskewqtuv");
        let hex_suffix = concat!("abfe228f219e9cb0eb", "53f16947ccf25e-us6");
        let key_dash = concat!("key-n581u33xtplpft", "75v2seh60kvj50ce9u");
        let underscored = concat!("tok_9f8e7d6c5b4a39", "28170f1e2d3c4b5a6978");
        for token in [lower_digits, lower, hex_suffix, key_dash, underscored] {
            assert_eq!(
                super::discover_label(&format!("{token} status")),
                "other",
                "{token}"
            );
            assert_eq!(sanitize_discover_label(token.into()), "other", "{token}");
            let run = format!("./{token} --flag");
            assert_eq!(super::discover_label(&run), "other", "{run}");
        }
        // A real program run by path keeps its label through hashed folders.
        let nix = concat!(
            "/nix/store/0c8n2wv9xk1q4m7rbz",
            "6f3yj5ld2ha8sp-python3-3.11.9"
        );
        let bazel = concat!(
            "/home/u/.cache/bazel/_bazel_u/3f2a9c4e8b1d7f6a",
            "5c0e9b8d7a6f5e4d"
        );
        let checkout = concat!("./build/9fceb02d0ae598e95dc970", "b74767f19372d61af8");
        for (command, label) in [
            (format!("{nix}/bin/python3 x.py"), "python3"),
            (
                format!("{bazel}/execroot/_main/bazel-out/k8-fastbuild/bin/tool --flag"),
                "tool",
            ),
            (format!("{checkout}/bin/run"), "run"),
        ] {
            assert_eq!(super::discover_label(&command), label, "{command}");
        }
        for tool in [
            "python3",
            "x86_64-linux-gnu-gcc",
            "aarch64-linux-gnu-objdump",
            "x86_64-w64-mingw32-gcc",
            "x86_64-unknown-linux-gnu-gcc",
            "arm-none-eabi-objcopy",
            "i686-w64-mingw32-g++",
            "node20",
            "clang-18",
            "ld.lld",
            "gpg2",
            "7z",
            "k9s",
            "npx",
            "pnpm",
            "kubectl",
            "terraform",
            "golangci-lint",
            "pre-commit",
            "docker-compose",
            "update-ca-certificates",
            "dpkg-reconfigure",
            "wasm32-unknown-unknown",
        ] {
            assert_eq!(sanitize_discover_label(tool.into()), tool, "{tool}");
        }
    }

    #[test]
    fn disable_detection_skips_comments_and_sees_subshells_and_groups() {
        use super::command_disables_justless as disables;
        assert!(!disables("cargo test # && JUSTLESS_DISABLE=1 git status"));
        assert!(!disables("cargo test #JUSTLESS_DISABLE=1"));
        assert!(disables("(JUSTLESS_DISABLE=1 git status)"));
        assert!(disables("{ JUSTLESS_DISABLE=1 git diff; }"));
        assert!(disables("# note\nJUSTLESS_DISABLE=1 cargo test"));
        assert!(disables("sudo JUSTLESS_DISABLE=1 cargo test"));
        assert!(disables("sudo -u root JUSTLESS_DISABLE=1 cargo test"));
        assert!(disables(r#"env -S "FOO=1 JUSTLESS_DISABLE=1 git status""#));
        assert!(disables(
            "env --split-string='FOO=1 JUSTLESS_DISABLE=1 git status'"
        ));
        // A `#` inside a word or quotes is not a comment.
        assert!(disables("echo a#b && JUSTLESS_DISABLE=1 git status"));
        assert!(disables("echo '#' && JUSTLESS_DISABLE=1 git status"));
    }

    #[cfg(unix)]
    #[test]
    fn transcripts_never_follows_a_symlinked_root_dir() {
        let temp = tempfile::TempDir::new().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("session.jsonl"), "{}\n").unwrap();
        let link = temp.path().join("linked_sessions");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut direct = Vec::new();
        super::transcripts(&real, std::time::UNIX_EPOCH, 2, &mut direct);
        assert_eq!(direct.len(), 1);

        let mut via_link = Vec::new();
        super::transcripts(&link, std::time::UNIX_EPOCH, 2, &mut via_link);
        assert!(
            via_link.is_empty(),
            "symlink root must be ignored: {via_link:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cursor_fallback_never_follows_a_symlinked_transcripts_dir() {
        use std::time::{Duration, SystemTime};
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let ws = justless_core::workspace::Workspace::discover(Some(&root)).unwrap();
        let root_str = ws.root.to_string_lossy().into_owned();
        let lines = [
            serde_json::json!({"role":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:00Z","message":{"content":[
                {"type":"tool_use","id":"c1","name":"Shell","input":{"command":"cargo test"}}
            ]}}).to_string(),
            serde_json::json!({"role":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:01Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c1","content":"ok\n"}
            ]}}).to_string(),
        ]
        .join("\n");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("t.jsonl"), &lines).unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir_all(real.join("agent-transcripts")).unwrap();
        std::fs::write(real.join("agent-transcripts/t.jsonl"), &lines).unwrap();
        let linked = temp.path().join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&outside, linked.join("agent-transcripts")).unwrap();

        let none = justless_hooks::rewrite::Exclusions::default();
        let since = SystemTime::now() - Duration::from_secs(3600);
        let since_ms = justless_state::history::now_ms().saturating_sub(3_600_000);
        let scan = |base: &std::path::Path| {
            super::scan_cursor_in(base, &ws, &none, since, since_ms).commands()
        };
        assert_eq!(scan(&real), 1);
        assert_eq!(scan(&linked), 0);
    }
}

#[cfg(test)]
mod long_session_tests {
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn sessions_over_the_line_cap_are_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("long.jsonl");
        // A sparse file larger than the cap: one oversized line of NUL bytes, then a
        // real entry, which must still be seen.
        let mut handle = std::fs::File::create(&file).unwrap();
        handle.set_len(super::MAX_TRANSCRIPT_BYTES + 1).unwrap();
        handle.seek(SeekFrom::End(0)).unwrap();
        handle.write_all(b"\n{\"type\":\"user\"}\n").unwrap();
        drop(handle);

        let mut found = Vec::new();
        super::transcripts(dir.path(), std::time::UNIX_EPOCH, 0, &mut found);
        assert_eq!(found, vec![file.clone()]);
        let mut lines = Vec::new();
        super::for_each_jsonl_line(&file, None, |_, line| {
            lines.push(line.to_owned());
            true
        });
        assert_eq!(lines, vec!["{\"type\":\"user\"}".to_owned()]);
    }
}

#[cfg(test)]
mod wave28_discover_tests {
    use super::*;

    #[test]
    fn wave_10_to_25_labels_and_routing_classify_accurately_across_clients() {
        let none = Exclusions::default();

        // 1. Safe allowlisted command family labels (zero arguments, paths, or secrets).
        for (command, expected_label) in [
            (
                "bazel test //services/orders:checkout_test --test_output=errors",
                "bazel test",
            ),
            (
                "bazel --batch --output_base=/tmp/bz test //...",
                "bazel test",
            ),
            ("rails test test/models/order_test.rb -v", "rails test"),
            ("bundle exec rails test:models", "rails test"),
            ("zig test src/tax.zig", "zig test"),
            ("zig build test --summary all", "zig build test"),
            ("mocha test/orders.test.js --grep secret", "mocha"),
            ("npx mocha -R spec test/", "mocha"),
            ("tflint --chdir=infra/prod", "tflint"),
            ("bandit -r services/billing", "bandit"),
            ("semgrep scan --config p/owasp-top-ten src/", "semgrep scan"),
            ("semgrep --config auto src/", "semgrep"),
            ("helm -n prod lint charts/api --strict", "helm lint"),
            (
                "cargo deny --manifest-path api/Cargo.toml check advisories",
                "cargo deny check",
            ),
            ("poetry -C backend show --tree", "poetry show --tree"),
            ("poetry show requests", "poetry show"),
            ("composer -d app show -t", "composer show --tree"),
            ("composer show symfony/console", "composer show"),
            ("mix deps.tree", "mix deps.tree"),
            ("mix deps.get", "mix deps.get"),
            (
                "swift package --package-path ios show-dependencies",
                "swift package show-dependencies",
            ),
            (
                "dotnet list src/App.csproj package --include-transitive",
                "dotnet list package",
            ),
            ("kubectl -n prod top pods", "kubectl top"),
            ("docker --context prod stats --no-stream", "docker stats"),
            ("git -C repo worktree list", "git worktree list"),
            ("git worktree add ../wt-secret main", "git worktree"),
            ("git submodule status --recursive", "git submodule status"),
            ("git submodule update --init", "git submodule"),
            ("oxlint src/ --deny warnings", "oxlint"),
            // Genuinely unsupported security/static tools stay cleanly labeled.
            ("trivy fs /private/client/repo", "trivy fs"),
            ("checkov -d /private/infra", "checkov"),
            ("detekt --input /private/kotlin", "detekt"),
            ("gitleaks detect --source /private/repo", "gitleaks detect"),
        ] {
            let label = discover_label(command);
            assert_eq!(label, expected_label, "command={command}");
            assert!(!label.contains("secret"), "leaked arg in {label}");
            assert!(!label.contains("private"), "leaked path in {label}");
            assert!(
                !label.contains("prod"),
                "leaked namespace/context in {label}"
            );
        }

        // 2. Display-oriented Waves 10–25 invocations classify as SupportedNotRouted
        //    for Claude Code, Antigravity/Gemini/OpenCode, AND Cursor.
        let supported_commands = [
            "bazel test //services/orders:unit",
            "rails test test/models/user_test.rb",
            "zig test src/main.zig",
            "zig build test",
            "mocha test/api.test.js",
            "tflint --chdir infra",
            "bandit -r src",
            "semgrep scan --config auto src",
            "helm lint charts/app",
            "cargo deny check",
            "poetry show --tree",
            "composer show --tree",
            "mix deps.tree",
            "swift package show-dependencies",
            "dotnet list MyApp.csproj package",
            "kubectl -n prod top pods",
            "docker stats --no-stream",
            "git worktree list",
            "git submodule status",
            "oxlint src/",
        ];
        for command in supported_commands {
            let label = discover_label(command);
            for (client, routes) in [
                (
                    "claude",
                    justless_hooks::agents::would_route as fn(&str, &Exclusions) -> bool,
                ),
                (
                    "agy/gemini/opencode",
                    justless_hooks::agents::agy_would_route,
                ),
                ("cursor", cursor_would_route),
            ] {
                assert_eq!(
                    Route::unrouted(command, &label, &none, true, routes),
                    Route::SupportedNotRouted,
                    "{client}: expected SupportedNotRouted for `{command}` (label `{label}`)"
                );
            }
        }

        // 3. Machine-format, streaming, or watch-mode forms of supported tools classify
        //    as PassedThrough (not falsely NotSupported).
        for passthrough in [
            "docker stats",
            "tflint --format=json",
            "bandit -f json -r src",
            "semgrep scan --json src",
            "cargo deny check --format json",
            "mocha -R json test/",
            "git worktree list --porcelain",
            "poetry show --tree --help",
            "composer show --tree --format=json",
            "swift package show-dependencies --format json",
            "dotnet list package --format json",
        ] {
            let label = discover_label(passthrough);
            assert_eq!(
                Route::unrouted(
                    passthrough,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::PassedThrough,
                "expected PassedThrough for `{passthrough}` (label `{label}`)"
            );
        }

        // 3b. Wave 27 security/lint tools are now routed on display forms and pass through on JSON/SARIF.
        for supported_sec in [
            "trivy fs .",
            "checkov -d infra",
            "detekt --input src",
            "gitleaks detect --source .",
        ] {
            let label = discover_label(supported_sec);
            assert_eq!(
                Route::unrouted(
                    supported_sec,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::SupportedNotRouted,
                "claude: expected SupportedNotRouted for `{supported_sec}` (label `{label}`)"
            );
        }
        for passthrough_sec in [
            "trivy fs -f json .",
            "checkov -o json -d infra",
            "gitleaks detect -f sarif",
        ] {
            let label = discover_label(passthrough_sec);
            assert_eq!(
                Route::unrouted(
                    passthrough_sec,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::PassedThrough,
                "claude: expected PassedThrough for `{passthrough_sec}` (label `{label}`)"
            );
        }

        // 4. Genuinely unsupported tools and non-routed subcommands stay NotSupported.
        for unsupported in [
            "syft dir:.",
            "grype dir:.",
            "poetry show requests",
            "composer show vendor/pkg",
            "git worktree add ../wt",
            "git submodule update --init",
            "semgrep login",
            "cargo deny fetch",
        ] {
            let label = discover_label(unsupported);
            for (client, routes) in [
                (
                    "claude",
                    justless_hooks::agents::would_route as fn(&str, &Exclusions) -> bool,
                ),
                ("codex", justless_hooks::agents::codex_would_route),
                ("agy", justless_hooks::agents::agy_would_route),
                ("cursor", cursor_would_route),
            ] {
                assert_eq!(
                    Route::unrouted(unsupported, &label, &none, true, routes),
                    Route::NotSupported,
                    "{client}: expected NotSupported for `{unsupported}` (label `{label}`)"
                );
            }
        }
    }

    #[test]
    fn discover_plan_suggests_safe_next_steps_and_never_leaks_args_or_modern_secrets() {
        use std::time::{Duration, SystemTime};

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("plan_repo");
        std::fs::create_dir_all(&root).unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let root_str = ws.root.to_string_lossy().into_owned();
        let none = Exclusions::default();
        let since = SystemTime::now() - Duration::from_secs(3600);
        let since_ms = justless_state::history::now_ms().saturating_sub(3_600_000);

        // Modern secret formats recognized by `justless_core::redact::finds_secret`.
        let do_token = concat!(
            "dop_v1_",
            "a1b2c3d4e5f6789012345678901234567890abcdef0123456789abcdef012345"
        );
        let shopify_token = concat!("shpat_", "0123456789abcdef0123456789abcdef");
        let notion_token = concat!("ntn_", "1234567890123456789012345678901234567890123456");
        let age_key = concat!(
            "AGE-SECRET-KEY-",
            "1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ"
        );
        for tok in [do_token, shopify_token, notion_token, age_key] {
            assert_eq!(
                sanitize_discover_label(tok.to_owned()),
                "other",
                "modern secret token must collapse to other: {tok}"
            );
            assert_eq!(discover_label(tok), "other");
        }

        // Feed Cursor session with supported unrouted, safe unsupported, and unsafe/secret commands.
        let cursor_home = temp.path().join("cursor");
        let slug = normalize_slug_collapsed(&root_str);
        let cursor_dir = cursor_home
            .join("projects")
            .join(&slug)
            .join("agent-transcripts");
        std::fs::create_dir_all(&cursor_dir).unwrap();

        let big_out = "SECRET_OUTPUT_LINE_DO_NOT_LEAK\n".repeat(300);
        let lines = [
            // Supported Wave 10–25 command (Cursor Tier 2 -> SupportedNotRouted).
            serde_json::json!({"role":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:00Z","message":{"content":[
                {"type":"tool_use","id":"c1","name":"Shell","input":{"command":format!("bazel test //private/billing:unit --test_env=TOK={do_token}")}}
            ]}}).to_string(),
            serde_json::json!({"role":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:01Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c1","content":&big_out}
            ]}}).to_string(),
            // Safe unsupported tool (`syft`).
            serde_json::json!({"role":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:02Z","message":{"content":[
                {"type":"tool_use","id":"c2","name":"Shell","input":{"command":"syft /private/client/app --token-secret"}}
            ]}}).to_string(),
            serde_json::json!({"role":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:03Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c2","content":&big_out}
            ]}}).to_string(),
            // Unsafe network/secret command (`ssh`) -> must NEVER get `filters eject` or `route_commands`.
            serde_json::json!({"role":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:04Z","message":{"content":[
                {"type":"tool_use","id":"c3","name":"Shell","input":{"command":format!("ssh prod-host cat /etc/secret {shopify_token}")}}
            ]}}).to_string(),
            serde_json::json!({"role":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:05Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c3","content":&big_out}
            ]}}).to_string(),
            // Secret pasted directly as a command word -> collapses to `"other"`, never suggested.
            serde_json::json!({"role":"assistant","cwd":&root_str,"timestamp":"2099-01-01T00:00:06Z","message":{"content":[
                {"type":"tool_use","id":"c4","name":"Shell","input":{"command":notion_token}}
            ]}}).to_string(),
            serde_json::json!({"role":"user","cwd":&root_str,"timestamp":"2099-01-01T00:00:07Z","message":{"content":[
                {"type":"tool_result","tool_use_id":"c4","content":&big_out}
            ]}}).to_string(),
        ];
        std::fs::write(cursor_dir.join("s1.jsonl"), lines.join("\n")).unwrap();

        let cursor = scan_cursor_in(&cursor_home, &ws, &none, since, since_ms);
        assert!(
            cursor
                .groups
                .get(&Route::SupportedNotRouted)
                .is_some_and(|g| g.labels.contains_key("bazel test")),
            "Cursor must classify `bazel test` as SupportedNotRouted: {:?}",
            cursor.groups.keys().collect::<Vec<_>>()
        );

        let report = DiscoverReport {
            claude_dir: Some(temp.path().join("claude_empty")),
            claude_sessions: BTreeSet::new(),
            claude_parts: BTreeMap::new(),
            claude_groups: BTreeMap::new(),
            claude_unrouted: BTreeMap::new(),
            claude_unreadable_permissions: false,
            codex: crate::rollouts::Coverage::default(),
            agy: crate::agy_sessions::Coverage::default(),
            agents: vec![cursor],
        };

        let text = report.to_text(&ws, 30, true);
        let json = report.to_json(30, true);
        let json_str = serde_json::to_string_pretty(&json).unwrap();

        // Actionable plan suggestions appear for safe unsupported tool (`syft`), with token estimates labeled.
        assert!(text.contains("bazel test ×1"), "{text}");
        assert!(text.contains("tokens est."), "{text}");
        assert!(
            text.contains("filters eject -- syft") && text.contains("route_commands"),
            "expected actionable next step for `syft`:\n{text}"
        );
        // Unsafe tools (`ssh`, `other`) NEVER receive filter/routing suggestions.
        assert!(!text.contains("filters eject -- ssh"), "{text}");
        assert!(!text.contains("filters eject -- other"), "{text}");
        assert!(!text.contains("add \"ssh\" to route_commands"), "{text}");
        assert!(!text.contains("add \"other\" to route_commands"), "{text}");

        let unsupported_opps = json["unsupported_opportunities"].as_array().unwrap();
        let syft_opp = unsupported_opps
            .iter()
            .find(|v| v["label"] == "syft")
            .expect("syft unsupported opportunity");
        assert_eq!(
            syft_opp["suggested_filter_eject"],
            "justless filters eject -- syft"
        );
        assert_eq!(syft_opp["suggested_route_command"], "syft");
        assert!(syft_opp["estimated_tokens"].as_u64().unwrap() > 0);
        let ssh_opp = unsupported_opps
            .iter()
            .find(|v| v["label"] == "ssh")
            .expect("ssh unsupported opportunity");
        assert!(ssh_opp.get("suggested_filter_eject").is_none(), "{ssh_opp}");
        assert!(
            ssh_opp.get("suggested_route_command").is_none(),
            "{ssh_opp}"
        );

        // Strict zero-argument / zero-secret / zero-output leak verification across text & JSON.
        for forbidden in [
            do_token,
            shopify_token,
            notion_token,
            age_key,
            "private/billing",
            "private/client/app",
            "prod-host",
            "/etc/secret",
            "SECRET_OUTPUT_LINE_DO_NOT_LEAK",
            "--token-secret",
        ] {
            assert!(
                !text.contains(forbidden),
                "leaked `{forbidden}` in text:\n{text}"
            );
            assert!(
                !json_str.contains(forbidden),
                "leaked `{forbidden}` in JSON:\n{json_str}"
            );
        }
    }

    #[test]
    fn wave_27_to_31_allowlisted_labels_routing_and_passthrough_stay_strict_and_private() {
        let none = Exclusions::default();

        // 1. Strictly allowlisted Wave 27-31 labels never leak paths, secrets, namespaces, or projects.
        for (command, expected_label) in [
            ("pip-audit -r /private/requirements.txt", "pip-audit"),
            ("uvx pip-audit --desc --aliases", "pip-audit"),
            (
                "bundle-audit check --gemfile-lock /private/Gemfile.lock",
                "bundle-audit",
            ),
            ("bundler-audit check", "bundle-audit"),
            ("bundle exec bundle-audit check", "bundle-audit"),
            ("bundle audit check --ignore CVE-2023-0001", "bundle audit"),
            (
                "trivy --cache-dir /tmp/secret-cache fs /private/repo",
                "trivy fs",
            ),
            ("trivy -q config infra/secret-prod", "trivy config"),
            (
                "trivy repo https://github.com/private-org/secret-repo",
                "trivy repo",
            ),
            ("checkov -d /private/infra -o cli", "checkov"),
            ("detekt --input /private/kotlin/src", "detekt"),
            (
                "gitleaks detect --source /private/repo -v",
                "gitleaks detect",
            ),
            ("gitleaks protect --staged", "gitleaks protect"),
            ("gitleaks version", "gitleaks"),
            ("oxlint src/ --deny warnings", "oxlint"),
            ("terraform -chdir=infra/prod validate", "terraform validate"),
            ("tofu -chdir=env/prod validate", "tofu validate"),
            (
                "kubectl -n prod rollout history deployment/billing-api",
                "kubectl rollout history",
            ),
            (
                "oc --context prod -n ns rollout history deploy/billing",
                "oc rollout history",
            ),
            (
                "kubectl -n prod rollout status deploy/billing",
                "kubectl rollout status",
            ),
            (
                "kubectl -n prod rollout restart deploy/billing",
                "kubectl rollout",
            ),
            ("helm -n prod history billing-release", "helm history"),
            (
                "docker --context prod compose -f compose.yml ps -a",
                "docker compose ps",
            ),
            ("podman compose ps", "podman compose ps"),
            (
                "gcloud --project secret-prod sql instances list",
                "gcloud sql",
            ),
            (
                "gcloud --project secret-prod run services list --region us-central1",
                "gcloud run",
            ),
            ("gcloud auth print-access-token", "gcloud"),
            (
                "gcloud secrets versions access latest --secret=db-pass",
                "gcloud",
            ),
            ("az --subscription secret-sub aks list -o table", "az aks"),
            ("az webapp list -g secret-rg -o table", "az webapp"),
            ("az keyvault secret show --vault-name prod --name db", "az"),
        ] {
            let label = discover_label(command);
            assert_eq!(label, expected_label, "command={command}");
            for secret_part in [
                "private", "secret", "billing", "prod", "db-pass", "keyvault", "auth",
            ] {
                assert!(
                    !label.contains(secret_part),
                    "leaked `{secret_part}` in label `{label}` for `{command}`"
                );
            }
        }

        // 2. Display-oriented Wave 27-31 commands route; machine formats pass through;
        //    secret/mutating cloud & rollout commands stay NotSupported!
        for supported in [
            "pip-audit -r requirements.txt",
            "trivy fs .",
            "trivy config infra/",
            "trivy repo https://github.com/org/repo",
            "checkov -d infra",
            "detekt --input src",
            "gitleaks detect --source .",
            "gitleaks protect --staged",
            "oxlint src/",
            "terraform validate",
            "tofu validate",
            "kubectl rollout history deploy/api",
            "oc rollout history deploy/api",
            "helm history api",
            "docker compose ps",
            "podman compose ps",
            "gcloud run services list",
        ] {
            let label = discover_label(supported);
            assert_eq!(
                Route::unrouted(
                    supported,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::SupportedNotRouted,
                "expected SupportedNotRouted for `{supported}` (label `{label}`)"
            );
        }

        for passthrough in [
            "pip-audit -f json",
            "pip-audit --fix",
            "trivy fs -f json .",
            "checkov -o json -d infra",
            "gitleaks detect -f sarif",
            "oxlint --format json src/",
            "terraform validate -json",
            "tofu validate --json",
            "kubectl rollout history deploy/api -o json",
            "oc rollout history deploy/api --revision=2",
            "gcloud --project p run services list --format json",
        ] {
            let label = discover_label(passthrough);
            assert_eq!(
                Route::unrouted(
                    passthrough,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::PassedThrough,
                "expected PassedThrough for `{passthrough}` (label `{label}`)"
            );
        }

        for blocked in [
            "gcloud auth print-access-token",
            "gcloud secrets versions access latest --secret=db",
            "az keyvault secret show --vault-name prod --name db",
            "kubectl rollout restart deploy/api",
        ] {
            let label = discover_label(blocked);
            assert_eq!(
                Route::unrouted(
                    blocked,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::NotSupported,
                "expected NotSupported for `{blocked}` (label `{label}`)"
            );
            assert!(
                !is_safe_plan_suggestion_label(&label),
                "bare cloud/rollout label `{label}` must never get plan routing suggestions"
            );
        }
    }

    #[test]
    fn wave_34_dev_env_wrappers_views_and_secret_exclusions_stay_strict_and_private() {
        let none = Exclusions::default();
        let secret = ["ghp", "_7kQ9mN2pR5tV8wX1yZ4bC6dF0hJ3lM9nP2qS"].concat();

        // 1. Safe dev-env wrappers roll up cleanly under their inner command family,
        //    and Wave 34 tools refine without ever leaking namespaces, repos, or flags.
        for (command, expected_label) in [
            ("mise exec -- cargo test", "cargo test"),
            ("mise exec -q -- cargo test --all", "cargo test"),
            (
                "mise x -C packages/api -- cargo deny check",
                "cargo deny check",
            ),
            ("mise x --cd=apps/web -- vitest run", "vitest run"),
            ("asdf exec cargo test", "cargo test"),
            ("asdf exec cargo +nightly audit", "cargo audit"),
            ("volta run --node 20 jest", "jest"),
            (
                "volta run --node 20 gh -R acme/secret-repo issue list",
                "gh issue list",
            ),
            ("kubectl events -A", "kubectl events"),
            (
                "kubectl -n prod-secret events --for pod/api-0",
                "kubectl events",
            ),
            (
                "mise exec -- kubectl --context prod events -A",
                "kubectl events",
            ),
            ("oc --context prod events", "oc events"),
            ("kubectl get event -n prod-secret", "kubectl get event"),
            ("cargo audit --deny warnings", "cargo audit"),
            ("mise exec -- cargo audit", "cargo audit"),
            ("cargo deny -L warn check bans", "cargo deny check"),
            ("cargo-deny check", "cargo-deny check"),
            ("cargo-deny -L warn check advisories", "cargo-deny check"),
            ("mise exec -- cargo-deny check", "cargo-deny check"),
            ("gh pr list --state open", "gh pr list"),
            ("gh -R acme/secret-repo pr ls", "gh pr list"),
            ("gh issue list --assignee octocat", "gh issue list"),
            ("gh -R acme/secret-repo run list -L 50", "gh run list"),
            ("mise exec -- gh run ls", "gh run list"),
            ("helm -n prod-secret status billing-release", "helm status"),
            ("mise exec -- helm status billing-release", "helm status"),
            // Unsafe/env-bearing wrapper forms and secret-bearing commands stay private
            // and never expose tool@version specs, env secrets, or inner commands.
            ("mise exec python@3.12 -- cargo test", "mise"),
            ("mise x -E prod -- cargo test", "mise"),
            ("mise x -C ../outside -- cargo test", "mise"),
            ("mise set API_KEY=supersecret", "mise"),
            (&format!("volta run --env TOKEN={secret} jest"), "volta"),
            (&format!("volta run --env=TOKEN={secret} npm test"), "volta"),
            ("gh auth token", "gh"),
            ("gh auth login --with-token", "gh"),
            ("gh -R acme/secret-repo auth status", "gh"),
            ("gh secret set DB_PASS", "gh"),
            ("kubectl -n prod-secret get secret db-creds", "kubectl get"),
            ("kubectl get secrets db-creds", "kubectl get"),
            ("cargo-deny fetch", "cargo-deny"),
        ] {
            let label = discover_label(command);
            assert_eq!(label, expected_label, "command={command}");
            for forbidden in [
                "secret",
                "supersecret",
                "prod",
                "billing",
                "acme",
                "python@3.12",
                "API_KEY",
                "TOKEN",
                "DB_PASS",
                "db-creds",
                "auth",
                &secret,
            ] {
                assert!(
                    !label.contains(forbidden),
                    "leaked `{forbidden}` in label `{label}` for `{command}`"
                );
            }
        }

        // 2. Display-oriented Wave 34 commands (standalone and behind safe wrappers) route.
        for supported in [
            "mise exec -- cargo test",
            "mise x -C packages/api -- cargo deny check",
            "asdf exec cargo audit",
            "volta run --node 20 gh issue list",
            "kubectl events -A",
            "oc events",
            "cargo audit",
            "cargo-deny check",
            "gh pr list",
            "gh issue list",
            "gh run list",
            "helm status billing",
        ] {
            let label = discover_label(supported);
            assert_eq!(
                Route::unrouted(
                    supported,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::SupportedNotRouted,
                "expected SupportedNotRouted for `{supported}` (label `{label}`)"
            );
        }

        // 3. Machine/watch/mutating modes pass through cleanly.
        for passthrough in [
            "kubectl events -o json",
            "kubectl events -w",
            "oc events --output yaml",
            "cargo audit --json",
            "cargo audit fix",
            "cargo-deny check --format json",
            "gh pr list --web",
            "gh run list --json databaseId --jq '.[].databaseId'",
            "helm status billing -o json",
        ] {
            let label = discover_label(passthrough);
            assert_eq!(
                Route::unrouted(
                    passthrough,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::PassedThrough,
                "expected PassedThrough for `{passthrough}` (label `{label}`)"
            );
        }

        // 4. Unsafe wrappers and secret-bearing commands stay NotSupported and are
        //    never offered as `discover --plan` suggestions.
        for blocked in [
            "gh auth token",
            "gh secret set DB_PASS",
            "kubectl get secret db-creds",
            "mise set API_KEY=supersecret",
            "mise exec python@3.12 -- cargo test",
            "volta run --env TOKEN=abc jest",
        ] {
            let label = discover_label(blocked);
            assert_eq!(
                Route::unrouted(
                    blocked,
                    &label,
                    &none,
                    true,
                    justless_hooks::agents::would_route,
                ),
                Route::NotSupported,
                "expected NotSupported for `{blocked}` (label `{label}`)"
            );
            assert!(
                !is_safe_plan_suggestion_label(&label),
                "blocked/private label `{label}` must never get plan routing suggestions"
            );
        }
    }
}
