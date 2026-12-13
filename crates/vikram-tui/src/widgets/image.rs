//! Image blocks in the transcript.
//!
//! A terminal has no general way to paint arbitrary image bytes — kitty, iTerm2 and sixel each
//! speak their own protocol and none is negotiated here — so the transcript is honest about what
//! it holds: inline data is cached under `$VIKRAM_HOME/cache/images/` and the line names the
//! file, and a URL is named as a link. Nothing claims pixels that were not drawn.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use ratatui::text::Line;
use vikram_contracts::ImageSource;

use crate::theme::Theme;
use crate::widgets::indent;

/// Decoded bytes larger than this are reported but not written to the cache.
const MAX_CACHED_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_LABEL_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LabelCacheKey {
    home: PathBuf,
    media_type: String,
    data_len: usize,
    data_hash: u64,
}

#[derive(Default)]
struct LabelCache {
    tick: u64,
    entries: HashMap<LabelCacheKey, (String, u64)>,
}

impl LabelCache {
    fn get(&mut self, key: &LabelCacheKey) -> Option<String> {
        let tick = self.tick.wrapping_add(1);
        self.tick = tick;
        let entry = self.entries.get_mut(key)?;
        entry.1 = tick;
        Some(entry.0.clone())
    }

    fn insert(&mut self, key: LabelCacheKey, label: String, capacity: usize) {
        let capacity = capacity.max(1);
        if self.entries.len() >= capacity
            && !self.entries.contains_key(&key)
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        let tick = self.tick.wrapping_add(1);
        self.tick = tick;
        self.entries.insert(key, (label, tick));
    }
}

fn label_cache() -> &'static Mutex<LabelCache> {
    static CACHE: OnceLock<Mutex<LabelCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LabelCache::default()))
}

#[cfg(test)]
static DECODE_COUNT: AtomicUsize = AtomicUsize::new(0);

fn fast_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// One transcript row for an image block: `[image: …]` in the muted style every other
/// non-speaking row uses.
pub fn line(source: &ImageSource, theme: &Theme) -> Line<'static> {
    Line::styled(
        format!(
            "{}[image: {}]",
            indent::row_prefix(indent::TURN),
            label(source)
        ),
        theme.muted(),
    )
}

/// The text inside the brackets. For `Data` it is `media_type · size → path` when the bytes were
/// cached, and says plainly when they were not; for `Url` it is the file name plus `linked image`,
/// because the bytes were never fetched.
pub fn label(source: &ImageSource) -> String {
    match source {
        ImageSource::Url { url } => match url_file_name(url) {
            Some(name) => format!("{name} · linked image"),
            None => "linked image".to_owned(),
        },
        ImageSource::Data { media_type, data } => {
            let home = vikram_runtime::config::vikram_home();
            let key = LabelCacheKey {
                home: home.clone(),
                media_type: media_type.clone(),
                data_len: data.len(),
                data_hash: fast_hash(data.as_bytes()),
            };
            {
                let mut cache = label_cache().lock().unwrap_or_else(|err| err.into_inner());
                if let Some(cached) = cache.get(&key) {
                    return cached;
                }
            }
            let rendered = compute_data_label(&home, media_type, data);
            let mut cache = label_cache().lock().unwrap_or_else(|err| err.into_inner());
            cache.insert(key, rendered.clone(), MAX_LABEL_CACHE_ENTRIES);
            rendered
        }
    }
}

fn compute_data_label(home: &Path, media_type: &str, data: &str) -> String {
    compute_data_label_with_limit(home, media_type, data, MAX_CACHED_IMAGE_BYTES)
}

fn compute_data_label_with_limit(
    home: &Path,
    media_type: &str,
    data: &str,
    max_bytes: usize,
) -> String {
    let encoded = data
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .count();
    // Padding can account for two of the three-quarter estimate, so reject only when even the
    // smallest valid decode is over the limit; the exact size check below still catches the rest.
    if encoded.saturating_mul(3) / 4 > max_bytes.saturating_add(2) {
        return format!("{media_type} · too large to cache");
    }
    let Some(bytes) = base64_decode(data) else {
        return format!("{media_type} · unreadable data");
    };
    let size = bytes.len();
    if size > max_bytes {
        return format!("{media_type} · {} · too large to cache", size_bytes(size));
    }
    match cache_artifact(home, media_type, data, &bytes) {
        Some(path) => format!("{media_type} · {} → {}", size_bytes(size), path.display()),
        None => format!("{media_type} · {} · not cached", size_bytes(size)),
    }
}

fn url_file_name(url: &str) -> Option<&str> {
    let path = url.split(['?', '#']).next().unwrap_or("");
    path.rsplit('/').next().filter(|part| !part.is_empty())
}

fn size_bytes(bytes: usize) -> String {
    const KIB: f64 = 1024.0;
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let kib = bytes as f64 / KIB;
    if kib < 1024.0 {
        return format!("{kib:.1}KiB");
    }
    format!("{:.1}MiB", kib / 1024.0)
}

/// Write the decoded bytes to `$VIKRAM_HOME/cache/images/<hash>.<ext>` and return the path.
/// The name is content-addressed, so repeat renders of the same block are a no-op.
fn cache_artifact(home: &Path, media_type: &str, data: &str, bytes: &[u8]) -> Option<PathBuf> {
    let dir = home.join("cache").join("images");
    let mut hash = fnv1a(media_type.as_bytes());
    hash = fnv1a_continue(hash, data.as_bytes());
    let path = dir.join(format!("{hash:016x}.{}", extension(media_type)));
    if !path.exists() {
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(&path, bytes).ok()?;
    }
    Some(path)
}

fn extension(media_type: &str) -> String {
    let suffix = media_type
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split(['+', ';'])
        .next()
        .unwrap_or("");
    let clean: String = suffix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    if clean.is_empty() {
        "img".to_owned()
    } else {
        clean
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    fnv1a_continue(0xcbf29ce484222325, bytes)
}

fn fnv1a_continue(mut hash: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    #[cfg(test)]
    DECODE_COUNT.fetch_add(1, Ordering::Relaxed);
    const TABLE: [i8; 256] = build_table();
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut padding = 0usize;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        let value = TABLE[byte as usize];
        if value < 0 {
            if byte == b'=' {
                padding += 1;
                continue;
            }
            return None;
        }
        if padding > 0 {
            return None;
        }
        acc = (acc << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if padding > 2 || bits >= 6 {
        return None;
    }
    Some(out)
}

/// Serializes tests that point `VIKRAM_HOME` at a tempdir; the env var is process-global.
#[cfg(test)]
pub(crate) static HOME_LOCK: Mutex<()> = Mutex::new(());

const fn build_table() -> [i8; 256] {
    let mut table = [-1i8; 256];
    let mut i = 0usize;
    while i < 26 {
        table[b'A' as usize + i] = i as i8;
        table[b'a' as usize + i] = (i + 26) as i8;
        i += 1;
    }
    let mut i = 0usize;
    while i < 10 {
        table[b'0' as usize + i] = (i + 52) as i8;
        i += 1;
    }
    table[b'+' as usize] = 62;
    table[b'/' as usize] = 63;
    table
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;

    fn home_guard(dir: &tempfile::TempDir) -> MutexGuard<'static, ()> {
        let guard = HOME_LOCK.lock().unwrap();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };
        guard
    }

    fn png_source() -> ImageSource {
        // "PNG" magic plus a few bytes; the cache writes whatever it is given.
        ImageSource::data("image/png", "UE5HAAAA")
    }

    #[test]
    fn a_data_image_is_cached_and_the_label_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = home_guard(&dir);
        let source = png_source();
        let text = label(&source);
        assert!(text.contains("image/png"), "got {text}");
        assert!(text.contains("→"), "got {text}");
        let path = text.rsplit('→').next().unwrap().trim().to_owned();
        let written = std::fs::read(&path).unwrap();
        assert_eq!(written, base64_decode("UE5HAAAA").unwrap());
        assert!(std::path::Path::new(&path).starts_with(dir.path().join("cache").join("images")));
        assert!(path.ends_with(".png"));
        // A second render reuses the same file rather than writing again.
        assert_eq!(label(&source), text);
    }

    #[test]
    fn a_url_image_is_named_as_a_link_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = home_guard(&dir);
        let source = ImageSource::url("https://example.test/shots/screen shot.png?w=1");
        let text = label(&source);
        assert!(text.contains("linked image"), "got {text}");
        assert!(text.contains("screen shot.png"), "got {text}");
        assert!(!dir.path().join("cache").exists());
    }

    #[test]
    fn unreadable_and_oversized_data_are_reported_honestly() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = home_guard(&dir);
        let bad = ImageSource::data("image/png", "!!!not-base64!!!");
        assert_eq!(label(&bad), "image/png · unreadable data");
        let big = ImageSource::data("image/png", "A".repeat(MAX_CACHED_IMAGE_BYTES * 2));
        let text = label(&big);
        assert!(text.contains("too large to cache"), "got {text}");
        assert!(!dir.path().join("cache").exists());
    }

    #[test]
    fn padded_data_at_the_cache_limit_is_still_decoded() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = home_guard(&dir);
        let before = DECODE_COUNT.load(Ordering::Relaxed);
        let text = compute_data_label_with_limit(dir.path(), "image/png", "QUJDRA==", 4);
        assert!(text.contains("4B"), "got {text}");
        assert!(text.contains('→'), "got {text}");
        assert_eq!(DECODE_COUNT.load(Ordering::Relaxed), before + 1);
    }

    #[test]
    fn encoded_data_past_the_cache_limit_is_rejected_before_decode() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = home_guard(&dir);
        let before = DECODE_COUNT.load(Ordering::Relaxed);
        let text = compute_data_label_with_limit(dir.path(), "image/png", &"A".repeat(64), 8);
        assert_eq!(text, "image/png · too large to cache");
        assert_eq!(DECODE_COUNT.load(Ordering::Relaxed), before);
        assert!(!dir.path().join("cache").exists());
    }

    #[test]
    fn several_images_each_get_their_own_row_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = home_guard(&dir);
        let theme = Theme::new(false);
        let mut lines = Vec::new();
        for data in ["UE5HAAAA", "SlBFRwAA", "R0lGAAAA"] {
            lines.push(line(&ImageSource::data("image/png", data), &theme));
        }
        assert_eq!(lines.len(), 3);
        let files: Vec<_> = std::fs::read_dir(dir.path().join("cache").join("images"))
            .unwrap()
            .collect();
        assert_eq!(files.len(), 3);
    }

    #[test]
    fn repeat_renders_hit_label_cache_without_redecoding_or_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = home_guard(&dir);
        let source = ImageSource::data("image/png", "Q0FDSEVfVEVTVA==");

        let before = DECODE_COUNT.load(Ordering::Relaxed);
        let first = label(&source);
        let after_first = DECODE_COUNT.load(Ordering::Relaxed);
        assert_eq!(after_first - before, 1);

        let path = first.rsplit('→').next().unwrap().trim().to_owned();
        std::fs::remove_file(&path).unwrap();

        let second = label(&source);
        let after_second = DECODE_COUNT.load(Ordering::Relaxed);
        assert_eq!(second, first);
        assert_eq!(
            after_second, after_first,
            "second render must not run base64_decode again"
        );
        assert!(
            !std::path::Path::new(&path).exists(),
            "second render must not hit disk when cached"
        );
    }

    #[test]
    fn label_cache_evicts_least_recently_used_entry_when_full() {
        let mut cache = LabelCache::default();
        let key = |id: u64| LabelCacheKey {
            home: PathBuf::from("/tmp/test"),
            media_type: "image/png".into(),
            data_len: 8,
            data_hash: id,
        };
        cache.insert(key(1), "one".into(), 2);
        cache.insert(key(2), "two".into(), 2);
        // Touch key(1) so key(2) becomes LRU.
        assert_eq!(cache.get(&key(1)).as_deref(), Some("one"));
        cache.insert(key(3), "three".into(), 2);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.get(&key(1)).as_deref(), Some("one"));
        assert_eq!(cache.get(&key(2)), None);
        assert_eq!(cache.get(&key(3)).as_deref(), Some("three"));
    }
}
