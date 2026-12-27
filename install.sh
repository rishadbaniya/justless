#!/bin/sh
set -eu

repo=rishadbaniya/justless

usage() {
    echo "Usage: sh install.sh [--lite|--core] [codex|claude|agy|opencode|cursor|gemini|copilot|windsurf|cline|roo|kiro|kilo ... | --cli-only]"
    echo "By default, configure project hooks for supported agents found on PATH."
    echo "Builds Justless from source with Cargo. JUSTLESS_VERSION=X.Y.Z builds tag vX.Y.Z instead of main."
    echo "  --lite    Fast minimal build (no tree-sitter grammars or proxy; Rust + full command compaction)"
    echo "  --core    Core language pack (Rust, TS/JS, Python, Go, C/C++, Bash, SQL; no proxy)"
    echo "  JUSTLESS_FEATURES=PACKS  Custom Cargo feature list (implies --no-default-features)"
}

check_rustc_version() {
    if ! command -v rustc >/dev/null 2>&1; then
        return 0
    fi
    rustc_line=$(rustc --version 2>/dev/null || true)
    case "$rustc_line" in
        *" "*) rustc_rest=${rustc_line#* } ;;
        *) return 0 ;;
    esac
    while [ "$rustc_rest" != "${rustc_rest# }" ]; do
        rustc_rest=${rustc_rest# }
    done
    rustc_ver=${rustc_rest%% *}
    case "$rustc_ver" in
        *.*) ;;
        *) return 0 ;;
    esac
    rustc_major=${rustc_ver%%.*}
    rustc_rest=${rustc_ver#*.}
    rustc_minor=${rustc_rest%%.*}
    rustc_minor=${rustc_minor%%-*}
    case "$rustc_major:$rustc_minor" in
        *[!0-9:]*|:*|*:) return 0 ;;
    esac
    if [ "$rustc_major" -lt 1 ] || { [ "$rustc_major" -eq 1 ] && [ "$rustc_minor" -lt 91 ]; }; then
        echo "Justless requires Rust 1.91 or newer (found $rustc_ver). Update with: rustup update stable" >&2
        exit 1
    fi
}

install_from_source() {
    if ! command -v cargo >/dev/null 2>&1; then
        echo "Install Rust 1.91 or newer (https://rustup.rs) and a C compiler, then rerun this installer." >&2
        exit 1
    fi
    check_rustc_version
    echo "Building Justless from source with Cargo. The first build takes a few minutes."
    # Cargo's built-in Git follows url.insteadOf rewrites (https to ssh, for example)
    # but cannot use the SSH agent or keys the git command can, so fetch with git.
    if [ -z "$source_dir" ] && [ -z "${CARGO_NET_GIT_FETCH_WITH_CLI-}" ] && command -v git >/dev/null 2>&1 && git --version >/dev/null 2>&1; then
        CARGO_NET_GIT_FETCH_WITH_CLI=true
        export CARGO_NET_GIT_FETCH_WITH_CLI
    fi
    set -- install --locked --root "$prefix"
    if [ "$no_default_features" = 1 ]; then
        set -- "$@" --no-default-features
    fi
    if [ -n "$features" ]; then
        set -- "$@" --features "$features"
    fi
    if [ -n "$source_dir" ]; then
        set -- "$@" --path "$source_dir"
    elif [ -n "$version" ]; then
        set -- "$@" --git "https://github.com/$repo.git" --tag "v$version" justless
    else
        set -- "$@" --git "https://github.com/$repo.git" justless
    fi
    cargo "$@"
}

main() {
    no_default_features=0
    features=${JUSTLESS_FEATURES-}
    if [ -n "$features" ]; then
        no_default_features=1
    fi
    # Every install builds from source, so --from-source, which once skipped a
    # prebuilt download, is accepted and ignored.
    for arg do
        shift
        case "$arg" in
            --from-source) ;;
            --lite)
                no_default_features=1
                features=
                ;;
            --core)
                no_default_features=1
                features=lang-core
                ;;
            *) set -- "$@" "$arg" ;;
        esac
    done
    case "${1-}" in
        -h|--help) usage; return ;;
    esac
    if [ "$#" -eq 0 ]; then
        for agent in codex claude agy gemini copilot windsurf; do
            if command -v "$agent" >/dev/null 2>&1; then set -- "$@" "$agent"; fi
        done
        # The Cursor CLI installs as the generic name `agent`, so detect the editor's
        # `cursor` command or the CLI's older `cursor-agent` name instead.
        if command -v cursor >/dev/null 2>&1 || command -v cursor-agent >/dev/null 2>&1; then
            set -- "$@" cursor
        fi
        if command -v opencode >/dev/null 2>&1; then
            case "$(opencode --version 2>/dev/null || true)" in
                1.*|2.*|v1.*|v2.*|"opencode 1."*|"opencode 2."*|"opencode v1."*|"opencode v2."*)
                    set -- "$@" opencode
                    ;;
            esac
        fi
        if command -v kiro >/dev/null 2>&1 || command -v kiro-cli >/dev/null 2>&1 || [ -d .kiro ]; then
            set -- "$@" kiro
        fi
        if command -v kilo >/dev/null 2>&1 || [ -d .kilocode ] || [ -d .kilo ]; then
            set -- "$@" kilo
        fi
    elif [ "$#" -eq 1 ] && [ "$1" = "--cli-only" ]; then
        shift
    fi
    agents=
    for agent do
        case "$agent" in
            codex|claude|agy|opencode|cursor|gemini|copilot|windsurf|cline|roo|kiro|kilo)
                case " $agents " in
                    *" $agent "*) ;;
                    *) agents="$agents $agent" ;;
                esac
                ;;
            *) usage >&2; return 2 ;;
        esac
    done

    if [ -n "${CARGO_INSTALL_ROOT-}" ]; then
        prefix=$CARGO_INSTALL_ROOT
    elif [ -n "${CARGO_HOME-}" ]; then
        prefix=$CARGO_HOME
    elif [ -n "${HOME-}" ]; then
        prefix="$HOME/.cargo"
    else
        echo "Set HOME, CARGO_HOME, or CARGO_INSTALL_ROOT before running this installer." >&2
        exit 1
    fi
    while [ "$prefix" != "/" ] && [ "${prefix%/}" != "$prefix" ]; do
        prefix=${prefix%/}
    done
    binary="$prefix/bin/justless"
    raw_version=${JUSTLESS_VERSION-}
    version=${raw_version#v}
    if [ -n "$raw_version" ]; then
        case "$version" in
            ""|*..*|*[!0-9A-Za-z._-]*|[!0-9]*)
                printf 'Invalid JUSTLESS_VERSION: %s (expected X.Y.Z, for example 0.1.0).\n' "$raw_version" >&2
                return 2
                ;;
        esac
    fi
    source_dir=
    case "$0" in
        */install.sh|install.sh)
            source_dir=$(CDPATH= cd -P -- "$(dirname -- "$0")" && pwd)
            ;;
    esac
    if [ -z "$source_dir" ] || [ ! -f "$source_dir/crates/justless_hooks/src/agents.rs" ] || [ ! -f "$source_dir/Cargo.toml" ]; then
        source_dir=
    fi
    # A checkout builds its own source; otherwise Cargo fetches it from GitHub.
    install_from_source
    if [ "$(command -v justless || true)" != "$binary" ]; then
        printf 'For future agent sessions, put %s first on your PATH.\n' "$prefix/bin"
    fi
    # Hooks belong to a project. In the home directory they would land in the user's
    # global agent settings, so ask for a project folder instead.
    if [ -n "$agents" ] && { { [ -n "${HOME-}" ] && [ "$PWD" = "$HOME" ]; } || [ "$PWD" = "/" ]; }; then
        echo "Justless CLI installed. Run this again inside a project folder to turn it on there,"
        echo "or run justless init --hooks --agent NAME from the project."
        return 0
    fi
    if [ -n "$agents" ]; then
        set -- init --hooks
        for agent in $agents; do set -- "$@" --agent "$agent"; done
        "$binary" "$@"
        printf 'Project hooks configured for%s. Start a new agent session in this project.\n' "$agents"
    else
        echo "Justless CLI installed. To add project hooks later, run justless init --hooks --agent NAME."
    fi
}

main "$@"
