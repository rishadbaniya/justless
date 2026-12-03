//! `justless wrap claude|codex|gemini`: Claude Code, Codex or Gemini CLI through the
//! local proxy.

// On Windows, `wrap` is refused and only `justless proxy` runs.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};
use clap::ArgMatches;
use serde_json::Value;

use super::ledger::{Totals, short, thousands};
use super::plan::Options;
use super::upstream::Upstream;
use super::{DEFAULT_UPSTREAM, Proxy, base_url_from, settings};
use justless_core::workspace::Workspace;
use justless_state::history::human_bytes;

pub const USAGE: &str = "justless wrap [OPTIONS] <claude|codex|gemini> [CLIENT_ARGS]...";

/// Variables that send Claude Code to a cloud provider instead of the Claude API.
const PROVIDERS: [&str; 5] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
];

/// Variables that send Gemini CLI to Vertex AI or to Google's Code Assist API,
/// neither of which reads `GOOGLE_GEMINI_BASE_URL`.
const GEMINI_PROVIDERS: [&str; 2] = ["GOOGLE_GENAI_USE_VERTEXAI", "GOOGLE_GENAI_USE_GCA"];

/// Codex's API when `OPENAI_BASE_URL` is not set.
const OPENAI_API: &str = "https://api.openai.com/v1";
/// Gemini CLI's API when `GOOGLE_GEMINI_BASE_URL` is not set.
const GEMINI_API: &str = "https://generativelanguage.googleapis.com";

/// Claude Code turns these direct-connection defaults off behind a custom base URL.
/// Setting them keeps a wrapped session's requests like an unwrapped one's, and the
/// hint headers tell the proxy each request's class.
pub const PARITY: [&str; 2] = [
    "CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING",
    "CLAUDE_CODE_GATEWAY_HINT_HEADERS",
];

/// The clients `wrap` launches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Client {
    Claude,
    Codex,
    Gemini,
}

impl Client {
    fn of(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
            _ => None,
        }
    }

    /// The program `wrap` looks for on `PATH`.
    fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Gemini => "Gemini CLI",
        }
    }

    /// The variable that holds the client's API base URL.
    fn base_url_var(self) -> &'static str {
        match self {
            Self::Claude => "ANTHROPIC_BASE_URL",
            Self::Codex => "OPENAI_BASE_URL",
            Self::Gemini => "GOOGLE_GEMINI_BASE_URL",
        }
    }

    /// The API the client uses when its variable is not set.
    fn api(self) -> &'static str {
        match self {
            Self::Claude => DEFAULT_UPSTREAM,
            Self::Codex => OPENAI_API,
            Self::Gemini => GEMINI_API,
        }
    }

    /// Whether the client's base URL keeps the upstream's path. Codex appends
    /// `/responses` to a base that normally ends in `/v1`, so it gets the proxy's
    /// address plus that path, and the proxy relays every request line unchanged
    /// to the upstream's origin: `/v1/responses` stays `/v1/responses`, never
    /// `/v1/v1/responses`. Claude Code and Gemini CLI add the API version
    /// themselves, so their base URL is the proxy's address alone and the proxy
    /// puts the upstream's path in front of every request.
    fn keeps_path(self) -> bool {
        self == Self::Codex
    }

    /// Anthropic's clearing exists only on the Messages API, so for Codex and Gemini
    /// CLI live-zone compaction is what the proxy offers, and it is on by default.
    fn compacts_by_default(self) -> bool {
        self != Self::Claude
    }

    /// Why a session's requests may not have reached the proxy.
    fn bypass_hint(self) -> &'static str {
        match self {
            Self::Claude => "A settings file or managed policy may route Claude Code elsewhere.",
            Self::Codex => {
                "A model provider set in config.toml or on the command line may route Codex elsewhere."
            }
            Self::Gemini => {
                "Gemini CLI uses the proxy only with a Gemini API key; a Google sign-in, Vertex AI or Cloud Shell routes it elsewhere."
            }
        }
    }
}

/// Clients send their requests through `HTTPS_PROXY` or `HTTP_PROXY` when one is
/// set, including requests for 127.0.0.1, unless `NO_PROXY` exempts them. Returns
/// the list with loopback added, or `None` when no proxy is set or loopback is
/// already exempt.
fn no_proxy_exempts_loopback(raw: &str) -> bool {
    let mut has_v4 = false;
    let mut has_localhost = false;
    for host in raw.split(',').map(str::trim) {
        if host == "*" {
            return true;
        }
        if host == "127.0.0.1" {
            has_v4 = true;
        } else if host.eq_ignore_ascii_case("localhost") {
            has_localhost = true;
        }
    }
    has_v4 && has_localhost
}

fn no_proxy_for(proxied: bool, upper: Option<&str>, lower: Option<&str>) -> Option<String> {
    if !proxied {
        return None;
    }
    let upper = upper.filter(|value| !value.trim().is_empty());
    let lower = lower.filter(|value| !value.trim().is_empty());
    let already_exempt = match (upper, lower) {
        (Some(u), Some(l)) => no_proxy_exempts_loopback(u) && no_proxy_exempts_loopback(l),
        (Some(v), None) | (None, Some(v)) => no_proxy_exempts_loopback(v),
        (None, None) => false,
    };
    if already_exempt {
        return None;
    }
    let mut hosts: Vec<String> = Vec::new();
    for raw in [upper, lower].into_iter().flatten() {
        for host in raw.split(',') {
            let host = host.trim();
            if !host.is_empty() && !hosts.iter().any(|h| h == host) {
                hosts.push(host.to_owned());
            }
        }
    }
    if !hosts.iter().any(|h| h == "*") {
        for host in ["127.0.0.1", "localhost"] {
            if !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
                hosts.push(host.to_owned());
            }
        }
    }
    Some(hosts.join(","))
}

fn no_proxy() -> Option<String> {
    let set = |name: &str| env::var_os(name).is_some_and(|value| !value.is_empty());
    let proxied = [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|name| set(name));
    let upper = env::var("NO_PROXY").ok();
    let lower = env::var("no_proxy").ok();
    no_proxy_for(proxied, upper.as_deref(), lower.as_deref())
}

fn truthy(name: &str) -> bool {
    env::var(name).is_ok_and(|value| {
        let value = value.trim().to_ascii_lowercase();
        !value.is_empty() && !matches!(value.as_str(), "0" | "false" | "no" | "off")
    })
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| executable(path))
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(path: &Path) -> bool {
    path.is_file()
}

/// Settings files that can route Claude Code around the proxy.
fn settings_warnings(cwd: &Path) -> Vec<String> {
    let user = match env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            Some((
                dir.join("settings.json"),
                format!("{}/settings.json", dir.display()),
            ))
        }
        None => env::var_os("HOME").map(|home| {
            (
                PathBuf::from(home).join(".claude/settings.json"),
                "~/.claude/settings.json".to_owned(),
            )
        }),
    };
    let project = [".claude/settings.json", ".claude/settings.local.json"]
        .map(|name| (cwd.join(name), name.to_owned()));
    user.into_iter()
        .chain(project)
        .filter_map(|(path, label)| {
            let value: Value = serde_json::from_str(&read_settings(&path)?).ok()?;
            let names: Vec<&str> = value["env"]
                .as_object()?
                .keys()
                .map(String::as_str)
                .filter(|key| *key == "ANTHROPIC_BASE_URL" || key.starts_with("CLAUDE_CODE_USE_"))
                .collect();
            (!names.is_empty()).then(|| {
                format!(
                    "{label} sets {}; Claude Code may bypass the proxy.",
                    names.join(" and ")
                )
            })
        })
        .collect()
}

/// A client's settings file when it is a regular file of at most 1 MiB, so a pipe
/// or a device in its place never blocks `wrap`.
fn read_settings(path: &Path) -> Option<String> {
    const LIMIT: u64 = 1024 * 1024;
    let file = justless_core::text::open_regular(path).ok()?;
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// A user's folder under `$NAME` when it is set and not empty, else `~/FOLDER`,
/// with the label a warning shows for `FILE` in it.
fn user_file(name: &str, nested: &str, folder: &str, file: &str) -> Option<(PathBuf, String)> {
    match env::var_os(name).filter(|dir| !dir.is_empty()) {
        Some(dir) => {
            let path = PathBuf::from(dir).join(nested).join(file);
            let label = path.display().to_string();
            Some((path, label))
        }
        None => env::var_os("HOME").map(|home| {
            (
                PathBuf::from(home).join(folder).join(file),
                format!("~/{folder}/{file}"),
            )
        }),
    }
}

/// A key name from a settings file, safe to print on a terminal.
fn printable(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The keys of a Codex `config.toml` that choose a model provider other than
/// OpenAI's, or give a provider its own base URL. Either can send requests past
/// `OPENAI_BASE_URL`. Only names are returned, never values, and a file that does
/// not parse names nothing.
fn codex_config_keys(text: &str) -> Vec<String> {
    let Ok(document) = text.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    let not_openai = |item: Option<&toml_edit::Item>| {
        item.and_then(toml_edit::Item::as_str)
            .is_some_and(|provider| provider != "openai")
    };
    let tables = |name: &str| {
        document
            .get(name)
            .and_then(toml_edit::Item::as_table_like)
            .map(|table| table.iter().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let mut keys = Vec::new();
    if not_openai(document.get("model_provider")) {
        keys.push("model_provider".to_owned());
    }
    for (profile, item) in tables("profiles") {
        if not_openai(item.get("model_provider")) {
            keys.push(format!("profiles.{}.model_provider", printable(profile)));
        }
    }
    for (provider, item) in tables("model_providers") {
        if item.get("base_url").is_some() {
            keys.push(format!("model_providers.{}.base_url", printable(provider)));
        }
    }
    keys
}

/// Config files that can route Codex around `OPENAI_BASE_URL`: `config.toml` in
/// `CODEX_HOME` or `~/.codex`, and the project's `.codex/config.toml`.
fn codex_warnings(cwd: &Path) -> Vec<String> {
    let user = user_file("CODEX_HOME", "", ".codex", "config.toml");
    let project = (
        cwd.join(".codex/config.toml"),
        ".codex/config.toml".to_owned(),
    );
    user.into_iter()
        .chain([project])
        .filter_map(|(path, label)| {
            let keys = codex_config_keys(&read_settings(&path)?);
            (!keys.is_empty()).then(|| {
                format!(
                    "{label} sets {}; Codex may bypass the proxy.",
                    keys.join(" and ")
                )
            })
        })
        .collect()
}

/// The Gemini CLI setting that selects a sign-in other than a Gemini API key, such
/// as a Google login, Vertex AI or Cloud Shell. Those send requests to Code Assist
/// or Vertex AI, never to `GOOGLE_GEMINI_BASE_URL`.
fn gemini_auth_key(settings: &Value) -> Option<&'static str> {
    [
        (
            "security.auth.selectedType",
            &settings["security"]["auth"]["selectedType"],
        ),
        ("selectedAuthType", &settings["selectedAuthType"]),
    ]
    .into_iter()
    .find(|(_, value)| value.as_str().is_some_and(|kind| kind != "gemini-api-key"))
    .map(|(key, _)| key)
}

/// Settings files that can route Gemini CLI around the proxy: `settings.json` in
/// `$GEMINI_CLI_HOME/.gemini` or `~/.gemini`, and the project's
/// `.gemini/settings.json`.
fn gemini_warnings(cwd: &Path) -> Vec<String> {
    let user = user_file("GEMINI_CLI_HOME", ".gemini", ".gemini", "settings.json");
    let project = (
        cwd.join(".gemini/settings.json"),
        ".gemini/settings.json".to_owned(),
    );
    user.into_iter()
        .chain([project])
        .filter_map(|(path, label)| {
            let settings: Value = serde_json::from_str(&read_settings(&path)?).ok()?;
            let key = gemini_auth_key(&settings)?;
            Some(format!(
                "{label} sets {key} to a sign-in other than a Gemini API key; Gemini CLI may bypass the proxy."
            ))
        })
        .collect()
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", thousands(n), if n == 1 { one } else { many })
}

/// The line printed before the session: where requests go and what the proxy does
/// to them. `route` is `ADDRESS → UPSTREAM`, and `archive` the state folder when
/// archiving is on.
fn banner(
    client: Client,
    route: &str,
    options: &Options,
    archive: Option<&Path>,
    betas_off: bool,
    justless: &str,
) -> String {
    let doing = if client == Client::Claude {
        let clearing = if betas_off {
            "archive only, because CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS is set".to_owned()
        } else if !options.clear {
            "archive only (--no-clear)".to_owned()
        } else {
            format!(
                "old tool results cleared from {} tokens",
                short(options.floor)
            )
        };
        let live = if options.compact_live && archive.is_some() {
            " · live-zone compaction on"
        } else {
            ""
        };
        let archive = match archive {
            Some(dir) => format!("archive {}", dir.display()),
            None => "archive off".to_owned(),
        };
        format!("{clearing}{live} · {archive}")
    } else {
        match archive {
            Some(dir) if options.compact_live => {
                format!("live-zone compaction on · archive {}", dir.display())
            }
            None if options.compact_live => {
                "live-zone compaction off, because --no-archive is set".to_owned()
            }
            _ => "live-zone compaction off".to_owned(),
        }
    };
    format!(
        "justless: {} → {route} · {doing} · {justless} stats shows what changed",
        client.label()
    )
}

/// The line printed after the session. `archive` is where results were archived:
/// for Codex and Gemini CLI, only when live-zone compaction ran.
fn summary(client: Client, totals: &Totals, archive: Option<&Path>) -> String {
    if totals.seen == 0 {
        return format!(
            "justless: the proxy received no requests. {}",
            client.bypass_hint()
        );
    }
    if client == Client::Claude {
        return clearing_summary(totals, archive);
    }
    if totals.requests == 0 {
        return format!(
            "justless: the proxy relayed {}, none of them to the model. {}",
            plural(totals.seen, "request", "requests"),
            client.bypass_hint()
        );
    }
    let requests = plural(totals.requests, "request", "requests");
    let Some(archive) = archive else {
        return format!("justless: {requests} relayed unchanged");
    };
    let compacted = format!(
        "{} in the live zone ({} saved)",
        plural(
            totals.live_compacted,
            "newest tool result compacted",
            "newest tool results compacted"
        ),
        human_bytes(totals.live_saved_bytes)
    );
    let archived = format!(
        "{} in {}",
        plural(totals.archived, "original archived", "originals archived"),
        archive.display()
    );
    format!("justless: {requests} · {compacted} · {archived}")
}

/// Claude Code's closing line, with the API's clearing.
fn clearing_summary(totals: &Totals, archive: Option<&Path>) -> String {
    let mut parts = vec![
        plural(totals.requests, "request", "requests"),
        format!(
            "{} ({} on an expired cache)",
            plural(totals.moves, "clear", "clears"),
            thousands(totals.cold_moves)
        ),
        plural(
            totals.cleared_results,
            "old tool result marked for clearing",
            "old tool results marked for clearing",
        ),
        format!(
            "{} input tokens not sent to the model",
            short(totals.tokens_not_sent)
        ),
    ];
    if totals.mismatches > 0 {
        parts.push(format!(
            "the API cleared a different number of calls on {}",
            plural(totals.mismatches, "request", "requests")
        ));
    }
    if let Some(archive) = archive {
        parts.push(format!(
            "{} in {}",
            plural(
                totals.archived,
                "tool result archived",
                "tool results archived"
            ),
            archive.display()
        ));
    }
    if totals.client_managed > 0 {
        parts.push(format!(
            "Claude Code cleared tool results itself in {}",
            plural(totals.client_managed, "conversation", "conversations")
        ));
    }
    if totals.live_compacted > 0 {
        parts.push(format!(
            "{} in the live zone ({} saved)",
            plural(
                totals.live_compacted,
                "newest tool result compacted",
                "newest tool results compacted"
            ),
            human_bytes(totals.live_saved_bytes)
        ));
    }
    format!("justless: {}", parts.join(" · "))
}

/// A base URL as its origin and its path: `https://api.openai.com/v1` is
/// `https://api.openai.com` and `/v1`. `base` has passed `Upstream::new`, so it has
/// a scheme, no query and no trailing slash.
fn split_base(base: &str) -> (&str, &str) {
    let authority = base.find("://").map_or(0, |at| at + 3);
    match base[authority..].find('/') {
        Some(slash) => base.split_at(authority + slash),
        None => (base, ""),
    }
}

#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

/// The clients handle Ctrl-C themselves, and the terminal sends it to the whole
/// process group. The wrapper ignores it so the proxy outlives the session. It is
/// set after the spawn, because an ignored signal is inherited across exec.
#[cfg(unix)]
fn ignore_terminal_signals() {
    // SAFETY: setting a signal disposition to SIG_IGN has no other effect.
    unsafe {
        for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP] {
            libc::signal(signal, libc::SIG_IGN);
        }
    }
}

/// The client and every argument after its name, exactly as given.
fn client_args(args: &ArgMatches) -> Result<(Client, Vec<OsString>)> {
    let Some((name, sub)) = args.subcommand() else {
        bail!("usage: {USAGE}");
    };
    let Some(client) = Client::of(name) else {
        bail!("wrap launches Claude Code, Codex or Gemini CLI: {USAGE} (not {name})");
    };
    let rest = sub
        .values_of_os("")
        .map(|values| values.map(OsString::from).collect())
        .unwrap_or_default();
    Ok((client, rest))
}

#[cfg(not(unix))]
pub fn run(_ws: &Workspace, _args: &ArgMatches) -> Result<i32> {
    bail!(
        "wrap is not supported on Windows. Run `justless proxy --upstream URL` and point Claude Code's ANTHROPIC_BASE_URL, Codex's OPENAI_BASE_URL or Gemini CLI's GOOGLE_GEMINI_BASE_URL at the address it prints."
    )
}

#[cfg(unix)]
pub fn run(ws: &Workspace, args: &ArgMatches) -> Result<i32> {
    // The proxy's options are checked first, as they were when `wrap` launched
    // only Claude Code.
    let named = args.subcommand_name().and_then(Client::of);
    let settings = settings(args, named.is_some_and(Client::compacts_by_default))?;
    let (client, client_args) = client_args(args)?;
    if env::var_os("JUSTLESS_PROXY").is_some() {
        bail!("this session already runs through a Justless proxy (JUSTLESS_PROXY is set)");
    }
    match client {
        Client::Claude => {
            if let Some(name) = PROVIDERS.iter().find(|name| truthy(name)) {
                bail!("wrap needs the Claude API, but {name} is set. Run claude directly.");
            }
        }
        Client::Gemini => {
            if let Some(name) = GEMINI_PROVIDERS.iter().find(|name| truthy(name)) {
                bail!("wrap gemini needs the Gemini API, but {name} is set. Run gemini directly.");
            }
        }
        Client::Codex => {}
    }
    let Some(program) = find_on_path(client.program()) else {
        bail!(
            "{} is not on PATH. Install {}, or point another client at `justless proxy`.",
            client.program(),
            client.label()
        );
    };
    let mut options = settings.options;
    let betas_off = client == Client::Claude && truthy("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS");
    // Anthropic's clearing edit exists only on the Messages API.
    if betas_off || client != Client::Claude {
        options.clear = false;
    }
    let warnings = match client {
        Client::Claude => settings_warnings(&ws.cwd),
        Client::Codex => codex_warnings(&ws.cwd),
        Client::Gemini => gemini_warnings(&ws.cwd),
    };
    for warning in warnings {
        eprintln!("justless: {warning}");
    }
    let upstream = match args.value_of("upstream") {
        Some(url) => url.to_owned(),
        None => base_url_from(client.base_url_var(), client.api()),
    };
    let (upstream, path) = if client.keeps_path() {
        let base = Upstream::new(&upstream)?.base;
        let (origin, path) = split_base(&base);
        (origin.to_owned(), path.to_owned())
    } else {
        (upstream, String::new())
    };
    let live = options.compact_live && settings.archive;
    let proxy = Proxy::start(ws, 0, &upstream, options.clone(), settings.archive, false)?;
    let addr = proxy.addr();
    let archive = settings.archive.then_some(ws.state.as_path());
    let route = format!("{addr}{path} → {}{path}", proxy.upstream());
    eprintln!(
        "{}",
        banner(client, &route, &options, archive, betas_off, &ws.justless())
    );
    let mut command = Command::new(&program);
    command
        .args(&client_args)
        .env(client.base_url_var(), format!("http://{addr}{path}"))
        .env("JUSTLESS_PROXY", "1");
    if client == Client::Claude {
        for name in PARITY {
            if env::var_os(name).is_none() {
                command.env(name, "1");
            }
        }
    }
    if let Some(hosts) = no_proxy() {
        command.env("NO_PROXY", &hosts).env("no_proxy", &hosts);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            proxy.stop();
            bail!("start {}: {error}", program.display());
        }
    };
    ignore_terminal_signals();
    let status = child.wait();
    let totals = proxy.stop();
    // Codex and Gemini CLI archive only the originals live-zone compaction replaced.
    let archived = match client {
        Client::Claude => archive,
        Client::Codex | Client::Gemini => archive.filter(|_| live),
    };
    eprintln!("{}", summary(client, &totals, archived));
    Ok(exit_code(status?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_a_session() {
        let mut totals = Totals {
            seen: 230,
            requests: 214,
            moves: 4,
            cold_moves: 3,
            cleared_results: 412,
            tokens_not_sent: 2_910_000,
            mismatches: 0,
            archived: 512,
            client_managed: 2,
            live_compacted: 0,
            live_saved_bytes: 0,
        };
        let claude =
            |totals: &Totals, archive: Option<&Path>| summary(Client::Claude, totals, archive);
        assert_eq!(
            claude(&totals, Some(Path::new("/repo/.justless"))),
            "justless: 214 requests · 4 clears (3 on an expired cache) · 412 old tool results marked for clearing · 2.91M input tokens not sent to the model · 512 tool results archived in /repo/.justless · Claude Code cleared tool results itself in 2 conversations"
        );
        totals.mismatches = 3;
        assert!(claude(&totals, None).contains(
            "not sent to the model · the API cleared a different number of calls on 3 requests"
        ));
        assert_eq!(
            claude(&Totals::default(), None),
            "justless: the proxy received no requests. A settings file or managed policy may route Claude Code elsewhere."
        );
        // Probes alone show that Claude Code reached the proxy.
        let probes = Totals {
            seen: 2,
            ..Totals::default()
        };
        assert!(claude(&probes, None).starts_with("justless: 0 requests"));
        totals.live_compacted = 3;
        totals.live_saved_bytes = 48_000;
        assert!(
            claude(&totals, None).contains("3 newest tool results compacted in the live zone"),
            "{}",
            claude(&totals, None)
        );
    }

    #[test]
    fn summarizes_codex_and_gemini_sessions_without_claude_terms() {
        let archive = Path::new("/repo/.justless");
        let totals = Totals {
            seen: 15,
            requests: 14,
            archived: 3,
            live_compacted: 3,
            live_saved_bytes: 97_500,
            ..Totals::default()
        };
        let codex = summary(Client::Codex, &totals, Some(archive));
        assert_eq!(
            codex,
            "justless: 14 requests · 3 newest tool results compacted in the live zone (95.2 KB saved) · 3 originals archived in /repo/.justless"
        );
        let one = Totals {
            seen: 1,
            requests: 1,
            archived: 1,
            live_compacted: 1,
            live_saved_bytes: 900,
            ..Totals::default()
        };
        assert_eq!(
            summary(Client::Gemini, &one, Some(archive)),
            "justless: 1 request · 1 newest tool result compacted in the live zone (900 B saved) · 1 original archived in /repo/.justless"
        );
        // Without compaction nothing is archived, and the requests pass as sent.
        assert_eq!(
            summary(Client::Gemini, &totals, None),
            "justless: 14 requests relayed unchanged"
        );
        // Requests that never reached a model endpoint are not "0 requests".
        let other = Totals {
            seen: 3,
            ..Totals::default()
        };
        assert_eq!(
            summary(Client::Codex, &other, Some(archive)),
            "justless: the proxy relayed 3 requests, none of them to the model. A model provider set in config.toml or on the command line may route Codex elsewhere."
        );
        assert_eq!(
            summary(Client::Gemini, &Totals::default(), None),
            "justless: the proxy received no requests. Gemini CLI uses the proxy only with a Gemini API key; a Google sign-in, Vertex AI or Cloud Shell routes it elsewhere."
        );
        for client in [Client::Codex, Client::Gemini] {
            for line in [
                summary(client, &totals, Some(archive)),
                summary(client, &totals, None),
                summary(client, &other, None),
                summary(client, &Totals::default(), None),
            ] {
                for word in ["Claude", "clear", "0 requests", "tokens not sent"] {
                    assert!(!line.contains(word), "{word:?} in {line}");
                }
            }
        }
    }

    #[test]
    fn banners_name_the_client_and_what_the_proxy_does() {
        let state = Path::new("/repo/.justless");
        let route = "127.0.0.1:4100 → https://api.anthropic.com";
        let options = Options::default();
        assert_eq!(
            banner(
                Client::Claude,
                route,
                &options,
                Some(state),
                false,
                "justless"
            ),
            "justless: Claude Code → 127.0.0.1:4100 → https://api.anthropic.com · old tool results cleared from 100K tokens · archive /repo/.justless · justless stats shows what changed"
        );
        let live = Options {
            compact_live: true,
            clear: false,
            ..Options::default()
        };
        assert_eq!(
            banner(Client::Claude, route, &live, None, true, "justless"),
            "justless: Claude Code → 127.0.0.1:4100 → https://api.anthropic.com · archive only, because CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS is set · archive off · justless stats shows what changed"
        );
        let codex = "127.0.0.1:4100/v1 → https://api.openai.com/v1";
        assert_eq!(
            banner(Client::Codex, codex, &live, Some(state), false, "justless"),
            "justless: Codex → 127.0.0.1:4100/v1 → https://api.openai.com/v1 · live-zone compaction on · archive /repo/.justless · justless stats shows what changed"
        );
        let gemini = "127.0.0.1:4100 → https://generativelanguage.googleapis.com";
        let off = Options {
            compact_live: false,
            clear: false,
            ..Options::default()
        };
        assert_eq!(
            banner(Client::Gemini, gemini, &off, Some(state), false, "justless"),
            "justless: Gemini CLI → 127.0.0.1:4100 → https://generativelanguage.googleapis.com · live-zone compaction off · justless stats shows what changed"
        );
        assert!(
            banner(Client::Gemini, gemini, &live, None, false, "justless")
                .contains("· live-zone compaction off, because --no-archive is set ·")
        );
    }

    #[test]
    fn codex_keeps_the_upstream_path_so_no_segment_is_doubled_or_dropped() {
        // What the client appends to its base URL, as `wrap` sets it, reaches the
        // upstream exactly as it would have reached the original base URL.
        let bases = [
            ("https://api.openai.com/v1", "https://api.openai.com", "/v1"),
            (
                "https://api.openai.com/v1/",
                "https://api.openai.com",
                "/v1",
            ),
            ("https://api.openai.com", "https://api.openai.com", ""),
            (
                "https://gateway.example/openai/v1",
                "https://gateway.example",
                "/openai/v1",
            ),
            ("http://[::1]:8080/gateway", "http://[::1]:8080", "/gateway"),
        ];
        for (base, origin, path) in bases {
            let checked = Upstream::new(base).unwrap().base;
            assert_eq!(split_base(&checked), (origin, path), "{base}");
            let upstream = Upstream::new(origin).unwrap();
            for suffix in [
                "/responses",
                "/chat/completions",
                "/models?client_version=1",
            ] {
                // The client sends `{base}{suffix}` to `http://ADDRESS{path}`.
                let target = format!("{path}{suffix}");
                let original = format!("{}{suffix}", base.trim_end_matches('/'));
                assert_eq!(upstream.url(&target), original, "{base} {suffix}");
                assert!(!upstream.url(&target).contains("/v1/v1"));
            }
        }
        assert!(Client::Codex.keeps_path());
        assert!(!Client::Claude.keeps_path() && !Client::Gemini.keeps_path());
        assert_eq!(Client::Codex.api(), "https://api.openai.com/v1");
        assert_eq!(
            Client::Gemini.api(),
            "https://generativelanguage.googleapis.com"
        );
        assert_eq!(Client::Claude.api(), "https://api.anthropic.com");
    }

    #[test]
    fn reads_clients_by_name() {
        assert_eq!(Client::of("claude"), Some(Client::Claude));
        assert_eq!(Client::of("codex"), Some(Client::Codex));
        assert_eq!(Client::of("gemini"), Some(Client::Gemini));
        assert_eq!(Client::of("aider"), None);
        assert_eq!(
            [Client::Claude, Client::Codex, Client::Gemini].map(Client::base_url_var),
            [
                "ANTHROPIC_BASE_URL",
                "OPENAI_BASE_URL",
                "GOOGLE_GEMINI_BASE_URL"
            ]
        );
        assert!(Client::Codex.compacts_by_default() && Client::Gemini.compacts_by_default());
        assert!(!Client::Claude.compacts_by_default());
    }

    #[test]
    fn codex_config_names_providers_and_base_urls_but_never_values() {
        let config = r#"
model = "gpt-5.4"
model_provider = "azure"
profile = "work"

[profiles.work]
model_provider = "ollama"

[profiles.plain]
model_provider = "openai"

[model_providers.azure]
name = "Azure"
base_url = "https://example-resource.openai.azure.com/openai"
"#;
        assert_eq!(
            codex_config_keys(config),
            [
                "model_provider",
                "profiles.work.model_provider",
                "model_providers.azure.base_url"
            ]
        );
        // Inline and dotted tables count the same way.
        assert_eq!(
            codex_config_keys(
                "profiles = { fast = { model_provider = \"oss\" } }\nmodel_providers.local.base_url = \"http://localhost:11434/v1\"\n"
            ),
            [
                "profiles.fast.model_provider",
                "model_providers.local.base_url"
            ]
        );
        for quiet in [
            "model = \"o3\"\nmodel_provider = \"openai\"\n",
            "[profiles.plain]\nmodel_provider = \"openai\"\n",
            "model_provider = [unclosed",
            "",
        ] {
            assert!(codex_config_keys(quiet).is_empty(), "{quiet}");
        }
        assert_eq!(
            codex_config_keys("[model_providers.\"a\\u001bb\"]\nbase_url = \"x\"\n"),
            ["model_providers.a?b.base_url"]
        );
    }

    #[test]
    fn gemini_settings_that_pick_another_sign_in_are_named() {
        let pick = |text: &str| gemini_auth_key(&serde_json::from_str(text).unwrap());
        assert_eq!(
            pick(r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#),
            Some("security.auth.selectedType")
        );
        assert_eq!(
            pick(r#"{"selectedAuthType":"vertex-ai"}"#),
            Some("selectedAuthType")
        );
        assert_eq!(
            pick(r#"{"security":{"auth":{"selectedType":"gemini-api-key"}}}"#),
            None
        );
        assert_eq!(pick(r#"{"theme":"dark"}"#), None);
    }

    #[cfg(unix)]
    #[test]
    fn settings_warnings_skip_named_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join(".claude");
        fs::create_dir_all(&claude).unwrap();
        let fifo = claude.join("settings.json");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let cwd = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let warnings = settings_warnings(&cwd);
            let _ = tx.send(warnings);
        });
        let warnings = rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("settings_warnings blocked on a named pipe");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn no_proxy_updates_when_either_case_lacks_loopback() {
        assert_eq!(no_proxy_for(false, None, None), None);
        assert_eq!(
            no_proxy_for(true, None, None).as_deref(),
            Some("127.0.0.1,localhost")
        );
        assert_eq!(no_proxy_for(true, Some("127.0.0.1,localhost"), None), None);
        assert_eq!(no_proxy_for(true, None, Some("*")), None);
        // When NO_PROXY exempts loopback but lowercase no_proxy does not, clients
        // that prioritize no_proxy would route 127.0.0.1 through the corporate proxy.
        assert_eq!(
            no_proxy_for(true, Some("127.0.0.1,localhost"), Some("corp.internal")).as_deref(),
            Some("127.0.0.1,localhost,corp.internal")
        );
        assert_eq!(
            no_proxy_for(true, Some("*"), Some("corp.internal")).as_deref(),
            Some("*,corp.internal")
        );
    }
}
