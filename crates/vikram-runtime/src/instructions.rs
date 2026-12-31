//! Configured instruction sources: `instructions` entries from the layered config.
//!
//! Entries are local paths/globs (with `~/` expansion) or HTTP(S) URLs. Failures are never fatal:
//! missing or unreadable sources are logged and skipped, and an unreachable URL falls back to its
//! last good cached copy when one exists.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use regex::Regex;

use crate::config::Config;
use crate::error::RuntimeError;

/// One loaded configured instruction source.
///
/// `source` is the stable label: the canonical path for local files or the URL itself. Local
/// content is bounded per file to [`MAX_LOCAL_INSTRUCTION_BYTES`], URL content per fetch to
/// [`MAX_URL_INSTRUCTION_BYTES`], and the returned list to [`MAX_CONFIGURED_INSTRUCTION_BYTES`]
/// total bytes (crossing entries are truncated on a character boundary). Callers with their own
/// tighter prompt budget (for example `ContextLoader`'s `MAX_INSTRUCTION_BYTES`) should bound it
/// further.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfiguredInstruction {
    pub source: String,
    pub content: String,
}

/// Maximum bytes read from one local instruction file (matches OpenCode's 512 KiB limit).
pub const MAX_LOCAL_INSTRUCTION_BYTES: usize = 512 * 1024;

/// Maximum bytes fetched from one instruction URL.
pub const MAX_URL_INSTRUCTION_BYTES: usize = 2 * 1024 * 1024;

/// Maximum total bytes returned by a configured instruction load.
pub const MAX_CONFIGURED_INSTRUCTION_BYTES: usize = 2 * 1024 * 1024;

/// Timeout applied to each configured instruction URL fetch.
pub const INSTRUCTION_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of files a single directory/glob source may contribute.
const MAX_INSTRUCTION_FILES: usize = 2_048;

/// Load configured instructions for `workspace_root` from its layered config.
///
/// Config load failures are logged and yield an empty list. URL sources are fetched with a 5s
/// timeout and fall back to the last good copy under `$VIKRAM_HOME/cache/instructions`.
pub fn load_configured_instructions(workspace_root: &Path) -> Vec<ConfiguredInstruction> {
    let vikram_home = crate::config::vikram_home();
    load_configured_instructions_from_config_result(
        Config::load_in_workspace(workspace_root),
        workspace_root,
        &vikram_home,
    )
}

/// Load configured instructions from an already-resolved [`Config`].
///
/// `vikram_home` is the Vikram state root (where `cache/instructions` is written). `~/` expands
/// against the process user home.
pub fn load_configured_instructions_for(
    workspace_root: &Path,
    config: &Config,
    vikram_home: &Path,
) -> Vec<ConfiguredInstruction> {
    let home = user_home_dir();
    load_configured_instructions_from_sources(
        workspace_root,
        &config.instructions,
        home.as_deref(),
        vikram_home,
    )
}

/// Load configured instructions from explicit source strings.
///
/// This is the hermetic entry point for tests and callers that already know the source list and
/// user home (used for `~/` expansion).
pub fn load_configured_instructions_from_sources(
    workspace_root: &Path,
    sources: &[String],
    home_dir: Option<&Path>,
    vikram_home: &Path,
) -> Vec<ConfiguredInstruction> {
    resolve_configured_instructions(workspace_root, sources, home_dir, &mut |url| {
        fetch_url_instruction(url, vikram_home)
    })
}

fn load_configured_instructions_from_config_result(
    result: Result<Config, RuntimeError>,
    workspace_root: &Path,
    vikram_home: &Path,
) -> Vec<ConfiguredInstruction> {
    match result {
        Ok(config) => load_configured_instructions_for(workspace_root, &config, vikram_home),
        Err(err) => {
            eprintln!("vikram: configured instructions skipped: could not load config: {err}");
            Vec::new()
        }
    }
}

/// Resolve sources in config order. `fetch` supplies URL content and may itself apply caching;
/// the default implementation fetches over HTTP(S) with a disk cache.
pub(crate) fn resolve_configured_instructions(
    workspace_root: &Path,
    sources: &[String],
    home_dir: Option<&Path>,
    fetch: &mut dyn FnMut(&str) -> Option<String>,
) -> Vec<ConfiguredInstruction> {
    let workspace_abs = absolute_workspace(workspace_root);
    let workspace_canon = fs::canonicalize(&workspace_abs).ok();
    let mut seen_sources: HashSet<String> = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    let mut total_bytes = 0usize;

    for raw in sources {
        let source = raw.trim();
        if source.is_empty() || !seen_sources.insert(source.to_owned()) {
            continue;
        }
        if is_http_url(source) {
            if let Some(content) = fetch(source) {
                push_bounded(&mut out, source.to_owned(), content, &mut total_bytes);
            }
            continue;
        }
        if looks_like_url(source) {
            eprintln!(
                "vikram: configured instruction {source} skipped: only http/https URLs are supported"
            );
            continue;
        }
        let (path, relative) = match expand_local_source(source, &workspace_abs, home_dir) {
            Ok(expanded) => expanded,
            Err(reason) => {
                eprintln!("vikram: configured instruction {source} skipped: {reason}");
                continue;
            }
        };
        let pattern = path.to_string_lossy();
        let matches = if has_glob_meta(&pattern) {
            resolve_glob(&path, relative, workspace_canon.as_deref())
        } else {
            resolve_literal(&path, relative, workspace_canon.as_deref(), source)
        };
        for matched in matches {
            let identity = fs::canonicalize(&matched).unwrap_or_else(|_| matched.clone());
            if !seen_paths.insert(identity.clone()) {
                continue;
            }
            if let Some(content) = read_local_source(&matched, &identity, source) {
                push_bounded(
                    &mut out,
                    identity.display().to_string(),
                    content,
                    &mut total_bytes,
                );
            }
        }
    }
    out
}

fn push_bounded(
    out: &mut Vec<ConfiguredInstruction>,
    source: String,
    content: String,
    total_bytes: &mut usize,
) {
    if content.trim().is_empty() {
        return;
    }
    let remaining = MAX_CONFIGURED_INSTRUCTION_BYTES.saturating_sub(*total_bytes);
    if remaining == 0 {
        eprintln!("vikram: configured instruction {source} skipped: total instruction cap reached");
        return;
    }
    let content = if content.len() > remaining {
        let mut end = remaining;
        while end > 0 && !content.is_char_boundary(end) {
            end -= 1;
        }
        content[..end].to_owned()
    } else {
        content
    };
    if content.trim().is_empty() {
        return;
    }
    *total_bytes += content.len();
    out.push(ConfiguredInstruction { source, content });
}

fn expand_local_source(
    source: &str,
    workspace_abs: &Path,
    home_dir: Option<&Path>,
) -> Result<(PathBuf, bool), String> {
    if source == "~" || source.starts_with("~/") {
        let home = home_dir
            .filter(|home| !home.as_os_str().is_empty())
            .ok_or_else(|| "home directory is unavailable for ~/ expansion".to_owned())?;
        let rest = source.strip_prefix("~/").unwrap_or("");
        return Ok((home.join(rest), false));
    }
    let path = Path::new(source);
    if path.is_absolute() {
        return Ok((path.to_path_buf(), false));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("relative path may not escape the workspace".to_owned());
    }
    Ok((workspace_abs.join(path), true))
}

fn absolute_workspace(workspace: &Path) -> PathBuf {
    if workspace.is_absolute() {
        return workspace.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(workspace))
        .unwrap_or_else(|_| workspace.to_path_buf())
}

fn has_glob_meta(value: &str) -> bool {
    value.contains('*') || value.contains('?') || value.contains('[')
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn is_http_url(source: &str) -> bool {
    reqwest::Url::parse(source)
        .ok()
        .is_some_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

fn looks_like_url(source: &str) -> bool {
    source.contains("://")
}

fn allowed_relative(path: &Path, relative: bool, workspace_canon: Option<&Path>) -> bool {
    if !relative {
        return true;
    }
    let Some(workspace) = workspace_canon else {
        return true;
    };
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical.starts_with(workspace)
}

fn resolve_literal(
    path: &Path,
    relative: bool,
    workspace_canon: Option<&Path>,
    source: &str,
) -> Vec<PathBuf> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) => {
            eprintln!("vikram: configured instruction {source} skipped: {err}");
            return Vec::new();
        }
    };
    if metadata.is_dir() {
        let mut files = Vec::new();
        collect_regular_files(path, &mut files);
        files.retain(|file| allowed_relative(file, relative, workspace_canon));
        files.sort_by(|left, right| left.to_string_lossy().cmp(&right.to_string_lossy()));
        files.truncate(MAX_INSTRUCTION_FILES);
        if files.is_empty() {
            eprintln!("vikram: configured instruction {source} matched no regular files");
        }
        return files;
    }
    if metadata.is_file() {
        if !allowed_relative(path, relative, workspace_canon) {
            eprintln!(
                "vikram: configured instruction {source} skipped: resolves outside the workspace"
            );
            return Vec::new();
        }
        return vec![path.to_path_buf()];
    }
    eprintln!("vikram: configured instruction {source} skipped: not a regular file or directory");
    Vec::new()
}

fn resolve_glob(pattern: &Path, relative: bool, workspace_canon: Option<&Path>) -> Vec<PathBuf> {
    let pattern_str = pattern.to_string_lossy().replace('\\', "/");
    let is_abs = pattern.is_absolute();
    let components: Vec<String> = pattern_str
        .split('/')
        .filter(|component| !component.is_empty())
        .map(str::to_owned)
        .collect();
    let Some(wildcard_index) = components
        .iter()
        .position(|component| has_glob_meta(component))
    else {
        return Vec::new();
    };
    let mut base = if is_abs {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    };
    for component in &components[..wildcard_index] {
        base.push(component);
    }
    let remainder = components[wildcard_index..].join("/");
    let Some(regex) = glob_to_regex(&remainder) else {
        eprintln!("vikram: configured instruction glob {pattern_str} skipped: invalid pattern");
        return Vec::new();
    };
    if !base.is_dir() {
        eprintln!(
            "vikram: configured instruction glob {pattern_str} matched no files: {} is not a directory",
            base.display()
        );
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_regular_files(&base, &mut files);
    let mut matched = Vec::new();
    for file in files {
        let Ok(rel) = file.strip_prefix(&base) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if regex.is_match(&rel) && allowed_relative(&file, relative, workspace_canon) {
            matched.push(file);
        }
    }
    matched.sort_by(|left, right| left.to_string_lossy().cmp(&right.to_string_lossy()));
    matched.truncate(MAX_INSTRUCTION_FILES);
    if matched.is_empty() {
        eprintln!("vikram: configured instruction glob {pattern_str} matched no files");
    }
    matched
}

fn collect_regular_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if out.len() >= MAX_INSTRUCTION_FILES {
            return;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if entry.file_name() == ".git" {
                continue;
            }
            collect_regular_files(&path, out);
        } else if file_type.is_file()
            || (file_type.is_symlink()
                && fs::metadata(&path)
                    .map(|meta| meta.is_file())
                    .unwrap_or(false))
        {
            out.push(path);
        }
    }
}

fn glob_to_regex(pattern: &str) -> Option<Regex> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("^");
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                if index + 1 < chars.len() && chars[index + 1] == '*' {
                    index += 2;
                    while index < chars.len() && chars[index] == '*' {
                        index += 1;
                    }
                    if index < chars.len() && chars[index] == '/' {
                        out.push_str("(?:.*/)?");
                        index += 1;
                    } else {
                        out.push_str(".*");
                    }
                    continue;
                }
                out.push_str("[^/]*");
            }
            '?' => out.push_str("[^/]"),
            '[' => {
                let mut end = index + 1;
                if end < chars.len() && (chars[end] == '!' || chars[end] == '^') {
                    end += 1;
                }
                if end < chars.len() && chars[end] == ']' {
                    end += 1;
                }
                while end < chars.len() && chars[end] != ']' {
                    end += 1;
                }
                if end >= chars.len() {
                    out.push_str("\\[");
                } else {
                    out.push('[');
                    for (offset, ch) in chars[index + 1..end].iter().enumerate() {
                        let ch = *ch;
                        if offset == 0 && ch == '!' {
                            out.push('^');
                        } else if matches!(ch, '\\' | '[' | ']') {
                            out.push('\\');
                            out.push(ch);
                        } else {
                            out.push(ch);
                        }
                    }
                    out.push(']');
                    index = end;
                }
            }
            ch => {
                if matches!(
                    ch,
                    '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '\\'
                ) {
                    out.push('\\');
                }
                out.push(ch);
            }
        }
        index += 1;
    }
    out.push('$');
    Regex::new(&out).ok()
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn read_local_source(path: &Path, display_path: &Path, source: &str) -> Option<String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) => {
            eprintln!("vikram: configured instruction {source} skipped: {err}");
            return None;
        }
    };
    if !metadata.is_file() {
        eprintln!(
            "vikram: configured instruction {source} skipped: {} is not a regular file",
            path.display()
        );
        return None;
    }
    if metadata.len() > MAX_LOCAL_INSTRUCTION_BYTES as u64 {
        eprintln!(
            "vikram: configured instruction {source} skipped: {} is {} bytes (limit {MAX_LOCAL_INSTRUCTION_BYTES})",
            path.display(),
            metadata.len()
        );
        return None;
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!(
                "vikram: configured instruction {source} skipped: cannot read {}: {err}",
                path.display()
            );
            return None;
        }
    };
    if bytes.len() > MAX_LOCAL_INSTRUCTION_BYTES {
        eprintln!(
            "vikram: configured instruction {source} skipped: {} exceeds {MAX_LOCAL_INSTRUCTION_BYTES} bytes",
            path.display()
        );
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = strip_bom(&text).to_owned();
    if text.trim().is_empty() {
        return None;
    }
    let _ = display_path;
    Some(text)
}

fn content_hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub(crate) fn content_hash(content: &str) -> u64 {
    content_hash_bytes(content.as_bytes())
}

fn cache_file_name(url: &str) -> String {
    format!("{:016x}.md", content_hash_bytes(url.as_bytes()))
}

pub(crate) fn instruction_url_cache_path(vikram_home: &Path, url: &str) -> PathBuf {
    vikram_home
        .join("cache")
        .join("instructions")
        .join(cache_file_name(url))
}

pub(crate) fn fetch_url_instruction(url: &str, vikram_home: &Path) -> Option<String> {
    let cache_dir = vikram_home.join("cache").join("instructions");
    fetch_url_with_timeout(url, &cache_dir, INSTRUCTION_FETCH_TIMEOUT)
}

fn fetch_url_with_timeout(url: &str, cache_dir: &Path, timeout: Duration) -> Option<String> {
    let cache_path = cache_dir.join(cache_file_name(url));
    match fetch_http(url, timeout) {
        Ok(content) => {
            if let Err(err) = write_cache_atomic(&cache_path, content.as_bytes()) {
                eprintln!("vikram: could not cache configured instruction {url}: {err}");
            }
            Some(content)
        }
        Err(err) => {
            eprintln!("vikram: failed to fetch configured instruction {url}: {err}");
            match read_cached_source(&cache_path) {
                Some(content) => Some(content),
                None => {
                    eprintln!("vikram: configured instruction {url} skipped: no cached copy");
                    None
                }
            }
        }
    }
}

fn fetch_http(url: &str, timeout: Duration) -> Result<String, String> {
    if !is_http_url(url) {
        return Err("only http and https URLs are supported".to_owned());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(5))
        .use_preconfigured_tls(crate::tls_config())
        .user_agent(format!("vikram/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| err.to_string())?;
    let mut response = client.get(url).send().map_err(|err| err.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    if let Some(length) = response.content_length()
        && length > MAX_URL_INSTRUCTION_BYTES as u64
    {
        return Err(format!(
            "response is {length} bytes (limit {MAX_URL_INSTRUCTION_BYTES})"
        ));
    }
    let limit = (MAX_URL_INSTRUCTION_BYTES as u64) + 1;
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    if bytes.len() > MAX_URL_INSTRUCTION_BYTES {
        return Err(format!(
            "response exceeds {MAX_URL_INSTRUCTION_BYTES} bytes"
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = strip_bom(&text).to_owned();
    if text.trim().is_empty() {
        return Err("response body is empty".to_owned());
    }
    Ok(text)
}

fn read_cached_source(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_URL_INSTRUCTION_BYTES as u64 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.len() > MAX_URL_INSTRUCTION_BYTES {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = strip_bom(&text).to_owned();
    (!text.trim().is_empty()).then_some(text)
}

fn write_cache_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp_name = format!(
        ".tmp-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    );
    let temp = path.with_file_name(temp_name);
    fs::write(&temp, bytes)?;
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(first) => {
            let _ = fs::remove_file(path);
            match fs::rename(&temp, path) {
                Ok(()) => Ok(()),
                Err(second) => {
                    let _ = fs::remove_file(&temp);
                    Err(if first.kind() == second.kind() {
                        second
                    } else {
                        second
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn sources(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn literal_files_are_ordered_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let home = dir.path().join("vikram-home");
        write(&workspace.join("a.md"), "alpha rule\n");
        write(&workspace.join("b.md"), "beta rule\n");

        let loaded = load_configured_instructions_from_sources(
            &workspace,
            &sources(&["b.md", "a.md", "b.md", "./a.md", " "]),
            None,
            &home,
        );

        assert_eq!(loaded.len(), 2, "{loaded:?}");
        assert!(loaded[0].source.ends_with("b.md"), "{:?}", loaded[0]);
        assert_eq!(loaded[0].content, "beta rule\n");
        assert!(loaded[1].source.ends_with("a.md"), "{:?}", loaded[1]);
        assert_eq!(loaded[1].content, "alpha rule\n");
    }

    #[test]
    fn home_absolute_and_relative_paths_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let home_dir = dir.path().join("user-home");
        let vikram_home = dir.path().join("vikram-home");
        write(&workspace.join("relative.md"), "relative rule\n");
        write(&home_dir.join("notes/home.md"), "home rule\n");
        let absolute = dir.path().join("outside/absolute.md");
        write(&absolute, "absolute rule\n");

        let loaded = load_configured_instructions_from_sources(
            &workspace,
            &sources(&["relative.md", "~/notes/home.md", absolute.to_str().unwrap()]),
            Some(&home_dir),
            &vikram_home,
        );

        let joined: Vec<&str> = loaded.iter().map(|item| item.content.trim()).collect();
        assert_eq!(joined, vec!["relative rule", "home rule", "absolute rule"]);
    }

    #[test]
    fn globs_are_sorted_and_directory_sources_recurse() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let home = dir.path().join("vikram-home");
        write(&workspace.join("root.md"), "root rule\n");
        write(&workspace.join("docs/z.md"), "z rule\n");
        write(&workspace.join("docs/a.md"), "a rule\n");
        write(&workspace.join("docs/sub/b.md"), "b rule\n");

        let globbed = load_configured_instructions_from_sources(
            &workspace,
            &sources(&["docs/**/*.md"]),
            None,
            &home,
        );
        let labels: Vec<&str> = globbed.iter().map(|item| item.source.as_str()).collect();
        assert_eq!(labels.len(), 3, "{labels:?}");
        assert!(labels[0].ends_with("docs/a.md"), "{labels:?}");
        assert!(labels[1].ends_with("docs/sub/b.md"), "{labels:?}");
        assert!(labels[2].ends_with("docs/z.md"), "{labels:?}");

        let top_level =
            load_configured_instructions_from_sources(&workspace, &sources(&["*.md"]), None, &home);
        assert_eq!(top_level.len(), 1, "{top_level:?}");
        assert!(top_level[0].source.ends_with("root.md"));

        let directory =
            load_configured_instructions_from_sources(&workspace, &sources(&["docs"]), None, &home);
        assert_eq!(directory.len(), 3, "{directory:?}");
        assert!(directory[0].source.ends_with("docs/a.md"));
        assert!(directory[1].source.ends_with("docs/sub/b.md"));
        assert!(directory[2].source.ends_with("docs/z.md"));
    }

    #[test]
    fn missing_escaping_and_oversized_sources_are_nonfatal() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let home = dir.path().join("vikram-home");
        write(&workspace.join("good.md"), "good rule\n");
        write(&dir.path().join("outside.md"), "outside rule\n");
        write(
            &workspace.join("huge.md"),
            &"x".repeat(MAX_LOCAL_INSTRUCTION_BYTES + 10),
        );

        let loaded = load_configured_instructions_from_sources(
            &workspace,
            &sources(&[
                "missing.md",
                "../outside.md",
                "docs/**/*.md",
                "huge.md",
                "ftp://example.com/instructions.md",
                "good.md",
            ]),
            None,
            &home,
        );

        assert_eq!(loaded.len(), 1, "{loaded:?}");
        assert!(loaded[0].source.ends_with("good.md"));
        assert_eq!(loaded[0].content, "good rule\n");
    }

    #[test]
    fn config_load_failure_yields_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        let err = RuntimeError::Config {
            path: dir.path().join("bad.json"),
            reason: "invalid json".to_owned(),
        };
        let loaded = load_configured_instructions_from_config_result(
            Err(err),
            dir.path(),
            &dir.path().join("home"),
        );
        assert!(loaded.is_empty());
    }

    #[test]
    fn configured_entries_are_truncated_at_the_total_cap() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let home = dir.path().join("vikram-home");
        write(
            &workspace.join("first.md"),
            &"a".repeat(MAX_LOCAL_INSTRUCTION_BYTES),
        );
        for index in 0..8 {
            write(
                &workspace.join(format!("more-{index}.md")),
                &"b".repeat(MAX_LOCAL_INSTRUCTION_BYTES),
            );
        }
        let mut all = vec!["first.md".to_owned()];
        for index in 0..8 {
            all.push(format!("more-{index}.md"));
        }

        let loaded = load_configured_instructions_from_sources(&workspace, &all, None, &home);
        let total: usize = loaded.iter().map(|item| item.content.len()).sum();
        assert_eq!(total, MAX_CONFIGURED_INSTRUCTION_BYTES);
        assert!(loaded.len() < all.len());
    }

    fn spawn_server(response: &'static [u8]) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(response);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/instructions.md"), handle)
    }

    #[test]
    fn url_fetch_writes_cache_and_falls_back_to_last_good_copy() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let (url, handle) = spawn_server(
            b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nremote rule\n",
        );

        let first = fetch_url_with_timeout(&url, &cache_dir, Duration::from_secs(2));
        handle.join().unwrap();
        assert_eq!(first.as_deref(), Some("remote rule\n"));
        assert!(cache_dir.join(cache_file_name(&url)).is_file());

        let second = fetch_url_with_timeout(&url, &cache_dir, Duration::from_millis(500));
        assert_eq!(
            second.as_deref(),
            Some("remote rule\n"),
            "an unreachable URL keeps its last good cached copy"
        );
    }

    #[test]
    fn url_fetch_without_cache_fails_nonfatally() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let url = "http://127.0.0.1:1/never-listening.md";
        let loaded = fetch_url_with_timeout(url, &cache_dir, Duration::from_millis(200));
        assert!(loaded.is_none());
    }

    #[test]
    fn url_fetch_times_out_and_ignores_unsupported_schemes() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        let url = format!("http://{addr}/slow.md");
        let started = std::time::Instant::now();
        let fetched = fetch_url_with_timeout(&url, &cache_dir, Duration::from_millis(80));
        assert!(fetched.is_none(), "slow fetch times out");
        assert!(started.elapsed() < Duration::from_millis(280));
        handle.join().unwrap();

        assert!(!is_http_url("ftp://example.com/x.md"));
        assert!(!is_http_url("file:///tmp/x.md"));
        assert!(is_http_url("https://example.com/x.md"));
    }
}
