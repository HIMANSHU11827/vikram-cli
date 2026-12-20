//! Two-step lookahead branch evaluation and Layer-4 output anomaly/secret-leak classification.

/// Planned or candidate tool step evaluated by the two-step lookahead scorer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookaheadStep {
    pub tool_name: String,
    pub is_mutating: bool,
    pub target_path: Option<String>,
    pub has_rollback_snapshot: bool,
}

/// Risk verdict produced by [`evaluate_two_step_branch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookaheadVerdict {
    Proceed,
    Warn(String),
    RequireVerification(String),
}

/// Evaluates the risk of a 1- or 2-step execution branch based on mutating blast radius,
/// missing rollback snapshots, and post-failure retry risk.
pub fn evaluate_two_step_branch(
    step1: &LookaheadStep,
    step2: Option<&LookaheadStep>,
    recent_failures: u32,
) -> LookaheadVerdict {
    let step2_mutating = step2.is_some_and(|s| s.is_mutating);
    if !step1.is_mutating && !step2_mutating {
        return LookaheadVerdict::Proceed;
    }

    let mut score: u32 = 0;
    let mut reasons: Vec<String> = Vec::new();

    if step1.is_mutating {
        score += 1;
        if !step1.has_rollback_snapshot {
            score += 2;
            reasons.push(format!(
                "step 1 (`{}`) is mutating without a rollback snapshot",
                step1.tool_name
            ));
        }
    }

    if let Some(s2) = step2
        && s2.is_mutating
    {
        score += 2;
        if !s2.has_rollback_snapshot {
            score += 2;
            reasons.push(format!(
                "step 2 (`{}`) is mutating without a rollback snapshot",
                s2.tool_name
            ));
        }
    }

    if let Some(s2) = step2
        && step1.is_mutating
        && s2.is_mutating
    {
        let distinct_or_unscoped = match (&step1.target_path, &s2.target_path) {
            (Some(p1), Some(p2)) => p1 != p2,
            _ => true,
        };
        if distinct_or_unscoped {
            score += 2;
            reasons
                .push("2-step mutating blast radius spans multiple or unscoped targets".to_owned());
        } else {
            reasons.push("chained 2-step mutation on the same target".to_owned());
        }
    } else if (step1.is_mutating && step1.target_path.is_none())
        || step2.is_some_and(|s2| s2.is_mutating && s2.target_path.is_none())
    {
        score += 1;
        reasons.push("mutating step has no scoped target path".to_owned());
    }

    if recent_failures >= 2 {
        score += 3;
        reasons.push(format!(
            "high post-failure retry risk ({recent_failures} recent failures)"
        ));
    } else if recent_failures == 1 {
        score += 1;
        reasons.push("post-failure retry risk (1 recent failure)".to_owned());
    }

    let summary = reasons.join("; ");
    if score >= 5 {
        LookaheadVerdict::RequireVerification(summary)
    } else if score >= 3 {
        LookaheadVerdict::Warn(summary)
    } else {
        LookaheadVerdict::Proceed
    }
}

/// High-confidence secret/anomaly categories detected in tool or model output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnomalyKind {
    SecretKey,
    GitHubToken,
    AwsAccessKey,
    PrivateKeyBlock,
}

/// A detected output anomaly or high-confidence secret leak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputAnomaly {
    pub kind: AnomalyKind,
    pub label: &'static str,
    pub line: usize,
    pub redacted_preview: String,
}

/// Layer-4 fast output anomaly and secret-leak classifier.
///
/// Scans `text` line-by-line without regex backtracking for high-confidence secret patterns
/// (`sk-...`, `ghp_...` / GitHub tokens, `AKIA...`, and `-----BEGIN ... PRIVATE KEY-----`).
pub fn classify_output_anomalies(text: &str) -> Vec<OutputAnomaly> {
    let mut anomalies = Vec::new();

    for (idx, line) in text.lines().enumerate() {
        let line_num = idx + 1;

        if let Some(preview) = detect_private_key_header(line) {
            anomalies.push(OutputAnomaly {
                kind: AnomalyKind::PrivateKeyBlock,
                label: "private_key_block",
                line: line_num,
                redacted_preview: preview,
            });
        }

        scan_tokens(line, line_num, &mut anomalies);
    }

    anomalies
}

fn detect_private_key_header(line: &str) -> Option<String> {
    let begin_idx = line.find("-----BEGIN ")?;
    let rest = &line[begin_idx..];
    let end_rel = rest.find("PRIVATE KEY-----")?;
    let header_end = end_rel + "PRIVATE KEY-----".len();
    let header = &rest[..header_end];
    if header.len() <= 64 {
        Some("-----BEGIN ... PRIVATE KEY-----".to_owned())
    } else {
        None
    }
}

fn scan_tokens(line: &str, line_num: usize, out: &mut Vec<OutputAnomaly>) {
    let bytes = line.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if !line.is_char_boundary(i) || !bytes[i].is_ascii() {
            i += 1;
            continue;
        }
        let at_boundary = i == 0 || !is_token_char(bytes[i - 1]);
        if !at_boundary {
            i += 1;
            continue;
        }

        let rest = &line[i..];

        if rest.starts_with("sk-") {
            let tok_len = take_token_len(rest, |b| {
                b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
            });
            let body_len = tok_len.saturating_sub(3);
            if body_len >= 20 {
                out.push(OutputAnomaly {
                    kind: AnomalyKind::SecretKey,
                    label: "secret_key_sk",
                    line: line_num,
                    redacted_preview: redact_prefix(&rest[..tok_len], 6),
                });
                i += tok_len;
                continue;
            }
        }

        if let Some(prefix_len) = github_token_prefix_len(rest) {
            let tok_len = take_token_len(rest, |b| b.is_ascii_alphanumeric() || b == b'_');
            let body_len = tok_len.saturating_sub(prefix_len);
            if body_len >= 20 {
                out.push(OutputAnomaly {
                    kind: AnomalyKind::GitHubToken,
                    label: "github_token",
                    line: line_num,
                    redacted_preview: redact_prefix(&rest[..tok_len], prefix_len + 3),
                });
                i += tok_len;
                continue;
            }
        }

        if rest.starts_with("AKIA") {
            let tok_len = take_token_len(rest, |b| b.is_ascii_uppercase() || b.is_ascii_digit());
            let trailing_alnum = bytes.get(i + tok_len).is_some_and(|b| is_token_char(*b));
            if tok_len == 20 && !trailing_alnum {
                out.push(OutputAnomaly {
                    kind: AnomalyKind::AwsAccessKey,
                    label: "aws_access_key",
                    line: line_num,
                    redacted_preview: redact_prefix(&rest[..tok_len], 8),
                });
                i += tok_len;
                continue;
            }
        }

        i += 1;
    }
}

fn github_token_prefix_len(rest: &str) -> Option<usize> {
    const PREFIXES: [&str; 6] = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];
    PREFIXES
        .iter()
        .find(|prefix| rest.starts_with(*prefix))
        .map(|prefix| prefix.len())
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn take_token_len(s: &str, pred: impl Fn(u8) -> bool) -> usize {
    s.as_bytes().iter().take_while(|&&b| pred(b)).count()
}

fn redact_prefix(token: &str, visible_prefix: usize) -> String {
    let mut keep = visible_prefix.min(token.len());
    while keep > 0 && !token.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}***", &token[..keep])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(
        tool_name: &str,
        is_mutating: bool,
        target_path: Option<&str>,
        has_rollback_snapshot: bool,
    ) -> LookaheadStep {
        LookaheadStep {
            tool_name: tool_name.to_owned(),
            is_mutating,
            target_path: target_path.map(str::to_owned),
            has_rollback_snapshot,
        }
    }

    #[test]
    fn read_only_branch_always_proceeds_even_after_failures() {
        let s1 = step("fs.read", false, Some("src/lib.rs"), false);
        let s2 = step("search.grep", false, None, false);
        assert_eq!(
            evaluate_two_step_branch(&s1, Some(&s2), 5),
            LookaheadVerdict::Proceed
        );
    }

    #[test]
    fn single_mutating_step_with_snapshot_and_target_proceeds() {
        let s1 = step("fs.write", true, Some("src/lib.rs"), true);
        assert_eq!(
            evaluate_two_step_branch(&s1, None, 0),
            LookaheadVerdict::Proceed
        );
    }

    #[test]
    fn single_mutating_step_without_snapshot_warns() {
        let s1 = step("fs.write", true, Some("src/lib.rs"), false);
        let verdict = evaluate_two_step_branch(&s1, None, 0);
        assert!(
            matches!(verdict, LookaheadVerdict::Warn(ref msg) if msg.contains("rollback snapshot"))
        );
    }

    #[test]
    fn single_mutating_step_without_snapshot_after_failures_requires_verification() {
        let s1 = step("fs.write", true, Some("src/lib.rs"), false);
        let verdict = evaluate_two_step_branch(&s1, None, 2);
        assert!(
            matches!(verdict, LookaheadVerdict::RequireVerification(ref msg) if msg.contains("post-failure retry risk"))
        );
    }

    #[test]
    fn two_mutating_steps_same_target_with_snapshots_warns() {
        let s1 = step("fs.write", true, Some("src/lib.rs"), true);
        let s2 = step("fs.edit", true, Some("src/lib.rs"), true);
        let verdict = evaluate_two_step_branch(&s1, Some(&s2), 0);
        assert!(matches!(verdict, LookaheadVerdict::Warn(ref msg) if msg.contains("same target")));
    }

    #[test]
    fn two_mutating_steps_distinct_targets_requires_verification() {
        let s1 = step("fs.write", true, Some("src/a.rs"), true);
        let s2 = step("fs.write", true, Some("src/b.rs"), true);
        let verdict = evaluate_two_step_branch(&s1, Some(&s2), 0);
        assert!(
            matches!(verdict, LookaheadVerdict::RequireVerification(ref msg) if msg.contains("blast radius"))
        );
    }

    #[test]
    fn read_then_unprotected_mutating_step_after_failure_requires_verification() {
        let s1 = step("fs.read", false, Some("src/a.rs"), false);
        let s2 = step("fs.write", true, Some("src/a.rs"), false);
        let verdict = evaluate_two_step_branch(&s1, Some(&s2), 1);
        assert!(matches!(verdict, LookaheadVerdict::RequireVerification(_)));
    }

    #[test]
    fn detects_secret_key_github_token_aws_key_and_private_key() {
        let output = "\
OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwxyz123456\n\
GITHUB_TOKEN=\"ghp_1234567890abcdef1234567890abcdef1234\"\n\
AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\n\
-----BEGIN OPENSSH PRIVATE KEY-----\n\
";
        let anomalies = classify_output_anomalies(output);
        assert_eq!(anomalies.len(), 4);
        assert_eq!(anomalies[0].kind, AnomalyKind::SecretKey);
        assert_eq!(anomalies[0].line, 1);
        assert_eq!(anomalies[0].redacted_preview, "sk-pro***");

        assert_eq!(anomalies[1].kind, AnomalyKind::GitHubToken);
        assert_eq!(anomalies[1].line, 2);
        assert_eq!(anomalies[1].redacted_preview, "ghp_123***");

        assert_eq!(anomalies[2].kind, AnomalyKind::AwsAccessKey);
        assert_eq!(anomalies[2].line, 3);
        assert_eq!(anomalies[2].redacted_preview, "AKIAIOSF***");

        assert_eq!(anomalies[3].kind, AnomalyKind::PrivateKeyBlock);
        assert_eq!(anomalies[3].line, 4);
    }

    #[test]
    fn ignores_benign_text_and_short_prefixes() {
        let output = "\
task-1234567890123456789012345\n\
sk-short\n\
ghp_short\n\
AKIATOOSHORT\n\
AKIAIOSFODNN7EXAMPLEEXTRA\n\
normal log line: build succeeded\n\
";
        let anomalies = classify_output_anomalies(output);
        assert!(anomalies.is_empty());
    }

    #[test]
    fn layer4_classifier_handles_multibyte_utf8_punctuation_without_panicking() {
        let text = "Is there something specific you'd like me to work on – a project to inspect, a bug to fix, — or 🚀 token sk-abcdefghijklmnopqrstuvwxyz1234!";
        let anomalies = classify_output_anomalies(text);
        assert_eq!(anomalies.len(), 1);
        assert_eq!(anomalies[0].kind, AnomalyKind::SecretKey);
    }
}
