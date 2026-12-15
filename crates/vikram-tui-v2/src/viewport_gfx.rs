//! High-resolution terminal graphics support (`Sixel`, `Kitty`, `iTerm2`, and `Halfblocks`)
//! backed by `ratatui-image` and `image`.

use image::{DynamicImage, ImageBuffer, Rgb};
use image::imageops::FilterType;
use ratatui::layout::Size;
use ratatui_image::Resize;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::Arc;

/// Target UI surface where a viewport frame is encoded and displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewportSlot {
    Sidebar,
    Modal,
}

/// Unique key identifying a cached encoded protocol frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeKey {
    pub slot: ViewportSlot,
    pub frame_id: u64,
    pub area_w: u16,
    pub area_h: u16,
    pub protocol: ProtocolType,
    pub zoom: u8,
    pub pan_x: u8,
    pub pan_y: u8,
}

/// Crop `image` around `(pan_x, pan_y)` (percentages `0..=100`) for `zoom` (`2..=4`), or clone when `zoom <= 1`.
pub fn crop_for_zoom(image: &DynamicImage, zoom: u8, pan_x: u8, pan_y: u8) -> DynamicImage {
    if zoom <= 1 {
        return image.clone();
    }
    let w = image.width();
    let h = image.height();
    if w == 0 || h == 0 {
        return image.clone();
    }
    let z = zoom.clamp(2, 4) as u32;
    let crop_w = (w / z).max(16).min(w);
    let crop_h = (h / z).max(16).min(h);
    let max_x = w - crop_w;
    let max_y = h - crop_h;
    let x = ((max_x as u64 * pan_x.min(100) as u64) / 100) as u32;
    let y = ((max_y as u64 * pan_y.min(100) as u64) / 100) as u32;
    image.crop_imm(x, y, crop_w, crop_h)
}

#[derive(Clone)]
struct CachedProtocol {
    key: EncodeKey,
    proto: Protocol,
}

/// Self-contained background job to resize and encode a [`DynamicImage`] off the UI thread.
#[derive(Clone)]
pub struct EncodeJob {
    pub key: EncodeKey,
    picker: Picker,
    image: Arc<DynamicImage>,
}

impl EncodeJob {
    /// Execute image scaling and protocol encoding (safe to run in `spawn_blocking`).
    pub fn run(self) -> Option<EncodeResult> {
        if self.key.area_w == 0 || self.key.area_h == 0 {
            return None;
        }
        let target = Size::new(self.key.area_w, self.key.area_h);
        let source = if self.key.zoom > 1 {
            crop_for_zoom(&self.image, self.key.zoom, self.key.pan_x, self.key.pan_y)
        } else {
            (*self.image).clone()
        };
        let filter = match self.key.slot {
            ViewportSlot::Modal => FilterType::Lanczos3,
            ViewportSlot::Sidebar => FilterType::CatmullRom,
        };
        let proto = self
            .picker
            .new_protocol(source, target, Resize::Fit(Some(filter)))
            .ok()?;
        Some(EncodeResult {
            key: self.key,
            proto,
        })
    }
}

/// Result returned from a background [`EncodeJob`].
#[derive(Clone)]
pub struct EncodeResult {
    pub key: EncodeKey,
    pub proto: Protocol,
}

/// Manages terminal graphics protocol detection and cached Sixel/Kitty/iTerm2/Halfblocks frames.
#[derive(Clone)]
pub struct ViewportGraphics {
    picker: Picker,
    source: Option<(u64, Arc<DynamicImage>)>,
    sidebar_proto: Option<CachedProtocol>,
    modal_proto: Option<CachedProtocol>,
}

impl std::fmt::Debug for ViewportGraphics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewportGraphics")
            .field("protocol", &self.protocol_label())
            .field(
                "source_dims",
                &self
                    .source
                    .as_ref()
                    .map(|(id, img)| (*id, img.width(), img.height())),
            )
            .field("has_sidebar_proto", &self.sidebar_proto.is_some())
            .field("has_modal_proto", &self.modal_proto.is_some())
            .finish()
    }
}

impl Default for ViewportGraphics {
    fn default() -> Self {
        Self {
            picker: Picker::halfblocks(),
            source: None,
            sidebar_proto: None,
            modal_proto: None,
        }
    }
}

impl ViewportGraphics {
    /// Construct graphics helper with explicit `Halfblocks` fallback (never touches stdio).
    pub fn halfblocks() -> Self {
        Self::default()
    }

    /// Query terminal capabilities on interactive TTYs (call AFTER raw mode, BEFORE `EventStream`).
    pub fn probe_terminal() -> Self {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            return Self::default();
        }
        let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());
        Self {
            picker,
            source: None,
            sidebar_proto: None,
            modal_proto: None,
        }
    }

    /// Active graphics protocol enum.
    pub fn protocol_type(&self) -> ProtocolType {
        self.picker.protocol_type()
    }

    /// Human-readable active terminal graphics protocol name.
    pub fn protocol_label(&self) -> &'static str {
        protocol_type_label(self.picker.protocol_type())
    }

    /// Cycle through Halfblocks -> Sixel -> Kitty -> iTerm2 and invalidate cached encodings.
    pub fn cycle_protocol(&mut self) -> &'static str {
        let next = self.picker.protocol_type().next();
        self.picker.set_protocol_type(next);
        self.sidebar_proto = None;
        self.modal_proto = None;
        protocol_type_label(next)
    }

    /// Force a specific [`ProtocolType`] and invalidate cached encodings.
    pub fn set_protocol_type(&mut self, proto: ProtocolType) {
        self.picker.set_protocol_type(proto);
        self.sidebar_proto = None;
        self.modal_proto = None;
    }

    /// Replace current decoded source image for `frame_id`.
    pub fn set_source(&mut self, frame_id: u64, image: DynamicImage) {
        self.source = Some((frame_id, Arc::new(image)));
        self.sidebar_proto = None;
        self.modal_proto = None;
    }

    /// Replace current decoded source image from a shared `Arc` without cloning pixel buffers.
    pub fn set_source_arc(&mut self, frame_id: u64, image: Arc<DynamicImage>) {
        self.source = Some((frame_id, image));
        self.sidebar_proto = None;
        self.modal_proto = None;
    }

    /// Clear decoded image and encoded protocol caches.
    pub fn clear(&mut self) {
        self.source = None;
        self.sidebar_proto = None;
        self.modal_proto = None;
    }

    /// Returns true if a decoded source image matches `frame_id`.
    pub fn has_source(&self, frame_id: u64) -> bool {
        self.source.as_ref().is_some_and(|(id, _)| *id == frame_id)
    }

    /// Source image dimensions `(width, height)` if loaded.
    pub fn source_dims(&self) -> Option<(u32, u32)> {
        self.source
            .as_ref()
            .map(|(_, img)| (img.width(), img.height()))
    }

    /// Return cached protocol ready for `slot` at exact `(frame_id, area_w, area_h, protocol)` (1x zoom, centered pan).
    pub fn cached_protocol(
        &self,
        slot: ViewportSlot,
        frame_id: u64,
        area_w: u16,
        area_h: u16,
    ) -> Option<&Protocol> {
        self.cached_protocol_zoomed(slot, frame_id, area_w, area_h, 1, 50, 50)
    }

    /// Return cached protocol ready for `slot` at exact `(frame_id, area_w, area_h, protocol, zoom, pan_x, pan_y)`.
    #[allow(clippy::too_many_arguments)]
    pub fn cached_protocol_zoomed(
        &self,
        slot: ViewportSlot,
        frame_id: u64,
        area_w: u16,
        area_h: u16,
        zoom: u8,
        pan_x: u8,
        pan_y: u8,
    ) -> Option<&Protocol> {
        let target_key = EncodeKey {
            slot,
            frame_id,
            area_w,
            area_h,
            protocol: self.picker.protocol_type(),
            zoom: zoom.clamp(1, 4),
            pan_x: pan_x.min(100),
            pan_y: pan_y.min(100),
        };
        let cached = match slot {
            ViewportSlot::Sidebar => self.sidebar_proto.as_ref(),
            ViewportSlot::Modal => self.modal_proto.as_ref(),
        }?;
        (cached.key == target_key).then_some(&cached.proto)
    }

    /// Build a background [`EncodeJob`] if `slot` needs encoding for `(frame_id, area_w, area_h)` (1x zoom, centered pan).
    pub fn prepare_encode_job(
        &self,
        slot: ViewportSlot,
        frame_id: u64,
        area_w: u16,
        area_h: u16,
    ) -> Option<EncodeJob> {
        self.prepare_encode_job_zoomed(slot, frame_id, area_w, area_h, 1, 50, 50)
    }

    /// Build a background [`EncodeJob`] if `slot` needs encoding for `(frame_id, area_w, area_h, zoom, pan_x, pan_y)`.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_encode_job_zoomed(
        &self,
        slot: ViewportSlot,
        frame_id: u64,
        area_w: u16,
        area_h: u16,
        zoom: u8,
        pan_x: u8,
        pan_y: u8,
    ) -> Option<EncodeJob> {
        if area_w == 0 || area_h == 0 {
            return None;
        }
        let zoom = zoom.clamp(1, 4);
        let pan_x = pan_x.min(100);
        let pan_y = pan_y.min(100);
        if self
            .cached_protocol_zoomed(slot, frame_id, area_w, area_h, zoom, pan_x, pan_y)
            .is_some()
        {
            return None;
        }
        let (src_id, img) = self.source.as_ref()?;
        if *src_id != frame_id {
            return None;
        }
        Some(EncodeJob {
            key: EncodeKey {
                slot,
                frame_id,
                area_w,
                area_h,
                protocol: self.picker.protocol_type(),
                zoom,
                pan_x,
                pan_y,
            },
            picker: self.picker.clone(),
            image: Arc::clone(img),
        })
    }

    /// Synchronously encode and cache `slot` (used in tests and initial fallback).
    pub fn encode_protocol_sync(
        &mut self,
        slot: ViewportSlot,
        frame_id: u64,
        area_w: u16,
        area_h: u16,
    ) -> Option<&Protocol> {
        self.encode_protocol_sync_zoomed(slot, frame_id, area_w, area_h, 1, 50, 50)
    }

    /// Synchronously encode and cache `slot` with zoom/pan parameters.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_protocol_sync_zoomed(
        &mut self,
        slot: ViewportSlot,
        frame_id: u64,
        area_w: u16,
        area_h: u16,
        zoom: u8,
        pan_x: u8,
        pan_y: u8,
    ) -> Option<&Protocol> {
        let zoom = zoom.clamp(1, 4);
        let pan_x = pan_x.min(100);
        let pan_y = pan_y.min(100);
        if let Some(job) =
            self.prepare_encode_job_zoomed(slot, frame_id, area_w, area_h, zoom, pan_x, pan_y)
            && let Some(res) = job.run()
        {
            self.store_encoded(res);
        }
        self.cached_protocol_zoomed(slot, frame_id, area_w, area_h, zoom, pan_x, pan_y)
    }

    /// Store a completed [`EncodeResult`] if it matches the currently active `frame_id` & `protocol`.
    pub fn store_encoded(&mut self, res: EncodeResult) {
        let Some((active_id, _)) = self.source.as_ref() else {
            return;
        };
        if *active_id != res.key.frame_id || self.picker.protocol_type() != res.key.protocol {
            return;
        }
        let entry = CachedProtocol {
            key: res.key,
            proto: res.proto,
        };
        match res.key.slot {
            ViewportSlot::Sidebar => self.sidebar_proto = Some(entry),
            ViewportSlot::Modal => self.modal_proto = Some(entry),
        }
    }

    /// Decode an image file (`/image <path>`) via `image::open`.
    pub fn load_image_file(path: &Path) -> Result<DynamicImage, String> {
        image::open(path).map_err(|err| format!("failed to open {}: {err}", path.display()))
    }

    /// Load the highest-resolution available image for a [`crate::LiveViewportFrame`], preferring
    /// `image_path` on disk and falling back to the `32x16` RGB buffer.
    pub fn load_frame_image(
        image_path: Option<&str>,
        width: usize,
        height: usize,
        pixels: &[[u8; 3]],
    ) -> Option<DynamicImage> {
        if let Some(path) = image_path.filter(|p| !p.trim().is_empty())
            && let Ok(img) = image::open(path)
        {
            return Some(img);
        }
        if width == 0 || height == 0 || pixels.is_empty() {
            return None;
        }
        let w = u32::try_from(width).ok()?;
        let h = u32::try_from(height).ok()?;
        let expected = width.checked_mul(height)?;
        if pixels.len() < expected {
            return None;
        }
        let mut raw = Vec::with_capacity(expected * 3);
        for px in &pixels[..expected] {
            raw.extend_from_slice(px);
        }
        let buf: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_raw(w, h, raw)?;
        Some(DynamicImage::ImageRgb8(buf))
    }
}

/// Human-readable label for a [`ProtocolType`].
pub fn protocol_type_label(proto: ProtocolType) -> &'static str {
    match proto {
        ProtocolType::Halfblocks => "halfblocks",
        ProtocolType::Sixel => "sixel",
        ProtocolType::Kitty => "kitty",
        ProtocolType::Iterm2 => "iterm2",
    }
}
