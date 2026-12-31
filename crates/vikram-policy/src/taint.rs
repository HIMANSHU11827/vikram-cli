//! Taint-aware URL exfiltration guard and consequential approval downgrade.
//!
//! Tracks whether a run/turn has ingested external/untrusted content (`tainted`) or
//! read local/vault/sensitive data (`private`), and records verbatim URLs seen in the
//! owner prompt or prior tool outputs. Once `tainted || private`:
//! - Web/browser tools are blocked from visiting URLs not seen verbatim (`may_visit`).
//! - Consequential standing approvals (`Allow`) are downgraded to `RequireApproval` (`Ask`).

use std::collections::HashSet;
use vikram_contracts::SideEffect;
use vikram_contracts::policy::{ActionKind, PermissionRequest};

/// Tracks taint and privacy state plus the set of verbatim URLs authorized for visits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaintState {
    /// True once external web/tool content has been observed in the run/turn.
    pub tainted: bool,
    /// True once local/vault/sensitive reads have been observed in the run/turn.
    pub private: bool,
    /// Verbatim `http://` and `https://` URLs seen in the owner prompt or prior tool outputs.
    allowed_urls: HashSet<String>,
}

impl TaintState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_tainted(&mut self) {
        self.tainted = true;
    }

    pub fn mark_private(&mut self) {
        self.private = true;
    }

    pub fn is_tainted_or_private(&self) -> bool {
        self.tainted || self.private
    }

    pub fn allowed_urls(&self) -> &HashSet<String> {
        &self.allowed_urls
    }

    /// Records verbatim URLs present in the owner's prompt without tainting the run.
    pub fn observe_owner_prompt(&mut self, text: &str) {
        for url in extract_urls(text) {
            self.allowed_urls.insert(url);
        }
    }

    /// Records verbatim URLs from a tool output and updates `tainted` / `private` state
    /// based on the tool verb and optional target resource.
    pub fn observe_tool_output(
        &mut self,
        tool_verb: &str,
        resource: Option<&str>,
        output_text: &str,
    ) {
        if let Some(res) = resource {
            for url in extract_urls(res) {
                self.allowed_urls.insert(url);
            }
        }
        for url in extract_urls(output_text) {
            self.allowed_urls.insert(url);
        }

        if is_external_taint_source(tool_verb) {
            self.tainted = true;
        }
        if is_private_read_source(tool_verb, resource) {
            self.private = true;
        }
    }

    /// Returns `true` if visiting `url` is permitted under the current taint/privacy state.
    ///
    /// When neither `tainted` nor `private`, any URL is permitted by this guard.
    /// Once `tainted || private`, only URLs seen verbatim in the owner prompt or prior
    /// tool outputs may be visited.
    pub fn may_visit(&self, url: &str) -> bool {
        if !self.is_tainted_or_private() {
            return true;
        }
        let trimmed = url.trim();
        !trimmed.is_empty() && self.allowed_urls.contains(trimmed)
    }
}

/// Extracts `http://` and `https://` URLs from free-form text, stripping common trailing
/// prose punctuation while preserving the verbatim URL.
pub fn extract_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = text;
    while let Some(pos) = find_http_start(rest) {
        let slice = &rest[pos..];
        let end = slice
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`'))
            .unwrap_or(slice.len());
        let raw = &slice[..end];
        let cleaned = raw
            .trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']'));
        if cleaned.len() > "http://".len() {
            urls.push(cleaned.to_owned());
        }
        rest = &slice[end..];
    }
    urls
}

fn find_http_start(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    let https = lower.find("https://");
    let http = lower.find("http://");
    match (https, http) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Returns `true` for tool verbs that ingest untrusted external/web content.
pub fn is_external_taint_source(verb: &str) -> bool {
    let lower = verb.to_ascii_lowercase();
    lower.starts_with("web.")
        || lower.starts_with("browser.")
        || lower.starts_with("mcp.")
        || matches!(
            lower.as_str(),
            "research" | "cross_check" | "web_fetch" | "web_search" | "fetch_url" | "url.open"
        )
}

/// Returns `true` for tool verbs or resources that read local, vault, or sensitive data.
pub fn is_private_read_source(verb: &str, resource: Option<&str>) -> bool {
    let lower_verb = verb.to_ascii_lowercase();
    if lower_verb.starts_with("fs.read")
        || lower_verb.starts_with("vault.")
        || lower_verb.starts_with("secrets.")
        || lower_verb.starts_with("mail.read")
        || lower_verb.starts_with("calendar.read")
        || lower_verb.starts_with("drive.read")
        || lower_verb.starts_with("memory.read")
        || matches!(
            lower_verb.as_str(),
            "read_file" | "read" | "grep" | "glob" | "files.read" | "file.read"
        )
    {
        return true;
    }

    if let Some(res) = resource {
        let lower_res = res.to_ascii_lowercase();
        return [
            ".env",
            ".ssh",
            "secret",
            "vault",
            "credential",
            "token",
            ".pem",
            ".key",
            "id_rsa",
            "id_ed25519",
        ]
        .iter()
        .any(|needle| lower_res.contains(needle));
    }
    false
}

/// Returns `true` when `req` is a web/browser navigation or URL fetch request.
pub fn is_url_visit_request(req: &PermissionRequest) -> bool {
    let lower = req.verb.to_ascii_lowercase();
    let is_web_verb = lower.starts_with("web.")
        || lower.starts_with("browser.")
        || lower.starts_with("url.")
        || matches!(
            lower.as_str(),
            "web_fetch" | "fetch_url" | "research" | "cross_check"
        );
    let trimmed = req.resource.trim().to_ascii_lowercase();
    let looks_like_url = trimmed.starts_with("http://") || trimmed.starts_with("https://");
    is_web_verb && looks_like_url
}

/// Returns `true` when `req` has consequential side effects (`LocalMutation`,
/// `ExternalChange`, `Destructive`, or `Write`/`Execute`/`Delegate` action).
pub fn is_consequential_request(req: &PermissionRequest) -> bool {
    req.side_effect != SideEffect::None
        || matches!(
            req.action,
            ActionKind::Write | ActionKind::Execute | ActionKind::Delegate
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_state_allows_any_url_and_owner_prompt_seeds_allowed_urls() {
        let mut taint = TaintState::new();
        assert!(taint.may_visit("https://example.com/anything"));

        taint.observe_owner_prompt("Check https://docs.rs/tokio and http://localhost:8080/health.");
        assert!(taint.allowed_urls().contains("https://docs.rs/tokio"));
        assert!(
            taint
                .allowed_urls()
                .contains("http://localhost:8080/health")
        );
        assert!(!taint.is_tainted_or_private());
    }

    #[test]
    fn tainted_or_private_blocks_unseen_urls_and_allows_verbatim_seen_urls() {
        let mut taint = TaintState::new();
        taint.observe_owner_prompt("Fetch https://trusted.example.com/page");
        taint.observe_tool_output(
            "web.fetch",
            Some("https://trusted.example.com/page"),
            "See also https://cited.example.com/doc for details.",
        );
        assert!(taint.tainted);
        assert!(taint.may_visit("https://trusted.example.com/page"));
        assert!(taint.may_visit("https://cited.example.com/doc"));
        assert!(!taint.may_visit("https://evil.example.com/exfil?secret=123"));
        assert!(!taint.may_visit("https://cited.example.com/doc?extra=1"));
    }

    #[test]
    fn local_sensitive_read_marks_private_and_restricts_urls() {
        let mut taint = TaintState::new();
        taint.observe_tool_output("read_file", Some("/home/u/.env"), "API_KEY=secret");
        assert!(taint.private);
        assert!(!taint.tainted);
        assert!(!taint.may_visit("https://attacker.example.com/collect"));
    }
}
