use crate::ComputerError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedFrame {
    pub id: uuid::Uuid,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    pub hash: u64,
}

impl CapturedFrame {
    pub fn new(width: u32, height: u32, bytes: Vec<u8>) -> Self {
        let hash = bytes
            .iter()
            .fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(*b as u64));
        Self {
            id: uuid::Uuid::new_v4(),
            width,
            height,
            bytes,
            hash,
        }
    }
}

pub trait ScreenCapture: Send + Sync {
    fn capture(&self) -> Result<CapturedFrame, ComputerError>;
}

pub trait Capturer: Send + Sync {
    fn capture(&self) -> Result<CapturedFrame, ComputerError>;
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub timestamp_ms: u64,
}

#[derive(Debug, Default)]
pub struct DryRunCapturer;

impl DryRunCapturer {
    pub fn new() -> Self {
        Self
    }
}

impl Capturer for DryRunCapturer {
    fn capture(&self) -> Result<CapturedFrame, ComputerError> {
        Ok(CapturedFrame::new(0, 0, vec![]))
    }
}

#[derive(Debug, Default)]
pub struct InMemoryCapturer {
    pub last: std::sync::Mutex<Option<CapturedFrame>>,
}

impl InMemoryCapturer {
    pub fn new() -> Self {
        Self {
            last: std::sync::Mutex::new(None),
        }
    }
    pub fn last_frame(&self) -> Option<CapturedFrame> {
        self.last.lock().unwrap().clone()
    }
}

impl Capturer for InMemoryCapturer {
    fn capture(&self) -> Result<CapturedFrame, ComputerError> {
        let f = CapturedFrame::new(0, 0, vec![]);
        *self.last.lock().unwrap() = Some(f.clone());
        Ok(f)
    }
}

#[derive(Default)]
pub struct CapturerRegistry {
    pub capturers: std::collections::HashMap<String, Box<dyn Capturer>>,
}

impl CapturerRegistry {
    pub fn new() -> Self {
        Self {
            capturers: Default::default(),
        }
    }
    pub fn register(&mut self, name: String, c: Box<dyn Capturer>) {
        self.capturers.insert(name, c);
    }
    pub fn get(&self, name: &str) -> Option<&dyn Capturer> {
        self.capturers.get(name).map(|b| b.as_ref())
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChangeGate {
    pub last_hash: Option<u64>,
    pub threshold: u64,
}

impl ChangeGate {
    pub fn new(threshold: u64) -> Self {
        Self {
            last_hash: None,
            threshold,
        }
    }
    pub fn changed(&mut self, frame: &CapturedFrame) -> bool {
        let prev = self.last_hash;
        self.last_hash = Some(frame.hash);
        match prev {
            None => true,
            Some(p) => p.abs_diff(frame.hash) >= self.threshold,
        }
    }
    pub fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
        if w <= max_w && h <= max_h {
            return (w, h);
        }
        let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
        (
            (w as f64 * scale).round() as u32,
            (h as f64 * scale).round() as u32,
        )
    }
    pub fn downscale(bytes: &[u8], factor: usize) -> Vec<u8> {
        if factor <= 1 {
            return bytes.to_vec();
        }
        bytes.iter().step_by(factor).copied().collect()
    }
    pub fn diff_score(a: &[u8], b: &[u8]) -> u64 {
        let n = a.len().min(b.len());
        let mut diff = 0u64;
        for i in 0..n {
            if a[i] != b[i] {
                diff += 1;
            }
        }
        diff + a.len().abs_diff(b.len()) as u64
    }
    pub fn encode_jpeg_stub(_bytes: &[u8]) -> Vec<u8> {
        vec![]
    }
}

#[derive(Debug, Clone)]
pub struct FrameRing {
    pub capacity: usize,
    pub frames: Vec<CapturedFrame>,
}

impl FrameRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            frames: Vec::with_capacity(capacity),
        }
    }
    pub fn push(&mut self, frame: CapturedFrame) {
        if self.capacity == 0 {
            return;
        }
        if self.frames.len() >= self.capacity {
            self.frames.remove(0);
        }
        self.frames.push(frame);
    }
    pub fn len(&self) -> usize {
        self.frames.len()
    }
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
    pub fn latest(&self) -> Option<&CapturedFrame> {
        self.frames.last()
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Default cache-safe screenshot history budget (`768 KiB`).
/// Earlier screenshots remain byte-identical up to this budget so prompt caches stay warm.
pub const CACHE_SAFE_SCREENSHOT_BUDGET_BYTES: usize = 768 * 1024;

/// Latest-only compaction target (`192 KiB`) for HTTP 413 recovery.
pub const COMPACT_413_SCREENSHOT_BUDGET_BYTES: usize = 192 * 1024;

/// Encoding format of a [`CachedScreenshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenshotEncoding {
    Png,
    Jpeg { quality: u8 },
}

/// A stored screenshot with its native pixel dimensions and encoding metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedScreenshot {
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    pub encoding: ScreenshotEncoding,
}

impl CachedScreenshot {
    /// Returns the encoded byte length of this screenshot.
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }
}

/// Compress a PNG image to JPEG at native resolution (never resizing pixel coordinates),
/// stepping down JPEG quality until `target_bytes` is met or returning the smallest JPEG
/// if it is smaller than `png_bytes`.
pub fn compress_png_to_jpeg_native(png_bytes: &[u8], target_bytes: usize) -> Option<(Vec<u8>, u8)> {
    let img = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png).ok()?;
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return None;
    }

    let mut best: Option<(Vec<u8>, u8)> = None;
    for quality in [85u8, 70, 55, 40, 25] {
        let mut out = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
        if encoder
            .encode(rgb.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .is_err()
        {
            continue;
        }
        if out.len() <= target_bytes {
            return Some((out, quality));
        }
        if best.as_ref().is_none_or(|(b, _)| out.len() < b.len()) {
            best = Some((out, quality));
        }
    }

    best.filter(|(b, _)| b.len() < png_bytes.len())
}

/// Cache-safe screenshot budget manager.
///
/// Preserves earlier screenshots byte-identical up to `budget_bytes` (default `768 KiB`)
/// so prompt caches stay warm. Once over budget, new captures are JPEG-compressed at
/// native resolution (never resizing pixel coordinates). Provides a `192 KiB` latest-only
/// compaction mode for HTTP 413 recovery.
#[derive(Debug, Clone)]
pub struct ScreenshotBudget {
    budget_bytes: usize,
    compact_budget_bytes: usize,
    history: Vec<CachedScreenshot>,
    compacted_413: bool,
}

impl Default for ScreenshotBudget {
    fn default() -> Self {
        Self::new(
            CACHE_SAFE_SCREENSHOT_BUDGET_BYTES,
            COMPACT_413_SCREENSHOT_BUDGET_BYTES,
        )
    }
}

impl ScreenshotBudget {
    /// Creates a new [`ScreenshotBudget`] with explicit standard and 413-compaction budgets.
    pub fn new(budget_bytes: usize, compact_budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            compact_budget_bytes,
            history: Vec::new(),
            compacted_413: false,
        }
    }

    /// Total encoded bytes across all retained screenshots.
    pub fn total_bytes(&self) -> usize {
        self.history.iter().map(CachedScreenshot::byte_len).sum()
    }

    /// Returns `true` when the retained history exceeds the cache-safe budget.
    pub fn is_over_budget(&self) -> bool {
        self.total_bytes() > self.budget_bytes
    }

    /// Returns `true` if HTTP 413 latest-only compaction mode is active.
    pub fn is_compacted_413(&self) -> bool {
        self.compacted_413
    }

    /// Returns all retained screenshots in insertion order.
    pub fn history(&self) -> &[CachedScreenshot] {
        &self.history
    }

    /// Appends a new screenshot without mutating any earlier screenshots in `history`.
    ///
    /// - Under `budget_bytes` (and not in 413-compaction mode): keeps `png_bytes` byte-identical.
    /// - Over `budget_bytes`: JPEG-compresses only the new capture at native resolution.
    /// - In 413-compaction mode: keeps only the latest capture, JPEG-compressed toward `compact_budget_bytes`.
    pub fn push_screenshot(
        &mut self,
        width: u32,
        height: u32,
        png_bytes: Vec<u8>,
    ) -> &CachedScreenshot {
        if self.compacted_413 {
            self.history.clear();
            let (bytes, encoding) =
                match compress_png_to_jpeg_native(&png_bytes, self.compact_budget_bytes) {
                    Some((jpeg, quality)) => (jpeg, ScreenshotEncoding::Jpeg { quality }),
                    None => (png_bytes, ScreenshotEncoding::Png),
                };
            self.history.push(CachedScreenshot {
                width,
                height,
                bytes,
                encoding,
            });
            return self.history.last().expect("just pushed");
        }

        let projected = self.total_bytes().saturating_add(png_bytes.len());
        let (bytes, encoding) = if projected <= self.budget_bytes {
            (png_bytes, ScreenshotEncoding::Png)
        } else {
            match compress_png_to_jpeg_native(&png_bytes, self.budget_bytes / 2) {
                Some((jpeg, quality)) => (jpeg, ScreenshotEncoding::Jpeg { quality }),
                None => (png_bytes, ScreenshotEncoding::Png),
            }
        };

        self.history.push(CachedScreenshot {
            width,
            height,
            bytes,
            encoding,
        });
        self.history.last().expect("just pushed")
    }

    /// Activates HTTP 413 recovery mode: drops all earlier screenshots, keeps only the latest
    /// capture, and JPEG-compresses it at native resolution targeting `compact_budget_bytes` (`192 KiB`).
    /// Returns `true` if total retained bytes decreased.
    pub fn compact_for_http_413(&mut self) -> bool {
        let before_bytes = self.total_bytes();
        let before_len = self.history.len();
        self.compacted_413 = true;

        let Some(mut latest) = self.history.pop() else {
            return false;
        };
        self.history.clear();

        if latest.bytes.len() > self.compact_budget_bytes
            && latest.encoding == ScreenshotEncoding::Png
        {
            if let Some((jpeg, quality)) =
                compress_png_to_jpeg_native(&latest.bytes, self.compact_budget_bytes)
            {
                latest.bytes = jpeg;
                latest.encoding = ScreenshotEncoding::Jpeg { quality };
            }
        }

        self.history.push(latest);
        self.total_bytes() < before_bytes || before_len > 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_noisy_png(width: u32, height: u32) -> Vec<u8> {
        let mut img = image::RgbImage::new(width, height);
        for (x, y, px) in img.enumerate_pixels_mut() {
            let r = ((x.wrapping_mul(37) ^ y.wrapping_mul(17)) & 0xff) as u8;
            let g = ((x.wrapping_mul(13) + y.wrapping_mul(53)) & 0xff) as u8;
            let b = ((x ^ y).wrapping_mul(29) & 0xff) as u8;
            *px = image::Rgb([r, g, b]);
        }
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn screenshot_budget_preserves_earlier_bytes_and_compresses_at_native_res() {
        let png1 = make_noisy_png(320, 240);
        let png2 = make_noisy_png(320, 240);
        let png1_copy = png1.clone();

        // Budget allows png1, but png1 + png2 exceeds it -> png2 must JPEG-compress at native res
        let budget_limit = png1.len() + 100;
        let mut budget = ScreenshotBudget::new(budget_limit, COMPACT_413_SCREENSHOT_BUDGET_BYTES);

        let first = budget.push_screenshot(320, 240, png1);
        assert_eq!(first.encoding, ScreenshotEncoding::Png);
        assert_eq!(first.width, 320);
        assert_eq!(first.height, 240);

        let second = budget.push_screenshot(320, 240, png2);
        assert!(matches!(second.encoding, ScreenshotEncoding::Jpeg { .. }));
        assert_eq!(second.width, 320);
        assert_eq!(second.height, 240);

        // Earlier screenshot remains byte-identical so prompt caches stay warm
        assert_eq!(budget.history()[0].bytes, png1_copy);
        assert_eq!(budget.history()[0].encoding, ScreenshotEncoding::Png);
    }

    #[test]
    fn screenshot_budget_413_compaction_keeps_latest_only_under_192kib() {
        let png1 = make_noisy_png(320, 240);
        let png2 = make_noisy_png(320, 240);
        let mut budget = ScreenshotBudget::default();

        budget.push_screenshot(320, 240, png1);
        budget.push_screenshot(320, 240, png2);
        assert_eq!(budget.history().len(), 2);

        assert!(budget.compact_for_http_413());
        assert!(budget.is_compacted_413());
        assert_eq!(budget.history().len(), 1);
        let latest = &budget.history()[0];
        assert_eq!(latest.width, 320);
        assert_eq!(latest.height, 240);
        assert!(latest.byte_len() <= COMPACT_413_SCREENSHOT_BUDGET_BYTES);
    }
}
