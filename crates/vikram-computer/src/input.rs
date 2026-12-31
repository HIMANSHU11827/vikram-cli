use crate::ComputerError;
use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

pub trait InputExecutor: Send + Sync {
    fn type_text(&self, text: &str) -> Result<(), ComputerError>;
    fn press_key(&self, key: &str) -> Result<(), ComputerError>;
    fn click(&self, x: i32, y: i32) -> Result<(), ComputerError>;
    fn move_mouse(&self, x: i32, y: i32) -> Result<(), ComputerError>;
    fn scroll(&self, dx: i32, dy: i32) -> Result<(), ComputerError>;
    fn release_all(&self) -> Result<(), ComputerError>;
}

pub struct KeyNormalization;
impl KeyNormalization {
    pub fn normalize(key: &str) -> String {
        normalize_key(key)
    }
}

pub fn normalize_key(key: &str) -> String {
    match key.to_lowercase().as_str() {
        "enter" | "return" => "Enter".into(),
        "escape" | "esc" => "Escape".into(),
        "tab" => "Tab".into(),
        "space" => "Space".into(),
        "backspace" => "Backspace".into(),
        "delete" | "del" => "Delete".into(),
        "up" | "arrowup" => "ArrowUp".into(),
        "down" | "arrowdown" => "ArrowDown".into(),
        "left" | "arrowleft" => "ArrowLeft".into(),
        "right" | "arrowright" => "ArrowRight".into(),
        other => {
            if other.len() == 1 {
                other.to_uppercase()
            } else {
                key.to_string()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub modifiers: Vec<String>,
    pub key: String,
}

pub fn parse_combo(combo: &str) -> KeyCombo {
    let parts: Vec<&str> = combo.split('+').map(|s| s.trim()).collect();
    if parts.is_empty() {
        return KeyCombo {
            modifiers: vec![],
            key: String::new(),
        };
    }
    let (mods, key) = if parts.len() == 1 {
        (vec![], parts[0].to_string())
    } else {
        (
            parts[..parts.len() - 1]
                .iter()
                .map(|s| s.to_lowercase())
                .collect(),
            parts[parts.len() - 1].to_string(),
        )
    };
    KeyCombo {
        modifiers: mods,
        key: normalize_key(&key),
    }
}

pub fn flags(combo: &str) -> u32 {
    let c = parse_combo(combo);
    let mut f = 0u32;
    for m in &c.modifiers {
        match m.as_str() {
            "ctrl" | "control" => f |= 1,
            "shift" => f |= 2,
            "alt" => f |= 4,
            "meta" | "cmd" | "command" | "win" => f |= 8,
            _ => {}
        }
    }
    f
}

#[derive(Debug, Default)]
pub struct HeldState {
    held: HashSet<String>,
}

impl HeldState {
    pub fn new() -> Self {
        Self {
            held: HashSet::new(),
        }
    }
    pub fn press(&mut self, key: &str) {
        self.held.insert(normalize_key(key));
    }
    pub fn release(&mut self, key: &str) {
        self.held.remove(&normalize_key(key));
    }
    pub fn is_held(&self, key: &str) -> bool {
        self.held.contains(&normalize_key(key))
    }
    pub fn release_all(&mut self) {
        self.held.clear();
    }
    pub fn held_keys(&self) -> Vec<String> {
        self.held.iter().cloned().collect()
    }
}

pub struct DryRunExecutor {
    pub log: Mutex<Vec<String>>,
}

impl DryRunExecutor {
    pub fn new() -> Self {
        Self {
            log: Mutex::new(Vec::new()),
        }
    }
    fn record(&self, s: String) {
        self.log.lock().unwrap().push(s);
    }
}

impl Default for DryRunExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl InputExecutor for DryRunExecutor {
    fn type_text(&self, text: &str) -> Result<(), ComputerError> {
        self.record(format!("type:{}", text));
        Ok(())
    }
    fn press_key(&self, key: &str) -> Result<(), ComputerError> {
        self.record(format!("key:{}", key));
        Ok(())
    }
    fn click(&self, x: i32, y: i32) -> Result<(), ComputerError> {
        self.record(format!("click:{},{}", x, y));
        Ok(())
    }
    fn move_mouse(&self, x: i32, y: i32) -> Result<(), ComputerError> {
        self.record(format!("move:{},{}", x, y));
        Ok(())
    }
    fn scroll(&self, dx: i32, dy: i32) -> Result<(), ComputerError> {
        self.record(format!("scroll:{},{}", dx, dy));
        Ok(())
    }
    fn release_all(&self) -> Result<(), ComputerError> {
        self.record("release_all".into());
        Ok(())
    }
}

/// Minimum number of pointer samples required to classify continuous human motion.
pub const HUMAN_MOTION_MIN_SAMPLES: usize = 12;
/// Minimum path/displacement in pixels to classify continuous human motion.
pub const HUMAN_MOTION_MIN_DISPLACEMENT_PX: f64 = 30.0;

/// A timestamped pointer position sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerSample {
    pub x: i32,
    pub y: i32,
    pub timestamp_ms: u64,
}

/// Classification of observed pointer motion.
#[derive(Debug, Clone, PartialEq)]
pub enum MotionClassification {
    InsufficientSamples,
    Stationary,
    HumanContinuous {
        path_px: f64,
        displacement_px: f64,
        samples: usize,
    },
    SyntheticTeleport {
        jump_px: f64,
        samples: usize,
    },
}

/// Distinguishes continuous human mouse motion (`>= 12` samples, `>= 30px` path/displacement)
/// from synthetic agent cursor teleports.
#[derive(Debug, Clone)]
pub struct PointerMotionDetector {
    min_samples: usize,
    min_displacement_px: f64,
    window: VecDeque<PointerSample>,
}

impl Default for PointerMotionDetector {
    fn default() -> Self {
        Self::new(HUMAN_MOTION_MIN_SAMPLES, HUMAN_MOTION_MIN_DISPLACEMENT_PX)
    }
}

impl PointerMotionDetector {
    /// Creates a new [`PointerMotionDetector`] with custom thresholds.
    pub fn new(min_samples: usize, min_displacement_px: f64) -> Self {
        Self {
            min_samples: min_samples.max(2),
            min_displacement_px: min_displacement_px.max(0.0),
            window: VecDeque::with_capacity(min_samples.max(2)),
        }
    }

    /// Records a pointer sample and returns the updated [`MotionClassification`].
    pub fn record(&mut self, x: i32, y: i32, timestamp_ms: u64) -> MotionClassification {
        if self.window.len() >= self.min_samples {
            self.window.pop_front();
        }
        self.window.push_back(PointerSample { x, y, timestamp_ms });
        self.classify()
    }

    /// Classifies the currently buffered pointer samples.
    pub fn classify(&self) -> MotionClassification {
        let n = self.window.len();
        if n < 2 {
            return MotionClassification::InsufficientSamples;
        }

        let mut path_px = 0.0f64;
        let mut max_step_px = 0.0f64;
        let mut moving_steps = 0usize;

        for i in 1..n {
            let prev = self.window[i - 1];
            let curr = self.window[i];
            let step =
                (((curr.x - prev.x) as f64).powi(2) + ((curr.y - prev.y) as f64).powi(2)).sqrt();
            if step > 0.0 {
                moving_steps += 1;
            }
            path_px += step;
            if step > max_step_px {
                max_step_px = step;
            }
        }

        // Immediate large jump before accumulating a full human-motion window is a synthetic teleport.
        if n < self.min_samples {
            if max_step_px >= self.min_displacement_px && moving_steps <= 2 {
                return MotionClassification::SyntheticTeleport {
                    jump_px: max_step_px,
                    samples: n,
                };
            }
            return MotionClassification::InsufficientSamples;
        }

        let first = self.window.front().expect("n >= 2");
        let last = self.window.back().expect("n >= 2");
        let displacement_px =
            (((last.x - first.x) as f64).powi(2) + ((last.y - first.y) as f64).powi(2)).sqrt();

        if path_px < self.min_displacement_px && displacement_px < self.min_displacement_px {
            return MotionClassification::Stationary;
        }

        if moving_steps <= 2 && max_step_px >= self.min_displacement_px {
            return MotionClassification::SyntheticTeleport {
                jump_px: max_step_px,
                samples: n,
            };
        }

        MotionClassification::HumanContinuous {
            path_px,
            displacement_px,
            samples: n,
        }
    }

    /// Returns `true` when the buffered samples represent continuous human mouse motion.
    pub fn is_human_motion(&self) -> bool {
        matches!(
            self.classify(),
            MotionClassification::HumanContinuous { .. }
        )
    }

    /// Clears all buffered pointer samples.
    pub fn reset(&mut self) {
        self.window.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalize() {
        assert_eq!(normalize_key("enter"), "Enter");
        assert_eq!(normalize_key("a"), "A");
    }
    #[test]
    fn combo_parse() {
        let c = parse_combo("ctrl+shift+t");
        assert_eq!(c.modifiers, vec!["ctrl", "shift"]);
        assert_eq!(c.key, "T");
        assert_eq!(flags("ctrl+shift+t"), 3);
    }
    #[test]
    fn held() {
        let mut h = HeldState::new();
        h.press("a");
        assert!(h.is_held("a"));
        h.release_all();
        assert!(!h.is_held("a"));
    }
    #[test]
    fn dryrun() {
        let d = DryRunExecutor::new();
        d.click(1, 2).unwrap();
        assert_eq!(d.log.lock().unwrap().len(), 1);
    }

    #[test]
    fn pointer_motion_detector_distinguishes_human_from_synthetic_teleport() {
        // Synthetic teleport: single instant jump >= 30px
        let mut synthetic = PointerMotionDetector::default();
        assert_eq!(
            synthetic.record(100, 100, 0),
            MotionClassification::InsufficientSamples
        );
        assert!(matches!(
            synthetic.record(500, 500, 10),
            MotionClassification::SyntheticTeleport { .. }
        ));
        assert!(!synthetic.is_human_motion());

        // Continuous human motion: 12 samples moving >= 30px total
        let mut human = PointerMotionDetector::default();
        for i in 0..11 {
            let verdict = human.record(100 + i * 4, 100 + i * 2, (i as u64) * 16);
            assert_eq!(verdict, MotionClassification::InsufficientSamples);
        }
        let final_verdict = human.record(100 + 11 * 4, 100 + 11 * 2, 11 * 16);
        assert!(matches!(
            final_verdict,
            MotionClassification::HumanContinuous { samples: 12, .. }
        ));
        assert!(human.is_human_motion());
    }
}
