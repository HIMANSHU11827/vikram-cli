//! Pure byte/char secret redaction for kernel events, effects, transcripts, and artifacts.
//!
//! Zero regex or global state (`OnceLock`): all scanning is bounded, single-pass UTF-8 safe
//! token scanning. Errs toward redacting credentials before anything hits SQLite or the event bus.

use crate::protocol::{EventMsg, TurnOutcome};

const REDACTED: &str = "[REDACTED]";
const MAX_PEM_BODY_BYTES: usize = 16 * 1024;
const MAX_PEM_UNTERMINATED_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy)]
enum TokenCharset {
    Alnum,
    AlnumUnderscoreDash,
}

const TOKEN_PREFIXES: &[(&str, usize, TokenCharset)] = &[
    ("github_pat_", 4, TokenCharset::AlnumUnderscoreDash),
    ("sk-ant-", 4, TokenCharset::AlnumUnderscoreDash),
    ("sk_live_", 4, TokenCharset::AlnumUnderscoreDash),
    ("sk_test_", 4, TokenCharset::AlnumUnderscoreDash),
    ("dop_v1_", 4, TokenCharset::AlnumUnderscoreDash),
    ("glpat-", 4, TokenCharset::AlnumUnderscoreDash),
    ("xoxb-", 4, TokenCharset::AlnumUnderscoreDash),
    ("xoxa-", 4, TokenCharset::AlnumUnderscoreDash),
    ("xoxp-", 4, TokenCharset::AlnumUnderscoreDash),
    ("xoxr-", 4, TokenCharset::AlnumUnderscoreDash),
    ("xoxs-", 4, TokenCharset::AlnumUnderscoreDash),
    ("pypi-", 5, TokenCharset::AlnumUnderscoreDash),
    ("ghp_", 4, TokenCharset::AlnumUnderscoreDash),
    ("gho_", 4, TokenCharset::AlnumUnderscoreDash),
    ("ghs_", 4, TokenCharset::AlnumUnderscoreDash),
    ("ghu_", 4, TokenCharset::AlnumUnderscoreDash),
    ("ghr_", 4, TokenCharset::AlnumUnderscoreDash),
    ("AKIA", 5, TokenCharset::Alnum),
    ("AIza", 5, TokenCharset::AlnumUnderscoreDash),
    ("npm_", 5, TokenCharset::AlnumUnderscoreDash),
    ("sk-", 5, TokenCharset::AlnumUnderscoreDash),
];

const EXACT_SENSITIVE_NAMES: &[&str] = &[
    "api_key",
    "apikey",
    "api_secret",
    "access_key",
    "secret_key",
    "private_key",
    "signing_key",
    "encryption_key",
    "token",
    "access_token",
    "refresh_token",
    "auth_token",
    "id_token",
    "session_token",
    "bearer_token",
    "csrf_token",
    "oauth_token",
    "secret",
    "client_secret",
    "password",
    "passwd",
    "pwd",
    "authorization",
    "credential",
    "credentials",
    "bearer",
];

const SENSITIVE_SUFFIXES: &[&str] = &[
    "_api_key",
    "_apikey",
    "_access_key",
    "_secret_key",
    "_private_key",
    "_token",
    "_secret",
    "_password",
    "_passwd",
    "_credential",
];

/// Scrub secrets from free text using pure byte/char scanning.
pub fn redact_secrets(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }

    let pem_scrubbed = redact_pem_blocks(input);
    redact_inline_tokens(&pem_scrubbed)
}

/// Recursively scrub secrets from a `serde_json::Value` in-place.
pub fn redact_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            let redacted = redact_secrets(s);
            if redacted != *s {
                *s = redacted;
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if name_is_sensitive(key) {
                    if !item.is_null() {
                        *item = serde_json::Value::String(REDACTED.to_owned());
                    }
                } else {
                    redact_json_value(item);
                }
            }
        }
        _ => {}
    }
}

/// Scrub secrets from JSON text if parseable (preserving formatting when nothing changes),
/// otherwise fall back to free-text `redact_secrets`.
pub(crate) fn redact_json_or_text(input: &str) -> String {
    if let Ok(orig) = serde_json::from_str::<serde_json::Value>(input) {
        let mut scrubbed = orig.clone();
        redact_json_value(&mut scrubbed);
        if scrubbed == orig {
            return input.to_owned();
        }
        if let Ok(serialized) = serde_json::to_string(&scrubbed) {
            return serialized;
        }
    }
    redact_secrets(input)
}

/// Scrub secrets inside `EventMsg` variants before journaling or broadcasting.
pub(crate) fn redact_event_msg(msg: &mut EventMsg) {
    match msg {
        EventMsg::UserPrompt { text }
        | EventMsg::TextDelta { text }
        | EventMsg::ThinkingDelta { text } => {
            *text = redact_secrets(text);
        }
        EventMsg::ToolCallAborted { reason, .. } => {
            *reason = redact_secrets(reason);
        }
        EventMsg::ApprovalRequested { preview, .. } => {
            *preview = redact_secrets(preview);
        }
        EventMsg::AskUserRequested {
            question, choices, ..
        } => {
            *question = redact_secrets(question);
            for choice in choices.iter_mut() {
                *choice = redact_secrets(choice);
            }
        }
        EventMsg::AwakeableSuspended { label, .. } => {
            *label = redact_secrets(label);
        }
        EventMsg::AmbientSignalPromoted { summary, .. } => {
            *summary = redact_secrets(summary);
        }
        EventMsg::TaskUpdated { title, error, .. } => {
            *title = redact_secrets(title);
            if let Some(err) = error {
                *err = redact_secrets(err);
            }
        }
        EventMsg::ReminderDue { text, .. } => {
            *text = redact_secrets(text);
        }
        EventMsg::StopVetoed { reason, .. } => {
            *reason = redact_secrets(reason);
        }
        EventMsg::TurnFinished { outcome, .. } => match outcome {
            TurnOutcome::BudgetExhausted { reason } => {
                *reason = redact_secrets(reason);
            }
            TurnOutcome::Failed { error } => {
                *error = redact_secrets(error);
            }
            TurnOutcome::Completed | TurnOutcome::Cancelled | TurnOutcome::Refused => {}
        },
        EventMsg::Error { message } => {
            *message = redact_secrets(message);
        }
        EventMsg::ToolCallStarted {
            summary,
            input_preview,
            ..
        } => {
            if let Some(text) = summary.as_mut() {
                *text = redact_secrets(text);
            }
            if let Some(text) = input_preview.as_mut() {
                *text = redact_secrets(text);
            }
        }
        EventMsg::ToolCallCompleted { output_preview, .. } => {
            if let Some(text) = output_preview.as_mut() {
                *text = redact_secrets(text);
            }
        }
        EventMsg::EntityActivity(ev) => {
            if let Some(task) = ev.task.as_mut() {
                *task = redact_secrets(task);
            }
        }
        EventMsg::LiveViewportUpdated { title, action, .. } => {
            *title = redact_secrets(title);
            *action = redact_secrets(action);
        }
        EventMsg::TurnStarted
        | EventMsg::StepStarted { .. }
        | EventMsg::AwakeableResolved { .. }
        | EventMsg::ContextCompacted { .. }
        | EventMsg::CacheBreakDetected { .. }
        | EventMsg::BeliefUpdated { .. }
        | EventMsg::RegistryChanged { .. }
        | EventMsg::LiveViewportClosed => {}
    }
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out: Option<String> = None;
    let mut i = 0;

    while i < input.len() {
        if let Some(end) = match_pem_block(&input[i..]) {
            let buf = out.get_or_insert_with(|| {
                let mut s = String::with_capacity(input.len());
                s.push_str(&input[..i]);
                s
            });
            buf.push_str(REDACTED);
            i += end;
        } else {
            let ch = input[i..].chars().next().expect("i < input.len()");
            if let Some(buf) = out.as_mut() {
                buf.push(ch);
            }
            i += ch.len_utf8();
        }
    }

    out.unwrap_or_else(|| input.to_owned())
}

fn match_pem_block(s: &str) -> Option<usize> {
    const BEGIN: &str = "-----BEGIN ";
    const PRIVATE_KEY_SUFFIX: &str = "PRIVATE KEY-----";
    const END: &str = "-----END ";

    if !s.starts_with(BEGIN) {
        return None;
    }
    let after_begin = &s[BEGIN.len()..];
    let header_window = &after_begin[..floor_char_boundary(after_begin, 64)];
    let pk_pos = header_window.find(PRIVATE_KEY_SUFFIX)?;
    let label = &header_window[..pk_pos];
    if !label
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ')
    {
        return None;
    }

    let body_start = BEGIN.len() + pk_pos + PRIVATE_KEY_SUFFIX.len();
    let rest = &s[body_start..];
    let search_window = &rest[..floor_char_boundary(rest, MAX_PEM_BODY_BYTES)];

    let mut offset = 0;
    while let Some(end_pos) = search_window[offset..].find(END) {
        let abs_end = offset + end_pos;
        let after_end = &search_window[abs_end + END.len()..];
        let end_window = &after_end[..floor_char_boundary(after_end, 64)];
        if let Some(end_pk) = end_window.find(PRIVATE_KEY_SUFFIX) {
            let end_label = &end_window[..end_pk];
            if end_label
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ')
            {
                return Some(body_start + abs_end + END.len() + end_pk + PRIVATE_KEY_SUFFIX.len());
            }
        }
        offset = abs_end + END.len();
    }

    let unterminated = ceil_char_boundary(rest, MAX_PEM_UNTERMINATED_BYTES);
    Some(body_start + unterminated)
}

fn redact_inline_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let at_boundary = i == 0 || !is_word_byte(bytes[i - 1]);
        if at_boundary {
            let rest = &input[i..];

            if let Some((consumed, replacement)) = match_bearer(rest) {
                out.push_str(&replacement);
                i += consumed;
                continue;
            }

            if let Some(consumed) = match_jwt(rest) {
                out.push_str(REDACTED);
                i += consumed;
                continue;
            }

            if let Some(consumed) = match_token_prefix(rest) {
                out.push_str(REDACTED);
                i += consumed;
                continue;
            }

            if let Some((consumed, replacement)) = match_named_secret(input, i) {
                out.push_str(&replacement);
                i += consumed;
                continue;
            }
        }

        let ch = input[i..].chars().next().expect("i < bytes.len()");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn match_bearer(s: &str) -> Option<(usize, String)> {
    let bytes = s.as_bytes();
    if bytes.len() < 7 || !s.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("bearer")) {
        return None;
    }
    if !matches!(bytes[6], b' ' | b'\t') {
        return None;
    }

    let mut ws_end = 6;
    while ws_end < bytes.len() && matches!(bytes[ws_end], b' ' | b'\t') {
        ws_end += 1;
    }
    if ws_end >= bytes.len() {
        return None;
    }

    let after_ws = &s[ws_end..];
    if after_ws.starts_with(REDACTED) {
        return Some((
            ws_end + REDACTED.len(),
            format!("{}{REDACTED}", &s[..ws_end]),
        ));
    }

    let val_len = scan_bearer_token_len(after_ws.as_bytes());
    if val_len == 0 {
        return None;
    }

    Some((ws_end + val_len, format!("{}{REDACTED}", &s[..ws_end])))
}

fn scan_bearer_token_len(bytes: &[u8]) -> usize {
    let mut end = 0;
    while end < bytes.len() && is_bearer_value_byte(bytes[end]) {
        end += 1;
    }
    while end > 0 && bytes[end - 1] == b'.' {
        end -= 1;
    }
    end
}

fn match_jwt(s: &str) -> Option<usize> {
    if !s.starts_with("eyJ") {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 3;
    while i < bytes.len() && is_base64url_byte(bytes[i]) {
        i += 1;
    }
    if i < 5 || i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    i += 1;

    let seg2_start = i;
    while i < bytes.len() && is_base64url_byte(bytes[i]) {
        i += 1;
    }
    if i - seg2_start < 2 || i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    i += 1;

    while i < bytes.len() && is_base64url_byte(bytes[i]) {
        i += 1;
    }
    if i < bytes.len() && is_word_byte(bytes[i]) {
        return None;
    }
    Some(i)
}

fn match_token_prefix(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    for &(prefix, min_tail, charset) in TOKEN_PREFIXES {
        if s.starts_with(prefix) {
            let mut end = prefix.len();
            while end < bytes.len() && charset.matches(bytes[end]) {
                end += 1;
            }
            if end - prefix.len() >= min_tail {
                if matches!(charset, TokenCharset::Alnum)
                    && end < bytes.len()
                    && is_word_byte(bytes[end])
                {
                    continue;
                }
                return Some(end);
            }
        }
    }
    None
}

fn match_named_secret(full: &str, start: usize) -> Option<(usize, String)> {
    let s = &full[start..];
    let bytes = s.as_bytes();
    let mut name_end = 0;
    while name_end < bytes.len() && is_name_byte(bytes[name_end]) {
        name_end += 1;
    }
    if name_end == 0 {
        return None;
    }
    let name = &s[..name_end];
    if !name_is_sensitive(name) {
        return None;
    }

    // JSON-style `"name": "value"` where opening `"` sits immediately before `start`.
    if start > 0 && full.as_bytes()[start - 1] == b'"' && bytes.get(name_end) == Some(&b'"') {
        let mut p = name_end + 1;
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        if bytes.get(p) == Some(&b':') {
            p += 1;
            while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if bytes.get(p) == Some(&b'"') {
                let val_start = p + 1;
                if let Some(close_rel) = find_closing_quote(&s[val_start..], b'"') {
                    let consumed = val_start + close_rel + 1;
                    return Some((consumed, format!("{}{REDACTED}\"", &s[..val_start])));
                }
            }
            return None;
        }
    }

    let sep = *bytes.get(name_end)?;
    if sep != b'=' && sep != b':' {
        return None;
    }

    let after_sep = name_end + 1;
    if after_sep >= bytes.len() {
        return None;
    }

    // `name="value"` / `name='value'`
    if matches!(bytes[after_sep], b'"' | b'\'') {
        let quote = bytes[after_sep];
        let val_start = after_sep + 1;
        if let Some(close_rel) = find_closing_quote(&s[val_start..], quote) {
            let consumed = val_start + close_rel + 1;
            let q = quote as char;
            return Some((consumed, format!("{}{REDACTED}{q}", &s[..val_start])));
        }
        return None;
    }

    // `name=value` (no leading space)
    if sep == b'=' && !bytes[after_sep].is_ascii_whitespace() {
        if s[after_sep..].starts_with(REDACTED) {
            return Some((
                after_sep + REDACTED.len(),
                format!("{}{REDACTED}", &s[..after_sep]),
            ));
        }
        let val_len = scan_unquoted_value_len(&bytes[after_sep..]);
        if val_len == 0 {
            return None;
        }
        return Some((
            after_sep + val_len,
            format!("{}{REDACTED}", &s[..after_sep]),
        ));
    }

    // `name: value` / `name= value` (horizontal whitespace between separator and value)
    if matches!(bytes[after_sep], b' ' | b'\t') {
        let mut val_start = after_sep;
        while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
            val_start += 1;
        }
        if val_start >= bytes.len() {
            return None;
        }

        // Preserve `Bearer` scheme after `Authorization:` and redact the token after it.
        if let Some((bearer_consumed, bearer_redacted)) = match_bearer(&s[val_start..]) {
            return Some((
                val_start + bearer_consumed,
                format!("{}{bearer_redacted}", &s[..val_start]),
            ));
        }

        if s[val_start..].starts_with(REDACTED) {
            return Some((
                val_start + REDACTED.len(),
                format!("{}{REDACTED}", &s[..val_start]),
            ));
        }

        if matches!(bytes[val_start], b'"' | b'\'') {
            let quote = bytes[val_start];
            let inner_start = val_start + 1;
            if let Some(close_rel) = find_closing_quote(&s[inner_start..], quote) {
                let consumed = inner_start + close_rel + 1;
                let q = quote as char;
                return Some((consumed, format!("{}{REDACTED}{q}", &s[..inner_start])));
            }
            return None;
        }

        let val_len = scan_unquoted_value_len(&bytes[val_start..]);
        if val_len == 0 {
            return None;
        }
        return Some((
            val_start + val_len,
            format!("{}{REDACTED}", &s[..val_start]),
        ));
    }

    None
}

fn find_closing_quote(s: &str, quote: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some(i);
        }
        if matches!(bytes[i], b'\n' | b'\r') {
            return None;
        }
        i += 1;
    }
    None
}

fn scan_unquoted_value_len(bytes: &[u8]) -> usize {
    let mut end = 0;
    while end < bytes.len() && is_unquoted_value_byte(bytes[end]) {
        end += 1;
    }
    while end > 0 && bytes[end - 1] == b'.' {
        end -= 1;
    }
    end
}

fn name_is_sensitive(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let normalized = lower.replace('-', "_");
    if EXACT_SENSITIVE_NAMES.contains(&normalized.as_str()) {
        return true;
    }
    if SENSITIVE_SUFFIXES
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
    {
        return true;
    }

    let segments = split_identifier_segments(name);
    if segments
        .iter()
        .any(|seg| matches!(seg.as_str(), "secret" | "password" | "passwd" | "apikey"))
    {
        return true;
    }
    if segments.iter().any(|seg| seg == "token")
        && !segments.iter().any(|seg| {
            matches!(
                seg.as_str(),
                "count" | "estimate" | "limit" | "budget" | "usage" | "max"
            )
        })
    {
        return true;
    }
    if normalized.contains("api_key") || normalized.contains("apikey") {
        return true;
    }
    segments.iter().any(|seg| seg == "auth")
}

fn split_identifier_segments(name: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut prev_lower_or_digit = false;

    for ch in name.chars() {
        if matches!(ch, '_' | '-' | '.') {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current).to_ascii_lowercase());
            }
            prev_lower_or_digit = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower_or_digit && !current.is_empty() {
            segments.push(std::mem::take(&mut current).to_ascii_lowercase());
        }
        prev_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        current.push(ch);
    }
    if !current.is_empty() {
        segments.push(current.to_ascii_lowercase());
    }
    segments
}

impl TokenCharset {
    fn matches(self, b: u8) -> bool {
        match self {
            Self::Alnum => b.is_ascii_alphanumeric(),
            Self::AlnumUnderscoreDash => b.is_ascii_alphanumeric() || b == b'_' || b == b'-',
        }
    }
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_base64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_bearer_value_byte(b: u8) -> bool {
    b.is_ascii_graphic()
        && !matches!(
            b,
            b'"' | b'\''
                | b'`'
                | b','
                | b';'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'<'
                | b'>'
        )
}

fn is_unquoted_value_byte(b: u8) -> bool {
    b.is_ascii_graphic()
        && !matches!(
            b,
            b'"' | b'\'' | b'`' | b',' | b';' | b')' | b']' | b'}' | b'<' | b'>'
        )
}

fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_bearer_tokens() {
        assert_eq!(
            redact_secrets("curl -H \"Authorization: Bearer abc123def456\" https://x"),
            "curl -H \"Authorization: Bearer [REDACTED]\" https://x"
        );
        assert_eq!(redact_secrets("Bearer tok_12345678"), "Bearer [REDACTED]");
    }

    #[test]
    fn redacts_jwts() {
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        assert_eq!(
            redact_secrets(&format!("auth was {jwt} yesterday")),
            "auth was [REDACTED] yesterday"
        );
        assert_eq!(
            redact_secrets(&format!("Bearer {jwt}")),
            "Bearer [REDACTED]"
        );
    }

    #[test]
    fn redacts_pem_private_keys() {
        let rsa = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA7AbCdEf123456\nsecondline\n-----END RSA PRIVATE KEY-----\nafter";
        assert_eq!(redact_secrets(rsa), "before\n[REDACTED]\nafter");

        let openssh = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----";
        assert_eq!(redact_secrets(openssh), "[REDACTED]");

        let pkcs8 = "key: -----BEGIN PRIVATE KEY-----\nabc123";
        assert_eq!(redact_secrets(pkcs8), "key: [REDACTED]");
    }

    #[test]
    fn redacts_provider_and_platform_tokens() {
        assert_eq!(
            redact_secrets("anthropic sk-ant-api03-abcdef1234567890 here"),
            "anthropic [REDACTED] here"
        );
        assert_eq!(
            redact_secrets("openai sk-proj-1234567890abcdef and sk-abcdef123456"),
            "openai [REDACTED] and [REDACTED]"
        );
        assert_eq!(
            redact_secrets(
                "github ghp_abcdefghijklmnop gho_1234567890 ghs_1234567890 github_pat_11ABCDEF12345"
            ),
            "github [REDACTED] [REDACTED] [REDACTED] [REDACTED]"
        );
        assert_eq!(redact_secrets("aws AKIAIOSFODNN7EXAMPLE"), "aws [REDACTED]");
        assert_eq!(
            redact_secrets(
                "slack xoxb-1234567890-abcdef xoxa-123456 xoxp-123456 xoxr-123456 xoxs-123456"
            ),
            "slack [REDACTED] [REDACTED] [REDACTED] [REDACTED] [REDACTED]"
        );
    }

    #[test]
    fn redacts_named_secrets_and_preserves_ordinary_prose() {
        assert_eq!(
            redact_secrets("api_key=sk-live-1234567890 password=hunter2secret"),
            "api_key=[REDACTED] password=[REDACTED]"
        );
        assert_eq!(redact_secrets("token: abcdef123456"), "token: [REDACTED]");
        assert_eq!(redact_secrets("author=alice"), "author=alice");
        assert_eq!(
            redact_secrets("read config.rs and fix the token bucket sizing"),
            "read config.rs and fix the token bucket sizing"
        );
        assert_eq!(redact_secrets("sk- is not a token"), "sk- is not a token");
    }

    #[test]
    fn redacts_json_values_and_sensitive_keys() {
        let mut v = serde_json::json!({
            "api_key": "hunter2",
            "apikey": "val2",
            "token": "val3",
            "access_token": "val4",
            "refresh_token": "val5",
            "secret": "val6",
            "password": "val7",
            "authorization": "Bearer xyz",
            "private_key": "pem-or-hex",
            "nested": {
                "command": "curl -H 'Authorization: Bearer secrettoken123' https://example.com",
                "note": "contains ghp_abcdefghijklmnop inside",
                "input_tokens": 120
            },
            "author": "alice",
            "nullable_secret": null
        });
        redact_json_value(&mut v);
        assert_eq!(v["api_key"], "[REDACTED]");
        assert_eq!(v["apikey"], "[REDACTED]");
        assert_eq!(v["token"], "[REDACTED]");
        assert_eq!(v["access_token"], "[REDACTED]");
        assert_eq!(v["refresh_token"], "[REDACTED]");
        assert_eq!(v["secret"], "[REDACTED]");
        assert_eq!(v["password"], "[REDACTED]");
        assert_eq!(v["authorization"], "[REDACTED]");
        assert_eq!(v["private_key"], "[REDACTED]");
        assert_eq!(
            v["nested"]["command"],
            "curl -H 'Authorization: Bearer [REDACTED]' https://example.com"
        );
        assert_eq!(v["nested"]["note"], "contains [REDACTED] inside");
        assert_eq!(v["nested"]["input_tokens"], 120);
        assert_eq!(v["author"], "alice");
        assert!(v["nullable_secret"].is_null());
    }

    #[test]
    fn redacts_secrets_in_tool_call_started_summary() {
        let mut msg = EventMsg::ToolCallStarted {
            call_id: "call-1".to_owned(),
            tool: "shell.run".to_owned(),
            effect_class: "process".to_owned(),
            summary: Some(
                "curl -H 'Authorization: Bearer supersecret999' https://api.example.com".to_owned(),
            ),
            input_preview: Some("$ curl -H 'Authorization: Bearer previewsecret123'".to_owned()),
        };
        redact_event_msg(&mut msg);
        match msg {
            EventMsg::ToolCallStarted {
                summary,
                input_preview,
                ..
            } => {
                let s = summary.expect("summary kept");
                assert!(!s.contains("supersecret999"));
                assert!(s.contains("[REDACTED]"));

                let p = input_preview.expect("input_preview kept");
                assert!(!p.contains("previewsecret123"));
                assert!(p.contains("[REDACTED]"));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn redacts_secrets_in_tool_call_completed_output_preview() {
        let mut msg = EventMsg::ToolCallCompleted {
            call_id: "call-1".to_owned(),
            tool: "fs.read".to_owned(),
            ok: true,
            duration_ms: 12,
            artifact_uri: None,
            output_preview: Some("OPENAI_API_KEY=sk-proj-secret1234567890abcdef".to_owned()),
        };
        redact_event_msg(&mut msg);
        match msg {
            EventMsg::ToolCallCompleted { output_preview, .. } => {
                let p = output_preview.expect("output_preview kept");
                assert!(!p.contains("secret1234567890abcdef"));
                assert!(p.contains("[REDACTED]"));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn redacts_secrets_and_roundtrips_entity_activity_and_registry_changed() {
        use crate::protocol::{ActivityState, EntityActivityEvent, EntityType, RegistryChangeKind};

        let mut msg = EventMsg::EntityActivity(EntityActivityEvent {
            entity_id: "coder".to_owned(),
            display_name: "coder".to_owned(),
            entity_type: EntityType::Bot,
            activity: ActivityState::Executing,
            task: Some(
                "curl -H 'Authorization: Bearer topsecret456' https://api.example.com".to_owned(),
            ),
            timestamp_ms: 1_700_000_000_000,
        });
        redact_event_msg(&mut msg);

        let serialized = serde_json::to_string(&msg).unwrap();
        let parsed: EventMsg = serde_json::from_str(&serialized).unwrap();
        assert_eq!(parsed, msg);

        match parsed {
            EventMsg::EntityActivity(ev) => {
                let task = ev.task.expect("task kept");
                assert!(!task.contains("topsecret456"));
                assert!(task.contains("[REDACTED]"));
            }
            _ => unreachable!(),
        }

        let mut reg = EventMsg::RegistryChanged {
            entity_type: EntityType::Bot,
            entity_id: "coder".to_owned(),
            name: "coder".to_owned(),
            change: RegistryChangeKind::Updated,
        };
        redact_event_msg(&mut reg);
        let reg_json = serde_json::to_string(&reg).unwrap();
        let reg_parsed: EventMsg = serde_json::from_str(&reg_json).unwrap();
        assert_eq!(reg_parsed, reg);
    }

    #[test]
    fn redacts_secrets_in_live_viewport_updated() {
        let mut msg = EventMsg::LiveViewportUpdated {
            kind: "browser".to_owned(),
            title: "Dashboard api_key=sk-proj-secret1234567890abcdef".to_owned(),
            action: "Navigate https://x.test?page=1".to_owned(),
            width: 1,
            height: 1,
            rgb: vec![10, 20, 30],
            image_path: None,
        };
        redact_event_msg(&mut msg);
        match msg {
            EventMsg::LiveViewportUpdated { title, action, .. } => {
                assert!(!title.contains("secret1234567890abcdef"));
                assert!(title.contains("[REDACTED]"));
                assert_eq!(action, "Navigate https://x.test?page=1");
            }
            _ => unreachable!(),
        }

        let mut bearer_action = EventMsg::LiveViewportUpdated {
            kind: "desktop".to_owned(),
            title: "Terminal".to_owned(),
            action: "curl -H 'Authorization: Bearer topsecret999' https://x.test".to_owned(),
            width: 1,
            height: 1,
            rgb: vec![0, 0, 0],
            image_path: None,
        };
        redact_event_msg(&mut bearer_action);
        match bearer_action {
            EventMsg::LiveViewportUpdated { action, .. } => {
                assert!(!action.contains("topsecret999"));
                assert!(action.contains("[REDACTED]"));
            }
            _ => unreachable!(),
        }

        let mut closed = EventMsg::LiveViewportClosed;
        redact_event_msg(&mut closed);
        assert_eq!(closed, EventMsg::LiveViewportClosed);
    }

    #[test]
    fn redacts_secrets_in_ask_user_requested() {
        let mut msg = EventMsg::AskUserRequested {
            request_id: "ask-1".to_owned(),
            question: "Use key sk-ant-api03-secretkey123?".to_owned(),
            choices: vec![
                "Keep".to_owned(),
                "Rotate token ghp_secretgithubtoken12345".to_owned(),
            ],
        };
        redact_event_msg(&mut msg);
        match msg {
            EventMsg::AskUserRequested {
                request_id,
                question,
                choices,
            } => {
                assert_eq!(request_id, "ask-1");
                assert!(!question.contains("sk-ant-api03-secretkey123"));
                assert!(question.contains("[REDACTED]"));
                assert_eq!(choices[0], "Keep");
                assert!(!choices[1].contains("ghp_secretgithubtoken12345"));
                assert!(choices[1].contains("[REDACTED]"));
            }
            _ => unreachable!(),
        }
    }
}
