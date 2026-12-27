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

/// The words each routed command starts with, after any package runner, and the
/// options that keep it as written.
pub const ROUTED: &[(&[&str], &[&str])] = &[
    // Rust
    (&["cargo", "audit"], &["fix"]),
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
    (&["bun", "install"], &[]),
    (&["bun", "add"], &[]),
    (&["bun", "remove"], &[]),
    (&["bun", "build"], &[]),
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
    (
        &["pip-audit"],
        &["--fix", "-f", "--format", "-o", "--output"],
    ),
    (&["poetry", "install"], &[]),
    (&["poetry", "lock"], &[]),
    (&["poetry", "update"], &[]),
    // Ruby
    (&["bundle", "install"], &[]),
    (&["bundle", "update"], &[]),
    (&["rake", "test"], &[]),
    (&["rails", "test"], &[]),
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
    (&["ctest"], &[]),
    (&["bazel", "build"], &[]),
    (&["bazel", "test"], &[]),
    (&["zig", "build"], &[]),
    (&["zig", "test"], &[]),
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
    (&["kubectl", "describe"], &[]),
    (&["kubectl", "diff"], &[]),
    (&["kubectl", "top"], &["-w", "--watch", "--no-headers"]),
    (&["kubectl", "rollout", "status"], &["-w", "--watch"]),
    (
        &["kubectl", "get", "events"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (
        &["kubectl", "get", "svc"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (
        &["kubectl", "get", "services"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (
        &["kubectl", "get", "ing"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (
        &["kubectl", "get", "ingresses"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (
        &["kubectl", "get", "pvc"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (
        &["kubectl", "get", "pvcs"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (
        &["kubectl", "get", "cj"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (
        &["kubectl", "get", "cronjobs"],
        &["-w", "--watch", "-o", "--output"],
    ),
    (&["oc", "get"], &["-w", "--watch"]),
    (&["oc", "describe"], &[]),
    (&["oc", "diff"], &[]),
    (&["oc", "status"], &[]),
    (&["helm", "list"], &[]),
    (&["helm", "status"], &[]),
    (&["helm", "history"], &[]),
    (&["terraform", "plan"], &[]),
    (&["terraform", "state", "list"], &[]),
    (&["terraform", "validate"], &[]),
    (&["terraform", "fmt"], &[]),
    (&["terraform", "init"], &[]),
    (&["tofu", "plan"], &[]),
    (&["tofu", "state", "list"], &[]),
    (&["tofu", "validate"], &[]),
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
        &["--format", "--uri"],
    ),
    (
        &["gcloud", "container", "clusters", "list"],
        &["--format", "--uri"],
    ),
    // The machine
    (&["df"], &[]),
    (&["du"], &[]),
    (&["ps"], &[]),
    (&["systemctl", "status"], &[]),
    (&["journalctl"], FOLLOW),
    // GitHub and GitLab, lists and views
    (&["gh", "pr", "list"], &[]),
    (&["gh", "pr", "view"], &["-w", "--web"]),
    (&["gh", "pr", "checks"], &["--watch"]),
    (&["gh", "pr", "diff"], &[]),
    (&["gh", "issue", "list"], &[]),
    (&["gh", "issue", "view"], &["-w", "--web"]),
    (&["gh", "run", "list"], &[]),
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

/// Whether the hooks route this command for its preview alone.
pub fn listed(words: &[&str]) -> bool {
    longest(ROUTED, words).is_some() || container_stats_oneshot(words)
}

/// Whether the hooks may route this invocation: a listed command with none of
/// the options that keep it as written.
pub fn routes(words: &[&str]) -> bool {
    let Some(unwrapped) = crate::wrappers::hook_effective(words) else {
        return false;
    };
    let refs: Vec<&str> = unwrapped.iter().map(String::as_str).collect();
    let tool = crate::filters::unwrap_tool(&refs);
    if container_stats_oneshot(tool) {
        return true;
    }
    longest(ROUTED, tool).is_some_and(|except| {
        !tool
            .iter()
            .any(|word| except.contains(&word.split_once('=').map_or(*word, |(flag, _)| flag)))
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
}
