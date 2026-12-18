//! Heuristic task-intent classifier used to frame the volatile suffix and gate
//! the completion critic without spending an extra model call.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskClass {
    Question,
    Trivial,
    #[default]
    Standard,
    Complex,
    Durable,
}

impl TaskClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Trivial => "trivial",
            Self::Standard => "standard",
            Self::Complex => "complex",
            Self::Durable => "durable",
        }
    }

    /// Short framing hint rendered in the volatile suffix.
    pub fn guidance(self) -> &'static str {
        match self {
            Self::Question => {
                "answer directly; do not edit files or run mutating commands unless asked."
            }
            Self::Trivial => "make the smallest change needed; verify only what you touched.",
            Self::Standard => "inspect before editing; verify the change before concluding.",
            Self::Complex => {
                "call plan.update before editing; track steps; verify before concluding."
            }
            Self::Durable => {
                "call goal.set with a verifiable completion condition and keep it updated."
            }
        }
    }

    /// Whether the completion critic should be invoked for a turn of this class.
    /// Pure questions skip the critic unless the turn actually edited files.
    pub fn runs_completion_critic(self) -> bool {
        !matches!(self, Self::Question)
    }
}

const COMPLEX_MARKERS: &[&str] = &[
    "refactor",
    "redesign",
    "architecture",
    "migrate",
    "implement",
    "end to end",
    "end-to-end",
    "across all",
    "all files",
    "all crates",
    "workspace",
    "root cause",
    "feature",
    "add tests",
    "and then",
    "multi-file",
    "entire",
    "whole",
    "overhaul",
    "wire up",
    "investigate",
    "debug",
];

const DURABLE_MARKERS: &[&str] = &[
    "every day",
    "every time",
    "each time",
    "whenever",
    "from now on",
    "always run",
    "always use",
    "permanently",
    "schedule",
    "cron",
    "monitor",
    "keep running",
    "keep an eye",
    "ongoing",
    "long-running",
    "remember to",
    "going forward",
];

const QUESTION_MARKERS: &[&str] = &[
    "how do i",
    "how does",
    "how are",
    "how is",
    "how to",
    "what does",
    "what is",
    "what are",
    "why does",
    "why is",
    "where is",
    "where are",
    "who owns",
    "which file",
    "explain",
    "describe",
    "summarize",
    "list ",
    "show me",
    "tell me",
    "can you explain",
    "does ",
    "do we",
    "is there",
    "are there",
];

const EDIT_VERBS: &[&str] = &[
    "fix",
    "add",
    "implement",
    "create",
    "write",
    "update",
    "change",
    "remove",
    "delete",
    "rename",
    "refactor",
    "migrate",
    "redesign",
    "debug",
    "build",
    "make",
    "wire",
    "patch",
    "edit",
    "move",
    "replace",
];

const ACTION_VERBS: &[&str] = &[
    "fix",
    "add",
    "implement",
    "create",
    "write",
    "update",
    "change",
    "remove",
    "delete",
    "rename",
    "refactor",
    "migrate",
    "redesign",
    "debug",
    "investigate",
    "build",
    "make",
    "run",
    "test",
    "verify",
    "improve",
    "optimize",
    "document",
    "move",
    "replace",
    "wire",
    "surface",
    "inspect",
    "review",
    "patch",
    "edit",
    "check",
    "find",
    "search",
];

fn starts_with_verb(text: &str, verbs: &[&str]) -> bool {
    verbs.iter().any(|verb| {
        text.strip_prefix(verb)
            .is_some_and(|rest| rest.is_empty() || !rest.starts_with(|c: char| c.is_alphabetic()))
    })
}

/// Classifies a user prompt into a coarse task class using deterministic heuristics.
pub fn classify_task(prompt: &str) -> TaskClass {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return TaskClass::Standard;
    }
    let lower = trimmed.to_ascii_lowercase();
    let sentences = trimmed
        .split(['.', '!', '?', '\n'])
        .filter(|part| !part.trim().is_empty())
        .count();

    let has_edit_verb = starts_with_verb(&lower, EDIT_VERBS)
        || EDIT_VERBS
            .iter()
            .any(|verb| lower.contains(&format!(" {verb} ")));
    let is_question = !has_edit_verb
        && (lower.ends_with('?')
            || starts_with_verb(&lower, QUESTION_MARKERS)
            || QUESTION_MARKERS
                .iter()
                .any(|marker| lower.starts_with(marker)));
    if is_question {
        return TaskClass::Question;
    }

    if DURABLE_MARKERS.iter().any(|marker| lower.contains(marker)) {
        return TaskClass::Durable;
    }

    let has_complex_marker = COMPLEX_MARKERS.iter().any(|marker| lower.contains(marker));
    if has_complex_marker || trimmed.chars().count() > 240 || sentences >= 3 {
        return TaskClass::Complex;
    }

    let has_action = starts_with_verb(&lower, ACTION_VERBS);
    let single_clause = !lower.contains(" and ") && !lower.contains(" then ");
    if has_action && single_clause && sentences == 1 && trimmed.chars().count() <= 80 {
        return TaskClass::Trivial;
    }

    TaskClass::Standard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_pure_questions() {
        assert_eq!(classify_task("What does the loop do?"), TaskClass::Question);
        assert_eq!(
            classify_task("Explain the sandbox gate"),
            TaskClass::Question
        );
        assert_eq!(
            classify_task("How are the tests run in CI?"),
            TaskClass::Question
        );
        assert_eq!(
            classify_task("Show me the gateway routes"),
            TaskClass::Question
        );
    }

    #[test]
    fn question_with_edit_verb_is_not_a_pure_question() {
        assert_eq!(
            classify_task("Can you add tests for the gateway?"),
            TaskClass::Complex
        );
        assert_eq!(classify_task("Fix the typo in README"), TaskClass::Trivial);
    }

    #[test]
    fn classifies_trivial_standard_and_complex() {
        assert_eq!(classify_task("Run cargo fmt"), TaskClass::Trivial);
        assert_eq!(
            classify_task(
                "Add a flag to the doctor command that prints the data dir and the version"
            ),
            TaskClass::Standard
        );
        assert_eq!(
            classify_task("Refactor the sandbox gate across all crates"),
            TaskClass::Complex
        );
        assert_eq!(
            classify_task("Investigate the hang in the gateway integration tests"),
            TaskClass::Complex
        );
        let long = "please adjust the loop ".repeat(14);
        assert_eq!(classify_task(&long), TaskClass::Complex);
        assert_eq!(
            classify_task("Add a flag. Update docs. Run tests."),
            TaskClass::Complex
        );
    }

    #[test]
    fn classifies_durable_requests() {
        assert_eq!(
            classify_task("From now on, always run clippy before finishing"),
            TaskClass::Durable
        );
        assert_eq!(
            classify_task("Schedule a nightly memory consolidation job"),
            TaskClass::Durable
        );
        assert_eq!(
            classify_task("Keep running the server and monitor it"),
            TaskClass::Durable
        );
    }

    #[test]
    fn empty_prompt_is_standard_and_only_questions_skip_critic() {
        assert_eq!(classify_task("   "), TaskClass::Standard);
        assert!(!TaskClass::Question.runs_completion_critic());
        for class in [
            TaskClass::Trivial,
            TaskClass::Standard,
            TaskClass::Complex,
            TaskClass::Durable,
        ] {
            assert!(class.runs_completion_critic(), "{class:?}");
            assert!(!class.guidance().is_empty());
        }
    }
}
