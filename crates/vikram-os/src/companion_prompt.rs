//! Companion prompt builders ported from Roamies (`sidecar/looknote.mjs`, `sidecar/quote.mjs`,
//! and `<live-state>` context injection).

use crate::companion_habits::{FocusSession, now_unix_ms};
use vikram_providers::vikram_home_dir;

const QUOTE_CAP: usize = 1500;

/// Quotes the user's exact words verbatim (capped at `max` chars) so model/agent handoffs never drift.
pub fn exact_words(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    let count = t.chars().count();
    if count <= max {
        format!("“{t}”")
    } else {
        let head: String = t.chars().take(max).collect();
        format!("“{head}… [{} more characters not shown]”", count - max)
    }
}

/// Opens a background agent brief with the user's verbatim words (`quote.mjs::userWordsBlock`).
pub fn user_words_block(user_name: &str, words: &str) -> String {
    let q = exact_words(words, QUOTE_CAP);
    if q.is_empty() {
        String::new()
    } else {
        format!(
            "{user_name}'s exact words, quoted verbatim. The brief below is their assistant's reading of them; if the two ever differ, their words win:\n{q}"
        )
    }
}

/// Emits a persona-continuity reminder when the user switched looks mid-conversation (`looknote.mjs`).
pub fn look_switch_line(seen_looks: &[&str], current: &str, user_name: &str) -> String {
    let others: Vec<&str> = seen_looks
        .iter()
        .copied()
        .filter(|&l| !l.eq_ignore_ascii_case(current))
        .collect();
    if others.is_empty() {
        return String::new();
    }
    let them = if others.len() > 1 {
        format!("{} and {}", others[..others.len() - 1].join(", "), others[others.len() - 1])
    } else {
        others[0].to_owned()
    };
    let noun = if others.len() > 1 {
        "other characters"
    } else {
        "another character"
    };
    format!(
        "- You are {current}. {user_name} switched your look since earlier in this conversation: the replies there from {them} were {noun}. Speak only as {current}, and never call yourself {them}.\n"
    )
}

/// Builds the `<live-state>` context block for companion turns (active focus block, open reminders, routed job).
pub fn build_live_state(routed_kinds: &[&str]) -> String {
    let mut lines = Vec::new();
    let now_ms = now_unix_ms();

    let focus_path = vikram_home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("companion")
        .join("focus.json");
    if let Ok(raw) = std::fs::read_to_string(&focus_path)
        && let Ok(focus) = serde_json::from_str::<FocusSession>(&raw)
        && focus.is_active(now_ms)
    {
        lines.push(format!(
            "- Focus mode active: \"{}\" ({} min remaining).",
            focus.goal,
            focus.remaining_mins(now_ms)
        ));
    }

    if !routed_kinds.is_empty() {
        lines.push(format!("- Detected request kind(s): {}.", routed_kinds.join(", ")));
    }

    if lines.is_empty() {
        return String::new();
    }
    format!("<live-state>\n{}\n</live-state>", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_and_truncates_verbatim_words() {
        assert_eq!(exact_words("  make it bigger  ", 100), "“make it bigger”");
        let long = exact_words("abcdefghij", 4);
        assert!(long.contains("6 more characters not shown"));
    }

    #[test]
    fn look_switch_note_mentions_previous_persona() {
        let line = look_switch_line(&["JARVIS"], "Vikram", "User");
        assert!(line.contains("You are Vikram"));
        assert!(line.contains("JARVIS"));
        assert!(look_switch_line(&["Vikram"], "Vikram", "User").is_empty());
    }
}
