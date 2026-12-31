//! Config text variable substitution compatible with OpenCode's
//! `ConfigVariable` (`{env:NAME}` and `{file:path}` tokens).
//!
//! Semantics mirror OpenCode `packages/core/src/config/variable.ts`:
//! - `{env:NAME}` is replaced with the variable's value (empty when unset).
//! - Raw substitution is kept when it still parses as JSON/JSONC; otherwise
//!   the value is JSON-string escaped and substituted again.
//! - `{file:path}` reads a file relative to the config file's directory,
//!   expands a leading `~/` against the user's home, trims the contents, and
//!   JSON-escapes it. Missing or unreadable files become an empty string.
//! - `{file:...}` tokens on a `//` comment line are left untouched.
//! - Substitution happens on the raw text, so non-string JSON values are
//!   preserved exactly as written.
//!
//! Missing values never turn into errors, and warnings never include the
//! resolved value of an environment variable.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config_jsonc::parse_jsonc;

/// Result of substituting one config document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Substitution {
    pub text: String,
    /// Absolute paths read through `{file:...}` tokens, in encounter order.
    pub references: Vec<PathBuf>,
    /// Non-secret diagnostics (for example a missing `{file:...}` target).
    pub warnings: Vec<String>,
}

/// Substitute using the process environment and the platform home directory.
pub fn substitute(text: &str, config_dir: &Path) -> Substitution {
    substitute_with(text, config_dir, None, None)
}

/// Substitute with an injected environment map and home directory.
///
/// `env` overrides process environment entries for names it contains; names
/// absent from the map fall back to the process environment, matching
/// OpenCode's `env?.[name] ?? process.env[name]`.
pub fn substitute_with(
    text: &str,
    config_dir: &Path,
    env: Option<&BTreeMap<String, String>>,
    home: Option<&Path>,
) -> Substitution {
    substitute_with_file_root(text, config_dir, env, home, None)
}

/// Substitute a project-owned config layer. `{file:...}` reads are restricted
/// to files inside the config file's own directory (normally `<project>/.vikram`)
/// so an untrusted or compromised repository config cannot read arbitrary files
/// such as SSH keys just by being loaded.
pub fn substitute_project(text: &str, config_dir: &Path) -> Substitution {
    substitute_with_file_root(text, config_dir, None, None, Some(config_dir))
}

fn substitute_with_file_root(
    text: &str,
    config_dir: &Path,
    env: Option<&BTreeMap<String, String>>,
    home: Option<&Path>,
    file_root: Option<&Path>,
) -> Substitution {
    let home = home.map(Path::to_path_buf).unwrap_or_else(user_home);
    if !text.contains("{file:") {
        let raw = replace_env(text, env, false);
        let text = if text.contains("{env:") && parse_jsonc(&raw).is_err() {
            replace_env(text, env, true)
        } else {
            raw
        };
        return Substitution {
            text,
            references: Vec::new(),
            warnings: Vec::new(),
        };
    }

    let raw_env = replace_env(text, env, false);
    let first = substitute_files(&raw_env, config_dir, &home, file_root);
    if !text.contains("{env:") || parse_jsonc(&first.text).is_ok() {
        return first;
    }

    let escaped_env = replace_env(text, env, true);
    let mut fallback = substitute_files(&escaped_env, config_dir, &home, file_root);
    // Keep diagnostics/references from both passes deterministic.
    for warning in first.warnings {
        if !fallback.warnings.contains(&warning) {
            fallback.warnings.push(warning);
        }
    }
    fallback
}

fn replace_env(text: &str, env: Option<&BTreeMap<String, String>>, escape: bool) -> String {
    if !text.contains("{env:") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("{env:") {
        let start = cursor + rel;
        out.push_str(&text[cursor..start]);
        let name_start = start + "{env:".len();
        let Some(close_rel) = text[name_start..].find('}') else {
            out.push_str(&text[start..]);
            return out;
        };
        let close = name_start + close_rel;
        let name = &text[name_start..close];
        if name.is_empty() {
            // The reference regex requires at least one character.
            out.push_str(&text[start..close + 1]);
            cursor = close + 1;
            continue;
        }
        let value = lookup_env(name, env);
        if escape {
            out.push_str(&json_escape_inner(&value));
        } else {
            out.push_str(&value);
        }
        cursor = close + 1;
    }
    out.push_str(&text[cursor..]);
    out
}

fn lookup_env(name: &str, env: Option<&BTreeMap<String, String>>) -> String {
    if let Some(map) = env
        && let Some(value) = map.get(name)
    {
        return value.clone();
    }
    std::env::var(name).unwrap_or_default()
}

fn substitute_files(
    text: &str,
    config_dir: &Path,
    home: &Path,
    file_root: Option<&Path>,
) -> Substitution {
    let mut out = String::with_capacity(text.len());
    let mut references = Vec::new();
    let mut warnings = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("{file:") {
        let start = cursor + rel;
        out.push_str(&text[cursor..start]);
        let path_start = start + "{file:".len();
        let Some(close_rel) = text[path_start..].find('}') else {
            out.push_str(&text[start..]);
            return Substitution {
                text: out,
                references,
                warnings,
            };
        };
        let close = path_start + close_rel;
        let raw_path = &text[path_start..close];
        if raw_path.is_empty() {
            // The reference regex requires at least one character.
            out.push_str(&text[start..close + 1]);
            cursor = close + 1;
            continue;
        }
        let line_start = text[..start].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let prefix = text[line_start..start].trim_start();
        if prefix.starts_with("//") {
            out.push_str(&text[start..close + 1]);
            cursor = close + 1;
            continue;
        }
        let token = &text[start..close + 1];
        let expanded = if let Some(rest) = raw_path.strip_prefix("~/") {
            home.join(rest)
        } else {
            PathBuf::from(raw_path)
        };
        let resolved = resolve_path(config_dir, &expanded);
        if let Some(root) = file_root {
            let root = lexical_normalize(root);
            if !resolved.starts_with(&root) {
                warnings.push(format!(
                    "config file reference `{token}` is outside the project config directory"
                ));
                cursor = close + 1;
                continue;
            }
        }
        if !references.contains(&resolved) {
            references.push(resolved.clone());
        }
        match std::fs::read_to_string(&resolved) {
            Ok(content) => out.push_str(&json_escape_inner(content.trim())),
            Err(_) => {
                warnings.push(format!(
                    "config file reference `{token}` at {} is missing or unreadable",
                    resolved.display()
                ));
            }
        }
        cursor = close + 1;
    }
    out.push_str(&text[cursor..]);
    Substitution {
        text: out,
        references,
        warnings,
    }
}

fn resolve_path(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        lexical_normalize(path)
    } else {
        lexical_normalize(&base.join(path))
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn json_escape_inner(value: &str) -> String {
    let quoted = serde_json::to_string(value).expect("strings serialize to JSON");
    quoted[1..quoted.len() - 1].to_owned()
}

fn user_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn parse(sub: &Substitution) -> serde_json::Value {
        parse_jsonc(&sub.text).expect("substituted config parses as JSONC")
    }

    #[test]
    fn env_substitutes_strings_and_non_string_values() {
        let values = env(&[("VIKRAM_T_MODEL", "gpt-4o"), ("VIKRAM_T_PORT", "8080")]);
        let text = r#"{
            "model": "{env:VIKRAM_T_MODEL}",
            "max_steps": {env:VIKRAM_T_PORT},
            "unchanged_number": 7,
            "unchanged_bool": true,
            "unchanged_null": null,
        }"#;
        let sub = substitute_with(text, Path::new("/tmp"), Some(&values), None);
        let parsed = parse(&sub);
        assert_eq!(parsed["model"], json!("gpt-4o"));
        assert_eq!(parsed["max_steps"], json!(8080));
        assert_eq!(parsed["unchanged_number"], json!(7));
        assert_eq!(parsed["unchanged_bool"], json!(true));
        assert_eq!(parsed["unchanged_null"], serde_json::Value::Null);
    }

    #[test]
    fn env_values_that_break_json_are_escaped() {
        let values = env(&[("VIKRAM_T_QUOTE", "a\"b\\c\nline")]);
        let text = r#"{"model": "{env:VIKRAM_T_QUOTE}", "list": ["{env:VIKRAM_T_QUOTE}"]}"#;
        let sub = substitute_with(text, Path::new("/tmp"), Some(&values), None);
        let parsed = parse(&sub);
        assert_eq!(parsed["model"], json!("a\"b\\c\nline"));
        assert_eq!(parsed["list"][0], json!("a\"b\\c\nline"));
    }

    #[test]
    fn env_does_not_break_windows_paths_or_backslashes() {
        let values = env(&[("VIKRAM_T_PATH", r"C:\Users\vikram\config")]);
        let text = r#"{"path": "{env:VIKRAM_T_PATH}"}"#;
        let sub = substitute_with(text, Path::new("/tmp"), Some(&values), None);
        assert_eq!(parse(&sub)["path"], json!(r"C:\Users\vikram\config"));
    }

    #[test]
    fn missing_env_substitutes_empty_without_error() {
        let values = BTreeMap::new();
        let text = r#"{"model": "{env:VIKRAM_DEFINITELY_MISSING_VALUE_XYZ}"}"#;
        let sub = substitute_with(text, Path::new("/tmp"), Some(&values), None);
        assert_eq!(parse(&sub)["model"], json!(""));
        assert!(sub.warnings.is_empty());
    }

    #[test]
    fn empty_env_name_is_left_as_written() {
        let text = r#"{"literal": "{env:}"}"#;
        let sub = substitute_with(text, Path::new("/tmp"), Some(&BTreeMap::new()), None);
        assert_eq!(parse(&sub)["literal"], json!("{env:}"));
    }

    #[test]
    fn file_substitution_resolves_relative_to_config_dir_and_trims() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("secret.txt"),
            "  line \"one\"\nline two  \n",
        )
        .unwrap();
        let text = r#"{"model": "{file:secret.txt}"}"#;
        let sub = substitute_with(text, dir.path(), None, None);
        assert_eq!(parse(&sub)["model"], json!("line \"one\"\nline two"));
        assert_eq!(sub.references, vec![dir.path().join("secret.txt")]);
        assert!(sub.warnings.is_empty());
    }

    #[test]
    fn missing_file_substitutes_empty_and_warns_without_env_values() {
        let dir = tempfile::tempdir().unwrap();
        let text = r#"{"model": "{file:nope.txt}", "key": "{env:VIKRAM_T_SECRET}"}"#;
        let values = env(&[("VIKRAM_T_SECRET", "super-secret-value")]);
        let sub = substitute_with(text, dir.path(), Some(&values), None);
        assert_eq!(parse(&sub)["model"], json!(""));
        assert_eq!(parse(&sub)["key"], json!("super-secret-value"));
        assert_eq!(sub.warnings.len(), 1);
        assert!(sub.warnings[0].contains("nope.txt"), "{:?}", sub.warnings);
        for warning in &sub.warnings {
            assert!(!warning.contains("super-secret-value"), "{warning}");
        }
    }

    #[test]
    fn tilde_file_paths_expand_against_home() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("token.txt"), "from-home").unwrap();
        let text = r#"{"model": "{file:~/token.txt}"}"#;
        let sub = substitute_with(text, Path::new("/nonexistent"), None, Some(home.path()));
        assert_eq!(parse(&sub)["model"], json!("from-home"));
    }

    #[test]
    fn file_tokens_on_line_comments_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "kept").unwrap();
        let text = "{\n  // {file:missing-on-purpose.txt}\n  \"model\": \"{file:real.txt}\"\n}";
        let sub = substitute_with(text, dir.path(), None, None);
        assert_eq!(parse(&sub)["model"], json!("kept"));
        assert!(sub.warnings.is_empty(), "{:?}", sub.warnings);
        // The commented token is preserved verbatim in the substituted text.
        assert!(sub.text.contains("// {file:missing-on-purpose.txt}"));
    }

    #[test]
    fn env_is_substituted_before_file_contents_are_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("value.txt"), "{env:VIKRAM_T_INNER}").unwrap();
        let values = env(&[("VIKRAM_T_INNER", "should-not-expand")]);
        let text = r#"{"model": "{file:value.txt}"}"#;
        let sub = substitute_with(text, dir.path(), Some(&values), None);
        assert_eq!(parse(&sub)["model"], json!("{env:VIKRAM_T_INNER}"));
    }

    #[test]
    fn jsonc_comments_and_trailing_commas_with_substitution_parse() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model.txt"), "claude").unwrap();
        let values = env(&[("VIKRAM_T_PROVIDER", "anthropic")]);
        let text = "{\n  // comment\n  \"provider\": \"{env:VIKRAM_T_PROVIDER}\",\n  \"model\": \"{file:model.txt}\",\n}";
        let sub = substitute_with(text, dir.path(), Some(&values), None);
        let parsed = parse(&sub);
        assert_eq!(parsed["provider"], json!("anthropic"));
        assert_eq!(parsed["model"], json!("claude"));
    }
}
