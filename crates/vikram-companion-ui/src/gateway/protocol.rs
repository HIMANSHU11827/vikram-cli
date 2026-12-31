//! Gateway v2 wire shapes: submission envelopes, permissions payloads, backoff and redaction.

use serde_json::{Value, json};

use crate::model::{PermissionData, PermissionOption};

pub const MAX_SNIPPET_CHARS: usize = 200;
pub const BACKOFF_MS: [u64; 6] = [500, 1_000, 2_000, 4_000, 8_000, 15_000];
pub const BACKOFF_RESET_AFTER_MS: u64 = 5_000;
pub const SUBMIT_PATH: &str = "/v2/submit";
pub const APPROVALS_RESOLVE_PATH: &str = "/v2/approvals/resolve";
pub const PERMISSIONS_PATH: &str = "/v2/permissions";

fn submission_envelope(id: &str, session_id: &str, op: Value) -> Value {
    json!({
        "id": id,
        "session_id": session_id,
        "epoch": 0,
        "op": op,
    })
}

pub fn submit_prompt_body(id: &str, session_id: &str, prompt: &str) -> Value {
    submission_envelope(
        id,
        session_id,
        json!({ "op": "user_prompt", "text": prompt, "delivery": "queue" }),
    )
}

pub fn interrupt_body(id: &str, session_id: &str) -> Value {
    submission_envelope(id, session_id, json!({ "op": "interrupt" }))
}

pub fn approval_body(id: &str, session_id: &str, request_id: &str, allow_once: bool) -> Value {
    let decision = if allow_once {
        json!({ "decision": "allow_once" })
    } else {
        json!({ "decision": "deny", "reason": null })
    };
    submission_envelope(
        id,
        session_id,
        json!({ "op": "approve", "request_id": request_id, "decision": decision }),
    )
}

pub fn answer_ask_body(id: &str, session_id: &str, request_id: &str, answer: &str) -> Value {
    submission_envelope(
        id,
        session_id,
        json!({ "op": "answer_ask_user", "request_id": request_id, "answer": answer }),
    )
}

pub fn permission_set_body(permission: &str) -> Value {
    json!({ "permission": permission })
}

/// Escapes control characters, collapses whitespace and truncates to <= 200 chars.
pub fn sanitize_snippet(text: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for ch in text.chars() {
        let mapped = if ch.is_control() {
            ' '
        } else if ch == '"' {
            '\''
        } else {
            ch
        };
        if mapped == ' ' {
            if last_space || out.is_empty() {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(mapped);
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= MAX_SNIPPET_CHARS {
        return trimmed.to_owned();
    }
    let mut short: String = trimmed.chars().take(MAX_SNIPPET_CHARS - 1).collect();
    short.push('…');
    short
}

/// Parses `GET/POST /v2/permissions` payloads; malformed input yields a readable error.
pub fn parse_permissions_payload(v: &Value) -> Result<PermissionData, String> {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        let reason = v
            .get("error")
            .or_else(|| v.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sanitize_snippet)
            .unwrap_or_else(|| "gateway refused the permissions request".to_owned());
        return Err(sanitize_snippet(&format!(
            "Permissions unavailable: {reason}"
        )));
    }
    let permission = v
        .get("permission")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Permissions response is missing `permission`".to_owned())?
        .to_owned();
    let label = v
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| permission.clone());
    let raw_options = v
        .get("options")
        .and_then(Value::as_array)
        .ok_or_else(|| "Permissions response is missing `options`".to_owned())?;
    let mut options = Vec::new();
    for option in raw_options {
        let Some(value) = option
            .get("value")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let option_label = option
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(value);
        options.push(PermissionOption {
            value: value.to_owned(),
            label: option_label.to_owned(),
        });
    }
    if options.is_empty() {
        return Err("Permissions response has no usable options".to_owned());
    }
    Ok(PermissionData {
        permission,
        label,
        options,
    })
}

/// Removes userinfo and replaces any query/fragment with `<redacted>` for safe logging.
pub fn redact_url(raw: &str) -> String {
    let (scheme, rest) = match raw.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, raw),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let host_part = match authority.rsplit_once('@') {
        Some((_, host)) => host,
        None => authority,
    };
    let (path, has_sensitive_tail) = match tail.find(['?', '#']) {
        Some(pos) => (&tail[..pos], true),
        None => (tail, false),
    };
    let mut out = String::new();
    if let Some(scheme) = scheme {
        out.push_str(scheme);
        out.push_str("://");
    }
    out.push_str(host_part);
    out.push_str(path);
    if has_sensitive_tail {
        out.push_str("?<redacted>");
    }
    out
}

/// Redacts an explicit secret value if it appears in a log/error string.
pub fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) => text.replace(secret, "<redacted>"),
        None => text.to_owned(),
    }
}

pub fn backoff_base_ms(failure_index: u32) -> u64 {
    let idx = (failure_index as usize).min(BACKOFF_MS.len() - 1);
    BACKOFF_MS[idx]
}

/// Base delay with ±10% jitter; `jitter` is expected in [0, 1).
pub fn backoff_delay_ms(failure_index: u32, jitter: f32) -> u64 {
    let base = backoff_base_ms(failure_index) as f64;
    let j = (jitter.clamp(0.0, 1.0)) as f64;
    let factor = 0.9 + 0.2 * j;
    (base * factor).round() as u64
}

/// Tracks consecutive stream failures and resets after 5s of stable live streaming.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Records a failed attempt and returns `(attempt_number, delay_ms)`.
    pub fn on_failure(&mut self, jitter: f32) -> (u32, u64) {
        let index = self.failures;
        self.failures = self.failures.saturating_add(1);
        (self.failures, backoff_delay_ms(index, jitter))
    }

    /// Called when a live stream ends; resets the table after `BACKOFF_RESET_AFTER_MS`.
    pub fn on_live_ended(&mut self, live_ms: u64) {
        if live_ms >= BACKOFF_RESET_AFTER_MS {
            self.failures = 0;
        }
    }

    pub fn reset(&mut self) {
        self.failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submission_bodies_match_gateway_contract() {
        let submit = submit_prompt_body("ui-10-0", "companion", "hello");
        assert_eq!(submit["id"], "ui-10-0");
        assert_eq!(submit["session_id"], "companion");
        assert_eq!(submit["epoch"], 0);
        assert_eq!(submit["op"]["op"], "user_prompt");
        assert_eq!(submit["op"]["text"], "hello");
        assert_eq!(submit["op"]["delivery"], "queue");
        assert_eq!(submit.as_object().unwrap().len(), 4);

        let interrupt = interrupt_body("ui-11-1", "companion");
        assert_eq!(interrupt["id"], "ui-11-1");
        assert_eq!(interrupt["op"]["op"], "interrupt");
        assert_eq!(interrupt["op"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn approval_bodies_and_answer_match_contract() {
        let allow = approval_body("ui-1-0", "ses-x", "req-7", true);
        assert_eq!(allow["session_id"], "ses-x");
        assert_eq!(allow["epoch"], 0);
        assert_eq!(allow["op"]["op"], "approve");
        assert_eq!(allow["op"]["request_id"], "req-7");
        assert_eq!(allow["op"]["decision"]["decision"], "allow_once");
        assert!(allow["op"]["decision"].get("reason").is_none());

        let deny = approval_body("ui-1-1", "ses-x", "req-7", false);
        assert_eq!(deny["op"]["decision"]["decision"], "deny");
        assert!(
            deny["op"]["decision"]
                .as_object()
                .unwrap()
                .contains_key("reason")
        );
        assert!(deny["op"]["decision"]["reason"].is_null());

        let answer = answer_ask_body("ui-2-0", "companion", "ask-3", "Daft Punk");
        assert_eq!(answer["op"]["op"], "answer_ask_user");
        assert_eq!(answer["op"]["request_id"], "ask-3");
        assert_eq!(answer["op"]["answer"], "Daft Punk");

        assert_eq!(permission_set_body("plan"), json!({ "permission": "plan" }));
    }

    #[test]
    fn parses_permissions_and_falls_back_labels() {
        let payload = json!({
            "ok": true,
            "permission": "accept edit",
            "label": "Accept edit",
            "options": [
                {"value": "ask", "label": "Ask"},
                {"value": "accept edit", "label": "Accept edit"},
                {"value": "plan"}
            ]
        });
        let data = parse_permissions_payload(&payload).unwrap();
        assert_eq!(data.permission, "accept edit");
        assert_eq!(data.label, "Accept edit");
        assert_eq!(data.options.len(), 3);
        assert_eq!(data.options[2].label, "plan");

        let fallback = parse_permissions_payload(&json!({
            "permission": "ask",
            "options": [{"value": "ask"}]
        }))
        .unwrap();
        assert_eq!(fallback.label, "ask");

        assert!(parse_permissions_payload(&json!({"options": [{"value": "x"}]})).is_err());
        assert!(parse_permissions_payload(&json!({"permission": "x", "options": []})).is_err());
        assert!(parse_permissions_payload(&json!("nope")).is_err());
        let refused =
            parse_permissions_payload(&json!({"ok": false, "error": "read only"})).unwrap_err();
        assert!(refused.contains("read only"));
    }

    #[test]
    fn redaction_strips_userinfo_and_query() {
        let raw = "http://user:hunter2@127.0.0.1:4096/v2/events?session_id=companion&token=sekret";
        let red = redact_url(raw);
        assert_eq!(red, "http://127.0.0.1:4096/v2/events?<redacted>");
        assert!(!red.contains("hunter2"));
        assert!(!red.contains("sekret"));
        assert_eq!(
            redact_url("http://127.0.0.1:4096/v2/events"),
            "http://127.0.0.1:4096/v2/events"
        );
        assert_eq!(
            redact_secret("bearer abc123 failed", Some("abc123")),
            "bearer <redacted> failed"
        );
        assert_eq!(redact_secret("no secret here", None), "no secret here");
    }

    #[test]
    fn snippet_is_escaped_and_bounded() {
        let raw = format!("bad\n\"thing\"\t{}", "z".repeat(500));
        let snip = sanitize_snippet(&raw);
        assert!(snip.chars().count() <= MAX_SNIPPET_CHARS);
        assert!(!snip.contains('\n'));
        assert!(!snip.contains('\t'));
        assert!(!snip.contains('"'));
        assert_eq!(sanitize_snippet("  a   b  "), "a b");
    }

    #[test]
    fn backoff_table_jitter_and_reset() {
        assert_eq!(
            (0..8).map(|i| backoff_delay_ms(i, 0.5)).collect::<Vec<_>>(),
            vec![500, 1000, 2000, 4000, 8000, 15000, 15000, 15000]
        );
        for i in 0..8u32 {
            let base = backoff_base_ms(i);
            for j in [0.0, 0.25, 0.5, 0.75, 0.999] {
                let d = backoff_delay_ms(i, j);
                assert!(d >= base * 9 / 10, "lower bound {d} vs {base}");
                assert!(d <= base * 11 / 10, "upper bound {d} vs {base}");
            }
        }
        let mut b = Backoff::new();
        let (attempt, delay) = b.on_failure(0.5);
        assert_eq!((attempt, delay), (1, 500));
        let (attempt, delay) = b.on_failure(0.5);
        assert_eq!((attempt, delay), (2, 1000));
        b.on_live_ended(4_999);
        assert_eq!(b.failures(), 2);
        let (attempt, _) = b.on_failure(0.5);
        assert_eq!(attempt, 3);
        b.on_live_ended(5_000);
        assert_eq!(b.failures(), 0);
        assert_eq!(b.on_failure(0.5), (1, 500));
    }
}
