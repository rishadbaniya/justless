//! Command label classification for stats, history, resume and capture.

use std::path::Path;

/// Programs whose second word names a subcommand rather than an argument.
const SUBCOMMANDS: &[&str] = &[
    "alembic",
    "bazel",
    "biome",
    "brew",
    "bun",
    "bundle",
    "cabal",
    "cargo",
    "composer",
    "conda",
    "dart",
    "deno",
    "docker",
    "dotnet",
    "flutter",
    "flyctl",
    "gh",
    "git",
    "glab",
    "go",
    "golangci-lint",
    "gradle",
    "gradlew",
    "hatch",
    "helm",
    "jj",
    "just",
    "justless",
    "kubectl",
    "kustomize",
    "make",
    "maturin",
    "mise",
    "mix",
    "mvn",
    "mvnw",
    "nerdctl",
    "nix",
    "npm",
    "nx",
    "pdm",
    "pip",
    "pip3",
    "pixi",
    "pnpm",
    "podman",
    "poetry",
    "pre-commit",
    "prisma",
    "pulumi",
    "ruff",
    "rustup",
    "rye",
    "skopeo",
    "stack",
    "swift",
    "terraform",
    "terragrunt",
    "tofu",
    "trivy",
    "turbo",
    "uv",
    "vitest",
    "wrangler",
    "yarn",
    "zig",
];

/// Known Compose subcommands kept as a third word of `docker compose …` /
/// `podman compose …` labels so distinct container operations stay separate
/// without ever exposing service names, files or secrets.
const COMPOSE_SUBCOMMANDS: &[&str] = &[
    "build", "config", "down", "exec", "images", "logs", "ls", "ps", "pull", "restart", "run",
    "start", "stop", "up",
];

/// Known Kubernetes resource nouns kept as a third word of `kubectl get …`
/// labels so distinct resource inventories (`kubectl get events`, `svc`, `pods`,
/// …) stay separate without ever exposing arbitrary names, namespaces or secrets.
const KUBECTL_RESOURCES: &[&str] = &[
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

/// Skip leading rustup `+TOOLCHAIN` and safe Cargo global options (`-q`,
/// `--quiet`, `-v`, `-vv`, `--verbose`, `--locked`, `--frozen`, `--offline`,
/// `--color <WHEN>`, `-Z <FLAG>`) before the Cargo subcommand.
fn cargo_label_args<'a, 'b>(args: &'a [&'b str]) -> &'a [&'b str] {
    let mut rest = justless_shell::filters::cargo_args(args);
    loop {
        match rest {
            [
                "-q" | "--quiet" | "-v" | "-vv" | "--verbose" | "--locked" | "--frozen"
                | "--offline",
                tail @ ..,
            ] => {
                rest = tail;
            }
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
            [flag, tail @ ..] if flag.starts_with("-Z") && flag.len() > 2 => {
                rest = tail;
            }
            _ => return rest,
        }
    }
}

/// A command label without arguments, such as `cargo test`, `make` or `mysql`.
/// Only programs known to take subcommands keep their second word, so host,
/// database and file names never appear in a label.
pub fn label(words: &[&str]) -> String {
    let owned = justless_shell::wrappers::hook_effective(words);
    let refs: Vec<&str> = match &owned {
        Some(unwrapped) => unwrapped.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let words = justless_shell::filters::unwrap_tool(&refs);
    let Some((program, rest)) = words.split_first() else {
        return "other".into();
    };
    let program = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if program.is_empty()
        || program.starts_with(['-', '.'])
        || !program
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
    {
        return "other".into();
    }
    if matches!(program, "python" | "python3")
        && let ["-m", module @ ("pytest" | "unittest"), ..] = rest
    {
        return format!("{program} -m {module}");
    }
    let rest = match program {
        "git" => justless_shell::filters::git_display_subcommand(rest),
        "cargo" => cargo_label_args(rest),
        "pnpm" | "npm" | "yarn" => {
            justless_shell::filters::js_workspace_args(program, rest).unwrap_or(&[])
        }
        _ => rest,
    };
    if program == "kubectl"
        && let ["get", resource, ..] = rest
        && KUBECTL_RESOURCES.contains(resource)
    {
        return format!("kubectl get {resource}");
    }
    if matches!(program, "docker" | "podman")
        && let ["compose", compose_rest @ ..] = rest
        && let Some([sub, ..]) = justless_shell::filters::compose_subcommand(compose_rest)
        && COMPOSE_SUBCOMMANDS.contains(sub)
    {
        return format!("{program} compose {sub}");
    }
    match rest.first() {
        Some(sub)
            if SUBCOMMANDS.contains(&program)
                && sub.starts_with(|c: char| c.is_ascii_lowercase())
                && sub.chars().all(|c| c.is_ascii_lowercase() || c == '-') =>
        {
            format!("{program} {sub}")
        }
        _ => program.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_unwraps_wave2_wrappers_and_keeps_allowlisted_subcommands() {
        for (words, expected) in [
            (&["timeout", "60", "cargo", "test"][..], "cargo test"),
            (&["nice", "-n", "5", "bazel", "test", "//..."], "bazel test"),
            (&["stdbuf", "-oL", "zig", "build"], "zig build"),
            (
                &["env", "RUST_BACKTRACE=1", "podman", "images"],
                "podman images",
            ),
            (
                &["python3", "-m", "unittest", "discover"],
                "python3 -m unittest",
            ),
            (&["python", "-m", "pytest", "tests/"], "python -m pytest"),
            (
                &["kubectl", "get", "events", "-n", "secret-ns"],
                "kubectl get events",
            ),
            (
                &["kubectl", "get", "svc", "my-secret-svc"],
                "kubectl get svc",
            ),
            (&["kubectl", "get", "secrets", "my-secret"], "kubectl get"),
            (&["sh", "-c", "echo secret-arg"], "sh"),
        ] {
            assert_eq!(label(words), expected, "{words:?}");
        }
    }

    #[test]
    fn label_handles_cargo_toolchains_js_workspaces_compose_and_modern_clis() {
        assert!(
            SUBCOMMANDS.windows(2).all(|w| w[0] < w[1]),
            "SUBCOMMANDS must stay strictly alphabetically sorted"
        );
        assert!(
            COMPOSE_SUBCOMMANDS.windows(2).all(|w| w[0] < w[1]),
            "COMPOSE_SUBCOMMANDS must stay strictly alphabetically sorted"
        );

        for (words, expected) in [
            // Cargo +toolchain and safe global flags
            (&["cargo", "+nightly", "fmt", "--all"][..], "cargo fmt"),
            (
                &["cargo", "+1.91.0", "clippy", "--all-targets"],
                "cargo clippy",
            ),
            (
                &[
                    "cargo",
                    "+nightly-2026-01-01",
                    "-Z",
                    "unstable-options",
                    "test",
                ],
                "cargo test",
            ),
            (&["cargo", "--color", "always", "fmt"], "cargo fmt"),
            (
                &["cargo", "--color=never", "-q", "--locked", "build"],
                "cargo build",
            ),
            (&["cargo", "-Zunstable-options", "check"], "cargo check"),
            (&["cargo", "+../evil", "fmt"], "cargo"),
            (&["cargo", "-Z", "fmt"], "cargo"),
            (&["cargo", "--color", "bad", "fmt"], "cargo"),
            // JS workspace flags (never leaking package or directory names)
            (
                &["pnpm", "--filter", "@secret-org/web", "test"],
                "pnpm test",
            ),
            (&["pnpm", "-F", "packages/api", "build"], "pnpm build"),
            (&["pnpm", "-r", "lint"], "pnpm lint"),
            (
                &["pnpm", "-F", "web", "run", "my-secret-script"],
                "pnpm run",
            ),
            (&["npm", "--prefix", "web", "test"], "npm test"),
            (&["npm", "-w", "@acme/app", "ci"], "npm ci"),
            (&["npm", "--workspaces", "run", "secret"], "npm run"),
            (&["yarn", "--cwd", "app", "build"], "yarn build"),
            (&["yarn", "workspace", "@acme/app", "test"], "yarn test"),
            (&["pnpm", "-C", "/tmp", "test"], "pnpm"),
            (&["npm", "--prefix", "../outside", "test"], "npm"),
            (&["yarn", "--cwd", "/etc", "build"], "yarn"),
            (&["yarn", "workspace", "../outside", "test"], "yarn"),
            (&["yarn", "workspace"], "yarn"),
            // Docker / Podman compose allowlisted subcommands
            (&["docker", "compose", "ps", "-a"], "docker compose ps"),
            (
                &[
                    "docker",
                    "compose",
                    "-f",
                    "compose.yml",
                    "-p",
                    "myproj",
                    "logs",
                    "--tail",
                    "50",
                    "secret-svc",
                ],
                "docker compose logs",
            ),
            (
                &["podman", "compose", "up", "-d", "secret-svc"],
                "podman compose up",
            ),
            (
                &["docker", "compose", "exec", "-T", "secret-svc", "env"],
                "docker compose exec",
            ),
            (
                &["docker", "compose", "exec", "-T", "web", "pytest"],
                "pytest",
            ),
            (&["docker", "compose", "secret-service"], "docker compose"),
            (
                &["docker", "compose", "-f", "../outside.yml", "ps"],
                "docker compose",
            ),
            // Modern dev CLIs with strict subcommands
            (&["glab", "mr", "list"], "glab mr"),
            (&["just", "test"], "just test"),
            (&["mise", "install", "node@22"], "mise install"),
            (&["jj", "status"], "jj status"),
            (&["terragrunt", "plan"], "terragrunt plan"),
            (&["pulumi", "preview", "--stack", "prod"], "pulumi preview"),
            (&["turbo", "run", "build"], "turbo run"),
            (&["nx", "affected", "-t", "test"], "nx affected"),
            (&["biome", "check", "src/"], "biome check"),
            (&["prisma", "migrate", "deploy"], "prisma migrate"),
            (&["alembic", "upgrade", "head"], "alembic upgrade"),
            (&["wrangler", "deploy", "--env", "prod"], "wrangler deploy"),
            (&["flyctl", "status", "-a", "secret-app"], "flyctl status"),
            (&["maturin", "develop", "--release"], "maturin develop"),
            (&["pre-commit", "run", "--all-files"], "pre-commit run"),
            (&["kustomize", "build", "overlays/prod"], "kustomize build"),
            (&["trivy", "image", "secret:latest"], "trivy image"),
            (&["nerdctl", "ps", "-a"], "nerdctl ps"),
            (
                &["skopeo", "inspect", "docker://secret/img"],
                "skopeo inspect",
            ),
            // Privacy: non-subcommand tools and non-subword tokens never leak
            (&["psql", "prod-secret-db"], "psql"),
            (&["ssh", "prod-secret-host"], "ssh"),
            (&["curl", "https://secret.internal/token"], "curl"),
            (&["mysql", "billing"], "mysql"),
            (&["just", "../secret-path"], "just"),
            (&["glab", "TOKEN_ABC123"], "glab"),
        ] {
            assert_eq!(label(words), expected, "{words:?}");
        }
    }
}
