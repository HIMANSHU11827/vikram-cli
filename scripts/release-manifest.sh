#!/usr/bin/env bash
# release-manifest.sh — generate the deterministic source manifest for a release.
#
# Usage: scripts/release-manifest.sh TAG COMMIT OUTPUT
#
# The manifest inventories files tracked by COMMIT in stable path order. It
# excludes common secret and build-output locations; because the inventory comes
# from Git, untracked files and target/ contents can never enter the manifest.
set -euo pipefail

if [ "$#" -ne 3 ]; then
    echo "usage: $0 TAG COMMIT OUTPUT" >&2
    exit 2
fi

TAG=$1
COMMIT=$2
OUTPUT=$3
if [ -z "$TAG" ] || [ -z "$COMMIT" ] || [ -z "$OUTPUT" ]; then
    echo "usage: $0 TAG COMMIT OUTPUT" >&2
    exit 2
fi

ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"
COMMIT=$(git rev-parse --verify "${COMMIT}^{commit}")

command -v python3 >/dev/null 2>&1 || {
    echo "error: python3 is required to generate SOURCE-MANIFEST.json" >&2
    exit 1
}

python3 - "$TAG" "$COMMIT" "$OUTPUT" <<'PY'
import json
import os
import subprocess
import sys

tag, commit, output = sys.argv[1:]
raw = subprocess.check_output(
    ["git", "ls-tree", "-r", "--name-only", "-z", commit]
)
paths = sorted(p.decode("utf-8", "surrogateescape") for p in raw.split(b"\0") if p)

excluded_dirs = {"target", "build", "dist", "node_modules"}
excluded_names = {
    ".netrc", ".npmrc", ".pypirc", "credentials.json", "id_dsa",
    "id_ecdsa", "id_ed25519", "id_rsa",
}

def included(path):
    parts = path.lower().split("/")
    if any(part in excluded_dirs for part in parts[:-1]):
        return False
    name = parts[-1]
    if name in excluded_names or name.startswith(".env"):
        return False
    if name.endswith((".pem", ".key", ".p12", ".pfx")):
        return False
    return True

files = [path for path in paths if included(path)]
manifest = {
    "schemaVersion": 1,
    "tag": tag,
    "commit": commit,
    "files": files,
}
parent = os.path.dirname(os.path.abspath(output))
os.makedirs(parent, exist_ok=True)
temporary = output + ".tmp"
with open(temporary, "w", encoding="utf-8", newline="\n") as handle:
    json.dump(manifest, handle, indent=2, ensure_ascii=False)
    handle.write("\n")
os.replace(temporary, output)
PY
