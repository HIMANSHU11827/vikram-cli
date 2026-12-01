//! Claims: the typed binding between a success statement, the artefact it is about, and the
//! verification attempt that proves it.
//!
//! The runtime used to keep a short ledger of verification attempts and nothing else, so a model's
//! "the tests pass" was checked against *some* attempt in the session — not against an attempt that
//! could have read the artefact being claimed about, and not against one that survived a restart.
//! A [`Claim`] closes both holes: it names the artefact (content-addressed), names the attempt by
//! its position in the session's observation sequence, and carries the evidence the attempt
//! produced. Whether the claim stands is a sequence question ([`Claim::supports`]) rather than a
//! wall-clock guess, which is also what makes a check dispatched beside an edit ineligible: it
//! shares the edit's sequence number and can never post-date it.
//!
//! Hashing mirrors `spill::content_id`: FNV-1a plus the input length, so the same body always
//! derives the same id. It is an identity, not a security hash.

/// Longest stdout tail a claim carries. The journal already keeps each tool result in full; this is
/// the part a claim needs to be checked against later without dragging a build log into memory.
pub(crate) const CLAIM_STDOUT_TAIL_LIMIT: usize = 2_000;

/// A file or artefact a claim is about, addressed by its content so the same body always derives
/// the same id. An edit pins a specific version of a path: the sequence it landed at is part of the
/// identity, because two edits to the same path are two artefacts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ArtifactId(String);

impl ArtifactId {
    pub(crate) fn of_edit(path: &str, edit_seq: u64) -> Self {
        Self(format!("art-{}", digest(&format!("{path}@{edit_seq}"))))
    }

    /// The artefact a session-wide check proves when no edit precedes it: there is no file to name,
    /// but the claim still needs an identity to be recorded against.
    pub(crate) fn session_wide() -> Self {
        Self(format!("art-{}", digest("session")))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_journal(raw: &str) -> Self {
        Self(raw.to_owned())
    }
}

/// A verification attempt's position in the session's observation sequence. Sequence, not
/// milliseconds: two observations in one tool batch share a sequence number, and an attempt only
/// describes an edit when it is strictly later.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AttemptId(u64);

impl AttemptId {
    pub(crate) fn new(seq: u64) -> Self {
        Self(seq)
    }

    pub(crate) fn seq(self) -> u64 {
        self.0
    }
}

/// What a `verify` run declared it would prove and how that declaration came out, persisted
/// with the claim so a later reader can tell "passed against held expectations" from "green
/// build, nothing declared" — the exit code alone cannot make that distinction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ExpectationSummary {
    /// Declarations verify evaluated: the `expected_changes` paths it compared against git
    /// status plus the bounded `expect` patterns it checked in the changed files.
    pub declared: u64,
    /// Declarations that did not hold or could not be checked (`ChangeReport::unmet`).
    pub unmet: u64,
}

/// One recorded proof: what ran, what it exited with, and the tail of what it printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Claim {
    pub artifact_id: ArtifactId,
    pub attempt_id: AttemptId,
    pub command: String,
    pub exit_code: i32,
    /// Bounded to [`CLAIM_STDOUT_TAIL_LIMIT`] characters, taken from the end.
    pub stdout_tail: String,
    /// FNV-1a over `(command, exit_code, stdout_tail)` in that order.
    pub evidence_hash: String,
    /// The declared-vs-unmet tally the `verify` run reported, when the attempt was one. `None`
    /// for checks that declare no expectations and for records journaled before summaries
    /// existed — replay treats both as "the evidence does not say", never as "held".
    pub expectations: Option<ExpectationSummary>,
}

impl Claim {
    pub(crate) fn new(
        artifact_id: ArtifactId,
        attempt_id: AttemptId,
        command: &str,
        exit_code: i32,
        stdout: &str,
    ) -> Self {
        let stdout_tail = tail(stdout, CLAIM_STDOUT_TAIL_LIMIT);
        let evidence_hash = digest(&format!("{command}\u{0}{exit_code}\u{0}{stdout_tail}"));
        Self {
            artifact_id,
            attempt_id,
            command: command.to_owned(),
            exit_code,
            stdout_tail,
            evidence_hash,
            expectations: None,
        }
    }

    /// Whether this attempt can have read the artefact as it was edited at `edit_seq`. Strictly
    /// later only: the same sequence is the same batch, and a check dispatched beside an edit ran
    /// against the tree before that edit.
    pub(crate) fn supports(&self, edit_seq: u64) -> bool {
        self.attempt_id.seq() > edit_seq
    }

    pub(crate) fn passed(&self) -> bool {
        self.exit_code == 0
    }

    pub(crate) fn to_journal(&self) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "artifact_id": self.artifact_id.as_str(),
            "attempt_seq": self.attempt_id.seq(),
            "command": self.command.as_str(),
            "exit_code": self.exit_code,
            "stdout_tail": self.stdout_tail.as_str(),
            "evidence_hash": self.evidence_hash.as_str(),
        });
        if let Some(summary) = self.expectations {
            payload["expectations"] =
                serde_json::json!({"declared": summary.declared, "unmet": summary.unmet});
        }
        payload
    }

    pub(crate) fn from_journal(payload: &serde_json::Value) -> Option<Self> {
        Some(Self {
            artifact_id: ArtifactId::from_journal(payload.get("artifact_id")?.as_str()?),
            attempt_id: AttemptId::new(payload.get("attempt_seq")?.as_u64()?),
            command: payload.get("command")?.as_str()?.to_owned(),
            exit_code: i32::try_from(payload.get("exit_code")?.as_i64()?).ok()?,
            stdout_tail: payload.get("stdout_tail")?.as_str()?.to_owned(),
            evidence_hash: payload.get("evidence_hash")?.as_str()?.to_owned(),
            expectations: payload.get("expectations").and_then(|raw| {
                Some(ExpectationSummary {
                    declared: raw.get("declared")?.as_u64()?,
                    unmet: raw.get("unmet")?.as_u64()?,
                })
            }),
        })
    }
}

/// The facts a turn reports about verification, kept separate on purpose: a passing run, a claim
/// that a recorded run supports, and how strongly that run was declared are different questions,
/// and collapsing them is how a claim starts standing on evidence that does not describe it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct VerificationReport {
    /// Did the last recorded verification attempt succeed?
    pub tests_pass: bool,
    /// Does the model's claim match a recorded attempt that supports the current artefact?
    pub claim_matches_evidence: bool,
    /// The expectation tally the matching claim's `verify` run carried: `declared`/`unmet`
    /// say whether the pass was proven against held expectations or was a green build that
    /// declared nothing (`declared: 0`). `None` when no claim matched, or when the supporting
    /// check never reported a tally.
    pub expectations: Option<ExpectationSummary>,
}

/// FNV-1a plus the input length, matching `spill::content_id`'s approach: the length is in the id,
/// so even a hash collision cannot pass one body off as another.
fn digest(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}-{hash:016x}", text.len())
}

/// The last `limit` characters of `text`, trimmed. Char-safe: a byte slice would split a multi-byte
/// character and corrupt the evidence it is supposed to preserve.
fn tail(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= limit {
        return trimmed.to_owned();
    }
    chars[chars.len() - limit..].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(attempt_seq: u64, exit_code: i32) -> Claim {
        Claim::new(
            ArtifactId::of_edit("src/lib.rs", 3),
            AttemptId::new(attempt_seq),
            "cargo test",
            exit_code,
            "test result: ok. 12 passed",
        )
    }

    /// An attempt from before the edit ran against the tree as it was, so it says nothing about
    /// what the edit wrote.
    #[test]
    fn a_claim_whose_attempt_predates_the_edit_does_not_support_it() {
        assert!(!claim(2, 0).supports(3));
    }

    /// An attempt strictly after the edit is the first one that can have read it.
    #[test]
    fn a_claim_whose_attempt_post_dates_the_edit_does_support_it() {
        assert!(claim(4, 0).supports(3));
    }

    /// One batch, one sequence number: the check was dispatched beside the edit, not after it.
    #[test]
    fn a_same_batch_attempt_does_not_support_the_edit() {
        assert!(!claim(3, 0).supports(3));
    }

    /// A passing run is exit 0 and nothing else, so a claim over a failing run cannot be read as a
    /// pass by accident.
    #[test]
    fn only_exit_zero_reads_as_a_pass() {
        assert!(claim(4, 0).passed());
        assert!(!claim(4, 1).passed());
        assert!(!claim(4, 101).passed());
    }

    /// The tail is bounded and is the *end* of the output: that is where a test runner puts its
    /// summary.
    #[test]
    fn the_stdout_tail_keeps_the_end_and_is_bounded() {
        let log = format!("{}\ndone: 3 passed", "x".repeat(5_000));
        let held = Claim::new(
            ArtifactId::session_wide(),
            AttemptId::new(1),
            "cargo test",
            0,
            &log,
        );
        assert_eq!(held.stdout_tail.chars().count(), CLAIM_STDOUT_TAIL_LIMIT);
        assert!(held.stdout_tail.ends_with("done: 3 passed"));
    }

    /// Same evidence, same hash; any part of the evidence changing changes the hash. The artefact
    /// id is content-addressed the same way, so an identical edit lands on an identical id.
    #[test]
    fn the_evidence_hash_is_stable_and_sensitive() {
        let first = claim(4, 0);
        let again = claim(4, 0);
        assert_eq!(first.evidence_hash, again.evidence_hash);
        assert_ne!(first.evidence_hash, claim(4, 1).evidence_hash);

        let other_command = Claim::new(
            ArtifactId::of_edit("src/lib.rs", 3),
            AttemptId::new(4),
            "cargo build",
            0,
            "test result: ok. 12 passed",
        );
        assert_ne!(first.evidence_hash, other_command.evidence_hash);

        assert_eq!(
            ArtifactId::of_edit("src/lib.rs", 3),
            ArtifactId::of_edit("src/lib.rs", 3)
        );
        assert_ne!(
            ArtifactId::of_edit("src/lib.rs", 3),
            ArtifactId::of_edit("src/lib.rs", 4)
        );
    }

    /// The claim survives the journal round trip with every field intact.
    #[test]
    fn a_claim_round_trips_through_its_journal_payload() {
        let held = claim(4, 0);
        let payload = held.to_journal();
        assert_eq!(Claim::from_journal(&payload), Some(held));
        assert!(Claim::from_journal(&serde_json::json!({"attempt": 4})).is_none());
    }

    /// The expectation tally is part of the evidence: it round-trips the journal, and a payload
    /// written before summaries existed reads back as "the evidence does not say" rather than as
    /// a held declaration.
    #[test]
    fn an_expectation_summary_round_trips_and_defaults_to_unreported() {
        let mut held = claim(4, 0);
        held.expectations = Some(ExpectationSummary {
            declared: 3,
            unmet: 1,
        });
        let payload = held.to_journal();
        assert_eq!(
            payload["expectations"],
            serde_json::json!({"declared": 3, "unmet": 1})
        );
        assert_eq!(Claim::from_journal(&payload), Some(held));

        let mut silent = claim(4, 0);
        silent.expectations = None;
        let payload = silent.to_journal();
        assert!(payload.get("expectations").is_none());
        assert_eq!(silent.expectations, None);
        assert_eq!(Claim::from_journal(&payload), Some(silent));
    }

    /// The two report columns are independent: either can be true without the other.
    #[test]
    fn the_report_columns_are_separate_values() {
        let passing_but_unbound = VerificationReport {
            tests_pass: true,
            claim_matches_evidence: false,
            expectations: None,
        };
        let failing_but_reported = VerificationReport {
            tests_pass: false,
            claim_matches_evidence: true,
            expectations: None,
        };
        assert_ne!(passing_but_unbound, failing_but_reported);
        assert!(passing_but_unbound.tests_pass);
        assert!(!passing_but_unbound.claim_matches_evidence);
        assert!(!failing_but_reported.tests_pass);
        assert!(failing_but_reported.claim_matches_evidence);
        let serialised = serde_json::to_value(passing_but_unbound).expect("serialises");
        assert_eq!(serialised["tests_pass"], serde_json::json!(true));
        assert_eq!(
            serialised["claim_matches_evidence"],
            serde_json::json!(false)
        );
    }
}
