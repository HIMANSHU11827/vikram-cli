use regex::Regex;
use std::sync::LazyLock;

static REDACTION_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    // Patterns: key=value, password, token, api_key, secret, bearer, sk-, ghp_, AKIA, JWT
    let patterns: &[(&str, &str)] = &[
        (
            r"(?i)(api[_-]?key|token|secret|password|passwd|pwd)\s*[:=]\s*\S+",
            "$1=[REDACTED]",
        ),
        (r"Bearer\s+\S+", "Bearer [REDACTED]"),
        (r"sk-[A-Za-z0-9_-]+", "[REDACTED]"),
        (r"ghp_[A-Za-z0-9_]+", "[REDACTED]"),
        (r"AKIA[A-Z0-9]+", "[REDACTED]"),
        (
            r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
            "[REDACTED]",
        ),
    ];
    patterns
        .iter()
        .map(|(pat, repl)| {
            (
                Regex::new(pat).expect("valid static redaction regex"),
                *repl,
            )
        })
        .collect()
});

/// Mask secrets (API keys, tokens, passwords) in text using regex patterns.
pub fn redact_text(input: &str) -> String {
    let mut out = input.to_string();
    for (re, repl) in REDACTION_PATTERNS.iter() {
        out = re.replace_all(&out, *repl).to_string();
    }
    out
}

/// Returns true if text contains a secret pattern.
pub fn is_secret(text: &str) -> bool {
    redact_text(text) != text
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redacts_api_key() {
        let s = "api_key=abc123secret";
        assert!(redact_text(s).contains("[REDACTED]"));
        assert!(is_secret(s));
    }
    #[test]
    fn non_secret() {
        assert!(!is_secret("hello world"));
    }
    #[test]
    fn bearer() {
        assert_eq!(redact_text("Bearer xyz"), "Bearer [REDACTED]");
    }
}
/// True when a memory note/line is only assistant greeting chatter (e.g. "note: Good morning,
/// sir. I am online and at your service."). Such lines are never durable memory and must not be
/// injected into prompts, where the model otherwise copies the greeting pattern into replies.
pub fn is_greeting_memory_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const READINESS: &[&str] = &[
        "i am online",
        "i'm online",
        "i am ready",
        "i'm ready",
        "at your service",
        "standing by",
        "shall we begin",
        "how may i be of service",
        "how may i assist",
        "how can i help",
        "how may i help",
        "ready to help",
        "here to help",
        "welcome back",
    ];
    const SALUTATION: &[&str] = &[
        "good morning",
        "good evening",
        "good afternoon",
        "good day",
        "hello, sir",
        "hello sir",
        "hi, sir",
        "hey, sir",
        "greetings, sir",
    ];
    let is_note_line = lower.contains("note:") || lower.contains("session_note");
    let has_readiness = READINESS.iter().any(|marker| lower.contains(marker));
    let has_salutation = SALUTATION.iter().any(|marker| lower.contains(marker));
    has_readiness || (is_note_line && has_salutation)
}

/// Drop greeting-chatter lines from a memory markdown block while keeping every other line.
pub fn strip_greeting_memory_lines(text: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| !is_greeting_memory_line(line))
        .collect();
    kept.join("\n")
}

#[cfg(test)]
mod greeting_memory_tests {
    use super::*;

    #[test]
    fn greeting_notes_are_identified_and_stripped() {
        assert!(is_greeting_memory_line(
            "- [1 | companion] note: Good morning, sir. I am online and standing by."
        ));
        assert!(is_greeting_memory_line(
            "- `session_note:seq_1`: [remind] I'm online, sir. Shall we begin?"
        ));
        assert!(!is_greeting_memory_line(
            "- [1 | companion] note: Quantum entanglement links two particles."
        ));
        let text = "# MEMORY\n- a note: Good morning, sir. I am ready.\n- keep this fact\n";
        let cleaned = strip_greeting_memory_lines(text);
        assert!(cleaned.contains("keep this fact"));
        assert!(!cleaned.contains("Good morning"));
    }
}
