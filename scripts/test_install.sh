#!/bin/sh
# Exercise install.sh with a stub Cargo, without network or real builds.
# Usage: sh scripts/test_install.sh [SHELL]   (SHELL runs install.sh; default sh)
set -eu

shell=${1:-sh}
if ! shell_path=$(command -v "$shell"); then
    echo "No $shell on PATH." >&2
    exit 1
fi
repo=$(CDPATH= cd -P "$(dirname "$0")/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/justless-install-test.XXXXXX")
trap 'rm -rf "$work"' EXIT
# install.sh compares $PWD with $HOME, so use the physical path, as cd -P would.
work=$(CDPATH= cd -P "$work" && pwd)
git_install="install --locked --root ROOT --git https://github.com/rishadbaniya/justless.git"
building="Building Justless from source with Cargo. The first build takes a few minutes."
failures=0

# A stub cargo records its arguments and, instead of building, installs a fake
# justless under --root that records its own arguments.
mkdir "$work/stub" "$work/empty"
cat > "$work/stub/cargo" <<'EOF'
#!/bin/sh
echo "$*" >> "$CARGO_LOG"
echo "${CARGO_NET_GIT_FETCH_WITH_CLI-unset}" >> "$CARGO_LOG.cli"
root=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --root ]; then root=$2; printf '%s\n' "$2" >> "$CARGO_LOG.root"; fi
    if [ "$1" = --path ]; then printf '%s\n' "$2" >> "$CARGO_LOG.path"; fi
    shift
done
mkdir -p "$root/bin"
printf '#!/bin/sh\necho "$*" >> "$FAKE_LOG"\n' > "$root/bin/justless"
chmod 755 "$root/bin/justless"
EOF
chmod 755 "$work/stub/cargo"

# run CASE VERSION ARGS...: pipe install.sh into the shell, as curl | sh does.
# run_path and run_home override PATH and HOME for one case.
run() {
    case_dir="$work/$1"
    mkdir -p "$case_dir/project"
    version=$2
    shift 2
    status=0
    (
        cd "$case_dir/project"
        env PATH="${run_path:-$work/stub:$PATH}" HOME="${run_home:-$HOME}" CARGO_INSTALL_ROOT="$case_dir/root" \
            CARGO_LOG="$case_dir/cargo.log" FAKE_LOG="$case_dir/fake.log" JUSTLESS_VERSION="$version" \
            "$shell_path" -s -- "$@" < "$repo/install.sh"
    ) > "$case_dir/out" 2>&1 || status=$?
}

check() {
    if ! eval "$2"; then
        echo "FAIL $1: $2" >&2
        sed 's/^/    /' "$work/$1/out" >&2
        failures=$((failures + 1))
    fi
}

# cargo_ran CASE ARGS: Cargo ran exactly once, with ARGS, where ROOT is the case's install root.
cargo_ran() {
    expected=$(printf '%s\n' "$2" | sed "s|ROOT|$work/$1/root|")
    [ "$(cat "$work/$1/cargo.log")" = "$expected" ]
}

# Outside a checkout, Cargo builds the main branch from GitHub.
run git "" --cli-only
check git '[ "$status" -eq 0 ]'
check git 'cargo_ran git "$git_install justless"'
# A git fetch goes through the git command, so url.insteadOf rewrites to SSH work.
check git '[ "$(cat "$work/git/cargo.log.cli")" = true ]'
check git 'grep -qxF "$building" "$work/git/out"'
check git '[ -x "$work/git/root/bin/justless" ] && [ ! -e "$work/git/fake.log" ]'
check git 'grep -qF "Justless CLI installed." "$work/git/out"'

run pinned v1.2.3 --cli-only
check pinned '[ "$status" -eq 0 ] && cargo_ran pinned "$git_install --tag v1.2.3 justless"'

# --from-source used to skip a prebuilt download; every install builds now, so it is accepted.
run from-source "" --from-source --cli-only
check from-source '[ "$status" -eq 0 ] && cargo_ran from-source "$git_install justless"'

run clients "" claude agy
check clients '[ "$status" -eq 0 ]'
check clients 'grep -qx "init --hooks --agent claude --agent agy" "$work/clients/fake.log"'
check clients 'grep -qF "Project hooks configured for claude agy." "$work/clients/out"'

run editor-clients "" windsurf cline roo
check editor-clients '[ "$status" -eq 0 ]'
check editor-clients 'grep -qx "init --hooks --agent windsurf --agent cline --agent roo" "$work/editor-clients/fake.log"'
check editor-clients 'grep -qF "Project hooks configured for windsurf cline roo." "$work/editor-clients/out"'

run kiro-kilo-clients "" kiro kilo
check kiro-kilo-clients '[ "$status" -eq 0 ]'
check kiro-kilo-clients 'grep -qx "init --hooks --agent kiro --agent kilo" "$work/kiro-kilo-clients/fake.log"'
check kiro-kilo-clients 'grep -qF "Project hooks configured for kiro kilo." "$work/kiro-kilo-clients/out"'

# Auto-detect Kiro (.kiro/) and Kilo Code (.kilo/ or .kilocode/) project directories
# without needing their CLIs on PATH.
mkdir -p "$work/dir-detect-bin" "$work/auto-kiro-kilo/project/.kiro" "$work/auto-kiro-kilo/project/.kilo"
ln -s "$work/stub/cargo" "$work/dir-detect-bin/cargo"
ln -s "$(command -v mkdir)" "$work/dir-detect-bin/mkdir"
ln -s "$(command -v chmod)" "$work/dir-detect-bin/chmod"
run_path="$work/dir-detect-bin"
run auto-kiro-kilo ""
unset run_path
check auto-kiro-kilo '[ "$status" -eq 0 ]'
check auto-kiro-kilo 'grep -qx "init --hooks --agent kiro --agent kilo" "$work/auto-kiro-kilo/fake.log"'

# Auto-detect windsurf on PATH when no agent arguments are passed (isolated PATH so
# host agent CLIs do not affect detection).
mkdir -p "$work/windsurf-bin"
ln -s "$work/stub/cargo" "$work/windsurf-bin/cargo"
ln -s "$(command -v mkdir)" "$work/windsurf-bin/mkdir"
ln -s "$(command -v chmod)" "$work/windsurf-bin/chmod"
printf '#!/bin/sh\nexit 0\n' > "$work/windsurf-bin/windsurf"
chmod 755 "$work/windsurf-bin/windsurf"
run_path="$work/windsurf-bin"
run auto-windsurf ""
unset run_path
check auto-windsurf '[ "$status" -eq 0 ]'
check auto-windsurf 'grep -qx "init --hooks --agent windsurf" "$work/auto-windsurf/fake.log"'

# Auto-detect OpenCode v2 (`opencode v2.x` version output) on PATH.
mkdir -p "$work/opencode-v2-bin"
ln -s "$work/stub/cargo" "$work/opencode-v2-bin/cargo"
ln -s "$(command -v mkdir)" "$work/opencode-v2-bin/mkdir"
ln -s "$(command -v chmod)" "$work/opencode-v2-bin/chmod"
printf '#!/bin/sh\necho "opencode v2.5.1"\n' > "$work/opencode-v2-bin/opencode"
chmod 755 "$work/opencode-v2-bin/opencode"
run_path="$work/opencode-v2-bin"
run auto-opencode-v2 ""
unset run_path
check auto-opencode-v2 '[ "$status" -eq 0 ]'
check auto-opencode-v2 'grep -qx "init --hooks --agent opencode" "$work/auto-opencode-v2/fake.log"'

# From the home directory, install the CLI but configure no hooks.
run_home="$work/home/project"
run home "" claude
unset run_home
check home '[ "$status" -eq 0 ] && [ -x "$work/home/root/bin/justless" ] && [ ! -e "$work/home/fake.log" ]'
check home 'grep -qF "Run this again inside a project folder" "$work/home/out"'

# Without Cargo, name what to install and stop before building anything.
run_path="$work/empty"
run no-cargo "" claude
unset run_path
check no-cargo '[ "$status" -eq 1 ]'
check no-cargo '[ "$(cat "$work/no-cargo/out")" = "Install Rust 1.91 or newer (https://rustup.rs) and a C compiler, then rerun this installer." ]'
check no-cargo '[ ! -e "$work/no-cargo/root" ] && [ ! -e "$work/no-cargo/cargo.log" ] && [ ! -e "$work/no-cargo/fake.log" ]'

# Running the checkout's installer builds that checkout.
mkdir -p "$work/checkout/project"
status=0
(
    cd "$work/checkout/project"
    env PATH="$work/stub:$PATH" CARGO_INSTALL_ROOT="$work/checkout/root" CARGO_LOG="$work/checkout/cargo.log" \
        FAKE_LOG="$work/checkout/fake.log" JUSTLESS_VERSION=1.2.3 "$shell_path" "$repo/install.sh" --cli-only
) > "$work/checkout/out" 2>&1 || status=$?
check checkout '[ "$status" -eq 0 ] && cargo_ran checkout "install --locked --root ROOT --path $repo"'
check checkout 'grep -qxF "$building" "$work/checkout/out"'

run lite "" --lite --cli-only
check lite '[ "$status" -eq 0 ] && cargo_ran lite "install --locked --root ROOT --no-default-features --git https://github.com/rishadbaniya/justless.git justless"'

run core "" --core --cli-only
check core '[ "$status" -eq 0 ] && cargo_ran core "install --locked --root ROOT --no-default-features --features lang-core --git https://github.com/rishadbaniya/justless.git justless"'

# JUSTLESS_FEATURES selects custom Cargo feature packs.
mkdir -p "$work/features/project"
status=0
(
    cd "$work/features/project"
    env PATH="$work/stub:$PATH" CARGO_INSTALL_ROOT="$work/features/root" CARGO_LOG="$work/features/cargo.log" \
        FAKE_LOG="$work/features/fake.log" JUSTLESS_FEATURES="lang-core,lang-jvm" \
        "$shell_path" -s -- --cli-only < "$repo/install.sh"
) > "$work/features/out" 2>&1 || status=$?
check features '[ "$status" -eq 0 ] && cargo_ran features "install --locked --root ROOT --no-default-features --features lang-core,lang-jvm --git https://github.com/rishadbaniya/justless.git justless"'

# An older rustc (< 1.91) fails upfront with a clear update hint before calling Cargo.
mkdir -p "$work/old-rust-bin"
ln -s "$work/stub/cargo" "$work/old-rust-bin/cargo"
printf '#!/bin/sh\necho "rustc 1.82.0 (f6e511eec 2024-10-15)"\n' > "$work/old-rust-bin/rustc"
chmod 755 "$work/old-rust-bin/rustc"
run_path="$work/old-rust-bin:$PATH"
run old-rust "" --cli-only
unset run_path
check old-rust '[ "$status" -eq 1 ] && grep -qF "Justless requires Rust 1.91 or newer (found 1.82.0)" "$work/old-rust/out" && [ ! -e "$work/old-rust/cargo.log" ]'

run usage "" --unknown
check usage '[ "$status" -eq 2 ] && grep -q "Usage:" "$work/usage/out" && [ ! -e "$work/usage/cargo.log" ]'

# -h / --help prints Usage and exits 0 without calling Cargo.
run help "" --help
check help '[ "$status" -eq 0 ] && grep -q "Usage:" "$work/help/out" && [ ! -e "$work/help/cargo.log" ]'

# Bare X.Y.Z and prerelease versions normalize to tag vX.Y.Z.
run bare-ver 2.3.4 --cli-only
check bare-ver '[ "$status" -eq 0 ] && cargo_ran bare-ver "$git_install --tag v2.3.4 justless"'

run prerelease 1.2.3-rc.1 --cli-only
check prerelease '[ "$status" -eq 0 ] && cargo_ran prerelease "$git_install --tag v1.2.3-rc.1 justless"'

# Invalid JUSTLESS_VERSION values fail with exit 2 before calling Cargo.
for bad_case in "bad-ver-v:v" "bad-ver-space:1.2.3 --branch evil" "bad-ver-dotdot:1.2..3" "bad-ver-flag:--branch"; do
    cname=${bad_case%%:*}
    cval=${bad_case#*:}
    run "$cname" "$cval" --cli-only
    check "$cname" '[ "$status" -eq 2 ] && grep -qF "Invalid JUSTLESS_VERSION:" "$work/'"$cname"'/out" && [ ! -e "$work/'"$cname"'/cargo.log" ]'
done

# Paths with spaces (install root, project dir, and checkout source_dir) stay intact.
mkdir -p "$work/spaces/my project" "$work/spaces/repo with spaces/crates/justless_hooks/src"
cp "$repo/install.sh" "$work/spaces/repo with spaces/install.sh"
printf '[package]\nname = "justless"\n' > "$work/spaces/repo with spaces/Cargo.toml"
: > "$work/spaces/repo with spaces/crates/justless_hooks/src/agents.rs"
status=0
(
    cd "$work/spaces/my project"
    env PATH="$work/stub:$PATH" CARGO_INSTALL_ROOT="$work/spaces/my root/" \
        CARGO_LOG="$work/spaces/cargo.log" FAKE_LOG="$work/spaces/fake.log" \
        "$shell_path" "$work/spaces/repo with spaces/install.sh" claude claude
) > "$work/spaces/out" 2>&1 || status=$?
check spaces '[ "$status" -eq 0 ]'
check spaces '[ "$(cat "$work/spaces/cargo.log.root")" = "$work/spaces/my root" ]'
check spaces '[ "$(cat "$work/spaces/cargo.log.path")" = "$work/spaces/repo with spaces" ]'
check spaces '[ -x "$work/spaces/my root/bin/justless" ]'
check spaces 'grep -qx "init --hooks --agent claude" "$work/spaces/fake.log"'
check spaces 'grep -qF "Project hooks configured for claude." "$work/spaces/out"'

# Failing opencode --version does not abort installation under set -e.
mkdir -p "$work/broken-opencode-bin"
ln -s "$work/stub/cargo" "$work/broken-opencode-bin/cargo"
ln -s "$(command -v mkdir)" "$work/broken-opencode-bin/mkdir"
ln -s "$(command -v chmod)" "$work/broken-opencode-bin/chmod"
printf '#!/bin/sh\nexit 1\n' > "$work/broken-opencode-bin/opencode"
chmod 755 "$work/broken-opencode-bin/opencode"
run_path="$work/broken-opencode-bin"
run broken-opencode ""
unset run_path
check broken-opencode '[ "$status" -eq 0 ] && [ ! -e "$work/broken-opencode/fake.log" ]'

# Unset HOME works cleanly when CARGO_INSTALL_ROOT is provided (no set -u crash).
mkdir -p "$work/no-home/project"
status=0
(
    cd "$work/no-home/project"
    env -u HOME PATH="$work/stub:$PATH" CARGO_INSTALL_ROOT="$work/no-home/root" \
        CARGO_LOG="$work/no-home/cargo.log" FAKE_LOG="$work/no-home/fake.log" \
        "$shell_path" -s -- claude < "$repo/install.sh"
) > "$work/no-home/out" 2>&1 || status=$?
check no-home '[ "$status" -eq 0 ] && grep -qx "init --hooks --agent claude" "$work/no-home/fake.log"'

# rustc pre-release & unusual version strings are handled without false rejections.
mkdir -p "$work/nightly-rust-bin"
ln -s "$work/stub/cargo" "$work/nightly-rust-bin/cargo"
printf '#!/bin/sh\necho "rustc 1.91.0-nightly (abc1234 2025-11-01)"\n' > "$work/nightly-rust-bin/rustc"
chmod 755 "$work/nightly-rust-bin/rustc"
run_path="$work/nightly-rust-bin:$PATH"
run nightly-rust "" --cli-only
unset run_path
check nightly-rust '[ "$status" -eq 0 ] && cargo_ran nightly-rust "$git_install justless"'

mkdir -p "$work/old-nightly-rust-bin"
ln -s "$work/stub/cargo" "$work/old-nightly-rust-bin/cargo"
printf '#!/bin/sh\necho "rustc 1.82-nightly (abc1234 2024-10-01)"\n' > "$work/old-nightly-rust-bin/rustc"
chmod 755 "$work/old-nightly-rust-bin/rustc"
run_path="$work/old-nightly-rust-bin:$PATH"
run old-nightly-rust "" --cli-only
unset run_path
check old-nightly-rust '[ "$status" -eq 1 ] && grep -qF "Justless requires Rust 1.91 or newer (found 1.82-nightly)" "$work/old-nightly-rust/out" && [ ! -e "$work/old-nightly-rust/cargo.log" ]'

mkdir -p "$work/nodot-rust-bin"
ln -s "$work/stub/cargo" "$work/nodot-rust-bin/cargo"
printf '#!/bin/sh\necho "rustc 1"\n' > "$work/nodot-rust-bin/rustc"
chmod 755 "$work/nodot-rust-bin/rustc"
run_path="$work/nodot-rust-bin:$PATH"
run nodot-rust "" --cli-only
unset run_path
check nodot-rust '[ "$status" -eq 0 ] && cargo_ran nodot-rust "$git_install justless"'

if [ "$failures" -ne 0 ]; then
    echo "$failures install.sh check(s) failed with $shell." >&2
    exit 1
fi
echo "install.sh checks passed with $shell."
