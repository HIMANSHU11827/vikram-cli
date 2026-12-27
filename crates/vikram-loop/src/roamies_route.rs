//! Zero-cost keyword job router & Lite-mode profile ported from Roamies
//! (`sidecar/route.mjs` and `sidecar/lite.mjs`).

use std::collections::HashMap;

/// Heavy-job categories in priority order (first configured & runnable wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JobKind {
    Computer,
    Code,
    Agents,
    Draw,
    Web,
}

impl JobKind {
    pub const ORDER: [JobKind; 5] = [
        JobKind::Computer,
        JobKind::Code,
        JobKind::Agents,
        JobKind::Draw,
        JobKind::Web,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Computer => "computer",
            JobKind::Code => "code",
            JobKind::Agents => "agents",
            JobKind::Draw => "draw",
            JobKind::Web => "web",
        }
    }
}

/// Parsed `provider:model` specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSpec {
    pub provider: String,
    pub model: String,
    pub spec: String,
}

/// Parses `"provider:model"` (model IDs may contain colons).
pub fn parse_spec(spec: &str) -> Option<ModelSpec> {
    let s = spec.trim();
    let idx = s.find(':')?;
    if idx == 0 || idx == s.len() - 1 {
        return None;
    }
    Some(ModelSpec {
        provider: s[..idx].to_owned(),
        model: s[idx + 1..].to_owned(),
        spec: s.to_owned(),
    })
}

/// Returns `true` for short chitchat greetings/acknowledgements that never need a heavy model.
pub fn is_chitchat(text: &str) -> bool {
    let t = text
        .trim()
        .trim_end_matches(|c: char| matches!(c, '.' | '!' | '?'))
        .trim()
        .to_ascii_lowercase();
    matches!(
        t.as_str(),
        "thanks"
            | "thank you"
            | "thx"
            | "ok"
            | "okay"
            | "cool"
            | "nice"
            | "great"
            | "got it"
            | "perfect"
            | "awesome"
            | "yes"
            | "yep"
            | "yeah"
            | "no"
            | "nope"
            | "sure"
            | "stop"
            | "never mind"
            | "nevermind"
            | "good"
            | "hi"
            | "hello"
            | "hey"
    )
}

fn contains_word(haystack_lower: &str, words: &[&str]) -> bool {
    words.iter().any(|w| {
        if w.contains(' ') {
            haystack_lower.contains(w)
        } else {
            haystack_lower
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                .any(|tok| tok == *w)
        }
    })
}

/// Classifies a user request into matching [`JobKind`]s in priority order.
pub fn job_kinds(text: &str) -> Vec<JobKind> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('(') || is_chitchat(trimmed) {
        return Vec::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let mut out = Vec::new();

    if contains_word(
        &lower,
        &[
            "click",
            "double-click",
            "right-click",
            "scroll",
            "drag",
            "screenshot",
            "on my screen",
            "on my desktop",
            "on my computer",
            "take over my",
        ],
    ) {
        out.push(JobKind::Computer);
    }
    if contains_word(
        &lower,
        &[
            "code",
            "script",
            "function",
            "debug",
            "refactor",
            "compile error",
            "stack trace",
            "cargo",
            "git",
            "docker",
            "pytest",
            "npm",
            "bash",
        ],
    ) {
        out.push(JobKind::Code);
    }
    if contains_word(
        &lower,
        &[
            "send an agent",
            "background agent",
            "run an agent",
            "delegate",
            "spin up an agent",
        ],
    ) {
        out.push(JobKind::Agents);
    }
    if contains_word(
        &lower,
        &[
            "draw",
            "diagram",
            "sketch",
            "flowchart",
            "mind map",
            "infographic",
            "timeline",
            "bar chart",
            "pie chart",
            "illustrate",
            "visualize",
        ],
    ) {
        out.push(JobKind::Draw);
    }
    if contains_word(
        &lower,
        &[
            "search the web",
            "search online",
            "look it up",
            "google",
            "browse the web",
            "latest news",
            "research online",
        ],
    ) {
        out.push(JobKind::Web);
    }
    out
}

/// Picks the first configured and runnable heavy model for `kinds`.
pub fn pick_heavy<F>(
    kinds: &[JobKind],
    heavy: &HashMap<JobKind, String>,
    mut can_run: F,
) -> Option<(JobKind, ModelSpec)>
where
    F: FnMut(&str, &str) -> bool,
{
    for &kind in kinds {
        if let Some(raw) = heavy.get(&kind)
            && let Some(spec) = parse_spec(raw)
            && can_run(&spec.provider, &spec.model)
        {
            return Some((kind, spec));
        }
    }
    None
}

/// Lite mode constants for small/local models (~4B) ported from `sidecar/lite.mjs`.
pub const LITE_BUDGET_TOKENS: usize = 12_000;
pub const LITE_MAX_TURNS: usize = 6;
pub const LITE_TOOLS: &[&str] = &[
    "remember_commitment",
    "update_commitment",
    "snooze_reminder",
    "list_commitments",
    "show_list",
    "forget_fact",
    "open",
    "web_search",
    "about_vikram",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_requests_and_ignores_chitchat() {
        assert!(job_kinds("thanks!").is_empty());
        assert_eq!(job_kinds("draw a flowchart"), vec![JobKind::Draw]);
        assert_eq!(
            job_kinds("click the button and debug cargo"),
            vec![JobKind::Computer, JobKind::Code]
        );
    }

    #[test]
    fn pick_heavy_respects_priority_and_runnable_check() {
        let mut heavy = HashMap::new();
        heavy.insert(JobKind::Computer, "anthropic:claude-opus-4".into());
        heavy.insert(JobKind::Code, "openai:gpt-5".into());
        let picked = pick_heavy(&[JobKind::Computer, JobKind::Code], &heavy, |p, _| {
            p == "openai"
        });
        assert_eq!(picked.unwrap().0, JobKind::Code);
    }
}
