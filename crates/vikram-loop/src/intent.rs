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
                "call goal.set with a verifiable completion condition and keep it updated; for recurring or delayed work check cron.list and use cron.create."
            }
        }
    }

    /// Whether the completion critic should be invoked for a turn of this class.
    /// Pure questions skip the critic unless the turn actually edited files.
    pub fn runs_completion_critic(self) -> bool {
        !matches!(self, Self::Question)
    }

    /// Whether this task class expects an explicit plan before completion.
    pub fn plan_requirement(self) -> bool {
        matches!(self, Self::Complex)
    }

    /// Whether this task class expects a durable goal.
    pub fn goal_expected(self) -> bool {
        matches!(self, Self::Durable)
    }

    /// Advisory capability hints for volatile guidance; never permissions.
    pub fn suggested_capabilities(self) -> &'static [&'static str] {
        match self {
            Self::Question | Self::Trivial | Self::Standard => &[],
            Self::Complex => &[
                "plan.update",
                "ask.user",
                "ticket.create",
                "subagent.spawn",
                "memory.assert",
            ],
            Self::Durable => &[
                "goal.set",
                "goal.update",
                "cron.list",
                "cron.create",
                "ticket.create",
                "skill.create",
                "memory.assert",
            ],
        }
    }

    /// Produces the structured intent assessment for this class.
    pub fn assessment(self) -> IntentAssessment {
        IntentAssessment {
            task_class: self,
            suggested_capabilities: self
                .suggested_capabilities()
                .iter()
                .map(|capability| (*capability).to_owned())
                .collect(),
            plan_requirement: self.plan_requirement(),
            goal_expected: self.goal_expected(),
        }
    }
}

/// Structured intent assessment used for volatile guidance and plan gating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentAssessment {
    pub task_class: TaskClass,
    pub suggested_capabilities: Vec<String>,
    pub plan_requirement: bool,
    pub goal_expected: bool,
}

impl Default for IntentAssessment {
    fn default() -> Self {
        TaskClass::Standard.assessment()
    }
}

/// Classifies a user prompt into a structured [`IntentAssessment`].
pub fn classify_intent(prompt: &str) -> IntentAssessment {
    classify_task(prompt).assessment()
}

/// Like [`classify_intent`], but companion/voice conversation turns never require a coding plan
/// or durable goal: long conversational utterances are not multi-file engineering tasks.
pub fn classify_intent_for(prompt: &str, conversational: bool) -> IntentAssessment {
    if !conversational {
        return classify_intent(prompt);
    }
    let intent = classify_intent(prompt);
    if matches!(intent.task_class, TaskClass::Complex | TaskClass::Durable) {
        return TaskClass::Standard.assessment();
    }
    intent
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
    "cron job",
    "monitor it",
    "keep running",
    "keep an eye",
    "ongoing",
    "long-running",
    "remember to",
    "going forward",
];

const INTERROGATIVE_MARKERS: &[&str] = &[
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
    "can you explain",
    "does",
    "do we",
    "is there",
    "are there",
];

const REQUEST_MARKERS: &[&str] = &[
    "explain",
    "describe",
    "summarize",
    "list",
    "show me",
    "tell me",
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

const POLITE_PREFIXES: &[&str] = &[
    "please",
    "can you",
    "could you",
    "would you",
    "will you",
    "can we",
    "could we",
    "let's",
    "lets",
    "go ahead and",
];

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn starts_with_verb(text: &str, verbs: &[&str]) -> bool {
    verbs.iter().any(|verb| {
        text.strip_prefix(verb)
            .is_some_and(|rest| rest.is_empty() || !rest.starts_with(is_word_char))
    })
}

fn starts_with_marker(text: &str, marker: &str) -> bool {
    text.strip_prefix(marker)
        .is_some_and(|rest| rest.is_empty() || !rest.starts_with(is_word_char))
}

fn contains_marker(text: &str, marker: &str) -> bool {
    let mut from = 0;
    while let Some(idx) = text[from..].find(marker) {
        let start = from + idx;
        let end = start + marker.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = text[end..].chars().next().is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        from = end;
    }
    false
}

fn count_sentences(text: &str) -> usize {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut count = 0usize;
    let mut has_content = false;
    for (i, &ch) in chars.iter().enumerate() {
        let boundary = match ch {
            '\n' => true,
            '.' | '!' | '?' => chars.get(i + 1).is_none_or(|next| next.is_whitespace()),
            _ => false,
        };
        if boundary {
            if has_content {
                count += 1;
            }
            has_content = false;
        } else if !ch.is_whitespace() {
            has_content = true;
        }
    }
    if has_content {
        count += 1;
    }
    count
}

fn strip_message_wrappers(mut text: &str) -> &str {
    loop {
        let trimmed = text.trim_start();
        let next = if let Some(rest) = trimmed.strip_prefix("[Steer]: ") {
            Some(rest)
        } else if trimmed.starts_with("[Bot Identity:") || trimmed.starts_with("[Hive Context:") {
            Some(skip_wrapper_header(trimmed))
        } else {
            None
        };
        match next {
            Some(rest) => text = rest,
            None => return trimmed,
        }
    }
}

fn skip_wrapper_header(text: &str) -> &str {
    let Some((_, after_header)) = text.split_once('\n') else {
        return "";
    };
    if after_header.starts_with('\n') {
        return after_header.trim_start_matches('\n');
    }
    if let Some((_, remainder)) = after_header.split_once("\n\n") {
        return remainder;
    }
    after_header
}

fn strip_polite_prefixes(mut text: String) -> String {
    loop {
        let mut changed = false;
        for prefix in POLITE_PREFIXES {
            let trimmed = text.trim_start();
            if let Some(rest) = trimmed.strip_prefix(prefix)
                && (rest.is_empty() || !rest.starts_with(|c: char| c.is_alphabetic()))
            {
                text = rest.trim_start().to_owned();
                changed = true;
                break;
            }
        }
        if !changed {
            return text;
        }
    }
}

/// Classifies a user prompt into a coarse task class using deterministic heuristics.
pub fn classify_task(prompt: &str) -> TaskClass {
    let trimmed = strip_message_wrappers(prompt).trim();
    if trimmed.is_empty() {
        return TaskClass::Standard;
    }
    let lower = trimmed.to_ascii_lowercase();
    let leading = strip_polite_prefixes(lower.clone());
    let sentences = count_sentences(trimmed);

    let starts_action = starts_with_verb(&leading, ACTION_VERBS);
    let starts_durable = DURABLE_MARKERS
        .iter()
        .any(|marker| starts_with_marker(&leading, marker));
    let starts_request = starts_with_verb(&leading, REQUEST_MARKERS)
        && !EDIT_VERBS.iter().any(|verb| contains_marker(&lower, verb));
    let is_question = starts_with_verb(&leading, INTERROGATIVE_MARKERS)
        || starts_request
        || (trimmed.ends_with('?') && !starts_action && !starts_durable);
    if is_question {
        return TaskClass::Question;
    }

    if DURABLE_MARKERS
        .iter()
        .any(|marker| contains_marker(&lower, marker))
    {
        return TaskClass::Durable;
    }

    let has_complex_marker = COMPLEX_MARKERS
        .iter()
        .any(|marker| contains_marker(&lower, marker));
    if has_complex_marker || trimmed.chars().count() > 240 || sentences >= 3 {
        return TaskClass::Complex;
    }

    let single_clause = !contains_marker(&lower, "and") && !contains_marker(&lower, "then");
    if starts_action && single_clause && sentences == 1 && trimmed.chars().count() <= 80 {
        return TaskClass::Trivial;
    }

    TaskClass::Standard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversational_prompts_never_require_a_plan_or_goal() {
        let long = "Refactor the sandbox gate across all crates and then explain the changes to me";
        assert!(classify_intent(long).plan_requirement);
        let companion = classify_intent_for(long, true);
        assert!(!companion.plan_requirement);
        assert!(!companion.goal_expected);
        assert_eq!(companion.task_class, TaskClass::Standard);

        let question = "What is the time?";
        assert_eq!(
            classify_intent_for(question, true),
            classify_intent_for(question, false)
        );
    }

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
        assert!(TaskClass::Durable.guidance().contains("cron.create"));
    }

    #[test]
    fn fixes_questions_actions_filenames_and_marker_boundaries() {
        assert_eq!(classify_task("Can you run cargo test?"), TaskClass::Trivial);
        assert_eq!(
            classify_task("How do I delete a branch?"),
            TaskClass::Question
        );
        assert_eq!(classify_task("Fix typo in README.md"), TaskClass::Trivial);
        assert_eq!(
            classify_task("Please fix the typo in README"),
            TaskClass::Trivial
        );
        assert_eq!(classify_task("Add a cron parser"), TaskClass::Trivial);
        assert_eq!(
            classify_task("Implement a monitor dashboard"),
            TaskClass::Complex
        );
        assert_eq!(classify_task("Reschedule the review"), TaskClass::Standard);
        assert_eq!(
            classify_task("Could you schedule a nightly job?"),
            TaskClass::Durable
        );
        assert_eq!(
            classify_task("Describe and fix all crates"),
            TaskClass::Complex
        );
        assert_ne!(
            classify_task("List files and fix the build"),
            TaskClass::Question
        );
        assert_eq!(classify_task("List files"), TaskClass::Question);
        assert_eq!(classify_task("Fix_bug in parser"), TaskClass::Standard);
    }

    #[test]
    fn intent_assessment_maps_capabilities_and_plan_requirement() {
        let question = classify_intent("What does the loop do?");
        assert_eq!(question.task_class, TaskClass::Question);
        assert!(question.suggested_capabilities.is_empty());
        assert!(!question.plan_requirement && !question.goal_expected);

        let complex = classify_intent("Refactor the sandbox gate across all crates");
        assert_eq!(complex.task_class, TaskClass::Complex);
        assert!(complex.plan_requirement);
        assert!(!complex.goal_expected);
        assert!(
            complex
                .suggested_capabilities
                .iter()
                .any(|capability| capability == "plan.update")
        );

        let durable = classify_intent("Schedule a nightly memory consolidation job");
        assert_eq!(durable.task_class, TaskClass::Durable);
        assert!(durable.goal_expected);
        assert!(
            durable
                .suggested_capabilities
                .iter()
                .any(|c| c == "goal.set")
        );
        assert!(
            durable
                .suggested_capabilities
                .iter()
                .any(|c| c == "cron.create")
        );

        let round: IntentAssessment =
            serde_json::from_str(&serde_json::to_string(&complex).unwrap()).unwrap();
        assert_eq!(round, complex);
        assert_eq!(IntentAssessment::default().task_class, TaskClass::Standard);
    }

    #[test]
    fn strips_bot_hive_and_steer_prefixes() {
        assert_eq!(
            classify_task("[Bot Identity: Alex | role: reviewer]\n\nWhat does the loop do?"),
            TaskClass::Question
        );
        assert_eq!(
            classify_task(
                "[Bot Identity: Alex | role: reviewer]\nYou review pull requests.\n\nRefactor all crates"
            ),
            TaskClass::Complex
        );
        assert_eq!(
            classify_task("[Hive Context: hive | Members: a,b | description]\n\nExplain the gate"),
            TaskClass::Question
        );
        assert_eq!(
            classify_task("[Steer]: Refactor the sandbox gate across all crates"),
            TaskClass::Complex
        );
    }
}
