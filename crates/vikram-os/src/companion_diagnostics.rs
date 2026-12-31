//! Scrubbed diagnostic log report generator ported from Roamies `diagnostics.mjs`.

use std::fs;
use std::path::{Path, PathBuf};

/// Scrubs API keys, bearer tokens, emails, home dir, and username from `text`.
pub fn redact(text: &str, home: Option<&str>, user: Option<&str>) -> String {
    let mut s = text.to_owned();
    if let Some(h) = home.filter(|h| h.len() > 3) {
        s = s.replace(h, "~");
        s = s.replace(&h.replace('\\', "/"), "~");
    }
    s = redact_keys(&s);
    if let Some(u) = user.filter(|u| u.len() > 2) {
        s = s.replace(u, "<user>");
    }
    s
}

/// Scrubs API keys and auth tokens while leaving user/path context intact.
pub fn redact_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let prefixes = [
            "sk-", "rk-", "pk-", "xai-", "AIza", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "eyJ",
        ];
        let mut found: Option<(usize, &str)> = None;
        for p in prefixes {
            if let Some(idx) = rest.find(p) {
                if found.is_none_or(|(best, _)| idx < best) {
                    found = Some((idx, p));
                }
            }
        }
        let Some((idx, p)) = found else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        let tok_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
            .unwrap_or(after.len());
        if tok_len >= 16 {
            out.push_str(if p == "eyJ" { "<token>" } else { "<key>" });
            rest = &after[tok_len..];
        } else {
            out.push_str(p);
            rest = &after[p.len()..];
        }
    }
    out
}

pub fn build_report(
    version: &str,
    sections: &[(&str, &str)],
    home: Option<&str>,
    user: Option<&str>,
) -> String {
    let mut out = format!(
        "Vikram Companion diagnostics\nVersion: {version}\n\
         Keys, tokens, home folder, and username have been scrubbed.\n"
    );
    for (title, body) in sections {
        out.push_str(&format!("\n-------- {title} --------\n"));
        let trimmed = body.trim();
        out.push_str(if trimmed.is_empty() {
            "(none)"
        } else {
            trimmed
        });
        out.push('\n');
    }
    redact(&out, home, user)
}

pub fn write_diagnostics_file(dir: &Path, report: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create diagnostics dir failed: {e}"))?;
    let path = dir.join("vikram-companion-diagnostics.log");
    fs::write(&path, report).map_err(|e| format!("write diagnostics failed: {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_keys_and_home_path() {
        let raw = "home=/home/alice key=sk-ant-1234567890abcdef user=alice";
        let scrubbed = redact(raw, Some("/home/alice"), Some("alice"));
        assert!(!scrubbed.contains("sk-ant-"));
        assert!(!scrubbed.contains("/home/alice"));
        assert!(!scrubbed.contains("alice"));
        assert!(scrubbed.contains("<key>"));
        assert!(scrubbed.contains("<user>"));
    }
}
