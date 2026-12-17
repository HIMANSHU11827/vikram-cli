#!/usr/bin/env bash
# test-release-provenance.sh — offline regression checks for release verification.
#
# The installer is exercised against a fake curl, so these checks never reach the
# network. The manifest check uses the current Git commit as its source tree.
set -euo pipefail

ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
WORK=$(mktemp -d "${TMPDIR:-/tmp}/vikram-provenance-test.XXXXXX")
trap 'rm -rf -- "$WORK"' EXIT INT TERM

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

LAST_FAILURE_CODE=0

mkdir -p "$WORK/bin" "$WORK/payload" "$WORK/script"
COMMIT=$(git -C "$ROOT" rev-parse HEAD)
cat >"$WORK/payload/vikram" <<'EOF'
#!/bin/sh
if [ "${1:-}" = "--version" ]; then
    echo "vikram 0.0.0-test"
    exit 0
fi
exit 0
EOF
chmod +x "$WORK/payload/vikram"
tar -czf "$WORK/release.tar.gz" -C "$WORK/payload" vikram
cp "$ROOT/install.sh" "$WORK/script/install.sh"
cat >"$WORK/manifest.json" <<EOF
{"schemaVersion":1,"tag":"v9.9.9","commit":"$COMMIT","files":["Cargo.toml"]}
EOF

cat >"$WORK/bin/curl" <<'EOF'
#!/usr/bin/env bash
set -u
out=""
url=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o)
            out=$2
            shift 2
            ;;
        -*)
            shift
            ;;
        *)
            url=$1
            shift
            ;;
    esac
done
printf '%s\n' "$url" >>"$FAKE_CURL_LOG"
case "$url" in
    */SHA256SUMS)
        case "${FAKE_CURL_MODE:-}" in
            missing)
                exit 22
                ;;
            missing-entry)
                printf '%064d  some-other-release.tar.gz\n' 0 >"$out"
                exit 0
                ;;
            mismatch)
                asset=$(cat "$FAKE_ASSET_FILE")
                printf '%064d  %s\n' 0 "$asset" >"$out"
                exit 0
                ;;
            ok)
                asset=$(cat "$FAKE_ASSET_FILE")
                actual=$(sha256sum "$FAKE_ARCHIVE" | awk '{print $1}')
                manifest_actual=$(sha256sum "$FAKE_MANIFEST" | awk '{print $1}')
                printf '%s  %s\n%s  %s\n' "$actual" "$asset" "$manifest_actual" "SOURCE-MANIFEST.json" >"$out"
                exit 0
                ;;
            *)
                exit 22
                ;;
        esac
        ;;
    */SOURCE-MANIFEST.json)
        if [ "${FAKE_CURL_MODE:-}" = "ok" ]; then
            cp "$FAKE_MANIFEST" "$out"
            exit 0
        fi
        exit 22
        ;;
    *)
        basename "$url" >"$FAKE_ASSET_FILE"
        cp "$FAKE_ARCHIVE" "$out"
        ;;
esac
EOF
chmod +x "$WORK/bin/curl"

export FAKE_ARCHIVE="$WORK/release.tar.gz"
export FAKE_MANIFEST="$WORK/manifest.json"
export FAKE_ASSET_FILE="$WORK/asset.txt"
export FAKE_CURL_LOG="$WORK/curl.log"

run_installer() {
    mode=$1
    shift
    export FAKE_CURL_MODE=$mode
    : >"$FAKE_CURL_LOG"
    PATH="$WORK/bin:$PATH" sh "$WORK/script/install.sh" \
        --version v9.9.9 \
        --prefix "$WORK/prefix" \
        --no-service \
        --no-modify-path \
        "$@"
}

expect_failure() {
    mode=$1
    shift
    if run_installer "$mode" "$@" >"$WORK/out" 2>"$WORK/err"; then
        cat "$WORK/out" >&2
        cat "$WORK/err" >&2
        fail "installer unexpectedly succeeded in mode $mode"
    else
        LAST_FAILURE_CODE=$?
    fi
}

expect_failure missing
grep -q 'SHA256SUMS' "$WORK/out" "$WORK/err" ||
    fail "missing SHA256SUMS error does not name SHA256SUMS"
grep -qi 'build from source' "$WORK/out" "$WORK/err" ||
    fail "missing SHA256SUMS error does not explain the source-build fallback"

expect_failure missing-entry
grep -q 'SHA256SUMS' "$WORK/out" "$WORK/err" ||
    fail "missing asset entry error does not name SHA256SUMS"

expect_failure mismatch
[ "$LAST_FAILURE_CODE" -eq 1 ] ||
    fail "checksum mismatch exited $LAST_FAILURE_CODE instead of 1"
grep -qi 'mismatch' "$WORK/out" "$WORK/err" ||
    fail "checksum mismatch is not reported as a mismatch"
[ ! -e "$WORK/prefix/bin/vikram" ] ||
    fail "checksum mismatch installed a binary"
printf 'PASS: fatal checksum mismatch exited %s and installed no binary\n' "$LAST_FAILURE_CODE"

run_installer ok >"$WORK/out" 2>"$WORK/err"
grep -q 'checksum: verified' "$WORK/out" ||
    fail "successful checksum verification was not reported"
grep -q 'provenance manifest: verified' "$WORK/out" ||
    fail "published provenance manifest was not verified"

run_installer missing --skip-checksum >"$WORK/out" 2>"$WORK/err"
grep -qi 'UNVERIFIED' "$WORK/out" "$WORK/err" ||
    fail "--skip-checksum did not print a loud UNVERIFIED warning"

run_installer ok --dry-run >"$WORK/out" 2>"$WORK/err"
[ ! -s "$FAKE_CURL_LOG" ] ||
    fail "release dry-run attempted a network download"
grep -q 'would download and extract' "$WORK/out" ||
    fail "release dry-run did not report the planned download"

: >"$FAKE_CURL_LOG"
PATH="$WORK/bin:$PATH" sh "$WORK/script/install.sh" \
    --from-url https://example.invalid/vikram.tar.gz \
    --dry-run \
    --prefix "$WORK/prefix" \
    --no-service \
    --no-modify-path >"$WORK/out" 2>"$WORK/err"
[ ! -s "$FAKE_CURL_LOG" ] ||
    fail "--from-url dry-run attempted a network download"
grep -q 'would download: https://example.invalid/vikram.tar.gz' "$WORK/out" ||
    fail "--from-url alias did not enter the custom download dry-run path"

if run_installer missing --skip-checksum --from-url "$FAKE_ARCHIVE" >"$WORK/out" 2>"$WORK/err"; then
    fail "--skip-checksum was honoured for a custom --from download"
fi
grep -qi 'release download' "$WORK/out" "$WORK/err" ||
    fail "--skip-checksum misuse does not explain that it only applies to release downloads"

if PATH="$WORK/bin:$PATH" sh "$WORK/script/install.sh" \
    --skip-checksum \
    --bin "$WORK/payload/vikram" \
    --prefix "$WORK/bin-prefix" \
    --no-service \
    --no-modify-path >"$WORK/out" 2>"$WORK/err"; then
    fail "--skip-checksum was honoured for --bin"
fi
grep -qi 'release download' "$WORK/out" "$WORK/err" ||
    fail "--skip-checksum with --bin does not explain that it only applies to release downloads"
[ ! -e "$WORK/bin-prefix/bin/vikram" ] ||
    fail "--skip-checksum with --bin installed a binary"

mkdir -p "$WORK/local-script/target/release"
cp "$ROOT/install.sh" "$WORK/local-script/install.sh"
cp "$WORK/payload/vikram" "$WORK/local-script/target/release/vikram"
if PATH="$WORK/bin:$PATH" sh "$WORK/local-script/install.sh" \
    --skip-checksum \
    --prefix "$WORK/local-prefix" \
    --no-service \
    --no-modify-path >"$WORK/out" 2>"$WORK/err"; then
    fail "--skip-checksum was honoured for a local build"
fi
grep -qi 'release download' "$WORK/out" "$WORK/err" ||
    fail "--skip-checksum with a local build does not explain that it only applies to release downloads"
[ ! -e "$WORK/local-prefix/bin/vikram" ] ||
    fail "--skip-checksum with a local build installed a binary"

MANIFEST_SCRIPT="$ROOT/scripts/release-manifest.sh"
[ -f "$MANIFEST_SCRIPT" ] || fail "scripts/release-manifest.sh does not exist"
"$MANIFEST_SCRIPT" v9.9.9 "$COMMIT" "$WORK/manifest-1.json" >"$WORK/manifest-1.log"
"$MANIFEST_SCRIPT" v9.9.9 "$COMMIT" "$WORK/manifest-2.json" >"$WORK/manifest-2.log"
cmp -s "$WORK/manifest-1.json" "$WORK/manifest-2.json" ||
    fail "manifest generation is not deterministic"
python3 - "$WORK/manifest-1.json" "$COMMIT" <<'PY'
import json
import sys

manifest_path, commit = sys.argv[1:]
with open(manifest_path, encoding="utf-8") as handle:
    manifest = json.load(handle)
assert manifest["schemaVersion"] == 1, manifest
assert manifest["tag"] == "v9.9.9", manifest
assert manifest["commit"] == commit, manifest
files = manifest["files"]
assert isinstance(files, list) and files, manifest
assert files == sorted(files), "manifest files are not sorted"
assert all(isinstance(path, str) for path in files), manifest
assert "Cargo.toml" in files, manifest
assert not any(path == "target" or path.startswith("target/") for path in files), manifest
assert not any(path.startswith(("build/", "dist/", "node_modules/")) for path in files), manifest
assert not any(path.endswith((".pem", ".key", ".p12", ".pfx")) for path in files), manifest
PY

FIXTURE="$WORK/fixture"
mkdir -p "$FIXTURE/scripts" "$FIXTURE/src" "$FIXTURE/target" "$FIXTURE/build" "$FIXTURE/dist" "$FIXTURE/node_modules"
cp "$MANIFEST_SCRIPT" "$FIXTURE/scripts/release-manifest.sh"
printf 'tracked source\n' >"$FIXTURE/src/main.rs"
printf 'tracked env\n' >"$FIXTURE/.env"
printf 'tracked env local\n' >"$FIXTURE/.env.local"
printf 'tracked env rc\n' >"$FIXTURE/.envrc"
printf 'tracked pem\n' >"$FIXTURE/private.pem"
printf 'tracked key\n' >"$FIXTURE/private.key"
printf 'tracked p12\n' >"$FIXTURE/private.p12"
printf 'tracked pfx\n' >"$FIXTURE/private.pfx"
printf 'tracked credentials\n' >"$FIXTURE/credentials.json"
printf 'tracked netrc\n' >"$FIXTURE/.netrc"
printf 'tracked ssh key\n' >"$FIXTURE/id_ed25519"
printf 'tracked target\n' >"$FIXTURE/target/output.bin"
printf 'tracked build\n' >"$FIXTURE/build/output.bin"
printf 'tracked dist\n' >"$FIXTURE/dist/output.bin"
printf 'tracked dependency\n' >"$FIXTURE/node_modules/output.bin"
git -C "$FIXTURE" init --quiet
git -C "$FIXTURE" config user.name "Release Test"
git -C "$FIXTURE" config user.email "release-test@example.invalid"
git -C "$FIXTURE" add .
git -C "$FIXTURE" commit --quiet -m fixture
printf 'untracked secret\n' >"$FIXTURE/untracked-secret.txt"
FIXTURE_COMMIT=$(git -C "$FIXTURE" rev-parse HEAD)
"$FIXTURE/scripts/release-manifest.sh" v1.2.3 "$FIXTURE_COMMIT" "$WORK/manifest-fixture.json"
python3 - "$WORK/manifest-fixture.json" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    manifest = json.load(handle)
files = manifest["files"]
assert "src/main.rs" in files, manifest
assert "scripts/release-manifest.sh" in files, manifest
excluded = {
    ".env", ".env.local", ".envrc", "private.pem", "private.key",
    "private.p12", "private.pfx", "credentials.json", ".netrc", "id_ed25519",
    "target/output.bin", "build/output.bin", "dist/output.bin",
    "node_modules/output.bin", "untracked-secret.txt",
}
assert not excluded.intersection(files), manifest
PY
printf 'PASS: manifest excluded secret-like and build-output paths\n'

printf 'PASS: release provenance regression checks\n'
