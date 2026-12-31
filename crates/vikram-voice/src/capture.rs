//! Built-in microphone capture via cpal, with the helper path as a detected fallback.
//!
//! The device is opened at whatever rate and channel count it supports; samples are converted
//! to interleaved i16, mixed to mono, and linearly resampled to the config rate once, at this
//! boundary, as `docs/voice-plan.md` §2.1 requires. Recording stops as soon as speech has
//! started and the trailing silence passes the hangover, with `max_ms` as the hard cap; a cancel
//! lands within one poll interval.

use crate::cancel::CancelToken;
use crate::session::AudioSource;
use crate::vad::{detect_speech_u32, speech_present_u32};
use crate::{HelperSource, Result, VoiceConfig, VoiceError};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(50);

/// How long the consumer waits past the take's own cap before it stops waiting for the capture
/// thread. The thread stops itself at `max_ms`; this is the margin for dropping the stream and
/// resampling, after which a missing take is an error instead of a wait with no end.
const TAKE_SLACK: Duration = Duration::from_secs(2);

/// How long to wait for the capture thread to exit after `wait_for_take` finishes. A healthy
/// thread exits within one 50 ms poll after cancel or immediately after sending `Done`; waiting
/// past this means the audio backend is wedged, so the caller gets an error instead of hanging.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// When a take is over. The gate is the VAD's own (`vad::detect_speech`, the same noise floor
/// and ratio the session applies afterwards), fed the samples as they arrive, so capture stops
/// when the speaker does instead of recording the rest of the cap. The knobs are the config's
/// existing gate fields: `hangover_ms` is how long a pause may last before the take ends, and
/// `min_speech_ms` keeps a cough from ending it.
/// A pause this long ends a take, whatever the trim hangover says. The two are different
/// questions: the hangover is how much trailing audio keeps the final consonant, while this is
/// how long an operator may breathe before the turn is theirs to end. A comma, a breath or a
/// mind-change pause in ordinary speech routinely passes 200 ms, and ending there hands the
/// recogniser half a sentence.
const END_PAUSE_MS: u64 = 260;

#[derive(Clone, Copy)]
pub(crate) struct SilenceStop {
    absolute: f32,
    ratio: f32,
    min_speech_ms: u64,
    hangover_ms: u64,
    end_pause_ms: u64,
    no_speech_ms: u64,
}

impl SilenceStop {
    fn from_config(config: &VoiceConfig) -> Self {
        Self {
            absolute: config.rms_threshold,
            ratio: config.floor_ratio,
            min_speech_ms: config.min_speech_ms,
            hangover_ms: config.hangover_ms,
            end_pause_ms: config.hangover_ms.max(END_PAUSE_MS),
            no_speech_ms: config.no_speech_timeout_ms,
        }
    }

    /// True once `pcm` already contains a sustained speech run, so the pre-speech wait stops
    /// only when the speaker has really not started talking.
    fn speech_started(&self, pcm: &[i16], sample_rate: u32) -> bool {
        speech_present_u32(
            pcm,
            self.absolute,
            self.ratio,
            self.min_speech_ms,
            sample_rate,
        )
    }

    /// How much of `pcm` to keep once the speaker has stopped: everything up to the end of the
    /// speech plus the hangover. Everything before it stays, so the frames ahead of the gate
    /// opening are the take's pre-roll and the first syllable is never clipped. `None` means
    /// speech has not started, or is still going.
    fn keep(&self, pcm: &[i16], sample_rate: u32) -> Option<usize> {
        let (_, end) = detect_speech_u32(
            pcm,
            self.absolute,
            self.ratio,
            self.min_speech_ms,
            self.end_pause_ms,
            sample_rate,
        )?;
        // `end` is clamped to what has arrived, so this is also the test for "the pause has
        // fully arrived": until then the take is still open.
        if end >= pcm.len() {
            return None;
        }
        // `end` carries the whole end pause, which is only how long the take waited; the take
        // keeps the trim hangover after the last voiced frame, not the silence that proved it.
        let waited = ((self.end_pause_ms.saturating_sub(self.hangover_ms) * u64::from(sample_rate))
            / 1_000) as usize;
        Some(end.saturating_sub(waited))
    }
}

/// The default input device's name, without opening a stream. `None` means cpal cannot see a
/// microphone on this machine.
pub fn probe_capture() -> Option<String> {
    let device = cpal::default_host().default_input_device()?;
    let name = device.description().ok()?.name().to_owned();
    let has_config = device.default_input_config().is_ok();
    has_config.then_some(name)
}

/// cpal's own name for a device, falling back to its `Display` form when the backend cannot
/// describe it.
pub(crate) fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|description| description.name().to_owned())
        .unwrap_or_else(|_| device.to_string())
}

/// The names in cpal's order, the default first, duplicates collapsed.
pub(crate) fn ordered_names(devices: &[cpal::Device], default: Option<&str>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for device in devices {
        let name = device_name(device);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    default_first(names, default)
}

/// Move `default` to the front, keeping cpal's order for everything else.
fn default_first(mut names: Vec<String>, default: Option<&str>) -> Vec<String> {
    if let Some(default) = default {
        match names.iter().position(|name| name == default) {
            Some(0) => {}
            Some(pos) => {
                let name = names.remove(pos);
                names.insert(0, name);
            }
            None => names.insert(0, default.to_owned()),
        }
    }
    names
}

/// The index of `requested` in `available`: an exact match wins, then a case-insensitive one.
/// Anything else is an error naming what was asked for and what the machine actually has.
pub(crate) fn match_device(
    kind: &str,
    requested: &str,
    available: &[String],
) -> std::result::Result<usize, String> {
    if let Some(index) = available.iter().position(|name| name == requested) {
        return Ok(index);
    }
    if let Some(index) = available
        .iter()
        .position(|name| name.eq_ignore_ascii_case(requested))
    {
        return Ok(index);
    }
    let known = if available.is_empty() {
        "none".to_owned()
    } else {
        available
            .iter()
            .map(|name| format!("{name:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(format!(
        "no {kind} device named {requested:?}; available {kind} devices: {known}"
    ))
}

/// Every input device cpal can see, the default first.
pub fn input_devices() -> Result<Vec<String>> {
    let host = cpal::default_host();
    let default = host
        .default_input_device()
        .map(|device| device_name(&device));
    let devices: Vec<cpal::Device> = host
        .input_devices()
        .map_err(|err| VoiceError::NoDevice(format!("enumerate input devices: {err}")))?
        .collect();
    Ok(ordered_names(&devices, default.as_deref()))
}

/// The configured input device, or the host default when none is configured.
pub(crate) fn open_input(configured: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    let Some(requested) = configured.map(str::trim).filter(|name| !name.is_empty()) else {
        return host
            .default_input_device()
            .ok_or_else(|| VoiceError::NoDevice("no default input device".into()));
    };
    let devices: Vec<cpal::Device> = host
        .input_devices()
        .map_err(|err| VoiceError::NoDevice(format!("enumerate input devices: {err}")))?
        .collect();
    let names: Vec<String> = devices.iter().map(device_name).collect();
    let index = match_device("input", requested, &names).map_err(VoiceError::NoDevice)?;
    Ok(devices
        .into_iter()
        .nth(index)
        .expect("index came from the same list"))
}

/// Interleaved channels averaged down to one channel.
pub(crate) fn mix_to_mono(samples: &[i16], channels: usize) -> Vec<i16> {
    if channels <= 1 {
        return samples.to_vec();
    }
    samples
        .chunks(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|s| i32::from(*s)).sum();
            (sum / frame.len() as i32) as i16
        })
        .collect()
}

/// The shortest take the iGPU resample is asked to handle. Below this the buffer is a few tens
/// of kilobytes, the CPU loop finishes before a device round trip would, and every take pays the
/// one-time adapter discovery `Gpu::open` caches either way.
const GPU_RESAMPLE_MIN_SAMPLES: usize = 32 * 1024;

/// Linear resample between integer rates. Passing equal rates returns the input unchanged.
pub(crate) fn resample(pcm: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if from_rate == to_rate || pcm.is_empty() {
        return pcm.to_vec();
    }
    if from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    let step = f64::from(from_rate) / f64::from(to_rate);
    let out_len = ((pcm.len() as f64) / step).floor() as usize;
    (0..out_len)
        .map(|i| {
            let at = i as f64 * step;
            let left = (at.floor() as usize).min(pcm.len() - 1);
            let right = (left + 1).min(pcm.len() - 1);
            let frac = at - at.floor();
            let delta = i32::from(pcm[right]) - i32::from(pcm[left]);
            (i32::from(pcm[left]) as f64 + f64::from(delta) * frac).round() as i16
        })
        .collect()
}

/// The take-level resample: the iGPU when a device opens and the take is long enough to earn the
/// round trip, [`resample`] otherwise.
///
/// This runs once per recording over the whole buffer, unlike the per-chunk resample in the
/// capture loop, which stays on the CPU: a 50 ms chunk is smaller than the transfer it would
/// need. The GPU path converts i16 to the f32 `resample_pcm` takes and back; any failure — no
/// adapter, a driver error, a size the device refuses — falls back to [`resample`], so a machine
/// without a GPU hears exactly what it heard before.
fn resample_take(pcm: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if from_rate == to_rate || pcm.len() < GPU_RESAMPLE_MIN_SAMPLES {
        return resample(pcm, from_rate, to_rate);
    }
    gpu_resample(pcm, from_rate, to_rate).unwrap_or_else(|| resample(pcm, from_rate, to_rate))
}

/// One GPU resample attempt, `None` on any refusal. i16 samples go up normalized to `[-1, 1]`
/// and come back rounded and clamped into range; the output length may differ from the CPU
/// path's by one sample, the same rounding the engine applies to durations.
fn gpu_resample(pcm: &[i16], from_rate: u32, to_rate: u32) -> Option<Vec<i16>> {
    let mut gpu = vikram_gpu::Gpu::open().ok()?;
    let floats: Vec<f32> = pcm.iter().map(|s| f32::from(*s) / 32768.0).collect();
    let out = gpu.resample_pcm(&floats, from_rate, to_rate).ok()?;
    Some(
        out.iter()
            .map(|s| (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect(),
    )
}

fn f32_to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect()
}

fn u16_to_i16(samples: &[u16]) -> Vec<i16> {
    samples
        .iter()
        .map(|s| i32::from(*s).wrapping_sub(32_768) as i16)
        .collect()
}

/// At or past this magnitude a sample is at the rail. A microphone does not sit there for a
/// whole take; a backend that handshakes with a full-scale square does.
const RAIL: u16 = 32_000;

/// How long a run of one identical non-zero sample has to be before it is a backend artefact
/// rather than audio. Measured on real speech: runs of at most three samples at 48 kHz, across
/// takes and formats. Measured on the artefact: runs of many thousands.
const DEAD_RUN_MS: u64 = 10;

/// The length of the longest run of one repeated value, ignoring zeros so a silent room is not
/// mistaken for a dead stream.
fn longest_repeat(samples: &[i16]) -> usize {
    let mut longest = 0;
    let mut run = 0;
    let mut previous = None;
    for sample in samples {
        if Some(*sample) == previous && *sample != 0 {
            run += 1;
        } else {
            run = 1;
            previous = Some(*sample);
        }
        longest = longest.max(run);
    }
    longest
}

/// Why these samples cannot be speech at all, or `None` when they could be. Two shapes are
/// reported, both seen from a capture backend on its first stream after the node went idle: a
/// signal pinned at full scale, and a constant value repeated far longer than any waveform.
/// Silence is not reported — a quiet room is a legitimate take, and the VAD's "nothing heard"
/// is the honest answer for it.
fn dead_audio(samples: &[i16], sample_rate: u32) -> Option<&'static str> {
    if samples.is_empty() {
        return None;
    }
    let railed = samples
        .iter()
        .filter(|sample| sample.unsigned_abs() >= RAIL)
        .count();
    if railed * 10 >= samples.len() * 9 {
        return Some(
            "the input device delivered a dead stream: nearly every sample is pinned at full scale",
        );
    }
    let limit = (u64::from(sample_rate.max(1)) / 1_000 * DEAD_RUN_MS).max(4) as usize;
    (longest_repeat(samples) >= limit).then_some(
        "the input device delivered a dead stream: one value repeats without changing, as a live microphone never does",
    )
}

/// The verdict on a finished take. An empty take is a device fault only when the dead head was
/// stripped from it; otherwise the device simply handed back nothing, which is the same fault
/// with nothing to strip. A take of nothing but exact zeros is the same fault in its quiet
/// shape: a live microphone in a silent room still delivers its own noise, so a whole take
/// at zero is a suspended or muted device handing back nothing, and naming it a device fault
/// (rather than "no speech") is what lets the caller retry with a fresh stream instead of
/// reporting a silent operator. Head chunks are judged by [`dead_audio`] alone, so zero runs
/// inside an otherwise live take still pass.
fn dead_take(pcm: &[i16], stripped: bool, sample_rate: u32) -> Option<&'static str> {
    if pcm.is_empty() {
        return Some(if stripped {
            "the input device delivered a dead stream: every sample was a backend artefact"
        } else {
            "the input device delivered no samples"
        });
    }
    if pcm.iter().all(|sample| *sample == 0) {
        return Some(
            "the input device delivered only silence: every sample is zero, as a suspended \
             or muted device does; no microphone noise arrived at all",
        );
    }
    dead_audio(pcm, sample_rate)
}

/// What the capture thread tells the consumer: audio as it arrives, then the trimmed take, or
/// why the take could not be made. Private to this module; the consumer sees a callback.
enum LiveMsg {
    Chunk(Vec<i16>),
    Done(Vec<i16>),
    Failed(String),
}

/// Build and start an input stream that delivers mono i16 chunks at the device's own rate.
/// Returns the running stream and the channel a stream error arrives on.
pub(crate) fn start_mono_stream(
    device: &cpal::Device,
    format: cpal::SampleFormat,
    stream_config: cpal::StreamConfig,
    channels: usize,
    tx: mpsc::Sender<Vec<i16>>,
) -> Result<(cpal::Stream, mpsc::Receiver<String>)> {
    let (err_tx, err_rx) = mpsc::channel::<String>();
    let err_fn = move |err: cpal::Error| {
        let _ = err_tx.send(err.to_string());
    };
    let stream = match format {
        cpal::SampleFormat::F32 => device.build_input_stream(
            stream_config,
            move |data: &[f32], _| {
                let _ = tx.send(mix_to_mono(&f32_to_i16(data), channels));
            },
            err_fn,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            stream_config,
            move |data: &[i16], _| {
                let _ = tx.send(mix_to_mono(data, channels));
            },
            err_fn,
            None,
        ),
        cpal::SampleFormat::U16 => device.build_input_stream(
            stream_config,
            move |data: &[u16], _| {
                let _ = tx.send(mix_to_mono(&u16_to_i16(data), channels));
            },
            err_fn,
            None,
        ),
        other => {
            return Err(VoiceError::NoDevice(format!(
                "device sample format {other:?} is not supported"
            )));
        }
    };
    let stream = stream.map_err(|err| VoiceError::NoDevice(format!("open input stream: {err}")))?;
    stream
        .play()
        .map_err(|err| VoiceError::NoDevice(format!("start input stream: {err}")))?;
    Ok((stream, err_rx))
}

/// The capture thread's body: drain the device, hand each chunk to the consumer as it arrives,
/// and stop on the same end-of-speech rule as a plain take. The returned buffer is the trimmed
/// take at config rate, identical to what `record_cancellable` produces for the same audio.
fn stream_capture(
    device: Option<&str>,
    config_rate: u16,
    stop: &SilenceStop,
    max_ms: u64,
    cancel: &CancelToken,
    tx: &mpsc::Sender<LiveMsg>,
) -> Result<Vec<i16>> {
    cancel.check()?;
    let device = open_input(device)?;
    let supported = device
        .default_input_config()
        .map_err(|err| VoiceError::NoDevice(format!("input device has no config: {err}")))?;
    let rate = supported.sample_rate();
    let channels = supported.channels().max(1) as usize;
    let format = supported.sample_format();
    let stream_config: cpal::StreamConfig = supported.into();
    let (chunk_tx, chunk_rx) = mpsc::channel::<Vec<i16>>();
    let (stream, err_rx) = start_mono_stream(&device, format, stream_config, channels, chunk_tx)?;

    let deadline = Instant::now() + Duration::from_millis(max_ms.max(1));
    let cap = (max_ms.max(1) * u64::from(rate) / 1_000) as usize;
    let mut pcm = Vec::new();
    let mut stripped = false;
    let outcome = loop {
        if cancel.is_cancelled() {
            break Err(VoiceError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            break Ok(());
        }
        let wait = (deadline - now).min(POLL);
        match chunk_rx.recv_timeout(wait) {
            Ok(chunk) => {
                // Same discard as the plain take: the artefact head must not reach the VAD, and
                // it must not be captioned either, or the operator sees text nobody said.
                if pcm.is_empty() && dead_audio(&chunk, rate).is_some() {
                    stripped = true;
                    continue;
                }
                pcm.extend_from_slice(&chunk);
                // The tap gets the audio before the trim, so the last chunk may carry the
                // hangover: a caption may trail the speaker by that much and never leads.
                let _ = tx.send(LiveMsg::Chunk(resample(
                    &chunk,
                    rate,
                    u32::from(config_rate),
                )));
                if let Some(keep) = stop.keep(&pcm, rate) {
                    pcm.truncate(keep);
                    break Ok(());
                }
                if stop.no_speech_ms > 0
                    && !stop.speech_started(&pcm, rate)
                    && (pcm.len() as u64 * 1000 / u64::from(rate)) >= stop.no_speech_ms
                {
                    break Ok(());
                }
                if pcm.len() >= cap {
                    pcm.truncate(cap);
                    break Ok(());
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Ok(err) = err_rx.try_recv() {
                    break Err(VoiceError::NoDevice(format!("input stream stopped: {err}")));
                }
                break Ok(());
            }
        }
    };
    drop(stream);
    outcome?;
    let take = resample_take(&pcm, rate, u32::from(config_rate));
    match dead_take(&take, stripped, u32::from(config_rate)) {
        Some(why) => Err(VoiceError::NoDevice(why.to_owned())),
        None => Ok(take),
    }
}

/// The consumer half of the live path: hand each chunk over until the take arrives, and stop on
/// the deadline instead of waiting for a message that may never come. The capture thread owns the
/// device and can wedge inside a backend call with no way to signal; a turn that waits on it
/// forever is a hang the operator cannot tell from a slow model, so the wait is bounded here as
/// well as in the thread.
fn wait_for_take(
    rx: &mpsc::Receiver<LiveMsg>,
    deadline: Instant,
    over: &AtomicBool,
    on_chunk: &mut dyn FnMut(&[i16]),
    cancel: &CancelToken,
) -> Result<Vec<i16>> {
    loop {
        if cancel.is_cancelled() {
            return Err(VoiceError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(VoiceError::NoDevice(
                "input capture did not finish in time".into(),
            ));
        }
        match rx.recv_timeout(POLL) {
            Ok(LiveMsg::Chunk(chunk)) => {
                // Chunks still queued after the take ended are history, not something the
                // speaker is saying: draining them keeps a slow captioner out of the way.
                if !over.load(Ordering::SeqCst) {
                    on_chunk(&chunk);
                }
            }
            Ok(LiveMsg::Done(pcm)) => return Ok(pcm),
            Ok(LiveMsg::Failed(err)) => return Err(VoiceError::NoDevice(err)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(VoiceError::NoDevice(
                    "input capture thread stopped without a take".into(),
                ));
            }
        }
    }
}

/// Wait up to `timeout` for a capture thread to signal exit (by dropping `done_tx`), then join it.
/// If the backend wedged and the thread does not exit in time, detach it and return a clean error
/// instead of blocking the caller forever.
fn join_with_timeout(
    handle: std::thread::JoinHandle<()>,
    done_rx: &mpsc::Receiver<()>,
    timeout: Duration,
) -> Result<()> {
    match done_rx.recv_timeout(timeout) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            Ok(())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => Err(VoiceError::NoDevice(
            "input capture thread did not exit in time; audio backend may be wedged".into(),
        )),
    }
}

fn finish_streaming(outcome: Result<Vec<i16>>, join_result: Result<()>) -> Result<Vec<i16>> {
    match join_result {
        Ok(()) => outcome,
        Err(join_err) => match outcome {
            Err(err) => Err(err),
            Ok(_) => Err(join_err),
        },
    }
}

/// One capture from the configured input device (the host default when unset), converted to
/// config-rate mono i16.
pub struct CpalSource {
    sample_rate: u16,
    device: Option<String>,
    stop: SilenceStop,
}

impl CpalSource {
    pub fn start(config: &VoiceConfig) -> Self {
        Self {
            sample_rate: config.sample_rate,
            device: config.input_device.clone(),
            stop: SilenceStop::from_config(config),
        }
    }
}

impl AudioSource for CpalSource {
    fn record(&mut self, max_ms: u64) -> Result<Vec<i16>> {
        self.record_cancellable(max_ms, &CancelToken::new())
    }

    fn record_cancellable(&mut self, max_ms: u64, cancel: &CancelToken) -> Result<Vec<i16>> {
        cancel.check()?;
        let device = open_input(self.device.as_deref())?;
        let supported = device
            .default_input_config()
            .map_err(|err| VoiceError::NoDevice(format!("input device has no config: {err}")))?;
        let rate = supported.sample_rate();
        let channels = supported.channels().max(1) as usize;
        let format = supported.sample_format();
        let stream_config: cpal::StreamConfig = supported.into();
        let (tx, rx) = mpsc::channel::<Vec<i16>>();
        let (stream, err_rx) = start_mono_stream(&device, format, stream_config, channels, tx)?;

        let deadline = Instant::now() + Duration::from_millis(max_ms.max(1));
        let cap = (max_ms.max(1) * u64::from(rate) / 1_000) as usize;
        let mut pcm = Vec::new();
        let mut stripped = false;
        loop {
            if cancel.is_cancelled() {
                drop(stream);
                return Err(VoiceError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = (deadline - now).min(POLL);
            match rx.recv_timeout(wait) {
                Ok(chunk) => {
                    // A backend that hands back a full-scale or frozen buffer on its first
                    // stream after idle is discarded here, before it reaches the take: the VAD
                    // reads that head as speech that then stops, which cuts the real utterance
                    // off the take. Only a take with nothing kept yet can lose its head.
                    if pcm.is_empty() && dead_audio(&chunk, rate).is_some() {
                        stripped = true;
                        continue;
                    }
                    pcm.extend_from_slice(&chunk);
                    if let Some(keep) = self.stop.keep(&pcm, rate) {
                        pcm.truncate(keep);
                        break;
                    }
                    if self.stop.no_speech_ms > 0
                        && !self.stop.speech_started(&pcm, rate)
                        && (pcm.len() as u64 * 1000 / u64::from(rate)) >= self.stop.no_speech_ms
                    {
                        break;
                    }
                    if pcm.len() >= cap {
                        pcm.truncate(cap);
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Ok(err) = err_rx.try_recv() {
                        return Err(VoiceError::NoDevice(format!("input stream stopped: {err}")));
                    }
                    break;
                }
            }
        }
        drop(stream);
        let take = resample_take(&pcm, rate, u32::from(self.sample_rate));
        match dead_take(&take, stripped, u32::from(self.sample_rate)) {
            Some(why) => Err(VoiceError::NoDevice(why.to_owned())),
            None => Ok(take),
        }
    }

    /// The live path: the cpal stream is owned by a capture thread, so the caller's thread is
    /// free to transcribe the audio that has already arrived while the microphone keeps running.
    /// Nothing is dropped between the two: the thread sends every chunk as it comes, and the take
    /// it finally returns is trimmed by the same `SilenceStop` a plain recording uses.
    fn record_streaming(
        &mut self,
        max_ms: u64,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[i16]),
    ) -> Result<Vec<i16>> {
        cancel.check()?;
        let (tx, rx) = mpsc::channel::<LiveMsg>();
        let device = self.device.clone();
        let config_rate = self.sample_rate;
        let stop = self.stop;
        let thread_cancel = cancel.clone();
        // Set the moment the take is over, before the take itself is sent: from then on the
        // chunks still queued are history, not something the speaker is saying, so they are
        // drained instead of handed to the captioner.
        let over = Arc::new(AtomicBool::new(false));
        let thread_over = over.clone();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let capture = std::thread::spawn(move || {
            let _done = done_tx;
            let result = stream_capture(
                device.as_deref(),
                config_rate,
                &stop,
                max_ms,
                &thread_cancel,
                &tx,
            );
            thread_over.store(true, Ordering::SeqCst);
            match result {
                Ok(pcm) => {
                    let _ = tx.send(LiveMsg::Done(pcm));
                }
                // The consumer already knows it cancelled; a second word would race it.
                Err(VoiceError::Cancelled) => {}
                Err(err) => {
                    let _ = tx.send(LiveMsg::Failed(err.to_string()));
                }
            }
        });
        let deadline = Instant::now() + Duration::from_millis(max_ms.max(1)) + TAKE_SLACK;
        let outcome = wait_for_take(&rx, deadline, &over, on_chunk, cancel);
        // Bound the join so a wedged audio backend cannot hang the caller past the deadline.
        finish_streaming(outcome, join_with_timeout(capture, &done_rx, JOIN_TIMEOUT))
    }
}

/// Built-in cpal when the machine has an input device; the helper path only when it does not.
pub enum DeviceSource {
    BuiltIn(CpalSource),
    Helper(HelperSource),
}

impl DeviceSource {
    pub fn new(config: &VoiceConfig) -> Self {
        // A configured name means the built-in engine even when the host has no default input:
        // `open_input` resolves the name, so an unknown one is an honest error at record time
        // instead of a silent switch to the helper's own default device.
        let built_in = match config.input_device.as_deref() {
            Some(name) if !name.trim().is_empty() => true,
            _ => probe_capture().is_some(),
        };
        if built_in {
            Self::BuiltIn(CpalSource::start(config))
        } else {
            Self::Helper(HelperSource::new(config))
        }
    }
}

impl AudioSource for DeviceSource {
    fn record(&mut self, max_ms: u64) -> Result<Vec<i16>> {
        match self {
            Self::BuiltIn(source) => source.record(max_ms),
            Self::Helper(source) => source.record(max_ms),
        }
    }

    fn record_cancellable(&mut self, max_ms: u64, cancel: &CancelToken) -> Result<Vec<i16>> {
        match self {
            Self::BuiltIn(source) => source.record_cancellable(max_ms, cancel),
            Self::Helper(source) => source.record_cancellable(max_ms, cancel),
        }
    }

    fn record_streaming(
        &mut self,
        max_ms: u64,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[i16]),
    ) -> Result<Vec<i16>> {
        match self {
            Self::BuiltIn(source) => source.record_streaming(max_ms, cancel, on_chunk),
            Self::Helper(source) => source.record_streaming(max_ms, cancel, on_chunk),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_frames_average_to_mono() {
        let stereo = [100, 200, -100, -200, 0, 1000];
        assert_eq!(mix_to_mono(&stereo, 2), vec![150, -150, 500]);
        assert_eq!(mix_to_mono(&[7, -7], 1), vec![7, -7]);
    }

    #[test]
    fn resample_changes_length_and_keeps_dc_level() {
        let flat = vec![1234i16; 4_800];
        let out = resample(&flat, 48_000, 16_000);
        assert_eq!(out.len(), 1_600);
        assert!(out.iter().all(|s| *s == 1234));
    }

    #[test]
    fn resample_with_equal_rates_is_the_identity() {
        let pcm = vec![5i16, -5, 9, 3];
        assert_eq!(resample(&pcm, 16_000, 16_000), pcm);
    }

    #[test]
    fn a_slow_ramp_resamples_without_new_extremes() {
        let ramp: Vec<i16> = (0..100).map(|i| i * 100).collect::<Vec<_>>();
        let out = resample(&ramp, 16_000, 8_000);
        assert_eq!(out.len(), 50);
        assert!(out.iter().all(|s| *s >= 0 && *s <= 9_900));
    }

    #[test]
    fn f32_clips_into_i16_range() {
        assert_eq!(
            f32_to_i16(&[0.0, 1.0, -1.0, 2.0]),
            vec![0, i16::MAX, -i16::MAX, i16::MAX]
        );
    }

    #[test]
    fn u16_midpoint_maps_to_zero() {
        assert_eq!(u16_to_i16(&[32_768, 32_767, 65_535]), vec![0, -1, i16::MAX]);
    }

    #[test]
    fn an_exact_device_name_wins_over_a_case_insensitive_one() {
        let available = vec!["USB Mic".to_owned(), "usb mic".to_owned()];
        assert_eq!(match_device("input", "USB Mic", &available).unwrap(), 0);
        assert_eq!(match_device("input", "usb mic", &available).unwrap(), 1);
    }

    #[test]
    fn a_device_name_matches_without_case() {
        let available = vec!["Built-in Audio".to_owned(), "Studio Mic".to_owned()];
        assert_eq!(match_device("input", "studio mic", &available).unwrap(), 1);
        assert_eq!(match_device("input", "STUDIO MIC", &available).unwrap(), 1);
    }

    #[test]
    fn an_unknown_device_names_the_request_and_the_alternatives() {
        let available = vec!["Built-in Audio".to_owned(), "Studio Mic".to_owned()];
        let err = match_device("input", "Headset", &available).unwrap_err();
        assert!(err.contains("Headset"), "{err}");
        assert!(err.contains("Studio Mic"), "{err}");
        assert!(err.contains("Built-in Audio"), "{err}");
        let err = match_device("input", "Headset", &[]).unwrap_err();
        assert!(err.contains("none"), "{err}");
    }

    #[test]
    fn the_default_device_is_listed_first() {
        let names = vec!["B".to_owned(), "A".to_owned(), "C".to_owned()];
        assert_eq!(default_first(names.clone(), Some("B")), vec!["B", "A", "C"]);
        assert_eq!(default_first(names.clone(), Some("C")), vec!["C", "B", "A"]);
        assert_eq!(default_first(names, None), vec!["B", "A", "C"]);
        assert_eq!(
            default_first(vec!["B".to_owned()], Some("A")),
            vec!["A", "B"]
        );
    }

    fn gate() -> SilenceStop {
        SilenceStop::from_config(&VoiceConfig::default())
    }

    fn tone(ms: u64, amplitude: f32, rate: u32) -> Vec<i16> {
        let samples = (ms as u32 * rate / 1_000) as usize;
        (0..samples)
            .map(|i| {
                let phase = (i as f64 * 0.08).sin();
                (phase * f64::from(i16::MAX) * f64::from(amplitude)) as i16
            })
            .collect()
    }

    fn chunks(pcm: &[i16], frame: usize) -> Vec<Vec<i16>> {
        pcm.chunks(frame).map(<[i16]>::to_vec).collect()
    }

    /// The capture loop's decision without a microphone: the same chunks, the same stop rule,
    /// the same cap.
    fn record_stream(stop: &SilenceStop, chunks: &[Vec<i16>], cap: usize, rate: u32) -> Vec<i16> {
        let mut pcm = Vec::new();
        for chunk in chunks {
            pcm.extend_from_slice(chunk);
            if let Some(keep) = stop.keep(&pcm, rate) {
                pcm.truncate(keep);
                break;
            }
            if pcm.len() >= cap {
                pcm.truncate(cap);
                break;
            }
        }
        pcm
    }

    #[test]
    fn a_take_ends_when_the_speaker_stops() {
        let rate = 16_000;
        let mut stream = chunks(&vec![0i16; rate as usize], 160);
        stream.extend(chunks(&tone(600, 0.5, rate), 160));
        stream.extend(chunks(&vec![0i16; 10 * rate as usize], 160));
        let take = record_stream(&gate(), &stream, 8 * rate as usize, rate);
        assert_eq!(
            take.len(),
            (1_000 + 600 + 200) as usize * rate as usize / 1_000,
            "speech plus the hangover, not the 8 s cap"
        );
    }

    #[test]
    fn silence_only_still_runs_to_the_cap() {
        let rate = 16_000;
        let stream = chunks(&vec![0i16; 10 * rate as usize], 160);
        let cap = 8 * rate as usize;
        let take = record_stream(&gate(), &stream, cap, rate);
        assert_eq!(take.len(), cap);
        assert!(take.iter().all(|sample| *sample == 0));
    }

    #[test]
    fn a_late_speaker_is_not_truncated() {
        let rate = 16_000;
        let mut stream = chunks(&vec![0i16; 6 * rate as usize], 160);
        stream.extend(chunks(&tone(500, 0.5, rate), 160));
        stream.extend(chunks(&vec![0i16; 10 * rate as usize], 160));
        let cap = 8 * rate as usize;
        let take = record_stream(&gate(), &stream, cap, rate);
        assert_eq!(
            take.len(),
            (6_000 + 500 + 200) as usize * rate as usize / 1_000
        );
        assert!(
            take.len() < cap,
            "still stops before the cap: {}",
            take.len()
        );
    }

    #[test]
    fn the_take_keeps_the_frames_from_before_the_gate_opened() {
        let rate = 16_000;
        let quiet: Vec<i16> = (0..rate as usize)
            .map(|i| if (i / 8) % 2 == 0 { 6 } else { -6 })
            .collect();
        let mut stream = chunks(&quiet, 160);
        stream.extend(chunks(&tone(600, 0.5, rate), 160));
        stream.extend(chunks(&vec![0i16; 10 * rate as usize], 160));
        let take = record_stream(&gate(), &stream, 8 * rate as usize, rate);
        assert!(
            take.len() > quiet.len(),
            "the pre-roll and the speech are both kept: {}",
            take.len()
        );
        assert_eq!(
            &take[..quiet.len()],
            &quiet[..],
            "pre-roll: every frame before the gate opened"
        );
    }

    #[test]
    fn a_configured_device_keeps_the_built_in_engine() {
        let config = VoiceConfig {
            input_device: Some("Studio Mic".into()),
            ..Default::default()
        };
        assert!(
            matches!(DeviceSource::new(&config), DeviceSource::BuiltIn(_)),
            "the named device must be resolved, never replaced by the helper"
        );
    }

    #[test]
    fn the_configured_device_is_carried_into_the_source() {
        let config = VoiceConfig {
            input_device: Some("Studio Mic".into()),
            ..Default::default()
        };
        assert_eq!(
            CpalSource::start(&config).device.as_deref(),
            Some("Studio Mic")
        );
        let config = VoiceConfig::default();
        assert!(CpalSource::start(&config).device.is_none());
    }

    #[test]
    #[ignore = "hardware test: opens the machine's input devices by name"]
    fn a_named_input_device_opens_and_an_unknown_one_lists_the_alternatives() {
        let Some(default) = probe_capture() else {
            return;
        };
        assert!(open_input(Some(&default)).is_ok());
        let err = open_input(Some("No Such Microphone"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("No Such Microphone"), "{err}");
        assert!(err.contains(&default), "{err}");
    }

    fn live() -> (mpsc::Sender<LiveMsg>, mpsc::Receiver<LiveMsg>) {
        mpsc::channel()
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(60)
    }

    #[test]
    fn a_take_that_never_arrives_is_an_error_not_a_wait() {
        let (tx, rx) = live();
        let over = AtomicBool::new(false);
        let mut tapped = 0usize;
        let started = Instant::now();
        let result = wait_for_take(
            &rx,
            soon(),
            &over,
            &mut |_| tapped += 1,
            &CancelToken::new(),
        );
        assert!(
            matches!(result, Err(VoiceError::NoDevice(_))),
            "a silent capture thread must not become an endless wait: {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "it must give up promptly"
        );
        assert_eq!(tapped, 0);
        drop(tx);
    }

    #[test]
    fn the_take_is_returned_and_the_chunks_before_it_are_tapped() {
        let (tx, rx) = live();
        let over = AtomicBool::new(false);
        let mut tapped: Vec<i16> = Vec::new();
        tx.send(LiveMsg::Chunk(vec![1, 2])).unwrap();
        tx.send(LiveMsg::Chunk(vec![3])).unwrap();
        tx.send(LiveMsg::Done(vec![1, 2, 3, 4])).unwrap();
        let take = wait_for_take(
            &rx,
            soon(),
            &over,
            &mut |chunk| tapped.extend_from_slice(chunk),
            &CancelToken::new(),
        )
        .expect("the take was sent");
        assert_eq!(take, vec![1, 2, 3, 4]);
        assert_eq!(tapped, vec![1, 2, 3]);
    }

    #[test]
    fn chunks_still_queued_after_the_take_ended_are_drained_not_captioned() {
        let (tx, rx) = live();
        // The thread marks the take over before sending it, exactly as `record_streaming` does.
        let over = AtomicBool::new(true);
        let mut tapped = 0usize;
        tx.send(LiveMsg::Chunk(vec![1, 2])).unwrap();
        tx.send(LiveMsg::Done(vec![1, 2])).unwrap();
        let take = wait_for_take(
            &rx,
            soon(),
            &over,
            &mut |_| tapped += 1,
            &CancelToken::new(),
        )
        .expect("the take was sent");
        assert_eq!(take, vec![1, 2]);
        assert_eq!(tapped, 0, "the backlog is history, not speech");
    }

    #[test]
    fn a_cancelled_consumer_stops_waiting() {
        let (_tx, rx) = live();
        let cancel = CancelToken::new();
        cancel.cancel();
        let result = wait_for_take(&rx, soon(), &AtomicBool::new(false), &mut |_| {}, &cancel);
        assert!(matches!(result, Err(VoiceError::Cancelled)), "{result:?}");
    }

    #[test]
    fn an_input_device_that_cannot_open_is_named_in_the_error() {
        let config = VoiceConfig {
            input_device: Some("No Such Microphone".into()),
            ..Default::default()
        };
        let mut source = CpalSource::start(&config);
        let err = source
            .record_streaming(200, &CancelToken::new(), &mut |_| {})
            .expect_err("a device that is not there cannot record");
        let text = err.to_string();
        assert!(text.contains("No Such Microphone"), "{text}");
    }

    #[test]
    #[ignore = "hardware test: records from the machine's microphone for 1.5 s"]
    fn the_live_tap_delivers_chunks_while_the_microphone_is_open() {
        if probe_capture().is_none() {
            return;
        }
        let config = VoiceConfig::default();
        let mut source = CpalSource::start(&config);
        let mut chunks = 0usize;
        let take = source
            .record_streaming(1_500, &CancelToken::new(), &mut |chunk: &[i16]| {
                if !chunk.is_empty() {
                    chunks += 1;
                }
            })
            .expect("the live path must capture from the default microphone");
        assert!(
            chunks >= 1,
            "the tap must deliver audio, not only the final take"
        );
        assert!(!take.is_empty(), "a 1.5 s take is not empty");
    }

    #[test]
    #[ignore = "hardware test: enumerates the machine's input devices"]
    fn input_devices_lists_the_machine_default_first() {
        let names = input_devices().expect("enumeration must not fail");
        if let Some(default) = probe_capture() {
            assert_eq!(names.first().map(String::as_str), Some(default.as_str()));
        }
    }

    fn speech_like(len: usize) -> Vec<i16> {
        (0..len)
            .map(|index| (f32::sin(index as f32 * 0.31) * 3_000.0) as i16)
            .collect()
    }

    #[test]
    fn a_pinned_full_scale_take_is_dead_audio() {
        let take = vec![i16::MAX; 160];
        assert!(
            dead_audio(&take, 16_000).is_some(),
            "a stream pinned at full scale is a backend fault, not a loud room"
        );
    }

    #[test]
    fn a_take_that_repeats_one_value_is_dead_audio() {
        // A real microphone moves every sample; only a stalled backend holds one value.
        let take = vec![1_000_i16; 320];
        let why = dead_audio(&take, 16_000).expect("a held value must be rejected");
        assert!(
            why.contains("repeats"),
            "the reason must name the shape: {why}"
        );
    }

    #[test]
    fn silence_is_not_dead_audio() {
        let take = vec![0_i16; 16_000];
        assert!(
            dead_audio(&take, 16_000).is_none(),
            "a quiet room is a normal take, not a device fault"
        );
    }

    #[test]
    fn ordinary_speech_is_not_dead_audio() {
        assert!(dead_audio(&speech_like(16_000), 16_000).is_none());
    }

    #[test]
    fn an_empty_take_is_named_by_what_happened_to_it() {
        let stripped = dead_take(&[], true, 16_000).expect("an empty take is an error");
        assert!(stripped.contains("artefact"), "{stripped}");
        let plain = dead_take(&[], false, 16_000).expect("an empty take is an error");
        assert!(plain.contains("no samples"), "{plain}");
    }

    #[test]
    fn an_all_zero_take_is_a_suspended_device_not_a_silent_operator() {
        let take = vec![0_i16; 16_000];
        let why = dead_take(&take, false, 16_000)
            .expect("a whole take of exact zeros is a device fault, not a quiet room");
        assert!(why.contains("every sample is zero"), "{why}");
        // The head-strip path keeps its own verdict: exact zeros are not dead *audio*.
        assert!(dead_audio(&take, 16_000).is_none());
    }

    #[test]
    fn a_take_with_mic_noise_around_silence_is_accepted() {
        // A live microphone in a quiet room: mostly near-zero, never exactly zero
        // throughout. That take is silence the operator chose, and stays one.
        let mut take = vec![0_i16; 16_000];
        for (index, sample) in take.iter_mut().enumerate() {
            *sample = ((index % 7) as i16) - 3;
        }
        assert!(dead_take(&take, false, 16_000).is_none());
    }

    #[test]
    fn a_speech_take_is_accepted() {
        assert!(dead_take(&speech_like(16_000), false, 16_000).is_none());
    }

    #[test]
    fn a_wedged_capture_thread_times_out_instead_of_hanging_join() {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _done = done_tx;
            let _ = release_rx.recv();
        });

        let started = Instant::now();
        let err = join_with_timeout(handle, &done_rx, Duration::from_millis(50))
            .expect_err("a wedged thread must time out");
        assert!(matches!(err, VoiceError::NoDevice(_)), "{err:?}");
        assert!(
            err.to_string().contains("did not exit in time"),
            "error should explain the timeout: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "bounded join must return promptly"
        );
        let _ = release_tx.send(());
    }

    #[test]
    fn a_finishing_capture_thread_joins_cleanly_within_timeout() {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _done = done_tx;
        });
        join_with_timeout(handle, &done_rx, Duration::from_secs(1))
            .expect("a healthy thread must join cleanly");
    }

    #[test]
    fn a_panicking_capture_thread_still_signals_completion_without_hanging() {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _done = done_tx;
            panic!("simulated backend panic");
        });
        join_with_timeout(handle, &done_rx, Duration::from_secs(1))
            .expect("dropping the guard on panic must unblock the bounded join");
    }

    #[test]
    fn finish_streaming_preserves_cancel_and_surfaces_join_timeout_on_ok_take() {
        let join_err = || VoiceError::NoDevice("wedged".into());
        assert!(matches!(
            finish_streaming(Err(VoiceError::Cancelled), Err(join_err())),
            Err(VoiceError::Cancelled)
        ));
        assert!(matches!(
            finish_streaming(Err(VoiceError::NoDevice("capture".into())), Err(join_err())),
            Err(VoiceError::NoDevice(msg)) if msg == "capture"
        ));
        assert!(matches!(
            finish_streaming(Ok(vec![1, 2]), Err(join_err())),
            Err(VoiceError::NoDevice(msg)) if msg == "wedged"
        ));
        assert_eq!(
            finish_streaming(Ok(vec![1, 2]), Ok(())).unwrap(),
            vec![1, 2]
        );
    }

    #[test]
    fn resample_handles_zero_sample_rates_without_panicking() {
        assert!(resample(&[100, 200], 0, 16_000).is_empty());
        assert!(resample(&[100, 200], 16_000, 0).is_empty());
    }

    #[test]
    fn silence_stop_handles_high_sample_rates_above_u16_max() {
        let rate = 96_000u32;
        let stop = SilenceStop {
            absolute: 0.05,
            ratio: 2.0,
            min_speech_ms: 100,
            hangover_ms: 100,
            end_pause_ms: 260,
            no_speech_ms: 1_000,
        };
        // 150ms silence + 200ms speech + 400ms trailing silence at 96 kHz.
        let mut pcm = vec![0i16; (rate as usize * 150) / 1000];
        pcm.extend(vec![10_000i16; (rate as usize * 200) / 1000]);
        pcm.extend(vec![0i16; (rate as usize * 400) / 1000]);
        assert!(stop.speech_started(&pcm, rate));
        let keep = stop
            .keep(&pcm, rate)
            .expect("speech end should be detected at 96 kHz");
        assert!(keep < pcm.len() && keep > (rate as usize * 350) / 1000);
    }
}
