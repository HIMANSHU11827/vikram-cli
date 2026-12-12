//! Retrievable spillover for tool output too large to carry in context.
//!
//! An oversized result is digested before it is journaled, so the transcript stays inside the
//! budget. The bytes are not thrown away: `tools::carried` stores the original here *before* it
//! cuts the preview, and the preview names the handle, so `output.read` can hand back any slice of
//! it. The order is the guarantee — what the pointer advertises is the copy that was persisted, so
//! a body cut before it got here (`tools::truncated`, the no-spool fallback) is reported as cut
//! instead of being passed off as complete. The store is per-session by construction — a handle
//! from another session's directory is not addressable, and the id charset makes traversal
//! impossible.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use vikram_contracts::SessionId;

/// Most characters one read returns, so paging through a log cannot itself blow the budget.
pub const SPILL_READ_LIMIT: usize = 12_000;

/// Lines of context around each `find` hit, and the most hits one search reports. A log can hold
/// more matches than a transcript should carry, so the cut is named rather than quietly made.
const SPILL_FIND_CONTEXT: usize = 2;
const SPILL_FIND_MAX_MATCHES: usize = 40;

/// The phrase a result carries where a middle was dropped. `tools::truncated` writes it, and this
/// store reads it: a copy containing it is not the original, and saying so is the difference
/// between a recoverable middle and a confident lie.
pub const ELIDED_MARKER: &str = "bytes elided";

/// `compaction::digest_tool_output` marks its own cut with this. A copy carrying it was digested
/// before it was written here, so paging it hands back a body with a hole nobody named.
const DIGEST_MARKER: &str = "characters to hold context";

/// FNV-1a over the body, so a handle is derived from the bytes rather than handed out from a table:
/// the same result written twice lands on the same file, and a resume can name the copy it already
/// has. The length is in the name too, so even a hash collision could not pass one body off as
/// another. Not a security hash — the id charset is what keeps a handle from escaping this directory.
fn content_id(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("out-{}-{hash:016x}", text.len())
}

#[derive(Clone, Debug, Default)]
pub struct Spill {
    dir: Option<PathBuf>,
}

/// File holding the frozen preview decisions, one JSON object per line, beside the spooled bodies.
/// It is not a `.txt` handle, so `output.list` never reports it as one.
const DECISIONS_FILE: &str = "decisions.jsonl";

/// The preview a tool result was first cut to, frozen under its call id.
///
/// The first truncation decision wins: `spool_output_for_tool` may cut at the evidence ceiling
/// while a later prune cuts at the policy ceiling, and re-deriving the cut after a restart can
/// pick yet another one. Recording the exact preview the first time — with the spool handle it
/// named and the ceiling that produced it — lets every later digest and replay reuse those bytes
/// verbatim, so the same call shows the same text before and after a fold/resume cycle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpillDecision {
    pub call_id: String,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceiling_applied: Option<usize>,
}

/// One handle in a session's spool, as `output.list` reports it: the id, the bytes on disk, and the
/// character count the body holds (which differs from bytes for non-ASCII output).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpoolEntry {
    pub id: String,
    pub bytes: u64,
    pub characters: usize,
}

impl Spill {
    /// Stores nothing. A tool run outside a session (a direct CLI call) has no place to spool to.
    pub fn disabled() -> Self {
        Self { dir: None }
    }

    pub fn for_session(home: &Path, session: &SessionId) -> Self {
        Self {
            dir: Some(
                home.join("sessions")
                    .join(session.as_str())
                    .join("spillover"),
            ),
        }
    }

    pub fn enabled(&self) -> bool {
        self.dir.is_some()
    }

    /// The handle is only ever a short opaque token; anything else is refused rather than joined.
    fn file_name(id: &str) -> Option<String> {
        let clean: String = id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if clean.is_empty() || clean.len() != id.len() || clean.len() > 80 {
            return None;
        }
        Some(format!("{clean}.txt"))
    }

    /// Write the original text and return the handle the digest should advertise.
    ///
    /// This runs before anything is digested, so the copy it names is the result as it arrived.
    /// A caller that hands over a body already cut by `tools::truncated` gets a copy of that cut
    /// body — `read` then says so, because the alternative is a model told it has everything.
    pub fn write(&self, id: &str, text: &str) -> Option<String> {
        let dir = self.dir.as_ref()?;
        let name = Self::file_name(id)?;
        std::fs::create_dir_all(dir).ok()?;
        std::fs::write(dir.join(&name), text).ok()?;
        Some(name.trim_end_matches(".txt").to_string())
    }

    /// Store a body the tool itself persisted before cutting it, and return its handle.
    ///
    /// The funnel (`tools::carried`) calls this before building the preview, which is the one order
    /// in which the middle the preview omits is what the handle serves back. `None` means there is
    /// no store, or the write failed: the caller must fall back to an honest cut, never to a
    /// preview that points at nothing.
    pub fn store(&self, text: &str) -> Option<String> {
        self.write(&content_id(text), text)
    }

    /// Where the file for `id` lives, created on demand but not written.
    ///
    /// A command's own log belongs beside the spooled results: named this way it is paged by the
    /// same `output.read` handle that pages a result, instead of being a path only `fs.read` can
    /// reach.
    pub fn store_path(&self, id: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        let name = Self::file_name(id)?;
        std::fs::create_dir_all(dir).ok()?;
        Some(dir.join(name))
    }

    fn decisions_path(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|dir| dir.join(DECISIONS_FILE))
    }

    /// Freeze the preview chosen for `call_id`, returning the decision that is actually stored.
    ///
    /// First wins: a second call for the same id returns the earlier decision unchanged and
    /// appends nothing, so a later digest at a different ceiling can never rewrite the text an
    /// earlier request already carried. The store is append-only JSON lines in the spool
    /// directory, so a fresh `Spill::for_session` for the same session reads the same decisions
    /// after a restart. A `spill_ref` that is not a valid handle is dropped rather than stored,
    /// for the same reason handles are validated everywhere else. `None` means no store, an
    /// empty call id, or a failed write — callers then digest as they did before freezing existed.
    pub fn record_decision(
        &self,
        call_id: &str,
        preview: &str,
        spill_ref: Option<&str>,
        ceiling_applied: Option<usize>,
    ) -> Option<SpillDecision> {
        let dir = self.dir.as_ref()?;
        if call_id.is_empty() {
            return None;
        }
        if let Some(existing) = self.decision_for(call_id) {
            return Some(existing);
        }
        let decision = SpillDecision {
            call_id: call_id.to_owned(),
            preview: preview.to_owned(),
            spill_ref: spill_ref
                .and_then(Self::file_name)
                .map(|name| name.trim_end_matches(".txt").to_owned()),
            ceiling_applied,
        };
        std::fs::create_dir_all(dir).ok()?;
        let mut line = serde_json::to_string(&decision).ok()?;
        line.push('\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(DECISIONS_FILE))
            .ok()?;
        file.write_all(line.as_bytes()).ok()?;
        // Re-read so the returned value is the stored one even if a concurrent first write won.
        Some(self.decision_for(call_id).unwrap_or(decision))
    }

    /// The frozen preview chosen for `call_id`, or `None` when no digest was ever recorded for it.
    pub fn decision_for(&self, call_id: &str) -> Option<SpillDecision> {
        self.decisions()
            .into_iter()
            .find(|decision| decision.call_id == call_id)
    }

    /// Every frozen decision in this session, in the order first recorded, one per call id.
    /// Corrupt lines are skipped, never trusted: a torn final append loses its own decision
    /// rather than poisoning the ones that landed.
    pub fn decisions(&self) -> Vec<SpillDecision> {
        let Some(path) = self.decisions_path() else {
            return Vec::new();
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let mut out: Vec<SpillDecision> = Vec::new();
        for line in text.lines() {
            if let Ok(decision) = serde_json::from_str::<SpillDecision>(line)
                && !out.iter().any(|seen| seen.call_id == decision.call_id)
            {
                out.push(decision);
            }
        }
        out
    }

    /// Read and return one spooled body, naming the handle rather than a path when it is absent.
    fn load(&self, id: &str) -> Result<String, String> {
        let dir = self
            .dir
            .as_ref()
            .ok_or("no spillover store for this session")?;
        let name = Self::file_name(id).ok_or("not a valid output handle")?;
        std::fs::read_to_string(dir.join(&name))
            .map_err(|_| format!("no spooled output under `{id}`"))
    }

    /// A character slice of a spooled output, addressed by the handle in its digest.
    pub fn read(&self, id: &str, offset: usize, limit: usize) -> Result<String, String> {
        let text = self.load(id)?;
        let total = text.chars().count();
        let take = limit.clamp(1, SPILL_READ_LIMIT);
        let window: String = text.chars().skip(offset).take(take).collect();
        let end = offset + window.chars().count();
        if window.is_empty() {
            return Ok(format!(
                "output {id}: {total} characters, nothing at offset {offset}"
            ));
        }
        let was_cut = text.contains(ELIDED_MARKER) || text.contains(DIGEST_MARKER);
        let note = if was_cut {
            "\n[note: this stored copy was already cut before it was spooled — the marker in it \
             names the span that is missing, and that span is not in this file, so this page is not \
             the complete output]"
        } else {
            ""
        };
        Ok(format!(
            "output {id}: characters {offset}..{end} of {total}\n{window}{note}"
        ))
    }

    /// Grep a spooled body: the matching lines with [`SPILL_FIND_CONTEXT`] lines around each,
    /// numbered and grouped, capped at [`SPILL_FIND_MAX_MATCHES`] hits. This is the read a model
    /// needs for a log whose interesting line is in the middle, without paging through it.
    pub fn find(&self, id: &str, needle: &str) -> Result<String, String> {
        if needle.is_empty() {
            return Err("`find` needs a non-empty string".to_owned());
        }
        let text = self.load(id)?;
        let lines: Vec<&str> = text.lines().collect();
        let matches: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(needle))
            .map(|(index, _)| index)
            .collect();
        if matches.is_empty() {
            return Ok(format!("no lines matching `{needle}` in output {id}"));
        }
        let shown = &matches[..matches.len().min(SPILL_FIND_MAX_MATCHES)];
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for &index in shown {
            let start = index.saturating_sub(SPILL_FIND_CONTEXT);
            let end = (index + SPILL_FIND_CONTEXT).min(lines.len().saturating_sub(1));
            match ranges.last_mut() {
                Some(last) if start <= last.1.saturating_add(1) => {
                    last.1 = last.1.max(end);
                }
                _ => ranges.push((start, end)),
            }
        }
        let mut out: Vec<String> = Vec::new();
        for (group, &(start, end)) in ranges.iter().enumerate() {
            if group > 0 {
                out.push("--".to_owned());
            }
            for (index, line) in lines.iter().enumerate().take(end + 1).skip(start) {
                if shown.contains(&index) {
                    out.push(format!("{}: {line}", index + 1));
                } else {
                    out.push(format!("{}- {line}", index + 1));
                }
            }
        }
        if matches.len() > shown.len() {
            out.push(format!(
                "… showing {} of {} matches; narrow `find`",
                shown.len(),
                matches.len()
            ));
        }
        Ok(format!(
            "output {id}: {} matches for `{needle}`\n{}",
            matches.len(),
            out.join("\n")
        ))
    }

    /// Every handle in this session's spool, sorted by id. A disabled store has nothing to list.
    pub fn list(&self) -> Result<Vec<SpoolEntry>, String> {
        let Some(dir) = self.dir.as_ref() else {
            return Ok(Vec::new());
        };
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("cannot list spooled output: {error}")),
        };
        let mut output = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(id) = name.strip_suffix(".txt") else {
                continue;
            };
            if Self::file_name(id).as_deref() != Some(name) {
                continue;
            }
            let bytes = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            let characters = std::fs::read_to_string(&path)
                .map(|text| text.chars().count())
                .unwrap_or(0);
            output.push(SpoolEntry {
                id: id.to_owned(),
                bytes,
                characters,
            });
        }
        output.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(output)
    }
}

/// The in-context form of an oversized result: both ends of the text, and the handle for the middle.
///
/// It states where the middle is and how to page it. It never calls the text above complete: after
/// `tools::truncated` ran there may be a span missing from the copy itself, and a pointer that
/// promises the full text is worse than one that names a handle and lets `read` answer.
pub fn pointer(id: &str, omitted_chars: usize) -> String {
    format!(
        "\n\n[{omitted_chars} characters of the middle are not above; the copy that was written to \
         this session's output spool is `{id}`, paged with output.read(id=\"{id}\", offset, limit)]"
    )
}

/// The block a tool puts *first* when it spooled the original itself (`tools::carried`).
///
/// It leads the preview because a later digest keeps the head of what it is given: a handle named
/// only at the seam would be the first thing dropped, and dropping the pointer while keeping the
/// promise is how a model ends up with a preview and no way back. It says the middle is on disk and
/// names the exact call that returns it.
pub fn carried_pointer(id: &str, total_bytes: usize, omitted_bytes: usize) -> String {
    format!(
        "[spilled: all {total_bytes} bytes are on this session's output spool as `{id}`, so the \
         middle is on disk, not lost. Page it with output.read(id=\"{id}\", offset, limit) — the \
         head and tail below are only the preview; {omitted_bytes} bytes lie between them]\n\n"
    )
}

/// The seam marker inside a `carried` preview, where the head and the tail were joined.
pub fn carried_seam(id: &str, omitted_bytes: usize) -> String {
    format!(
        "\n… [{omitted_bytes} bytes of the middle are on disk under `{id}`, not lost — page them \
         with output.read]…\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> SessionId {
        SessionId::generate()
    }

    #[test]
    fn a_spooled_output_is_readable_by_its_handle() {
        let home = tempfile::tempdir().unwrap();
        let id = session();
        let spill = Spill::for_session(home.path(), &id);
        let full = format!("HEAD{}TAIL", "x".repeat(5_000));
        let handle = spill.write("call-1", &full).unwrap();
        let read = spill.read(&handle, 4, 10).unwrap();
        assert!(
            read.contains(&format!("characters 4..14 of {}", full.chars().count())),
            "{read}"
        );
        assert!(read.ends_with(&full[4..14]));
        let tail = spill.read(&handle, full.chars().count() - 4, 100).unwrap();
        assert!(tail.ends_with("TAIL"));
    }

    #[test]
    fn a_result_over_the_ceiling_is_stored_whole_and_the_preview_points_at_it() {
        let home = tempfile::tempdir().unwrap();
        let id = session();
        let spill = Spill::for_session(home.path(), &id);
        let original = format!(
            "HEAD\n{}BUILD-ERROR-9f3: the actual failure\n{}TAIL",
            "a".repeat(9_000),
            "b".repeat(9_000)
        );

        // The host's order, exactly: persist the original, then build the digest from it.
        let handle = spill
            .write("call-7", &original)
            .expect("the original is stored");
        let preview = format!(
            "{}{}",
            crate::compaction::digest_tool_output(&original, 6_000),
            pointer(&handle, original.chars().count() - 6_000)
        );

        assert!(
            !preview.contains("BUILD-ERROR-9f3"),
            "the middle is not carried in the transcript: {preview}"
        );
        assert!(
            preview.contains("output.read(id=\"call-7\""),
            "the preview says where the rest is and how to page it: {preview}"
        );
        assert!(
            preview.contains("written to this session's output spool"),
            "the preview says the body was written to disk: {preview}"
        );
        assert!(
            !preview.contains("full text"),
            "a digest is never described as the full text: {preview}"
        );

        let at = original.find("BUILD-ERROR-9f3").unwrap();
        let read = spill.read(&handle, at.saturating_sub(20), 120).unwrap();
        assert!(
            read.contains("BUILD-ERROR-9f3: the actual failure"),
            "the marker in the middle is recoverable from the persisted file: {read}"
        );
        assert!(
            !read.contains("already cut"),
            "a whole copy is not flagged as cut: {read}"
        );
    }

    #[test]
    fn a_copy_that_was_cut_before_it_was_spooled_is_named_as_cut() {
        let home = tempfile::tempdir().unwrap();
        let spill = Spill::for_session(home.path(), &session());
        let cut = format!(
            "HEAD\n… [9_000 {ELIDED_MARKER} — the head and the tail are all this result holds]\nTAIL"
        );
        let handle = spill.write("call-8", &cut).unwrap();
        let read = spill.read(&handle, 0, 200).unwrap();
        assert!(
            read.contains("already cut before it was spooled"),
            "paging a partial copy says the middle is not in it: {read}"
        );
        assert!(
            read.contains("is not in this file"),
            "the note is explicit that the span is gone: {read}"
        );
    }

    #[test]
    fn a_copy_digested_before_it_was_spooled_is_named_as_cut() {
        let home = tempfile::tempdir().unwrap();
        let spill = Spill::for_session(home.path(), &session());
        let digested = crate::compaction::digest_tool_output(&"z".repeat(40_000), 4_000);
        let handle = spill.write("call-10", &digested).unwrap();
        let read = spill.read(&handle, 0, 200).unwrap();
        assert!(
            read.contains("already cut before it was spooled"),
            "the other cut marker is caught too: {read}"
        );
        assert!(
            read.contains("not the complete output"),
            "a hole is never served as a whole body: {read}"
        );
    }

    #[test]
    fn a_log_written_under_a_handle_is_paged_by_output_read() {
        let home = tempfile::tempdir().unwrap();
        let spill = Spill::for_session(home.path(), &session());
        let path = spill.store_path("bg-1").expect("a store exists");
        std::fs::write(&path, "building\n[background] exit 0\n").unwrap();
        let read = spill.read("bg-1", 0, 100).unwrap();
        assert!(read.contains("building"), "{read}");
        assert!(read.contains("[background] exit 0"), "{read}");
    }

    #[test]
    fn find_returns_matching_lines_with_two_lines_of_context() {
        let home = tempfile::tempdir().unwrap();
        let spill = Spill::for_session(home.path(), &session());
        let path = spill.store_path("log").expect("a store exists");
        std::fs::write(
            &path,
            "one\ntwo\nthree\nERROR: boom\nfive\nsix\nseven\neight\nnine\nten\nERROR: again\neleven\n",
        )
        .unwrap();
        let found = spill.find("log", "ERROR").unwrap();
        assert!(found.contains("3- three"), "context before a hit: {found}");
        assert!(found.contains("4: ERROR: boom"), "numbered hit: {found}");
        assert!(found.contains("5- five"), "context after a hit: {found}");
        assert!(
            found.contains("10- ten"),
            "context before the second hit: {found}"
        );
        assert!(
            found.contains("11: ERROR: again"),
            "second numbered hit: {found}"
        );
        assert!(
            found.contains("12- eleven"),
            "context after the second hit: {found}"
        );
        assert!(
            found.contains("--"),
            "disjoint groups are separated: {found}"
        );
    }

    #[test]
    fn find_bounds_the_number_of_reported_matches() {
        let home = tempfile::tempdir().unwrap();
        let spill = Spill::for_session(home.path(), &session());
        let path = spill.store_path("noisy").expect("a store exists");
        let body: String = (0..100).map(|i| format!("match {i}\n")).collect();
        std::fs::write(&path, body).unwrap();
        let found = spill.find("noisy", "match").unwrap();
        let hit_lines = found
            .lines()
            .filter(|line| line.contains(": match "))
            .count();
        assert_eq!(hit_lines, SPILL_FIND_MAX_MATCHES, "{found}");
        assert!(found.contains("showing 40 of 100 matches"), "{found}");
    }

    #[test]
    fn list_reports_each_handle_with_its_bytes_and_characters() {
        let home = tempfile::tempdir().unwrap();
        let spill = Spill::for_session(home.path(), &session());
        spill.write("call-b", "hello").unwrap();
        spill.write("call-a", "héllo").unwrap();
        let entries = spill.list().unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0].id, "call-a");
        assert_eq!(entries[0].bytes, "héllo".len() as u64);
        assert_eq!(entries[0].characters, 5);
        assert_eq!(entries[1].id, "call-b");
        assert_eq!(entries[1].characters, 5);
    }

    #[test]
    fn another_session_cannot_address_the_spool() {
        let home = tempfile::tempdir().unwrap();
        let owner = session();
        let other = session();
        let handle = Spill::for_session(home.path(), &owner)
            .write("call-9", "secret output")
            .unwrap();
        let err = Spill::for_session(home.path(), &other)
            .read(&handle, 0, 100)
            .unwrap_err();
        assert!(err.contains("no spooled output"), "{err}");
    }

    #[test]
    fn a_handle_cannot_climb_out_of_the_spool() {
        let home = tempfile::tempdir().unwrap();
        let id = session();
        let spill = Spill::for_session(home.path(), &id);
        for escape in [
            "../../config",
            "../sessions",
            "/etc/passwd",
            "a/b",
            "..",
            "",
        ] {
            assert!(spill.write(escape, "x").is_none(), "{escape} was accepted");
        }
        assert!(spill.read("../../config", 0, 10).is_err());
    }

    #[test]
    fn a_disabled_spill_stores_and_serves_nothing() {
        let spill = Spill::disabled();
        assert!(!spill.enabled());
        assert!(spill.write("call-1", "text").is_none());
        assert!(spill.read("call-1", 0, 10).is_err());
        assert!(
            spill
                .record_decision("call-1", "preview", None, Some(6000))
                .is_none()
        );
        assert!(spill.decision_for("call-1").is_none());
        assert!(spill.decisions().is_empty());
    }

    #[test]
    fn a_preview_decision_is_first_wins_and_survives_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let id = session();
        let spill = Spill::for_session(home.path(), &id);
        let first = spill
            .record_decision(
                "call-1",
                "preview one\nsecond line \"quoted\"",
                Some("out-7-abc"),
                Some(6_000),
            )
            .expect("the first decision is recorded");
        assert_eq!(first.call_id, "call-1");
        assert_eq!(first.preview, "preview one\nsecond line \"quoted\"");
        assert_eq!(first.spill_ref.as_deref(), Some("out-7-abc"));
        assert_eq!(first.ceiling_applied, Some(6_000));

        let again = spill
            .record_decision(
                "call-1",
                "a different cut at another ceiling",
                None,
                Some(600),
            )
            .expect("the stored decision still answers");
        assert_eq!(again, first, "the first decision wins and is not rewritten");

        let restarted = Spill::for_session(home.path(), &id);
        assert_eq!(restarted.decision_for("call-1"), Some(first.clone()));
        assert_eq!(restarted.decisions(), vec![first]);
        assert!(restarted.decision_for("call-unknown").is_none());
        assert!(restarted.record_decision("", "x", None, None).is_none());
    }

    #[test]
    fn decisions_are_scoped_to_their_session_and_handles_are_validated() {
        let home = tempfile::tempdir().unwrap();
        let owner = session();
        let other = session();
        let spill = Spill::for_session(home.path(), &owner);
        spill
            .record_decision("call-1", "owner preview", Some("../../escape"), None)
            .expect("the decision is recorded");
        let decision = spill
            .decision_for("call-1")
            .expect("the owner reads it back");
        assert_eq!(
            decision.spill_ref, None,
            "an invalid handle is dropped, never stored: {decision:?}"
        );
        assert!(
            Spill::for_session(home.path(), &other)
                .decision_for("call-1")
                .is_none(),
            "another session cannot read the owner's decisions"
        );
    }
}
