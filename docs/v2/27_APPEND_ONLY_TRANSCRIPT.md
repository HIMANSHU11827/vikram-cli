# Append-only session transcript

Status: implemented in the kernel layer only. The loop and CLI do not write transcript entries yet.

## Problem

`KernelStore::save_session_state` (`crates/vikram-kernel/src/store.rs`) overwrites one
`session_state` row per session. The stored transcript is a snapshot of the whole conversation,
so a resume restores exactly the last snapshot, and a branch can only be made by copying
session-scoped rows under a new session id. History cannot be extended at an earlier point
without rewriting what was stored before.

## Shape

Two new SQLite tables, added next to the existing `session_state` snapshot table:

```sql
CREATE TABLE IF NOT EXISTS session_transcript_entries (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    parent_id TEXT,
    kind TEXT NOT NULL,
    ts_ms INTEGER NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_session_transcript_entries_session
    ON session_transcript_entries(session_id, ts_ms);

CREATE TABLE IF NOT EXISTS session_transcript_heads (
    session_id TEXT PRIMARY KEY,
    leaf_id TEXT,
    updated_ms INTEGER NOT NULL
);
```

- `session_transcript_entries` is the log. One row per entry, never updated, never rewritten.
- `session_transcript_entries.parent_id` names the entry the row was appended after. A root
  entry has `parent_id = NULL`.
- `session_transcript_entries.kind` is one of `message`, `compaction`, `summary`,
  `branch_marker`.
- `session_transcript_heads.leaf_id` is the session's current leaf pointer.

## Semantics

- **Append** creates a child of the current leaf and advances the leaf. The entry insert and the
  leaf update run in one `IMMEDIATE` transaction, so the log and the pointer can never disagree.
- **Branch** (`branch_transcript`) moves the leaf pointer to an earlier entry. Stored entries are
  not modified or deleted, so the abandoned path stays readable through
  `transcript_path_at(session_id, old_leaf_id)`.
- **Read** (`transcript_path`) walks parent links from the current leaf back to the root and
  returns the path in root-to-leaf order. `transcript_path_at` does the same for a named entry.
- **Idempotent append**: `append_transcript_entry_with_id` takes a caller-chosen entry id.
  Re-appending an id that is already stored returns the stored entry unchanged instead of writing
  a second copy, so recovery can retry an append it is not sure about.
- A missing leaf, a missing parent, a cycle in the parent chain, or an unknown entry kind is a
  `KernelError::InvalidState` / `KernelError::NotFound` failure, not a silently short path.

## API

All methods live on `KernelStore` in `crates/vikram-kernel/src/store.rs` and are re-exported
from `vikram_kernel`:

```rust
pub async fn append_transcript_entry(
    &self,
    session_id: &str,
    kind: TranscriptEntryKind,
    payload: &serde_json::Value,
    ts_ms: u64,
) -> Result<TranscriptEntry, KernelError>;

pub async fn append_transcript_entry_with_id(
    &self,
    session_id: &str,
    entry_id: Option<&str>,
    kind: TranscriptEntryKind,
    payload: &serde_json::Value,
    ts_ms: u64,
) -> Result<TranscriptEntry, KernelError>;

pub async fn branch_transcript(
    &self,
    session_id: &str,
    entry_id: &str,
) -> Result<(), KernelError>;

pub async fn transcript_path(
    &self,
    session_id: &str,
) -> Result<Vec<TranscriptEntry>, KernelError>;

pub async fn transcript_path_at(
    &self,
    session_id: &str,
    leaf_id: &str,
) -> Result<Vec<TranscriptEntry>, KernelError>;

pub async fn transcript_leaf(
    &self,
    session_id: &str,
) -> Result<Option<String>, KernelError>;
```

`TranscriptEntry { id, parent_id, kind, ts_ms, payload }` is the stored entry.

## Durability

The store runs on SQLite WAL with `synchronous = NORMAL`. The entry row and the leaf pointer are
committed in the same transaction, so a close/reopen finds both. `transcript_path` after a reopen
returns the same root-to-leaf path, and `transcript_leaf` returns the same leaf id.

## Redaction

Payloads are passed through `redact_json_value` before they are serialized into the log, the same
helper the effect journal uses. A payload holding a provider token or a value under a sensitive key
is stored redacted.

## Migration on an older database

Both tables are created with `CREATE TABLE IF NOT EXISTS` inside the existing migration batch in
`open_and_migrate`, so opening a database created by an older build adds the tables and leaves
every existing row untouched. No existing table is altered, and the `session_state` snapshot API
(`save_session_state` / `load_session_state`) keeps its current behavior. The test
`an_older_database_gains_the_append_only_transcript_tables` opens a database that contains only
the legacy `session_state` table and checks both the new tables and the untouched snapshot row.

## Reference

Read from `/home/himanshu/Work/minimax-code`:

- `third_party/pi-mono/packages/coding-agent/src/core/session-manager.ts:746-756` — the
  append-only tree description: every entry has an id and a parent id, a leaf pointer tracks the
  current position, appending creates a child of the current leaf, branching moves the leaf to an
  earlier entry without modifying history, and the resolved context follows the path from root to
  the current leaf.
- `third_party/pi-mono/packages/coding-agent/src/core/session-manager.ts:937-960` — `_appendEntry`
  advances the leaf after storing the entry, and `appendMessage` creates the entry with
  `parentId` set to the current leaf.
- `third_party/pi-mono/packages/coding-agent/src/core/session-manager.ts:1235-1246` — `branch()`
  moves the leaf pointer to the earlier entry; the next append creates a child of that entry and
  existing entries are not modified or deleted.
- `third_party/pi-mono/packages/agent/docs/durable-harness.md:134-152` — recovery reconciles
  unfinished operation state: an unfinished compaction is rerun when no compaction entry exists, and
  unfinished branch summary or tree navigation is rerun by applying the missing summary or leaf
  entries.
- `third_party/pi-mono/packages/agent/docs/durable-harness.md:163-167` — pending writes are durable,
  and deterministic target entry ids let recovery detect that an entry already exists.

### Adopted

- Tree semantics: stable entry id, parent id, a per-session leaf pointer, and a root-to-leaf path
  that is reconstructed on read.
- Branching as a leaf move, with the abandoned path still readable.
- A durable leaf pointer committed together with the entry it points at.
- Caller-chosen entry ids for idempotent recovery appends.

### Deliberately left out

- The JSONL file layout. The log lives in SQLite next to the rest of the kernel store, so the
  existing WAL actor, transactions, and redaction helpers apply unchanged.
- The JSONL session header, the label entries, and the file-per-session directory layout.
- The special top-level handling of compaction and branch-summary entries. Here the kind is a plain
  column on every entry, and a caller can append a `branch_marker` entry to record a fork.
- `buildSessionContext()` resolution and compaction-aware context assembly. That belongs to the
  loop wiring, which is the next increment.
- Exporting a branch into a new session file. The kernel exposes the paths; the CLI decides how to
  present them.

## Not in this increment

- The loop and CLI do not write transcript entries yet. They keep using the `session_state`
  snapshot, which still works exactly as before.
- `rewind_session` and `branch_session` remain snapshot-level operations. They do not move the
  transcript leaf, and they never delete transcript entries.
