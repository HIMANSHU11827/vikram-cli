# History and rollback

Every mutating operation on a skill directory (create, edit, delete, install, import, rollback) is
recorded in a per-skill history log under the state directory. History is the audit trail and the
rollback mechanism.

## Where history lives

- `<state_dir>/history/<skill-name>/` — one directory per skill.
- `History::load(name)` / `History::load_in(state_dir, name)` read the log.
- `History::entries()` returns the recorded manifests in order.
- `History::latest()` / `History::previous()` return the most recent and the one before it.

## Manifest

`Manifest` records: `name`, optional `version`, `content_hash` (`hash_dir`), `source`, `rev`,
`installed_ms`, and `files: Vec<(relative path, per-file hash)>`. The log itself is
`<state_dir>/history/<skill-name>/history.json`, with snapshots under `.../<skill-name>/snapshots/`.
`History::record(Manifest)` appends and persists.

## Hashing

`hash_dir(&Path) -> Result<String>` computes an FNV-1a 64 hash over the directory contents, as 16
lowercase hex digits. It is deterministic: the same bytes produce the same hash regardless of file
order. Only file contents are hashed; metadata (mtime, mode) is not.

## Rollback

- `History::detect_local_changes(dir) -> Result<bool>` compares the current directory hash to the
  latest manifest.
- `History::snapshot(dir, at_ms) -> Result<Vec<(String, String)>>` records a manifest and snapshot
  for the current state, returning per-file hashes.
- `History::rollback(dir) -> Result<Manifest>` restores the previous snapshot, refusing to clobber
  local edits.

CLI: `vikram skills rollback <name> [--yes]` restores the previous version and prints the new hash.

## CLI usage

- `vikram skills history <name>` — print the manifest list.
- `vikram skills rollback <name> [--yes]` — restore previous version.

## Non-negotiables

- Rollback never executes skill content. It only restores files.
- A rollback that finds no previous version is an error, not a no-op.
- Hashing covers canonical content, not `Frontmatter.raw` (see R1 in the contract).
