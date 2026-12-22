use regex::Regex;

/// Mask secrets (API keys, tokens, passwords) in text using regex patterns.
pub fn redact_text(input: &str) -> String {
    let mut out = input.to_string();
    // Patterns: key=value, password, token, api_key, secret, bearer, sk-, ghp_, AKIA, JWT
    let patterns: &[(&str, &str)] = &[
        (r"(?i)(api[_-]?key|token|secret|password|passwd|pwd)\s*[:=]\s*\S+", "$1=[REDACTED]"),
        (r"Bearer\s+\S+", "Bearer [REDACTED]"),
        (r"sk-[A-Za-z0-9_-]+", "[REDACTED]"),
        (r"ghp_[A-Za-z0-9_]+", "[REDACTED]"),
        (r"AKIA[A-Z0-9]+", "[REDACTED]"),
        (r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", "[REDACTED]"),
    ];
    for (pat, repl) in patterns {
        let re = Regex::new(pat).unwrap();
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