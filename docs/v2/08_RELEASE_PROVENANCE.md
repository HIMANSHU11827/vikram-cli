# Release provenance and compatibility

This note closes the release-verification and scheduled-compatibility comparison
rows A26 and A27 in `docs/v2/05_MINIMAX_CODE_COMPARISON.md`. It compares the
MiniMax Code reference clone with Vikram before and after this change.

## Sources

- MiniMax Code: `release/public-source.json:1-3` in the reference clone. Its
  public source manifest has `schemaVersion` and a `files` array of source
  paths.
- MiniMax Code: `.github/workflows/compatibility.yml:1-44` in the reference
  clone. It has a weekly schedule and manual dispatch, runs a hosted-OS matrix,
  and uploads verification output with seven-day retention.
- Vikram before this change (commit `b518e0f`): `install.sh:463-476`.
  The checksum block treated `SHA256SUMS` as optional and continued when the file
  or the selected asset's entry was absent.
- Vikram release pipeline: `.github/workflows/release.yml`, especially the
  `SHA256SUMS` and `publish GitHub release` jobs.
- Vikram pull-request pipeline: `.github/workflows/ci.yml`. Before this change,
  it had a build OS matrix but no scheduled compatibility job.

## Release download verification: before and after

### Before

The published-release path downloaded `SHA256SUMS` on a best-effort basis. If
that download failed, the installer silently continued. If `SHA256SUMS` was
present but did not contain the selected archive, it also continued. Only an
entry that was present and matched stopped the install with a checksum
mismatch.

### After

For a prebuilt archive selected from a published Vikram release:

1. `SHA256SUMS` must download successfully.
2. `SHA256SUMS` must contain an entry for the exact archive being installed.
3. The archive's SHA-256 digest must match that entry. A mismatch remains fatal.
4. The installer uses `sha256sum` when available and `shasum -a 256` as the
   macOS-compatible fallback.

A missing checksum file or missing asset entry now fails with instructions to
install a newer published release or build the binary from source.

The only escape hatch is the explicit `--skip-checksum` option. It is listed
in `install.sh --help`, prints an **UNVERIFIED** warning, and is accepted only
for the automatic published-release download path. It is rejected for
`--bin`, `--from`/`--from-url`, and local-build installation. The risk is
that an unverified archive can be tampered with or replaced; users should use
it only for a legacy release whose digest they verified independently.

A checksum mismatch exits with status 1 before the archive is extracted or
copied, so it installs no binary. The regression test also checks that
`--skip-checksum` cannot be combined with `--bin`, a custom `--from` URL, or
a local build.

If `SOURCE-MANIFEST.json` is published beside the archive, the installer also
checks it. New releases include it in `SHA256SUMS`, so its digest,
`schemaVersion`, and release tag can be checked strictly. The manifest itself
remains optional for legacy releases, where no manifest is published.

## Source provenance manifest

`scripts/release-manifest.sh TAG COMMIT OUTPUT` generates the release asset
`SOURCE-MANIFEST.json`. It reads the file tree at the supplied Git commit, so
the result describes the source used for the release rather than incidental
files in the runner workspace. File paths are sorted, and the JSON has stable
field order and formatting.

The Vikram manifest follows the MiniMax public-source shape and adds release
identity:

```json
{
  "schemaVersion": 1,
  "tag": "vX.Y.Z",
  "commit": "<full commit id>",
  "files": [
    "Cargo.lock",
    "Cargo.toml",
    "..."
  ]
}
```

The `files` array contains tracked paths only. It does not contain file
contents, secrets, untracked files, build outputs, or the `target/` directory.
The exclusion rules cover `.env*` paths, `.pem`, `.key`, `.p12`, and
`.pfx` suffixes, common credential files such as `.netrc`,
`credentials.json`, and SSH private-key names. The self-test creates an
isolated temporary Git repository containing tracked secret-like files and
untracked files, then verifies that none appear in the generated manifest.

The generator uses Python's JSON encoder rather than a hand-written shell JSON
escaping layer. Python 3 is therefore an explicit release-runner dependency,
not an incidental local-machine assumption. The provenance job provisions it
with:

```sh
sudo apt-get update
sudo apt-get install --yes --no-install-recommends python3
python3 --version
```

The release workflow generates the manifest before writing `SHA256SUMS`, so
the checksum file covers both the platform archives and the manifest:

```sh
scripts/release-manifest.sh "$TAG" "$COMMIT" dist/SOURCE-MANIFEST.json
(cd dist && sha256sum -- * > SHA256SUMS)
```

The release job then uploads `SOURCE-MANIFEST.json` and the combined
`SHA256SUMS` file beside the platform archives.

## Scheduled compatibility matrix

`.github/workflows/compatibility.yml` runs weekly and on manual dispatch. Its
matrix covers:

- `ubuntu-latest`
- `macos-latest`
- `windows-latest`

Each job crosses the three operating systems with both stable and beta Rust
toolchains, using the Rust cache conventions from `.github/workflows/ci.yml`,
then runs:

- `cargo fmt --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --locked`
- `cargo test --locked -p vikram-acp`
- `cargo test --locked -p vikram-cli acp`
- `sh ./install.sh --help`
- an `install.sh --dry-run` invocation

The dry-run command uses the runner's POSIX shell on Linux and macOS. On
Windows, the installer deliberately rejects the unsupported platform, so the
smoke check requires that documented refusal instead of treating it as a
successful installation.

Every matrix job uploads its logs as a workflow artifact with seven-day
retention. The workflow has read-only repository permissions, publishes
nothing, requires no secrets, and has no pull-request trigger, so it never
runs for a fork PR.

## Known limitation

`SOURCE-MANIFEST.json` exists only for releases published after this change.
Historical release assets do not gain a manifest retroactively. Their archives
also predate the mandatory checksum rule, so installing one may require the
explicit `--skip-checksum` escape hatch after independently verifying its
digest.
