//! Retrievable spillover for tool output too large to carry in context.
//!
//! An oversized result is digested before it is journaled, so the transcript stays inside the
//! budget. The bytes are not thrown away: the original is written under the session's own directory
//! before the digest is built, and the digest names the handle, so `output.read` can hand back any
//! slice of it. The order is the guarantee — what the pointer advertises is the copy that was
//! persisted, so a body cut before it got here (`tools::truncated`) is reported as cut instead of
//! being passed off as complete. The store is per-session by construction — a handle from another
//! session's directory is not addressable, and the id charset makes traversal impossible.

use std::path::{Path, PathBuf};
use vikram_contracts::SessionId;

/// Most characters one read returns, so paging through a log cannot itself blow the budget.
pub const SPILL_READ_LIMIT: usize = 12_000;

/// The phrase a result carries where a middle was dropped. `tools::truncated` writes it, and this
/// store reads it: a copy containing it is not the original, and saying so is the difference
/// between a recoverable middle and a confident lie.
pub const ELIDED_MARKER: &str = "bytes elided";

#[derive(Clone, Debug, Default)]
pub struct Spill {
    dir: Option<PathBuf>,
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

    /// A character slice of a spooled output, addressed by the handle in its digest.
    pub fn read(&self, id: &str, offset: usize, limit: usize) -> Result<String, String> {
        let dir = self
            .dir
            .as_ref()
            .ok_or("no spillover store for this session")?;
        let name = Self::file_name(id).ok_or("not a valid output handle")?;
        let text = std::fs::read_to_string(dir.join(&name))
            .map_err(|_| format!("no spooled output under `{id}`"))?;
        let total = text.chars().count();
        let take = limit.clamp(1, SPILL_READ_LIMIT);
        let window: String = text.chars().skip(offset).take(take).collect();
        let end = offset + window.chars().count();
        if window.is_empty() {
            return Ok(format!(
                "output {id}: {total} characters, nothing at offset {offset}"
            ));
        }
        let was_cut = text.contains(ELIDED_MARKER);
        Ok(format!(
            "output {id}: characters {offset}..{end} of {total}\n{window}{}",
            if was_cut {
                format!(
                    "\n[note: this stored copy was already cut before it was spooled — `{ELIDED_MARKER}` marks where, and the span it names is not in this file]"
                )
            } else {
                String::new()
            }
        ))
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
    }
}
