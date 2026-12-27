//! Field-qualified search query parser (`kind:`, `lang:`, `path:`, `name:`).

use crate::SymbolKind;

/// Parsed representation of a field-qualified symbol search query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    /// Free-text portion (tokens without a recognized qualifier).
    pub text: String,
    /// `kind:` filters (OR'd).
    pub kinds: Vec<SymbolKind>,
    /// `lang:` / `language:` filters (OR'd, normalized lowercase language names).
    pub languages: Vec<String>,
    /// `path:` filters (OR'd, case-insensitive substring of file path).
    pub path_filters: Vec<String>,
    /// `name:` filters (OR'd, case-insensitive substring of symbol name).
    pub name_filters: Vec<String>,
}

impl ParsedQuery {
    /// Returns `true` if any structured qualifier was parsed.
    pub fn has_filters(&self) -> bool {
        !self.kinds.is_empty()
            || !self.languages.is_empty()
            || !self.path_filters.is_empty()
            || !self.name_filters.is_empty()
    }
}

/// Canonical lowercase label for a `SymbolKind`.
pub fn kind_label(kind: &SymbolKind) -> &str {
    match kind {
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
        SymbolKind::Struct => "struct",
        SymbolKind::Class => "class",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Interface => "interface",
        SymbolKind::Module => "module",
        SymbolKind::Const => "const",
        SymbolKind::Type => "type",
        SymbolKind::Impl => "impl",
        SymbolKind::Other(other) => other.as_str(),
    }
}

fn parse_qualified_kind(raw: &str) -> Option<SymbolKind> {
    match raw.to_ascii_lowercase().as_str() {
        "function" | "fn" | "func" => Some(SymbolKind::Function),
        "method" => Some(SymbolKind::Method),
        "struct" => Some(SymbolKind::Struct),
        "class" => Some(SymbolKind::Class),
        "enum" => Some(SymbolKind::Enum),
        "trait" => Some(SymbolKind::Trait),
        "interface" => Some(SymbolKind::Interface),
        "module" | "mod" => Some(SymbolKind::Module),
        "const" | "constant" => Some(SymbolKind::Const),
        "type" => Some(SymbolKind::Type),
        "impl" => Some(SymbolKind::Impl),
        _ => None,
    }
}

fn normalize_language(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some("rust"),
        "python" | "py" => Some("python"),
        "typescript" | "ts" | "tsx" => Some("typescript"),
        "javascript" | "js" | "jsx" => Some("javascript"),
        "go" | "golang" => Some("go"),
        "java" => Some("java"),
        "c" => Some("c"),
        "cpp" | "c++" | "cxx" => Some("cpp"),
        _ => None,
    }
}

fn unquote(s: &str) -> &str {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Tokenize whitespace-separated words while preserving double-quoted spans.
fn tokenize_preserving_quotes(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            if bytes[i] == b'"' {
                if let Some(rel_end) = raw[i + 1..].find('"') {
                    i = i + 1 + rel_end + 1;
                    continue;
                } else {
                    i = bytes.len();
                    break;
                }
            }
            i += 1;
        }
        tokens.push(&raw[start..i]);
    }
    tokens
}

/// Parse a raw search query into structured filters + remaining free text.
/// Unknown prefixes (e.g. `TODO:fix`) are preserved as free text.
pub fn parse_query(raw: &str) -> ParsedQuery {
    let mut out = ParsedQuery::default();
    let mut text_parts = Vec::new();

    for tok in tokenize_preserving_quotes(raw) {
        let Some(colon) = tok.find(':') else {
            text_parts.push(tok);
            continue;
        };
        if colon == 0 || colon == tok.len() - 1 {
            text_parts.push(tok);
            continue;
        }
        let key = tok[..colon].to_ascii_lowercase();
        let value_raw = unquote(&tok[colon + 1..]);
        if value_raw.is_empty() {
            text_parts.push(tok);
            continue;
        }

        match key.as_str() {
            "kind" => {
                if let Some(k) = parse_qualified_kind(value_raw) {
                    out.kinds.push(k);
                } else {
                    text_parts.push(tok);
                }
            }
            "lang" | "language" => {
                if let Some(lang) = normalize_language(value_raw) {
                    out.languages.push(lang.to_owned());
                } else {
                    text_parts.push(tok);
                }
            }
            "path" => out.path_filters.push(value_raw.to_owned()),
            "name" => out.name_filters.push(value_raw.to_owned()),
            _ => text_parts.push(tok),
        }
    }

    out.text = text_parts.join(" ");
    out
}
