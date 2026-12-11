#!/usr/bin/env sh
# One-line installer / uninstaller for bash-autosuggest:
#   Install:   curl -fsSL https://raw.githubusercontent.com/akazwz/bash-autosuggest/main/install.sh | sh
#   Uninstall: curl -fsSL https://raw.githubusercontent.com/akazwz/bash-autosuggest/main/install.sh | sh -s -- --uninstall
# Options:
#   VERSION=v0.1.0   Install a specific release tag (default: latest)
#   INSTALL_DIR=...  Target directory (default: $HOME/.local/lib)
#   --update-bashrc  Append a managed loader block to ~/.bashrc (and make Bash login shells,
#                    e.g. macOS terminal windows, load ~/.bashrc if they do not already)
#   --uninstall      Remove installed .so and every managed block this script added

set -eu

REPO="akazwz/bash-autosuggest"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/lib}"
TARGET_FILE="$INSTALL_DIR/bash_autosuggest.so"
BASHRC="$HOME/.bashrc"
MARK_START="# >>> bash-autosuggest >>>"
MARK_END="# <<< bash-autosuggest <<<"
UPDATE_BASHRC=0
UNINSTALL=0

for arg in "$@"; do
    case "$arg" in
        --update-bashrc) UPDATE_BASHRC=1 ;;
        --uninstall) UNINSTALL=1 ;;
        -h|--help)
            cat <<'EOF'
Usage: install.sh [--update-bashrc | --uninstall]

Options:
  --update-bashrc  Append a managed loader block to ~/.bashrc (and make Bash login
                   shells, e.g. macOS terminal windows, load ~/.bashrc if needed)
  --uninstall      Remove bash_autosuggest.so and every managed block this script added

Environment variables:
  VERSION          Release tag to install (default: latest)
  INSTALL_DIR      Install directory (default: $HOME/.local/lib)
EOF
            exit 0
            ;;
        *)
            printf 'bash-autosuggest: unknown option: %s\n' "$arg" >&2
            exit 1
            ;;
    esac
done

# Whether a file (a Bash login profile) runs ~/.bashrc: a non-comment `.`/`source` of it, as in
# the Bash manual's `if [ -f ~/.bashrc ]; then . ~/.bashrc; fi`.
sources_bashrc() {
    grep -Eq '^[^#]*(^|[[:space:];&|({])(\.|source)[[:space:]]+[^#;&|]*\.bashrc(["'"'"'[:space:];&|)}]|$)' "$1"
}

# Whether a file already loads the builtin: a non-comment `enable -f ... bash_autosuggest`.
loads_builtin() {
    grep -Eq '^[^#]*enable[[:space:]]+(-[a-zA-Z]+[[:space:]]+)*-f[[:space:]].*bash_autosuggest' "$1"
}

# Remove the managed block (between MARK_START and MARK_END) from a file, if present,
# together with the single blank separator line the installer writes right before it, so an
# install/uninstall cycle leaves the file exactly as it was.
remove_managed_block() {
    file="$1"
    if [ ! -f "$file" ] || ! grep -Fq "$MARK_START" "$file"; then
        return 1
    fi
    tmp_rc="$(mktemp)"
    awk -v start="$MARK_START" -v end="$MARK_END" '
        skip { if ($0 == end) skip = 0; next }
        $0 == start { skip = 1; held = 0; next }
        held { print ""; held = 0 }
        $0 == "" { held = 1; next }
        { print }
        END { if (held) print "" }
    ' "$file" > "$tmp_rc"
    # Preserve symlinks and file permissions by writing back into existing file.
    cat "$tmp_rc" > "$file"
    rm -f "$tmp_rc"
    printf 'Removed managed bash-autosuggest block from %s\n' "$file"
}

# Bash login shells (every new terminal window on macOS) read the first of these files that
# exists and never read ~/.bashrc on their own.
login_profile() {
    for profile in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
        if [ -f "$profile" ]; then
            printf '%s\n' "$profile"
            return 0
        fi
    done
}

if [ "$UNINSTALL" -eq 1 ]; then
    if [ -f "$TARGET_FILE" ]; then
        rm -f "$TARGET_FILE"
        printf 'Removed %s\n' "$TARGET_FILE"
    else
        printf '%s not found (already removed).\n' "$TARGET_FILE"
    fi
    if ! remove_managed_block "$BASHRC" && [ -f "$BASHRC" ] && loads_builtin "$BASHRC"; then
        printf 'Note: found manual bash_autosuggest lines in %s; please remove them manually.\n' "$BASHRC"
    fi
    for profile in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
        if remove_managed_block "$profile" && ! grep -q '[^[:space:]]' "$profile"; then
            # Nothing but our block was in it (we created it): an empty login profile would
            # still shadow ~/.profile, so remove it entirely.
            rm -f "$profile"
            printf 'Removed empty %s\n' "$profile"
        fi
    done
    printf 'Uninstall complete. Open a new terminal or run: exec bash\n'
    exit 0
fi

OS="$(uname -s)"
RAW_ARCH="$(uname -m)"
case "$OS" in
    Linux)
        PLATFORM="linux"
        case "$RAW_ARCH" in
            x86_64|amd64) ARCH="x86_64" ;;
            aarch64|arm64) ARCH="aarch64" ;;
            *)
                printf 'bash-autosuggest: unsupported architecture: %s (build from source with cargo)\n' "$RAW_ARCH" >&2
                exit 1
                ;;
        esac
        ;;
    Darwin)
        PLATFORM="macos"
        # `uname -m` reports x86_64 under Rosetta; ask the kernel whether the CPU is Apple Silicon.
        if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = "1" ]; then
            ARCH="aarch64"
        else
            printf 'bash-autosuggest: only Apple Silicon Macs are supported (detected: %s)\n' "$RAW_ARCH" >&2
            exit 1
        fi
        ;;
    *)
        printf 'bash-autosuggest: only Linux and macOS are supported (detected: %s)\n' "$OS" >&2
        exit 1
        ;;
esac

if ! command -v bash >/dev/null 2>&1; then
    printf 'bash-autosuggest: bash not found in PATH\n' >&2
    exit 1
fi

BASH_MAJOR="$(bash -c 'echo "${BASH_VERSINFO[0]}"' 2>/dev/null || true)"
case "$BASH_MAJOR" in
    ''|*[!0-9]*) BASH_MAJOR=0 ;;
esac
if [ "$BASH_MAJOR" -lt 5 ]; then
    printf 'bash-autosuggest: Bash 5.x is required, but %s is Bash %s\n' "$(command -v bash)" "$(bash -c 'echo "$BASH_VERSION"' 2>/dev/null)" >&2
    if [ "$PLATFORM" = "macos" ]; then
        printf 'Install a modern Bash with Homebrew (brew install bash) and make sure it comes first in PATH.\n' >&2
    fi
    exit 1
fi

if ! bash -c 'help enable' 2>/dev/null | grep -q -- '-f filename'; then
    printf 'bash-autosuggest: your bash does not support loadable builtins (enable -f)\n' >&2
    exit 1
fi

ASSET="bash_autosuggest-${PLATFORM}-${ARCH}.so"
if [ -n "${VERSION:-}" ]; then
    BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
else
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
fi

TMP_DIR="$(mktemp -d)"
STAGE_FILE=""
cleanup_tmp() {
    rm -rf "$TMP_DIR"
    if [ -n "$STAGE_FILE" ]; then
        rm -f "$STAGE_FILE"
    fi
}
trap cleanup_tmp EXIT INT TERM

download() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$url" -o "$dest"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        printf 'bash-autosuggest: curl or wget is required\n' >&2
        exit 1
    fi
}

printf 'Downloading %s...\n' "$ASSET"
download "${BASE_URL}/${ASSET}" "${TMP_DIR}/${ASSET}"

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print $1 }'
    else
        shasum -a 256 "$1" | awk '{ print $1 }'
    fi
}

if [ "${SKIP_SHA256:-0}" != "1" ]; then
    if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
        printf 'bash-autosuggest: sha256sum or shasum is required to verify download (set SKIP_SHA256=1 to bypass)\n' >&2
        exit 1
    fi
    if ! download "${BASE_URL}/SHA256SUMS" "${TMP_DIR}/SHA256SUMS"; then
        printf 'bash-autosuggest: failed to download SHA256SUMS (set SKIP_SHA256=1 to bypass)\n' >&2
        exit 1
    fi
    EXPECTED="$(awk -v f="$ASSET" '$2 == f || $2 == ("*" f) { print $1; exit }' "${TMP_DIR}/SHA256SUMS")"
    if [ -z "$EXPECTED" ]; then
        printf 'bash-autosuggest: %s not found in SHA256SUMS\n' "$ASSET" >&2
        exit 1
    fi
    ACTUAL="$(sha256_of "${TMP_DIR}/${ASSET}")"
    if [ "$EXPECTED" != "$ACTUAL" ]; then
        printf 'bash-autosuggest: SHA256 mismatch!\n  expected: %s\n  actual:   %s\n' "$EXPECTED" "$ACTUAL" >&2
        exit 1
    fi
    printf 'SHA256 verified.\n'
fi

mkdir -p "$INSTALL_DIR"
# Stage in the same directory so `mv -f` is guaranteed to be a same-filesystem atomic rename(2),
# ensuring already-running Bash processes with the old .so mapped never receive SIGBUS.
STAGE_FILE="$(mktemp "$INSTALL_DIR/.bash_autosuggest.so.XXXXXX")"
cp "${TMP_DIR}/${ASSET}" "$STAGE_FILE"
chmod 755 "$STAGE_FILE"
mv -f "$STAGE_FILE" "$TARGET_FILE"
STAGE_FILE=""

printf 'Installed to %s\n' "$TARGET_FILE"

LOADER_BLOCK="${MARK_START}
if [[ \$- == *i* && \${BASH_VERSINFO[0]} -ge 5 && -f \"$TARGET_FILE\" ]]; then
    enable -f \"$TARGET_FILE\" bash_autosuggest 2>/dev/null && bash_autosuggest
fi
${MARK_END}"

# POSIX-safe so it is harmless in ~/.profile, which sh also reads.
PROFILE_BLOCK="${MARK_START}
if [ -n \"\${BASH_VERSION:-}\" ] && [ -f \"\$HOME/.bashrc\" ]; then
    . \"\$HOME/.bashrc\"
fi
${MARK_END}"

# Print the login profile that still needs to load ~/.bashrc (empty if it already does).
profile_needing_bashrc() {
    profile="$(login_profile)"
    if [ -z "$profile" ]; then
        printf '%s\n' "$HOME/.bash_profile"
    elif ! sources_bashrc "$profile"; then
        printf '%s\n' "$profile"
    fi
}

if [ "$UPDATE_BASHRC" -eq 1 ]; then
    if [ -f "$BASHRC" ] && loads_builtin "$BASHRC"; then
        printf '%s already loads bash_autosuggest; skipped modifying it.\n' "$BASHRC"
    else
        printf '\n%s\n' "$LOADER_BLOCK" >> "$BASHRC"
        printf 'Added managed loader block to %s\n' "$BASHRC"
    fi
    PROFILE="$(profile_needing_bashrc)"
    if [ -n "$PROFILE" ]; then
        printf '\n%s\n' "$PROFILE_BLOCK" >> "$PROFILE"
        printf 'Added managed block to %s so Bash login shells load ~/.bashrc\n' "$PROFILE"
    fi
    printf 'Start a new shell or run: exec bash\n'
else
    printf '\nAdd the following to your ~/.bashrc:\n\n%s\n' "$LOADER_BLOCK"
    PROFILE="$(profile_needing_bashrc)"
    if [ -f "$PROFILE" ]; then
        printf '\nBash login shells read %s, which does not load ~/.bashrc. Add this to it:\n\n%s\n' "$PROFILE" "$PROFILE_BLOCK"
    elif [ -n "$PROFILE" ]; then
        printf '\nBash login shells (e.g. macOS terminal windows) do not read ~/.bashrc. Create %s with:\n\n%s\n' "$PROFILE" "$PROFILE_BLOCK"
    fi
    printf '\nThen open a new terminal or run: exec bash\n'
fi
