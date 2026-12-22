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
        let hash = bytes.iter().fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(*b as u64));
        Self { id: uuid::Uuid::new_v4(), width, height, bytes, hash }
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
    pub fn new() -> Self { Self }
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
    pub fn new() -> Self { Self { last: std::sync::Mutex::new(None) } }
    pub fn last_frame(&self) -> Option<CapturedFrame> { self.last.lock().unwrap().clone() }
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
    pub fn new() -> Self { Self { capturers: Default::default() } }
    pub fn register(&mut self, name: String, c: Box<dyn Capturer>) { self.capturers.insert(name, c); }
    pub fn get(&self, name: &str) -> Option<&dyn Capturer> { self.capturers.get(name).map(|b| b.as_ref()) }
}

#[derive(Debug, Clone, Default)]
pub struct ChangeGate {
    pub last_hash: Option<u64>,
    pub threshold: u64,
}

impl ChangeGate {
    pub fn new(threshold: u64) -> Self { Self { last_hash: None, threshold } }
    pub fn changed(&mut self, frame: &CapturedFrame) -> bool {
        let prev = self.last_hash;
        self.last_hash = Some(frame.hash);
        match prev {
            None => true,
            Some(p) => p.abs_diff(frame.hash) >= self.threshold,
        }
    }
    pub fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
        if w <= max_w && h <= max_h { return (w, h); }
        let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
        ((w as f64 * scale).round() as u32, (h as f64 * scale).round() as u32)
    }
    pub fn downscale(bytes: &[u8], factor: usize) -> Vec<u8> {
        if factor <= 1 { return bytes.to_vec(); }
        bytes.iter().step_by(factor).copied().collect()
    }
    pub fn diff_score(a: &[u8], b: &[u8]) -> u64 {
        let n = a.len().min(b.len());
        let mut diff = 0u64;
        for i in 0..n { if a[i] != b[i] { diff += 1; } }
        diff + a.len().abs_diff(b.len()) as u64
    }
    pub fn encode_jpeg_stub(_bytes: &[u8]) -> Vec<u8> { vec![] }
}

#[derive(Debug, Clone)]
pub struct FrameRing {
    pub capacity: usize,
    pub frames: Vec<CapturedFrame>,
}

impl FrameRing {
    pub fn new(capacity: usize) -> Self { Self { capacity, frames: Vec::with_capacity(capacity) } }
    pub fn push(&mut self, frame: CapturedFrame) {
        if self.capacity == 0 { return; }
        if self.frames.len() >= self.capacity { self.frames.remove(0); }
        self.frames.push(frame);
    }
    pub fn len(&self) -> usize { self.frames.len() }
    pub fn is_empty(&self) -> bool { self.frames.is_empty() }
    pub fn latest(&self) -> Option<&CapturedFrame> { self.frames.last() }
    pub fn capacity(&self) -> usize { self.capacity }
}