//! Audio helpers: a simple energy VAD over f32 samples, transcript bookkeeping
//! and stream diagnostics.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadState {
    Silence,
    Speech,
}

/// Simple energy-based voice activity detector with a threshold and hangover.
#[derive(Clone, Debug)]
pub struct Vad {
    pub threshold: f32,
    pub hangover: Duration,
    last_speech: Option<Instant>,
    state: VadState,
}

impl Vad {
    pub fn new(threshold: f32, hangover: Duration) -> Self {
        Self {
            threshold,
            hangover,
            last_speech: None,
            state: VadState::Silence,
        }
    }

    pub fn state(&self) -> VadState {
        self.state
    }

    pub fn process(&mut self, samples: &[f32]) -> VadState {
        let rms = if samples.is_empty() {
            0.0
        } else {
            let sum: f64 = samples.iter().map(|s| (*s as f64) * (*s as f64)).sum();
            (sum / samples.len() as f64).sqrt() as f32
        };
        let now = Instant::now();
        if rms >= self.threshold {
            self.last_speech = Some(now);
            self.state = VadState::Speech;
        } else if let Some(last) = self.last_speech {
            if now.duration_since(last) <= self.hangover {
                self.state = VadState::Speech;
            } else {
                self.state = VadState::Silence;
            }
        } else {
            self.state = VadState::Silence;
        }
        self.state
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub is_final: bool,
    pub timestamp_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct InputTranscript {
    pub partial: String,
    pub committed: Vec<Transcript>,
}

impl InputTranscript {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append_partial(&mut self, text: &str) {
        if !self.partial.is_empty() && !text.is_empty() {
            self.partial.push(' ');
        }
        self.partial.push_str(text);
    }

    pub fn commit_final(&mut self, transcript: Transcript) {
        self.committed.push(transcript);
        self.partial.clear();
    }

    pub fn clear(&mut self) {
        self.partial.clear();
        self.committed.clear();
    }

    pub fn text(&self) -> String {
        let mut out = self.partial.clone();
        for t in &self.committed {
            if !out.is_empty() && !t.text.is_empty() {
                out.push(' ');
            }
            out.push_str(&t.text);
        }
        out
    }
}

#[derive(Clone, Debug, Default)]
pub struct AudioStreamDiagnostics {
    pub bytes_received: u64,
    pub frames_dropped: u64,
    pub last_error: Option<String>,
}

impl AudioStreamDiagnostics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_bytes(&mut self, n: u64) {
        self.bytes_received += n;
    }

    pub fn drop_frame(&mut self) {
        self.frames_dropped += 1;
    }

    pub fn set_error(&mut self, err: impl Into<String>) {
        self.last_error = Some(err.into());
    }

    pub fn clear_error(&mut self) {
        self.last_error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_detects_speech_and_hangover() {
        let mut vad = Vad::new(0.1, Duration::from_millis(50));
        // silence
        let s = vec![0.0f32; 10];
        assert_eq!(vad.process(&s), VadState::Silence);
        // speech
        let sp = vec![0.5f32; 10];
        assert_eq!(vad.process(&sp), VadState::Speech);
    }

    #[test]
    fn transcript_accumulator() {
        let mut acc = InputTranscript::new();
        acc.append_partial("hello");
        acc.append_partial("world");
        assert_eq!(acc.partial, "hello world");
        acc.commit_final(Transcript {
            text: "done".into(),
            is_final: true,
            timestamp_ms: 10,
        });
        assert!(acc.partial.is_empty());
        assert_eq!(acc.committed.len(), 1);
        assert!(acc.text().contains("done"));
        acc.clear();
        assert!(acc.partial.is_empty() && acc.committed.is_empty());
    }

    #[test]
    fn diagnostics_track() {
        let mut d = AudioStreamDiagnostics::new();
        d.record_bytes(100);
        d.drop_frame();
        d.set_error("boom");
        assert_eq!(d.bytes_received, 100);
        assert_eq!(d.frames_dropped, 1);
        assert_eq!(d.last_error.as_deref(), Some("boom"));
        d.clear_error();
        assert!(d.last_error.is_none());
    }
}
