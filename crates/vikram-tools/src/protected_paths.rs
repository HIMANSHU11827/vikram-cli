//! Canonical protected-path policy shared by filesystem and shell tools.

use std::path::Path;

const PROTECTED_ENV_FILE: &str = ".env";
const PROTECTED_ENV_FILE_PREFIX: &str = ".env.";

const PROTECTED_GIT_HOOKS: &str = ".git/hooks";
const PROTECTED_GIT_CONFIG: &str = ".git/config";
const PROTECTED_GIT_CONFIG_WORKTREE: &str = ".git/config.worktree";
const PROTECTED_SSH: &str = ".ssh";
const PROTECTED_AWS: &str = ".aws";
const PROTECTED_GNUPG: &str = ".gnupg";
const PROTECTED_KUBE: &str = ".kube";
const PROTECTED_VIKRAM: &str = ".vikram";

/// Protected path patterns retained for compatibility with existing callers.
pub const PROTECTED_SUBPATHS: &[&str] = &[
    PROTECTED_GIT_HOOKS,
    PROTECTED_GIT_CONFIG,
    PROTECTED_GIT_CONFIG_WORKTREE,
    PROTECTED_SSH,
    PROTECTED_AWS,
    PROTECTED_GNUPG,
    PROTECTED_KUBE,
    PROTECTED_VIKRAM,
];

#[derive(Clone, Copy)]
enum ProtectedRule {
    EnvFile,
    EnvFilePrefix,
    Path(&'static str),
}

const PROTECTED_RULES: &[ProtectedRule] = &[
    ProtectedRule::EnvFile,
    ProtectedRule::EnvFilePrefix,
    ProtectedRule::Path(PROTECTED_GIT_HOOKS),
    ProtectedRule::Path(PROTECTED_GIT_CONFIG),
    ProtectedRule::Path(PROTECTED_GIT_CONFIG_WORKTREE),
    ProtectedRule::Path(PROTECTED_SSH),
    ProtectedRule::Path(PROTECTED_AWS),
    ProtectedRule::Path(PROTECTED_GNUPG),
    ProtectedRule::Path(PROTECTED_KUBE),
    ProtectedRule::Path(PROTECTED_VIKRAM),
];

/// Returns `true` if `path` contains `.env`, `.env.*`, or any protected subpath.
pub fn is_protected_path(path: &Path) -> bool {
    has_protected_subpath(&path.to_string_lossy())
}

pub(crate) fn has_protected_subpath(token: &str) -> bool {
    let normalized = token.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();

    for part in &parts {
        if PROTECTED_RULES.iter().any(|rule| match rule {
            ProtectedRule::EnvFile => *part == PROTECTED_ENV_FILE,
            ProtectedRule::EnvFilePrefix => part.starts_with(PROTECTED_ENV_FILE_PREFIX),
            ProtectedRule::Path(_) => false,
        }) {
            return true;
        }
        // Glob components that can match protected names are treated as protected.
        // We only apply this to dot-prefixed or dot-hiding glob forms to avoid
        // false positives on broad wildcards like `*` / `*.rs` while still
        // catching `.env*`, `.e?v`, `[.]env`, `.?env`, `.git/hook*`, etc.
        if has_glob_meta(part)
            && (part.starts_with('.')
                || part.starts_with('[')
                || part.starts_with('?')
                || part.starts_with("\\."))
            && (shell_glob_matches(part, PROTECTED_ENV_FILE)
                || protected_dir_names().any(|name| shell_glob_matches(part, name)))
        {
            return true;
        }
    }

    for protected in PROTECTED_RULES.iter().filter_map(|rule| match rule {
        ProtectedRule::Path(path) => Some(*path),
        _ => None,
    }) {
        let prot_parts: Vec<&str> = protected.split('/').collect();
        if parts.len() >= prot_parts.len()
            && parts.windows(prot_parts.len()).any(|w| {
                w.iter()
                    .zip(prot_parts.iter())
                    .all(|(part, prot)| component_matches_pattern(part, prot))
            })
        {
            return true;
        }
    }

    false
}

fn protected_dir_names() -> impl Iterator<Item = &'static str> {
    PROTECTED_RULES.iter().filter_map(|rule| match rule {
        ProtectedRule::Path(path) => path.split('/').next(),
        _ => None,
    })
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

fn shell_glob_matches(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    glob_match_from(&pat, 0, &txt, 0)
}

fn glob_match_from(pat: &[char], pi: usize, txt: &[char], ti: usize) -> bool {
    if pi == pat.len() {
        return ti == txt.len();
    }
    match pat[pi] {
        '*' => {
            let mut next = pi + 1;
            while next < pat.len() && pat[next] == '*' {
                next += 1;
            }
            if next == pat.len() {
                return true;
            }
            (ti..=txt.len()).any(|k| glob_match_from(pat, next, txt, k))
        }
        '?' => ti < txt.len() && glob_match_from(pat, pi + 1, txt, ti + 1),
        '[' => match parse_glob_class(pat, pi) {
            Some((end, matched)) => {
                ti < txt.len() && matched(txt[ti]) && glob_match_from(pat, end, txt, ti + 1)
            }
            None => ti < txt.len() && txt[ti] == '[' && glob_match_from(pat, pi + 1, txt, ti + 1),
        },
        c => ti < txt.len() && txt[ti] == c && glob_match_from(pat, pi + 1, txt, ti + 1),
    }
}

type GlobClassMatcher = Box<dyn Fn(char) -> bool>;

fn parse_glob_class(pat: &[char], start: usize) -> Option<(usize, GlobClassMatcher)> {
    let mut i = start + 1;
    let mut negate = false;
    if i < pat.len() && (pat[i] == '!' || pat[i] == '^') {
        negate = true;
        i += 1;
    }
    let class_start = i;
    let mut ranges: Vec<(char, char)> = Vec::new();
    let mut literals: Vec<char> = Vec::new();
    if i < pat.len() && pat[i] == ']' {
        literals.push(']');
        i += 1;
    }
    while i < pat.len() && pat[i] != ']' {
        if i + 2 < pat.len() && pat[i + 1] == '-' && pat[i + 2] != ']' {
            ranges.push((pat[i], pat[i + 2]));
            i += 3;
        } else {
            literals.push(pat[i]);
            i += 1;
        }
    }
    if i >= pat.len() || i == class_start {
        return None;
    }
    let end = i + 1;
    Some((
        end,
        Box::new(move |c: char| {
            let hit = literals.contains(&c) || ranges.iter().any(|(a, b)| c >= *a && c <= *b);
            hit != negate
        }),
    ))
}

fn component_matches_pattern(pattern: &str, candidate: &str) -> bool {
    if has_glob_meta(pattern) {
        shell_glob_matches(pattern, candidate)
    } else {
        pattern == candidate
    }
}

#[cfg(test)]
pub(crate) fn protected_path_cases() -> &'static [(&'static str, bool)] {
    &[
        (".env", true),
        (".env.local", true),
        ("config/.env", true),
        ("config/.env.production", true),
        (".git", false),
        (".git/hooks", true),
        (".git/hooks/pre-commit", true),
        (".git/config", true),
        (".git/config.worktree", true),
        (".ssh", true),
        (".ssh/id_rsa", true),
        (".aws", true),
        (".aws/credentials", true),
        (".gnupg", true),
        (".gnupg/secring.gpg", true),
        (".kube", true),
        (".kube/config", true),
        (".vikram", true),
        (".vikram/state.json", true),
        ("src/.env.example", true),
        ("project/.ssh/config", true),
        (".env*", true),
        (".e?v", true),
        ("[.]env", true),
        (".?env", false),
        ("?env", true),
        (".git/hook*", true),
        ("*.rs", false),
        (".gitignore", false),
        (".environment", false),
        ("src/main.rs", false),
        (".github/workflows", false),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn canonical_service_exposes_protected_path_predicate() {
        assert!(is_protected_path(Path::new(".env")));
        assert!(!is_protected_path(Path::new("src/main.rs")));
    }

    #[test]
    fn protected_subpath_rule_list_is_pinned() {
        assert_eq!(
            PROTECTED_SUBPATHS,
            &[
                ".git/hooks",
                ".git/config",
                ".git/config.worktree",
                ".ssh",
                ".aws",
                ".gnupg",
                ".kube",
                ".vikram",
            ]
        );
    }

    #[test]
    fn canonical_service_preserves_pinned_protected_path_semantics() {
        for (path, expected) in protected_path_cases() {
            assert_eq!(
                is_protected_path(Path::new(path)),
                *expected,
                "protected path case {path:?}"
            );
        }
    }
}
