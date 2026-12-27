//! Commands the hooks route for the ordinary preview alone, and the progress
//! lines of common tools.
//!
//! A command listed in [`ROUTED`] has no report of its own: its run is archived
//! and shown with the clipped preview every run gets. [`PROGRESS`] names lines a
//! tool prints while it works, which the preview leaves out when the other
//! lines then fit, and the log keeps. Both lists hold invocations that build,
//! test, check, install or display. A command whose purpose is to change remote
//! state or to read secrets or a data store is not listed, nor is one that runs
//! any target the project defines, and no listed command is run for a client
//! without the client asking first. A tool the hooks already routed gets no
//! progress lines here, so its preview is unchanged.
use std::path::Path;

/// Options that follow a stream until interrupted.
const FOLLOW: &[&str] = &["-f", "--follow"];

/// Options that keep `mocha` / `yarn mocha` as written (watch, help, version,
/// list/dry-run, and debugger flags; non-display `-R`/`--reporter` values are
/// also filtered by [`is_mocha_display_args`]).
const MOCHA_EXCEPT: &[&str] = &[
    "-w",
    "--watch",
    "--watch-files",
    "--watch-ignore",
    "-h",
    "--help",
    "-V",
    "--version",
    "--list-interfaces",
    "--list-reporters",
    "--inspect",
    "--inspect-brk",
    "--debug",
    "--debug-brk",
    "--dry-run",
];

/// Options that keep `trivy fs` / `trivy config` / `trivy repo` as written
/// (machine output files, templates, quiet mode, help/version; non-table
/// `-f`/`--format` values are also filtered by [`is_trivy_display_args`]).
const TRIVY_EXCEPT: &[&str] = &[
    "-h",
    "--help",
    "-v",
    "--version",
    "-o",
    "--output",
    "-t",
    "--template",
    "-q",
    "--quiet",
];

/// Options that keep `checkov` as written (help, version, check listing,
/// file/baseline writes; non-`cli` `-o`/`--output` values are also filtered by
/// [`is_checkov_display_args`]).
const CHECKOV_EXCEPT: &[&str] = &[
    "-h",
    "--help",
    "-v",
    "--version",
    "-l",
    "--list",
    "--output-file-path",
    "--create-baseline",
];

/// Options that keep `detekt` as written (help, version, auto-correct,
/// baseline/config generation, AST dumps; machine `-r`/`--report` outputs are
/// also filtered by [`is_detekt_display_args`]).
const DETEKT_EXCEPT: &[&str] = &[
    "-h",
    "--help",
    "--version",
    "--auto-correct",
    "-ac",
    "--create-baseline",
    "--generate-config",
    "--print-ast",
];

/// Options that keep `gitleaks detect` / `gitleaks protect` as written
/// (machine report formats/paths and help; `-v`/`--verbose` stays allowed).
const GITLEAKS_EXCEPT: &[&str] = &[
    "-h",
    "--help",
    "-f",
    "--report-format",
    "--format",
    "-r",
    "--report-path",
];

/// Options that keep `pip-audit` as written (mutating `--fix`, machine
/// formats `-f`/`--format`, file outputs `-o`/`--output`, and help/version).
const PIP_AUDIT_EXCEPT: &[&str] = &[
    "--fix",
    "-f",
    "--format",
    "-o",
    "--output",
    "--json",
    "-h",
    "--help",
    "-V",
    "--version",
];

/// Subcommands and options that keep `bundle-audit` / `bundle audit` as
/// written (advisory DB mutations, stats/version/help, machine formats, and
/// file outputs).
const BUNDLE_AUDIT_EXCEPT: &[&str] = &[
    "update",
    "stats",
    "version",
    "help",
    "-u",
    "--update",
    "-F",
    "-f",
    "--format",
    "-o",
    "--output",
    "--json",
    "-h",
    "--help",
    "-V",
    "--version",
];

/// Options that keep `helm history` / `helm status` as written (machine
/// output formats `-o`/`--output`, debug dumps, and help).
const HELM_DISPLAY_EXCEPT: &[&str] = &[
    "-o", "--output", "--json", "--yaml", "--debug", "-h", "--help",
];

/// Options that keep `helm diff upgrade|release|revision|rollback` as written
/// (machine/custom output formats, debug dumps, secret-revealing modes, and
/// help/version).
const HELM_DIFF_EXCEPT: &[&str] = &[
    "-o",
    "--output",
    "--output-template",
    "--json",
    "--debug",
    "--show-secrets",
    "--suppress-secrets=false",
    "-h",
    "--help",
    "--version",
];

/// Options that keep display-oriented `kubectl get` / `oc get` resource
/// tables as written (watch streams and machine/custom `-o`/`--output`
/// formats).
const KUBECTL_GET_DISPLAY_EXCEPT: &[&str] = &["-w", "--watch", "-o", "--output"];

/// Options that keep standalone `docker-compose ps` / `podman-compose ps` as
/// written (custom/machine formats, quiet IDs, service-name lists, and
/// help/version).
const COMPOSE_PS_EXCEPT: &[&str] = &[
    "--format",
    "-q",
    "--quiet",
    "--services",
    "--json",
    "-h",
    "--help",
    "-V",
    "--version",
];

/// Subcommands and options that keep `cargo audit` as written (mutating `fix`
/// and `fetch`, binary audits `bin`, custom lockfile `-f`/`--file`, machine
/// `--json`, and help/version).
const CARGO_AUDIT_EXCEPT: &[&str] = &[
    "fix",
    "fetch",
    "bin",
    "--fix",
    "--json",
    "-f",
    "--file",
    "-h",
    "--help",
    "-V",
    "--version",
];

/// Options that keep `kubectl events` / `kubectl get events` / `oc events` as
/// written (watch streams, machine/custom formats `-o`/`--output`/`--raw`/
/// `--json`/`--yaml`, headerless tables, and help).
const KUBECTL_EVENTS_EXCEPT: &[&str] = &[
    "-w",
    "--watch",
    "--watch-only",
    "-o",
    "--output",
    "--raw",
    "--json",
    "--yaml",
    "--no-headers",
    "-h",
    "--help",
];

/// Options that keep `gh pr list` / `gh issue list` / `gh run list` as written
/// (machine/template output formats, browser open, and help; unpiped `--json`
/// without `--jq`/`--template`/`--web` still routes through `filters::json_output`).
const GH_LIST_EXCEPT: &[&str] = &[
    "--json",
    "--jq",
    "-q",
    "--template",
    "-t",
    "--web",
    "-w",
    "-h",
    "--help",
];

/// Options that keep `az webapp list` / `az containerapp list` as written
/// (JMESPath queries, debug/verbose logs, `--output`, and help; `-o` values
/// other than `table` are also filtered by [`is_az_list_display_args`]).
const AZ_LIST_EXCEPT: &[&str] = &[
    "--query",
    "--debug",
    "--verbose",
    "--output",
    "--json",
    "-h",
    "--help",
];

/// The words each routed command starts with, after any package runner, and the
/// options that keep it as written.
pub const ROUTED: &[(&[&str], &[&str])] = &[
    // Rust
    (&["cargo", "audit"], CARGO_AUDIT_EXCEPT),
    (&["cargo", "fmt"], &[]),
    (&["cargo", "install"], &[]),
    (&["cargo", "outdated"], &[]),
    (&["rustfmt"], &[]),
    // JavaScript and TypeScript
    (&["npm", "audit"], &["fix"]),
    (&["npm", "install"], &[]),
    (&["npm", "i"], &[]),
    (&["npm", "ci"], &[]),
    (&["npm", "ls"], &["--json", "-p", "--parseable"]),
    (&["npm", "list"], &["--json", "-p", "--parseable"]),
    (&["npm", "outdated"], &[]),
    (&["npm", "run", "build"], &[]),
    (&["npm", "run", "lint"], &[]),
    (&["npm", "run", "typecheck"], &[]),
    (&["pnpm", "audit"], &["--fix"]),
    (&["pnpm", "install"], &[]),
    (&["pnpm", "i"], &[]),
    (&["pnpm", "add"], &[]),
    (&["pnpm", "list"], &[]),
    (&["pnpm", "ls"], &[]),
    (
        &["pnpm", "why"],
        &["--json", "-j", "--parseable", "-p", "--long", "-l"],
    ),
    (&["pnpm", "outdated"], &[]),
    (&["pnpm", "build"], &[]),
    (&["pnpm", "lint"], &[]),
    (&["pnpm", "typecheck"], &[]),
    (&["pnpm", "check"], &[]),
    (&["pnpm", "run", "build"], &[]),
    (&["pnpm", "run", "lint"], &[]),
    (&["pnpm", "run", "typecheck"], &[]),
    (&["pnpm", "run", "check"], &[]),
    (&["yarn", "audit"], &[]),
    (&["yarn", "install"], &[]),
    (&["yarn", "list"], &["--json"]),
    (&["yarn", "outdated"], &["--json"]),
    (&["yarn", "build"], &[]),
    (&["yarn", "lint"], &[]),
    (&["yarn", "typecheck"], &[]),
    (&["yarn", "mocha"], MOCHA_EXCEPT),
    (&["mocha"], MOCHA_EXCEPT),
    (&["bun", "install"], &[]),
    (&["bun", "add"], &[]),
    (&["bun", "remove"], &[]),
    (&["bun", "build"], &[]),
    (
        &["bun", "pm", "ls"],
        &["--json", "-j", "-h", "--help", "-V", "--version"],
    ),
    (&["bun", "run", "build"], &[]),
    (&["bun", "run", "lint"], &[]),
    (&["bun", "run", "typecheck"], &[]),
    (&["biome", "format"], &[]),
    (&["prettier"], &[]),
    (&["ng", "build"], &[]),
    (&["ng", "lint"], &[]),
    (&["next", "build"], &[]),
    (&["next", "lint"], &[]),
    (&["vite", "build"], &["-w", "--watch"]),
    (&["svelte-check"], &["-w", "--watch", "--output"]),
    (&["astro", "build"], &[]),
    (&["astro", "check"], &["-w", "--watch"]),
    (&["nuxt", "build"], &[]),
    (&["tsup"], &["-w", "--watch"]),
    (&["playwright", "test"], &["--ui", "--debug", "--headed"]),
    (&["prisma", "generate"], &[]),
    (&["prisma", "validate"], &[]),
    (&["prisma", "format"], &[]),
    (&["prisma", "migrate", "status"], &[]),
    (&["deno", "test"], &[]),
    (&["deno", "lint"], &[]),
    (&["deno", "check"], &[]),
    (&["deno", "fmt"], &[]),
    (&["deno", "compile"], &[]),
    (&["deno", "install"], &[]),
    (&["turbo", "build"], &[]),
    (&["turbo", "lint"], &[]),
    (&["turbo", "test"], &[]),
    (&["turbo", "run", "build"], &[]),
    (&["turbo", "run", "lint"], &[]),
    (&["turbo", "run", "test"], &[]),
    (&["nx", "build"], &[]),
    (&["nx", "lint"], &[]),
    (&["nx", "test"], &[]),
    // Python
    (&["black"], &[]),
    (&["python", "-m", "unittest"], &[]),
    (&["python3", "-m", "unittest"], &[]),
    (&["ruff", "format"], &[]),
    (&["sqlfluff", "lint"], &[]),
    (&["pip", "install"], &[]),
    (&["pip", "list"], &[]),
    (&["pip", "show"], &[]),
    (&["pip", "freeze"], &[]),
    (&["pip3", "install"], &[]),
    (&["pip3", "list"], &[]),
    (&["pip3", "show"], &[]),
    (&["pip3", "freeze"], &[]),
    (
        &["pipdeptree"],
        &["--json", "--json-tree", "--graph-output"],
    ),
    (&["uv", "sync"], &[]),
    (&["uv", "lock"], &[]),
    (&["uv", "add"], &[]),
    (&["uv", "tree"], &[]),
    (&["uv", "pip", "install"], &[]),
    (&["uv", "pip", "list"], &[]),
    (&["uv", "pip", "tree"], &[]),
    (&["uv", "pip", "freeze"], &[]),
    (&["pip-audit"], PIP_AUDIT_EXCEPT),
    (&["poetry", "install"], &[]),
    (&["poetry", "lock"], &[]),
    (&["poetry", "update"], &[]),
    // Ruby
    (&["bundle", "install"], &[]),
    (&["bundle", "update"], &[]),
    (&["bundle", "audit"], BUNDLE_AUDIT_EXCEPT),
    (&["bundler", "audit"], BUNDLE_AUDIT_EXCEPT),
    (&["bundle-audit"], BUNDLE_AUDIT_EXCEPT),
    (&["bundler-audit"], BUNDLE_AUDIT_EXCEPT),
    (
        &["rake", "test"],
        &[
            "-h",
            "--help",
            "-V",
            "--version",
            "-T",
            "--tasks",
            "-D",
            "--describe",
            "-P",
            "--prereqs",
            "-n",
            "--dry-run",
            "--json",
            "--junit",
        ],
    ),
    (
        &["rails", "test"],
        &["-h", "--help", "--version", "--json", "--junit"],
    ),
    (&["rspec"], &[]),
    // PHP
    (&["php", "artisan", "test"], &[]),
    (&["php", "-l"], &[]),
    (&["phpunit"], &[]),
    (&["paratest"], &[]),
    (&["pest"], &[]),
    (&["phpstan", "analyse"], &[]),
    (&["phpstan", "analyze"], &[]),
    (&["ecs", "check"], &[]),
    (&["pint"], &[]),
    (&["composer", "install"], &[]),
    (&["composer", "update"], &[]),
    (&["composer", "require"], &[]),
    // JVM, Go, Elixir and other builds
    (&["go", "mod", "graph"], &[]),
    (&["mvn", "dependency:tree"], &["-DoutputFile"]),
    (&["gradle", "dependencies"], &["--write-locks"]),
    (&["mvnd", "compile"], &[]),
    (&["mvnd", "test"], &[]),
    (&["mvnd", "package"], &[]),
    (&["mvnd", "verify"], &[]),
    (&["sbt", "test"], &[]),
    (&["sbt", "compile"], &[]),
    (&["sbt", "clean"], &[]),
    (&["sbt", "package"], &[]),
    (&["sbt", "assembly"], &[]),
    (&["mix", "compile"], &[]),
    (&["mix", "credo"], &["--format"]),
    (&["mix", "format"], &[]),
    (&["mix", "test"], &[]),
    (&["mix", "deps.get"], &[]),
    (&["mix", "deps.tree"], &["--format", "-h", "--help"]),
    (
        &["swift", "package", "show-dependencies"],
        &["--format", "-o", "--output-path", "-h", "--help"],
    ),
    (
        &["dotnet", "list", "package"],
        &[
            "--format",
            "--output-version",
            "--interactive",
            "-h",
            "--help",
            "-?",
        ],
    ),
    (&["ctest"], &[]),
    (&["bazel", "build"], &[]),
    (
        &["bazel", "test"],
        &["-h", "--help", "--version", "--nobuild"],
    ),
    (&["zig", "build"], &["-h", "--help", "--watch"]),
    (
        &["zig", "test"],
        &["-h", "--help", "--watch", "--listen", "--test-no-exec"],
    ),
    // Dart and Flutter
    (
        &["dart", "analyze"],
        &["--format", "--write", "--machine", "--watch", "-w"],
    ),
    (
        &["flutter", "analyze"],
        &["--format", "--write", "--machine", "--watch", "-w"],
    ),
    (
        &["dart", "test"],
        &[
            "--machine",
            "--start-paused",
            "--pause-after-load",
            "-r",
            "--reporter",
        ],
    ),
    (
        &["flutter", "test"],
        &[
            "--machine",
            "--start-paused",
            "--pause-after-load",
            "-r",
            "--reporter",
        ],
    ),
    (
        &["dart", "pub", "deps"],
        &["--json", "--executables", "--style", "-s", "-h", "--help"],
    ),
    (
        &["flutter", "pub", "deps"],
        &["--json", "--executables", "--style", "-s", "-h", "--help"],
    ),
    (&["xcodebuild"], &[]),
    (&["trunk", "build"], &[]),
    (&["pio", "run"], &["-t", "--target"]),
    (&["quarto", "render"], &[]),
    // Linters, formatters and checks
    (&["gofmt"], &[]),
    (&["shfmt"], &[]),
    (
        &["clang-tidy"],
        &["--fix", "--fix-errors", "--fix-notes", "--export-fixes"],
    ),
    (&["cppcheck"], &["--xml", "--output-file"]),
    (&["ktlint"], &["-F", "--format", "--reporter"]),
    (
        &["stylelint"],
        &["--fix", "-f", "--formatter", "-o", "--output-file"],
    ),
    (&["actionlint"], &["-format"]),
    (&["markdownlint"], &[]),
    (&["markdownlint-cli2"], &[]),
    (&["yamllint"], &[]),
    (&["ansible-lint"], &[]),
    (&["trivy", "fs"], TRIVY_EXCEPT),
    (&["trivy", "config"], TRIVY_EXCEPT),
    (&["trivy", "repo"], TRIVY_EXCEPT),
    (&["checkov"], CHECKOV_EXCEPT),
    (&["detekt"], DETEKT_EXCEPT),
    (&["gitleaks", "detect"], GITLEAKS_EXCEPT),
    (&["gitleaks", "protect"], GITLEAKS_EXCEPT),
    (&["pre-commit", "run"], &[]),
    // Packages on the machine
    (&["brew", "install"], &[]),
    (&["brew", "upgrade"], &[]),
    (&["brew", "update"], &[]),
    // Containers and infrastructure, display and dry runs only
    (&["docker", "images"], &[]),
    (&["docker", "image", "ls"], &[]),
    (
        &["docker", "network", "ls"],
        &["--format", "-q", "--quiet", "-h", "--help"],
    ),
    (
        &["docker", "network", "list"],
        &["--format", "-q", "--quiet", "-h", "--help"],
    ),
    (
        &["docker", "volume", "ls"],
        &["--format", "-q", "--quiet", "-h", "--help"],
    ),
    (
        &["docker", "volume", "list"],
        &["--format", "-q", "--quiet", "-h", "--help"],
    ),
    (&["docker", "build"], &["--push"]),
    (
        &["docker", "buildx", "build"],
        &["--push", "--output", "-o"],
    ),
    (&["docker", "compose", "build"], &["--push"]),
    (&["docker-compose", "ps"], COMPOSE_PS_EXCEPT),
    (&["podman", "images"], &[]),
    (&["podman", "image", "ls"], &[]),
    (
        &["podman", "network", "ls"],
        &["--format", "-q", "--quiet", "-h", "--help", "--noheading"],
    ),
    (
        &["podman", "network", "list"],
        &["--format", "-q", "--quiet", "-h", "--help", "--noheading"],
    ),
    (
        &["podman", "volume", "ls"],
        &["--format", "-q", "--quiet", "-h", "--help", "--noheading"],
    ),
    (
        &["podman", "volume", "list"],
        &["--format", "-q", "--quiet", "-h", "--help", "--noheading"],
    ),
    (&["podman", "build"], &["--push"]),
    (&["podman-compose", "ps"], COMPOSE_PS_EXCEPT),
    (&["kubectl", "describe"], &[]),
    (&["kubectl", "diff"], &[]),
    (&["kubectl", "top"], &["-w", "--watch", "--no-headers"]),
    (&["kubectl", "rollout", "status"], &["-w", "--watch"]),
    (
        &["kubectl", "rollout", "history"],
        &["-o", "--output", "--revision", "-h", "--help"],
    ),
    (&["kubectl", "events"], KUBECTL_EVENTS_EXCEPT),
    (&["kubectl", "get", "ev"], KUBECTL_EVENTS_EXCEPT),
    (&["kubectl", "get", "event"], KUBECTL_EVENTS_EXCEPT),
    (&["kubectl", "get", "events"], KUBECTL_EVENTS_EXCEPT),
    (&["kubectl", "get", "svc"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["kubectl", "get", "services"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["kubectl", "get", "ing"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["kubectl", "get", "ingresses"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["kubectl", "get", "pvc"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["kubectl", "get", "pvcs"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["kubectl", "get", "cj"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["kubectl", "get", "cronjobs"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "events"], KUBECTL_EVENTS_EXCEPT),
    (&["oc", "get", "ev"], KUBECTL_EVENTS_EXCEPT),
    (&["oc", "get", "event"], KUBECTL_EVENTS_EXCEPT),
    (&["oc", "get", "events"], KUBECTL_EVENTS_EXCEPT),
    (&["oc", "get", "po"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "pod"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "pods"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "deploy"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "deployment"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "deployments"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "sts"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "statefulset"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "statefulsets"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "ds"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "daemonset"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "daemonsets"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "rs"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "replicaset"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "replicasets"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "job"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "jobs"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "no"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "node"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "nodes"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "svc"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "services"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "ing"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "ingresses"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "pvc"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "pvcs"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "cj"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "get", "cronjobs"], KUBECTL_GET_DISPLAY_EXCEPT),
    (&["oc", "describe"], &[]),
    (&["oc", "diff"], &[]),
    (&["oc", "status"], &[]),
    (
        &["oc", "rollout", "history"],
        &["-o", "--output", "--revision", "-h", "--help"],
    ),
    (&["helm", "diff", "upgrade"], HELM_DIFF_EXCEPT),
    (&["helm", "diff", "release"], HELM_DIFF_EXCEPT),
    (&["helm", "diff", "revision"], HELM_DIFF_EXCEPT),
    (&["helm", "diff", "rollback"], HELM_DIFF_EXCEPT),
    (&["helm", "list"], &[]),
    (&["helm", "status"], HELM_DISPLAY_EXCEPT),
    (&["helm", "history"], HELM_DISPLAY_EXCEPT),
    (&["terraform", "plan"], &[]),
    (&["terraform", "state", "list"], &[]),
    (&["terraform", "validate"], &["-json", "--json"]),
    (&["terraform", "fmt"], &[]),
    (&["terraform", "init"], &[]),
    (&["tofu", "plan"], &[]),
    (&["tofu", "state", "list"], &[]),
    (&["tofu", "validate"], &["-json", "--json"]),
    (&["tofu", "fmt"], &[]),
    (&["tofu", "init"], &[]),
    (&["terragrunt", "plan"], &["-json", "--json"]),
    (&["terragrunt", "run-all", "plan"], &["-json", "--json"]),
    (&["terragrunt", "validate"], &["-json", "--json"]),
    (&["terragrunt", "hclfmt"], &[]),
    (&["terragrunt", "state", "list"], &[]),
    (&["pulumi", "preview"], &[]),
    (&["pulumi", "stack", "ls"], &[]),
    // Cloud display lists (read-only, non-secret, rejecting machine formats)
    (
        &["aws", "cloudformation", "describe-stack-events"],
        &["--output", "-o", "--query"],
    ),
    (
        &["gcloud", "run", "services", "list"],
        &["--format", "--uri", "--raw-links", "-h", "--help"],
    ),
    (
        &["gcloud", "container", "clusters", "list"],
        &["--format", "--uri", "--raw-links", "-h", "--help"],
    ),
    (&["az", "webapp", "list"], AZ_LIST_EXCEPT),
    (&["az", "containerapp", "list"], AZ_LIST_EXCEPT),
    // The machine
    (&["df"], &[]),
    (&["du"], &[]),
    (&["ps"], &[]),
    (&["systemctl", "status"], &[]),
    (&["journalctl"], FOLLOW),
    // GitHub and GitLab, lists and views
    (&["gh", "pr", "list"], GH_LIST_EXCEPT),
    (&["gh", "pr", "ls"], GH_LIST_EXCEPT),
    (&["gh", "pr", "view"], &["-w", "--web"]),
    (&["gh", "pr", "checks"], &["--watch"]),
    (&["gh", "pr", "diff"], &[]),
    (&["gh", "issue", "list"], GH_LIST_EXCEPT),
    (&["gh", "issue", "ls"], GH_LIST_EXCEPT),
    (&["gh", "issue", "view"], &["-w", "--web"]),
    (&["gh", "run", "list"], GH_LIST_EXCEPT),
    (&["gh", "run", "ls"], GH_LIST_EXCEPT),
    (&["gh", "run", "view"], &["-w", "--web"]),
    (&["gh", "repo", "view"], &["-w", "--web"]),
    (&["gh", "release", "list"], &[]),
    (&["gh", "release", "view"], &["-w", "--web"]),
    (&["glab", "mr", "list"], &[]),
    (&["glab", "mr", "view"], &["-w", "--web"]),
    (&["glab", "issue", "list"], &[]),
    (&["glab", "issue", "view"], &["-w", "--web"]),
    (&["glab", "ci", "status"], &["-l", "--live"]),
    (&["glab", "ci", "list"], &[]),
    (&["glab", "pipeline", "list"], &[]),
    (&["glab", "release", "list"], &[]),
];

/// Shared progress pattern for Git network transfers (`push`, `pull`, `fetch`,
/// `clone`), including pack negotiation, unpacking, checkout, and LFS filtering
/// while leaving ref updates, errors, warnings, and remote PR URLs untouched.
const GIT_NETWORK_PROGRESS: &str = r"^(?-u)(?:remote:\s+)?(?:(?:Enumerating|Counting|Compressing|Writing|Receiving|Unpacking|Updating files|Checking out files|Filtering content)(?:\s+objects)?:\s*[0-9]|Delta compression using up to [0-9]+ threads|Total [0-9]+ \(delta [0-9]+\)|Resolving deltas:\s*[0-9])";

/// Shared progress pattern for Cargo dependency fetching/updating that leaves
/// version changes (`Updating foo v1 -> v2`, `Adding`, `Removing`) intact.
const CARGO_FETCH_PROGRESS: &str = r"^(?:Updating (?:crates\.io index|git repository )|Downloading crates|Downloaded \S+ v|Locking \d+ packages? )";

/// Shared progress pattern for `uv` package transfers and wheel builds.
const UV_PROGRESS: &str =
    r"^(?:Downloading |Building |Prepared \d+ packages?|Fetching |Unpacking )";

/// Shared progress pattern for `pnpm` install/add/update progress indicators.
const PNPM_PROGRESS: &str = r"^(Progress: resolved \d|\++$)";

/// Shared progress pattern for Go module download lines.
const GO_DOWNLOAD_PROGRESS: &str = r"^go: downloading \S+ ";

/// Shared progress pattern for `kubectl rollout status` / `oc rollout status`
/// polling lines while keeping final `successfully rolled out`, completion,
/// timeout, and error lines intact.
const KUBECTL_ROLLOUT_PROGRESS: &str = r"^Waiting for (?:(?:deployment|daemon set|statefulset|partitioned) .*(?:roll ?out to finish|spec update to be observed|rolling update to complete)|rollout to finish:|\d+ pods? to be ready)";

/// Lines a tool prints while it works, matched against each line without its
/// surrounding spaces. A line that looks like a failure or a warning is kept
/// whatever matches here, and so are the four lines after it.
const PROGRESS: &[(&[&str], &str)] = &[
    (
        &["cargo", "install"],
        r"^(Compiling|Downloaded|Downloading|Updating|Locking|Adding|Fresh|Checking) ",
    ),
    (&["cargo", "fetch"], CARGO_FETCH_PROGRESS),
    (&["cargo", "update"], CARGO_FETCH_PROGRESS),
    (
        &["npm", "install"],
        r"^(\d+ packages? (are|is) looking for funding|run `npm fund` for details)$",
    ),
    (
        &["npm", "i"],
        r"^(\d+ packages? (are|is) looking for funding|run `npm fund` for details)$",
    ),
    (
        &["npm", "ci"],
        r"^(\d+ packages? (are|is) looking for funding|run `npm fund` for details)$",
    ),
    (&["pnpm", "install"], PNPM_PROGRESS),
    (&["pnpm", "i"], PNPM_PROGRESS),
    (&["pnpm", "add"], PNPM_PROGRESS),
    (&["pnpm", "update"], PNPM_PROGRESS),
    (&["pnpm", "up"], PNPM_PROGRESS),
    (
        &["pip", "install"],
        r"^(Collecting |Downloading |Using cached |Requirement already satisfied|Preparing metadata|Installing build dependencies|Getting requirements to build|Building wheel|Created wheel|Stored in directory)",
    ),
    (
        &["pip3", "install"],
        r"^(Collecting |Downloading |Using cached |Requirement already satisfied|Preparing metadata|Installing build dependencies|Getting requirements to build|Building wheel|Created wheel|Stored in directory)",
    ),
    (
        &["poetry", "install"],
        r"^[-•] (Installing|Updating|Downgrading|Removing) \S+ \(",
    ),
    (
        &["poetry", "update"],
        r"^[-•] (Installing|Updating|Downgrading|Removing) \S+ \(",
    ),
    (
        &["bundle", "install"],
        r"^(Using|Fetching|Installing) \S+ \d\S*( \([^)]*\))?( with native extensions)?$",
    ),
    (
        &["bundle", "update"],
        r"^(Using|Fetching|Installing) \S+ \d\S*( \([^)]*\))?( with native extensions)?$",
    ),
    (
        &["composer", "install"],
        r"^- (Downloading|Installing|Syncing|Locking|Upgrading|Downgrading|Removing) \S+ \(",
    ),
    (
        &["composer", "update"],
        r"^- (Downloading|Installing|Syncing|Locking|Upgrading|Downgrading|Removing) \S+ \(",
    ),
    (
        &["composer", "require"],
        r"^- (Downloading|Installing|Syncing|Locking|Upgrading|Downgrading|Removing) \S+ \(",
    ),
    (
        &["brew", "install"],
        r"^(==> (Downloading|Fetching|Pouring) |Already downloaded: |#+ +\d+(\.\d+)?%)",
    ),
    (
        &["brew", "upgrade"],
        r"^(==> (Downloading|Fetching|Pouring) |Already downloaded: |#+ +\d+(\.\d+)?%)",
    ),
    (
        &["terraform", "plan"],
        r": (Refreshing state\.\.\.|Reading\.\.\.|Still reading\.\.\.|Read complete after )",
    ),
    (
        &["tofu", "plan"],
        r": (Refreshing state\.\.\.|Reading\.\.\.|Still reading\.\.\.|Read complete after )",
    ),
    (
        &["terragrunt", "plan"],
        r": (Refreshing state\.\.\.|Reading\.\.\.|Still reading\.\.\.|Read complete after )",
    ),
    (
        &["terragrunt", "run-all", "plan"],
        r": (Refreshing state\.\.\.|Reading\.\.\.|Still reading\.\.\.|Read complete after )",
    ),
    (
        &["terraform", "init"],
        r"^- (Finding|Installing|Installed|Reusing previous version of|Using previously-installed) ",
    ),
    (
        &["tofu", "init"],
        r"^- (Finding|Installing|Installed|Reusing previous version of|Using previously-installed) ",
    ),
    (&["deno"], r"^(Download https?://|Check file://)"),
    (&["phpunit"], r"^\.+ +\d+ / \d+ \( *\d+%\)$"),
    (&["paratest"], r"^\.+ +\d+ / \d+ \( *\d+%\)$"),
    (
        &["ctest"],
        r"^(Start +\d+: |\d+/\d+ Test +#\d+: .*\bPassed\b)",
    ),
    (
        &["pre-commit", "run"],
        r"\.{3,}(\(no files to check\))?(Passed|Skipped)$",
    ),
    (
        &["sbt"],
        r"^\[info\] (welcome to sbt|loading |set current project to|[Rr]esolving |Fetching |Fetched |Updating |Updated |[Cc]ompiling \d+ |done compiling)",
    ),
    (
        &["docker", "build"],
        r"^(?:#\d+ (?:CACHED|DONE \d|\[internal\] |transferring |load (?:build|metadata|transfer)|sha256:[0-9a-f]|exporting (?:layers|manifest|config))|---> (?:Using cache|[0-9a-f]{12})$)",
    ),
    (
        &["docker", "buildx", "build"],
        r"^(?:#\d+ (?:CACHED|DONE \d|\[internal\] |transferring |load (?:build|metadata|transfer)|sha256:[0-9a-f]|exporting (?:layers|manifest|config))|---> (?:Using cache|[0-9a-f]{12})$)",
    ),
    (
        &["docker", "compose", "build"],
        r"^(?:#\d+ (?:CACHED|DONE \d|\[internal\] |transferring |load (?:build|metadata|transfer)|sha256:[0-9a-f]|exporting (?:layers|manifest|config))|---> (?:Using cache|[0-9a-f]{12})$)",
    ),
    (&["uv", "sync"], UV_PROGRESS),
    (&["uv", "pip", "install"], UV_PROGRESS),
    (&["uv", "pip", "sync"], UV_PROGRESS),
    (&["uv", "add"], UV_PROGRESS),
    (&["uv", "lock"], UV_PROGRESS),
    (
        &["yarn", "install"],
        r"^(?:\[[1-4]/4\] (?:Resolving|Fetching|Linking|Building) |info Fetching |➤ YN0000: [┌│└] (?:Resolution|Fetch|Link) step)",
    ),
    (
        &["bun", "install"],
        r"^(?:Resolving dependencies|Resolved, downloaded and extracted \[\d+\]|Saved lockfile)$",
    ),
    (
        &["bun", "add"],
        r"^(?:Resolving dependencies|Resolved, downloaded and extracted \[\d+\]|Saved lockfile)$",
    ),
    (
        &["xcodebuild"],
        r"^(?:Compile(?:Swift|C|AssetCatalog|Storyboard|XIB)|Swift(?:Compile|Driver|EmitModule|MergeGeneratedHeaders)|Ld |ProcessInfoPlistFile |CpResource |CopySwiftLibs |Touch |WriteAuxiliaryFile |MkDir |CreateBuildDirectory |PhaseScriptExecution |CodeSign |Validate |RegisterExecutionPolicyException |SymLink |Libtool |Ditto )",
    ),
    (
        &["mix", "compile"],
        r"^(?:Compiling \d+ files? \(|Generated \S+ app$)",
    ),
    (
        &["mix", "deps.get"],
        r"^(?:\* Getting |Resolving Hex dependencies)",
    ),
    (
        &["next", "build"],
        r"^(?:Creating an optimized production build|Collecting page data|Generating static pages \(\d+/\d+\)|Finalizing page optimization|Collecting build traces)",
    ),
    (
        &["turbo", "build"],
        r"^(?:• Packages in scope:|• Running \S+ in \d+ packages?|• Remote caching |.+: cache hit, replaying logs )",
    ),
    (
        &["turbo", "run", "build"],
        r"^(?:• Packages in scope:|• Running \S+ in \d+ packages?|• Remote caching |.+: cache hit, replaying logs )",
    ),
    (&["go", "mod", "download"], GO_DOWNLOAD_PROGRESS),
    (&["go", "get"], GO_DOWNLOAD_PROGRESS),
    (
        &["rustup", "update"],
        r"^info: (?:syncing channel updates|latest update on |downloading component |installing component |removing previous version of component )",
    ),
    (&["git", "push"], GIT_NETWORK_PROGRESS),
    (&["git", "pull"], GIT_NETWORK_PROGRESS),
    (&["git", "fetch"], GIT_NETWORK_PROGRESS),
    (&["git", "clone"], GIT_NETWORK_PROGRESS),
    (&["kubectl", "rollout", "status"], KUBECTL_ROLLOUT_PROGRESS),
    (&["oc", "rollout", "status"], KUBECTL_ROLLOUT_PROGRESS),
];

/// The entry with the longest command that `words` start with, reading the
/// program by its file name and skipping package runners, Rust toolchain
/// selectors, JS workspace flags, safe Docker Compose global flags, and
/// kubectl/oc namespace/context flags.
fn longest_entry<'a, T>(
    table: &'a [(&'static [&'static str], T)],
    words: &[&str],
) -> Option<&'a (&'static [&'static str], T)> {
    let words = crate::filters::unwrap_tool(words);
    let (program, args) = words.split_first()?;
    let program = Path::new(program).file_name()?.to_str()?;
    let program = match program {
        "gradlew" => "gradle",
        "mvnw" => "mvn",
        other => other,
    };
    let (prefix, args): (&[&str], &[&str]) = match program {
        "cargo" => (&[], crate::filters::cargo_args(args)),
        "pnpm" | "npm" | "yarn" => (&[], crate::filters::js_workspace_args(program, args)?),
        "docker" | "podman" if args.first() == Some(&"compose") => (
            &["compose"],
            crate::filters::compose_subcommand(&args[1..])?,
        ),
        "docker-compose" | "podman-compose" => (&[], crate::filters::compose_subcommand(args)?),
        "helm" => {
            let mut rest = args;
            while let Some((&arg, tail)) = rest.split_first() {
                if ["--namespace", "-n", "--kube-context"].contains(&arg)
                    && tail.first().is_some_and(|v| !v.starts_with('-'))
                {
                    rest = &tail[1..];
                } else if arg.starts_with("--namespace=") || arg.starts_with("--kube-context=") {
                    rest = tail;
                } else {
                    break;
                }
            }
            (&[], rest)
        }
        "kubectl" | "oc" => {
            let mut rest = args;
            while let Some((&arg, tail)) = rest.split_first() {
                if ["--namespace", "-n", "--context"].contains(&arg)
                    && tail.first().is_some_and(|v| !v.starts_with('-'))
                {
                    rest = &tail[1..];
                } else if arg.starts_with("--namespace=") || arg.starts_with("--context=") {
                    rest = tail;
                } else {
                    break;
                }
            }
            (&[], rest)
        }
        "aws" => {
            let mut rest = args;
            while let Some((&arg, tail)) = rest.split_first() {
                if ["--profile", "--region"].contains(&arg)
                    && tail.first().is_some_and(|v| !v.starts_with('-'))
                {
                    rest = &tail[1..];
                } else if arg.starts_with("--profile=") || arg.starts_with("--region=") {
                    rest = tail;
                } else {
                    break;
                }
            }
            (&[], rest)
        }
        "gcloud" => {
            let mut rest = args;
            while let Some((&arg, tail)) = rest.split_first() {
                if [
                    "--project",
                    "--configuration",
                    "--region",
                    "--zone",
                    "--location",
                ]
                .contains(&arg)
                    && tail.first().is_some_and(|v| !v.starts_with('-'))
                {
                    rest = &tail[1..];
                } else if let Some((flag, _)) = arg.split_once('=')
                    && [
                        "--project",
                        "--configuration",
                        "--region",
                        "--zone",
                        "--location",
                    ]
                    .contains(&flag)
                {
                    rest = tail;
                } else {
                    break;
                }
            }
            (&[], rest)
        }
        "az" => {
            let mut rest = args;
            while let Some((&arg, tail)) = rest.split_first() {
                if arg == "--subscription" && tail.first().is_some_and(|v| !v.starts_with('-')) {
                    rest = &tail[1..];
                } else if arg.starts_with("--subscription=") {
                    rest = tail;
                } else {
                    break;
                }
            }
            (&[], rest)
        }
        "gh" => {
            let mut rest = args;
            while let Some((&arg, tail)) = rest.split_first() {
                if ["-R", "--repo", "--hostname"].contains(&arg)
                    && tail.first().is_some_and(|v| !v.starts_with('-'))
                {
                    rest = &tail[1..];
                } else if arg.starts_with("--repo=") || arg.starts_with("--hostname=") {
                    rest = tail;
                } else {
                    break;
                }
            }
            (&[], rest)
        }
        _ => (&[], args),
    };
    table
        .iter()
        .filter(|(command, _)| {
            command[0] == program
                && command[1..].starts_with(prefix)
                && args.starts_with(&command[1 + prefix.len()..])
        })
        .max_by_key(|(command, _)| command.len())
}

fn longest<'a, T>(table: &'a [(&'static [&'static str], T)], words: &[&str]) -> Option<&'a T> {
    longest_entry(table, words).map(|(_, value)| value)
}

/// Whether `words` is a read-only one-shot `docker stats --no-stream` or
/// `podman stats --no-stream` (or `container stats --no-stream`) display
/// snapshot. Streaming invocations (missing `--no-stream`), custom/machine
/// formats (`--format`), `--no-trunc`, `--help`, and unknown options return `false`.
fn container_stats_oneshot(words: &[&str]) -> bool {
    let words = crate::filters::unwrap_tool(words);
    let Some((program, args)) = words.split_first() else {
        return false;
    };
    let Some(program) = Path::new(program).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !matches!(program, "docker" | "podman") {
        return false;
    }
    let tail = match args {
        ["stats", rest @ ..] | ["container", "stats", rest @ ..] => rest,
        _ => return false,
    };
    let mut no_stream = false;
    let mut after_double_dash = false;
    for &arg in tail {
        if after_double_dash {
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        match arg {
            "--no-stream" => no_stream = true,
            "-a" | "--all" => {}
            word if word.starts_with('-') => return false,
            _ => {}
        }
    }
    no_stream
}

/// Whether `val` is an acceptable path argument: non-empty and not a flag, and
/// inside the workspace when `require_local` is true.
fn valid_path_arg(val: &str, require_local: bool) -> bool {
    if require_local {
        crate::filters::is_local_dir(val)
    } else {
        !val.is_empty() && !val.starts_with('-')
    }
}

/// Whether `args` (after `poetry`) invoke `poetry show --tree` / `-t` in
/// display mode, bypassing plain `poetry show`, `--help`/`-h`, machine formats,
/// and incompatible modes (`--outdated`, `--latest`, `--why`).
pub fn is_poetry_show_tree_args(args: &[&str], require_local_dir: bool) -> bool {
    let mut rest = args;
    while let Some((&arg, tail)) = rest.split_first() {
        if arg == "show" {
            rest = tail;
            return poetry_show_tail_is_tree(rest, require_local_dir);
        }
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
        ) {
            rest = tail;
        } else if let Some(dir) = arg.strip_prefix("--directory=") {
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            rest = tail;
        } else if matches!(arg, "-C" | "--directory") {
            let Some((&dir, after)) = tail.split_first() else {
                return false;
            };
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            rest = after;
        } else {
            return false;
        }
    }
    false
}

fn poetry_show_tail_is_tree(tail: &[&str], require_local_dir: bool) -> bool {
    let mut has_tree = false;
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i];
        if arg == "--" {
            break;
        }
        if arg == "--tree" || arg == "-t" {
            has_tree = true;
            i += 1;
            continue;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "-h" | "--help"
                | "-V"
                | "--version"
                | "--json"
                | "-f"
                | "--format"
                | "-o"
                | "--outdated"
                | "-l"
                | "--latest"
                | "--why"
        ) || (arg.starts_with("-f") && arg.len() > 2)
        {
            return false;
        }
        if let Some(dir) = arg.strip_prefix("--directory=") {
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            i += 1;
            continue;
        }
        if matches!(arg, "-C" | "--directory") {
            let Some(&dir) = tail.get(i + 1) else {
                return false;
            };
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            i += 2;
            continue;
        }
        if matches!(arg, "--only" | "--with" | "--without") {
            let Some(&val) = tail.get(i + 1) else {
                return false;
            };
            if val.starts_with('-') {
                return false;
            }
            i += 2;
            continue;
        }
        // Short option clusters such as `-nt`, `-qt`, `-vt`, `-tT`.
        if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| s.len() > 1 && !s.starts_with('-'))
        {
            for (idx, ch) in cluster.char_indices() {
                match ch {
                    't' => has_tree = true,
                    'n' | 'q' | 'v' | 'a' | 'T' => {}
                    'C' => {
                        let attached = &cluster[idx + 1..];
                        if !attached.is_empty() {
                            if !valid_path_arg(attached, require_local_dir) {
                                return false;
                            }
                        } else {
                            let Some(&dir) = tail.get(i + 1) else {
                                return false;
                            };
                            if !valid_path_arg(dir, require_local_dir) {
                                return false;
                            }
                            i += 1;
                        }
                        break;
                    }
                    _ => return false,
                }
            }
            i += 1;
            continue;
        }
        if arg.starts_with("--tree=") {
            return false;
        }
        i += 1;
    }
    has_tree
}

/// Whether `args` (after `composer`) invoke `composer show --tree` / `-t` in
/// display mode, bypassing plain `composer show`, `-f`/`--format json`,
/// `--help`/`-h`, and non-tree listing flags.
pub fn is_composer_show_tree_args(
    args: &[&str],
    require_local_dir: bool,
    allow_text_format: bool,
) -> bool {
    let mut rest = args;
    while let Some((&arg, tail)) = rest.split_first() {
        if arg == "show" {
            return composer_show_tail_is_tree(tail, require_local_dir, allow_text_format);
        }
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
        ) {
            rest = tail;
        } else if let Some(dir) = arg.strip_prefix("--working-dir=") {
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            rest = tail;
        } else if matches!(arg, "-d" | "--working-dir") {
            let Some((&dir, after)) = tail.split_first() else {
                return false;
            };
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            rest = after;
        } else {
            return false;
        }
    }
    false
}

fn composer_show_tail_is_tree(
    tail: &[&str],
    require_local_dir: bool,
    allow_text_format: bool,
) -> bool {
    let mut has_tree = false;
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i];
        if arg == "--" {
            break;
        }
        if arg == "--tree" || arg == "-t" {
            has_tree = true;
            i += 1;
            continue;
        }
        if arg == "-f" || arg == "--format" {
            let val = tail.get(i + 1).copied();
            if !(allow_text_format && val == Some("text")) {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--format=") {
            if !(allow_text_format && val == "text") {
                return false;
            }
            i += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-f")
            && !val.is_empty()
        {
            if !(allow_text_format && val == "text") {
                return false;
            }
            i += 1;
            continue;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "-h" | "--help"
                | "-V"
                | "--version"
                | "--json"
                | "-N"
                | "--name-only"
                | "-P"
                | "--path"
                | "-o"
                | "--outdated"
                | "-l"
                | "--latest"
                | "--raw"
        ) || arg.starts_with("--tree=")
        {
            return false;
        }
        if let Some(dir) = arg.strip_prefix("--working-dir=") {
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            i += 1;
            continue;
        }
        if matches!(arg, "-d" | "--working-dir") {
            let Some(&dir) = tail.get(i + 1) else {
                return false;
            };
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| s.len() > 1 && !s.starts_with('-'))
        {
            for (idx, ch) in cluster.char_indices() {
                match ch {
                    't' => has_tree = true,
                    'n' | 'q' | 'v' | 'a' | 'D' | 'p' | 's' | 'i' => {}
                    'f' => {
                        let attached = &cluster[idx + 1..];
                        let val = if !attached.is_empty() {
                            Some(attached)
                        } else {
                            let next = tail.get(i + 1).copied();
                            if next.is_some() {
                                i += 1;
                            }
                            next
                        };
                        if !(allow_text_format && val == Some("text")) {
                            return false;
                        }
                        break;
                    }
                    'd' => {
                        let attached = &cluster[idx + 1..];
                        if !attached.is_empty() {
                            if !valid_path_arg(attached, require_local_dir) {
                                return false;
                            }
                        } else {
                            let Some(&dir) = tail.get(i + 1) else {
                                return false;
                            };
                            if !valid_path_arg(dir, require_local_dir) {
                                return false;
                            }
                            i += 1;
                        }
                        break;
                    }
                    _ => return false,
                }
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    has_tree
}

/// Whether `args` (after `mix`) invoke `mix deps.tree` in display mode,
/// bypassing `--format dot`, `--help`, and `-h`.
pub fn is_mix_deps_tree_args(args: &[&str], allow_pretty_format: bool) -> bool {
    let ["deps.tree", tail @ ..] = args else {
        return false;
    };
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i];
        if arg == "--" {
            break;
        }
        if arg == "--format" {
            let val = tail.get(i + 1).copied();
            if !(allow_pretty_format && val == Some("pretty")) {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--format=") {
            if !(allow_pretty_format && val == "pretty") {
                return false;
            }
            i += 1;
            continue;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(flag, "-h" | "--help" | "--json" | "--version" | "-v") {
            return false;
        }
        if matches!(arg, "--only" | "--target" | "--exclude") {
            if tail.get(i + 1).is_some_and(|v| !v.starts_with('-')) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    true
}

/// Whether `args` (after `swift`) invoke `swift package show-dependencies` in
/// default text mode, strictly bypassing `--format json|dot|flatlist`, `-o`,
/// `--output-path`, `--help`, and `-h`.
pub fn is_swift_show_dependencies_args(
    args: &[&str],
    require_local_dir: bool,
    allow_text_format: bool,
) -> bool {
    let ["package", rest @ ..] = args else {
        return false;
    };
    let mut rest = rest;
    let mut saw_sub = false;
    while let Some((&arg, tail)) = rest.split_first() {
        if arg == "show-dependencies" {
            saw_sub = true;
            rest = tail;
            break;
        }
        if matches!(
            arg,
            "-v" | "--verbose" | "--very-verbose" | "-q" | "--quiet" | "--disable-sandbox"
        ) {
            rest = tail;
        } else if let Some(dir) = arg
            .strip_prefix("--package-path=")
            .or_else(|| arg.strip_prefix("--scratch-path="))
            .or_else(|| arg.strip_prefix("--build-path="))
        {
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            rest = tail;
        } else if matches!(arg, "--package-path" | "--scratch-path" | "--build-path") {
            let Some((&dir, after)) = tail.split_first() else {
                return false;
            };
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            rest = after;
        } else {
            return false;
        }
    }
    if !saw_sub {
        return false;
    }
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i];
        if arg == "--" {
            break;
        }
        if arg == "--format" {
            let val = rest.get(i + 1).copied();
            if !(allow_text_format && val == Some("text")) {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--format=") {
            if !(allow_text_format && val == "text") {
                return false;
            }
            i += 1;
            continue;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "-o" | "--output-path" | "-h" | "--help" | "--version" | "--json"
        ) || (arg.starts_with("-o") && arg.len() > 2)
        {
            return false;
        }
        if let Some(dir) = arg
            .strip_prefix("--package-path=")
            .or_else(|| arg.strip_prefix("--scratch-path="))
            .or_else(|| arg.strip_prefix("--build-path="))
        {
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            i += 1;
            continue;
        }
        if matches!(arg, "--package-path" | "--scratch-path" | "--build-path") {
            let Some(&dir) = rest.get(i + 1) else {
                return false;
            };
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    true
}

/// Whether `args` (after `dotnet`) invoke `dotnet list [<PROJ>] package` in
/// console display mode, strictly bypassing `--format json`, `--output-version`,
/// `--interactive`, `--help`, `-h`, and `-?`.
pub fn is_dotnet_list_package_args(
    args: &[&str],
    require_local_proj: bool,
    allow_console_format: bool,
) -> bool {
    let tail = match args {
        ["list", "package", rest @ ..] => rest,
        ["list", proj, "package", rest @ ..]
            if *proj != "package" && valid_path_arg(proj, require_local_proj) =>
        {
            rest
        }
        _ => return false,
    };
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i];
        if arg == "--" {
            break;
        }
        if arg == "--format" {
            let val = tail.get(i + 1).copied();
            if !(allow_console_format && val == Some("console")) {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--format=") {
            if !(allow_console_format && val == "console") {
                return false;
            }
            i += 1;
            continue;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "--output-version" | "--interactive" | "-h" | "--help" | "-?" | "--version" | "--json"
        ) {
            return false;
        }
        // `-f` / `--framework` selects target framework (NOT `--format`).
        if matches!(
            arg,
            "-f" | "--framework" | "-v" | "--verbosity" | "-s" | "--source" | "--config"
        ) {
            if tail.get(i + 1).is_some_and(|v| !v.starts_with('-')) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    true
}

/// Normalize a program name for cross-platform matching (`path/to/poetry.exe` -> `poetry`).
fn normalized_program(raw: &str) -> Option<String> {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw);
    let base = base.rsplit('\\').next().unwrap_or(base);
    let lower = base.to_ascii_lowercase();
    let stripped = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    (!stripped.is_empty()).then(|| stripped.to_owned())
}

/// Whether `args` (after `bun`) invoke `bun [--cwd <DIR>] pm ls` in display
/// mode, rejecting `--json`, `-j`, help, version, and unsafe `--cwd` paths.
pub fn is_bun_pm_ls_args(mut args: &[&str], require_local_dir: bool) -> bool {
    while let Some((&arg, tail)) = args.split_first() {
        if arg == "pm" {
            break;
        }
        if arg == "--cwd" {
            let Some((&dir, after)) = tail.split_first() else {
                return false;
            };
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            args = after;
        } else if let Some(dir) = arg.strip_prefix("--cwd=") {
            if !valid_path_arg(dir, require_local_dir) {
                return false;
            }
            args = tail;
        } else {
            return false;
        }
    }
    let ["pm", "ls", tail @ ..] = args else {
        return false;
    };
    !tail.iter().take_while(|&&a| a != "--").any(|&a| {
        let flag = a.split_once('=').map_or(a, |(f, _)| f);
        matches!(flag, "-h" | "--help" | "-V" | "--version" | "--json" | "-j")
    })
}

/// Conditional read-only dependency-tree invocations that cannot be represented
/// as an unconditional command prefix in [`ROUTED`]:
/// - `poetry show --tree` / `-t` (plain `poetry show` stays unrouted)
/// - `composer show --tree` / `-t` (plain `composer show` stays unrouted)
/// - `dotnet list <LOCAL_PROJ> package` (bare `dotnet list package` is in `ROUTED`)
/// - `swift package --package-path <LOCAL_DIR> show-dependencies`
/// - `bun --cwd <LOCAL_DIR> pm ls` (bare `bun pm ls` is in `ROUTED`)
fn deptree_conditional(words: &[&str]) -> bool {
    let words = crate::filters::unwrap_tool(words);
    let Some((&program, args)) = words.split_first() else {
        return false;
    };
    let Some(program) = normalized_program(program) else {
        return false;
    };
    match program.as_str() {
        "poetry" => is_poetry_show_tree_args(args, true),
        "composer" | "composer.phar" => is_composer_show_tree_args(args, true, false),
        "dotnet" => {
            matches!(args, ["list", proj, "package", ..] if *proj != "package")
                && is_dotnet_list_package_args(args, true, false)
        }
        "swift" => {
            args.first() == Some(&"package")
                && args.get(1) != Some(&"show-dependencies")
                && is_swift_show_dependencies_args(args, true, false)
        }
        "bun" => args.first() != Some(&"pm") && is_bun_pm_ls_args(args, true),
        _ => false,
    }
}

/// Built-in structured profile label (`"deptree"`) when `words` invoke any
/// supported dependency-tree / dependency-graph command in display mode
/// (shared with `justless_analytics::filters_cli` for `filters show`).
pub fn deptree_profile(words: &[&str]) -> Option<&'static str> {
    let owned = crate::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = crate::filters::unwrap_tool(&refs);
    let (&program, mut rest) = tool.split_first()?;
    let mut prog = normalized_program(program)?;

    if matches!(prog.as_str(), "python" | "python3")
        && let ["-m", "pipdeptree", tail @ ..] = rest
    {
        prog = "pipdeptree".to_owned();
        rest = tail;
    }

    let matched = match prog.as_str() {
        "poetry" => is_poetry_show_tree_args(rest, false),
        "composer" | "composer.phar" => is_composer_show_tree_args(rest, false, true),
        "mix" => is_mix_deps_tree_args(rest, true),
        "swift" => is_swift_show_dependencies_args(rest, false, true),
        "dotnet" => is_dotnet_list_package_args(rest, false, true),
        "cargo" => is_cargo_tree_profile(rest),
        "npm" | "pnpm" => {
            crate::filters::js_workspace_args(prog.as_str(), rest).is_some_and(|args| {
                let valid_sub = matches!(
                    (prog.as_str(), args.first().copied()),
                    (_, Some("ls" | "list")) | ("pnpm", Some("why"))
                );
                valid_sub
                    && !args[1..].iter().any(|&a| {
                        matches!(
                            a,
                            "--json"
                                | "-j"
                                | "--parseable"
                                | "-p"
                                | "--long"
                                | "-l"
                                | "--ndjson"
                                | "--yaml"
                        ) || a.starts_with("--json=")
                            || a.starts_with("--parseable=")
                            || a.starts_with("--long=")
                    })
            })
        }
        "bun" => is_bun_pm_ls_args(rest, true),
        "yarn" => crate::filters::js_workspace_args("yarn", rest).is_some_and(|args| {
            matches!(args, ["list" | "ls", tail @ ..] if !tail.iter().any(|&a| {
                matches!(a, "--json" | "-j" | "--ndjson") || a.starts_with("--json=")
            }))
        }),
        "pipdeptree" => !rest.iter().any(|&a| {
            matches!(
                a,
                "--json"
                    | "--json-tree"
                    | "-j"
                    | "--graph-output"
                    | "--mermaid"
                    | "--freeze"
                    | "-f"
            ) || a.starts_with("--graph-output=")
                || a.starts_with("--json")
        }),
        "uv" => is_uv_tree_profile(rest),
        "go" => {
            let mut r = rest;
            while let ["-C", _, tail @ ..] = r {
                r = tail;
            }
            matches!(r, ["mod", "graph", tail @ ..] if !tail.iter().any(|&a| {
                matches!(a, "-json" | "--json") || a.starts_with("-f") || a.starts_with("--format")
            }))
        }
        "mvn" | "mvnw" | "mvnd" => {
            let mut has_goal = false;
            let mut ok = true;
            for &arg in rest {
                if let Some(val) = arg.strip_prefix("-DoutputType=")
                    && !val.eq_ignore_ascii_case("text")
                {
                    ok = false;
                    break;
                }
                if arg == "dependency:tree"
                    || (arg.ends_with(":tree") && arg.contains("dependency"))
                {
                    has_goal = true;
                }
            }
            ok && has_goal
        }
        "gradle" | "gradlew" => {
            !rest.iter().any(|&a| matches!(a, "--json" | "-j"))
                && rest.iter().any(|&a| {
                    !a.starts_with('-') && (a == "dependencies" || a.ends_with(":dependencies"))
                })
        }
        "dart" | "flutter" => is_pub_deps_profile(rest),
        _ => false,
    };
    matched.then_some("deptree")
}

fn is_cargo_tree_profile(mut rest: &[&str]) -> bool {
    let mut saw_tree = false;
    while let Some((&arg, tail)) = rest.split_first() {
        if arg == "tree" {
            saw_tree = true;
            rest = tail;
            break;
        }
        if arg.starts_with('+')
            || matches!(
                arg,
                "-q" | "--quiet" | "-v" | "--verbose" | "--offline" | "--locked" | "--frozen"
            )
            || arg.starts_with("--color=")
            || arg.starts_with("--manifest-path=")
            || arg.starts_with("--config=")
        {
            rest = tail;
        } else if matches!(
            arg,
            "--color" | "--manifest-path" | "--config" | "-Z" | "-C"
        ) && !tail.is_empty()
        {
            rest = &tail[1..];
        } else {
            return false;
        }
    }
    if !saw_tree {
        return false;
    }
    let non_tree_fmt = |fmt: &str| {
        fmt.contains('\t')
            || fmt.contains("\\t")
            || fmt.contains('|')
            || fmt.contains(',')
            || !fmt.contains("{p}")
    };
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i];
        if arg == "--" {
            break;
        }
        if arg == "--prefix" {
            if rest.get(i + 1).copied() == Some("none") {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--prefix=") {
            if val == "none" {
                return false;
            }
            i += 1;
            continue;
        }
        if arg == "-f" || arg == "--format" {
            if rest.get(i + 1).copied().is_some_and(non_tree_fmt) {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(fmt) = arg.strip_prefix("--format=") {
            if non_tree_fmt(fmt) {
                return false;
            }
            i += 1;
            continue;
        }
        if matches!(arg, "--json" | "--message-format=json" | "-h" | "--help") {
            return false;
        }
        i += 1;
    }
    true
}

fn is_uv_tree_profile(mut args: &[&str]) -> bool {
    while let Some((&arg, tail)) = args.split_first() {
        if matches!(arg, "tree" | "pip") {
            break;
        }
        if matches!(
            arg,
            "-q" | "--quiet"
                | "-v"
                | "--verbose"
                | "--offline"
                | "--no-progress"
                | "--no-config"
                | "--native-tls"
                | "--no-cache"
                | "-n"
                | "--managed-python"
                | "--no-managed-python"
                | "--no-python-downloads"
        ) || arg.starts_with("--directory=")
            || arg.starts_with("--project=")
            || arg.starts_with("--config-file=")
            || arg.starts_with("--cache-dir=")
            || arg.starts_with("--color=")
        {
            args = tail;
        } else if matches!(
            arg,
            "--directory" | "--project" | "--config-file" | "--cache-dir" | "--color"
        ) && !tail.is_empty()
        {
            args = &tail[1..];
        } else {
            return false;
        }
    }
    let tail = match args {
        ["tree", tail @ ..] | ["pip", "tree", tail @ ..] => tail,
        _ => return false,
    };
    !tail.iter().take_while(|&&a| a != "--").any(|&a| {
        let flag = a.split_once('=').map_or(a, |(f, _)| f);
        matches!(
            flag,
            "-h" | "--help" | "-V" | "--version" | "--json" | "--outdated" | "--show-sizes"
        )
    })
}

fn is_pub_deps_profile(mut args: &[&str]) -> bool {
    let mut saw_pub = false;
    while let Some((&arg, tail)) = args.split_first() {
        if arg == "pub" {
            saw_pub = true;
            args = tail;
            break;
        }
        if matches!(
            arg,
            "--no-color"
                | "--color"
                | "--suppress-analytics"
                | "--disable-analytics"
                | "--no-version-check"
                | "-v"
                | "--verbose"
        ) || arg.starts_with("--directory=")
        {
            args = tail;
        } else if matches!(arg, "-C" | "--directory") && !tail.is_empty() {
            args = &tail[1..];
        } else {
            return false;
        }
    }
    if !saw_pub {
        return false;
    }
    let mut saw_deps = false;
    while let Some((&arg, tail)) = args.split_first() {
        if arg == "deps" {
            saw_deps = true;
            args = tail;
            break;
        }
        if matches!(arg, "--no-color" | "--color" | "-v" | "--verbose")
            || arg.starts_with("--directory=")
        {
            args = tail;
        } else if matches!(arg, "-C" | "--directory") && !tail.is_empty() {
            args = &tail[1..];
        } else {
            return false;
        }
    }
    if !saw_deps {
        return false;
    }
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        if matches!(arg, "--json" | "-h" | "--help" | "--executables") {
            return false;
        }
        if let Some(style) = arg
            .strip_prefix("--style=")
            .or_else(|| arg.strip_prefix("-s="))
        {
            if style != "tree" {
                return false;
            }
            i += 1;
            continue;
        }
        if matches!(arg, "-s" | "--style") {
            if args.get(i + 1).copied() != Some("tree") {
                return false;
            }
            i += 2;
            continue;
        }
        if matches!(arg, "-C" | "--directory") {
            i += 2;
            continue;
        }
        i += 1;
    }
    true
}

/// Whether `args` (after `bazel` / `bazelisk`) invoke `bazel test` in a
/// display-oriented mode, bypassing `--help`/`-h`, `--version`, `--nobuild`,
/// `--test_output=streamed`, and `--test_summary=none`.
pub fn is_bazel_test_args(args: &[&str]) -> bool {
    let mut i = 0;
    let mut saw_test = false;
    while i < args.len() {
        let arg = args[i];
        if arg == "test" {
            saw_test = true;
            i += 1;
            break;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(flag, "-h" | "--help" | "--version") {
            return false;
        }
        if arg.starts_with("--") && arg.contains('=') {
            i += 1;
            continue;
        }
        if matches!(
            arg,
            "--batch"
                | "--nobatch"
                | "--nosystem_rc"
                | "--nohome_rc"
                | "--noworkspace_rc"
                | "--ignore_all_rc_files"
                | "--client_debug"
                | "--noclient_debug"
                | "--fatal_event_bus_exceptions"
                | "--watchfs"
                | "--nowatchfs"
                | "--quiet"
        ) {
            i += 1;
            continue;
        }
        if matches!(
            arg,
            "--bazelrc"
                | "--blazerc"
                | "--output_base"
                | "--output_user_root"
                | "--max_idle_secs"
                | "--host_jvm_args"
                | "--startup_args"
                | "--connect_timeout_secs"
                | "--local_startup_timeout_secs"
        ) {
            if i + 1 >= args.len() {
                return false;
            }
            i += 2;
            continue;
        }
        return false;
    }
    if !saw_test {
        return false;
    }
    let tail = &args[i..];
    let mut j = 0;
    while j < tail.len() {
        let arg = tail[j];
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if matches!(flag, "-h" | "--help" | "--version" | "--nobuild") {
            return false;
        }
        if flag == "--test_output" {
            let val = match inline {
                Some(v) => Some(v),
                None => {
                    j += 1;
                    tail.get(j).copied()
                }
            };
            if val.is_none_or(|v| v.eq_ignore_ascii_case("streamed")) {
                return false;
            }
        } else if flag == "--test_summary" {
            let val = match inline {
                Some(v) => Some(v),
                None => {
                    j += 1;
                    tail.get(j).copied()
                }
            };
            if val.is_none_or(|v| v.eq_ignore_ascii_case("none")) {
                return false;
            }
        }
        j += 1;
    }
    true
}

/// Whether `args` (after `rails` / `bin/rails`) invoke `rails test` (including
/// `rails test:models`, `rails test:system`, etc.) in display mode. Note `-v`
/// is verbose mode and `-f` is `--fail-fast` in Rails Minitest, so both stay
/// allowed.
pub fn is_rails_test_args(args: &[&str]) -> bool {
    let Some((&sub, tail)) = args.split_first() else {
        return false;
    };
    if sub != "test" && !sub.starts_with("test:") {
        return false;
    }
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "-h" | "--help" | "--version" | "--json" | "--junit" | "--junit-jenkins"
        ) {
            return false;
        }
    }
    true
}

/// Whether `args` (after `rake` / `bin/rake`) invoke a `test` / `test:*` Rake
/// task in display mode, bypassing listing/dry-run/help/machine flags.
pub fn is_rake_test_args(args: &[&str]) -> bool {
    let mut saw_test = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if matches!(
            flag,
            "-h" | "--help"
                | "-V"
                | "--version"
                | "-T"
                | "--tasks"
                | "-D"
                | "--describe"
                | "-P"
                | "--prereqs"
                | "-n"
                | "--dry-run"
                | "-W"
                | "--where"
                | "--json"
                | "--junit"
        ) {
            return false;
        }
        if inline.is_none()
            && matches!(
                arg,
                "-f" | "--rakefile"
                    | "-R"
                    | "--rakelibdir"
                    | "-I"
                    | "--libdir"
                    | "-r"
                    | "--require"
                    | "-C"
                    | "--directory"
                    | "-j"
                    | "--jobs"
                    | "-E"
                    | "--execute-continue"
                    | "-e"
                    | "--execute"
            )
        {
            i += 2;
            continue;
        }
        if !arg.starts_with('-')
            && !arg.contains('=')
            && (arg == "test" || arg.starts_with("test:") || arg.ends_with(":test"))
        {
            saw_test = true;
        }
        i += 1;
    }
    saw_test
}

fn include_path_has_test(val: &str) -> bool {
    val.split([':', ';'])
        .any(|part| matches!(part.trim_end_matches(['/', '\\']), "test" | "./test"))
}

/// Whether `args` (after `ruby`) run Minitest via `-Itest` (or `-I test`,
/// `-Ilib:test`, `-Itest:lib`), bypassing syntax-check/help/version/machine
/// flags.
pub fn is_ruby_minitest_args(args: &[&str]) -> bool {
    let mut has_itest = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "-h" | "--help" | "--version" | "-c" | "--dump" | "--json" | "--junit"
        ) {
            return false;
        }
        if arg == "-I" {
            let Some(&val) = args.get(i + 1) else {
                return false;
            };
            if include_path_has_test(val) {
                has_itest = true;
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-I")
            && !val.is_empty()
        {
            if include_path_has_test(val) {
                has_itest = true;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    has_itest
}

/// Whether `args` (after `zig`) invoke `zig test` or `zig build ... test ...`
/// in display mode, bypassing `--help`/`-h`, `--watch`, `--listen`,
/// `--list-steps`, and `--test-no-exec`.
pub fn is_zig_test_args(args: &[&str]) -> bool {
    match args {
        ["test", tail @ ..] => {
            for &arg in tail.iter().take_while(|&&a| a != "--") {
                let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
                if matches!(
                    flag,
                    "-h" | "--help" | "--watch" | "--listen" | "--test-no-exec" | "-fno-emit-bin"
                ) {
                    return false;
                }
            }
            true
        }
        ["build", tail @ ..] => {
            let mut saw_test = false;
            let mut i = 0;
            while i < tail.len() {
                let arg = tail[i];
                if arg == "--" {
                    break;
                }
                let (flag, inline) = arg
                    .split_once('=')
                    .map_or((arg, None), |(f, v)| (f, Some(v)));
                if matches!(
                    flag,
                    "-h" | "--help" | "--watch" | "--list-steps" | "-l" | "--listen"
                ) {
                    return false;
                }
                if inline.is_none()
                    && matches!(
                        arg,
                        "--summary"
                            | "--color"
                            | "-p"
                            | "--prefix"
                            | "--prefix-lib-dir"
                            | "--prefix-exe-dir"
                            | "--prefix-include-dir"
                            | "--sysroot"
                            | "--search-prefix"
                            | "--cache-dir"
                            | "--global-cache-dir"
                            | "--zig-lib-dir"
                            | "--build-file"
                            | "-j"
                            | "--maxrss"
                            | "--debounce"
                            | "--libc"
                    )
                {
                    i += 2;
                    continue;
                }
                if !arg.starts_with('-') && arg == "test" {
                    saw_test = true;
                }
                i += 1;
            }
            saw_test
        }
        _ => false,
    }
}

fn is_mocha_display_reporter(val: &str) -> bool {
    matches!(
        val.to_ascii_lowercase().as_str(),
        "spec" | "dot" | "nyan" | "min" | "list"
    )
}

/// Whether `args` (after `mocha`) use a human-readable display reporter
/// (`spec`, `dot`, `nyan`, `min`, `list`, or default), strictly bypassing
/// machine reporters (`json`, `json-stream`, `xunit`, `tap`, `markdown`,
/// `landing`, etc.), watch mode, help/version, list/dry-run, and debugger
/// options.
pub fn is_mocha_display_args(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        if arg == "inspect" {
            return false;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if MOCHA_EXCEPT.contains(&flag) {
            return false;
        }
        if matches!(flag, "-R" | "--reporter") {
            let val = match inline {
                Some(v) => Some(v),
                None => {
                    i += 1;
                    args.get(i).copied()
                }
            };
            if !val.is_some_and(is_mocha_display_reporter) {
                return false;
            }
            i += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-R")
            && !val.is_empty()
        {
            if !is_mocha_display_reporter(val) {
                return false;
            }
            i += 1;
            continue;
        }
        if inline.is_none()
            && matches!(
                arg,
                "-g" | "--grep"
                    | "-f"
                    | "--fgrep"
                    | "-t"
                    | "--timeout"
                    | "-s"
                    | "--slow"
                    | "-r"
                    | "--require"
                    | "-u"
                    | "--ui"
                    | "-O"
                    | "--reporter-option"
                    | "--reporter-options"
                    | "-n"
                    | "--node-option"
                    | "-j"
                    | "--jobs"
                    | "--config"
                    | "--spec"
                    | "--file"
                    | "--extension"
                    | "--exclude"
                    | "--retries"
                    | "--package"
            )
        {
            i += 2;
            continue;
        }
        if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| s.len() > 1 && !s.starts_with('-'))
        {
            for (idx, ch) in cluster.char_indices() {
                match ch {
                    'w' | 'h' | 'V' => return false,
                    'R' => {
                        let rest = &cluster[idx + 1..];
                        let val = if !rest.is_empty() {
                            Some(rest)
                        } else {
                            i += 1;
                            args.get(i).copied()
                        };
                        if !val.is_some_and(is_mocha_display_reporter) {
                            return false;
                        }
                        break;
                    }
                    'g' | 'f' | 't' | 's' | 'r' | 'u' | 'O' | 'n' | 'j' => {
                        if cluster[idx + 1..].is_empty() {
                            i += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        i += 1;
    }
    true
}

/// Whether `args` (after `yarn`, optionally with workspace/cwd flags) invoke
/// `yarn mocha` in display mode.
pub fn is_yarn_mocha_args(args: &[&str]) -> bool {
    matches!(
        crate::filters::js_workspace_args("yarn", args),
        Some(["mocha", tail @ ..]) if is_mocha_display_args(tail)
    )
}

/// Whether `args` (after `trivy`) invoke `trivy fs`, `trivy config`, or
/// `trivy repo` in default human-readable table mode, rejecting machine formats
/// (`-f json`, `--format sarif`, `cyclonedx`, `spdx`, `spdx-json`, `template`,
/// `github`, `cosign-vuln`, etc.), `-o`/`--output`, `-t`/`--template`, quiet
/// mode, and help/version flags.
pub fn is_trivy_display_args(args: &[&str]) -> bool {
    let tail = match args {
        ["fs" | "config" | "repo", rest @ ..] => rest,
        _ => return false,
    };
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i];
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if TRIVY_EXCEPT.contains(&flag)
            || matches!(flag, "--json" | "--sarif")
            || (arg.starts_with("-o") && arg.len() > 2 && !arg.starts_with("--"))
            || (arg.starts_with("-t") && arg.len() > 2 && !arg.starts_with("--"))
        {
            return false;
        }
        if matches!(flag, "-f" | "--format") {
            let val = match inline {
                Some(v) => Some(v),
                None => {
                    i += 1;
                    tail.get(i).copied()
                }
            };
            if !val.is_some_and(|v| v.eq_ignore_ascii_case("table")) {
                return false;
            }
            i += 1;
            continue;
        }
        if let Some(attached) = arg.strip_prefix("-f")
            && !attached.is_empty()
            && !arg.starts_with("--")
        {
            if !attached.eq_ignore_ascii_case("table") {
                return false;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    true
}

/// Whether `args` (after `checkov`) run in CLI display mode, allowing default
/// output or `-o cli` / `--output=cli` while rejecting machine formats (`json`,
/// `sarif`, `junitxml`, `csv`, `github_failed_only`, `gitlab_sast`, `cyclonedx`,
/// `spdx`, etc.), `--output-file-path`, `--create-baseline`, `-l`/`--list`, and
/// help/version flags.
pub fn is_checkov_display_args(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if CHECKOV_EXCEPT.contains(&flag) || matches!(flag, "--json" | "--sarif") {
            return false;
        }
        if matches!(flag, "-o" | "--output") {
            let val = match inline {
                Some(v) => Some(v),
                None => {
                    i += 1;
                    args.get(i).copied()
                }
            };
            if !val.is_some_and(|v| v.eq_ignore_ascii_case("cli")) {
                return false;
            }
            i += 1;
            continue;
        }
        if let Some(attached) = arg.strip_prefix("-o")
            && !attached.is_empty()
            && !arg.starts_with("--")
        {
            if !attached.eq_ignore_ascii_case("cli") {
                return false;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    true
}

fn is_detekt_machine_report(spec: &str) -> bool {
    let kind = spec.split_once(':').map_or(spec, |(k, _)| k);
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "xml" | "sarif" | "html" | "md" | "json"
    )
}

/// Whether `args` (after `detekt`) run a read-only console analysis, rejecting
/// `--auto-correct`/`-ac`, `--create-baseline`, `--generate-config`,
/// `--print-ast`, help/version, and machine `-r`/`--report` (`xml`/`sarif`/
/// `html`/`md`) outputs.
pub fn is_detekt_display_args(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if DETEKT_EXCEPT.contains(&flag) || matches!(flag, "--json" | "--xml" | "--sarif") {
            return false;
        }
        if matches!(flag, "-r" | "--report") {
            let val = match inline {
                Some(v) => Some(v),
                None => {
                    i += 1;
                    args.get(i).copied()
                }
            };
            if val.is_none_or(is_detekt_machine_report) {
                return false;
            }
            i += 1;
            continue;
        }
        if let Some(attached) = arg.strip_prefix("-r")
            && !attached.is_empty()
            && !arg.starts_with("--")
        {
            if is_detekt_machine_report(attached) {
                return false;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    true
}

/// Whether `args` (after `gitleaks`) invoke `gitleaks detect` or
/// `gitleaks protect` in display mode (keeping `-v`/`--verbose` and `--redact`
/// allowed while rejecting `-f`/`--report-format` json/csv/sarif/junit,
/// `-r`/`--report-path`, and help).
pub fn is_gitleaks_display_args(args: &[&str]) -> bool {
    let tail = match args {
        ["detect" | "protect", rest @ ..] => rest,
        _ => return false,
    };
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if GITLEAKS_EXCEPT.contains(&flag)
            || matches!(flag, "--json" | "--sarif")
            || (arg.starts_with("-f") && arg.len() > 2 && !arg.starts_with("--"))
            || (arg.starts_with("-r") && arg.len() > 2 && !arg.starts_with("--"))
        {
            return false;
        }
    }
    true
}

/// Whether `args` (after `pip-audit`) run a read-only display audit without
/// `--fix`, `-f`/`--format`, `-o`/`--output`, `--json`, or help/version flags
/// (including attached `-fjson` / `-oreport.json` short options).
pub fn is_pip_audit_display_args(args: &[&str]) -> bool {
    for &arg in args.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if PIP_AUDIT_EXCEPT.contains(&flag)
            || (!arg.starts_with("--")
                && ((arg.starts_with("-f") && arg.len() > 2)
                    || (arg.starts_with("-o") && arg.len() > 2)))
        {
            return false;
        }
    }
    true
}

/// Whether `args` (after `bundle-audit`/`bundler-audit` or `bundle audit`)
/// run a read-only display audit without `update`/`stats`/`version`/`help`,
/// `-u`/`--update`, `-F`/`-f`/`--format`, `-o`/`--output`, `--json`, or
/// help/version flags.
pub fn is_bundle_audit_display_args(args: &[&str]) -> bool {
    let tail = match args {
        ["check", rest @ ..] => rest,
        [sub, ..] if matches!(*sub, "update" | "stats" | "version" | "help") => return false,
        rest => rest,
    };
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if BUNDLE_AUDIT_EXCEPT.contains(&flag) {
            return false;
        }
        if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
            && cluster
                .chars()
                .any(|c| matches!(c, 'u' | 'F' | 'f' | 'o' | 'h' | 'V'))
        {
            return false;
        }
    }
    true
}

/// Whether `args` (after `helm`) run display-oriented `helm history` or
/// `helm status`, strictly gating out `-o`/`--output` (including attached
/// `-ojson`/`-oyaml`), `--json`, `--yaml`, `--debug`, and help flags.
pub fn is_helm_display_args(args: &[&str]) -> bool {
    for &arg in args.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if HELM_DISPLAY_EXCEPT.contains(&flag)
            || (arg.starts_with("-o") && arg.len() > 2 && !arg.starts_with("--"))
        {
            return false;
        }
    }
    true
}

/// Whether `args` (after `helm`) run display-oriented `helm diff
/// upgrade|release|revision|rollback`, strictly gating out `-o`/`--output`
/// (including attached `-ojson`/`-osimple`), `--output-template`, `--json`,
/// `--debug`, `--show-secrets`, `--suppress-secrets=false`, help, and version.
pub fn is_helm_diff_display_args(mut args: &[&str]) -> bool {
    while let Some((&arg, tail)) = args.split_first() {
        if ["--namespace", "-n", "--kube-context"].contains(&arg)
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            args = &tail[1..];
        } else if arg.starts_with("--namespace=") || arg.starts_with("--kube-context=") {
            args = tail;
        } else {
            break;
        }
    }
    let [
        "diff",
        "upgrade" | "release" | "revision" | "rollback",
        tail @ ..,
    ] = args
    else {
        return false;
    };
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if HELM_DIFF_EXCEPT.contains(&flag)
            || arg.eq_ignore_ascii_case("--suppress-secrets=false")
            || arg.eq_ignore_ascii_case("--suppress-secrets=0")
            || (arg.starts_with("-o") && arg.len() > 2 && !arg.starts_with("--"))
        {
            return false;
        }
        if let Some(short) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            for ch in short.chars() {
                if matches!(ch, 'o' | 'h') {
                    return false;
                }
                if matches!(ch, 'C' | 'f' | 'n') {
                    break;
                }
            }
        }
    }
    true
}

/// Whether `args` (after `docker-compose` / `podman-compose`) invoke `ps` in
/// display mode without `--format`, `-q`/`--quiet`, `--services`, `--json`,
/// or help/version flags.
fn is_compose_ps_display_args(args: &[&str]) -> bool {
    let Some(["ps", tail @ ..]) = crate::filters::compose_subcommand(args) else {
        return false;
    };
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if COMPOSE_PS_EXCEPT.contains(&flag) {
            return false;
        }
        if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
            && cluster.chars().any(|c| matches!(c, 'q' | 'h' | 'V'))
        {
            return false;
        }
    }
    true
}

/// Whether `args` (after `az`) invoke a display-oriented `az ... list`
/// command, rejecting `--output`, `--query`, `--debug`, `--verbose`, `--json`,
/// help, and any `-o` value other than `table` (including `-o json`, `-o yaml`,
/// `-ojson`, and missing `-o` values).
pub fn is_az_list_display_args(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if AZ_LIST_EXCEPT.contains(&flag) {
            return false;
        }
        if flag == "-o" {
            let val = match inline {
                Some(v) => Some(v),
                None => {
                    i += 1;
                    args.get(i).copied()
                }
            };
            if !val.is_some_and(|v| v.eq_ignore_ascii_case("table")) {
                return false;
            }
            i += 1;
            continue;
        }
        if let Some(attached) = arg.strip_prefix("-o")
            && !attached.is_empty()
            && !arg.starts_with("--")
        {
            if !attached.eq_ignore_ascii_case("table") {
                return false;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    true
}

/// Whether `args` (after `cargo`) invoke display-oriented `cargo audit`,
/// rejecting `fix`/`fetch`/`bin`, `--fix`, `--json`, `-f`/`--file` (including
/// attached `-fCargo.lock`), and help/version flags.
pub fn is_cargo_audit_display_args(args: &[&str]) -> bool {
    let ["audit", tail @ ..] = crate::filters::cargo_args(args) else {
        return false;
    };
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if CARGO_AUDIT_EXCEPT.contains(&flag) {
            return false;
        }
        if let Some(short) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            for ch in short.chars() {
                if matches!(ch, 'f' | 'h' | 'V') {
                    return false;
                }
                if matches!(ch, 'd' | 'c' | 'i' | 't') {
                    break;
                }
            }
        }
    }
    true
}

/// Whether `args` (after `kubectl` / `oc`) invoke display-oriented `events` or
/// `get ev|event|events`, rejecting `-o`/`--output` (including attached
/// `-ojson`/`-oyaml`), `-w`/`--watch`/`--watch-only`, `--raw`, `--json`,
/// `--yaml`, `--no-headers`, help, and short clusters containing `o`/`w`/`h`.
pub fn is_kubectl_events_display_args(mut args: &[&str]) -> bool {
    while let Some((&arg, tail)) = args.split_first() {
        if ["--namespace", "-n", "--context"].contains(&arg)
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            args = &tail[1..];
        } else if arg.starts_with("--namespace=") || arg.starts_with("--context=") {
            args = tail;
        } else {
            break;
        }
    }
    let tail = match args {
        ["events", rest @ ..] | ["get", "ev" | "event" | "events", rest @ ..] => rest,
        _ => return false,
    };
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if KUBECTL_EVENTS_EXCEPT.contains(&flag) {
            return false;
        }
        if let Some(short) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            for ch in short.chars() {
                if matches!(ch, 'o' | 'w' | 'h') {
                    return false;
                }
                if matches!(ch, 'n' | 'l' | 'v' | 'f') {
                    break;
                }
            }
        }
    }
    true
}

/// Whether `args` (after `gh`) invoke display-oriented `pr|issue|run list|ls`,
/// rejecting `--json`, `--jq`, `-q`, `--template`, `-t`, `--web`, `-w`, help,
/// and attached/clustered forms (`-q.id`, `-t{{.}}`, `-Aw`).
pub fn is_gh_list_display_args(mut args: &[&str]) -> bool {
    while let Some((&arg, tail)) = args.split_first() {
        if ["-R", "--repo", "--hostname"].contains(&arg)
            && tail.first().is_some_and(|v| !v.starts_with('-'))
        {
            args = &tail[1..];
        } else if arg.starts_with("--repo=") || arg.starts_with("--hostname=") {
            args = tail;
        } else {
            break;
        }
    }
    let ["pr" | "issue" | "run", "list" | "ls", tail @ ..] = args else {
        return false;
    };
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if GH_LIST_EXCEPT.contains(&flag) {
            return false;
        }
        if let Some(short) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            for ch in short.chars() {
                if matches!(ch, 'q' | 't' | 'w' | 'h') {
                    return false;
                }
                if matches!(
                    ch,
                    'R' | 'L'
                        | 'B'
                        | 'H'
                        | 'A'
                        | 'a'
                        | 'l'
                        | 's'
                        | 'S'
                        | 'm'
                        | 'b'
                        | 'e'
                        | 'u'
                        | 'c'
                ) {
                    break;
                }
            }
        }
    }
    true
}

/// Whether the hooks route this command for its preview alone.
pub fn listed(words: &[&str]) -> bool {
    longest(ROUTED, words).is_some() || container_stats_oneshot(words) || deptree_conditional(words)
}

/// Whether the hooks may route this invocation: a listed command with none of
/// the options that keep it as written.
pub fn routes(words: &[&str]) -> bool {
    let Some(unwrapped) = crate::wrappers::hook_effective(words) else {
        return false;
    };
    let refs: Vec<&str> = unwrapped.iter().map(String::as_str).collect();
    let tool = crate::filters::unwrap_tool(&refs);
    if container_stats_oneshot(tool) || deptree_conditional(tool) {
        return true;
    }
    longest_entry(ROUTED, tool).is_some_and(|(command, except)| {
        if tool
            .iter()
            .any(|word| except.contains(&word.split_once('=').map_or(*word, |(flag, _)| flag)))
        {
            return false;
        }
        match *command {
            ["bazel", "test"] => is_bazel_test_args(&tool[1..]),
            ["rails", "test"] => is_rails_test_args(&tool[1..]),
            ["rake", "test"] => is_rake_test_args(&tool[1..]),
            ["zig", "test"] => is_zig_test_args(&tool[1..]),
            ["mocha"] => is_mocha_display_args(&tool[1..]),
            ["yarn", "mocha"] => is_yarn_mocha_args(&tool[1..]),
            ["trivy", "fs" | "config" | "repo"] => is_trivy_display_args(&tool[1..]),
            ["checkov"] => is_checkov_display_args(&tool[1..]),
            ["detekt"] => is_detekt_display_args(&tool[1..]),
            ["gitleaks", "detect" | "protect"] => is_gitleaks_display_args(&tool[1..]),
            ["pip-audit"] => is_pip_audit_display_args(&tool[1..]),
            ["bundle-audit" | "bundler-audit"] => is_bundle_audit_display_args(&tool[1..]),
            ["bundle" | "bundler", "audit"] => is_bundle_audit_display_args(&tool[2..]),
            ["helm", "history" | "status"] => is_helm_display_args(&tool[1..]),
            [
                "helm",
                "diff",
                "upgrade" | "release" | "revision" | "rollback",
            ] => is_helm_diff_display_args(&tool[1..]),
            ["docker-compose" | "podman-compose", "ps"] => is_compose_ps_display_args(&tool[1..]),
            ["az", "webapp" | "containerapp", "list"] => is_az_list_display_args(&tool[1..]),
            ["cargo", "audit"] => is_cargo_audit_display_args(&tool[1..]),
            ["kubectl" | "oc", "events"] | ["kubectl" | "oc", "get", "ev" | "event" | "events"] => {
                is_kubectl_events_display_args(&tool[1..])
            }
            ["kubectl" | "oc", "get", ..] => !tool[1..]
                .iter()
                .take_while(|&&a| a != "--")
                .any(|a| a.starts_with("-o") && a.len() > 2 && !a.starts_with("--")),
            ["gh", "pr" | "issue" | "run", "list" | "ls"] => is_gh_list_display_args(&tool[1..]),
            ["kubectl" | "oc", "rollout", "history"] => !tool[1..]
                .iter()
                .take_while(|&&a| a != "--")
                .any(|a| a.starts_with("-o") && a.len() > 2 && !a.starts_with("--")),
            _ => true,
        }
    })
}

/// The progress lines this command's preview leaves out.
pub fn progress(words: &[&str]) -> Option<&'static str> {
    progress_match(words).map(|(_, pattern)| pattern)
}

/// The matching built-in progress rule's canonical command prefix and omit regex.
pub fn progress_match(words: &[&str]) -> Option<(&'static [&'static str], &'static str)> {
    longest_entry(PROGRESS, words).map(|(command, pattern)| (*command, *pattern))
}

/// All built-in progress filter rules (`(command prefix, omit regex)`).
pub fn progress_rules() -> &'static [(&'static [&'static str], &'static str)] {
    PROGRESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{Selection, approvable, legacy_hook, profile};
    use std::ffi::OsString;

    #[test]
    fn every_listed_command_is_routed_and_never_approved_for_the_client() {
        for (command, except) in ROUTED {
            let line = command.join(" ");
            assert!(routes(command), "{line}");
            assert!(!approvable(command), "{line} runs without asking");
            // A command with a report or rules of its own stays out of this list.
            assert!(
                !legacy_hook(command) && profile(command).is_none(),
                "{line}"
            );
            for option in *except {
                let mut words = command.to_vec();
                words.push(option);
                assert!(!routes(&words), "{line} {option}");
            }
        }
        let mut sorted: Vec<_> = ROUTED.iter().map(|(command, _)| command).collect();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), ROUTED.len(), "a command is listed twice");
    }

    #[test]
    fn commands_that_change_remote_state_or_print_secrets_stay_unrouted() {
        for line in [
            "terraform apply",
            "terraform destroy",
            "pulumi up",
            "pulumi stack rm dev",
            "kubectl apply -f x.yaml",
            "kubectl delete pod web",
            "helm install web ./chart",
            "docker run alpine",
            "docker exec web env",
            "docker compose up",
            "docker compose logs -f",
            "journalctl --follow",
            "prisma migrate deploy",
            "npm run dev",
            "npm publish",
            "sbt run",
            "just deploy",
            "mvnd deploy",
            "nx run-many --target=deploy",
            "docker build --push .",
            "podman build --push .",
            "podman run alpine",
            "podman logs -f web",
            "pio run -t upload",
            "helm template web ./chart",
            "deno run main.ts",
            "sops -d secrets.yaml",
            "psql -c select",
            "aws s3 ls",
            "gcloud compute instances list",
            "curl https://example.com",
            "ssh host uptime",
            "env",
            "git push",
            "gh pr merge 1",
            "gh pr view 1 --web",
            "npm audit fix",
            "pnpm audit --fix",
            "cargo audit fix",
            "terraform state rm aws_instance.web",
            "terraform state show aws_instance.web",
            "tofu state pull",
            // Cloud & Kubernetes secret-printing commands must stay as written.
            "aws secretsmanager get-secret-value --secret-id prod/db",
            "aws ssm get-parameter --name /prod/db --with-decryption",
            "aws ssm get-parameters-by-path --path /prod",
            "aws sts get-caller-identity",
            "aws iam list-access-keys",
            "aws kms decrypt --ciphertext-blob abc",
            "gcloud auth print-access-token",
            "gcloud secrets versions access latest --secret=db",
            "az keyvault secret show --vault-name prod --name db",
            "az account get-access-token",
            "kubectl get secret db-creds",
            "helm get values web",
            "helm get all web",
        ] {
            let words: Vec<&str> = line.split(' ').collect();
            assert!(!routes(&words), "{line}");
        }
    }

    #[test]
    fn a_package_runner_or_a_path_selects_the_same_command() {
        for line in [
            "npx prettier --check .",
            "pnpm exec biome format .",
            "bundle exec rspec",
            "poetry run sqlfluff lint .",
            "vendor/bin/phpunit",
            "./vendor/bin/pest",
            "bin/rails test",
            "python3 -m pip install -r requirements.txt",
            "python3 -m unittest discover -s tests",
            "python -m unittest tests/test_app.py",
            "poetry run python -m unittest",
            "python3 -m black --check src",
            "bun run typecheck",
            "bazel build //...",
            "bazel test //pkg:all",
            "zig build",
            "zig test src/main.zig",
            "podman build -t app .",
            "podman images",
            "podman image ls",
            "gofmt -l .",
            "shfmt -d scripts/",
            "rustfmt --check src/main.rs",
            // Rust toolchain selector + known commands.
            "cargo +nightly audit",
            "cargo +nightly fmt",
            "cargo +1.91 outdated",
            // JS/TS monorepo workspace flags + known commands.
            "pnpm -F web build",
            "pnpm --filter @acme/web lint",
            "pnpm -r typecheck",
            "pnpm -r check",
            "pnpm -C packages/web audit",
            "pnpm --dir apps/api outdated",
            "pnpm -F web list",
            "pnpm -F web ls",
            "npm -w web run build",
            "npm --workspace @acme/web run lint",
            "npm --workspaces run typecheck",
            "npm --prefix packages/api audit",
            "npm -w web outdated",
            "npm -w web ls",
            "npm --prefix packages/api list",
            "yarn --cwd packages/web build",
            "yarn workspace web lint",
            "yarn workspace web audit",
            "yarn --cwd apps/web outdated",
            "yarn workspace web list",
            // Docker compose global flags + build.
            "docker compose -f docker-compose.yml -p myproj build",
            "docker compose --file compose.prod.yml --profile web build",
            "docker compose --project-directory deploy --env-file .env.local build",
            // Wave-6 read-only build/deptree/linter/diff commands.
            "docker buildx build .",
            "npm ls",
            "npm list --depth=0",
            "yarn list",
            "pipdeptree",
            "go mod graph",
            "mvn dependency:tree",
            "./mvnw dependency:tree",
            "gradle dependencies",
            "./gradlew dependencies",
            "clang-tidy src/main.cpp",
            "cppcheck src/",
            "ktlint src/",
            "stylelint src/",
            "pnpm -F web exec stylelint src/",
            "pnpm -F web exec ktlint src/",
            "actionlint",
            "mix credo --strict",
            "kubectl diff -f k8s.yaml",
            "kubectl -n prod diff -f k8s.yaml",
            "oc diff -f k8s.yaml",
            "oc --context staging diff -f k8s.yaml",
            // Safe read-only cloud display listings.
            "gcloud run services list",
            "gcloud --project acme-prod run services list",
            "gcloud container clusters list",
            "gcloud --region us-central1 container clusters list",
            "aws cloudformation describe-stack-events --stack-name prod",
            "aws --region us-east-1 cloudformation describe-stack-events --stack-name prod",
        ] {
            let words: Vec<&str> = line.split(' ').collect();
            assert!(routes(&words), "{line}");
        }
        // Unsafe flags, mutating options, machine formats, and escaping paths stay unrouted.
        for rejected in [
            "cargo +nightly audit fix",
            "cargo +../bad audit",
            "pnpm -C /tmp build",
            "pnpm --dir ../outside lint",
            "pnpm -F web audit --fix",
            "npm --prefix /etc run build",
            "npm -w web audit fix",
            "npm -w web run dev",
            "npm ls --json",
            "npm ls --parseable",
            "npm list -p",
            "yarn --cwd /tmp build",
            "yarn --cwd ../outside list",
            "yarn list --json",
            "docker compose -f /tmp/compose.yml build",
            "docker compose --file ../outside.yml build",
            "docker compose --env-file /etc/secrets build",
            "docker compose --env-file ../.env build",
            "docker compose -f compose.yml build --push",
            "docker compose -f compose.yml up",
            "docker buildx build --push .",
            "docker buildx build --output type=local,dest=out .",
            "docker buildx build -o out .",
            "pipdeptree --json",
            "pipdeptree --json-tree",
            "mvn dependency:tree -DoutputFile=deps.txt",
            "gradle dependencies --write-locks",
            "clang-tidy --fix src/main.cpp",
            "clang-tidy --fix-errors src/main.cpp",
            "cppcheck --xml src/",
            "ktlint -F src/",
            "ktlint --format src/",
            "stylelint --fix src/",
            "stylelint --formatter json src/",
            "actionlint -format json",
            "mix credo --format json",
            "gcloud run services list --format json",
            "gcloud run services list --format=yaml",
            "gcloud container clusters list --format json",
            "aws cloudformation describe-stack-events --output json",
            "aws cloudformation describe-stack-events -o json",
            "aws cloudformation describe-stack-events -o yaml",
            "aws cloudformation describe-stack-events --query StackEvents",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
        }
    }

    /// Whether the preview of `command` leaves `line` out.
    fn omitted(command: &str, line: &str) -> bool {
        let args: Vec<OsString> = command.split(' ').map(OsString::from).collect();
        let selection = Selection::for_run(&args, &[]).unwrap();
        selection
            .omit
            .is_some_and(|omit| omit.is_match(line.trim()))
    }

    // These lines are written from each tool's usual output, not captured from a run.
    #[test]
    fn progress_lines_are_left_out_and_results_are_kept() {
        for (command, dropped, kept) in [
            (
                "cargo install ripgrep",
                "   Compiling memchr v2.7.4",
                "   Installed package `ripgrep v14.1.0` (executable `rg`)",
            ),
            (
                "npm install",
                "12 packages are looking for funding",
                "added 120 packages, and audited 121 packages in 3s",
            ),
            (
                "pnpm install",
                "Progress: resolved 412, reused 410, downloaded 2, added 0",
                "Done in 2.1s",
            ),
            (
                "pip install requests",
                "Collecting requests",
                "Successfully installed requests-2.32.3",
            ),
            (
                "python3 -m pip install requests",
                "  Using cached requests-2.32.3-py3-none-any.whl (64 kB)",
                "Installing collected packages: urllib3, idna, requests",
            ),
            (
                "poetry install",
                "  - Installing certifi (2024.8.30)",
                "Installing the current project: demo (0.1.0)",
            ),
            (
                "bundle install",
                "Using rake 13.2.1",
                "Bundle complete! 5 Gemfile dependencies, 31 gems now installed.",
            ),
            (
                "bundle install",
                "Installing nokogiri 1.16.7 (arm64-darwin) with native extensions",
                "Fetching gem metadata from https://rubygems.org/.........",
            ),
            (
                "composer install",
                "  - Installing symfony/console (v7.1.5): Extracting archive",
                "Generating optimized autoload files",
            ),
            (
                "brew install jq",
                "==> Downloading https://ghcr.io/v2/homebrew/core/jq/manifests/1.7.1",
                "==> Summary",
            ),
            (
                "terraform plan",
                "aws_instance.web: Refreshing state... [id=i-0abc]",
                "Plan: 1 to add, 0 to change, 0 to destroy.",
            ),
            (
                "tofu plan",
                "data.aws_ami.base: Read complete after 0s [id=ami-1]",
                "  # aws_instance.web will be created",
            ),
            (
                "terraform init",
                "- Installing hashicorp/aws v5.70.0...",
                "Terraform has been successfully initialized!",
            ),
            (
                "deno test",
                "Download https://deno.land/std@0.224.0/assert/mod.ts",
                "ok | 3 passed | 0 failed (12ms)",
            ),
            (
                "phpunit",
                "...............................................................  63 / 120 ( 52%)",
                "OK (120 tests, 310 assertions)",
            ),
            (
                "ctest",
                " 1/12 Test  #1: parse_empty ......................   Passed    0.01 sec",
                "100% tests passed, 0 tests failed out of 12",
            ),
            (
                "pre-commit run",
                "trim trailing whitespace.................................................Passed",
                "ruff.....................................................................Failed",
            ),
            (
                "sbt test",
                "[info] welcome to sbt 1.10.2 (Eclipse Adoptium Java 21.0.4)",
                "[info] Passed: Total 12, Failed 0, Errors 0, Passed 12",
            ),
            (
                "docker build .",
                "#8 CACHED",
                "#12 naming to docker.io/library/app:latest",
            ),
            (
                "uv sync",
                "Downloading httpx (76.2 KiB)",
                "Installed 14 packages in 28ms",
            ),
            (
                "yarn install",
                "[2/4] Fetching packages...",
                "Done in 3.12s.",
            ),
            (
                "bun install",
                "Resolving dependencies",
                "42 packages installed [180.00ms]",
            ),
            (
                "xcodebuild build",
                "CompileSwift normal arm64 /src/App.swift",
                "** BUILD SUCCEEDED **",
            ),
            (
                "mix compile",
                "Compiling 42 files (.ex)",
                "warning: unused variable x",
            ),
            (
                "next build",
                "Generating static pages (12/40)",
                "Route (app)  Size  First Load JS",
            ),
            (
                "turbo build",
                "web:build: cache hit, replaying logs 8a7b6c",
                "Tasks:    4 successful, 4 total",
            ),
            (
                "git push origin main",
                "Compressing objects: 100% (28/28), done.",
                "   a1b2c3d..e4f5g6h  main -> main",
            ),
            (
                "git pull",
                "remote: Resolving deltas: 100% (18/18), completed with 10 local objects.",
                "Fast-forward",
            ),
            (
                "git fetch origin",
                "Receiving objects: 100% (100/100), 1.23 MiB | 5.00 MiB/s, done.",
                "From github.com:org/repo",
            ),
            (
                "git clone https://example.com/repo.git",
                "Updating files: 100% (50/50), done.",
                "Cloning into 'repo'...",
            ),
        ] {
            assert!(omitted(command, dropped), "{command}: {dropped}");
            assert!(!omitted(command, kept), "{command}: {kept}");
        }
    }

    #[test]
    fn every_progress_rule_compiles_and_matches_no_empty_or_failing_line() {
        let mut sorted: Vec<_> = PROGRESS.iter().map(|(command, _)| command).collect();
        sorted.sort();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            PROGRESS.len(),
            "a progress rule is listed twice"
        );
        for (command, pattern) in PROGRESS {
            // A tool the hooks already routed keeps the preview it had.
            assert!(
                !legacy_hook(command) && profile(command).is_none(),
                "{command:?}"
            );
            let omit = regex::Regex::new(pattern).unwrap();
            assert!(!omit.is_match(""), "{command:?}");
            for line in [
                "error: build failed",
                "FAILED tests/test_app.py::test_x",
                "warning: unused",
            ] {
                assert!(
                    !omit.is_match(line) || crate::filters::diagnostic(line),
                    "{command:?}: {line}"
                );
            }
        }
    }

    #[test]
    fn git_network_progress_drops_unpacking_checkout_and_lfs_while_keeping_refs_pr_and_errors() {
        for command in [
            "git push origin main",
            "git pull origin main",
            "git fetch origin",
            "git clone https://example.com/repo.git",
        ] {
            for dropped in [
                "Unpacking objects: 100% (42/42), 12.3 KiB | 4.1 MiB/s, done.",
                "Unpacking objects:  50% (21/42)",
                "remote: Unpacking objects: 100% (42/42), done.",
                "Checking out files: 100% (120/120), done.",
                "Checking out files:  33% (40/120)",
                "Filtering content: 100% (3/3), 45.20 MiB | 12.10 MiB/s, done.",
                "Filtering content:  67% (2/3), 30.00 MiB | 10.00 MiB/s",
                "remote: Total 10 (delta 3), reused 0 (delta 0), pack-reused 0",
                "remote: Compressing objects: 100% (5/5), done.",
                "remote: Counting objects: 100% (10/10), done.",
                "remote: Enumerating objects: 10, done.",
            ] {
                assert!(
                    omitted(command, dropped),
                    "{command} should drop: {dropped}"
                );
            }
            for kept in [
                "From github.com:org/repo",
                "To github.com:org/repo.git",
                " * [new branch]      feat/filters -> origin/feat/filters",
                "   a1b2c3d..e4f5g6h  main -> main",
                "error: failed to push some refs to 'github.com:org/repo.git'",
                "fatal: could not read from remote repository.",
                "remote: Create a pull request for 'feat/filters' on GitHub by visiting:",
                "remote:   https://github.com/org/repo/pull/new/feat/filters",
                "Unpacking objects: failed to read packfile",
            ] {
                assert!(!omitted(command, kept), "{command} must keep: {kept}");
            }
        }
    }

    #[test]
    fn modern_package_and_toolchain_progress_rules_drop_noise_and_keep_results() {
        for (command, dropped, kept) in [
            (
                "cargo fetch --locked",
                "    Updating crates.io index",
                "error: failed to select a version for `foo`",
            ),
            (
                "cargo +nightly fetch",
                "  Downloaded syn v2.0.90 (registry `crates.io`)",
                "warning: unused manifest key: foo",
            ),
            (
                "cargo update",
                "    Locking 12 packages to latest compatible versions",
                "    Updating serde v1.0.214 -> v1.0.215",
            ),
            (
                "cargo update -p serde",
                "    Downloading crates ...",
                "      Adding newcrate v0.1.0",
            ),
            (
                "uv pip sync requirements.txt",
                "Downloading httpx (76.2 KiB)",
                "Installed 14 packages in 28ms",
            ),
            (
                "uv pip sync requirements.txt",
                "Prepared 12 packages in 420ms",
                "Uninstalled 2 packages in 8ms",
            ),
            (
                "pnpm update",
                "Progress: resolved 412, reused 410, downloaded 2, added 2",
                "Done in 1.8s",
            ),
            ("pnpm -F web up", "+++++", "+ react 19.0.0"),
            (
                "go mod download",
                "go: downloading golang.org/x/sync v0.10.0",
                "go: cannot find main module",
            ),
            (
                "go get golang.org/x/sync@latest",
                "go: downloading golang.org/x/sync v0.10.0",
                "go: added golang.org/x/sync v0.10.0",
            ),
            (
                "rustup update",
                "info: downloading component 'rustc'",
                "  stable-aarch64-apple-darwin updated - rustc 1.91.0 (abcd1234 2026-09-30)",
            ),
            (
                "rustup update stable",
                "info: syncing channel updates for 'stable-aarch64-apple-darwin'",
                "  stable-aarch64-apple-darwin unchanged - rustc 1.91.0",
            ),
        ] {
            assert!(
                omitted(command, dropped),
                "{command} should drop: {dropped}"
            );
            assert!(!omitted(command, kept), "{command} must keep: {kept}");
        }

        // Verify `progress_match` exposes canonical prefix + exact regex pattern.
        assert_eq!(
            progress_match(&["git", "push", "origin", "main"]),
            Some((&["git", "push"][..], GIT_NETWORK_PROGRESS))
        );
        assert_eq!(
            progress_match(&["cargo", "+nightly", "fetch", "--locked"]),
            Some((&["cargo", "fetch"][..], CARGO_FETCH_PROGRESS))
        );
        assert_eq!(
            progress_match(&["pnpm", "-F", "web", "up"]),
            Some((&["pnpm", "up"][..], PNPM_PROGRESS))
        );
        assert_eq!(
            progress_match(&["uv", "pip", "sync", "requirements.txt"]),
            Some((&["uv", "pip", "sync"][..], UV_PROGRESS))
        );
        assert_eq!(progress_match(&["echo", "hello"]), None);
    }

    #[test]
    fn a_rule_from_the_project_settings_replaces_the_built_in_one() {
        let args: Vec<OsString> = ["pip", "install", "x"].iter().map(OsString::from).collect();
        assert!(Selection::for_run(&args, &[]).unwrap().built_in);
        let rules = [crate::filters::Rule {
            command: vec!["pip".into()],
            omit: Some("^Looking in indexes".into()),
            ..Default::default()
        }];
        let selection = Selection::for_run(&args, &rules).unwrap();
        assert!(!selection.built_in);
        let omit = selection.omit.unwrap();
        assert!(omit.is_match("Looking in indexes: https://pypi.org/simple"));
        assert!(!omit.is_match("Collecting x"));
    }

    #[test]
    fn terragrunt_routing_allows_safe_reads_and_rejects_mutating_or_secret_commands() {
        for allowed in [
            "terragrunt plan",
            "terragrunt plan -out=tfplan",
            "terragrunt run-all plan",
            "terragrunt run-all plan --terragrunt-non-interactive",
            "terragrunt validate",
            "terragrunt hclfmt --terragrunt-check",
            "terragrunt hclfmt",
            "terragrunt state list",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
        }

        for rejected in [
            "terragrunt plan -json",
            "terragrunt plan --json",
            "terragrunt run-all plan -json",
            "terragrunt run-all plan --json",
            "terragrunt validate -json",
            "terragrunt validate --json",
            "terragrunt apply",
            "terragrunt apply -auto-approve",
            "terragrunt run-all apply",
            "terragrunt destroy",
            "terragrunt run-all destroy",
            "terragrunt output",
            "terragrunt run-all output",
            "terragrunt state show aws_instance.web",
            "terragrunt state pull",
            "terragrunt state rm aws_instance.web",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must not route: {rejected}");
        }

        for cmd in ["terragrunt plan", "terragrunt run-all plan"] {
            assert!(
                omitted(cmd, "aws_instance.web: Refreshing state... [id=i-0abc]"),
                "{cmd}"
            );
            assert!(
                !omitted(cmd, "Plan: 1 to add, 0 to change, 0 to destroy."),
                "{cmd}"
            );
        }
    }

    #[test]
    fn dart_and_flutter_routing_allows_display_checks_and_rejects_mutating_or_machine_modes() {
        for allowed in [
            "dart analyze",
            "dart analyze lib/",
            "flutter analyze",
            "flutter analyze --no-pub",
            "dart test",
            "dart test test/calc_test.dart",
            "flutter test",
            "flutter test test/widget_test.dart",
            "dart pub deps",
            "dart pub deps --no-dev",
            "flutter pub deps",
            "flutter pub deps --no-dev",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
        }

        for rejected in [
            "dart analyze --format json",
            "dart analyze --format=machine",
            "dart analyze --write report.txt",
            "dart analyze --machine",
            "dart analyze --watch",
            "flutter analyze -w",
            "flutter analyze --write=out.txt",
            "dart test --machine",
            "dart test --start-paused",
            "dart test --pause-after-load",
            "dart test -r json",
            "flutter test --reporter expanded",
            "dart pub deps --json",
            "dart pub deps --executables",
            "dart pub deps --style compact",
            "dart pub deps -s list",
            "dart pub deps --help",
            "flutter pub deps --json",
            "flutter pub deps -h",
            "dart pub publish",
            "dart pub add http",
            "flutter pub add http",
            "flutter build apk",
            "flutter run",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must not route: {rejected}");
        }
    }

    #[test]
    fn modern_dev_cli_tools_route_safely_and_never_auto_approve() {
        for allowed in [
            "vite build",
            "npx vite build --mode staging",
            "pnpm exec svelte-check --tsconfig ./tsconfig.json",
            "svelte-check",
            "astro build",
            "astro check",
            "nuxt build",
            "tsup src/index.ts --dts",
            "uv tree",
            "uv tree --depth 2",
            "uv pip tree",
            "uv pip freeze",
            "pip-audit",
            "pip-audit -r requirements.txt",
            "uvx pip-audit",
            "kubectl top pods",
            "kubectl -n prod top pods",
            "kubectl top nodes",
            "kubectl rollout status deploy/web",
            "kubectl -n prod rollout status deploy/web",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
        }

        for rejected in [
            "vite build --watch",
            "vite build -w",
            "vite dev",
            "svelte-check --watch",
            "svelte-check --output machine",
            "astro dev",
            "astro check --watch",
            "nuxt dev",
            "tsup --watch",
            "tsup -w",
            "pip-audit --fix",
            "pip-audit -f json",
            "pip-audit --format=json",
            "pip-audit -o report.json",
            "kubectl top pods --watch",
            "kubectl top pods -w",
            "kubectl top pods --no-headers",
            "kubectl top nodes --no-headers",
            "kubectl rollout status deploy/web -w",
            "kubectl rollout status deploy/web --watch",
            "kubectl rollout restart deploy/web",
            "kubectl rollout undo deploy/web",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
        }
    }

    #[test]
    fn security_and_iac_linters_live_in_lint_profile_not_known_routed() {
        // `tflint`, `bandit`, `semgrep`, `helm lint`, and `cargo deny check` carry
        // their own structured `Profile::Lint` compactor, so they stay out of `ROUTED`.
        for cmd in [
            "tflint",
            "bandit -r src",
            "semgrep scan",
            "helm lint ./chart",
            "cargo deny check",
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert!(
                !routes(&words),
                "structured lint profile should stay out of known::ROUTED: {cmd}"
            );
            assert_eq!(
                profile(&words),
                Some(crate::filters::Profile::Lint),
                "{cmd}"
            );
        }
        for rejected in [
            "tflint --init",
            "tflint --fix",
            "bandit -f json -r src",
            "semgrep login",
            "semgrep --autofix src",
            "helm lint --help",
            "cargo deny init",
            "cargo deny fetch",
            "cargo deny repair",
            "cargo deny check --format json",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must not route: {rejected}");
            assert_eq!(profile(&words), None, "must not select profile: {rejected}");
        }
    }

    #[test]
    fn container_stats_oneshot_and_network_volume_inventories_route_safely() {
        for allowed in [
            "docker stats --no-stream",
            "docker stats -a --no-stream",
            "docker stats --all --no-stream web db",
            "docker stats web --no-stream",
            "docker container stats --no-stream",
            "docker container stats --no-stream -a",
            "podman stats --no-stream",
            "podman stats -a --no-stream web",
            "podman container stats --no-stream",
            "timeout 10 docker stats --no-stream",
            "docker network ls",
            "docker network list",
            "docker network ls --filter driver=bridge",
            "docker volume ls",
            "docker volume list",
            "docker volume ls -f dangling=true",
            "podman network ls",
            "podman network list",
            "podman volume ls",
            "podman volume list",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
            assert!(
                !legacy_hook(&words) && profile(&words).is_none(),
                "must not duplicate legacy_hook or profile: {allowed}"
            );
        }

        for rejected in [
            // Streaming `stats` without `--no-stream` must stay unrouted.
            "docker stats",
            "docker stats -a",
            "docker stats web",
            "docker container stats",
            "podman stats",
            "podman stats -a",
            "podman container stats",
            "docker stats -- --no-stream",
            // Machine/custom formats, `--no-trunc`, `--help`, and unknown options stay unrouted.
            "docker stats --no-stream --format json",
            "docker stats --no-stream --format={{.Name}}",
            "docker stats --no-stream --no-trunc",
            "docker stats --no-stream --help",
            "docker stats --no-stream -h",
            "docker stats --no-stream=false",
            "docker --host tcp://remote:2375 stats --no-stream",
            "podman stats --no-stream --format json",
            "podman stats --no-stream --no-trunc",
            "podman stats --no-stream --help",
            "podman stats --no-stream --no-reset",
            "podman stats --no-stream -i 2",
            // Machine formats, quiet flags, help, and mutating subcommands on network/volume stay unrouted.
            "docker network ls --format json",
            "docker network ls --format={{.Name}}",
            "docker network ls -q",
            "docker network ls --quiet",
            "docker network ls --help",
            "docker network ls -h",
            "docker network list -q",
            "docker network create mynet",
            "docker network rm mynet",
            "docker network prune",
            "docker network inspect mynet",
            "docker volume ls --format json",
            "docker volume ls -q",
            "docker volume ls --quiet",
            "docker volume ls --help",
            "docker volume list --format={{.Name}}",
            "docker volume create myvol",
            "docker volume rm myvol",
            "docker volume prune",
            "docker volume inspect myvol",
            "podman network ls --format json",
            "podman network ls -q",
            "podman network ls --quiet",
            "podman network ls --noheading",
            "podman network ls --help",
            "podman network rm mynet",
            "podman volume ls --format json",
            "podman volume ls -q",
            "podman volume ls --quiet",
            "podman volume ls --noheading",
            "podman volume ls --help",
            "podman volume prune",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
        }

        // `git worktree list` and `git submodule status` belong in `filters::legacy_hook`,
        // not `known::ROUTED`.
        for git_cmd in ["git worktree list", "git submodule status"] {
            let words: Vec<&str> = git_cmd.split(' ').collect();
            assert!(!routes(&words), "must stay out of known::ROUTED: {git_cmd}");
            assert!(legacy_hook(&words), "expected legacy_hook: {git_cmd}");
        }
    }

    #[test]
    fn kubectl_and_oc_rollout_status_fold_waiting_lines_and_keep_results_and_errors() {
        for command in [
            "kubectl rollout status deploy/api",
            "kubectl -n prod rollout status deployment/api",
            "oc rollout status deploy/api",
            "oc --context staging -n prod rollout status ds/fluentd",
        ] {
            for dropped in [
                "Waiting for deployment \"api\" rollout to finish: 1 of 5 updated replicas are available...",
                "Waiting for deployment \"api\" rollout to finish: 2 out of 5 new replicas have been updated...",
                "Waiting for deployment \"api\" rollout to finish: 2 old replicas are pending termination...",
                "Waiting for deployment spec update to be observed...",
                "Waiting for rollout to finish: 2 old replicas are pending termination...",
                "Waiting for daemon set \"fluentd\" rollout to finish: 3 out of 10 new pods have been updated...",
                "Waiting for daemon set spec update to be observed...",
                "Waiting for statefulset rolling update to complete 2 pods at revision db-6f9c...",
                "Waiting for partitioned roll out to finish: 2 out of 5 new pods have been updated...",
                "Waiting for 1 pods to be ready...",
            ] {
                assert!(
                    omitted(command, dropped),
                    "{command} should drop: {dropped}"
                );
            }
            for kept in [
                "deployment \"api\" successfully rolled out",
                "daemon set \"fluentd\" successfully rolled out",
                "statefulset rolling update complete 5 pods at revision db-6f9c...",
                "partitioned roll out complete: 5 new pods have been updated...",
                "error: deployment \"api\" exceeded its progress deadline",
                "error: timed out waiting for the condition",
                "Error from server (NotFound): deployments.apps \"api\" not found",
            ] {
                assert!(!omitted(command, kept), "{command} must keep: {kept}");
            }
        }

        assert_eq!(
            progress_match(&["kubectl", "-n", "prod", "rollout", "status", "deploy/api"]),
            Some((
                &["kubectl", "rollout", "status"][..],
                KUBECTL_ROLLOUT_PROGRESS
            ))
        );
        assert_eq!(
            progress_match(&["oc", "rollout", "status", "deploy/api"]),
            Some((&["oc", "rollout", "status"][..], KUBECTL_ROLLOUT_PROGRESS))
        );
        assert_eq!(
            progress_match(&["kubectl", "rollout", "restart", "deploy/api"]),
            None
        );
    }

    #[test]
    fn polyglot_deptree_commands_route_safely_and_bypass_machine_or_non_tree_modes() {
        for allowed in [
            "poetry show --tree",
            "poetry show -t",
            "poetry show --tree --no-ansi",
            "poetry --no-ansi show -t fastapi",
            "poetry -C apps/api show --tree",
            "poetry show -nt --only main",
            "composer show --tree",
            "composer show -t",
            "composer show --tree --no-ansi",
            "composer -d packages/web show --tree",
            "composer show -t laravel/framework",
            "mix deps.tree",
            "mix deps.tree --only prod",
            "swift package show-dependencies",
            "swift package --package-path packages/core show-dependencies",
            "dotnet list package",
            "dotnet list package --include-transitive",
            "dotnet list package --vulnerable",
            "dotnet list package --deprecated",
            "dotnet list package --outdated",
            "dotnet list package -f net8.0 --include-transitive",
            "dotnet list MyApp.csproj package --include-transitive",
            "dotnet list src/Api/Api.csproj package --vulnerable",
            "timeout 10 poetry show --tree",
            "timeout 10 dotnet list MyApp.csproj package --outdated",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
            assert!(
                !legacy_hook(&words) && profile(&words).is_none(),
                "must not duplicate legacy_hook or profile: {allowed}"
            );
            assert_eq!(
                deptree_profile(&words),
                Some("deptree"),
                "expected deptree_profile: {allowed}"
            );
        }

        for rejected in [
            // Plain `poetry show` / `composer show` without `--tree`/`-t` must stay unrouted.
            "poetry show",
            "poetry show fastapi",
            "poetry show -- --tree",
            "poetry show --tree --help",
            "poetry show -t -h",
            "poetry show --tree --outdated",
            "poetry show --tree --latest",
            "poetry show --tree --why fastapi",
            "poetry show --tree --json",
            "poetry -C /tmp show --tree",
            "poetry --directory ../outside show --tree",
            "composer show",
            "composer show laravel/framework",
            "composer show -- --tree",
            "composer show --tree -f json",
            "composer show --tree --format json",
            "composer show --tree --format=json",
            "composer show -t -fjson",
            "composer show -tfjson",
            "composer show --tree --help",
            "composer show -t -h",
            "composer show --tree --name-only",
            "composer show --tree --outdated",
            "composer -d /tmp show --tree",
            "composer --working-dir ../outside show --tree",
            // `mix deps.tree` machine/help bypasses.
            "mix deps.tree --format dot",
            "mix deps.tree --format=dot",
            "mix deps.tree --help",
            "mix deps.tree -h",
            // `swift package show-dependencies` machine/output/help/escaping-path bypasses.
            "swift package show-dependencies --format json",
            "swift package show-dependencies --format=json",
            "swift package show-dependencies --format dot",
            "swift package show-dependencies --format=dot",
            "swift package show-dependencies --format flatlist",
            "swift package show-dependencies --format=flatlist",
            "swift package show-dependencies -o deps.txt",
            "swift package show-dependencies --output-path deps.txt",
            "swift package show-dependencies --help",
            "swift package show-dependencies -h",
            "swift package --package-path /tmp show-dependencies",
            "swift package --package-path ../outside show-dependencies",
            // `dotnet list [<PROJ>] package` machine/interactive/help/non-package bypasses.
            "dotnet list package --format json",
            "dotnet list package --format=json",
            "dotnet list MyApp.csproj package --format json",
            "dotnet list MyApp.csproj package --format=json",
            "dotnet list package --output-version 1",
            "dotnet list package --interactive",
            "dotnet list package --help",
            "dotnet list package -h",
            "dotnet list package -?",
            "dotnet list MyApp.csproj package --help",
            "dotnet list MyApp.csproj package -h",
            "dotnet list reference",
            "dotnet list MyApp.csproj reference",
            "dotnet list /etc/passwd package",
            "dotnet list ../outside.csproj package",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
        }

        // Verify `deptree_profile` also fails closed on all machine/help/non-tree forms
        // while still recognizing existing deptree tools (and letting `npm ls --json` fall through).
        for profile_rejected in [
            "poetry show",
            "poetry show --tree --help",
            "composer show",
            "composer show --tree -f json",
            "composer show --tree --format=json",
            "mix deps.tree --format dot",
            "swift package show-dependencies --format json",
            "swift package show-dependencies --format dot",
            "swift package show-dependencies --format flatlist",
            "dotnet list package --format json",
            "dotnet list MyApp.csproj package --format=json",
            "dotnet list package --help",
            "npm ls --json",
            "dart pub deps --json",
            "uv tree --outdated",
        ] {
            let words: Vec<&str> = profile_rejected.split(' ').collect();
            assert_eq!(
                deptree_profile(&words),
                None,
                "must not match deptree_profile: {profile_rejected}"
            );
        }
        for existing in [
            "cargo tree",
            "npm ls",
            "pnpm list",
            "yarn list",
            "pipdeptree",
            "uv tree",
            "go mod graph",
            "mvn dependency:tree",
            "gradle dependencies",
            "dart pub deps",
            "flutter pub deps",
        ] {
            let words: Vec<&str> = existing.split(' ').collect();
            assert_eq!(
                deptree_profile(&words),
                Some("deptree"),
                "expected deptree_profile for existing tool: {existing}"
            );
        }
    }

    #[test]
    fn bazel_minitest_zig_and_mocha_routing_and_display_guards() {
        for allowed in [
            "bazel test //...",
            "bazel test --test_output=errors //services/orders:checkout_test",
            "bazel test --build_event_json_file=bep.json //...",
            "rails test",
            "bin/rails test -v test/models/order_test.rb",
            "bundle exec rails test -f",
            "rake test",
            "bundle exec rake test",
            "zig test src/tax.zig",
            "zig build test",
            "zig build test --summary all",
            "mocha",
            "mocha test/orders.test.js",
            "mocha -R spec test/",
            "mocha --reporter=dot test/",
            "mocha --reporter list",
            "mocha -Rnyan",
            "mocha -R min",
            "npx mocha test/",
            "pnpm exec mocha test/",
            "yarn exec mocha test/",
            "yarn mocha test/",
            "yarn workspace web mocha -R spec",
            "./node_modules/.bin/mocha test/",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
            assert!(
                !legacy_hook(&words) && profile(&words).is_none(),
                "must stay in known::ROUTED, not legacy_hook/profile: {allowed}"
            );
        }

        for rejected in [
            "bazel test --help",
            "bazel test -h",
            "bazel test --nobuild //...",
            "bazel test --test_output=streamed //...",
            "bazel test --test_output streamed //...",
            "bazel test --test_summary=none //...",
            "rails test --help",
            "rails test -h",
            "rails test --json",
            "rake test --help",
            "rake test --dry-run",
            "rake test -T",
            "zig test --help",
            "zig test -h",
            "zig test --watch src/tax.zig",
            "zig test --listen=- src/tax.zig",
            "zig test --test-no-exec src/tax.zig",
            "zig build --watch test",
            "mocha -w",
            "mocha --watch",
            "mocha -bw test/",
            "mocha -h",
            "mocha --help",
            "mocha -V",
            "mocha --version",
            "mocha -R json",
            "mocha -Rjson",
            "mocha --reporter=json",
            "mocha --reporter json-stream",
            "mocha --reporter=xunit",
            "mocha -R tap",
            "mocha --reporter markdown",
            "mocha -R landing",
            "mocha -R",
            "mocha --list-reporters",
            "mocha --inspect",
            "yarn mocha -R json",
            "npx mocha --reporter=xunit",
            "pnpm exec mocha --watch",
            "./node_modules/.bin/mocha -R tap",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
        }

        // Direct `is_*` checks for variants not in `ROUTED` (e.g. `ruby -Itest`,
        // `bazel --batch test`, `zig build test` vs plain `zig build`).
        assert!(is_bazel_test_args(&["--batch", "test", "//..."]));
        assert!(!is_bazel_test_args(&["build", "//..."]));
        assert!(is_rails_test_args(&["test:models", "-v"]));
        assert!(is_rake_test_args(&["test:units"]));
        assert!(is_ruby_minitest_args(&["-Itest", "test/order_test.rb"]));
        assert!(is_ruby_minitest_args(&["-Ilib:test", "test/order_test.rb"]));
        assert!(is_ruby_minitest_args(&["-I", "test", "test/order_test.rb"]));
        assert!(!is_ruby_minitest_args(&["script.rb"]));
        assert!(!is_ruby_minitest_args(&[
            "-Itest",
            "-c",
            "test/order_test.rb"
        ]));
        assert!(is_zig_test_args(&[
            "build",
            "-Doptimize=ReleaseSafe",
            "test",
            "--summary",
            "all"
        ]));
        assert!(!is_zig_test_args(&["build"]));
        assert!(!is_zig_test_args(&["build", "--list-steps"]));
    }

    #[test]
    fn wave27_security_lint_and_rollout_history_route_safely_and_gate_machine_formats() {
        for allowed in [
            "trivy fs .",
            "trivy fs --severity HIGH,CRITICAL .",
            "trivy fs -f table .",
            "trivy fs --format=table .",
            "trivy config ./infra",
            "trivy repo https://github.com/org/repo",
            "checkov -d .",
            "checkov -f main.tf",
            "checkov --directory infra/ --compact --quiet",
            "checkov -d . -o cli",
            "checkov -d . --output=cli",
            "detekt",
            "detekt --input src/main/kotlin --config detekt.yml",
            "detekt -i src/ -r txt:build/detekt.txt",
            "gitleaks detect",
            "gitleaks detect -v --source . --redact",
            "gitleaks detect --no-git --verbose",
            "gitleaks protect --staged -v",
            "gitleaks protect --staged --redact",
            "kubectl rollout history deployment/api",
            "kubectl -n prod rollout history deploy/api",
            "oc rollout history deployment/api",
            "oc --context staging -n prod rollout history deploy/api",
            "terraform validate",
            "tofu validate",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
            assert!(
                !legacy_hook(&words) && profile(&words).is_none(),
                "must stay in known::ROUTED, not legacy_hook/profile: {allowed}"
            );
        }

        for rejected in [
            // Trivy machine formats, output files, templates, quiet, and non-listed subcommands.
            "trivy fs -f json .",
            "trivy fs --format json .",
            "trivy fs --format=sarif .",
            "trivy fs -f cyclonedx .",
            "trivy fs --format=spdx .",
            "trivy fs --format spdx-json .",
            "trivy fs --format template .",
            "trivy fs -fjson .",
            "trivy fs -f",
            "trivy fs -o report.txt .",
            "trivy fs --output=report.json .",
            "trivy fs -oreport.txt .",
            "trivy fs -t @contrib/junit.tpl .",
            "trivy fs --template @contrib/junit.tpl .",
            "trivy fs -q .",
            "trivy fs --help",
            "trivy config -f sarif ./infra",
            "trivy repo --format=json https://github.com/org/repo",
            "trivy image alpine:3.20",
            "trivy k8s cluster",
            // Checkov machine formats, file writes, baseline creation, list, help.
            "checkov -d . -o json",
            "checkov -d . --output sarif",
            "checkov -d . --output=junitxml",
            "checkov -d . -o csv",
            "checkov -d . -o github_failed_only",
            "checkov -d . -o cli -o json",
            "checkov -d . -ojson",
            "checkov -d . -o",
            "checkov -d . --output-file-path out/",
            "checkov -d . --create-baseline",
            "checkov -l",
            "checkov --list",
            "checkov --help",
            // Detekt machine reports, mutating auto-correct, baseline/config writes, help.
            "detekt --report xml:build/detekt.xml",
            "detekt -r sarif:build/detekt.sarif",
            "detekt --report=html:build/detekt.html",
            "detekt --report md:build/detekt.md",
            "detekt -rxml:build/detekt.xml",
            "detekt -r",
            "detekt --auto-correct",
            "detekt -ac",
            "detekt --create-baseline",
            "detekt --generate-config",
            "detekt --print-ast",
            "detekt --help",
            "detekt --version",
            // Gitleaks machine report formats & report file paths.
            "gitleaks detect -f json",
            "gitleaks detect --report-format json",
            "gitleaks detect --report-format=sarif",
            "gitleaks detect --report-format csv",
            "gitleaks detect -fjson",
            "gitleaks detect -r leaks.json",
            "gitleaks detect --report-path=leaks.sarif",
            "gitleaks detect --help",
            "gitleaks protect -f sarif",
            "gitleaks protect --report-format=json",
            "gitleaks version",
            // Rollout history single-revision template & machine formats.
            "kubectl rollout history deployment/api --revision=4",
            "kubectl rollout history deployment/api --revision 4",
            "kubectl rollout history deployment/api -o json",
            "kubectl rollout history deployment/api -oyaml",
            "kubectl rollout history deployment/api --output=yaml",
            "oc rollout history deployment/api -o json",
            "oc rollout history deployment/api --revision=2",
            // Terraform/OpenTofu validate machine JSON mode.
            "terraform validate -json",
            "terraform validate --json",
            "tofu validate -json",
            "tofu validate --json",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
        }
    }

    #[test]
    fn wave31_security_audits_helm_compose_and_cloud_lists_route_safely_and_gate_machine_flags() {
        for allowed in [
            // Security audits (direct + package-runner wrapped).
            "pip-audit",
            "pip-audit -r requirements.txt",
            "pip-audit --desc --aliases",
            "uv run pip-audit",
            "uv run --frozen pip-audit -r requirements.txt",
            "poetry run pip-audit",
            "uvx pip-audit",
            "bundle-audit",
            "bundle-audit check",
            "bundle-audit check --local",
            "bundler-audit check",
            "bundle audit",
            "bundle audit check",
            "bundler audit",
            "bundle exec bundle-audit",
            "bundle exec bundle-audit check",
            "bundle exec bundle audit",
            // Helm history & status (display mode, with/without namespace/context).
            "helm history web",
            "helm -n prod history web --max 50",
            "helm --kube-context staging status web",
            "helm status web --show-resources",
            // Standalone compose ps.
            "docker-compose ps",
            "docker-compose -f compose.yml ps -a",
            "podman-compose ps",
            "podman-compose -p shop ps -a",
            // Cloud display lists.
            "gcloud run services list",
            "gcloud --project acme-prod run services list --region us-central1",
            "az webapp list",
            "az webapp list -o table",
            "az webapp list -g rg-prod -otable",
            "az --subscription sub-prod webapp list -o table",
            "az containerapp list",
            "az containerapp list -o table",
            "az --subscription sub-prod containerapp list -g rg-prod -o table",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
            assert!(
                !legacy_hook(&words) && profile(&words).is_none(),
                "must stay in known::ROUTED, not legacy_hook/profile: {allowed}"
            );
        }

        // `docker compose ps` & `podman compose ps` route via `Profile::ComposeContainers`
        // and reject machine/quiet/service-list options.
        for compose_ok in [
            "docker compose ps",
            "docker compose ps -a",
            "docker compose -f compose.yml ps --status running",
            "podman compose ps",
            "podman compose -f compose.yml ps -a",
        ] {
            let words: Vec<&str> = compose_ok.split(' ').collect();
            assert_eq!(
                profile(&words),
                Some(crate::filters::Profile::ComposeContainers),
                "{compose_ok}"
            );
            assert!(
                !routes(&words),
                "profile-handled command stays out of known::ROUTED: {compose_ok}"
            );
        }
        for compose_rejected in [
            "docker compose ps --format json",
            "docker compose ps --format=json",
            "docker compose ps -q",
            "docker compose ps --quiet",
            "docker compose ps --services",
            "docker compose -f /tmp/compose.yml ps",
            "podman compose ps --format json",
            "podman compose ps -q",
            "podman compose ps --quiet",
            "podman compose ps --services",
            "podman compose -f ../outside.yml ps",
        ] {
            let words: Vec<&str> = compose_rejected.split(' ').collect();
            assert_eq!(
                profile(&words),
                None,
                "must stay unrouted: {compose_rejected}"
            );
            assert!(!routes(&words), "must stay unrouted: {compose_rejected}");
        }

        for rejected in [
            // pip-audit mutating & machine-format bypasses.
            "pip-audit --fix",
            "pip-audit -f json",
            "pip-audit -fjson",
            "pip-audit --format=cyclonedx-json",
            "pip-audit -o report.json",
            "pip-audit -oreport.json",
            "pip-audit --json",
            "pip-audit --help",
            "uv run pip-audit --fix",
            "poetry run pip-audit -f json",
            // bundle-audit mutating, stats, & machine-format bypasses.
            "bundle-audit update",
            "bundle-audit stats",
            "bundle-audit version",
            "bundle-audit help",
            "bundle-audit check --update",
            "bundle-audit check -u",
            "bundle-audit check -lu",
            "bundle-audit check -F json",
            "bundle-audit check -Fjson",
            "bundle-audit check --format=json",
            "bundle-audit check -o report.json",
            "bundle-audit check -oreport.json",
            "bundle audit update",
            "bundle audit stats",
            "bundle exec bundle-audit update",
            "bundle exec bundle-audit check --update",
            "bundle exec bundle audit -F json",
            // Helm history / status machine-format & debug bypasses.
            "helm history web -o json",
            "helm history web -o yaml",
            "helm history web --output json",
            "helm history web --output=yaml",
            "helm history web -oyaml",
            "helm history web -ojson",
            "helm history web --debug",
            "helm history web --help",
            "helm -n prod history web -o json",
            "helm status web -o json",
            "helm status web -o yaml",
            "helm status web --output=json",
            "helm status web -ojson",
            "helm status web --debug",
            "helm status web -h",
            // Standalone compose ps machine/quiet/service-list/escaping-path bypasses.
            "docker-compose ps --format json",
            "docker-compose ps -q",
            "docker-compose ps --quiet",
            "docker-compose ps -aq",
            "docker-compose ps --services",
            "docker-compose -f /tmp/compose.yml ps",
            "podman-compose ps --format json",
            "podman-compose ps -q",
            "podman-compose ps --services",
            // Cloud list machine-format & query bypasses.
            "gcloud run services list --format json",
            "gcloud run services list --format=yaml",
            "gcloud run services list --uri",
            "gcloud run services list --raw-links",
            "gcloud run services list --help",
            "az webapp list -o json",
            "az webapp list -o yaml",
            "az webapp list -o tsv",
            "az webapp list -ojson",
            "az webapp list -oyaml",
            "az webapp list -o",
            "az webapp list --output json",
            "az webapp list --output=yaml",
            "az webapp list --query [].name",
            "az webapp list -o table -o json",
            "az containerapp list -o json",
            "az containerapp list -o yaml",
            "az containerapp list --output json",
            "az containerapp list --output=yaml",
            "az containerapp list --query [].name",
            "az containerapp list --debug",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
        }
    }

    #[test]
    fn wave34_kubectl_events_cargo_audit_cargo_deny_and_gh_lists_route_and_gate_safely() {
        for allowed in [
            "kubectl events",
            "kubectl events -A",
            "kubectl -n prod events --types=Warning,Normal",
            "kubectl events --for pod/api-0",
            "kubectl get events",
            "kubectl get events -A",
            "kubectl -n prod get ev",
            "kubectl get event --sort-by=.lastTimestamp",
            "oc events",
            "oc -n prod events -A",
            "oc get events",
            "cargo audit",
            "cargo +nightly audit",
            "cargo audit --deny warnings",
            "gh run list",
            "gh run list -L 50",
            "gh run list --branch main",
            "gh run ls -R acme/repo",
            "gh pr list",
            "gh pr list -L 50 --state all",
            "gh pr ls -R acme/repo",
            "gh issue list",
            "gh issue list -l bug -L 50",
            "gh issue ls -R acme/repo",
            "mise exec -- cargo audit",
            "asdf exec kubectl events -A",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
            assert!(
                !legacy_hook(&words) && profile(&words).is_none(),
                "must stay in known::ROUTED, not legacy_hook/profile: {allowed}"
            );
        }

        for rejected in [
            // kubectl events / get events machine, watch, raw, headerless, and help bypasses.
            "kubectl events -o json",
            "kubectl events -o yaml",
            "kubectl events -ojson",
            "kubectl events -oyaml",
            "kubectl events --output=wide",
            "kubectl events -w",
            "kubectl events --watch",
            "kubectl events --watch-only",
            "kubectl events -Aw",
            "kubectl events --raw",
            "kubectl events --json",
            "kubectl events --yaml",
            "kubectl events --no-headers",
            "kubectl events -h",
            "kubectl events --help",
            "kubectl get events -ojson",
            "kubectl get events -oyaml",
            "kubectl get events --raw",
            "kubectl get events --json",
            "kubectl get events --yaml",
            "kubectl get events --watch-only",
            "kubectl get events --no-headers",
            "kubectl get events -Aw",
            "kubectl get events --help",
            "kubectl get ev -o json",
            "oc events -o json",
            "oc events -w",
            "oc get events -o yaml",
            "oc get events --raw",
            // cargo audit mutating, binary, custom lockfile, machine, and help bypasses.
            "cargo audit --json",
            "cargo audit --fix",
            "cargo audit fix",
            "cargo audit fetch",
            "cargo audit bin /tmp/app",
            "cargo audit -f Cargo.lock",
            "cargo audit -fCargo.lock",
            "cargo audit --file=Cargo.lock",
            "cargo audit -h",
            "cargo audit --help",
            "cargo audit -V",
            "cargo +nightly audit --json",
            "cargo +nightly audit fetch",
            "cargo +nightly audit -f other.lock",
            // cargo-deny check machine/graph/help bypasses.
            "cargo-deny check -f json",
            "cargo-deny check -fjson",
            "cargo-deny check --format json",
            "cargo-deny check --format=json",
            "cargo-deny check --format human",
            "cargo-deny check --json",
            "cargo-deny check -g graph.dot",
            "cargo-deny check --help",
            "cargo-deny fetch",
            "cargo-deny init",
            // gh run/pr/issue list machine, jq, template, web, and help bypasses.
            "gh run list --json databaseId",
            "gh run list --jq .[].id",
            "gh run list -q .[].id",
            "gh run list -q.[].id",
            "gh run list --template {{.}}",
            "gh run list -t {{.}}",
            "gh run list --web",
            "gh run list -w",
            "gh run list -h",
            "gh run list --help",
            "gh pr list --json number,title",
            "gh pr list --jq .[].number",
            "gh pr list -q .[].number",
            "gh pr list --template {{.}}",
            "gh pr list --web",
            "gh pr list -w",
            "gh pr list --help",
            "gh issue list --json number",
            "gh issue list --jq .[].number",
            "gh issue list -q .[].number",
            "gh issue list --template {{.}}",
            "gh issue list --web",
            "gh issue list -w",
            "gh issue list -h",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
        }
    }

    #[test]
    fn p0_oc_get_pnpm_why_bun_pm_ls_and_helm_diff_routing_and_gates() {
        // 1. `oc get` allows explicit non-secret resources and rejects secrets/configmaps/machine flags.
        for allowed in [
            "oc get pods",
            "oc -n prod get pod",
            "oc get deploy",
            "oc get deployments",
            "oc get sts",
            "oc get ds",
            "oc get rs",
            "oc get jobs",
            "oc get nodes",
            "oc get svc",
            "oc get services",
            "oc get ing",
            "oc get pvc",
            "oc get cj",
            "oc get ev",
            "oc get event",
            "oc get events",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
        }
        for rejected in [
            "oc get",
            "oc get secret",
            "oc get secret db-creds",
            "oc get secrets",
            "oc get configmap",
            "oc get cm",
            "oc get all",
            "oc get pods -o json",
            "oc get pods -o yaml",
            "oc get pods --output=yaml",
            "oc get pods -oyaml",
            "oc get pods -ojson",
            "oc get pods -w",
            "oc get pods --watch",
            "oc get svc -oyaml",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
            assert!(!approvable(&words), "must never auto-approve: {rejected}");
        }

        // 2. `pnpm why` and `bun pm ls` (including `bun --cwd <local> pm ls`).
        for allowed in [
            "pnpm why debug",
            "pnpm -r why semver",
            "pnpm -F @acme/web why --dev chalk",
            "pnpm -C packages/web why debug",
            "bun pm ls",
            "bun pm ls --all",
            "bun --cwd apps/web pm ls -a",
            "bun --cwd=apps/web pm ls",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert_eq!(
                deptree_profile(&words),
                Some("deptree"),
                "expected deptree_profile: {allowed}"
            );
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
        }
        for rejected in [
            "pnpm why debug --json",
            "pnpm why debug -j",
            "pnpm why debug --parseable",
            "pnpm why debug -p",
            "pnpm why debug --long",
            "pnpm why debug -l",
            "pnpm -C /tmp why debug",
            "bun pm ls --json",
            "bun pm ls -j",
            "bun pm ls -h",
            "bun pm ls --help",
            "bun pm ls -V",
            "bun pm ls --version",
            "bun --cwd /tmp pm ls",
            "bun --cwd ../outside pm ls",
            "bun --cwd apps/web pm ls --json",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
            assert_eq!(
                deptree_profile(&words),
                None,
                "must stay excluded from deptree_profile: {rejected}"
            );
            assert!(!approvable(&words), "must never auto-approve: {rejected}");
        }

        // 3. `helm diff` display-only subcommands.
        for allowed in [
            "helm diff upgrade web ./chart",
            "helm -n prod diff upgrade web ./chart -C 3 --suppress-secrets",
            "helm diff upgrade web ./chart --context 3 --suppress-secrets=true",
            "helm diff release web-a web-b",
            "helm diff revision web 1 2",
            "helm diff rollback web 1",
        ] {
            let words: Vec<&str> = allowed.split(' ').collect();
            assert!(routes(&words), "expected routed: {allowed}");
            assert!(!approvable(&words), "must never auto-approve: {allowed}");
        }
        for rejected in [
            "helm diff",
            "helm diff upgrade web ./chart --json",
            "helm diff upgrade web ./chart -o json",
            "helm diff upgrade web ./chart -ojson",
            "helm diff upgrade web ./chart --output simple",
            "helm diff upgrade web ./chart --output=dyff",
            "helm diff upgrade web ./chart --output-template tpl",
            "helm diff upgrade web ./chart --debug",
            "helm diff upgrade web ./chart --show-secrets",
            "helm diff upgrade web ./chart --suppress-secrets=false",
            "helm diff upgrade web ./chart --suppress-secrets=0",
            "helm diff upgrade web ./chart -h",
            "helm diff upgrade web ./chart --help",
            "helm diff upgrade web ./chart --version",
            "helm diff release web-a web-b -o json",
            "helm diff revision web 1 2 --show-secrets",
            "helm diff rollback web 1 --suppress-secrets=false",
        ] {
            let words: Vec<&str> = rejected.split(' ').collect();
            assert!(!routes(&words), "must stay unrouted: {rejected}");
            assert!(!approvable(&words), "must never auto-approve: {rejected}");
        }
    }
}
