# History and rollback

> Verified against `101895d` on 2026-11-27.

Per-skill install history: what a directory hashed to, where it came from, and how to go
back one step. Source: `crates/vikram-skills/src/history.rs`.

## What is recorded, and what is not

Only **install** records history. `Installer::record` writes a `Manifest` and a snapshot
after every successful directory, archive or git install.

`Manager::create`, `edit`, `delete`, `duplicate`, `import` and `enable`/`disable` write
**no** history. A skill you created by hand and then edited has one manifest at most (from
its install) or none. Do not treat `vikram skills history` as an audit log of edits; it is
an install log.

## Layout

```text
<state_dir>/history/<name>/history.json
<state_dir>/history/<name>/snapshots/<installed_ms>[-n]/
```

`<state_dir>` is `$VIKRAM_HOME/skills/.vikram`. The snapshot directory is keyed by the same
`installed_ms` as the manifest, with a numeric suffix when two records share a millisecond.

## `Manifest`

```rust
pub struct Manifest {
    pub name: SkillId,
    pub version: Option<String>,
    pub content_hash: String,
    pub source: Option<String>,
    pub rev: Option<String>,
    pub installed_ms: u64,
    pub files: Vec<(String, String)>,   // (relative path, per-file hash)
}
```

The log is a JSON array. `History::record` re-reads it from disk, appends, keeps the newest
20 (`HISTORY_KEEP`) and deletes the snapshots that fell off. It does not mutate
`self.entries`, so call `History::load` again if you need to observe your own write.

## Hashing

`hash_dir(&Path) -> Result<String>` is FNV-1a 64 over sorted `(relative path, bytes)` pairs,
rendered as 16 lowercase hex digits. A separator byte and a terminator are mixed in, so
`a` + `b` cannot collide with `ab`. Empty directories are not represented. It answers "did
this directory change?", not "is this content authentic" — there is no signing.

## Rollback

`History::rollback(dir)`:

1. Requires a latest manifest and a previous one; otherwise `UpdateConflict`.
2. Requires the snapshot for the previous manifest's `installed_ms`.
3. Refuses when `hash_dir(dir)` differs from the latest manifest's `content_hash` — that is
   a hand edit after install, and restoring would discard it. `UpdateConflict { name, path }`.
4. Removes every entry in the directory, then copies the snapshot back; returns the
   previous `Manifest`.

Step 4 is destructive inside the skill directory. The CLI warns before calling it when
`detect_local_changes` is true, but the method itself refuses rather than overwrites.

## CLI

| Command | Output |
| - | - |
| `vikram skills history <name>` | the latest manifest (`version`, `hash`, `source`, `rev`, `recorded`, `files`) plus `local changes: yes/no`; "no recorded history" when there is none |
| `vikram skills rollback <name> [--yes]` | restores the previous snapshot and prints its manifest. Prompts on a terminal |

Rollback never executes skill content; it only moves files.

## Gaps

- A create/edit/import path leaves no history, so rollback is unavailable for skills that
  were never installed.
- `HISTORY_KEEP` is 20 per skill, with no global cap.
- `UpdateConflict` is also raised when there is simply nothing to roll back to, which makes
  "you edited it" and "there is no previous version" the same error string.
