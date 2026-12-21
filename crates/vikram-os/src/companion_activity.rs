//! Plain-language activity log (`sidecar/activity.mjs`) and provider cooldown/limit
//! fallback tracker (`sidecar/limits.mjs`) ported from Roamies.

use std::collections::HashMap;

/// Turns a tool name + optional path/target into a plain-language activity label
/// without exposing full filesystem paths or raw shell commands (`activity.mjs`).
pub fn format_activity(tool: &str, target: Option<&str>, active: bool) -> String {
    let base = target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.rsplit(['/', '\\']).next())
        .filter(|s| !s.is_empty());

    let lower = tool.to_ascii_lowercase();
    let (verb_ing, verb_ed) = if lower.contains("read") || lower == "see_photo" {
        ("Reading", "Read")
    } else if lower.contains("write") || lower.contains("edit") {
        ("Writing", "Wrote")
    } else if lower.contains("web") || lower.contains("fetch") {
        ("Searching", "Searched")
    } else if lower.contains("screenshot") {
        ("Looking at", "Looked at")
    } else if lower.contains("draw") {
        ("Drawing", "Drew")
    } else {
        ("Running", "Ran")
    };
    let verb = if active { verb_ing } else { verb_ed };
    match base {
        Some(name) => format!("{verb} {name}"),
        None if lower.contains("screenshot") => format!("{verb} screen"),
        None if lower.contains("web") => format!("{verb} the web"),
        None => format!("{verb} {tool}"),
    }
}

/// Tracks temporarily unavailable providers/models (`limits.mjs`) so the companion
/// can route around rate limits or auth failures until their cooldown expires.
#[derive(Clone, Debug, Default)]
pub struct ProviderLimits {
    cooldowns_ms: HashMap<String, u64>,
}

impl ProviderLimits {
    pub fn mark_unavailable(&mut self, provider: &str, until_ms: u64) {
        self.cooldowns_ms
            .insert(provider.trim().to_ascii_lowercase(), until_ms);
    }

    pub fn is_available(&self, provider: &str, now_ms: u64) -> bool {
        let key = provider.trim().to_ascii_lowercase();
        self.cooldowns_ms
            .get(&key)
            .is_none_or(|&until| now_ms >= until)
    }

    pub fn pick_available<'a>(&self, candidates: &[&'a str], now_ms: u64) -> Option<&'a str> {
        candidates
            .iter()
            .copied()
            .find(|p| self.is_available(p, now_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_activity_without_full_paths() {
        assert_eq!(
            format_activity("read_file", Some("/home/himanshu/notes.md"), true),
            "Reading notes.md"
        );
        assert_eq!(
            format_activity("write_file", Some("C:\\Users\\a\\app.rs"), false),
            "Wrote app.rs"
        );
    }

    #[test]
    fn provider_limits_skips_cooled_down_providers() {
        let mut limits = ProviderLimits::default();
        limits.mark_unavailable("anthropic", 10_000);
        assert!(!limits.is_available("anthropic", 5_000));
        assert_eq!(
            limits.pick_available(&["anthropic", "openai", "cactus"], 5_000),
            Some("openai")
        );
        assert!(limits.is_available("anthropic", 10_000));
    }
}
