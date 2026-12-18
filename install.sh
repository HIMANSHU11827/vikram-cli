#!/bin/sh
# VIKRAM installer — Linux servers and macOS hosts.
#
# What it does, in order:
#   1. detects OS and architecture, refusing anything that is not Linux or macOS
#   2. finds a binary: --bin PATH, --from/--from-url TARBALL_URL, ./target/release/vikram-os, ./vikram
#   3. installs it to <prefix>/bin/vikram
#   4. on Linux, as root: creates the `vikram` service user, installs the systemd units and
#      the tmpfiles entry, then reloads systemd (it does NOT enable or start anything)
#
# It never calls sudo itself. When it lacks the privilege for a step it prints the exact
# command to run instead and exits 0, leaving the binary installed.
#
# Re-running is safe: the binary is compared before being replaced, units are compared
# before being rewritten, and user/group/directory creation is conditional.
#
# POSIX sh only (no bashisms). `install` and `cmp` are used; both ship with Debian/Ubuntu/
# Fedora/Arch and with macOS.
#
# Usage: sh ./install.sh [options]      --help for the list.

set -eu

PROG=vikram
PREFIX=${VIKRAM_PREFIX:-}
NO_SERVICE=0
DRY_RUN=0
SKIP_CHECKSUM=0
FROM_URL=${VIKRAM_TARBALL_URL:-}
BIN_SRC=""
TMP=""
SRC=""
OS=""
ARCH=""
UNIT_CHANGED=0
REPO=${VIKRAM_REPO:-HIMANSHU11827/vikram-cli}
TAG=${VIKRAM_VERSION:-}
ADD_PATH=1
UNINSTALL=0
ENV_PREFIX=${PREFIX:-}
TERMUX=0

say() { printf '%s\n' "$*"; }
step() { printf '\n==> %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
VIKRAM installer for Linux servers and macOS hosts.

Usage: sh ./install.sh [options]

Options:
  (no flags)        Download the latest release for this OS/arch and install it
                    into ~/.local/bin (or /usr/local/bin when run as root).
  --system          Install into /usr/local -- the system-wide location.
  --prefix DIR      Install the binary into DIR/bin. Default ~/.local for a user,
                    /usr/local for root (env: VIKRAM_PREFIX)
  --version TAG     Install this release tag (e.g. v0.2.0) instead of the latest.
  --bin PATH        Install this local binary instead of downloading a release.
  --from URL        Download a .tar.gz release tarball and install the `vikram`
                    binary inside it. {os}, {arch} and {tag} are substituted.
                    (env: VIKRAM_TARBALL_URL). --from-url is an accepted alias.
  --add-to-path     Append an idempotent PATH block to your shell rc (default).
  --no-modify-path  Do not touch shell config files; print the PATH line only.
  --uninstall       Remove the installed binary (and the PATH block if present).
  --no-service      Install the binary only; do not touch systemd units.
  --dry-run         Print what would happen and change nothing.
  --skip-checksum   Skip mandatory SHA-256 verification for a published release
                    download. The download is UNVERIFIED; use only for legacy releases.
  -h, --help        This text.

One-line install:
  curl -fsSL https://raw.githubusercontent.com/HIMANSHU11827/vikram-cli/master/install.sh | sh

What it does NOT do:
  * It never runs sudo. Steps that need root are printed for you to run.
  * It does not enable or start any service. It installs units and reloads systemd;
    you choose when to turn a daemon on.

After installing on Linux:
  sudo systemctl enable --now vikram.service
  sudo journalctl -u vikram.service -f

Headless only: `vikram` with no subcommand starts the TUI, which needs a real terminal
(crates/vikram-cli/src/terminal.rs:66-69) and cannot run under systemd.
EOF
}

# ----------------------------------------------------------------- option parsing

while [ $# -gt 0 ]; do
    case $1 in
        --system)
            PREFIX=/usr/local
            shift
            ;;
        --version)
            [ $# -ge 2 ] || die "--version needs a release tag"
            TAG=$2
            shift 2
            ;;
        --version=*)
            TAG=${1#*=}
            shift
            ;;
        --add-to-path)
            ADD_PATH=1
            shift
            ;;
        --no-modify-path)
            ADD_PATH=0
            shift
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        --prefix)
            [ $# -ge 2 ] || die "--prefix needs a directory"
            PREFIX=$2
            shift 2
            ;;
        --prefix=*)
            PREFIX=${1#*=}
            shift
            ;;
        --bin)
            [ $# -ge 2 ] || die "--bin needs a path"
            BIN_SRC=$2
            shift 2
            ;;
        --bin=*)
            BIN_SRC=${1#*=}
            shift
            ;;
        --from|--from-url)
            [ $# -ge 2 ] || die "$1 needs a URL"
            FROM_URL=$2
            shift 2
            ;;
        --from=*|--from-url=*)
            FROM_URL=${1#*=}
            shift
            ;;
        --no-service)
            NO_SERVICE=1
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --skip-checksum)
            SKIP_CHECKSUM=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (try --help)"
            ;;
    esac
done

if [ -n "${TERMUX_VERSION:-}" ] || case ${ENV_PREFIX:-} in */com.termux/*) true ;; *) false ;; esac; then
    TERMUX=1
fi

if [ -z "$PREFIX" ]; then
    if [ "$TERMUX" = 1 ] && [ -n "$ENV_PREFIX" ]; then
        PREFIX=$ENV_PREFIX
    elif [ "$(id -u)" = 0 ]; then
        PREFIX=/usr/local
    else
        PREFIX=$HOME/.local
    fi
fi

case $PREFIX in
    /*) ;;
    *) die "--prefix must be an absolute path (got: $PREFIX)" ;;
esac

case $PREFIX in
    *'|'*|*'&'*|*'\'*)
        die "refusing a prefix containing | & or backslash: unit paths are rewritten with sed"
        ;;
esac

# Where this script lives, so ./target/release and packaging/systemd can be found no matter
# what the current directory is.
SCRIPT_PATH=$0
case $SCRIPT_PATH in
    */*) SCRIPT_DIR=$(cd "$(dirname "$SCRIPT_PATH")" && pwd) ;;
    *) SCRIPT_DIR=$(pwd) ;;
esac

BINDIR=$PREFIX/bin
VIKRAM_BIN=$BINDIR/vikram

PATH_MARK_BEGIN='# >>> vikram installer >>>'
PATH_MARK_END='# <<< vikram installer <<<'

path_block_line() {
    printf 'export PATH="%s:$PATH"\n' "$BINDIR"
}

add_to_path() {
    case ${SHELL:-} in
        *zsh) rc=$HOME/.zshrc ;;
        *) rc=$HOME/.bashrc ;;
    esac
    [ -f "$rc" ] || rc=$HOME/.profile
    if [ -f "$rc" ] && grep -qF "$PATH_MARK_BEGIN" "$rc"; then
        say "    PATH block already present in $rc"
        return 0
    fi
    if [ "$DRY_RUN" = 1 ]; then
        printf '    would append to %s: %s\n' "$rc" "$(path_block_line)"
        return 0
    fi
    {
        printf '\n%s\n' "$PATH_MARK_BEGIN"
        path_block_line
        printf '%s\n' "$PATH_MARK_END"
    } >> "$rc"
    say "    added $BINDIR to PATH in $rc (restart the shell or run: $(path_block_line))"
}

remove_path_block() {
    for rc in "$HOME/.bashrc" "$HOME/.zshrc" "$HOME/.profile"; do
        [ -f "$rc" ] || continue
        grep -qF "$PATH_MARK_BEGIN" "$rc" || continue
        if [ "$DRY_RUN" = 1 ]; then
            say "    would remove the PATH block from $rc"
            continue
        fi
        awk -v begin="$PATH_MARK_BEGIN" -v end="$PATH_MARK_END" '
            $0 == begin { skip = 1; next }
            $0 == end { skip = 0; next }
            !skip { print }
        ' "$rc" > "$rc.vikram.tmp" && mv "$rc.vikram.tmp" "$rc"
        say "    removed the PATH block from $rc"
    done
}

if [ "$UNINSTALL" = 1 ]; then
    step "Uninstalling $PROG"
    if [ -f "$VIKRAM_BIN" ]; then
        if [ "$DRY_RUN" = 1 ]; then
            say "    would remove $VIKRAM_BIN"
        else
            rm -f "$VIKRAM_BIN"
            say "    removed $VIKRAM_BIN"
        fi
    else
        say "    not installed at $VIKRAM_BIN"
    fi
    remove_path_block
    say ""
    say "State in \$VIKRAM_HOME was left untouched."
    exit 0
fi

# ----------------------------------------------------------------- platform

step "Detecting platform"

UNAME_S=$(uname -s 2>/dev/null || echo unknown)
if [ "$TERMUX" = 1 ]; then
    OS=android
    say "    Termux detected: installing the Android aarch64 binary inside \$PREFIX"
else
case $UNAME_S in
    Linux)
        OS=linux
        ;;
    Darwin)
        OS=darwin
        ;;
    MINGW*|MSYS*|CYGWIN*|Windows_NT|windows*)
        say ""
        die "Windows is not supported by this script.
VIKRAM builds on Windows with MSVC, but it is installed differently there:
PowerShell install steps are in docs/install.md. Come back to this script on a
Linux or macOS host (including WSL, which reports Linux)."
        ;;
    *)
        die "unsupported operating system: $UNAME_S
This script targets Linux (systemd) and macOS. See docs/install.md for other platforms."
        ;;
esac
fi

UNAME_M=$(uname -m 2>/dev/null || echo unknown)
case $UNAME_M in
    x86_64|amd64)
        ARCH=x86_64
        ;;
    aarch64|arm64)
        ARCH=aarch64
        ;;
    armv7l|armv7|armv6l)
        ARCH=armv7
        ;;
    *)
        ARCH=$UNAME_M
        warn "unrecognised architecture '$UNAME_M'; using it verbatim"
        ;;
esac

# Release target used by the prebuilt archives. The installer prefers musl on
# Linux because it is static and runs on any glibc; macOS picks the matching arch.
case "$OS/$ARCH" in
    linux/x86_64) TARGET=x86_64-unknown-linux-musl ;;
    linux/aarch64) TARGET=aarch64-unknown-linux-musl ;;
    darwin/x86_64) TARGET=x86_64-apple-darwin ;;
    darwin/aarch64) TARGET=aarch64-apple-darwin ;;
    android/aarch64) TARGET=aarch64-linux-android ;;
    *)
        TARGET=""
        ;;
esac

say "    os:   $OS"
say "    arch: $ARCH"
say "    prefix: $PREFIX"
if [ "$(id -u)" = 0 ]; then
    say "    user: root"
else
    say "    user: $(id -un) uid $(id -u) — privileged steps will be printed, not run"
fi
if [ "$DRY_RUN" = 1 ]; then
    say "    mode: dry-run (nothing will be changed)"
fi

TMP=$(mktemp -d "${TMPDIR:-/tmp}/vikram-install.XXXXXX")
trap 'rm -rf "$TMP"' EXIT HUP INT TERM

# ----------------------------------------------------------------- helpers

# run CMD... — perform a mutating command, or only print it under --dry-run.
run() {
    if [ "$DRY_RUN" = 1 ]; then
        printf '    would run: %s\n' "$*"
    else
        "$@"
    fi
}

# install_file SRC DST MODE — copy only when the content differs, so re-runs are quiet and
# systemd is not reloaded for nothing. Sets UNIT_CHANGED when it actually wrote something.
install_file() {
    if_src=$1
    if_dst=$2
    if_mode=$3

    if [ -f "$if_dst" ] && cmp -s "$if_src" "$if_dst"; then
        say "    unchanged: $if_dst"
        return 0
    fi
    if [ "$DRY_RUN" = 1 ]; then
        printf '    would install: %s -> %s (%s)\n' "$if_src" "$if_dst" "$if_mode"
        UNIT_CHANGED=1
        return 0
    fi
    install -m "$if_mode" "$if_src" "$if_dst"
    say "    installed: $if_dst"
    UNIT_CHANGED=1
}

# ----------------------------------------------------------------- find a binary

step "Locating the vikram binary"

fetch_tarball() {
    fetch_url=$(printf '%s' "$FROM_URL" | sed -e "s|{os}|$OS|g" -e "s|{arch}|$ARCH|g" -e "s|{tag}|$TAG|g")
    say "    source: $fetch_url"
    case $fetch_url in
        *.tar.gz|*.tgz) ;;
        *) die "--from must point at a .tar.gz or .tgz (got: $fetch_url)" ;;
    esac

    if [ "$DRY_RUN" = 1 ]; then
        printf '    would download: %s\n' "$fetch_url"
        SRC=$TMP/vikram
        printf '    would extract it and install %s\n' "$VIKRAM_BIN"
        return 0
    fi

    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -o "$TMP/vikram.tar.gz" "$fetch_url" ||
            die "download failed: $fetch_url"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$TMP/vikram.tar.gz" "$fetch_url" ||
            die "download failed: $fetch_url"
    else
        die "need curl or wget to download $fetch_url"
    fi

    mkdir -p "$TMP/x"
    tar -xzf "$TMP/vikram.tar.gz" -C "$TMP/x" ||
        die "could not extract $TMP/vikram.tar.gz"
    SRC=$(find "$TMP/x" -type f -name "$PROG" | head -n 1)
    [ -n "$SRC" ] || die "tarball contains no file named '$PROG'"
    chmod +x "$SRC"
    say "    extracted: $SRC"
}

download_file() {
    df_url=$1
    df_out=$2
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -o "$df_out" "$df_url"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$df_out" "$df_url"
    else
        return 1
    fi
}

compute_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "need sha256sum or shasum to verify release downloads"
    fi
}

resolve_tag() {
    if [ -n "$TAG" ]; then
        return 0
    fi
    api="https://api.github.com/repos/$REPO/releases/latest"
    say "    resolving the latest release from $REPO"
    body=$(download_file "$api" "$TMP/release.json" && cat "$TMP/release.json") || {
        die "could not query $api

Install a specific tag with --version vX.Y.Z, a local binary with --bin PATH,
or build from source: cargo build --release -p vikram-os && sh ./install.sh --bin target/release/vikram-os"
    }
    TAG=$(printf '%s' "$body" |
        sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$TAG" ] || die "the latest release response did not name a tag; use --version vX.Y.Z"
}

fetch_release() {
    [ -n "$TARGET" ] ||
        die "no prebuilt release for $OS/$ARCH.

Build from source instead:
    git clone https://github.com/$REPO.git
    cd vikram-cli
    cargo build --release --locked -p vikram-os
    sh ./install.sh --no-service"
    resolve_tag
    asset="vikram-$TAG-$TARGET.tar.gz"
    url="https://github.com/$REPO/releases/download/$TAG/$asset"
    say "    release: $TAG"
    say "    source:  $url"
    if [ "$SKIP_CHECKSUM" = 1 ]; then
        say ""
        warn "UNVERIFIED RELEASE DOWNLOAD: checksum verification is disabled."
        warn "Only use --skip-checksum with a legacy release whose checksum you verified independently."
    fi
    if [ "$DRY_RUN" = 1 ]; then
        if [ "$SKIP_CHECKSUM" = 1 ]; then
            printf '    would download and extract %s (UNVERIFIED)\n' "$asset"
        else
            printf '    would download and extract %s\n' "$asset"
        fi
        SRC=$TMP/vikram
        return 0
    fi
    download_file "$url" "$TMP/vikram.tar.gz" || die "download failed: $url

No release asset is available for $TAG/$TARGET yet. Either publish a release from
.github/workflows/release.yml, or build from source:
    git clone https://github.com/$REPO.git
    cd vikram-cli
    cargo build --release --locked -p vikram-os
    sh ./install.sh --bin target/release/vikram-os --no-service"
    # A published release must carry a checksum for its archive. Refuse to install
    # anything we cannot verify; legacy releases have the explicit --skip-checksum escape hatch.
    checksum_url="https://github.com/$REPO/releases/download/$TAG/SHA256SUMS"
    if [ "$SKIP_CHECKSUM" = 0 ]; then
        if ! download_file "$checksum_url" "$TMP/SHA256SUMS" 2>/dev/null; then
            die "could not download SHA256SUMS for $TAG; release checksum verification is required

Install a newer published release, or build from source:
    git clone https://github.com/$REPO.git
    cd vikram-cli
    cargo build --release --locked -p vikram-os
    sh ./install.sh --bin target/release/vikram-os --no-service"
        fi
        expected=$(awk -v a="$asset" '$2 == a || $2 == "*"a { print $1 }' "$TMP/SHA256SUMS" | head -n1)
        [ -n "$expected" ] || die "SHA256SUMS for $TAG has no entry for $asset; refusing to install an unverified release

Install a newer published release, or build from source:
    git clone https://github.com/$REPO.git
    cd vikram-cli
    cargo build --release --locked -p vikram-os
    sh ./install.sh --bin target/release/vikram-os --no-service"
        actual=$(compute_sha256 "$TMP/vikram.tar.gz")
        [ "$actual" = "$expected" ] ||
            die "checksum mismatch for $asset (expected $expected, got $actual)"
        say "    checksum: verified"
    fi

    # The source manifest is optional for legacy releases. When present, a SHA256SUMS
    # entry lets us verify it strictly; otherwise record that it was not covered.
    manifest_asset=SOURCE-MANIFEST.json
    manifest_url="https://github.com/$REPO/releases/download/$TAG/$manifest_asset"
    if download_file "$manifest_url" "$TMP/$manifest_asset" 2>/dev/null; then
        if [ "$SKIP_CHECKSUM" = 0 ]; then
            manifest_expected=$(awk -v a="$manifest_asset" '$2 == a || $2 == "*"a { print $1 }' "$TMP/SHA256SUMS" | head -n1)
            if [ -n "$manifest_expected" ]; then
                manifest_actual=$(compute_sha256 "$TMP/$manifest_asset")
                [ "$manifest_actual" = "$manifest_expected" ] ||
                    die "checksum mismatch for $manifest_asset (expected $manifest_expected, got $manifest_actual)"
                manifest_schema=$(sed -n 's/.*"schemaVersion"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$TMP/$manifest_asset" | head -n1)
                [ "$manifest_schema" = 1 ] ||
                    die "unsupported provenance manifest schemaVersion in $manifest_asset (expected 1)"
                manifest_tag=$(sed -n 's/.*"tag"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$TMP/$manifest_asset" | head -n1)
                [ "$manifest_tag" = "$TAG" ] ||
                    die "provenance manifest tag mismatch (expected $TAG, got $manifest_tag)"
                say "    provenance manifest: verified"
            else
                say "    provenance manifest: downloaded but not listed in SHA256SUMS (not verified)"
            fi
        else
            say "    provenance manifest: downloaded but not verified (checksum verification skipped)"
        fi
    else
        say "    provenance manifest: not published for $TAG (optional)"
    fi
    mkdir -p "$TMP/x"
    tar -xzf "$TMP/vikram.tar.gz" -C "$TMP/x" || die "could not extract $asset"
    SRC=$(find "$TMP/x" -type f -name "$PROG" | head -n 1)
    [ -n "$SRC" ] || die "$asset contains no file named '$PROG'"
    chmod +x "$SRC"
}

if [ -n "$BIN_SRC" ]; then
    [ "$SKIP_CHECKSUM" = 0 ] ||
        die "--skip-checksum only applies to a published release download, not --bin"
    [ -f "$BIN_SRC" ] || die "--bin does not exist: $BIN_SRC"
    SRC=$BIN_SRC
    say "    --bin: $SRC"
elif [ -n "$FROM_URL" ]; then
    [ "$SKIP_CHECKSUM" = 0 ] ||
        die "--skip-checksum only applies to a published release download, not --from"
    fetch_tarball
else
    for candidate in "$SCRIPT_DIR/target/release/$PROG" "$SCRIPT_DIR/$PROG" "$SCRIPT_DIR/bin/$PROG"; do
        if [ -f "$candidate" ]; then
            [ "$SKIP_CHECKSUM" = 0 ] ||
                die "--skip-checksum only applies to a published release download, not a local build"
            SRC=$candidate
            say "    found: $SRC"
            break
        fi
    done
    if [ -z "$SRC" ]; then
        say "    no local build found; downloading a prebuilt release"
        fetch_release
    fi
fi

# ----------------------------------------------------------------- install binary

step "Installing the binary"

run mkdir -p "$BINDIR"

if [ "$DRY_RUN" = 0 ] && [ -f "$VIKRAM_BIN" ] && cmp -s "$SRC" "$VIKRAM_BIN"; then
    say "    already installed and identical: $VIKRAM_BIN"
else
    install_file "$SRC" "$VIKRAM_BIN" 0755
fi

if [ "$DRY_RUN" = 0 ]; then
    "$VIKRAM_BIN" --version || die "$VIKRAM_BIN --version failed — is this the right binary?"
fi

case ":$PATH:" in
    *":$BINDIR:"*)
        ;;
    *)
        say ""
        say "    $BINDIR is not in PATH for this shell."
        say "    Add it with:"
        say "        $(path_block_line)"
        say "    or re-run with --add-to-path to write it to your shell rc."
        ;;
esac
if [ "$ADD_PATH" = 1 ]; then
    add_to_path
fi

# ----------------------------------------------------------------- systemd units

print_manual_units() {
    say ""
    say "This step needs root. Nothing was changed. Run:"
    say ""
    if [ "$PREFIX" = /usr/local ]; then
        printf '    sudo groupadd --system %s\n' "$PROG"
        printf '    sudo useradd --system --gid %s --home-dir /var/lib/%s --no-create-home \\\n' "$PROG" "$PROG"
        printf '        --shell /usr/sbin/nologin %s\n' "$PROG"
        printf '    sudo install -m 0644 %s/packaging/systemd/vikram.service /etc/systemd/system/vikram.service\n' "$SCRIPT_DIR"
        printf '    sudo install -m 0644 %s/packaging/systemd/vikram-gateway.service /etc/systemd/system/vikram-gateway.service\n' "$SCRIPT_DIR"
        printf '    sudo install -m 0644 %s/packaging/systemd/vikram.tmpfiles /etc/tmpfiles.d/vikram.conf\n' "$SCRIPT_DIR"
        printf '    sudo systemd-tmpfiles --create /etc/tmpfiles.d/vikram.conf\n'
        printf '    sudo systemctl daemon-reload\n'
        printf '    sudo systemctl enable --now vikram.service\n'
    else
        say "    sudo sh $SCRIPT_PATH --prefix $PREFIX"
        say ""
        say "    (re-running as root is required here: the unit files hardcode the binary path"
        say "     and must be rewritten for $VIKRAM_BIN)"
    fi
    say ""
}

if [ "$OS" != linux ]; then
    step "Service installation"
    if [ "$OS" = android ]; then
        say "    Termux: no service. Start the daemon with 'vikram daemon' or use termux-services."
    else
        say "    macOS: this script installs no service."
        say "    Use 'vikram daemon install' as the user that should own the daemon; it writes"
        say "    ~/Library/LaunchAgents/dev.vikram.daemon.plist"
        say "    (crates/vikram-daemon/src/service.rs)."
    fi
    say ""
    say "Done. Binary: $VIKRAM_BIN"
    exit 0
fi

# A user-prefix install is a personal install: no service user, no system units.
case $PREFIX in
    "$HOME"/*)
        if [ "$NO_SERVICE" = 0 ]; then
            say ""
            say "    user install ($PREFIX): skipping systemd units."
            say "    run 'vikram daemon install' if you want a per-user service."
        fi
        NO_SERVICE=1
        ;;
esac
# Running from a piped script has no repo checkout beside it, so the unit files
# are not available; install the binary and say so instead of failing.
if [ "$NO_SERVICE" = 0 ] && [ ! -d "$SCRIPT_DIR/packaging/systemd" ]; then
    say ""
    say "    packaging/systemd is not next to this script (piped install); skipping units."
    say "    clone the repository and re-run ./install.sh --system to install the service."
    NO_SERVICE=1
fi

if [ "$NO_SERVICE" = 1 ]; then
    step "Service installation"
    say "    --no-service: skipped. Unit files live in $SCRIPT_DIR/packaging/systemd/"
    say ""
    say "Done. Binary: $VIKRAM_BIN"
    exit 0
fi

step "Service user and systemd units"

[ -d "$SCRIPT_DIR/packaging/systemd" ] ||
    die "packaging/systemd not found next to this script ($SCRIPT_DIR/packaging/systemd)"

if [ "$(id -u)" != 0 ]; then
    print_manual_units
    say "Done. Binary: $VIKRAM_BIN"
    exit 0
fi

# Service account. --no-create-home: /var/lib/vikram is created by tmpfiles with the mode
# the units expect, so useradd must not seed it with a home skeleton.
if grep -q "^$PROG:" /etc/group 2>/dev/null; then
    say "    group $PROG: exists"
else
    run groupadd --system "$PROG"
fi

if grep -q "^$PROG:" /etc/passwd 2>/dev/null; then
    say "    user $PROG: exists"
else
    NOLOGIN=$(command -v nologin || echo /usr/sbin/nologin)
    run useradd --system --gid "$PROG" --home-dir "/var/lib/$PROG" \
        --no-create-home --shell "$NOLOGIN" "$PROG"
fi

# Render + install the units. A non-default prefix is substituted into every ExecStart.
render_unit() {
    ru_src=$1
    ru_dst=$2
    if [ "$PREFIX" = /usr/local ]; then
        install_file "$ru_src" "$ru_dst" 0644
    else
        ru_tmp=$TMP/$(basename "$ru_src")
        sed "s|/usr/local/bin/vikram|$VIKRAM_BIN|g" "$ru_src" > "$ru_tmp"
        install_file "$ru_tmp" "$ru_dst" 0644
    fi
}

run mkdir -p /etc/systemd/system /etc/tmpfiles.d
render_unit "$SCRIPT_DIR/packaging/systemd/vikram.service" /etc/systemd/system/vikram.service
render_unit "$SCRIPT_DIR/packaging/systemd/vikram-gateway.service" \
    /etc/systemd/system/vikram-gateway.service
install_file "$SCRIPT_DIR/packaging/systemd/vikram.tmpfiles" /etc/tmpfiles.d/vikram.conf 0644

# Creates /var/lib/vikram and /etc/vikram plus the empty env files if they are missing.
# Safe to repeat: the 'f' entries never truncate an existing env file.
if command -v systemd-tmpfiles >/dev/null 2>&1; then
    run systemd-tmpfiles --create /etc/tmpfiles.d/vikram.conf
else
    warn "systemd-tmpfiles not found; create /var/lib/vikram (0700 vikram:vikram) by hand"
fi

if command -v systemctl >/dev/null 2>&1; then
    if [ "$UNIT_CHANGED" = 1 ]; then
        run systemctl daemon-reload
    else
        say "    units unchanged; daemon-reload skipped"
    fi
else
    warn "systemctl not found (container?); units installed but systemd cannot reload them"
fi

step "Done"
say "    binary:      $VIKRAM_BIN"
say "    state:       /var/lib/vikram   (VIKRAM_HOME)"
say "    config:      /etc/vikram/vikram.env   (provider keys)"
say "    gateway env: /etc/vikram/gateway.env  (GATEWAY_WEBHOOK_BIND, platform tokens)"
say ""
say "    Nothing was enabled or started. When ready:"
say ""
say "      sudo systemctl enable --now vikram.service"
say "      sudo systemctl status vikram.service"
say "      sudo journalctl -u vikram.service -f"
say ""
say "    Add an API key first, or the daemon starts but every turn fails:"
say ""
say "      sudoedit /etc/vikram/vikram.env"
say ""
say "    The TUI is not a service: run 'vikram' on a real terminal instead."
say "    docs/vm.md covers the rest of the server story."
