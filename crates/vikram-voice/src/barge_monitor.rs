//! Full-duplex barge-in microphone monitor.
//!
//! The companion keeps the microphone closed while a reply is playing: TTS and capture take
//! turns. This monitor opens the configured (or default) input device through the same cpal
//! helpers `capture` uses, reduces every ~25 ms frame to a normalized RMS, and feeds that level
//! alongside the assistant's playback level (`output_level`) into
//! [`DuplexController::on_mic_rms_with_output`]. Sustained speech above the echo floor cancels
//! the active TTS cancel token inside the controller; a low-level echo of the reply itself does
//! not.
//!
//! Audio is not sent anywhere and nothing touches disk or the network: the monitor keeps a
//! bounded ~1.2 s in-memory pre-roll ring so [`BargeMonitor::take_pre_roll`] can hand the
//! interrupted words to the next listen for transcription, and drops it with the monitor.
//! Opening the device is blocking, so callers run [`BargeMonitor::start`] from
//! `spawn_blocking`; the returned handle owns the capture thread and stops it when dropped or
//! when the supplied cancel token is cancelled. The monitor does not consult
//! [`VoiceConfig::barge_in`] itself: that switch is the caller's opt-in, and it is expected to
//! arm this monitor only when the operator turned it on.

use crate::aec::{AecConfig, AecProcessor, RenderReference};
use crate::capture;
use crate::duplex::DuplexController;
use crate::{CancelToken, Result, VoiceConfig, VoiceError};
use cpal::traits::DeviceTrait;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Gate frame length. Inside the 20–50 ms range the barge gate is tuned for.
const FRAME_MS: u64 = 25;

/// How often the monitor thread wakes to notice cancellation or a stream error when no audio
/// callback is arriving.
const POLL: Duration = Duration::from_millis(50);

/// How long [`BargeMonitor::start`] waits for the device and stream to open before giving up.
/// Opening a device is normally immediate; a backend that wedges must not hang the turn.
const INIT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long `Drop`/`stop` waits for the capture thread to exit (one poll plus the backend's
/// stream teardown) before detaching it instead of hanging the caller.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How much recent microphone audio is retained so an interruption can be transcribed with the
/// next listen instead of losing the first words.
const PRE_ROLL_MS: u64 = 1_200;

/// A running barge-in monitor.
///
/// `start` spawns a thread that owns the cpal input stream, drains mono chunks into fixed
/// ~25 ms frames, computes each frame's RMS, reads the assistant's current output level from
/// `output_level` (`f32::from_bits`), and feeds the duplex controller with a monotonic
/// [`Instant`]. When the controller reports a barge-in (sustained mic level over the echo floor
/// during [`crate::DuplexPhase::Speaking`]), `on_trigger` is called exactly once; the controller
/// itself cancels the active TTS cancel token as part of the same call.
///
/// The monitor stops cleanly in three cases: the external `cancel` token is cancelled, `stop`
/// is called, or the handle is dropped. Dropping also releases the cpal stream on the capture
/// thread rather than letting it leak.
pub struct BargeMonitor {
    stop: CancelToken,
    done: Option<mpsc::Receiver<()>>,
    handle: Option<JoinHandle<()>>,
    pre_roll: Arc<Mutex<Vec<i16>>>,
    native_rate: u32,
    target_rate: u16,
}

impl BargeMonitor {
    /// Start monitoring the configured input device for barge-in while a reply is playing.
    ///
    /// `config.input_device` is respected (case-insensitive match against cpal's input list);
    /// when unset or blank, the host's default input device is used. `cancel` is the session's
    /// cancellation token: cancelling it ends the monitor. `duplex` is shared with the turn so
    /// the barge gate inside [`DuplexController`] sees both the mic RMS and the assistant's
    /// output level read from `output_level` (an `f32` stored as bits). `on_trigger` runs once
    /// on the monitor thread when the gate first fires; it should be quick and must not block
    /// on the thread being joined.
    ///
    /// Returns `Err` when there is no input device, the configured device cannot be found, or
    /// the backend refuses a stream/config. A stream error after start stops the monitor
    /// instead of leaving it spinning.
    pub fn start(
        config: &VoiceConfig,
        cancel: CancelToken,
        duplex: Arc<Mutex<DuplexController>>,
        output_level: Arc<AtomicU32>,
        on_trigger: impl FnMut() + Send + 'static,
    ) -> Result<Self> {
        Self::start_inner(
            config,
            cancel,
            duplex,
            output_level,
            None,
            AecConfig::disabled(),
            on_trigger,
        )
    }

    /// [`Self::start`] with acoustic echo cancellation on the microphone path.
    ///
    /// `render_reference` is the shared playback-reference buffer that the built-in player
    /// writes through `VoiceSession::set_render_sink` (or `CpalPlayer::set_render_sink`). Each
    /// capture chunk is fed through an [`AecProcessor`] using whatever playback was pushed since
    /// the previous chunk, and the echo-reduced signal is what the gate measures and what the
    /// pre-roll ring keeps — so the assistant's TTS does not self-interrupt, and the interrupted
    /// words handed to the next listen have the speaker bleed removed. When `aec.enabled` is
    /// false this behaves exactly like [`Self::start`] (the reference is ignored).
    ///
    /// The render reference's sample rate is read from the buffer (the device rate the player
    /// writes), so a 48 kHz output alongside a 16 kHz microphone is handled by resampling.
    pub fn start_with_aec(
        config: &VoiceConfig,
        cancel: CancelToken,
        duplex: Arc<Mutex<DuplexController>>,
        output_level: Arc<AtomicU32>,
        render_reference: Arc<Mutex<RenderReference>>,
        aec: AecConfig,
        on_trigger: impl FnMut() + Send + 'static,
    ) -> Result<Self> {
        Self::start_inner(
            config,
            cancel,
            duplex,
            output_level,
            Some(render_reference),
            aec,
            on_trigger,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        config: &VoiceConfig,
        cancel: CancelToken,
        duplex: Arc<Mutex<DuplexController>>,
        output_level: Arc<AtomicU32>,
        render_reference: Option<Arc<Mutex<RenderReference>>>,
        aec: AecConfig,
        on_trigger: impl FnMut() + Send + 'static,
    ) -> Result<Self> {
        if cancel.is_cancelled() {
            return Err(VoiceError::Cancelled);
        }
        let stop = CancelToken::new();
        let ring: Arc<Mutex<VecDeque<i16>>> = Arc::new(Mutex::new(VecDeque::new()));
        let captured_pre_roll: Arc<Mutex<Vec<i16>>> = Arc::new(Mutex::new(Vec::new()));
        let trigger_ring = Arc::clone(&ring);
        let trigger_captured = Arc::clone(&captured_pre_roll);
        let mut user_trigger = on_trigger;
        let state = BargeMonitorState::new(duplex, stop.clone(), move || {
            user_trigger();
            let snapshot: Vec<i16> = {
                let ring = trigger_ring.lock().unwrap_or_else(|e| e.into_inner());
                ring.iter().copied().collect()
            };
            *trigger_captured
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = snapshot;
        });
        let device = config.input_device.clone();
        let thread_stop = stop.clone();
        let thread_cancel = cancel.clone();
        let (init_tx, init_rx) = mpsc::channel::<std::result::Result<u32, String>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let handle = std::thread::Builder::new()
            .name("vikram-barge-monitor".into())
            .spawn(move || {
                // Dropping this sender on exit tells `stop`/`Drop` the thread is finished.
                let _done = done_tx;
                let (stream, chunk_rx, err_rx, sample_rate) =
                    match open_monitor_stream(device.as_deref()) {
                        Ok(parts) => {
                            let sample_rate = parts.3;
                            if init_tx.send(Ok(sample_rate)).is_err() {
                                // The caller gave up waiting (or dropped); `parts` drops here,
                                // which releases the stream.
                                return;
                            }
                            parts
                        }
                        Err(err) => {
                            let _ = init_tx.send(Err(err.to_string()));
                            return;
                        }
                    };
                let mut aec_filter = match render_reference {
                    Some(reference) if aec.enabled => {
                        let render_rate = {
                            let guard = reference
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            let observed = guard.sample_rate();
                            if observed == 0 {
                                sample_rate
                            } else {
                                observed
                            }
                        };
                        match MonitorAec::new(sample_rate, render_rate, aec, reference) {
                            Ok(filter) => Some(filter),
                            Err(err) => {
                                // A sample rate the canceller refuses must not kill the
                                // interrupt path: warn once and keep monitoring without AEC.
                                eprintln!(
                                    "barge-in echo cancellation unavailable ({err}); \
                                     continuing with raw microphone levels"
                                );
                                None
                            }
                        }
                    }
                    _ => None,
                };
                run_monitor(
                    stream,
                    chunk_rx,
                    err_rx,
                    sample_rate,
                    state,
                    &thread_cancel,
                    &thread_stop,
                    &output_level,
                    &ring,
                    aec_filter.as_mut(),
                );
            })
            .map_err(|err| VoiceError::NoDevice(format!("spawn barge-in monitor: {err}")))?;

        match init_rx.recv_timeout(INIT_TIMEOUT) {
            Ok(Ok(native_rate)) => Ok(Self {
                stop,
                done: Some(done_rx),
                handle: Some(handle),
                pre_roll: captured_pre_roll,
                native_rate,
                target_rate: config.sample_rate,
            }),
            Ok(Err(message)) => {
                let _ = handle.join();
                Err(VoiceError::NoDevice(message))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                stop.cancel();
                // Do not join a thread wedged inside a backend open call: detach it (dropping
                // the handle); the stop token tells it to exit as soon as the call returns.
                drop(handle);
                Err(VoiceError::NoDevice(
                    "timed out opening the input device for barge-in monitoring".into(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                Err(VoiceError::NoDevice(
                    "the barge-in monitor thread stopped before opening the input device".into(),
                ))
            }
        }
    }

    /// Stop monitoring and release the input stream. Idempotent, and called by `Drop`.
    pub fn stop(&mut self) {
        self.stop.cancel();
        let Some(handle) = self.handle.take() else {
            return;
        };
        if let Some(done) = self.done.take() {
            match done.recv_timeout(JOIN_TIMEOUT) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // The audio backend is wedged inside its own teardown. Detach rather than
                    // hang the caller; the thread owns the stream and will release it on exit.
                    drop(handle);
                }
            }
        } else {
            let _ = handle.join();
        }
    }

    /// True once `stop` has been requested (by `stop()` or `Drop`).
    pub fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    /// The microphone audio leading up to the barge-in trigger, resampled to the session's
    /// configured rate so the next listen can prepend it and transcribe the interrupted words.
    /// Empty when no barge fired. May be called before or after `stop`.
    pub fn take_pre_roll(&mut self) -> Vec<i16> {
        let raw = std::mem::take(&mut *self.pre_roll.lock().unwrap_or_else(|e| e.into_inner()));
        resample_pre_roll(raw, self.native_rate, self.target_rate)
    }
}

impl Drop for BargeMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Pure, testable half of the monitor: takes a frame's mic RMS and the assistant's output RMS
/// at a monotonic `Instant`, feeds [`DuplexController::on_mic_rms_with_output`], and fires the
/// trigger callback once. Every stop is honoured before touching the controller.
pub struct BargeMonitorState {
    duplex: Arc<Mutex<DuplexController>>,
    stop: CancelToken,
    on_trigger: Box<dyn FnMut() + Send>,
    triggered: bool,
}

impl BargeMonitorState {
    /// Build a state helper over a shared controller and stop token. `stop` is the monitor's
    /// own stop flag: once cancelled, `feed` becomes a no-op so a stopped monitor never
    /// cancels a later turn's TTS token.
    pub fn new(
        duplex: Arc<Mutex<DuplexController>>,
        stop: CancelToken,
        on_trigger: impl FnMut() + Send + 'static,
    ) -> Self {
        Self {
            duplex,
            stop,
            on_trigger: Box::new(on_trigger),
            triggered: false,
        }
    }

    /// Feed one frame's `mic_rms` and the current assistant `output_rms` at `now`.
    ///
    /// Returns true when [`DuplexController::on_mic_rms_with_output`] reports a barge-in on
    /// this frame. The trigger callback is invoked once, the first time that happens; later
    /// frames may still be fed to the controller but never re-fire the callback. A cancelled
    /// stop token makes the call a no-op returning false.
    pub fn feed(&mut self, mic_rms: f32, output_rms: f32, now: Instant) -> bool {
        if self.stop.is_cancelled() || !mic_rms.is_finite() {
            return false;
        }
        let mic_rms = mic_rms.max(0.0);
        let fired = {
            let mut duplex = self
                .duplex
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            duplex.on_mic_rms_with_output(mic_rms, output_rms, now)
        };
        if fired && !self.triggered {
            self.triggered = true;
            (self.on_trigger)();
        }
        fired
    }

    /// True when the one-shot trigger has fired.
    pub fn triggered(&self) -> bool {
        self.triggered
    }

    /// True once the stop token has been cancelled.
    pub fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }
}

/// Open the configured input device and start a mono i16 stream, reusing capture's cpal setup:
/// F32/I16/U16 samples are converted to i16 and mixed down to one channel there.
fn open_monitor_stream(
    device: Option<&str>,
) -> Result<(
    cpal::Stream,
    mpsc::Receiver<Vec<i16>>,
    mpsc::Receiver<String>,
    u32,
)> {
    let device = capture::open_input(device)?;
    let supported = device
        .default_input_config()
        .map_err(|err| VoiceError::NoDevice(format!("input device has no config: {err}")))?;
    let rate = supported.sample_rate();
    let channels = supported.channels().max(1) as usize;
    let format = supported.sample_format();
    let stream_config: cpal::StreamConfig = supported.into();
    let (chunk_tx, chunk_rx) = mpsc::channel::<Vec<i16>>();
    let (stream, err_rx) =
        capture::start_mono_stream(&device, format, stream_config, channels, chunk_tx)?;
    Ok((stream, chunk_rx, err_rx, rate))
}

/// The monitor thread's body: drain mono chunks, emit one RMS per ~25 ms frame, and stop on
/// cancellation, stream error, or the stream ending. The stream is dropped here, on the thread
/// that owns it, before the closure returns.
///
/// When `aec` is `Some`, each capture chunk is run through the echo canceller (using the shared
/// render reference) first: the gate measures the echo-reduced level and the pre-roll ring keeps
/// the echo-reduced samples.
#[allow(clippy::too_many_arguments)]
fn run_monitor(
    stream: cpal::Stream,
    chunk_rx: mpsc::Receiver<Vec<i16>>,
    err_rx: mpsc::Receiver<String>,
    sample_rate: u32,
    mut state: BargeMonitorState,
    cancel: &CancelToken,
    stop: &CancelToken,
    output_level: &AtomicU32,
    ring: &Mutex<VecDeque<i16>>,
    mut aec: Option<&mut MonitorAec>,
) {
    let mut framer = RmsFramer::new(sample_rate, FRAME_MS);
    let max_samples = ((u64::from(sample_rate.max(1)) * PRE_ROLL_MS) / 1_000).max(1) as usize;
    loop {
        if cancel.is_cancelled() {
            // Mirror the session cancel into the state's own stop flag so a race with a
            // chunk already in flight cannot feed the controller after cancellation.
            stop.cancel();
            break;
        }
        if stop.is_cancelled() {
            break;
        }
        if err_rx.try_recv().is_ok() {
            // A stream error ends the monitor instead of leaving a silent loop running.
            break;
        }
        match chunk_rx.recv_timeout(POLL) {
            Ok(chunk) => {
                process_monitor_chunk(
                    &chunk,
                    aec.as_deref_mut(),
                    &mut framer,
                    ring,
                    max_samples,
                    |rms| {
                        if stop.is_cancelled() || cancel.is_cancelled() {
                            return;
                        }
                        let now = Instant::now();
                        let output_rms = output_level_rms(output_level);
                        let _ = state.feed(rms, output_rms, now);
                    },
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(stream);
}

/// One chunk through the monitor pipeline, without the audio device: echo-cancel (when `aec` is
/// present), keep the resulting signal in the pre-roll ring, and report one RMS per 25 ms frame.
///
/// This is the exact path `run_monitor` runs for every captured chunk, split out so the
/// AEC + barge-gate interaction is testable without hardware.
fn process_monitor_chunk(
    chunk: &[i16],
    aec: Option<&mut MonitorAec>,
    framer: &mut RmsFramer,
    ring: &Mutex<VecDeque<i16>>,
    max_samples: usize,
    on_rms: impl FnMut(f32),
) {
    let processed: Vec<i16>;
    let samples: &[i16] = match aec {
        Some(filter) => {
            processed = filter.process_chunk(chunk);
            &processed
        }
        None => chunk,
    };
    {
        let mut ring = ring.lock().unwrap_or_else(|e| e.into_inner());
        push_pre_roll(&mut ring, samples, max_samples);
    }
    framer.push(samples, on_rms);
}

/// The pure, hardware-free half of the AEC barge monitor: drains new render samples from the
/// shared [`RenderReference`] since its last read, feeds them to an [`AecProcessor`], and
/// returns the echo-reduced capture chunk as mono i16 (the same shape the non-AEC path produces,
/// so the RMS framer and pre-roll ring are shared).
///
/// If the writer changes the reference's sample rate (a different output device, or the first
/// push resolving an unknown rate), the processor is rebuilt at the new rate; its adaptive state
/// starts over, which is the honest response to the timeline changing.
struct MonitorAec {
    aec: AecProcessor,
    reference: Arc<Mutex<RenderReference>>,
    /// Absolute sample position in the render reference already fed to the canceller.
    cursor: u64,
    /// Reused buffer for render samples drained this chunk.
    render_buf: Vec<f32>,
    /// Reused conversion buffer from i16 capture to normalized f32.
    capture_buf: Vec<f32>,
}

impl MonitorAec {
    fn new(
        capture_rate: u32,
        render_rate: u32,
        config: AecConfig,
        reference: Arc<Mutex<RenderReference>>,
    ) -> Result<Self> {
        let aec = AecProcessor::with_config(capture_rate, render_rate, config)?;
        Ok(Self {
            aec,
            reference,
            cursor: 0,
            render_buf: Vec::new(),
            capture_buf: Vec::new(),
        })
    }

    fn process_chunk(&mut self, chunk: &[i16]) -> Vec<i16> {
        // Drain whatever the output callback has pushed since the last capture chunk, and pick
        // up a rate change if the player observed a different device rate than we started with.
        {
            let mut reference = self
                .reference
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let observed = reference.sample_rate();
            if observed != 0
                && observed != self.aec.render_rate()
                && let Ok(rebuilt) = AecProcessor::with_config(
                    self.aec.capture_rate(),
                    observed,
                    self.aec.config(),
                )
            {
                self.aec = rebuilt;
            }
            reference.read_since(&mut self.cursor, &mut self.render_buf);
        }
        if !self.render_buf.is_empty() {
            self.aec.push_render(&self.render_buf);
        }
        self.capture_buf.clear();
        self.capture_buf
            .extend(chunk.iter().map(|&s| f32::from(s) / 32_768.0));
        let processed = self.aec.process_capture(&self.capture_buf);
        processed
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
            .collect()
    }
}

fn push_pre_roll(ring: &mut VecDeque<i16>, samples: &[i16], max_len: usize) {
    if max_len == 0 || samples.is_empty() {
        return;
    }
    if samples.len() >= max_len {
        ring.clear();
        ring.extend(samples[samples.len() - max_len..].iter().copied());
        return;
    }
    ring.extend(samples.iter().copied());
    let overflow = ring.len().saturating_sub(max_len);
    if overflow > 0 {
        ring.drain(..overflow);
    }
}

fn resample_pre_roll(raw: Vec<i16>, native_rate: u32, target_rate: u16) -> Vec<i16> {
    if raw.is_empty() || native_rate == 0 || target_rate == 0 || native_rate == u32::from(target_rate) {
        return raw;
    }
    capture::resample(&raw, native_rate, u32::from(target_rate))
}

/// The assistant's current playback level from an `AtomicU32` of `f32` bits, the same encoding
/// `commands.rs` stores and reads.
fn output_level_rms(output_level: &AtomicU32) -> f32 {
    f32::from_bits(output_level.load(Ordering::Relaxed))
}

/// Normalized RMS of mono i16 samples, 0.0 silent ..= 1.0 full scale. Empty input is silence.
fn mono_rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples
        .iter()
        .map(|sample| {
            let value = f64::from(*sample) / 32_768.0;
            value * value
        })
        .sum();
    ((sum / samples.len() as f64).sqrt() as f32).clamp(0.0, 1.0)
}

/// Accumulates arbitrary callback chunk sizes into fixed-length frames and hands each completed
/// frame's RMS to `on_frame`. A trailing partial frame is held until more samples arrive; on
/// stop it is simply dropped, because a partial 5 ms frame is not a gate decision.
struct RmsFramer {
    frame_samples: usize,
    buffer: Vec<i16>,
}

impl RmsFramer {
    fn new(sample_rate: u32, frame_ms: u64) -> Self {
        let frame_samples =
            ((u64::from(sample_rate.max(1)) * frame_ms.max(1)) / 1_000).max(1) as usize;
        Self {
            frame_samples,
            buffer: Vec::with_capacity(frame_samples),
        }
    }

    fn push(&mut self, samples: &[i16], mut on_frame: impl FnMut(f32)) {
        for &sample in samples {
            self.buffer.push(sample);
            if self.buffer.len() >= self.frame_samples {
                on_frame(mono_rms(&self.buffer));
                self.buffer.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BargeGate, DuplexPhase};
    use std::sync::atomic::AtomicUsize;

    fn controller() -> Arc<Mutex<DuplexController>> {
        Arc::new(Mutex::new(DuplexController::new(BargeGate::laptop())))
    }

    fn counter() -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let fires = Arc::new(AtomicUsize::new(0));
        (fires.clone(), fires)
    }

    #[test]
    fn pre_roll_ring_keeps_only_the_latest_window() {
        let mut ring = VecDeque::new();
        push_pre_roll(&mut ring, &[1, 2, 3, 4], 4);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        push_pre_roll(&mut ring, &[5, 6], 4);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![3, 4, 5, 6]);
        push_pre_roll(&mut ring, &[7, 8, 9, 10, 11], 4);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![8, 9, 10, 11]);
    }

    #[test]
    fn pre_roll_resamples_to_the_session_rate() {
        let raw = vec![0i16; 4_800];
        let out = resample_pre_roll(raw, 48_000, 16_000);
        assert_eq!(out.len(), 1_600);
        let same = vec![1i16, 2, 3];
        assert_eq!(resample_pre_roll(same.clone(), 16_000, 16_000), same);
        assert!(resample_pre_roll(Vec::new(), 48_000, 16_000).is_empty());
    }

    #[test]
    fn user_speech_over_playing_tts_cancels_the_token_and_fires_trigger_once() {
        let duplex = controller();
        let tts_token = duplex.lock().unwrap().start_speaking();
        let (fires, fires_ref) = counter();
        let mut state = BargeMonitorState::new(duplex.clone(), CancelToken::new(), move || {
            fires_ref.fetch_add(1, Ordering::SeqCst);
        });

        let t0 = Instant::now();
        let mut fired = false;
        for i in 0..12 {
            let now = t0 + Duration::from_millis(i * FRAME_MS);
            if state.feed(0.30, 0.50, now) {
                fired = true;
                break;
            }
        }
        assert!(
            fired,
            "sustained user speech above the echo floor must barge in"
        );
        assert!(
            tts_token.is_cancelled(),
            "barge-in cancels the active TTS token"
        );
        assert_eq!(duplex.lock().unwrap().phase(), DuplexPhase::Listening);
        assert!(state.triggered());
        assert_eq!(fires.load(Ordering::SeqCst), 1);

        // Continuing to feed loud frames never re-invokes the trigger callback.
        for i in 12..30 {
            let now = t0 + Duration::from_millis(i * FRAME_MS);
            assert!(!state.feed(0.30, 0.50, now));
        }
        assert_eq!(
            fires.load(Ordering::SeqCst),
            1,
            "the trigger must fire exactly once"
        );
    }

    #[test]
    fn low_level_echo_below_the_echo_floor_does_not_barge_in() {
        let duplex = controller();
        let tts_token = duplex.lock().unwrap().start_speaking();
        let (fires, fires_ref) = counter();
        let mut state = BargeMonitorState::new(duplex.clone(), CancelToken::new(), move || {
            fires_ref.fetch_add(1, Ordering::SeqCst);
        });

        let t0 = Instant::now();
        for i in 0..20 {
            let now = t0 + Duration::from_millis(i * FRAME_MS);
            assert!(
                !state.feed(0.08, 0.50, now),
                "speaker echo must not look like user speech"
            );
        }
        assert!(!tts_token.is_cancelled());
        assert_eq!(duplex.lock().unwrap().phase(), DuplexPhase::Speaking);
        assert!(!state.triggered());
        assert_eq!(fires.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn sustained_speech_is_required_before_barge_in_fires() {
        let duplex = controller();
        let tts_token = duplex.lock().unwrap().start_speaking();
        let mut state = BargeMonitorState::new(duplex, CancelToken::new(), || {});

        let t0 = Instant::now();
        // A short burst (100 ms) is below the 200 ms sustain and must not fire.
        for i in 0..5 {
            let now = t0 + Duration::from_millis(i * FRAME_MS);
            assert!(!state.feed(0.30, 0.5, now));
        }
        assert!(!tts_token.is_cancelled(), "a click is not a barge-in");
        // Quiet frames drain the accumulated loud credit.
        for i in 5..15 {
            let now = t0 + Duration::from_millis(i * FRAME_MS);
            assert!(!state.feed(0.002, 0.5, now));
        }
        assert!(!state.triggered());

        // Now a sustained run of the same level fires.
        let t1 = t0 + Duration::from_secs(1);
        let mut fired = false;
        for i in 0..12 {
            let now = t1 + Duration::from_millis(i * FRAME_MS);
            if state.feed(0.30, 0.5, now) {
                fired = true;
                break;
            }
        }
        assert!(fired, "sustained speech must eventually barge in");
        assert!(tts_token.is_cancelled());
    }

    #[test]
    fn cancelling_the_stop_token_makes_the_monitor_a_no_op() {
        let duplex = controller();
        let tts_token = duplex.lock().unwrap().start_speaking();
        let (fires, fires_ref) = counter();
        let stop = CancelToken::new();
        let mut state = BargeMonitorState::new(duplex.clone(), stop.clone(), move || {
            fires_ref.fetch_add(1, Ordering::SeqCst);
        });

        stop.cancel();
        assert!(
            state.is_stopped(),
            "cancelling the stop token is observable"
        );
        let t0 = Instant::now();
        for i in 0..20 {
            let now = t0 + Duration::from_millis(i * FRAME_MS);
            assert!(
                !state.feed(0.30, 0.50, now),
                "a stopped monitor must not feed the controller"
            );
        }
        assert!(!state.triggered());
        assert_eq!(fires.load(Ordering::SeqCst), 0);
        assert!(
            !tts_token.is_cancelled(),
            "a stopped monitor must not cancel a later turn's TTS token"
        );
        assert_eq!(duplex.lock().unwrap().phase(), DuplexPhase::Speaking);
    }

    #[test]
    fn output_level_round_trips_through_the_atomic_bits() {
        let level = AtomicU32::new(0.5f32.to_bits());
        assert_eq!(output_level_rms(&level), 0.5);
        level.store((-0.25f32).to_bits(), Ordering::Relaxed);
        assert_eq!(output_level_rms(&level), -0.25);
        level.store(0.0f32.to_bits(), Ordering::Relaxed);
        assert_eq!(output_level_rms(&level), 0.0);
    }

    #[test]
    fn mono_rms_is_normalized_and_empty_is_silence() {
        assert_eq!(mono_rms(&[]), 0.0);
        assert_eq!(mono_rms(&[0, 0, 0]), 0.0);
        assert!((mono_rms(&[16_384; 4]) - 0.5).abs() < 0.001);
        assert!((mono_rms(&[i16::MAX; 4]) - 1.0).abs() < 0.001);
        assert!((mono_rms(&[i16::MIN; 4]) - 1.0).abs() < 0.001);
        let mixed = mono_rms(&[i16::MAX, -i16::MAX]);
        assert!((mixed - 1.0).abs() < 0.001, "RMS keeps magnitude, not mean");
    }

    #[test]
    fn framer_aggregates_chunks_into_fixed_frames() {
        let mut framer = RmsFramer::new(16_000, FRAME_MS);
        let mut frames = Vec::new();
        // 25 ms at 16 kHz is 400 samples; feed two half-frame chunks.
        framer.push(&vec![0i16; 200], |rms| frames.push(rms));
        assert!(frames.is_empty(), "a partial frame is not emitted yet");
        framer.push(&vec![16_384i16; 200], |rms| frames.push(rms));
        assert_eq!(frames.len(), 1);
        // Half silence at 0.5 full scale: RMS = sqrt(0.5 * 0.25) ~= 0.3536.
        assert!(
            (frames[0] - 0.3536).abs() < 0.005,
            "unexpected mixed frame rms: {}",
            frames[0]
        );
        // One oversized chunk yields two full frames plus a held remainder.
        framer.push(&[i16::MAX; 900], |rms| frames.push(rms));
        assert_eq!(frames.len(), 3);
        assert!((frames[1] - 1.0).abs() < 0.001);
        assert!((frames[2] - 1.0).abs() < 0.001);
    }

    #[test]
    fn a_pre_cancelled_monitor_is_refused_without_opening_a_device() {
        let duplex = controller();
        let output_level = Arc::new(AtomicU32::new(0));
        let cancel = CancelToken::new();
        cancel.cancel();
        let err =
            match BargeMonitor::start(&VoiceConfig::default(), cancel, duplex, output_level, || {})
            {
                Ok(_) => panic!("a cancelled session must not arm a monitor"),
                Err(err) => err,
            };
        assert!(matches!(err, VoiceError::Cancelled), "{err:?}");
    }

    #[test]
    fn starting_without_a_usable_device_returns_an_error() {
        let config = VoiceConfig {
            input_device: Some("Vikram No Such Microphone".into()),
            ..Default::default()
        };
        let duplex = controller();
        let output_level = Arc::new(AtomicU32::new(0));
        let started = Instant::now();
        let err =
            match BargeMonitor::start(&config, CancelToken::new(), duplex, output_level, || {}) {
                Ok(_) => panic!("a device that does not exist cannot be monitored"),
                Err(err) => err,
            };
        let text = err.to_string();
        assert!(text.contains("Vikram No Such Microphone"), "{text}");
        assert!(
            started.elapsed() < INIT_TIMEOUT + Duration::from_secs(1),
            "a missing device must fail promptly, not wait out the backend"
        );
    }

    /// Deterministic broadband render + distinct speech, 16-bit normalized at `rate`.
    fn monitor_signals(len: usize, rate: u32) -> (Vec<f32>, Vec<f32>) {
        use std::f32::consts::TAU;
        let rate_f = rate as f32;
        let (mut render, mut speech) = (Vec::with_capacity(len), Vec::with_capacity(len));
        for i in 0..len {
            let t = i as f32 / rate_f;
            let wobble = 1.0 + 0.08 * (TAU * 0.7 * t).sin();
            let mut r = 0.0f32;
            for harmonic in 1..=7 {
                let f = 180.0 * harmonic as f32 * wobble;
                r += (0.30 / (harmonic as f32).sqrt()) * (TAU * f * t).sin();
            }
            let envelope = 0.55 + 0.45 * (TAU * 2.5 * t).sin().abs();
            render.push((r * envelope).clamp(-0.9, 0.9));

            let mut s = 0.0f32;
            for harmonic in 1..=5 {
                let f = 320.0 * harmonic as f32;
                s += (0.20 / harmonic as f32) * (TAU * f * t + 0.3 * harmonic as f32).sin();
            }
            speech.push((s * envelope).clamp(-0.8, 0.8));
        }
        (render, speech)
    }

    fn to_i16(samples: &[f32]) -> Vec<i16> {
        samples
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
            .collect()
    }

    #[test]
    fn aec_monitor_filter_reduces_echo_and_advances_the_render_cursor() {
        let rate = 16_000u32;
        let len = 3 * rate as usize;
        let (render, _) = monitor_signals(len, rate);
        let echo: Vec<i16> = to_i16(&render.iter().map(|r| r * 0.25).collect::<Vec<_>>());

        let reference = Arc::new(Mutex::new(RenderReference::new(rate, 2.0)));
        let mut filter =
            MonitorAec::new(rate, rate, AecConfig::default(), Arc::clone(&reference)).unwrap();
        let mut processed = Vec::with_capacity(len);
        for start in (0..len).step_by(400) {
            let end = (start + 400).min(len);
            reference
                .lock()
                .unwrap()
                .push_with_rate(&render[start..end], rate);
            processed.extend(filter.process_chunk(&echo[start..end]));
        }
        assert_eq!(processed.len(), len);
        assert_eq!(
            filter.cursor,
            reference.lock().unwrap().total_pushed(),
            "every pushed render sample was consumed exactly once"
        );
        let tail = (len - rate as usize)..len;
        let in_rms = mono_rms(&echo[tail.clone()]);
        let out_rms = mono_rms(&processed[tail.clone()]);
        assert!(
            out_rms < in_rms * 0.5,
            "the AEC monitor path must cut the echo: in {in_rms:.4}, out {out_rms:.4}"
        );
    }

    #[test]
    fn aec_barge_monitor_ignores_speaker_echo_and_barges_on_speech_with_a_clean_pre_roll() {
        let rate = 16_000u32;
        let warmup = 3 * rate as usize; // AEC convergence, not fed to the gate
        let echo_only_end = 4 * rate as usize; // echo-only, fed to the gate
        let len = 5 * rate as usize; // echoed reply + user speech
        let (render, speech) = monitor_signals(len, rate);
        let leak = 0.25;
        let capture: Vec<i16> = to_i16(
            &render
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let user = if i >= echo_only_end { speech[i] } else { 0.0 };
                    (r * leak + user).clamp(-0.95, 0.95)
                })
                .collect::<Vec<_>>(),
        );

        // A plain energy gate with no echo-aware slack: only real echo cancellation keeps the
        // echo-only stretch from firing, so this test fails if AEC is bypassed.
        let duplex = Arc::new(Mutex::new(DuplexController::new(BargeGate::new(
            0.02,
            Duration::from_millis(200),
        ))));
        let tts_token = duplex.lock().unwrap().start_speaking();
        let (fires, fires_ref) = counter();
        let ring = Arc::new(Mutex::new(VecDeque::new()));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_cb = Arc::clone(&captured);
        let ring_cb = Arc::clone(&ring);
        let mut state = BargeMonitorState::new(Arc::clone(&duplex), CancelToken::new(), move || {
            fires_ref.fetch_add(1, Ordering::SeqCst);
            *captured_cb.lock().unwrap() = ring_cb
                .lock()
                .unwrap()
                .iter()
                .copied()
                .collect::<Vec<i16>>();
        });

        let reference = Arc::new(Mutex::new(RenderReference::new(rate, 2.0)));
        let mut filter =
            MonitorAec::new(rate, rate, AecConfig::default(), Arc::clone(&reference)).unwrap();
        let max_samples = ((u64::from(rate) * PRE_ROLL_MS) / 1_000) as usize;
        let mut framer = RmsFramer::new(rate, FRAME_MS);
        let t0 = Instant::now();

        for (chunk_index, start) in (0..len).step_by(400).enumerate() {
            let end = (start + 400).min(len);
            reference
                .lock()
                .unwrap()
                .push_with_rate(&render[start..end], rate);
            let feed_gate = start >= warmup;
            let now = t0 + Duration::from_millis(chunk_index as u64 * FRAME_MS);
            process_monitor_chunk(
                &capture[start..end],
                Some(&mut filter),
                &mut framer,
                &ring,
                max_samples,
                |rms| {
                    if feed_gate {
                        let _ = state.feed(rms, 0.5, now);
                    }
                },
            );
            if end <= echo_only_end {
                assert!(
                    !state.triggered(),
                    "echo-only playback must not barge in at chunk starting {start}"
                );
            }
        }

        assert!(
            state.triggered(),
            "the user's speech over the playing reply must barge in"
        );
        assert!(tts_token.is_cancelled(), "barge-in cancels the active TTS token");
        assert_eq!(duplex.lock().unwrap().phase(), DuplexPhase::Listening);
        assert_eq!(fires.load(Ordering::SeqCst), 1, "exactly one trigger");

        let pre_roll = captured.lock().unwrap().clone();
        assert!(!pre_roll.is_empty(), "the pre-roll holds the interrupted audio");
        assert!(
            pre_roll.len() <= max_samples,
            "the pre-roll ring stays bounded: {} > {max_samples}",
            pre_roll.len()
        );
        // The pre-roll ends on the user's speech (echo-cancelled), not on the raw speaker bleed:
        // its tail is clearly voiced relative to the cancelled echo residual.
        let tail = &pre_roll[pre_roll.len().saturating_sub(1_600)..];
        let tail_rms = mono_rms(tail);
        assert!(
            tail_rms > 0.03,
            "the pre-roll must keep the user's speech audible: rms {tail_rms:.4}"
        );

        // And with AEC disabled (the plain `start` path), the same echo-only stretch at this
        // gate would exceed it: demonstrate the leak really is loud enough to need cancellation.
        let raw_echo = mono_rms(&capture[warmup..echo_only_end]);
        assert!(
            raw_echo > 0.02,
            "the synthetic echo must be above the gate before cancellation: {raw_echo:.4}"
        );
    }

    #[test]
    fn aec_filter_rebuilds_when_the_render_rate_changes() {
        let rate = 16_000u32;
        let reference = Arc::new(Mutex::new(RenderReference::new(rate, 2.0)));
        let mut filter =
            MonitorAec::new(rate, rate, AecConfig::default(), Arc::clone(&reference)).unwrap();
        assert_eq!(filter.aec.render_rate(), rate);
        reference.lock().unwrap().push_with_rate(&[0.0; 480], 48_000);
        let out = filter.process_chunk(&[0i16; 400]);
        assert!(
            !out.is_empty(),
            "processing continues after the device rate is observed"
        );
        assert_eq!(filter.aec.render_rate(), 48_000);
    }
}
