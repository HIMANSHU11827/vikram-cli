use crate::{StageStatus, SttProvider, TtsProvider, VoiceConfig, VoiceError, VoiceStatus};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The install hint a missing voice helper gets. No helper is installed by us.
pub fn install_hint(name: &str) -> &'static str {
    match name {
        "parecord" | "paplay" => "apt install pulseaudio-utils",
        "arecord" | "aplay" => "apt install alsa-utils",
        "piper" => "install piper and put it on PATH (operator-supplied voice model)",
        "espeak-ng" => "apt install espeak-ng",
        "timeout" => "install GNU coreutils",
        _ => "install it and keep it on PATH",
    }
}

pub fn missing_tool_message(name: &str) -> String {
    format!("{name} not found; {}", install_hint(name))
}

pub fn which(name: &str) -> Option<PathBuf> {
    if name.trim().is_empty() {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

pub fn first_available(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find(|name| which(name).is_some())
        .map(|name| (*name).to_owned())
}

pub fn probe(config: &VoiceConfig) -> VoiceStatus {
    // The browser bridge captures the microphone in the page, so a missing local input device is
    // not a problem for it; saying so keeps `voice status` from calling a working setup broken.
    let capture = if SttProvider::parse(&config.stt_provider).is_some_and(SttProvider::is_webspeech)
    {
        StageStatus::Ready("not used: webspeech records in the browser".into())
    } else if let Some(device) = crate::capture::probe_capture() {
        StageStatus::Ready(format!("built-in cpal ({device})"))
    } else if let Some(helper) = first_available(&[
        config.capture_helper.as_str(),
        config.capture_fallback.as_str(),
    ]) {
        StageStatus::Degraded(format!("no cpal input device; falling back to {helper}"))
    } else {
        StageStatus::Missing(format!(
            "no cpal input device and {} / {} not found",
            config.capture_helper, config.capture_fallback
        ))
    };
    // A cloud provider is reported as that provider, including the exact thing to fix when it
    // cannot run; the local chain is only probed when it is the one that will run.
    let asr = match SttProvider::parse(&config.stt_provider) {
        Some(SttProvider::WebSpeech) => crate::webspeech::probe_webspeech(config),
        Some(provider) if provider.is_cloud() => crate::cloud_stt::probe_cloud_stt(config),
        _ => crate::asr::probe_asr(config),
    };
    let tts = match TtsProvider::parse(&config.tts_provider) {
        Some(TtsProvider::ElevenLabs) => crate::cloud_tts::probe_cloud_tts(config),
        Some(TtsProvider::OpenAi | TtsProvider::Custom) => {
            crate::cloud_tts::probe_openai_tts(config)
        }
        Some(TtsProvider::Cartesia) => crate::cloud_tts::probe_cartesia_tts(config),
        Some(TtsProvider::Kokoro) => crate::kokoro::probe_kokoro_tts(config),
        _ => probe_local_tts(config),
    };
    let wake = crate::wake::probe_acoustic_wake(config);
    let voice_id = crate::voice_id::probe_voice_id(config);
    let playback = if let Some(device) = crate::player::probe_playback() {
        StageStatus::Ready(format!("built-in cpal output ({device})"))
    } else if let Some(helper) = first_available(&[
        config.player_helper.as_str(),
        config.player_fallback.as_str(),
    ]) {
        StageStatus::Degraded(format!("no cpal output device; falling back to {helper}"))
    } else {
        StageStatus::Missing(format!(
            "no cpal output device and {} / {} not found",
            config.player_helper, config.player_fallback
        ))
    };
    VoiceStatus {
        enabled: config.enabled,
        mic_profile: config.mic_profile,
        degraded: capture.is_degraded()
            || asr.is_degraded()
            || tts.is_degraded()
            || playback.is_degraded()
            || (config.wake_acoustic && wake.is_degraded())
            || (config.voice_id_enabled && voice_id.is_degraded()),
        capture,
        asr,
        tts,
        playback,
        wake,
        voice_id,
        notes: Vec::new(),
    }
}

/// The vikram voice, probed: piper with a voice model when both are there. No silent
/// substitution: when no voice model is present the probe reports what to install instead of a
/// robotic fallback, unless `tts_fallback` explicitly names a fallback tool on PATH.
pub(crate) fn probe_local_tts(config: &VoiceConfig) -> StageStatus {
    let voice = crate::session::pick_voice(config.tts_voice.as_deref());
    let piper = which(&config.tts_helper).is_some();
    let explicit_fallback =
        !config.tts_fallback.trim().is_empty() && which(&config.tts_fallback).is_some();
    match (piper, voice) {
        (true, Some(voice)) => {
            StageStatus::Ready(format!("{} with {}", config.tts_helper, voice.display()))
        }
        (false, Some(_)) => StageStatus::Missing(missing_tool_message(&config.tts_helper)),
        (_, None) if explicit_fallback => StageStatus::Degraded(format!(
            "no {} voice model; explicit {} fallback",
            config.tts_helper, config.tts_fallback
        )),
        (_, None) => StageStatus::Missing(format!(
            "no {} voice model; download a Piper voice or set tts_voice{}",
            config.tts_helper,
            if piper {
                String::new()
            } else {
                format!(", and {}", missing_tool_message(&config.tts_helper))
            }
        )),
    }
}

/// Run one helper with bounded output and a deadline. `input` is written on a detached thread so
/// a wedged helper cannot block the write past the deadline. A cancel observed mid-run kills the
/// helper and returns [`VoiceError::Cancelled`] instead of waiting the helper out.
pub(crate) fn run_cancellable(
    program: &str,
    args: &[&str],
    input: Option<&[u8]>,
    timeout_secs: u64,
    cancel: &crate::CancelToken,
) -> Result<Vec<u8>, VoiceError> {
    run_with(program, args, input, timeout_secs, Some(cancel))
}

fn run_with(
    program: &str,
    args: &[&str],
    input: Option<&[u8]>,
    timeout_secs: u64,
    cancel: Option<&crate::CancelToken>,
) -> Result<Vec<u8>, VoiceError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| spawn_failure(program, err))?;

    if let Some(data) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        if let Some(cancel) = cancel
            && cancel.is_cancelled()
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(VoiceError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child
                    .wait_with_output()
                    .map_err(|err| VoiceError::Helper(format!("`{program}`: {err}")))?;
                if status.success() {
                    return Ok(output.stdout);
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = stderr.trim();
                return Err(VoiceError::Helper(if detail.is_empty() {
                    format!("`{program}` exited {status}")
                } else {
                    format!("`{program}` exited {status}: {detail}")
                }));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(VoiceError::Timeout(timeout_secs));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(VoiceError::Helper(format!("`{program}`: {err}"))),
        }
    }
}

/// A spawned helper that is killed and reaped on drop, so no path out of [`stream_piped`] can
/// leave a child running.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_failure(program: &str, err: std::io::Error) -> VoiceError {
    if err.kind() == std::io::ErrorKind::NotFound {
        VoiceError::MissingHelper(missing_tool_message(program))
    } else {
        VoiceError::Helper(format!("cannot run `{program}`: {err}"))
    }
}

/// A streaming pipe that failed. `player_failed` is true when the consumer itself did not run
/// (no audio server, a flag it rejects), which means nothing was heard and the caller can safely
/// speak again through the file path. `bytes` is how much reached the player's stdin.
pub(crate) struct PipeFailure {
    pub error: VoiceError,
    pub bytes: u64,
    pub player_failed: bool,
}

/// Pipe `producer`'s stdout straight into `consumer`'s stdin, so the player starts on the first
/// samples the producer emits instead of waiting for a finished file. `text` is written to the
/// producer's stdin. Both children are killed on cancel, on timeout and on every early return;
/// the reader and writer run on their own threads so a wedged process can never block the
/// cancel poll.
pub(crate) fn stream_piped(
    producer: (&str, &[String]),
    consumer: (&str, &[String]),
    text: &str,
    timeout_secs: u64,
    cancel: &crate::CancelToken,
) -> Result<(), PipeFailure> {
    const POLL: Duration = Duration::from_millis(50);
    const CHUNK: usize = 8 * 1024;
    // Two buffers in flight: enough to keep the player fed across a slow write without holding a
    // whole reply in memory.
    const PENDING: usize = 8;

    let (producer_program, producer_args) = producer;
    let (consumer_program, consumer_args) = consumer;
    let fail = |error: VoiceError, bytes: u64, player_failed: bool| PipeFailure {
        error,
        bytes,
        player_failed,
    };

    let producer_child = Command::new(producer_program)
        .args(producer_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| fail(spawn_failure(producer_program, err), 0, false))?;
    let mut producer_child = ChildGuard(producer_child);
    let consumer_child = Command::new(consumer_program)
        .args(consumer_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| fail(spawn_failure(consumer_program, err), 0, true))?;
    let mut consumer_child = ChildGuard(consumer_child);

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    // The reader owns the producer's stdout; the writer owns the consumer's stdin and closes it
    // on exit, which is the EOF the player waits for.
    let (audio_tx, audio_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(PENDING);
    let (play_tx, play_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(PENDING);

    std::thread::scope(|scope| -> Result<(), PipeFailure> {
        // Both stderr pipes are drained: a helper that writes a screenful of warnings must not
        // block on a full pipe and wedge the stream.
        let producer_err = producer_child.0.stderr.take().map(|mut err| {
            scope.spawn(move || {
                let mut text = String::new();
                let _ = err.read_to_string(&mut text);
                text
            })
        });
        let consumer_err = consumer_child.0.stderr.take().map(|mut err| {
            scope.spawn(move || {
                let mut text = String::new();
                let _ = err.read_to_string(&mut text);
                text
            })
        });

        if let Some(mut out) = producer_child.0.stdout.take() {
            scope.spawn(move || {
                let mut buffer = vec![0u8; CHUNK];
                loop {
                    match out.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            if audio_tx.send(buffer[..read].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
        if let Some(mut sink) = consumer_child.0.stdin.take() {
            scope.spawn(move || {
                while let Ok(chunk) = play_rx.recv() {
                    if sink.write_all(&chunk).is_err() {
                        return;
                    }
                }
                let _ = sink.flush();
            });
        }
        if let Some(mut input) = producer_child.0.stdin.take() {
            let bytes = text.as_bytes().to_vec();
            scope.spawn(move || {
                let _ = input.write_all(&bytes);
            });
        }

        let mut piped = 0u64;
        // The main thread only moves buffers and polls: every blocking call is on a child thread,
        // so a cancel lands within one poll interval.
        let mut stop = |error: VoiceError, player_failed: bool, piped: u64| {
            let _ = producer_child.0.kill();
            let _ = consumer_child.0.kill();
            fail(error, piped, player_failed)
        };
        loop {
            if cancel.is_cancelled() {
                return Err(stop(VoiceError::Cancelled, false, piped));
            }
            if Instant::now() >= deadline {
                return Err(stop(VoiceError::Timeout(timeout_secs), false, piped));
            }
            let chunk = match audio_rx.recv_timeout(POLL) {
                Ok(chunk) => chunk,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                // The producer reached EOF and dropped its sender.
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            piped += chunk.len() as u64;
            let mut chunk = chunk;
            loop {
                if cancel.is_cancelled() {
                    return Err(stop(VoiceError::Cancelled, false, piped));
                }
                if Instant::now() >= deadline {
                    return Err(stop(VoiceError::Timeout(timeout_secs), false, piped));
                }
                match play_tx.try_send(chunk) {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TrySendError::Full(back)) => {
                        chunk = back;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    // The writer is gone, so the player stopped reading.
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
        }
        drop(play_tx);
        // `stop` holds the children; it has to go before they can be waited on.
        drop(stop);
        // Waiting is ordered: the player only exits once its stdin is closed by the writer, and
        // the producer only exits once its own stdin is closed by the text thread.
        drop(audio_rx);
        let producer_status = producer_child.0.wait();
        let consumer_status = consumer_child.0.wait();
        let producer_stderr = producer_err.map(|handle| handle.join().unwrap_or_default());
        let consumer_stderr = consumer_err.map(|handle| handle.join().unwrap_or_default());

        if let Ok(status) = &consumer_status
            && !status.success()
        {
            let detail = consumer_stderr.unwrap_or_default();
            let detail = detail.trim();
            return Err(fail(
                VoiceError::Helper(if detail.is_empty() {
                    format!("`{consumer_program}` exited {status}")
                } else {
                    format!("`{consumer_program}` exited {status}: {detail}")
                }),
                piped,
                true,
            ));
        }
        if let Ok(status) = &producer_status
            && !status.success()
        {
            let detail = producer_stderr.unwrap_or_default();
            let detail = detail.trim();
            return Err(fail(
                VoiceError::Helper(if detail.is_empty() {
                    format!("`{producer_program}` exited {status}")
                } else {
                    format!("`{producer_program}` exited {status}: {detail}")
                }),
                piped,
                false,
            ));
        }
        Ok(())
    })
}

pub(crate) fn pcm_from_bytes(bytes: &[u8]) -> Result<Vec<i16>, VoiceError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(VoiceError::InvalidAudio(
            "raw PCM has an odd byte count".into(),
        ));
    }
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| i16::from_le_bytes(*chunk))
        .collect())
}

/// Test-only now that ASR writes no temporary WAV: the engine takes samples in memory.
#[cfg(test)]
pub(crate) fn write_wav(path: &Path, pcm: &[i16], sample_rate: u16) -> Result<(), VoiceError> {
    fs::write(path, wav_bytes(pcm, sample_rate))
        .map_err(|err| VoiceError::Helper(format!("write {}: {err}", path.display())))
}

/// WAV bytes in memory: a cloud reply arrives as raw PCM and has to become WAV bytes for the
/// player without a scratch file in between.
pub(crate) fn wav_bytes(pcm: &[i16], sample_rate: u16) -> Vec<u8> {
    let data_len = pcm.len() * 2;
    let mut bytes = Vec::with_capacity(44 + data_len);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&u32::from(sample_rate).to_le_bytes());
    bytes.extend_from_slice(&(u32::from(sample_rate) * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in pcm {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

/// A scratch directory that is removed on drop, including on error paths.
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn new() -> Result<Self, VoiceError> {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("vikram-voice-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&path)
            .map_err(|err| VoiceError::Helper(format!("create {}: {err}", path.display())))?;
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_conversion_handles_little_endian_and_rejects_odd_lengths() {
        assert_eq!(
            pcm_from_bytes(&[0x00, 0x80, 0xff, 0x7f]).unwrap(),
            vec![i16::MIN, i16::MAX]
        );
        assert!(pcm_from_bytes(&[1]).is_err());
    }

    #[test]
    fn wav_header_matches_the_pcm_it_wraps() {
        let scratch = Scratch::new().unwrap();
        let path = scratch.path().join("t.wav");
        write_wav(&path, &[1, -2, 3], 16_000).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 6);
        assert_eq!(bytes.len(), 50);
    }

    #[test]
    fn scratch_directory_disappears_on_drop() {
        let path = {
            let scratch = Scratch::new().unwrap();
            scratch.path().to_owned()
        };
        assert!(!path.exists());
    }

    #[test]
    fn missing_helper_names_an_install_hint() {
        let text = missing_tool_message("piper");
        assert!(text.contains("piper"));
        assert!(text.contains("install"));
    }

    #[test]
    fn a_pipe_delivers_the_producers_output_to_the_consumer() {
        let cancel = crate::CancelToken::new();
        let producer = ("cat", &[][..]);
        let consumer = ("cat", &[][..]);
        stream_piped(producer, consumer, "the reply goes here", 10, &cancel)
            .unwrap_or_else(|failure| panic!("pipe failed: {}", failure.error));
    }

    #[test]
    fn a_consumer_that_never_ran_is_blamed_on_the_consumer() {
        let cancel = crate::CancelToken::new();
        let producer = ("cat", &[][..]);
        let consumer = ("false", &[][..]);
        let failure = stream_piped(producer, consumer, "text", 10, &cancel)
            .expect_err("a player that exits non-zero is a failure");
        assert!(
            failure.player_failed,
            "the player failed, so the caller may safely fall back to the WAV path"
        );
        assert!(matches!(failure.error, VoiceError::Helper(_)));
    }

    #[test]
    fn a_producer_that_fails_is_not_blamed_on_the_player() {
        let cancel = crate::CancelToken::new();
        let producer = ("false", &[][..]);
        let consumer = ("cat", &[][..]);
        let failure = stream_piped(producer, consumer, "text", 10, &cancel)
            .expect_err("a producer that exits non-zero is a failure");
        assert!(!failure.player_failed);
        assert!(matches!(failure.error, VoiceError::Helper(_)));
    }

    #[test]
    fn a_cancel_ends_the_pipe_and_kills_both_children() {
        let cancel = crate::CancelToken::new();
        let trigger = cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            trigger.cancel();
        });
        let producer = ("yes", &[][..]);
        let consumer = ("cat", &[][..]);
        let started = Instant::now();
        let failure = stream_piped(producer, consumer, "text", 10, &cancel)
            .expect_err("an endless producer only ends through the cancel");
        canceller.join().unwrap();
        assert!(matches!(failure.error, VoiceError::Cancelled));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a cancel must land promptly, not wait the producer out"
        );
    }
}
