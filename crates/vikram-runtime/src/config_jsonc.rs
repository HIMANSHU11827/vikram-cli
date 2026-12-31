//! JSONC (JSON with comments and trailing commas) parsing.
//!
//! The parser is deliberately small and dependency-free: comments and trailing
//! commas are blanked out while preserving byte offsets, newlines, and string
//! literals, then the result is handed to `serde_json`. Malformed input keeps
//! strict JSON diagnostics with the original line and column.

use serde_json::Value;
use std::fmt;

/// A JSONC syntax error with 1-based line and column in the original input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsoncError {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl fmt::Display for JsoncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}, column {}: {}",
            self.line, self.column, self.message
        )
    }
}

impl std::error::Error for JsoncError {}

/// Parse a JSON/JSONC document.
pub fn parse_jsonc(input: &str) -> Result<Value, JsoncError> {
    let stripped = strip_jsonc(input)?;
    serde_json::from_str::<Value>(&stripped).map_err(|err| {
        let line = err.line();
        let column = err.column();
        JsoncError {
            line,
            column,
            message: clean_serde_message(&err.to_string(), line, column),
        }
    })
}

/// Strip comments and trailing commas while preserving line/column positions.
///
/// Every removed byte is replaced by a space (newlines are kept), so the
/// stripped text has the same byte length as `input`. String literals,
/// including escapes, are copied verbatim.
pub fn strip_jsonc(input: &str) -> Result<String, JsoncError> {
    let without_comments = strip_comments(input)?;
    Ok(strip_trailing_commas(&without_comments))
}

fn strip_comments(input: &str) -> Result<String, JsoncError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut block_comment_start: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if block_comment_start.is_some() {
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                out.push(b' ');
                out.push(b' ');
                i += 2;
                block_comment_start = None;
                continue;
            }
            if b == b'\n' || b == b'\r' {
                out.push(b);
            } else {
                out.push(b' ');
            }
            i += 1;
            continue;
        }
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            out.push(b' ');
            out.push(b' ');
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            block_comment_start = Some(i);
            out.push(b' ');
            out.push(b' ');
            i += 2;
            continue;
        }
        out.push(b);
        i += 1;
    }

    if let Some(start) = block_comment_start {
        let (line, column) = line_column(input, start);
        return Err(JsoncError {
            line,
            column,
            message: "unterminated block comment".to_owned(),
        });
    }

    // Every replacement was a single ASCII byte for a single ASCII byte.
    Ok(String::from_utf8(out).expect("JSONC stripping preserves UTF-8"))
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = bytes.to_vec();
    let mut in_string = false;
    let mut escaped = false;

    for i in 0..bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        if b == b'"' {
            in_string = true;
            continue;
        }
        if b != b',' {
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && (bytes[j] == b'}' || bytes[j] == b']') {
            out[i] = b' ';
        }
    }

    String::from_utf8(out).expect("JSONC stripping preserves UTF-8")
}

fn clean_serde_message(raw: &str, line: usize, column: usize) -> String {
    let suffix = format!(" at line {line} column {column}");
    raw.strip_suffix(&suffix).unwrap_or(raw).to_owned()
}

fn line_column(input: &str, offset: usize) -> (usize, usize) {
    let prefix = &input[..offset];
    let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map(|p| p + 1).unwrap_or(0);
    let column = prefix[line_start..].chars().count() + 1;
    (line, column)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_line_block_comments_and_trailing_commas() {
        let input = r#"
        {
            // a line comment
            "model": "gpt-4o", // trailing comment
            /* block comment
               spanning lines */
            "nested": {
                "list": [1, 2, 3,],
                "flag": true,
            },
        }
        "#;
        let value = parse_jsonc(input).unwrap();
        assert_eq!(
            value,
            json!({
                "model": "gpt-4o",
                "nested": { "list": [1, 2, 3], "flag": true }
            })
        );
    }

    #[test]
    fn comments_and_commas_inside_strings_are_preserved() {
        let input = r#"{
            "url": "https://example.com/a//b/*c*/",
            "escaped": "quote \" // not a comment, comma , } ] \\",
            "list": ["a,]", "//still string",],
        }"#;
        let value = parse_jsonc(input).unwrap();
        assert_eq!(
            value,
            json!({
                "url": "https://example.com/a//b/*c*/",
                "escaped": "quote \" // not a comment, comma , } ] \\",
                "list": ["a,]", "//still string"]
            })
        );
    }

    #[test]
    fn trailing_commas_are_only_removed_outside_strings() {
        let input = r#"{"text": "a, }", "arr": [1, 2, ],}"#;
        assert_eq!(
            parse_jsonc(input).unwrap(),
            json!({"text": "a, }", "arr": [1, 2]})
        );
    }

    #[test]
    fn malformed_json_reports_original_line_and_column() {
        let input = "{\n  \"model\": \"m\"\n  \"missing_comma\": true\n}";
        let err = parse_jsonc(input).unwrap_err();
        assert_eq!(err.line, 3, "{err}");
        assert!(err.column > 1, "{err}");
        assert!(!err.message.is_empty());
    }

    #[test]
    fn unterminated_block_comment_reports_its_start() {
        let input = "{\n  /* never closed\n  \\\"a\\\": 1\n}";
        let err = parse_jsonc(input).unwrap_err();
        assert_eq!(err.line, 2, "{err}");
        assert_eq!(err.column, 3, "{err}");
        assert!(err.message.contains("unterminated block comment"), "{err}");
    }

    #[test]
    fn malformed_trailing_garbage_is_rejected() {
        assert!(parse_jsonc("{\"a\": 1} trailing").is_err());
        assert!(parse_jsonc("{\"a\": 1,,}").is_err());
    }

    #[test]
    fn stripping_preserves_byte_length_and_newlines() {
        let input = "{\n // comment\n \"a\": 1,\n /* x\ny */\n}\n";
        let stripped = strip_jsonc(input).unwrap();
        assert_eq!(stripped.len(), input.len());
        assert_eq!(stripped.lines().count(), input.lines().count());
    }
}
