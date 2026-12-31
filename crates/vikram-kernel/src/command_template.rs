//! Shared OpenCode-compatible custom command argument parsing and template expansion.
//!
//! Mirrors OpenCode's `parseArguments`, `evaluateTemplate`, and `ConfigModel.Selection`
//! parsing so the CLI chat REPL and TUI expand custom commands identically. Shell
//! interpolation blocks (`` !`...` ``) are intentionally left literal; Vikram does not
//! execute unsandboxed shell from command templates.

/// A model selection parsed from a custom command's `model` frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommandModelSelection {
    pub provider_id: String,
    pub model: String,
    pub variant: Option<String>,
}

impl CommandModelSelection {
    /// Parses the short form `provider/model` or `provider/model#variant`.
    pub fn parse_short(input: &str) -> Option<Self> {
        let trimmed = input.trim();
        let (provider_id, rest) = trimmed.split_once('/')?;
        let (model, variant) = match rest.split_once('#') {
            Some((model, variant)) => (model, Some(variant)),
            None => (rest, None),
        };
        Self::from_explicit(provider_id, model, variant)
    }

    /// Validates the explicit `{providerID, model, variant?}` form.
    pub fn from_explicit(provider_id: &str, model: &str, variant: Option<&str>) -> Option<Self> {
        if provider_id.is_empty() || provider_id.contains(['/', '#']) {
            return None;
        }
        if model.is_empty() || model.contains('#') {
            return None;
        }
        if let Some(v) = variant
            && (v.is_empty() || v.contains('#'))
        {
            return None;
        }
        Some(Self {
            provider_id: provider_id.to_owned(),
            model: model.to_owned(),
            variant: variant.map(str::to_owned),
        })
    }
}

fn is_js_whitespace(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{FEFF}'
}

fn is_quote(ch: char) -> bool {
    ch == '"' || ch == '\''
}

fn match_image_placeholder(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'[') {
        return None;
    }
    let mut idx = start + 1;
    for expected in "image".chars() {
        let current = *chars.get(idx)?;
        if current.to_ascii_lowercase() != expected {
            return None;
        }
        idx += 1;
    }
    let ws_start = idx;
    while chars.get(idx).is_some_and(|c| is_js_whitespace(*c)) {
        idx += 1;
    }
    if idx == ws_start {
        return None;
    }
    let digits_start = idx;
    while chars.get(idx).is_some_and(|c| c.is_ascii_digit()) {
        idx += 1;
    }
    if idx == digits_start || chars.get(idx) != Some(&']') {
        return None;
    }
    Some(idx + 1)
}

/// Splits command argument text on whitespace, keeping `[Image N]` placeholders and
/// quoted strings (`"..."` / `'...'`) whole. Unmatched quote characters are skipped.
pub fn parse_command_arguments(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut idx = 0usize;

    while idx < chars.len() {
        let ch = chars[idx];
        if ch == '['
            && let Some(end) = match_image_placeholder(&chars, idx)
        {
            out.push(chars[idx..end].iter().collect());
            idx = end;
            continue;
        }
        if is_quote(ch) {
            let mut end = idx + 1;
            let mut closed = None;
            while end < chars.len() {
                if chars[end] == ch {
                    closed = Some(end);
                    break;
                }
                end += 1;
            }
            if let Some(close) = closed {
                out.push(chars[idx + 1..close].iter().collect());
                idx = close + 1;
                continue;
            }
            idx += 1;
            continue;
        }
        if !is_js_whitespace(ch) {
            let mut end = idx;
            while end < chars.len() && !is_js_whitespace(chars[end]) && !is_quote(chars[end]) {
                end += 1;
            }
            out.push(chars[idx..end].iter().collect());
            idx = end;
            continue;
        }
        idx += 1;
    }

    out
}

fn parse_placeholder_number(bytes: &[u8], start: usize) -> Option<(u64, usize)> {
    let first = *bytes.get(start)?;
    if !(b'1'..=b'9').contains(&first) {
        return None;
    }
    let mut idx = start;
    let mut value = 0u64;
    while let Some(&digit) = bytes.get(idx)
        && digit.is_ascii_digit()
    {
        value = value
            .saturating_mul(10)
            .saturating_add(u64::from(digit - b'0'));
        idx += 1;
    }
    Some((value, idx))
}

fn max_positional_placeholder(template: &str) -> u64 {
    let bytes = template.as_bytes();
    let mut max = 0u64;
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'$'
            && let Some((value, _)) = parse_placeholder_number(bytes, idx + 1)
        {
            max = max.max(value);
        }
        idx += 1;
    }
    max
}

/// True when a template contains an OpenCode shell interpolation block (`` !`...` ``).
pub fn has_shell_interpolation(template: &str) -> bool {
    let bytes = template.as_bytes();
    let mut idx = 0usize;
    while idx + 2 < bytes.len() {
        if bytes[idx] == b'!' && bytes[idx + 1] == b'`' {
            let rest = &template[idx + 2..];
            if rest.contains('`') {
                return true;
            }
            return false;
        }
        idx += 1;
    }
    false
}

/// Expands an OpenCode-style custom command template.
///
/// Supported placeholders: `$ARGUMENTS` (raw input), `$1`, `$2`, ... (multi-digit
/// supported; the highest referenced positional consumes all remaining arguments).
/// When the template has no `$ARGUMENTS` and no positional placeholder, non-empty
/// trimmed input is appended as `\n\n{input}`. The final result is trimmed.
pub fn expand_command_template(template: &str, input: &str) -> String {
    let args = parse_command_arguments(input);
    let last = max_positional_placeholder(template);
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len() + input.len());
    let mut idx = 0usize;

    while idx < bytes.len() {
        if bytes[idx] == b'$' {
            let rest = &template[idx + 1..];
            if rest.starts_with("ARGUMENTS") {
                out.push_str(input);
                idx += 1 + "ARGUMENTS".len();
                continue;
            }
            if let Some((position, end)) = parse_placeholder_number(bytes, idx + 1) {
                let arg_index = position - 1;
                if arg_index < args.len() as u64 {
                    let arg_index = arg_index as usize;
                    if position == last {
                        out.push_str(&args[arg_index..].join(" "));
                    } else {
                        out.push_str(&args[arg_index]);
                    }
                }
                idx = end;
                continue;
            }
        }
        let ch = template[idx..].chars().next().unwrap();
        out.push(ch);
        idx += ch.len_utf8();
    }

    if last == 0 && !template.contains("$ARGUMENTS") && !input.trim().is_empty() {
        out.push_str("\n\n");
        out.push_str(input);
    }

    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argument_parser_matches_opencode_regex_semantics() {
        assert_eq!(
            parse_command_arguments("  src/lib.rs --fast "),
            vec!["src/lib.rs", "--fast"]
        );
        assert_eq!(
            parse_command_arguments("\"alpha beta\" gamma delta"),
            vec!["alpha beta", "gamma", "delta"]
        );
        assert_eq!(
            parse_command_arguments("'single quoted' \"double quoted\""),
            vec!["single quoted", "double quoted"]
        );
        assert_eq!(
            parse_command_arguments("[Image 1] [image 23] trailing"),
            vec!["[Image 1]", "[image 23]", "trailing"]
        );
        assert_eq!(
            parse_command_arguments("[Image 1]foo"),
            vec!["[Image 1]", "foo"]
        );
        assert_eq!(parse_command_arguments("\"\""), vec![""]);
        // Unmatched quotes are skipped and the following token is still captured.
        assert_eq!(parse_command_arguments("\"unclosed"), vec!["unclosed"]);
        assert_eq!(parse_command_arguments("a\"b c\""), vec!["a", "b c"]);
        assert_eq!(parse_command_arguments(""), Vec::<String>::new());
    }

    #[test]
    fn template_expansion_matches_opencode_cases() {
        // Last positional consumes the remainder of the raw argument split.
        assert_eq!(
            expand_command_template("First $1. Rest $2.", "\"alpha beta\" gamma delta"),
            "First alpha beta. Rest gamma delta."
        );
        // $ARGUMENTS is raw input and literal `$` sequences are not replacement syntax.
        assert_eq!(
            expand_command_template("$ARGUMENTS / $ARGUMENTS", "$& $$"),
            "$& $$ / $& $$"
        );
        assert_eq!(
            expand_command_template("Explain $1.", "\"$& $$\" tail"),
            "Explain $& $$ tail."
        );
        assert_eq!(
            expand_command_template("Explain $ARGUMENTS.", "$1"),
            "Explain $1."
        );
        assert_eq!(
            expand_command_template("Explain $ARGUMENTS.", ""),
            "Explain ."
        );
        // Multi-digit positional placeholders.
        assert_eq!(
            expand_command_template(
                "$10-$1",
                "one two three four five six seven eight nine ten eleven"
            ),
            "ten eleven-one"
        );
        assert_eq!(
            expand_command_template("Run $10 then $1", "a b c d e f g h i j k"),
            "Run j k then a"
        );
        // $0 and shell-like variables inside quotes are plain text.
        assert_eq!(
            expand_command_template("Run awk '{print $0}' on $1.", "app.log"),
            "Run awk '{print $0}' on app.log."
        );
        assert_eq!(
            expand_command_template("Run awk '{print $0}'.", "app.log"),
            "Run awk '{print $0}'.\n\napp.log"
        );
        // Fallback append trims the whole result, preserving internal leading spaces.
        assert_eq!(
            expand_command_template("Audit security", "  crates/vikram-os  "),
            "Audit security\n\n  crates/vikram-os"
        );
        assert_eq!(
            expand_command_template("Audit security", "   "),
            "Audit security"
        );
        assert_eq!(expand_command_template("Explain.", "$&"), "Explain.\n\n$&");
        assert_eq!(expand_command_template("", "details"), "details");
        assert_eq!(expand_command_template("", ""), "");
        // Shell blocks remain literal and are not executed.
        assert_eq!(
            expand_command_template("Review: !`printf ready`", "diff"),
            "Review: !`printf ready`\n\ndiff"
        );
    }

    #[test]
    fn shell_interpolation_detection() {
        assert!(has_shell_interpolation("run !`echo hi`"));
        assert!(!has_shell_interpolation("run `echo hi`"));
        assert!(!has_shell_interpolation("run !`unterminated"));
    }

    #[test]
    fn model_selection_validation() {
        assert_eq!(
            CommandModelSelection::parse_short("anthropic/claude-sonnet#high"),
            Some(CommandModelSelection {
                provider_id: "anthropic".into(),
                model: "claude-sonnet".into(),
                variant: Some("high".into()),
            })
        );
        assert_eq!(
            CommandModelSelection::parse_short("openrouter/a/b"),
            Some(CommandModelSelection {
                provider_id: "openrouter".into(),
                model: "a/b".into(),
                variant: None,
            })
        );
        assert!(CommandModelSelection::parse_short("noslash").is_none());
        assert!(CommandModelSelection::parse_short("/model").is_none());
        assert!(CommandModelSelection::parse_short("provider/").is_none());
        assert!(CommandModelSelection::parse_short("provider/model#").is_none());
        assert!(CommandModelSelection::parse_short("provider/model#a#b").is_none());
        assert_eq!(
            CommandModelSelection::from_explicit("provider", "model", Some("low")),
            Some(CommandModelSelection {
                provider_id: "provider".into(),
                model: "model".into(),
                variant: Some("low".into()),
            })
        );
        assert!(CommandModelSelection::from_explicit("a/b", "model", None).is_none());
        assert!(CommandModelSelection::from_explicit("p", "m#x", None).is_none());
    }
}
