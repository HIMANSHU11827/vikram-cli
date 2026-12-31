//! Human-friendly formatting for errors shown in the conversation area.
//!
//! Provider failures reach the TUI as long strings with nested wrapper prefixes and, often, a
//! raw JSON response body. Rendering that verbatim produces an unreadable red wall. This module
//! strips the noise, extracts the provider's actual message, and maps common failures to a short
//! title, a plain explanation, and one actionable hint.

/// A provider/tool error distilled for display in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FriendlyError {
    /// Short headline (for example `Endpoint or model not found (404)`).
    pub title: String,
    /// Plain explanation of what happened. May be empty for terse one-line errors.
    pub message: String,
    /// One actionable next step, when there is a useful one.
    pub hint: Option<String>,
    /// The provider's own message (never the raw JSON envelope), shown in muted text.
    pub detail: Option<String>,
}

const MAX_TITLE_CHARS: usize = 80;
const MAX_BODY_CHARS: usize = 600;
const MAX_DETAIL_CHARS: usize = 220;

/// Return a short one-line summary suitable for a toast.
pub fn compact_error_summary(raw: &str) -> String {
    let err = format_error(raw);
    let mut out = err.title;
    let tail = if !err.message.is_empty() {
        Some(err.message.as_str())
    } else {
        err.hint.as_deref()
    };
    if let Some(tail) = tail
        && !tail.is_empty()
    {
        if !out.is_empty() {
            out.push_str(" — ");
        }
        out.push_str(tail);
    }
    truncate_chars(&out, 140)
}

/// Parse a raw error string into a readable [`FriendlyError`].
pub fn format_error(raw: &str) -> FriendlyError {
    let original = raw.trim();
    if original.is_empty() {
        return FriendlyError {
            title: "Something went wrong".to_owned(),
            message: "The operation failed without an error message.".to_owned(),
            hint: None,
            detail: None,
        };
    }

    let (stripped, wrapper) = strip_wrappers(original);
    let (head, provider_said) = split_provider_said(stripped);
    let (head_without_json, inline_json) = split_inline_json(head);
    let mut main = clean_text(&head_without_json);

    let parsed = provider_said.and_then(parse_provider_body).or(inline_json);

    let mut detail = None;
    if main.is_empty() {
        if let Some(message) = parsed.as_ref().and_then(ParsedBody::display_detail) {
            main = clean_text(&message);
        }
    } else if let Some(message) = parsed.as_ref().and_then(ParsedBody::display_detail) {
        detail = Some(message);
    }

    let (reopen_main, main_without_reopen) = extract_reopen_hint(&main);
    main = main_without_reopen;
    let (reopen_detail, detail_without_reopen) = match detail.as_deref() {
        Some(detail) => {
            let (reopen, cleaned) = extract_reopen_hint(detail);
            (reopen, Some(cleaned))
        }
        None => (None, None),
    };
    if reopen_detail.is_some() {
        detail = detail_without_reopen.filter(|detail| !detail.is_empty());
    }
    let reopen = reopen_main.or(reopen_detail);

    let lower_main = main.to_lowercase();
    let lower_detail = detail.as_deref().map(str::to_lowercase).unwrap_or_default();
    let all = if lower_detail.is_empty() {
        lower_main.clone()
    } else {
        format!("{lower_main} {lower_detail}")
    };
    let status = detect_status(&main).or_else(|| detect_status(&lower_detail));
    let endpoint = extract_endpoint(&main);

    // Context window overflow (check before generic 400/413 handling).
    if all.contains("context overflow")
        || all.contains("prompt is too long")
        || all.contains("maximum context length")
        || all.contains("context length exceeded")
        || all.contains("too many tokens")
        || all.contains("token limit")
        || all.contains("request too large")
        || all.contains("payload too large")
        || status == Some(413)
    {
        return assemble(
            "Message too large for this model",
            "This request is larger than the model's context window.",
            Some("Run /compact or shorten the message, then try again.".to_owned()),
            detail,
        );
    }

    // No credit / quota exhausted (some providers spell this as 402, OpenAI as 429).
    if all.contains("no credit left")
        || all.contains("insufficient_quota")
        || all.contains("insufficient quota")
        || all.contains("credit balance")
        || all.contains("out of credit")
        || all.contains("payment required")
        || status == Some(402)
    {
        let mut message = match &endpoint {
            Some(ep) => format!("The provider account has no credit for {ep}."),
            None => "The provider account has no credit for this request.".to_owned(),
        };
        if let Some(reopen) = reopen {
            message.push(' ');
            message.push_str(&reopen);
        }
        return assemble(
            title_with_code(
                "No credit left",
                status.filter(|code| *code == 402 || *code == 429),
            ),
            message,
            Some(
                "Top up your account, or switch model with `vikram config set model <name>`."
                    .to_owned(),
            ),
            detail,
        );
    }

    // Credentials refused.
    if all.contains("credentials refused")
        || all.contains("invalid api key")
        || all.contains("invalid_api_key")
        || all.contains("unauthorized")
        || all.contains("authentication")
        || matches!(status, Some(401 | 403))
    {
        let message = match &endpoint {
            Some(ep) => format!("The provider rejected the API key for {ep}."),
            None => "The provider rejected the API key.".to_owned(),
        };
        return assemble(
            title_with_code(
                "Credentials refused",
                status.filter(|code| *code == 401 || *code == 403),
            ),
            message,
            Some("Check the key named by `api_key_env` in `vikram config show`.".to_owned()),
            detail,
        );
    }

    // Endpoint or model not found.
    if all.contains("no endpoint or model")
        || all.contains("model_not_found")
        || status == Some(404)
        || (all.contains("does not exist")
            && (all.contains("model") || all.contains("endpoint") || all.contains("function")))
        || (all.contains("not found")
            && (all.contains("model") || all.contains("endpoint") || all.contains("function")))
    {
        let message = match &endpoint {
            Some(ep) => format!("Nothing answered at {ep}."),
            None => "The provider could not find that endpoint or model.".to_owned(),
        };
        return assemble(
            title_with_code(
                "Endpoint or model not found",
                status.filter(|code| *code == 404),
            ),
            message,
            Some("Check `model` and `base_url` with `vikram config show`.".to_owned()),
            detail,
        );
    }

    // Rate limited.
    if all.contains("rate limited")
        || all.contains("rate limit")
        || all.contains("too many requests")
        || status == Some(429)
    {
        let mut message = match &endpoint {
            Some(ep) => format!("The provider rate-limited requests to {ep}."),
            None => "The provider rate-limited this request.".to_owned(),
        };
        if let Some(reopen) = reopen {
            message.push(' ');
            message.push_str(&reopen);
        }
        return assemble(
            title_with_code("Rate limited", Some(429)),
            message,
            Some(
                "Wait for the limit to reset, or switch model with `vikram config set model <name>`."
                    .to_owned(),
            ),
            detail,
        );
    }

    // Provider unavailable / server errors.
    if matches!(status, Some(500..=599))
        || all.contains("provider unavailable")
        || all.contains("transiently unavailable")
        || all.contains("service unavailable")
        || all.contains("overloaded")
        || all.contains("bad gateway")
        || all.contains("upstream busy")
    {
        let message = match &endpoint {
            Some(ep) => format!("The provider had a problem at {ep} after retrying."),
            None => "The provider is temporarily unavailable after retrying.".to_owned(),
        };
        return assemble(
            title_with_code("Provider unavailable", status.filter(|code| *code >= 500)),
            message,
            Some("This is usually on the provider's side — retry in a moment.".to_owned()),
            detail,
        );
    }

    // Other 4xx request rejections.
    if let Some(code) = status.filter(|code| (400..500).contains(code)) {
        let (title, hint) = match code {
            400 => (
                "The provider rejected the request",
                "Check the model name and settings with `vikram config show`.",
            ),
            408 => ("Request timed out", "Retry in a moment."),
            409 => (
                "Request conflicted with an earlier one",
                "Retry the request.",
            ),
            422 => (
                "The provider could not process the request",
                "Try again; if it repeats, check the model and request fields.",
            ),
            451 => (
                "Request refused for policy reasons",
                "Try a different model or provider.",
            ),
            _ => (
                "Request rejected",
                "Check the model and settings with `vikram config show`.",
            ),
        };
        let message = match &endpoint {
            Some(ep) => format!("The request to {ep} was rejected."),
            None => format!("The provider rejected the request ({code})."),
        };
        return assemble(
            format!("{title} ({code})"),
            message,
            Some(hint.to_owned()),
            detail,
        );
    }

    // Network and transport failures.
    let timeout = all.contains("timed out")
        || all.contains("timeout")
        || all.contains("did not answer before");
    let network = all.contains("no internet access")
        || all.contains("cannot resolve the host")
        || all.contains("cannot reach")
        || all.contains("connection failed")
        || all.contains("could not connect")
        || all.contains("connection timed out")
        || all.contains("error sending request")
        || all.contains("network is unreachable")
        || all.contains("stream interrupted")
        || (all.contains("failed after") && all.contains("attempts"))
        || all.contains("dns");
    if network || timeout {
        let title = if all.contains("cannot resolve") || all.contains("dns") {
            "Cannot resolve the provider host"
        } else if timeout && !all.contains("cannot reach") && !all.contains("connection failed") {
            "Connection timed out"
        } else {
            "Cannot reach the provider"
        };
        let message = if main.is_empty() {
            match &endpoint {
                Some(ep) => format!("Could not reach {ep}."),
                None => "Could not reach the provider.".to_owned(),
            }
        } else {
            capitalize_first(&main)
        };
        return assemble(
            title,
            message,
            Some("Check your internet connection and try again.".to_owned()),
            detail,
        );
    }

    // Stream closed before completion or unreadable response.
    if all.contains("stream ended without events")
        || all.contains("stream ended before")
        || all.contains("stream closed")
        || all.contains("ended before it was complete")
    {
        let message = if main.is_empty() {
            "The response ended before any data arrived.".to_owned()
        } else {
            capitalize_first(&main)
        };
        return assemble(
            "The provider closed the stream early",
            message,
            Some("Try again; if it keeps happening, switch model.".to_owned()),
            detail,
        );
    }
    if all.contains("malformed") && (all.contains("json") || all.contains("sse")) {
        return assemble(
            "Unreadable response from the provider",
            capitalize_first(&main),
            Some("Try again, or switch model.".to_owned()),
            detail,
        );
    }

    // Stream silence watchdog.
    if all.contains("the model sent nothing for") || all.contains("stream_silence_secs") {
        return assemble(
            "Provider stopped responding",
            capitalize_first(&main),
            None,
            detail,
        );
    }

    // Policy / plugin / budget / cancel / unconfigured model.
    if all.contains("a plugin refused") {
        return assemble(
            "Request refused by a plugin",
            capitalize_first(&main),
            None,
            detail,
        );
    }
    if all.contains("permission denied by policy")
        || all.contains("refused by policy")
        || all.contains("blocked by policy")
    {
        if main.eq_ignore_ascii_case("turn refused by policy") {
            return assemble("Turn refused by policy", "", None, detail);
        }
        return assemble("Blocked by policy", capitalize_first(&main), None, detail);
    }
    if all.contains("budget exhausted")
        || all.contains("step budget exhausted")
        || wrapper == Some("Turn budget exhausted")
    {
        let message = if main.is_empty() {
            "The turn reached its configured limit.".to_owned()
        } else {
            capitalize_first(&main)
        };
        return assemble(
            "Turn budget exhausted",
            message,
            Some("Start a new turn or raise the limit in config.".to_owned()),
            detail,
        );
    }
    if all.contains("no model configured") {
        let message = if main.is_empty() {
            "No model is configured.".to_owned()
        } else {
            capitalize_first(&main)
        };
        return assemble("No model configured", message, None, detail);
    }
    if all.contains("cancelled") || all.contains("canceled") {
        return assemble(
            "Request cancelled",
            if main.is_empty() {
                String::new()
            } else {
                capitalize_first(&main)
            },
            None,
            detail,
        );
    }

    // Fallback: keep short errors as-is; split long ones into a headline and body.
    if main.is_empty() {
        return assemble(
            wrapper.unwrap_or("Something went wrong"),
            "The operation failed without a message.",
            None,
            detail,
        );
    }
    if main.chars().count() <= 96 {
        return assemble(capitalize_first(&main), "", None, detail);
    }
    let first_sentence = split_first_sentence(&main, MAX_TITLE_CHARS);
    let message = main
        .strip_prefix(&first_sentence)
        .map(|rest| {
            rest.trim_start_matches(|c: char| {
                c == '.' || c == ':' || c == ' ' || c == '—' || c == '-'
            })
            .to_owned()
        })
        .filter(|rest| !rest.is_empty())
        .unwrap_or_else(|| main.clone());
    let title = if first_sentence.is_empty() {
        wrapper.unwrap_or("Something went wrong").to_owned()
    } else {
        capitalize_first(&first_sentence)
    };
    assemble(title, message, None, detail)
}

#[derive(Debug, Clone, Default)]
struct ParsedBody {
    message: Option<String>,
    code: Option<String>,
}

impl ParsedBody {
    fn display_detail(&self) -> Option<String> {
        if let Some(message) = self
            .message
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            return Some(message.to_owned());
        }
        self.code
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
    }
}

fn strip_wrappers(mut text: &str) -> (&str, Option<&'static str>) {
    let mut wrapper: Option<&'static str> = None;
    loop {
        let trimmed = text.trim();
        let mut matched = false;
        for (prefix, label) in [
            ("Turn failed: ", "Turn failed"),
            ("Budget exhausted: ", "Turn budget exhausted"),
            ("provider rejected the request: ", "Request rejected"),
            (
                "provider is transiently unavailable: ",
                "Provider unavailable",
            ),
            ("provider stream error: ", "Provider stream error"),
            ("provider refused request: ", "Request refused"),
            ("provider error: ", "Provider error"),
            ("context overflow: ", "Context overflow"),
            ("no internet access: ", "No internet connection"),
            ("error: ", "Error"),
        ] {
            if starts_with_ignore_ascii_case(trimmed, prefix) {
                if wrapper.is_none() || (wrapper == Some("Error") && label != "Error") {
                    wrapper = Some(label);
                }
                text = &trimmed[prefix.len()..];
                matched = true;
                break;
            }
        }
        if !matched {
            break;
        }
    }
    (text.trim(), wrapper)
}

fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len()
        && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn split_provider_said(text: &str) -> (&str, Option<&str>) {
    let lower = text.to_ascii_lowercase();
    if let Some(idx) = lower.find("provider said:") {
        let (head, rest) = text.split_at(idx);
        let body = rest["provider said:".len()..].trim();
        (head.trim(), Some(body))
    } else {
        (text, None)
    }
}

fn split_inline_json(text: &str) -> (String, Option<ParsedBody>) {
    if let Some(pos) = text.find('{') {
        if let Some(parsed) = parse_json_body(&text[pos..]) {
            let head = text[..pos]
                .trim_end_matches(|c: char| matches!(c, ':' | '-' | ' ' | '\t' | '\n'))
                .trim();
            return (head.to_owned(), Some(parsed));
        }
        // JSON cut off by an upstream headline cap: drop the fragment instead of showing it.
        let tail = &text[pos..];
        if tail.contains('"') && tail.contains(':') {
            let head = text[..pos]
                .trim_end_matches(|c: char| matches!(c, ':' | '-' | ' ' | '\t' | '\n'))
                .trim();
            if !head.is_empty() {
                return (head.to_owned(), None);
            }
        }
    }
    (text.to_owned(), None)
}

fn parse_provider_body(body: &str) -> Option<ParsedBody> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(parsed) = parse_json_body(trimmed) {
        return Some(parsed);
    }
    // A cut-off JSON body is not a useful provider message; leave it out.
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return None;
    }
    Some(ParsedBody {
        message: Some(trimmed.to_owned()),
        code: None,
    })
}

fn parse_json_body(raw: &str) -> Option<ParsedBody> {
    let trimmed = raw.trim();
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end < start {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&trimmed[start..=end]).ok()?;
    let object = value.as_object()?;

    let mut message = None;
    let mut code = None;

    if let Some(error) = object.get("error") {
        if let Some(error_object) = error.as_object() {
            message = string_field(
                error_object,
                &["message", "msg", "detail", "reason", "error"],
            );
            code = string_field(error_object, &["code", "type", "status"]);
        } else if let Some(text) = error.as_str() {
            message = Some(text.to_owned());
        }
    }
    if message.is_none() {
        message = string_field(
            object,
            &[
                "message",
                "msg",
                "detail",
                "error_message",
                "reason",
                "title",
            ],
        );
    }
    if code.is_none() {
        code = string_field(object, &["code", "type"]);
    }
    if code.is_none()
        && let Some(status) = object.get("status")
    {
        code = match status {
            serde_json::Value::Number(number) => number.as_u64().map(|n| n.to_string()),
            serde_json::Value::String(text) => Some(text.clone()),
            _ => None,
        };
    }
    if message.is_none() && code.is_none() {
        return None;
    }
    Some(ParsedBody {
        message: message.map(|text| clean_text(&text)),
        code,
    })
}

fn string_field(
    object: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<String> {
    for key in keys {
        if let Some(text) = object.get(*key).and_then(|value| value.as_str()) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_endpoint(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let Some(idx) = token.find("http://").or_else(|| token.find("https://")) else {
            continue;
        };
        let endpoint = token[idx..].trim_end_matches(|c: char| {
            matches!(c, '.' | ',' | ';' | ')' | ']' | '"' | '\'' | '`')
        });
        if endpoint.len() > 8 {
            return Some(endpoint.to_owned());
        }
    }
    None
}

fn detect_status(text: &str) -> Option<u16> {
    let lower = text.to_ascii_lowercase();
    for code in [
        400u16, 401, 402, 403, 404, 408, 409, 413, 422, 425, 429, 451, 500, 502, 503, 504, 529,
    ] {
        let c = code.to_string();
        let patterns = [
            format!("({c})"),
            format!("http {c}"),
            format!("http/{c}"),
            format!("status {c}"),
            format!("{c} from "),
            format!("{c} not found"),
            format!("{c} too many"),
            format!("{c} bad"),
            format!("{c} unauthorized"),
            format!("{c} forbidden"),
            format!("{c} internal"),
            format!("{c} service"),
            format!("{c} gateway"),
            format!("{c} payload"),
            format!("{c} unprocessable"),
            format!("{c} rate"),
        ];
        if patterns.iter().any(|pattern| lower.contains(pattern)) {
            return Some(code);
        }
    }
    None
}

fn extract_reopen_hint(text: &str) -> (Option<String>, String) {
    let Some(idx) = text.find("The window reopens in ") else {
        return (None, text.to_owned());
    };
    let rest = &text[idx..];
    let end = rest.find('.').map(|i| i + 1).unwrap_or(rest.len());
    let sentence = rest[..end].trim();
    let remain = format!("{} {}", text[..idx].trim_end(), rest[end..].trim_start());
    (
        (!sentence.is_empty()).then(|| sentence.to_owned()),
        clean_text(&remain),
    )
}

fn clean_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_detail(raw: &str) -> Option<String> {
    let mut detail = clean_text(raw);
    if detail.is_empty() {
        return None;
    }
    let lower = detail.to_lowercase();
    if lower.starts_with("<!doctype html") || lower.starts_with("<html") {
        detail = "The provider returned an HTML page instead of an error message.".to_owned();
    }
    if (detail.starts_with('"') && detail.ends_with('"'))
        || (detail.starts_with('\'') && detail.ends_with('\''))
    {
        if detail.len() >= 2 {
            detail = detail[1..detail.len() - 1].to_owned();
        }
    }
    if detail.is_empty() {
        None
    } else {
        Some(truncate_chars(&detail, MAX_DETAIL_CHARS))
    }
}

fn is_redundant_detail(detail: &str, title: &str, message: &str, hint: Option<&str>) -> bool {
    let needle = detail.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    if matches!(
        needle.as_str(),
        "error"
            | "unknown error"
            | "unknown stream error"
            | "empty error response"
            | "(the provider sent no body)"
            | "provider error"
    ) {
        return true;
    }
    let haystack = format!(
        "{} {} {}",
        title.to_lowercase(),
        message.to_lowercase(),
        hint.unwrap_or("").to_lowercase()
    );
    haystack.contains(&needle)
}

fn assemble(
    title: impl Into<String>,
    message: impl Into<String>,
    hint: Option<String>,
    detail: Option<String>,
) -> FriendlyError {
    let title = truncate_chars(&clean_text(&title.into()), MAX_TITLE_CHARS);
    let message = truncate_chars(&clean_text(&message.into()), MAX_BODY_CHARS);
    let hint = hint
        .map(|hint| truncate_chars(&clean_text(&hint), MAX_BODY_CHARS))
        .filter(|hint| !hint.is_empty());
    let detail = detail
        .and_then(|detail| clean_detail(&detail))
        .filter(|detail| !is_redundant_detail(detail, &title, &message, hint.as_deref()));
    FriendlyError {
        title,
        message,
        hint,
        detail,
    }
}

fn title_with_code(base: &str, code: Option<u16>) -> String {
    match code {
        Some(code) => format!("{base} ({code})"),
        None => base.to_owned(),
    }
}

fn capitalize_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn split_first_sentence(text: &str, max_chars: usize) -> String {
    let mut end = text.len();
    for (idx, ch) in text.char_indices() {
        if matches!(ch, '.' | '!' | '?') {
            let after = text[idx + ch.len_utf8()..].chars().next();
            if after.is_none() || after == Some(' ') {
                end = idx;
                break;
            }
        }
    }
    let first = &text[..end];
    truncate_chars(first.trim(), max_chars)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_provider_404_with_raw_json_is_cleaned_into_readable_parts() {
        let raw = r#"Turn failed: provider error: provider stream error: HTTP 404 Not Found: {"type":"error","error":{"type":"not_found_error","message":"Function 'chat' not found for account 'acct-123'"}}"#;
        let err = format_error(raw);
        assert_eq!(err.title, "Endpoint or model not found (404)");
        assert!(
            err.message.contains("could not find"),
            "unexpected message: {}",
            err.message
        );
        assert!(
            err.hint
                .as_deref()
                .is_some_and(|h| h.contains("model") && h.contains("base_url")),
            "unexpected hint: {:?}",
            err.hint
        );
        assert_eq!(
            err.detail.as_deref(),
            Some("Function 'chat' not found for account 'acct-123'")
        );
        assert!(!err.detail.as_deref().unwrap().contains("{"));
        assert!(!err.title.contains("{"));
        assert!(!err.message.contains("{"));
    }

    #[test]
    fn rejection_with_provider_said_json_keeps_only_the_message() {
        let raw = r#"Turn failed: provider rejected the request: no endpoint or model at (404) https://api.example/v1/chat/completions. Check `model` and `base_url`. Provider said: {"error":{"message":"model `gpt-nope` does not exist","type":"invalid_request_error"}}"#;
        let err = format_error(raw);
        assert_eq!(err.title, "Endpoint or model not found (404)");
        assert!(
            err.message
                .contains("https://api.example/v1/chat/completions"),
            "{}",
            err.message
        );
        assert_eq!(
            err.detail.as_deref(),
            Some("model `gpt-nope` does not exist")
        );
    }

    #[test]
    fn common_failures_get_actionable_titles_and_hints() {
        let auth = format_error(
            "provider rejected the request: credentials refused (401) by https://api.example/v1. \
             Check the key named by `api_key_env` in `vikram config show`. Provider said: \
             {\"error\":{\"message\":\"invalid api key\"}}",
        );
        assert_eq!(auth.title, "Credentials refused (401)");
        assert!(auth.hint.as_deref().unwrap().contains("api_key_env"));

        let credit = format_error(
            "the account has no credit left for https://api.example/v1 (402). Top up. \
             Provider said: {\"error\":{\"type\":\"insufficient_quota\"}}",
        );
        assert_eq!(credit.title, "No credit left (402)");
        assert!(credit.hint.as_deref().unwrap().contains("config set model"));

        let limited = format_error(
            "provider error: rate limited (429) by https://api.example/v1 after retries. \
             Provider said: slow down. The window reopens in 42s.",
        );
        assert_eq!(limited.title, "Rate limited (429)");
        assert!(
            limited.message.contains("reopens in 42s"),
            "{}",
            limited.message
        );

        let gone =
            format_error("provider error: provider unavailable (503) at https://api.example/v1");
        assert_eq!(gone.title, "Provider unavailable (503)");
        assert!(gone.hint.as_deref().unwrap().contains("provider's side"));
    }

    #[test]
    fn context_overflow_and_network_errors_are_classified() {
        let overflow = format_error("provider error: context overflow: prompt is too long");
        assert_eq!(overflow.title, "Message too large for this model");
        assert!(overflow.hint.as_deref().unwrap().contains("/compact"));

        let offline =
            format_error("provider error: no internet access: cannot reach https://api.example/v1");
        assert!(
            offline.title.contains("Cannot reach") || offline.title.contains("resolve"),
            "{}",
            offline.title
        );
        assert!(offline.hint.as_deref().unwrap().contains("internet"));

        let silent = format_error(
            "the model sent nothing for 60s, so the stream was abandoned. Send again, or switch \
             model with `vikram config set model <name>`. Raise the wait with `vikram config set \
             stream_silence_secs <n>` if this model is genuinely that slow.",
        );
        assert_eq!(silent.title, "Provider stopped responding");
        assert!(silent.message.contains("60s"));
    }

    #[test]
    fn short_plain_errors_are_left_alone() {
        let err = format_error("Bot `x` not found.");
        assert_eq!(err.title, "Bot `x` not found.");
        assert!(err.message.is_empty());
        assert!(err.hint.is_none());
        assert!(err.detail.is_none());

        let budget = format_error("Budget exhausted: max_steps reached");
        assert_eq!(budget.title, "Turn budget exhausted");
        assert_eq!(budget.message, "Max_steps reached");
    }

    #[test]
    fn raw_json_only_errors_extract_their_message() {
        let err =
            format_error(r#"{"error":{"type":"invalid_request_error","message":"bad field"}}"#);
        assert_eq!(err.title, "Bad field");
        assert!(err.detail.is_none());
    }

    #[test]
    fn truncated_json_fragments_never_reach_the_rendered_error() {
        let raw = r#"Turn failed: provider error: provider stream error: HTTP 404 Not Found: {"type":"error","error":{"type":"not_found_error","message":"Function 'chat' not found for account 'acct-123'"#;
        let err = format_error(raw);
        assert_eq!(err.title, "Endpoint or model not found (404)");
        assert!(!err.message.contains('{'), "{}", err.message);
        assert!(!err.title.contains('{'), "{}", err.title);
        assert!(
            err.detail.as_deref().is_none_or(|d| !d.contains('{')),
            "detail leaked JSON: {:?}",
            err.detail
        );

        let refused = format_error("Turn refused by policy");
        assert_eq!(refused.title, "Turn refused by policy");
        assert!(refused.message.is_empty());
    }

    #[test]
    fn compact_summary_stays_short_and_free_of_json() {
        let raw = format!(
            "Turn failed: provider error: provider stream error: HTTP 404 Not Found: {{\"error\":{{\"message\":\"nope\"}}}} {}",
            "x".repeat(400)
        );
        let summary = compact_error_summary(&raw);
        assert!(summary.contains("Endpoint or model not found"), "{summary}");
        assert!(!summary.contains('{'), "{summary}");
        assert!(summary.chars().count() <= 140);
    }
}
