use crate::aec::{DEFAULT_RENDER_REFERENCE_SECS, RenderReference};
use crate::cancel::CancelToken;
use crate::capture::DeviceSource;
use crate::cloud_stt::CloudRecognizer;
use crate::cloud_tts::{CartesiaSynth, CloudSynth, OpenAiSynth};
use crate::helpers::{
    Scratch, first_available, missing_tool_message, pcm_from_bytes, run_cancellable, which,
};
use crate::kokoro::KokoroSynth;
use crate::piper::{ResidentError, ResidentPiper};
use crate::player::DevicePlayer;
use crate::vad::{chunk_rms, detect_speech, is_loud};
use crate::webspeech::WebSpeechRecognizer;
use crate::{
    AsrEngine, Result, StageStatus, SttProvider, TtsProvider, VoiceConfig, VoiceError, VoiceStatus,
    probe,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

/// One bounded capture. Implementations must return 16 kHz mono s16le samples.
pub trait AudioSource: Send {
    fn record(&mut self, max_ms: u64) -> Result<Vec<i16>>;

    /// Capture with cooperative cancellation. The default checks once and delegates; engines
    /// that can abort mid-capture override this so a cancel lands within one poll interval.
    fn record_cancellable(&mut self, max_ms: u64, cancel: &CancelToken) -> Result<Vec<i16>> {
        cancel.check()?;
        self.record(max_ms)
    }

    /// Capture with a live tap: `on_chunk` sees config-rate mono samples as they arrive, and the
    /// return value is the whole take, trimmed and resampled exactly as
    /// [`record_cancellable`](Self::record_cancellable) returns it. The default records the take
    /// and hands it over once — a source that cannot stream still works, it just produces a
    /// caption only after the speaker has stopped.
    fn record_streaming(
        &mut self,
        max_ms: u64,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[i16]),
    ) -> Result<Vec<i16>> {
        let pcm = self.record_cancellable(max_ms, cancel)?;
        on_chunk(&pcm);
        Ok(pcm)
    }
}

/// Where a session is in its listen → transcribe → speak cycle. Idle is both the start and
/// the abort state: any cancelled or failed stage returns here before the error surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoicePhase {
    Idle,
    Capturing,
    Transcribing,
    Speaking,
}

/// Turn speech into text. `Ok(None)` means silence or an empty transcript, not failure.
pub trait Recognizer: Send {
    fn transcribe(&mut self, pcm: &[i16]) -> Result<Option<String>>;

    /// Transcribe with cooperative cancellation. Engines that can abort mid-inference override
    /// this; the default checks once and delegates.
    fn transcribe_cancellable(
        &mut self,
        pcm: &[i16],
        cancel: &crate::CancelToken,
    ) -> Result<Option<String>> {
        cancel.check()?;
        self.transcribe(pcm)
    }

    /// True when this engine transcribes the local take. The browser bridge captures in the
    /// page, so a session asks it for a transcript without opening a microphone first.
    fn captures_audio(&self) -> bool {
        true
    }

    /// Transcribe with the built-in chain, whatever provider is selected. Used after a bridge
    /// already failed, so a fallback does not open a second browser window; engines without a
    /// bridge simply transcribe.
    fn transcribe_local(
        &mut self,
        pcm: &[i16],
        cancel: &crate::CancelToken,
    ) -> Result<Option<String>> {
        self.transcribe_cancellable(pcm, cancel)
    }

    /// Degrade notes accumulated at run time (engine failures, fallbacks taken). Taking them
    /// clears them; the session merges them into `VoiceStatus` instead of swallowing them.
    fn notes(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// An engine that can caption a growing buffer while the operator is still speaking.
///
/// Kept apart from [`Recognizer`] on purpose: captioning is only honest on an engine that can
/// run on a partial take, and the local engine owns the partial path. A session
/// whose recognizer does not implement this has no [`VoiceSession::listen_live`] at all rather
/// than one that never fires.
pub trait Captioner {
    /// The transcript of the audio so far. A buffer too short to hold a word is an empty
    /// caption, not an error.
    fn transcribe_partial(&mut self, pcm: &[i16]) -> Result<String>;

    /// Pay the one-time model load before the microphone opens. A first caption that has to
    /// compile GPU kernels stalls capture for tens of seconds on an integrated GPU, which reads
    /// to the operator as a hung microphone.
    fn warm(&mut self) -> Result<()> {
        Ok(())
    }
}

/// The built-in chain captions through the local engine's partial path; `AsrEngine::transcribe_partial`
/// is the inherent method that already refuses to download mid-stream.
impl Captioner for AsrEngine {
    fn transcribe_partial(&mut self, pcm: &[i16]) -> Result<String> {
        // Inherent method wins over the trait one, so this is the caption path, not a loop.
        AsrEngine::transcribe_partial(self, pcm)
    }

    fn warm(&mut self) -> Result<()> {
        AsrEngine::warm(self)
    }
}

/// Turn the model's reply text into WAV bytes.
pub trait Synthesizer: Send {
    /// Warm up the synthesizer (e.g. spawn a resident Piper worker) so the first
    /// spoken reply has no process-startup cold-start.
    fn warm(&self) {}

    fn synthesize(&self, text: &str) -> Result<Vec<u8>>;

    /// Synthesize with cooperative cancellation. Engines that can abort mid-run (a helper
    /// process, an inference loop) override this so a cancel lands before the clip is finished.
    fn synthesize_cancellable(&self, text: &str, cancel: &CancelToken) -> Result<Vec<u8>> {
        cancel.check()?;
        self.synthesize(text)
    }

    /// The raw-PCM producer for this reply, when the engine can hand samples to the player as it
    /// makes them instead of a finished WAV. `None` means the WAV path: synthesize, then play.
    ///
    /// Additive on purpose: every existing caller still gets WAV bytes from
    /// [`synthesize`](Self::synthesize), and an engine that cannot stream inherits this default.
    /// The session pairs the producer with the player's own raw arguments.
    fn raw_producer(&self) -> Option<RawProducer> {
        None
    }

    /// Degrade notes accumulated at run time (voice resolution, fallbacks taken). Unlike
    /// [`Recognizer::notes`] these are not taken: which voice is speaking belongs in every
    /// status, not only the first one after a failure.
    fn notes(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// A helper process that emits raw s16le mono PCM on stdout as it synthesizes, plus the rate the
/// player has to be told because a raw stream carries no header. Built by the synthesizer, which
/// knows the voice; the session supplies the player half.
pub struct RawProducer {
    pub program: String,
    pub args: Vec<String>,
    pub sample_rate: u16,
}

/// Play WAV bytes.
pub trait Player: Send {
    fn play(&mut self, wav: &[u8]) -> Result<()>;

    /// Whether this player reports live output RMS levels while playing.
    fn reports_level(&self) -> bool {
        false
    }

    /// Play with cooperative cancellation: engines that can stop mid-playback override this so
    /// a cancel lands within one poll interval instead of after the whole clip.
    fn play_cancellable(&mut self, wav: &[u8], cancel: &CancelToken) -> Result<()> {
        cancel.check()?;
        self.play(wav)
    }
}

pub struct HelperSource {
    capture: String,
    fallback: String,
    sample_rate: u16,
}

impl HelperSource {
    pub fn new(config: &VoiceConfig) -> Self {
        Self {
            capture: config.capture_helper.clone(),
            fallback: config.capture_fallback.clone(),
            sample_rate: config.sample_rate,
        }
    }
}

impl AudioSource for HelperSource {
    fn record(&mut self, max_ms: u64) -> Result<Vec<i16>> {
        self.record_cancellable(max_ms, &CancelToken::new())
    }

    fn record_cancellable(&mut self, max_ms: u64, cancel: &CancelToken) -> Result<Vec<i16>> {
        cancel.check()?;
        let helper = first_available(&[self.capture.as_str(), self.fallback.as_str()])
            .ok_or_else(|| VoiceError::MissingHelper(missing_tool_message(&self.capture)))?;
        let seconds = max_ms.div_ceil(1000).max(1).to_string();
        let rate = self.sample_rate.to_string();
        let args: Vec<&str> = if helper == "parecord" {
            vec![
                "--file-format=raw",
                "--rate",
                &rate,
                "--channels=1",
                "--endian=little",
            ]
        } else {
            vec!["-f", "S16_LE", "-r", &rate, "-c", "1"]
        };
        let mut bounded = vec!["--signal=INT", &seconds, helper.as_str()];
        bounded.extend_from_slice(&args);
        let bytes = run_cancellable(
            "timeout",
            &bounded,
            None,
            seconds.parse::<u64>().unwrap_or(30) + 2,
            cancel,
        )?;
        pcm_from_bytes(&bytes)
    }
}

/// Piper voice models already on disk: `*.onnx` under `<vikram home>/models/piper`, then under
/// `~/.local/share/piper/voices` when that directory exists. Sorted, so "the first voice" means
/// the same thing on every run. Piper also needs the `.onnx.json` beside a voice; discovery does
/// not depend on it, so a half-installed voice is still visible here.
pub fn piper_voices() -> Vec<PathBuf> {
    let mut dirs = vec![crate::models_dir().join("piper")];
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/piper/voices"));
    }
    voices_in(&dirs)
}

fn voices_in(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = dirs
        .iter()
        .flat_map(|dir| fs::read_dir(dir).into_iter().flatten())
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "onnx") && path.is_file())
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The voice to speak with: an existing configured path wins, else the first discovered voice,
/// else none (espeak-ng speaks instead). A configured path that is gone falls back rather than
/// failing the stage.
pub fn pick_voice(configured: Option<&Path>) -> Option<PathBuf> {
    pick_voice_in(configured, piper_voices())
}

fn pick_voice_in(configured: Option<&Path>, discovered: Vec<PathBuf>) -> Option<PathBuf> {
    configured
        .filter(|path| path.is_file())
        .map(Path::to_path_buf)
        .or_else(|| discovered.into_iter().next())
}

/// The voice to speak with, preferring a discovered voice whose file name carries the configured
/// language tag (`en_US-lessac-medium.onnx` for `en`), so a machine holding several voices speaks
/// the one the operator asked for instead of whichever sorts first.
pub fn pick_voice_for(configured: Option<&Path>, language: Option<&str>) -> Option<PathBuf> {
    pick_voice_for_in(configured, language, piper_voices())
}

fn pick_voice_for_in(
    configured: Option<&Path>,
    language: Option<&str>,
    discovered: Vec<PathBuf>,
) -> Option<PathBuf> {
    if let Some(path) = configured.filter(|path| path.is_file()) {
        return Some(path.to_path_buf());
    }
    if let Some(tag) = language.map(str::trim).filter(|tag| !tag.is_empty()) {
        let tag = tag.to_lowercase().replace('-', "_");
        let base = tag.split('_').next().unwrap_or(&tag).to_owned();
        for wanted in [&tag, &base] {
            if let Some(found) = discovered
                .iter()
                .find(|path| voice_language(path).starts_with(wanted.as_str()))
            {
                return Some(found.clone());
            }
        }
    }
    discovered.into_iter().next()
}

fn voice_language(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// The most one synthesized chunk may carry. Mirrors the CLI's spoken budget (`voice.rs`'s
/// `SPOKEN_MAX_BYTES`): a sentence longer than this is a paragraph read aloud, and splitting it
/// is what keeps the first sound from waiting on the whole reply.
const SPOKEN_MAX_BYTES: usize = 1_200;

/// The part of a reply worth hearing. Replies are written for the screen: markdown layout,
/// backticked identifiers, file references and emoji all read badly aloud, so they are removed
/// or spelled out before synthesis.
pub fn spoken_text(text: &str) -> String {
    let text = strip_links(&strip_fences(text));
    let mut out = String::with_capacity(text.len());
    let mut blank = false;
    for line in text.lines() {
        let line = clean_line(line);
        if line.is_empty() {
            if !blank && !out.is_empty() {
                out.push('\n');
            }
            blank = true;
            continue;
        }
        blank = false;
        out.push_str(&speak_line(&line));
        out.push('\n');
    }
    out.trim().to_owned()
}

/// The spoken text cut where a synthesizer can start: sentence ends and line breaks, each piece
/// non-empty and inside [`SPOKEN_MAX_BYTES`]. Splitting is what makes speech start on the first
/// sentence instead of after the whole reply has been synthesized.
fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        current.push(c);
        // A period only ends a sentence when something can follow it: "1.5 seconds" and
        // "example.com" stay one chunk, while "done. Next" and a trailing "done." split.
        let ends = match c {
            '\n' => true,
            '.' | '!' | '?' => chars
                .peek()
                .is_none_or(|next| next.is_whitespace() || matches!(next, '"' | '\'' | ')' | ']')),
            _ => false,
        };
        if ends {
            push_sentence(&mut out, std::mem::take(&mut current));
        }
    }
    push_sentence(&mut out, current);
    out
}

fn push_sentence(out: &mut Vec<String>, text: String) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    out.extend(within_budget(text));
}

/// Cut at the last word boundary inside the budget, so a piece never splits a word or a UTF-8
/// sequence; a single token longer than the budget is cut where the budget ends.
fn within_budget(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > SPOKEN_MAX_BYTES {
        let mut end = SPOKEN_MAX_BYTES;
        while end > 0 && !rest.is_char_boundary(end) {
            end -= 1;
        }
        let head = &rest[..end];
        let cut = head
            .rfind(char::is_whitespace)
            .filter(|cut| *cut > 0)
            .unwrap_or(end);
        let piece = head[..cut].trim();
        if !piece.is_empty() {
            out.push(piece.to_owned());
        }
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        out.push(rest.to_owned());
    }
    out
}

fn strip_fences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn strip_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let tail = &after[close + 1..];
        let after_paren = tail
            .strip_prefix('(')
            .and_then(|tail| tail.find(')').map(|end| &tail[end + 1..]));
        let Some(after_paren) = after_paren else {
            out.push('[');
            rest = after;
            continue;
        };
        if out.ends_with('!') {
            out.pop();
        }
        out.push_str(&after[..close]);
        rest = after_paren;
    }
    out.push_str(rest);
    out
}

fn clean_line(line: &str) -> String {
    let line = strip_line_marker(line);
    let mut out = String::with_capacity(line.len());
    let mut spaced = false;
    for c in line.chars() {
        let c = match c {
            '`' | '*' => continue,
            '\t' => ' ',
            c if is_emoji(c) => continue,
            c => c,
        };
        if c == ' ' {
            if spaced || out.is_empty() {
                continue;
            }
            spaced = true;
        } else {
            spaced = false;
        }
        out.push(c);
    }
    out.trim_end().to_owned()
}

fn strip_line_marker(line: &str) -> &str {
    let mut rest = line.trim_start_matches('#').trim_start();
    while let Some(quoted) = rest.strip_prefix('>') {
        rest = quoted.trim_start();
    }
    for marker in ["- ", "* ", "+ ", "\u{2022} "] {
        if let Some(after) = rest.strip_prefix(marker) {
            return after.trim_start();
        }
    }
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let tail = &rest[digits..];
        for marker in [". ", ") "] {
            if let Some(after) = tail.strip_prefix(marker) {
                return after.trim_start();
            }
        }
    }
    rest
}

fn speak_line(line: &str) -> String {
    line.split_whitespace()
        .map(speak_token)
        .collect::<Vec<_>>()
        .join(" ")
}

fn speak_token(word: &str) -> String {
    let (core, tail) = split_trailing(word);
    match speak_file_ref(core) {
        Some(spoken) => format!("{spoken}{tail}"),
        None => word.to_owned(),
    }
}

/// Punctuation a word may carry without changing what it is.
fn split_trailing(word: &str) -> (&str, &str) {
    let end = word
        .char_indices()
        .rev()
        .find(|(_, c)| {
            !matches!(
                *c,
                '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '"' | '\''
            )
        })
        .map_or(0, |(index, c)| index + c.len_utf8());
    word.split_at(end)
}

/// A file reference read aloud: `session.rs:123` becomes "session dot rs line 123", and a long
/// path is cut to its last segment so the listener hears a name, not a directory tree.
fn speak_file_ref(token: &str) -> Option<String> {
    let (core, lines) = split_line_suffix(token);
    let segments: Vec<&str> = core.split('/').filter(|part| !part.is_empty()).collect();
    let name = *segments.last()?;
    match file_parts(name) {
        Some((stem, ext)) => {
            let mut spoken = format!("{stem} dot {ext}");
            if let Some(lines) = lines {
                spoken.push_str(&line_phrase(lines));
            }
            Some(spoken)
        }
        None if segments.len() >= 3 || core.len() > 24 => Some(name.to_owned()),
        None => None,
    }
}

fn split_line_suffix(token: &str) -> (&str, Option<&str>) {
    match token.split_once(':') {
        Some((core, lines))
            if !core.is_empty()
                && !lines.is_empty()
                && lines
                    .split(':')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())) =>
        {
            (core, Some(lines))
        }
        _ => (token, None),
    }
}

fn line_phrase(lines: &str) -> String {
    let mut parts = lines.split(':');
    let line = parts.next().unwrap_or_default();
    match parts.next() {
        Some(column) => format!(" line {line} column {column}"),
        None => format!(" line {line}"),
    }
}

fn file_parts(name: &str) -> Option<(&str, &str)> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && is_extension(ext)).then_some((stem, ext))
}

fn is_extension(ext: &str) -> bool {
    ext.chars().all(|c| c.is_ascii_alphanumeric())
        && (matches!(ext.len(), 2..=5) || matches!(ext, "c" | "h" | "o" | "a" | "m"))
}

fn is_emoji(c: char) -> bool {
    matches!(
        c as u32,
        0x200D | 0x20E3 | 0xFE0E | 0xFE0F | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0x1F000..=0x1FAFF
    )
}

fn voice_label(path: &Path) -> String {
    path.file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Said once, at construction: a voice found rather than configured is worth announcing, and a
/// configured path that vanished is worth naming instead of silently replacing.
fn voice_note(configured: Option<&Path>, picked: Option<&Path>) -> Option<String> {
    let picked = picked?;
    match configured {
        Some(path) if path == picked => None,
        Some(path) => Some(format!(
            "tts_voice {} is not a file; using piper voice {}",
            path.display(),
            voice_label(picked)
        )),
        None => Some(format!("using piper voice {}", voice_label(picked))),
    }
}

/// The espeak-ng note names the exact directory a voice goes in, because "install a model" is
/// not an instruction an operator can follow.
fn degrade_note(piper_installed: bool) -> String {
    let dir = crate::models_dir().join("piper");
    if piper_installed {
        format!(
            "no piper voice model; espeak-ng is speaking instead — drop a .onnx voice (and its              .onnx.json) into {}",
            dir.display()
        )
    } else {
        format!(
            "piper is not on PATH; espeak-ng is speaking instead — install piper, then drop a              .onnx voice (and its .onnx.json) into {}",
            dir.display()
        )
    }
}

/// piper wants the reciprocal of a word rate: 175 wpm is `--length_scale 1.0`, 350 is 0.5.
fn length_scale_for(rate: u32) -> String {
    format!("{:.2}", 175.0 / rate.max(1) as f32)
}

/// The rate a piper voice emits when its sidecar says nothing. Piper needs the `.onnx.json`
/// beside a voice to run at all, so this is a last resort rather than a normal path.
const DEFAULT_PIPER_RATE: u16 = 22_050;

/// Piper writes `<voice>.onnx.json` next to `<voice>.onnx`; appending rather than replacing the
/// extension keeps the model name intact.
fn sidecar_path(model: &Path) -> PathBuf {
    let mut name = model.as_os_str().to_owned();
    name.push(".json");
    PathBuf::from(name)
}

/// The `audio.sample_rate` a piper voice's sidecar declares. `None` for an absent, malformed or
/// rate-less sidecar, so the caller decides what to assume instead of being handed a guess.
fn sample_rate_from_sidecar(json: &str) -> Option<u16> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let rate = value.get("audio")?.get("sample_rate")?.as_u64()?;
    u16::try_from(rate).ok().filter(|rate| *rate > 0)
}

fn voice_sample_rate(model: &Path) -> Option<u16> {
    sample_rate_from_sidecar(&fs::read_to_string(sidecar_path(model)).ok()?)
}

/// Piper's raw-output arguments: the same voice, rate and volume as the file path, but PCM on
/// stdout instead of a WAV on disk.
pub(crate) fn piper_raw_args(voice: &Path, length_scale: &str, volume: f32) -> Vec<String> {
    vec![
        "--model".to_owned(),
        voice.to_string_lossy().into_owned(),
        "--output_raw".to_owned(),
        "--length_scale".to_owned(),
        length_scale.to_owned(),
        "--volume".to_owned(),
        format!("{:.2}", volume.clamp(0.0, 1.0)),
    ]
}

/// Raw-mode arguments for a player helper, or `None` when this helper cannot be driven with a
/// bare PCM stream. `paplay` reads stdin only when no FILE is given — `-` is opened as a file
/// and fails with `No such file or directory` — while `aplay` takes `-` for stdin.
fn player_raw_args(player: &str, sample_rate: u16) -> Option<Vec<String>> {
    let rate = sample_rate.to_string();
    match player {
        "paplay" => Some(vec![
            "--raw".to_owned(),
            "--format=s16le".to_owned(),
            format!("--rate={rate}"),
            "--channels=1".to_owned(),
        ]),
        "aplay" => Some(vec![
            "-f".to_owned(),
            "S16_LE".to_owned(),
            "-r".to_owned(),
            rate,
            "-c".to_owned(),
            "1".to_owned(),
            "-t".to_owned(),
            "raw".to_owned(),
            "-".to_owned(),
        ]),
        _ => None,
    }
}

/// The TTS half: a piper voice when one is configured or discoverable, or the tool `tts_fallback`
/// explicitly names — never a silent substitution. Playback is not its job: it returns WAV bytes
/// for the player stage.
pub struct HelperSynth {
    helper: String,
    fallback: String,
    voice: Option<PathBuf>,
    language: Option<String>,
    rate: u32,
    volume: f32,
    notes: Mutex<Vec<String>>,
    resident: Mutex<Option<ResidentPiper>>,
    resident_disabled: AtomicBool,
}

impl HelperSynth {
    pub fn new(config: &VoiceConfig) -> Self {
        let language = config
            .tts_language
            .as_deref()
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned);
        let voice = pick_voice_for(config.tts_voice.as_deref(), language.as_deref());
        let notes = voice_note(config.tts_voice.as_deref(), voice.as_deref())
            .into_iter()
            .collect();
        Self {
            helper: config.tts_helper.clone(),
            fallback: config.tts_fallback.clone(),
            voice,
            language,
            rate: config.rate,
            volume: config.volume,
            notes: Mutex::new(notes),
            resident: Mutex::new(None),
            resident_disabled: AtomicBool::new(false),
        }
    }

    /// The voice this synthesizer resolved: the configured file, a discovered one, or none.
    pub fn voice(&self) -> Option<&Path> {
        self.voice.as_deref()
    }

    fn note(&self, text: String) {
        let mut notes = self.notes.lock().unwrap_or_else(|err| err.into_inner());
        if !notes.contains(&text) {
            notes.push(text);
        }
    }

    /// piper wants the reciprocal of a word rate: 175 wpm is `--length_scale 1.0`, 350 is 0.5.
    fn length_scale(&self) -> String {
        length_scale_for(self.rate)
    }

    /// espeak-ng's `-a` runs 0..=200 for the same range this config calls 0..=1.
    fn espeak_amplitude(&self) -> String {
        ((self.volume.clamp(0.0, 1.0) * 200.0).round() as u32).to_string()
    }

    fn synthesize_piper_oneshot(
        &self,
        voice: &Path,
        text: &str,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>> {
        let scratch = Scratch::new()?;
        let output = scratch.path().join("reply.wav");
        let output_name = output.to_string_lossy();
        let voice_name = voice.to_string_lossy();
        let length_scale = self.length_scale();
        let volume = format!("{:.2}", self.volume.clamp(0.0, 1.0));
        let args = [
            "--model",
            &voice_name,
            "--output_file",
            &output_name,
            "--length_scale",
            &length_scale,
            "--volume",
            &volume,
        ];
        run_cancellable(&self.helper, &args, Some(text.as_bytes()), 60, cancel)?;
        fs::read(&output).map_err(|err| VoiceError::Helper(format!("read speech: {err}")))
    }

    fn synthesize_piper(&self, voice: &Path, text: &str, cancel: &CancelToken) -> Result<Vec<u8>> {
        if self.resident_disabled.load(Ordering::Relaxed) {
            return self.synthesize_piper_oneshot(voice, text, cancel);
        }

        let mut guard = self.resident.lock().unwrap_or_else(|err| err.into_inner());
        let was_warm = guard.is_some();
        if let Some(worker) = guard.as_mut() {
            match worker.synthesize(text, 60, cancel) {
                Ok(wav) => return Ok(wav),
                Err(ResidentError::Cancelled) => {
                    *guard = None;
                    return Err(VoiceError::Cancelled);
                }
                Err(ResidentError::Timeout(secs)) => {
                    *guard = None;
                    return Err(VoiceError::Timeout(secs));
                }
                Err(ResidentError::Died(_)) => {
                    *guard = None;
                }
            }
        }

        let mut worker =
            ResidentPiper::spawn(&self.helper, voice, &self.length_scale(), self.volume)?;
        match worker.synthesize(text, 60, cancel) {
            Ok(wav) => {
                *guard = Some(worker);
                Ok(wav)
            }
            Err(ResidentError::Cancelled) => Err(VoiceError::Cancelled),
            Err(ResidentError::Timeout(secs)) => Err(VoiceError::Timeout(secs)),
            Err(ResidentError::Died(detail)) => {
                drop(worker);
                drop(guard);
                if !was_warm {
                    // The helper may not support `--json-input`; fall back to one-shot.
                    self.resident_disabled.store(true, Ordering::Relaxed);
                    self.synthesize_piper_oneshot(voice, text, cancel)
                } else {
                    Err(VoiceError::Helper(detail))
                }
            }
        }
    }
}

impl Synthesizer for HelperSynth {
    fn warm(&self) {
        if self.resident_disabled.load(Ordering::Relaxed) {
            return;
        }
        let Some(voice) = self.voice.as_deref() else {
            return;
        };
        if which(&self.helper).is_none() {
            return;
        }
        let mut guard = self.resident.lock().unwrap_or_else(|err| err.into_inner());
        if guard.is_some() {
            return;
        }
        if let Ok(worker) =
            ResidentPiper::spawn(&self.helper, voice, &self.length_scale(), self.volume)
        {
            *guard = Some(worker);
        }
    }

    fn synthesize(&self, text: &str) -> Result<Vec<u8>> {
        self.synthesize_cancellable(text, &CancelToken::new())
    }

    fn synthesize_cancellable(&self, text: &str, cancel: &CancelToken) -> Result<Vec<u8>> {
        cancel.check()?;
        let piper = which(&self.helper).is_some();
        // No silent espeak-ng substitution: a fallback runs only when `tts_fallback` explicitly
        // names a tool on PATH. Default (empty) means speech fails loudly with an install hint.
        let explicit_fallback = !self.fallback.trim().is_empty() && which(&self.fallback).is_some();
        if let Some(voice) = self.voice.as_deref()
            && piper
        {
            return self.synthesize_piper(voice, text, cancel);
        }
        let scratch = Scratch::new()?;
        let output = scratch.path().join("reply.wav");
        let output_name = output.to_string_lossy();
        if explicit_fallback {
            self.note(degrade_note(piper));
            let rate = self.rate.to_string();
            let amplitude = self.espeak_amplitude();
            let mut args = vec!["-s", &rate, "-a", &amplitude];
            if let Some(language) = self.language.as_deref() {
                args.push("-v");
                args.push(language);
            }
            args.push("-w");
            args.push(&output_name);
            args.push("--");
            args.push(text);
            run_cancellable(&self.fallback, &args, None, 60, cancel)?;
        } else if !piper {
            return Err(VoiceError::MissingHelper(missing_tool_message(
                &self.helper,
            )));
        } else {
            return Err(VoiceError::MissingHelper(format!(
                "no {} voice model; download a Piper voice (e.g. en_GB-alan-low.onnx + .onnx.json) \
                 into ~/.vikram/models/piper or set tts_voice",
                self.helper
            )));
        }
        fs::read(&output).map_err(|err| VoiceError::Helper(format!("read speech: {err}")))
    }

    /// Piper speaking into a pipe instead of a file. While resident `--json-input` mode is active,
    /// `None` keeps speech on the resident worker (no ~0.5 s model-load pre-roll per utterance);
    /// if a binary does not support resident mode, this still offers raw streaming.
    fn raw_producer(&self) -> Option<RawProducer> {
        if !self.resident_disabled.load(Ordering::Relaxed) {
            return None;
        }
        let voice = self.voice.as_deref()?;
        which(&self.helper)?;
        let sample_rate = voice_sample_rate(voice).unwrap_or_else(|| {
            self.note(format!(
                "no readable .onnx.json beside {}; assuming {DEFAULT_PIPER_RATE} Hz for raw playback",
                voice.display()
            ));
            DEFAULT_PIPER_RATE
        });
        Some(RawProducer {
            program: self.helper.clone(),
            args: piper_raw_args(voice, &self.length_scale(), self.volume),
            sample_rate,
        })
    }

    fn notes(&mut self) -> Vec<String> {
        self.notes
            .lock()
            .map(|notes| notes.clone())
            .unwrap_or_else(|err| err.into_inner().clone())
    }
}

/// The synthesizer a session speaks through. `Local` is the built-in vikram voice; `Cloud` is
/// ElevenLabs, `Compatible` the OpenAI-compatible shape, `Cartesia` the Cartesia REST API, and
/// `Kokoro` the local Kokoro helper. Each opt-in provider has a local synthesizer behind it, so
/// a cloud or helper failure costs one note and never the turn.
pub enum VoiceSynth {
    Local(HelperSynth),
    Cloud {
        cloud: CloudSynth,
        local: Box<dyn Synthesizer + Send + Sync>,
    },
    Compatible {
        cloud: OpenAiSynth,
        local: Box<dyn Synthesizer + Send + Sync>,
    },
    Cartesia {
        cloud: CartesiaSynth,
        local: Box<dyn Synthesizer + Send + Sync>,
    },
    Kokoro {
        kokoro: KokoroSynth,
        local: Box<dyn Synthesizer + Send + Sync>,
    },
}

impl VoiceSynth {
    /// The backend the operator asked for. Anything unrecognised lands on the local voice, which
    /// is also where an unreadable `tts_backend` lands after `validate` has refused it.
    pub fn new(config: &VoiceConfig) -> Self {
        let local = HelperSynth::new(config);
        match TtsProvider::parse(&config.tts_provider) {
            Some(TtsProvider::ElevenLabs) => Self::Cloud {
                cloud: CloudSynth::new(config),
                local: Box::new(local),
            },
            Some(provider) if provider.is_compatible() => Self::Compatible {
                cloud: OpenAiSynth::new(config),
                local: Box::new(local),
            },
            Some(TtsProvider::Cartesia) => Self::Cartesia {
                cloud: CartesiaSynth::new(config),
                local: Box::new(local),
            },
            Some(TtsProvider::Kokoro) => match KokoroSynth::from_config(config) {
                Ok(kokoro) => Self::Kokoro {
                    kokoro,
                    local: Box::new(local),
                },
                Err(_) => Self::Local(local),
            },
            _ => Self::Local(local),
        }
    }

    /// The pair built from parts: the seam the tests use to prove the fallback without a key, a
    /// network, or a TTS helper on PATH.
    #[cfg(test)]
    pub(crate) fn with_parts(cloud: CloudSynth, local: Box<dyn Synthesizer + Send + Sync>) -> Self {
        Self::Cloud { cloud, local }
    }

    /// The OpenAI-compatible pair built from parts, for the fallback test.
    #[cfg(test)]
    pub(crate) fn with_compatible_parts(
        cloud: OpenAiSynth,
        local: Box<dyn Synthesizer + Send + Sync>,
    ) -> Self {
        Self::Compatible { cloud, local }
    }

    /// The Cartesia pair built from parts, for the fallback test.
    #[cfg(test)]
    pub(crate) fn with_cartesia_parts(
        cloud: CartesiaSynth,
        local: Box<dyn Synthesizer + Send + Sync>,
    ) -> Self {
        Self::Cartesia { cloud, local }
    }

    /// The Kokoro pair built from parts, for the fallback test.
    #[cfg(test)]
    pub(crate) fn with_kokoro_parts(
        kokoro: KokoroSynth,
        local: Box<dyn Synthesizer + Send + Sync>,
    ) -> Self {
        Self::Kokoro { kokoro, local }
    }

    /// True when a cloud voice is the one that speaks first.
    pub fn is_cloud(&self) -> bool {
        matches!(
            self,
            Self::Cloud { .. } | Self::Compatible { .. } | Self::Cartesia { .. }
        )
    }

    /// The ElevenLabs half, when that is the provider selected.
    pub fn cloud(&self) -> Option<&CloudSynth> {
        match self {
            Self::Cloud { cloud, .. } => Some(cloud),
            _ => None,
        }
    }

    /// The OpenAI-compatible half, when that is the provider selected.
    pub fn compatible(&self) -> Option<&OpenAiSynth> {
        match self {
            Self::Compatible { cloud, .. } => Some(cloud),
            _ => None,
        }
    }

    /// The Cartesia half, when that is the provider selected.
    pub fn cartesia(&self) -> Option<&CartesiaSynth> {
        match self {
            Self::Cartesia { cloud, .. } => Some(cloud),
            _ => None,
        }
    }
}

impl Synthesizer for VoiceSynth {
    fn warm(&self) {
        match self {
            Self::Local(local) => local.warm(),
            Self::Cloud { local, .. }
            | Self::Compatible { local, .. }
            | Self::Cartesia { local, .. }
            | Self::Kokoro { local, .. } => local.warm(),
        }
    }

    fn synthesize(&self, text: &str) -> Result<Vec<u8>> {
        self.synthesize_cancellable(text, &CancelToken::new())
    }

    fn synthesize_cancellable(&self, text: &str, cancel: &CancelToken) -> Result<Vec<u8>> {
        match self {
            Self::Local(local) => local.synthesize_cancellable(text, cancel),
            Self::Cloud { cloud, local } => match cloud.synthesize_cancellable(text, cancel) {
                Ok(wav) => Ok(wav),
                // A cancel is the operator's decision, not a cloud failure: it ends the turn.
                Err(VoiceError::Cancelled) => Err(VoiceError::Cancelled),
                Err(err) => {
                    cloud.note_once(
                        "elevenlabs",
                        format!("elevenlabs: {err}; the vikram voice spoke instead"),
                    );
                    local.synthesize_cancellable(text, cancel)
                }
            },
            Self::Compatible { cloud, local } => {
                let label = cloud.provider().as_str();
                match cloud.synthesize_cancellable(text, cancel) {
                    Ok(wav) => Ok(wav),
                    Err(VoiceError::Cancelled) => Err(VoiceError::Cancelled),
                    Err(err) => {
                        cloud.note_once(
                            label,
                            format!("{label}: {err}; the vikram voice spoke instead"),
                        );
                        local.synthesize_cancellable(text, cancel)
                    }
                }
            }
            Self::Cartesia { cloud, local } => match cloud.synthesize_cancellable(text, cancel) {
                Ok(wav) => Ok(wav),
                Err(VoiceError::Cancelled) => Err(VoiceError::Cancelled),
                Err(err) => {
                    cloud.note_once(
                        "cartesia",
                        format!("cartesia: {err}; the vikram voice spoke instead"),
                    );
                    local.synthesize_cancellable(text, cancel)
                }
            },
            Self::Kokoro { kokoro, local } => match kokoro.synthesize_cancellable(text, cancel) {
                Ok(wav) => Ok(wav),
                Err(VoiceError::Cancelled) => Err(VoiceError::Cancelled),
                Err(err) => {
                    kokoro.note_once(
                        "kokoro",
                        format!("kokoro: {err}; the vikram voice spoke instead"),
                    );
                    local.synthesize_cancellable(text, cancel)
                }
            },
        }
    }

    /// Raw PCM only from the local voice. A cloud or helper provider is the one that speaks
    /// first, and its audio never reaches this path: the WAV path keeps its existing fallback to
    /// the local voice.
    fn raw_producer(&self) -> Option<RawProducer> {
        match self {
            Self::Local(local) => local.raw_producer(),
            Self::Cloud { .. }
            | Self::Compatible { .. }
            | Self::Cartesia { .. }
            | Self::Kokoro { .. } => None,
        }
    }

    fn notes(&mut self) -> Vec<String> {
        match self {
            Self::Local(local) => local.notes(),
            Self::Cloud { cloud, local } => {
                let mut notes = cloud.notes();
                notes.extend(local.notes());
                notes
            }
            Self::Compatible { cloud, local } => {
                let mut notes = cloud.notes();
                notes.extend(local.notes());
                notes
            }
            Self::Cartesia { cloud, local } => {
                let mut notes = cloud.notes();
                notes.extend(local.notes());
                notes
            }
            Self::Kokoro { kokoro, local } => {
                let mut notes = kokoro.notes();
                notes.extend(local.notes());
                notes
            }
        }
    }
}

/// The recognizer a session listens through. `Local` is the built-in local engine chain; `Cloud` is the
/// opt-in cloud recognizer with the local chain behind it; `WebSpeech` is the optional keyless
/// browser bridge, also with the local chain behind it. Either opt-in failure costs one note and
/// never the turn. Captions always come from the local chain: a cloud call every 400 ms of speech
/// would bill the operator for a guess, and a caption is a guess by design.
///
/// Every variant carries the operator's `stt_enabled` switch: a listening side turned off
/// refuses every transcription with the note that names the fix, before any engine runs.
pub enum VoiceRecognizer {
    Local {
        local: AsrEngine,
        stt_enabled: bool,
    },
    Cloud {
        cloud: CloudRecognizer,
        local: AsrEngine,
        /// The one degrade note a cloud failure leaves behind. Taken by `notes`, like the rest of
        /// the recognizer chain.
        note: Option<String>,
        stt_enabled: bool,
    },
    WebSpeech {
        webspeech: WebSpeechRecognizer,
        local: AsrEngine,
        /// The one degrade note a bridge failure leaves behind.
        note: Option<String>,
        stt_enabled: bool,
    },
}

impl VoiceRecognizer {
    /// The provider the operator asked for. Anything but a cloud provider is the local model,
    /// which is also where an unreadable `stt_provider` lands after `validate` has refused it.
    pub fn new(config: &VoiceConfig) -> Self {
        let local = AsrEngine::new(config);
        let stt_enabled = config.stt_enabled;
        match SttProvider::parse(&config.stt_provider) {
            Some(SttProvider::WebSpeech) => Self::WebSpeech {
                webspeech: WebSpeechRecognizer::new(config),
                local,
                note: None,
                stt_enabled,
            },
            Some(provider) if provider.is_cloud() => Self::Cloud {
                cloud: CloudRecognizer::new(config),
                local,
                note: None,
                stt_enabled,
            },
            _ => Self::Local { local, stt_enabled },
        }
    }

    /// True when a cloud provider transcribes first.
    pub fn is_cloud(&self) -> bool {
        matches!(self, Self::Cloud { .. })
    }

    /// True when the optional browser bridge transcribes first.
    pub fn is_webspeech(&self) -> bool {
        matches!(self, Self::WebSpeech { .. })
    }

    /// The cloud half, when a cloud provider is selected.
    pub fn cloud(&self) -> Option<&CloudRecognizer> {
        match self {
            Self::Local { .. } | Self::WebSpeech { .. } => None,
            Self::Cloud { cloud, .. } => Some(cloud),
        }
    }

    /// The browser bridge, when it is selected.
    pub fn webspeech(&self) -> Option<&WebSpeechRecognizer> {
        match self {
            Self::WebSpeech { webspeech, .. } => Some(webspeech),
            _ => None,
        }
    }

    /// Whether the operator left the listening half on. Every transcription path asks this
    /// before it transcribes.
    fn stt_enabled(&self) -> bool {
        match self {
            Self::Local { stt_enabled, .. }
            | Self::Cloud { stt_enabled, .. }
            | Self::WebSpeech { stt_enabled, .. } => *stt_enabled,
        }
    }

    fn local_mut(&mut self) -> &mut AsrEngine {
        match self {
            Self::Local { local, .. } => local,
            Self::Cloud { local, .. } | Self::WebSpeech { local, .. } => local,
        }
    }
}

/// Opt-in engine first, local second: any failure except a cancel leaves one note and hands the
/// take to the local chain, so the turn is never dead and never silent.
fn transcribe_via(
    primary: &mut dyn Recognizer,
    label: &str,
    local: &mut dyn Recognizer,
    pcm: &[i16],
    cancel: &CancelToken,
    note: &mut Option<String>,
) -> Result<Option<String>> {
    match primary.transcribe_cancellable(pcm, cancel) {
        Ok(text) => Ok(text),
        Err(VoiceError::Cancelled) => Err(VoiceError::Cancelled),
        Err(err) => {
            if note.is_none() {
                *note = Some(format!(
                    "{label}: {err}; transcribing with the built-in local model"
                ));
            }
            local.transcribe_cancellable(pcm, cancel)
        }
    }
}

/// The cloud half of [`transcribe_via`], kept as its own name for the existing call sites.
fn transcribe_via_cloud(
    cloud: &mut CloudRecognizer,
    local: &mut dyn Recognizer,
    pcm: &[i16],
    cancel: &CancelToken,
    note: &mut Option<String>,
) -> Result<Option<String>> {
    let label = cloud.provider().as_str();
    transcribe_via(cloud, label, local, pcm, cancel, note)
}

impl Recognizer for VoiceRecognizer {
    fn transcribe(&mut self, pcm: &[i16]) -> Result<Option<String>> {
        self.transcribe_cancellable(pcm, &CancelToken::new())
    }

    fn transcribe_cancellable(
        &mut self,
        pcm: &[i16],
        cancel: &CancelToken,
    ) -> Result<Option<String>> {
        // The shared entry point for every provider, local or cloud or browser: a side the
        // operator turned off refuses before any engine runs, so a disabled half can never
        // come back as an invented empty transcript.
        if !self.stt_enabled() {
            return Err(VoiceError::SttDisabled);
        }
        match self {
            Self::Local { local, .. } => local.transcribe_cancellable(pcm, cancel),
            Self::Cloud {
                cloud, local, note, ..
            } => transcribe_via_cloud(cloud, local, pcm, cancel, note),
            Self::WebSpeech {
                webspeech,
                local,
                note,
                ..
            } => transcribe_via(webspeech, "webspeech", local, pcm, cancel, note),
        }
    }

    fn captures_audio(&self) -> bool {
        !matches!(self, Self::WebSpeech { .. })
    }

    fn transcribe_local(&mut self, pcm: &[i16], cancel: &CancelToken) -> Result<Option<String>> {
        // The provider-skipping path is a transcription all the same: off is off.
        if !self.stt_enabled() {
            return Err(VoiceError::SttDisabled);
        }
        self.local_mut().transcribe_cancellable(pcm, cancel)
    }

    fn notes(&mut self) -> Vec<String> {
        match self {
            Self::Local { local, .. } => local.notes(),
            Self::Cloud { local, note, .. } | Self::WebSpeech { local, note, .. } => {
                let mut notes = local.notes();
                if let Some(note) = note.take() {
                    notes.push(note);
                }
                notes
            }
        }
    }
}

impl Captioner for VoiceRecognizer {
    fn transcribe_partial(&mut self, pcm: &[i16]) -> Result<String> {
        // The inherent method wins over the trait one: captions are the local model's job.
        self.local_mut().transcribe_partial(pcm)
    }

    fn warm(&mut self) -> Result<()> {
        self.local_mut().warm()
    }
}

pub struct HelperPlayer {
    helper: String,
    fallback: String,
}

impl HelperPlayer {
    pub fn new(config: &VoiceConfig) -> Self {
        Self {
            helper: config.player_helper.clone(),
            fallback: config.player_fallback.clone(),
        }
    }
}

impl Player for HelperPlayer {
    fn play(&mut self, wav: &[u8]) -> Result<()> {
        self.play_cancellable(wav, &CancelToken::new())
    }

    fn play_cancellable(&mut self, wav: &[u8], cancel: &CancelToken) -> Result<()> {
        cancel.check()?;
        let player = first_available(&[self.helper.as_str(), self.fallback.as_str()])
            .ok_or_else(|| VoiceError::MissingHelper(missing_tool_message(&self.helper)))?;
        run_cancellable(&player, &[], Some(wav), 60, cancel)?;
        Ok(())
    }
}

/// How often a live caption is refreshed while the operator is still speaking. 400 ms reads as
/// live typing; a shorter interval re-runs the decoder faster than words arrive, and a longer one
/// stops feeling live. This is the floor: a decoder that needs longer than the interval is asked
/// again no sooner than it just took (see `listen_live_turn`), because asking on a fixed cadence
/// regardless of cost queues one decode per chunk of backlog and turns a short utterance into
/// minutes of work.
const PARTIAL_INTERVAL_MS: u64 = 400;

/// Only the most recent 8 s are re-transcribed for a caption. Decode cost grows with the buffer,
/// and a caption that needs the whole take to be right is not live; 8 s is longer than a sentence
/// spoken without a breath, so the tail always holds the words being said.
const PARTIAL_WINDOW_MS: u64 = 8_000;

/// WAVs the synthesizer may run ahead of playback. Two is enough to synthesize the next sentence
/// while the current one plays, and bounded so a long reply cannot hold the whole of itself in
/// memory as audio.
const PENDING_WAVS: usize = 2;

fn samples_for(sample_rate: u16, ms: u64) -> usize {
    (u64::from(sample_rate) * ms / 1_000) as usize
}

/// A push-to-talk loop. The four stages are traits so tests run without a microphone or model.
/// The default source is the built-in cpal engine, the default recognizer the built-in local
/// engine, and the default player the built-in cpal output; helper binaries are only fallback
/// tiers inside capture and synthesis.
pub struct VoiceSession<S = DeviceSource, R = VoiceRecognizer, Y = VoiceSynth, P = DevicePlayer> {
    config: VoiceConfig,
    cancel: CancelToken,
    phase: VoicePhase,
    source: S,
    recognizer: R,
    synth: Y,
    player: P,
    /// Things worth telling the operator about this session's audio, said once.
    notes: Mutex<Vec<String>>,
    /// Stale-turn firewall: output tagged with an older generation is never played.
    firewall: crate::TurnFirewall,
    /// Tool work running off the audio loop (see [`Self::spawn_thinking`]).
    thinking: Option<ThinkingTask>,
    /// The speech-trimmed PCM of the last take, at [`VoiceConfig::sample_rate`], kept for a
    /// caller that needs the audio as well as the transcript (speaker ID, diagnostics). Cleared
    /// when a take has no speech.
    last_take: Vec<i16>,
}

struct ThinkingTask {
    generation: u64,
    result: mpsc::Receiver<Result<String>>,
    pending: Option<Result<String>>,
}

impl VoiceSession {
    pub fn start(config: VoiceConfig) -> Result<Self> {
        Self::start_with_capture(config, true)
    }

    /// A speaker-only session: synthesis and playback do not need a microphone.
    ///
    /// [`VoiceSession::start`] refuses when the capture probe is missing because the
    /// recognizer records here; using it for the speaker made a machine with good audio
    /// output and no input silent. Callers that only speak use this constructor.
    pub fn start_output(config: VoiceConfig) -> Result<Self> {
        Self::start_with_capture(config, false)
    }

    /// Attach a shared atomic level sink (`f32::to_bits`, 0..=1) to receive live output RMS
    /// amplitude during playback when using the built-in cpal player.
    pub fn set_output_level(&mut self, level: Arc<AtomicU32>) {
        self.player.set_level_sink(Some(level));
    }

    /// A fresh shared playback-reference buffer sized for this session's configured sample rate.
    ///
    /// Attach it to the built-in player with [`Self::set_render_sink`] and pass clones of the
    /// same `Arc` to [`crate::BargeMonitor::start_with_aec`] so the barge-in monitor can echo
    /// cancel the assistant's own playback out of the microphone.
    pub fn render_reference(&self) -> Arc<Mutex<RenderReference>> {
        Arc::new(Mutex::new(RenderReference::new(
            u32::from(self.config.sample_rate),
            DEFAULT_RENDER_REFERENCE_SECS,
        )))
    }

    /// Attach the shared render-reference sink to the built-in cpal player: every output
    /// callback writes the mono samples it hands to the device (tagged with the device's real
    /// sample rate) into it. The helper playback path has no sample-level hook and no-ops this.
    pub fn set_render_sink(&mut self, sink: Arc<Mutex<RenderReference>>) {
        self.player.set_render_sink(Some(sink));
    }

    /// The render sink attached to the built-in player, if any (`None` on the helper path).
    pub fn render_sink(&self) -> Option<Arc<Mutex<RenderReference>>> {
        self.player.render_sink()
    }

    fn start_with_capture(config: VoiceConfig, require_capture: bool) -> Result<Self> {
        config.validate()?;
        if !config.enabled {
            return Err(VoiceError::Disabled);
        }
        let recognizer = VoiceRecognizer::new(&config);
        // The browser bridge captures in the page, so a machine with no microphone can still
        // dictate through it. Every other provider records here and needs the device.
        if require_capture
            && recognizer.captures_audio()
            && let StageStatus::Missing(reason) = probe(&config).capture
        {
            return Err(VoiceError::MissingHelper(reason));
        }
        Ok(Self::with_parts(
            config.clone(),
            DeviceSource::new(&config),
            recognizer,
            VoiceSynth::new(&config),
            DevicePlayer::new(&config),
        ))
    }
}

impl<S, R, Y, P> VoiceSession<S, R, Y, P>
where
    S: AudioSource,
    R: Recognizer + Captioner,
    Y: Synthesizer,
    P: Player,
{
    /// Pays the one-time recognizer model load before the first take so the first utterance is
    /// not slowed by model download or GPU kernel compilation.
    pub fn prewarm(&mut self) -> Result<()> {
        self.synth.warm();
        self.recognizer.warm()
    }
}

impl<S, R, Y, P> VoiceSession<S, R, Y, P>
where
    S: AudioSource,
    R: Recognizer,
    Y: Synthesizer,
    P: Player,
{
    pub fn with_parts(config: VoiceConfig, source: S, recognizer: R, synth: Y, player: P) -> Self {
        Self {
            config,
            cancel: CancelToken::new(),
            phase: VoicePhase::Idle,
            source,
            recognizer,
            synth,
            player,
            notes: Mutex::new(Vec::new()),
            firewall: crate::TurnFirewall::new(),
            thinking: None,
            last_take: Vec::new(),
        }
    }

    /// The speech-trimmed PCM of the last take, at [`Self::sample_rate`]. Empty when the last
    /// listen heard no speech or used a remote recognizer that did not capture local audio.
    pub fn last_take_pcm(&self) -> &[i16] {
        &self.last_take
    }

    /// The rate [`Self::last_take_pcm`] is sampled at.
    pub fn sample_rate(&self) -> u16 {
        self.config.sample_rate
    }

    /// Ask every stage of this session to stop what it is doing. Safe to call from any thread.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// User barged in over the assistant: stop playback and invalidate the
    /// current turn's generation so any late TTS chunk is dropped.
    pub fn barge_in(&self) -> u64 {
        self.cancel.cancel();
        self.firewall.barge_in()
    }

    pub fn current_turn_generation(&self) -> u64 {
        self.firewall.current()
    }

    /// Start a tool turn off the audio loop. The optional `ack` is spoken first ("Let me
    /// check."), then `work` runs on a background thread. The session stays free to listen and
    /// speak while it runs; [`Self::take_thinking_result`] collects the answer at the next safe
    /// point. Starting a new turn replaces an unfinished one.
    pub fn spawn_thinking<F>(&mut self, ack: Option<&str>, work: F) -> Result<()>
    where
        F: FnOnce() -> Result<String> + Send + 'static,
    {
        if let Some(ack) = ack.filter(|a| !a.trim().is_empty()) {
            self.speak(ack)?;
        }
        let generation = self.firewall.current();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        self.thinking = Some(ThinkingTask {
            generation,
            result: rx,
            pending: None,
        });
        Ok(())
    }

    /// True while a background tool turn has not been collected yet.
    pub fn is_thinking(&self) -> bool {
        self.thinking.is_some()
    }

    /// Collect a finished background turn without blocking. Returns the answer only when the
    /// work is done and the session is at a safe point — not capturing, not speaking — and the
    /// turn was not barged in since it started. A stale result is dropped.
    pub fn take_thinking_result(&mut self) -> Option<Result<String>> {
        let stale = match self.thinking.as_ref() {
            Some(t) => self.firewall.current() != t.generation,
            None => return None,
        };
        if stale {
            self.thinking = None;
            return None;
        }
        let task = self.thinking.as_mut()?;
        if task.pending.is_none() {
            match task.result.try_recv() {
                Ok(res) => task.pending = Some(res),
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    task.pending = Some(Err(VoiceError::InvalidAudio(
                        "thinking worker stopped".into(),
                    )));
                }
            }
        }
        if self.phase != VoicePhase::Idle {
            return None;
        }
        self.thinking.take().and_then(|t| t.pending)
    }

    /// The session's cancel token, for callers that wire their own interrupt sources (a signal
    /// handler, a keypress watcher) to this session.
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Replace the session's cancel token with a shared one managed by the caller.
    pub fn set_cancel_token(&mut self, cancel: CancelToken) {
        self.cancel = cancel;
    }

    /// Whether the underlying player reports live output RMS amplitude.
    pub fn reports_output_level(&self) -> bool {
        self.player.reports_level()
    }

    /// Where the session is right now. `Idle` after every abort, success or failure.
    pub fn phase(&self) -> VoicePhase {
        self.phase
    }

    /// Clear the cancel flag and return to `Idle`, for reuse after a completed or aborted turn.
    pub fn reset(&mut self) {
        self.cancel.reset();
        self.phase = VoicePhase::Idle;
    }

    /// Play a finished WAV clip as-is — a short act sound (a chime, a ping), not speech: no
    /// synthesizer runs and no text is shaped, so the clip goes straight to the player under
    /// the session's cancel token, `Speaking` for the play and `Idle` again after it, failure
    /// included. An empty clip is refused before the player is touched.
    pub fn play_wav(&mut self, wav: &[u8]) -> Result<()> {
        if let Err(err) = self.cancel.check() {
            if matches!(err, VoiceError::Cancelled) {
                self.firewall.barge_in();
            }
            return Err(err);
        }
        if wav.is_empty() {
            return Err(VoiceError::InvalidAudio("no audio to play".into()));
        }
        self.phase = VoicePhase::Speaking;
        let played = self.player.play_cancellable(wav, &self.cancel);
        self.phase = VoicePhase::Idle;
        if matches!(played, Err(VoiceError::Cancelled)) {
            // Interrupted mid-reply: invalidate this turn's generation so any
            // late audio from it is dropped.
            self.firewall.barge_in();
        }
        played
    }

    pub fn listen_once(&mut self) -> Result<Option<String>> {
        // No new turn while a reply is playing; barge-in must cancel first.
        if self.phase == VoicePhase::Speaking {
            return Err(VoiceError::InputSuspended);
        }
        self.phase = VoicePhase::Capturing;
        let turn = self.listen_turn();
        if turn.is_err() {
            self.phase = VoicePhase::Idle;
        }
        turn
    }

    /// Listen with live captions: `on_partial` is called with the transcript of what has been
    /// said so far, roughly every [`PARTIAL_INTERVAL_MS`] while the operator is still speaking,
    /// and only when the text actually changed. The final transcript is delivered as the last
    /// caption, so a caption line ends on the authoritative text instead of on a guess made from
    /// the tail of the take, and it is also the return value — the same one [`listen_once`]
    /// produces for the same audio, because the take is trimmed and transcribed by the same code.
    /// Captioning is best effort: an engine that cannot caption, or a model that is not on disk,
    /// costs the captions, never the turn.
    pub fn listen_live<F: FnMut(&str)>(&mut self, on_partial: F) -> Result<Option<String>>
    where
        R: Captioner,
    {
        self.listen_live_tapped(on_partial, |_| {})
    }

    /// [`Self::listen_live`] with a level tap: `on_level` hears the RMS of every chunk as it
    /// arrives, before any caption gating, so a caller can react to energy mid-take (the
    /// companion's barge-in) instead of learning about speech only from partial text. A
    /// recognizer that does not capture local audio never fires it.
    pub fn listen_live_tapped<F: FnMut(&str), G: FnMut(f32)>(
        &mut self,
        on_partial: F,
        on_level: G,
    ) -> Result<Option<String>>
    where
        R: Captioner,
    {
        self.listen_live_tapped_with_prefix(&[], on_partial, on_level)
    }

    /// [`Self::listen_live_tapped`] with raw microphone samples prepended to the new take.
    ///
    /// The companion uses this after a barge-in: the barge monitor retains the ~1.2 s of
    /// microphone audio leading to the interruption, so the next listen prepends it and the
    /// interrupted words reach partial captions and the final transcription instead of being
    /// lost before capture opens. The prefix's levels do not fire `on_level`.
    pub fn listen_live_tapped_with_prefix<F: FnMut(&str), G: FnMut(f32)>(
        &mut self,
        prefix: &[i16],
        on_partial: F,
        on_level: G,
    ) -> Result<Option<String>>
    where
        R: Captioner,
    {
        self.listen_live_tapped_with_prefix_and_chunks(prefix, on_partial, on_level, |_| {})
    }

    /// [`Self::listen_live_tapped_with_prefix`] with a raw-chunk tap: `on_chunk` receives every
    /// config-rate mono chunk as it arrives, which is what feeds an acoustic wake detector or
    /// another live monitor without opening a second microphone. Only local capture fires it.
    pub fn listen_live_tapped_with_prefix_and_chunks<F, G, H>(
        &mut self,
        prefix: &[i16],
        mut on_partial: F,
        mut on_level: G,
        mut on_chunk: H,
    ) -> Result<Option<String>>
    where
        R: Captioner,
        F: FnMut(&str),
        G: FnMut(f32),
        H: FnMut(&[i16]),
    {
        // The browser bridge records in the page, so there is no local audio to caption. The
        // plain path is the honest one, and it needs no microphone.
        if !self.recognizer.captures_audio() {
            return self.listen_once();
        }
        self.phase = VoicePhase::Capturing;
        let turn = self.listen_live_turn(prefix, &mut on_partial, &mut on_level, &mut on_chunk);
        if turn.is_err() {
            self.phase = VoicePhase::Idle;
        }
        turn
    }

    /// Capture one utterance while streaming mic RMS levels via `on_level`, without running
    /// intermediate partial ASR decodes. Cuts per-utterance ASR work to a single final decode.
    pub fn listen_tapped<G: FnMut(f32)>(&mut self, mut on_level: G) -> Result<Option<String>> {
        if !self.config.stt_enabled {
            return Err(VoiceError::SttDisabled);
        }
        self.last_take.clear();
        if !self.recognizer.captures_audio() {
            return self.listen_once();
        }
        self.phase = VoicePhase::Capturing;
        let max_ms = self.config.max_record_ms;
        let pcm = self
            .source
            .record_streaming(max_ms, &self.cancel, &mut |chunk: &[i16]| {
                on_level(chunk_rms(chunk));
            });
        let pcm = match pcm {
            Ok(pcm) => pcm,
            Err(err) => {
                self.phase = VoicePhase::Idle;
                return Err(err);
            }
        };
        self.transcribe_take(pcm)
    }

    fn listen_turn(&mut self) -> Result<Option<String>> {
        // A direction the operator turned off refuses before the microphone opens: the honest
        // error is the feedback, never a turn spent recording into a deaf session.
        if !self.config.stt_enabled {
            return Err(VoiceError::SttDisabled);
        }
        self.last_take.clear();
        // The browser bridge records the microphone in the page; opening the local one as well
        // would be a second microphone for one utterance, and its audio would be thrown away.
        if !self.recognizer.captures_audio() {
            self.phase = VoicePhase::Transcribing;
            let turn = self.recognizer.transcribe_cancellable(&[], &self.cancel);
            self.phase = VoicePhase::Idle;
            return match turn {
                Ok(text) => Ok(text),
                Err(VoiceError::Cancelled) => Err(VoiceError::Cancelled),
                // The bridge is gone and the recognizer left its note. Record the take now and
                // transcribe it locally, so the fallback is real audio rather than silence.
                Err(_) => {
                    let pcm = self
                        .source
                        .record_cancellable(self.config.max_record_ms, &self.cancel)?;
                    self.transcribe_take_with(pcm, true)
                }
            };
        }
        let pcm = self
            .source
            .record_cancellable(self.config.max_record_ms, &self.cancel)?;
        self.transcribe_take(pcm)
    }

    /// The half both listen paths share: trim the take to its speech, then transcribe it. One
    /// implementation, so a live turn cannot end on a different transcript than a plain one.
    fn transcribe_take(&mut self, pcm: Vec<i16>) -> Result<Option<String>> {
        self.transcribe_take_with(pcm, false)
    }

    /// `local_only` skips the selected provider: the path a failed bridge takes so it is not
    /// opened a second time for the take that was just recorded for the fallback.
    fn transcribe_take_with(&mut self, pcm: Vec<i16>, local_only: bool) -> Result<Option<String>> {
        self.last_take.clear();
        if pcm.len() < self.config.sample_rate as usize / 100 {
            self.phase = VoicePhase::Idle;
            return Ok(None);
        }
        let Some((start, end)) = detect_speech(
            &pcm,
            self.config.rms_threshold,
            self.config.floor_ratio,
            self.config.min_speech_ms,
            self.config.hangover_ms,
            self.config.sample_rate,
        ) else {
            self.phase = VoicePhase::Idle;
            if is_loud(&pcm, self.config.sample_rate) {
                self.note(
                    "the microphone hears continuous loud audio — pause playback or use \
                     headphones; speech cannot be separated from it",
                );
            }
            return Ok(None);
        };
        self.phase = VoicePhase::Transcribing;
        let mut take = pcm[start..end].to_vec();
        self.last_take = take.clone();
        crate::dsp::condition_for_stt(&mut take, self.config.sample_rate, true);
        let turn = if local_only {
            self.recognizer.transcribe_local(&take, &self.cancel)
        } else {
            self.recognizer.transcribe_cancellable(&take, &self.cancel)
        };
        self.phase = VoicePhase::Idle;
        turn
    }

    fn listen_live_turn(
        &mut self,
        prefix: &[i16],
        on_partial: &mut dyn FnMut(&str),
        on_level: &mut dyn FnMut(f32),
        on_chunk: &mut dyn FnMut(&[i16]),
    ) -> Result<Option<String>>
    where
        R: Captioner,
    {
        if !self.config.stt_enabled {
            return Err(VoiceError::SttDisabled);
        }
        self.last_take.clear();
        // Pay the model load before the microphone opens: on an integrated GPU the first decode
        // compiles kernels for tens of seconds, and doing that inside the first caption reads as a
        // hung microphone.
        if let Err(err) = self.recognizer.warm() {
            self.note(&format!("live captions are unavailable: {err}"));
        }
        let sample_rate = self.config.sample_rate;
        let step = samples_for(sample_rate, PARTIAL_INTERVAL_MS);
        let window = samples_for(sample_rate, PARTIAL_WINDOW_MS);
        let max_ms = self.config.max_record_ms;
        let absolute = self.config.rms_threshold;
        let ratio = self.config.floor_ratio;
        let min_speech_ms = self.config.min_speech_ms;
        let hangover_ms = self.config.hangover_ms;

        let Self {
            source,
            recognizer,
            cancel,
            ..
        } = self;
        let mut buffer: Vec<i16> = prefix.to_vec();
        let mut caption = String::new();
        let mut next_at = 0usize;
        let mut caption_due = Instant::now();
        let mut caption_error: Option<String> = None;
        let pcm = source.record_streaming(max_ms, cancel, &mut |chunk: &[i16]| {
            on_chunk(chunk);
            on_level(chunk_rms(chunk));
            buffer.extend_from_slice(chunk);
            if caption_error.is_some() {
                return;
            }
            // Two gates: enough new audio to be worth a decode, and enough wall time since the
            // last one. The second is what keeps a slow decoder from being asked again for every
            // chunk that arrived while it worked — the audio is queued, not lost, and the final
            // transcript covers the words no caption got to.
            if buffer.len() < next_at || Instant::now() < caption_due {
                return;
            }
            next_at = buffer.len() + step;
            // Silence is not captioned: the gate that ends the take also decides when a caption
            // is worth asking for, so a quiet room never reaches the model.
            if detect_speech(
                &buffer,
                absolute,
                ratio,
                min_speech_ms,
                hangover_ms,
                sample_rate,
            )
            .is_none()
            {
                return;
            }
            let tail = &buffer[buffer.len().saturating_sub(window)..];
            let started = Instant::now();
            match recognizer.transcribe_partial(tail) {
                Ok(text) if !text.is_empty() && text != caption => {
                    caption = text;
                    on_partial(&caption);
                }
                Ok(_) => {}
                Err(VoiceError::Cancelled) => {}
                Err(err) => {
                    caption_error.get_or_insert_with(|| err.to_string());
                }
            }
            // The next decode is allowed once the last one has been paid for. The 400 ms
            // cadence is already enforced by `next_at` in samples, which for audio arriving in
            // real time is 400 ms of speech; this only adds the time a slow decoder spent.
            caption_due = started + started.elapsed();
        })?;
        if let Some(err) = caption_error {
            self.note(&format!("live captions are unavailable: {err}"));
        }
        let mut combined = Vec::with_capacity(prefix.len() + pcm.len());
        combined.extend_from_slice(prefix);
        combined.extend_from_slice(&pcm);
        let turn = self.transcribe_take(combined)?;
        if let Some(text) = &turn
            && *text != caption
        {
            on_partial(text);
        }
        Ok(turn)
    }

    /// Speak a reply. Interruptible: a cancel during synthesis or playback returns
    /// [`VoiceError::Cancelled`], which callers tell apart from the empty-reply refusal.
    pub fn speak(&mut self, text: &str) -> Result<()> {
        self.cancel.check()?;
        // A direction the operator turned off says so instead of speaking: nothing is
        // synthesized and no cloud provider is called.
        if !self.config.tts_enabled {
            return Err(VoiceError::TtsDisabled);
        }
        if text.trim().is_empty() {
            return Err(VoiceError::Config(
                "refusing to speak an empty reply".into(),
            ));
        }
        let spoken = spoken_text(text);
        if spoken.is_empty() {
            return Err(VoiceError::Config(
                "refusing to speak a reply with nothing but layout in it".into(),
            ));
        }
        self.phase = VoicePhase::Speaking;
        let turn = self.speak_turn(&spoken);
        self.phase = VoicePhase::Idle;
        turn
    }

    fn speak_turn(&mut self, text: &str) -> Result<()> {
        if let Some(turn) = self.try_raw_turn(text) {
            return turn;
        }
        let wav = self.synth.synthesize_cancellable(text, &self.cancel)?;
        if wav.is_empty() {
            return Err(VoiceError::InvalidAudio(
                "synthesizer produced no audio".into(),
            ));
        }
        self.player.play_cancellable(&wav, &self.cancel)
    }

    /// The streaming fast path: the local voice's raw PCM straight into the player helper, so
    /// playback starts on the first samples instead of after the last. `None` means "no plan, use
    /// the WAV path". A failure the operator could already have heard is `Some(Err)`: speaking
    /// the reply again from the top would be worse than reporting it.
    fn try_raw_turn(&mut self, text: &str) -> Option<Result<()>> {
        if self.player.reports_level() {
            return None;
        }
        let producer = self.synth.raw_producer()?;
        // A named output device belongs to the built-in player; paplay would go to the server's
        // default sink instead, so a named device keeps the WAV path that honours it.
        if self
            .config
            .output_device
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty())
        {
            return None;
        }
        // The consumer is the configured player helper in a raw-capable mode. Nothing is
        // substituted here: a helper that cannot take raw samples leaves the WAV path in charge,
        // which keeps its own fallback tiers.
        let player = self.config.player_helper.trim();
        let player_name = Path::new(player)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| player.to_owned());
        let player_args = player_raw_args(&player_name, producer.sample_rate)?;
        which(player)?;
        if let Err(err) = self.cancel.check() {
            return Some(Err(err));
        }
        match crate::helpers::stream_piped(
            (&producer.program, &producer.args),
            (player, &player_args),
            text,
            60,
            &self.cancel,
        ) {
            Ok(()) => Some(Ok(())),
            // The player never ran: nothing was heard, so the WAV path — with its own fallback
            // tiers — speaks instead. Said out loud rather than swallowed.
            Err(failure) if failure.player_failed => {
                self.note(&format!(
                    "raw playback through {player} failed after {} bytes ({}); using the WAV path",
                    failure.bytes, failure.error
                ));
                None
            }
            Err(failure) => Some(Err(failure.error)),
        }
    }

    /// Speak a reply sentence by sentence: the first sentence starts playing while the second is
    /// still being synthesized, so the operator hears Vikram begin instead of waiting out the
    /// whole reply. Cancellation stops synthesis and playback; a synthesis failure on sentence N
    /// still plays 1..N-1 first, because those sentences are already spoken.
    ///
    /// The local voice goes one step further when it can: [`try_raw_turn`](Self::try_raw_turn)
    /// pipes piper's raw PCM into the player, so the first sentence is audible before the reply's
    /// WAV would have existed and the sentence split is not needed at all.
    pub fn speak_streaming(&mut self, text: &str) -> Result<()>
    where
        Y: Sync,
    {
        self.cancel.check()?;
        if !self.config.tts_enabled {
            return Err(VoiceError::TtsDisabled);
        }
        if text.trim().is_empty() {
            return Err(VoiceError::Config(
                "refusing to speak an empty reply".into(),
            ));
        }
        let spoken = spoken_text(text);
        if spoken.is_empty() {
            return Err(VoiceError::Config(
                "refusing to speak a reply with nothing but layout in it".into(),
            ));
        }
        let chunks = sentences(&spoken);
        self.phase = VoicePhase::Speaking;
        let turn = if let Some(turn) = self.try_raw_turn(&spoken) {
            turn
        } else if chunks.len() == 1 {
            self.speak_turn(&chunks[0])
        } else {
            self.stream_turn(&chunks)
        };
        self.phase = VoicePhase::Idle;
        turn
    }

    /// Speak fragments as they arrive, one `next()` call per fragment the caller has ready
    /// (`None` ends the turn). Unlike [`speak_streaming`](Self::speak_streaming) over a whole
    /// reply, the first fragment starts synthesizing as soon as it exists: synthesis of the
    /// next fragment runs ahead of playback of the current one on a scoped worker thread,
    /// bounded by [`PENDING_WAVS`] finished WAVs, so a slow decoder can never queue an
    /// unbounded backlog — the producer blocks on the bounded channel, and a cancel drops
    /// the channel, which stops the worker instead of leaving it synthesizing for nobody.
    /// A fragment is cleaned and sentence-split exactly as a whole reply is; the raw-PCM
    /// fast path has no queue to run ahead in, so it stays sequential per fragment.
    pub fn speak_live_streaming<F>(&mut self, mut next: F) -> Result<()>
    where
        F: FnMut() -> Option<String> + Send,
        Y: Sync,
    {
        self.cancel.check()?;
        if !self.config.tts_enabled {
            return Err(VoiceError::TtsDisabled);
        }
        self.phase = VoicePhase::Speaking;
        let turn = self.live_turn(&mut next);
        self.phase = VoicePhase::Idle;
        turn
    }

    fn live_turn<F>(&mut self, next: &mut F) -> Result<()>
    where
        F: FnMut() -> Option<String> + Send,
        Y: Sync,
    {
        if self.synth.raw_producer().is_some() && !self.player.reports_level() {
            let generation = self.firewall.next_turn();
            while let Some(fragment) = next() {
                let spoken = spoken_text(&fragment);
                if spoken.is_empty() {
                    continue;
                }
                for piece in sentences(&spoken) {
                    if !self.firewall.accepts(generation) {
                        return self.cancel.check();
                    }
                    let wav = match self.synth.synthesize_cancellable(&piece, &self.cancel) {
                        Ok(wav) => wav,
                        Err(VoiceError::Cancelled) => {
                            self.firewall.barge_in();
                            return self.cancel.check();
                        }
                        Err(err) => return Err(err),
                    };
                    if !self.firewall.accepts(generation) {
                        return self.cancel.check();
                    }
                    match self.player.play_cancellable(&wav, &self.cancel) {
                        Ok(()) => {}
                        Err(VoiceError::Cancelled) => {
                            self.firewall.barge_in();
                            return self.cancel.check();
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            return self.cancel.check();
        }
        let Self {
            synth,
            player,
            cancel,
            ..
        } = self;
        let synth: &Y = synth;
        let play_cancel = cancel.clone();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>>>(PENDING_WAVS);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                while !worker_cancel.is_cancelled() {
                    let Some(fragment) = next() else {
                        break;
                    };
                    let spoken = spoken_text(&fragment);
                    if spoken.is_empty() {
                        continue;
                    }
                    for piece in sentences(&spoken) {
                        if worker_cancel.is_cancelled() {
                            return;
                        }
                        let wav = synth.synthesize_cancellable(&piece, &worker_cancel);
                        let failed = wav.is_err();
                        if tx.send(wav).is_err() || failed {
                            return;
                        }
                    }
                }
            });
            let result = (|| -> Result<()> {
                while let Ok(wav) = rx.recv() {
                    match wav {
                        Ok(wav) => {
                            if wav.is_empty() {
                                return Err(VoiceError::InvalidAudio(
                                    "synthesizer produced no audio".into(),
                                ));
                            }
                            play_cancel.check()?;
                            player.play_cancellable(&wav, &play_cancel)?;
                        }
                        Err(err) => return Err(err),
                    }
                }
                play_cancel.check()
            })();
            drop(rx);
            result
        })
    }

    fn stream_turn(&mut self, chunks: &[String]) -> Result<()>
    where
        Y: Sync,
    {
        debug_assert!(
            !chunks.is_empty(),
            "spoken text always yields at least one chunk"
        );
        let Self {
            synth,
            player,
            cancel,
            ..
        } = self;
        let synth: &Y = synth;
        let play_cancel = cancel.clone();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>>>(PENDING_WAVS);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                for chunk in chunks {
                    if worker_cancel.is_cancelled() {
                        return;
                    }
                    let wav = synth.synthesize_cancellable(chunk, &worker_cancel);
                    let failed = wav.is_err();
                    if tx.send(wav).is_err() || failed {
                        return;
                    }
                }
            });
            // Receiving in order is what keeps playback in order: one channel, one producer.
            let result = (|| -> Result<()> {
                for _ in chunks {
                    match rx.recv() {
                        Ok(Ok(wav)) => {
                            if wav.is_empty() {
                                return Err(VoiceError::InvalidAudio(
                                    "synthesizer produced no audio".into(),
                                ));
                            }
                            player.play_cancellable(&wav, &play_cancel)?;
                        }
                        Ok(Err(err)) => return Err(err),
                        Err(_) => break,
                    }
                }
                // A worker that stopped without a word stopped for the cancel token; calling that
                // success would report an interrupted reply as fully spoken.
                play_cancel.check()
            })();
            drop(rx);
            result
        })
    }

    /// Probe the stages, plus every run-time degrade note the engines have accumulated.
    pub fn status(&mut self) -> VoiceStatus {
        let mut status = probe(&self.config);
        status.notes.extend(self.recognizer.notes());
        status.notes.extend(self.synth.notes());
        let audio = self.notes.lock().unwrap_or_else(|err| err.into_inner());
        status.notes.extend(audio.iter().cloned());
        status
    }

    /// Record something the operator should hear about this session's audio, once.
    fn note(&self, text: &str) {
        let mut notes = self.notes.lock().unwrap_or_else(|err| err.into_inner());
        if !notes.iter().any(|existing| existing == text) {
            notes.push(text.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    fn the_length_scale_is_the_reciprocal_of_the_word_rate() {
        assert_eq!(length_scale_for(175), "1.00");
        assert_eq!(length_scale_for(350), "0.50");
        assert_eq!(length_scale_for(87), "2.01");
        // A zero rate is a config bug, not a division by zero.
        assert_eq!(length_scale_for(0), "175.00");
    }

    #[test]
    fn piper_raw_args_name_the_voice_and_ask_for_pcm_on_stdout() {
        let args = piper_raw_args(Path::new("/voices/en_GB-alan-low.onnx"), "0.50", 0.8);
        assert_eq!(
            args,
            vec![
                "--model",
                "/voices/en_GB-alan-low.onnx",
                "--output_raw",
                "--length_scale",
                "0.50",
                "--volume",
                "0.80",
            ]
        );
        // The file path's flags must not leak in: a raw stream is not written to a file.
        assert!(!args.iter().any(|arg| arg == "--output_file"));
    }

    #[test]
    fn piper_volume_is_clamped_into_range() {
        let args = piper_raw_args(Path::new("v.onnx"), "1.00", 4.0);
        assert_eq!(args.last().map(String::as_str), Some("1.00"));
    }

    #[test]
    fn the_player_is_told_the_rate_and_that_the_stream_is_raw() {
        let paplay = player_raw_args("paplay", 16_000).expect("paplay can play raw pcm");
        assert!(paplay.iter().any(|arg| arg == "--raw"));
        assert!(paplay.iter().any(|arg| arg == "--format=s16le"));
        assert!(paplay.iter().any(|arg| arg == "--rate=16000"));
        assert!(paplay.iter().any(|arg| arg == "--channels=1"));
        // paplay opens `-` as a file and fails; stdin is only read when no FILE is given.
        assert!(!paplay.iter().any(|arg| arg == "-"));

        let aplay = player_raw_args("aplay", 22_050).expect("aplay can play raw pcm");
        assert_eq!(
            aplay,
            vec!["-f", "S16_LE", "-r", "22050", "-c", "1", "-t", "raw", "-"]
        );
    }

    #[test]
    fn a_helper_that_cannot_read_raw_pcm_has_no_plan() {
        assert!(player_raw_args("mpv", 16_000).is_none());
        assert!(player_raw_args("", 16_000).is_none());
    }

    #[test]
    fn the_sidecar_sits_beside_the_model_with_json_appended() {
        assert_eq!(
            sidecar_path(Path::new("/voices/en_GB-alan-low.onnx")),
            PathBuf::from("/voices/en_GB-alan-low.onnx.json")
        );
    }

    #[test]
    fn the_sample_rate_comes_from_the_sidecars_audio_block() {
        // The shape piper writes, and the rate this machine's voice actually declares.
        let json =
            r#"{"audio":{"sample_rate":16000,"quality":"low"},"espeak":{"voice":"en-gb-x-rp"}}"#;
        assert_eq!(sample_rate_from_sidecar(json), Some(16_000));
        let other = r#"{"audio":{"sample_rate":22050}}"#;
        assert_eq!(sample_rate_from_sidecar(other), Some(22_050));
    }

    #[test]
    fn an_absent_or_broken_sidecar_yields_no_rate_instead_of_a_guess() {
        assert_eq!(sample_rate_from_sidecar("{}"), None);
        assert_eq!(sample_rate_from_sidecar(r#"{"audio":{}}"#), None);
        assert_eq!(sample_rate_from_sidecar("not json at all"), None);
        assert_eq!(
            sample_rate_from_sidecar(r#"{"audio":{"sample_rate":0}}"#),
            None
        );
        assert_eq!(
            sample_rate_from_sidecar(r#"{"audio":{"sample_rate":96000}}"#),
            None,
            "a rate that cannot be a u16 is not a rate this player can be told"
        );
    }

    #[test]
    fn a_voice_with_a_sidecar_reports_its_rate_and_one_without_reports_none() {
        let scratch = Scratch::new().unwrap();
        let model = scratch.path().join("voice.onnx");
        std::fs::write(&model, b"not a model").unwrap();
        assert_eq!(voice_sample_rate(&model), None);
        std::fs::write(sidecar_path(&model), br#"{"audio":{"sample_rate":16000}}"#).unwrap();
        assert_eq!(voice_sample_rate(&model), Some(16_000));
    }

    /// A synthesizer that always offers a raw producer, so the session's own gates are what the
    /// test is measuring.
    struct PlanSynth;
    impl Synthesizer for PlanSynth {
        fn synthesize(&self, _: &str) -> Result<Vec<u8>> {
            Ok(b"RIFFfake".to_vec())
        }

        fn raw_producer(&self) -> Option<RawProducer> {
            Some(RawProducer {
                program: "cat".into(),
                args: Vec::new(),
                sample_rate: 16_000,
            })
        }
    }

    fn plan_session(
        config: VoiceConfig,
    ) -> VoiceSession<FakeSource, FakeRecognizer, PlanSynth, FakePlayer> {
        VoiceSession::with_parts(
            config,
            FakeSource(Vec::new()),
            FakeRecognizer {
                text: None,
                calls: Arc::new(AtomicUsize::new(0)),
            },
            PlanSynth,
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        )
    }

    #[test]
    fn a_player_that_cannot_take_raw_samples_keeps_the_wav_path() {
        let config = VoiceConfig {
            enabled: true,
            player_helper: "mpv".into(),
            ..Default::default()
        };
        assert!(
            plan_session(config).try_raw_turn("hello").is_none(),
            "no substitution: a helper without raw mode leaves the WAV path in charge"
        );
    }

    #[test]
    fn a_named_output_device_keeps_the_wav_path() {
        let config = VoiceConfig {
            enabled: true,
            player_helper: "cat".into(),
            output_device: Some("Studio Monitors".into()),
            ..Default::default()
        };
        assert!(
            plan_session(config).try_raw_turn("hello").is_none(),
            "paplay would go to the server default and ignore the named device"
        );
    }

    #[test]
    fn a_raw_turn_without_a_raw_capable_player_is_not_a_failure_and_says_nothing() {
        let config = VoiceConfig {
            enabled: true,
            player_helper: "mpv".into(),
            ..Default::default()
        };
        let mut session = plan_session(config);
        assert!(session.try_raw_turn("hello").is_none());
        assert!(
            session.notes.lock().unwrap().is_empty(),
            "no plan is not a failure, so nothing is said about it"
        );
    }

    #[test]
    fn a_synthesizer_that_cannot_stream_has_no_raw_producer() {
        // The default is what keeps every existing engine on the WAV path.
        assert!(FakeSynth(b"RIFFfake".to_vec()).raw_producer().is_none());
    }

    #[test]
    fn a_missing_piper_leaves_the_wav_path_to_report_it() {
        let config = VoiceConfig {
            tts_helper: "piper-that-is-not-installed".into(),
            tts_voice: Some(PathBuf::from("/voices/en_GB-alan-low.onnx")),
            ..Default::default()
        };
        assert!(
            HelperSynth::new(&config).raw_producer().is_none(),
            "no piper means no plan, and one honest error from the file path"
        );
    }

    struct FakeSource(Vec<i16>);
    impl AudioSource for FakeSource {
        fn record(&mut self, _: u64) -> Result<Vec<i16>> {
            Ok(self.0.clone())
        }
    }

    struct FakeRecognizer {
        text: Option<String>,
        calls: Arc<AtomicUsize>,
    }
    impl Recognizer for FakeRecognizer {
        fn transcribe(&mut self, _: &[i16]) -> Result<Option<String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.text.clone())
        }
    }

    struct FakeSynth(Vec<u8>);
    impl Synthesizer for FakeSynth {
        fn synthesize(&self, _: &str) -> Result<Vec<u8>> {
            Ok(self.0.clone())
        }
    }

    struct FakePlayer(Arc<Mutex<Vec<u8>>>);
    impl Player for FakePlayer {
        fn play(&mut self, wav: &[u8]) -> Result<()> {
            *self.0.lock().unwrap() = wav.to_vec();
            Ok(())
        }
    }

    type FakeSession = VoiceSession<FakeSource, FakeRecognizer, FakeSynth, FakePlayer>;

    fn session(
        pcm: Vec<i16>,
        transcript: Option<&str>,
    ) -> (FakeSession, Arc<AtomicUsize>, Arc<Mutex<Vec<u8>>>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let session = VoiceSession::with_parts(
            config,
            FakeSource(pcm),
            FakeRecognizer {
                text: transcript.map(str::to_owned),
                calls: calls.clone(),
            },
            FakeSynth(b"RIFFfake".to_vec()),
            FakePlayer(heard.clone()),
        );
        (session, calls, heard)
    }

    /// A word inside a quiet room: the gate needs a floor to measure against and a burst long
    /// enough to count as speech, so a bare tone is not a valid fixture any more.
    fn speech() -> Vec<i16> {
        let mut pcm = vec![0i16; 1_600];
        pcm.extend((0..4_800).map(|i| ((i as f64 * 0.08).sin() * 16_000.0) as i16));
        pcm.extend(vec![0i16; 1_600]);
        pcm
    }

    #[test]
    fn silence_never_reaches_the_recognizer() {
        let (mut session, calls, _) = session(vec![0; 3_200], Some("hello"));
        assert_eq!(session.listen_once().unwrap(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn speech_becomes_a_transcript() {
        let (mut session, calls, _) = session(speech(), Some("hello vikram"));
        assert_eq!(
            session.listen_once().unwrap().as_deref(),
            Some("hello vikram")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_empty_transcript_is_silence_not_an_error() {
        let (mut session, _, _) = session(speech(), None);
        assert_eq!(session.listen_once().unwrap(), None);
    }

    #[test]
    fn speak_delivers_real_audio_and_refuses_empty_text() {
        let (mut session, _, heard) = session(Vec::new(), None);
        session.speak("  ").unwrap_err();
        session.speak("turn on the lights").unwrap();
        assert_eq!(*heard.lock().unwrap(), b"RIFFfake".to_vec());
    }

    #[test]
    fn play_wav_delivers_bytes_to_the_player_and_returns_to_idle() {
        let (mut session, _, heard) = session(Vec::new(), None);
        session.play_wav(b"RIFFchime").unwrap();
        assert_eq!(*heard.lock().unwrap(), b"RIFFchime".to_vec());
        assert_eq!(session.phase(), VoicePhase::Idle);
    }

    #[test]
    fn interrupted_playback_advances_turn_generation() {
        let (mut session, _, _heard) = session(Vec::new(), None);
        let before = session.current_turn_generation();
        let generation = session.firewall.next_turn();
        assert!(session.firewall.accepts(generation));
        session.cancel_token().cancel();
        let err = session.play_wav(b"RIFFpartial").unwrap_err();
        assert!(matches!(err, VoiceError::Cancelled));
        assert!(
            !session.firewall.accepts(generation),
            "barge-in must make the interrupted turn stale"
        );
        assert!(session.current_turn_generation() > before);
    }

    #[test]
    fn listen_once_is_suspended_while_speaking() {
        let (mut session, _, _heard) = session(Vec::new(), None);
        session.phase = VoicePhase::Speaking;
        let err = session.listen_once().unwrap_err();
        assert!(matches!(err, VoiceError::InputSuspended));
        assert_eq!(
            session.phase,
            VoicePhase::Speaking,
            "phase untouched by refused listen"
        );
        session.phase = VoicePhase::Idle;
        // Once idle again the guard is gone (the mock source yields nothing here).
        assert!(!matches!(
            session.listen_once(),
            Err(VoiceError::InputSuspended)
        ));
    }

    #[test]
    fn spawn_thinking_acks_and_returns_answer_at_a_safe_point() {
        let (mut session, _, heard) = session(Vec::new(), None);
        session
            .spawn_thinking(Some("Let me check."), || {
                std::thread::sleep(std::time::Duration::from_millis(30));
                Ok("The build is green.".to_string())
            })
            .unwrap();
        assert!(session.is_thinking());
        assert!(
            !heard.lock().unwrap().is_empty(),
            "the ack was spoken immediately"
        );
        // Speaking blocks the safe point: a finished result waits until playback ends.
        session.phase = VoicePhase::Speaking;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            assert!(session.take_thinking_result().is_none());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        session.phase = VoicePhase::Idle;
        let answer = session
            .take_thinking_result()
            .expect("answer at idle")
            .unwrap();
        assert_eq!(answer, "The build is green.");
        assert!(!session.is_thinking(), "collected once");
    }

    #[test]
    fn barge_in_drops_a_stale_thinking_result() {
        let (mut session, _, _) = session(Vec::new(), None);
        session
            .spawn_thinking(None, || Ok("old answer".to_string()))
            .unwrap();
        session.barge_in();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        while std::time::Instant::now() < deadline {
            assert!(session.take_thinking_result().is_none());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!session.is_thinking(), "stale turn is dropped, not kept");
    }

    #[test]
    fn play_wav_refuses_empty_audio_without_touching_the_player() {
        let (mut session, _, heard) = session(Vec::new(), None);
        let err = session.play_wav(b"").unwrap_err();
        assert!(
            matches!(err, VoiceError::InvalidAudio(_)),
            "empty audio is refused as invalid, not played: {err}"
        );
        assert!(
            heard.lock().unwrap().is_empty(),
            "the player never saw the empty clip"
        );
        assert_eq!(session.phase(), VoicePhase::Idle);
    }

    #[test]
    fn play_wav_refuses_a_cancelled_session_without_touching_the_player() {
        let (mut session, _, heard) = session(Vec::new(), None);
        session.cancel();
        assert!(matches!(
            session.play_wav(b"RIFFchime"),
            Err(VoiceError::Cancelled)
        ));
        assert!(heard.lock().unwrap().is_empty());
        assert_eq!(session.phase(), VoicePhase::Idle);
    }

    #[test]
    fn start_requires_explicit_opt_in() {
        assert!(matches!(
            VoiceSession::start(VoiceConfig::default()),
            Err(VoiceError::Disabled)
        ));
    }

    #[test]
    fn a_disabled_stt_refuses_transcription_with_an_honest_note() {
        let calls = Arc::new(AtomicUsize::new(0));
        let config = VoiceConfig {
            enabled: true,
            stt_enabled: false,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(speech()),
            FakeRecognizer {
                text: Some("hello vikram".to_owned()),
                calls: calls.clone(),
            },
            FakeSynth(b"RIFFfake".to_vec()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        let err = session.listen_once().unwrap_err();
        assert!(matches!(err, VoiceError::SttDisabled));
        assert!(
            err.to_string().contains("stt_enabled on"),
            "the note names the switch that re-enables it: {err}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a turned-off half never transcribes, so never invents an empty transcript"
        );

        // The engine itself refuses too, which is what `voice transcribe` talks to.
        let mut engine = VoiceRecognizer::new(&VoiceConfig {
            stt_enabled: false,
            ..Default::default()
        });
        assert!(matches!(
            engine.transcribe(&speech()),
            Err(VoiceError::SttDisabled)
        ));
    }

    #[test]
    fn cancel_before_listen_aborts_without_touching_the_source() {
        struct CountingSource(Arc<AtomicUsize>);
        impl AudioSource for CountingSource {
            fn record(&mut self, _: u64) -> Result<Vec<i16>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            CountingSource(calls.clone()),
            FakeRecognizer {
                text: None,
                calls: Arc::new(AtomicUsize::new(0)),
            },
            FakeSynth(Vec::new()),
            FakePlayer(heard),
        );
        session.cancel();
        assert!(matches!(session.listen_once(), Err(VoiceError::Cancelled)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    struct BlockingSource {
        calls: Arc<AtomicUsize>,
    }

    impl AudioSource for BlockingSource {
        fn record(&mut self, _: u64) -> Result<Vec<i16>> {
            Err(VoiceError::Cancelled)
        }

        fn record_cancellable(&mut self, _: u64, cancel: &crate::CancelToken) -> Result<Vec<i16>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            abort_on_cancel(cancel)?;
            Ok(Vec::new())
        }
    }

    struct BlockingRecognizer {
        calls: Arc<AtomicUsize>,
    }

    impl Recognizer for BlockingRecognizer {
        fn transcribe(&mut self, _: &[i16]) -> Result<Option<String>> {
            Err(VoiceError::Cancelled)
        }

        fn transcribe_cancellable(
            &mut self,
            _: &[i16],
            cancel: &crate::CancelToken,
        ) -> Result<Option<String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            abort_on_cancel(cancel)?;
            Ok(None)
        }
    }

    struct BlockingPlayer {
        calls: Arc<AtomicUsize>,
    }

    impl Player for BlockingPlayer {
        fn play(&mut self, _: &[u8]) -> Result<()> {
            Err(VoiceError::Cancelled)
        }

        fn play_cancellable(&mut self, _: &[u8], cancel: &crate::CancelToken) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            abort_on_cancel(cancel)
        }
    }

    /// The engine contract: poll the token, not the deadline; a missing cancel must trip the
    /// test's safety fuse instead of hanging the suite.
    fn abort_on_cancel(cancel: &crate::CancelToken) -> Result<()> {
        let started = std::time::Instant::now();
        while !cancel.is_cancelled() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "cancellation was not honored within 5s"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        Err(VoiceError::Cancelled)
    }
    fn cancel_soon(token: crate::CancelToken, after_ms: u64) {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(after_ms));
            token.cancel();
        });
    }

    #[test]
    fn cancel_during_capture_aborts_before_transcription() {
        let source_calls = Arc::new(AtomicUsize::new(0));
        let recognizer_calls = Arc::new(AtomicUsize::new(0));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            BlockingSource {
                calls: source_calls.clone(),
            },
            BlockingRecognizer {
                calls: recognizer_calls.clone(),
            },
            FakeSynth(Vec::new()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        cancel_soon(session.cancel_token(), 30);
        assert!(matches!(session.listen_once(), Err(VoiceError::Cancelled)));
        assert_eq!(session.phase(), VoicePhase::Idle);
        assert_eq!(source_calls.load(Ordering::SeqCst), 1);
        assert_eq!(recognizer_calls.load(Ordering::SeqCst), 0);
    }

    /// A source that counts how often it is asked for audio: a browser turn must ask zero times.
    struct CountingSource(Arc<AtomicUsize>);
    impl AudioSource for CountingSource {
        fn record(&mut self, _: u64) -> Result<Vec<i16>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0i16; 1_600])
        }
    }

    /// A recognizer shaped like the browser bridge: it has words without a local take.
    struct BridgeLike {
        text: Option<String>,
        calls: Arc<AtomicUsize>,
        captions: Arc<AtomicUsize>,
    }
    impl Recognizer for BridgeLike {
        fn transcribe(&mut self, _: &[i16]) -> Result<Option<String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.text.clone())
        }
        fn captures_audio(&self) -> bool {
            false
        }
    }
    impl Captioner for BridgeLike {
        fn transcribe_partial(&mut self, _: &[i16]) -> Result<String> {
            self.captions.fetch_add(1, Ordering::SeqCst);
            Ok(String::new())
        }
    }

    #[test]
    fn a_bridge_session_opens_no_microphone_for_a_turn_or_a_caption() {
        let source_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let captions = Arc::new(AtomicUsize::new(0));
        let mut session = VoiceSession::with_parts(
            VoiceConfig {
                enabled: true,
                ..Default::default()
            },
            CountingSource(source_calls.clone()),
            BridgeLike {
                text: Some("from the browser".into()),
                calls: calls.clone(),
                captions: captions.clone(),
            },
            FakeSynth(Vec::new()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        let mut shown = Vec::new();
        let text = session
            .listen_live(|caption| shown.push(caption.to_string()))
            .unwrap();
        assert_eq!(text.as_deref(), Some("from the browser"));
        assert_eq!(
            source_calls.load(Ordering::SeqCst),
            0,
            "a browser turn must not open the local microphone"
        );
        assert!(shown.is_empty(), "there is no local audio to caption");
        assert_eq!(captions.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one bridge turn");
        assert_eq!(session.phase(), VoicePhase::Idle);
    }

    #[test]
    fn cancel_during_transcription_aborts_before_playback() {
        let recognizer_calls = Arc::new(AtomicUsize::new(0));
        let player_calls = Arc::new(AtomicUsize::new(0));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(speech()),
            BlockingRecognizer {
                calls: recognizer_calls.clone(),
            },
            FakeSynth(b"RIFFfake".to_vec()),
            BlockingPlayer {
                calls: player_calls.clone(),
            },
        );
        cancel_soon(session.cancel_token(), 30);
        assert!(matches!(session.listen_once(), Err(VoiceError::Cancelled)));
        assert_eq!(session.phase(), VoicePhase::Idle);
        assert_eq!(recognizer_calls.load(Ordering::SeqCst), 1);
        assert_eq!(player_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_loud_room_is_reported_instead_of_a_quiet_no_speech() {
        let calls = Arc::new(AtomicUsize::new(0));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(vec![12_000i16; 16_000]),
            FakeRecognizer {
                text: Some("invented".to_owned()),
                calls: calls.clone(),
            },
            FakeSynth(Vec::new()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        assert_eq!(session.listen_once().unwrap(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing to transcribe");
        let notes = session.status().notes;
        assert!(
            notes
                .iter()
                .any(|note| note.contains("continuous loud audio")),
            "the operator must be told why nothing was heard: {notes:?}"
        );
    }

    #[test]
    fn cancel_during_playback_stops_the_speaker() {
        let player_calls = Arc::new(AtomicUsize::new(0));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(Vec::new()),
            FakeRecognizer {
                text: None,
                calls: Arc::new(AtomicUsize::new(0)),
            },
            FakeSynth(b"RIFFfake".to_vec()),
            BlockingPlayer {
                calls: player_calls.clone(),
            },
        );
        cancel_soon(session.cancel_token(), 30);
        assert!(matches!(
            session.speak("turn on the lights"),
            Err(VoiceError::Cancelled)
        ));
        assert_eq!(session.phase(), VoicePhase::Idle);
        assert_eq!(player_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reset_clears_the_cancel_for_the_next_turn() {
        let calls = Arc::new(AtomicUsize::new(0));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(speech()),
            FakeRecognizer {
                text: Some("hello".into()),
                calls: calls.clone(),
            },
            FakeSynth(b"RIFFfake".to_vec()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        session.cancel();
        assert!(matches!(session.listen_once(), Err(VoiceError::Cancelled)));
        session.reset();
        assert_eq!(session.phase(), VoicePhase::Idle);
        assert_eq!(session.listen_once().unwrap().as_deref(), Some("hello"));
    }

    #[test]
    fn spoken_text_strips_markdown_layout() {
        let reply = "# Build status\n\n- **done** in `session.rs:12`\n- see [the plan](https://example.com/plan.md)\n\n```rust\nlet x = 1;\n```\n";
        assert_eq!(
            spoken_text(reply),
            "Build status\n\ndone in session dot rs line 12\nsee the plan"
        );
    }

    #[test]
    fn spoken_text_spells_out_file_references() {
        assert_eq!(
            spoken_text(
                "open /home/himanshu/Desktop/VIKRAM-CLI/crates/vikram-voice/src/session.rs:123 now"
            ),
            "open session dot rs line 123 now"
        );
        assert_eq!(spoken_text("edit file.rs:12"), "edit file dot rs line 12");
        assert_eq!(
            spoken_text("the panic at main.rs:40:7"),
            "the panic at main dot rs line 40 column 7"
        );
        assert_eq!(spoken_text("see Cargo.toml"), "see Cargo dot toml");
        assert_eq!(
            spoken_text("and/or 24/7 TCP/IP stay words"),
            "and/or 24/7 TCP/IP stay words"
        );
    }

    #[test]
    fn spoken_text_drops_emoji_and_collapses_blank_lines() {
        assert_eq!(spoken_text("ship it 🚀 ✅"), "ship it");
        assert_eq!(spoken_text("a\n\n\n\nb"), "a\n\nb");
        assert_eq!(spoken_text("   \n\n"), "");
        assert_eq!(spoken_text("plain reply"), "plain reply");
    }

    #[test]
    fn voices_are_found_sorted_and_only_onnx() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("b_voice.onnx"), b"x").unwrap();
        fs::write(dir.path().join("a_voice.onnx"), b"x").unwrap();
        fs::write(dir.path().join("a_voice.onnx.json"), b"{}").unwrap();
        fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        assert_eq!(
            voices_in(&[dir.path().to_path_buf()]),
            vec![
                dir.path().join("a_voice.onnx"),
                dir.path().join("b_voice.onnx")
            ]
        );
        assert!(voices_in(&[dir.path().join("absent")]).is_empty());
    }

    #[test]
    fn an_existing_configured_voice_wins_over_a_discovered_one() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("chosen.onnx");
        let discovered = dir.path().join("other.onnx");
        fs::write(&configured, b"x").unwrap();
        fs::write(&discovered, b"x").unwrap();
        assert_eq!(
            pick_voice_in(Some(configured.as_path()), vec![discovered.clone()]),
            Some(configured)
        );
    }

    #[test]
    fn a_missing_configured_voice_falls_back_to_a_discovered_one() {
        let dir = tempfile::tempdir().unwrap();
        let discovered = dir.path().join("en_US-lessac-medium.onnx");
        fs::write(&discovered, b"x").unwrap();
        let missing = dir.path().join("gone.onnx");
        assert_eq!(
            pick_voice_in(Some(missing.as_path()), vec![discovered.clone()]),
            Some(discovered.clone())
        );
        assert_eq!(pick_voice_in(Some(missing.as_path()), Vec::new()), None);
        assert_eq!(
            pick_voice_in(None, vec![discovered.clone()]),
            Some(discovered)
        );
        assert_eq!(pick_voice_in(None, Vec::new()), None);
    }

    #[test]
    fn a_language_tag_picks_the_voice_that_speaks_it() {
        let dir = tempfile::tempdir().unwrap();
        let german = dir.path().join("de_DE-thorsten-medium.onnx");
        let english = dir.path().join("en_US-lessac-medium.onnx");
        fs::write(&german, b"x").unwrap();
        fs::write(&english, b"x").unwrap();
        let discovered = vec![english.clone(), german.clone()];
        assert_eq!(
            pick_voice_for_in(None, Some("de"), discovered.clone()),
            Some(german.clone())
        );
        assert_eq!(
            pick_voice_for_in(None, Some("en-GB"), discovered.clone()),
            Some(english.clone())
        );
        assert_eq!(
            pick_voice_for_in(None, Some("fr"), discovered),
            Some(english)
        );
    }

    #[test]
    fn a_configured_voice_beats_the_language_tag() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("chosen.onnx");
        let german = dir.path().join("de_DE-thorsten-medium.onnx");
        fs::write(&configured, b"x").unwrap();
        fs::write(&german, b"x").unwrap();
        assert_eq!(
            pick_voice_for_in(Some(configured.as_path()), Some("de"), vec![german.clone()]),
            Some(configured)
        );
    }

    #[test]
    fn the_piper_voice_is_announced_once_and_the_note_names_it() {
        let picked = PathBuf::from("/voices/en_US-lessac-medium.onnx");
        assert_eq!(
            voice_note(None, Some(picked.as_path())).as_deref(),
            Some("using piper voice en_US-lessac-medium")
        );
        assert_eq!(
            voice_note(Some(picked.as_path()), Some(picked.as_path())),
            None
        );
        assert_eq!(voice_note(None, None), None);
        let note = voice_note(Some(Path::new("/gone.onnx")), Some(picked.as_path())).unwrap();
        assert!(note.contains("/gone.onnx"), "{note}");
        assert!(note.contains("en_US-lessac-medium"), "{note}");
    }

    #[test]
    fn the_espeak_degrade_note_names_the_directory_to_drop_a_voice_into() {
        let note = degrade_note(true);
        let dir = crate::models_dir().join("piper");
        assert!(note.contains(&dir.display().to_string()), "{note}");
        assert!(note.contains(".onnx"), "{note}");
        let note = degrade_note(false);
        assert!(note.contains("PATH"), "{note}");
        assert!(note.contains(&dir.display().to_string()), "{note}");
    }

    #[test]
    fn speech_rate_and_volume_are_bounded() {
        let mut config = VoiceConfig::default();
        assert_eq!(config.rate, 175);
        assert_eq!(config.volume, 1.0);
        config.validate().expect("defaults are valid");
        config.rate = 79;
        assert!(config.validate().is_err());
        config.rate = 451;
        assert!(config.validate().is_err());
        config.rate = 450;
        config.validate().expect("450 wpm is the ceiling");
        config.volume = 1.5;
        assert!(config.validate().is_err());
        config.volume = -0.1;
        assert!(config.validate().is_err());
        config.volume = 0.0;
        config.validate().expect("silence is a legal volume");
    }

    #[test]
    fn the_synth_maps_rate_and_volume_onto_both_helpers() {
        let config = VoiceConfig {
            rate: 350,
            volume: 0.5,
            ..Default::default()
        };
        let synth = HelperSynth::new(&config);
        assert_eq!(synth.length_scale(), "0.50");
        assert_eq!(synth.espeak_amplitude(), "100");
        assert_eq!(
            HelperSynth::new(&VoiceConfig::default()).length_scale(),
            "1.00"
        );
    }

    struct RecordingSynth(Arc<Mutex<String>>);
    impl Synthesizer for RecordingSynth {
        fn synthesize(&self, text: &str) -> Result<Vec<u8>> {
            *self.0.lock().unwrap() = text.to_owned();
            Ok(b"RIFFfake".to_vec())
        }
    }

    #[test]
    fn speak_reads_the_shaped_reply_not_the_markdown() {
        let heard = Arc::new(Mutex::new(String::new()));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(Vec::new()),
            FakeRecognizer {
                text: None,
                calls: Arc::new(AtomicUsize::new(0)),
            },
            RecordingSynth(heard.clone()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        session
            .speak("## Build\n\n- **done** in `session.rs:12`")
            .unwrap();
        assert_eq!(
            *heard.lock().unwrap(),
            "Build\n\ndone in session dot rs line 12"
        );
    }

    #[test]
    fn a_reply_with_nothing_but_layout_is_refused_not_spoken() {
        let (mut session, _, heard) = session(Vec::new(), None);
        assert!(matches!(
            session.speak("```rust\nlet x = 1;\n```"),
            Err(VoiceError::Config(_))
        ));
        assert!(heard.lock().unwrap().is_empty());
    }

    #[test]
    fn a_disabled_tts_speaks_nothing_and_says_why() {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let config = VoiceConfig {
            enabled: true,
            tts_enabled: false,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(Vec::new()),
            FakeRecognizer {
                text: None,
                calls: Arc::new(AtomicUsize::new(0)),
            },
            FakeSynth(b"RIFFfake".to_vec()),
            FakePlayer(heard.clone()),
        );
        let err = session.speak("turn on the lights").unwrap_err();
        assert!(matches!(err, VoiceError::TtsDisabled));
        assert!(
            err.to_string().contains("tts_enabled on"),
            "the note names the switch that re-enables it: {err}"
        );
        assert!(
            heard.lock().unwrap().is_empty(),
            "a turned-off half never reaches the player"
        );
        assert!(matches!(
            session.speak_streaming("nor this reply"),
            Err(VoiceError::TtsDisabled)
        ));
    }

    struct SlowSynth(Arc<AtomicUsize>);
    impl Synthesizer for SlowSynth {
        fn synthesize(&self, _: &str) -> Result<Vec<u8>> {
            Err(VoiceError::Cancelled)
        }

        fn synthesize_cancellable(&self, _: &str, cancel: &crate::CancelToken) -> Result<Vec<u8>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            abort_on_cancel(cancel)?;
            Ok(b"RIFFfake".to_vec())
        }
    }

    #[test]
    fn cancel_during_synthesis_returns_the_cancelled_status() {
        let synth_calls = Arc::new(AtomicUsize::new(0));
        let player_calls = Arc::new(AtomicUsize::new(0));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(Vec::new()),
            FakeRecognizer {
                text: None,
                calls: Arc::new(AtomicUsize::new(0)),
            },
            SlowSynth(synth_calls.clone()),
            BlockingPlayer {
                calls: player_calls.clone(),
            },
        );
        assert!(matches!(session.speak("  "), Err(VoiceError::Config(_))));
        cancel_soon(session.cancel_token(), 30);
        assert!(matches!(
            session.speak("turn on the lights"),
            Err(VoiceError::Cancelled)
        ));
        assert_eq!(session.phase(), VoicePhase::Idle);
        assert_eq!(synth_calls.load(Ordering::SeqCst), 1);
        assert_eq!(player_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_cancelled_speak_is_not_reported_as_an_empty_reply() {
        let (mut session, _, heard) = session(Vec::new(), None);
        session.cancel();
        let err = session.speak("turn on the lights").unwrap_err();
        assert!(matches!(err, VoiceError::Cancelled));
        assert!(!matches!(err, VoiceError::Config(_)));
        assert!(heard.lock().unwrap().is_empty());
    }

    /// A source that hands its audio over the way the device does: chunk by chunk, while the
    /// caller is free to work on what has already arrived.
    struct StreamingSource(Vec<Vec<i16>>);

    impl AudioSource for StreamingSource {
        fn record(&mut self, _: u64) -> Result<Vec<i16>> {
            Ok(self.0.concat())
        }

        fn record_streaming(
            &mut self,
            _: u64,
            cancel: &crate::CancelToken,
            on_chunk: &mut dyn FnMut(&[i16]),
        ) -> Result<Vec<i16>> {
            let mut pcm = Vec::new();
            for chunk in &self.0 {
                cancel.check()?;
                pcm.extend_from_slice(chunk);
                on_chunk(chunk);
            }
            Ok(pcm)
        }
    }

    /// Captions whatever it was given, sized so every refresh is visibly a new caption.
    struct CaptioningRecognizer {
        text: Option<String>,
        calls: Arc<AtomicUsize>,
        captions: Arc<AtomicUsize>,
    }

    impl Recognizer for CaptioningRecognizer {
        fn transcribe(&mut self, _: &[i16]) -> Result<Option<String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.text.clone())
        }
    }

    impl Captioner for CaptioningRecognizer {
        fn transcribe_partial(&mut self, pcm: &[i16]) -> Result<String> {
            self.captions.fetch_add(1, Ordering::SeqCst);
            Ok(format!("{} samples", pcm.len()))
        }
    }

    type LiveSession = VoiceSession<StreamingSource, CaptioningRecognizer, FakeSynth, FakePlayer>;

    fn live_session(
        chunks: Vec<Vec<i16>>,
        transcript: Option<&str>,
    ) -> (LiveSession, Arc<AtomicUsize>) {
        let captions = Arc::new(AtomicUsize::new(0));
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let session = VoiceSession::with_parts(
            config,
            StreamingSource(chunks),
            CaptioningRecognizer {
                text: transcript.map(str::to_owned),
                calls: Arc::new(AtomicUsize::new(0)),
                captions: captions.clone(),
            },
            FakeSynth(b"RIFFfake".to_vec()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        (session, captions)
    }

    /// Speech-like audio in 10 ms chunks, the way a device delivers it: 300 ms of voiced sound
    /// then 100 ms of silence, repeated. The pauses matter — a single unbroken tone raises the
    /// adaptive noise floor until the gate closes on it, which is the VAD's documented limit.
    fn spoken_chunks() -> Vec<Vec<i16>> {
        let mut pcm = vec![0i16; 9_600];
        for _ in 0..10 {
            pcm.extend((0..4_800).map(|i| ((i as f64 * 0.08).sin() * 16_000.0) as i16));
            pcm.extend(vec![0i16; 1_600]);
        }
        pcm.extend(vec![0i16; 3_200]);
        pcm.chunks(160).map(<[i16]>::to_vec).collect()
    }

    #[test]
    fn live_listen_with_prefix_includes_pre_roll_in_final_take() {
        struct PrefixRecognizer {
            saw_prefix: bool,
            prefix_sample: i16,
        }
        impl Recognizer for PrefixRecognizer {
            fn transcribe(&mut self, pcm: &[i16]) -> Result<Option<String>> {
                self.saw_prefix = pcm.iter().any(|s| *s >= self.prefix_sample);
                Ok(Some(
                    if self.saw_prefix {
                        "interrupted words"
                    } else {
                        "missing prefix"
                    }
                    .to_owned(),
                ))
            }
        }
        impl Captioner for PrefixRecognizer {
            fn transcribe_partial(&mut self, _: &[i16]) -> Result<String> {
                Ok(String::new())
            }
        }
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let mut prefix = vec![0i16; 4_800];
        prefix.extend((0..4_800).map(|i| ((i as f64 * 0.08).sin() * 16_000.0) as i16));
        prefix.extend(vec![0i16; 1_600]);
        let silent_chunks = vec![vec![0i16; 160]; 40];
        let mut session = VoiceSession::with_parts(
            config,
            StreamingSource(silent_chunks),
            PrefixRecognizer {
                saw_prefix: false,
                prefix_sample: 10_000,
            },
            FakeSynth(b"RIFFfake".to_vec()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        let heard = session.listen_live_tapped_with_prefix(&prefix, |_| {}, |_| {});
        assert_eq!(heard.unwrap().as_deref(), Some("interrupted words"));
    }

    #[test]
    fn live_chunk_tap_sees_every_chunk_and_the_last_take_keeps_the_speech() {
        let chunks = spoken_chunks();
        let expected_samples: usize = chunks.iter().map(Vec::len).sum();
        let (mut session, _) = live_session(chunks.clone(), Some("hello vikram"));
        let mut tapped = 0usize;
        let heard = session.listen_live_tapped_with_prefix_and_chunks(
            &[],
            |_| {},
            |_| {},
            |chunk| tapped += chunk.len(),
        );
        assert_eq!(heard.unwrap().as_deref(), Some("hello vikram"));
        assert_eq!(
            tapped, expected_samples,
            "the tap sees every captured sample"
        );
        let take = session.last_take_pcm();
        assert!(!take.is_empty(), "a spoken take is kept for speaker ID");
        assert!(take.iter().any(|sample| *sample != 0));
        assert_eq!(
            session.sample_rate(),
            VoiceConfig::default().sample_rate,
            "last_take_pcm is at the configured rate"
        );
    }

    #[test]
    fn a_silent_take_leaves_no_audio_for_speaker_id() {
        let (mut session, _, _) = session(vec![0; 3_200], Some("invented"));
        assert_eq!(session.listen_once().unwrap(), None);
        assert!(session.last_take_pcm().is_empty());
    }

    #[test]
    fn live_captions_arrive_while_the_operator_is_still_speaking() {
        let (mut session, caption_calls) = live_session(spoken_chunks(), Some("hello vikram"));
        let mut captions: Vec<String> = Vec::new();
        let heard = session.listen_live(|text| captions.push(text.to_owned()));
        assert!(
            captions.len() >= 2,
            "a live turn must caption before the speaker stops: {captions:?}"
        );
        // Every partial but the last is the recognizer's caption of the audio so far, which this
        // fake reports as a sample count: it must grow, or the caption is not tracking the speech.
        let partials = &captions[..captions.len() - 1];
        let heard_samples: Vec<usize> = partials
            .iter()
            .map(|caption| caption.split(' ').next().unwrap().parse().unwrap())
            .collect();
        assert!(
            heard_samples.windows(2).all(|pair| pair[0] < pair[1]),
            "each caption grows with the audio heard: {captions:?}"
        );
        // The cadence is one caption per PARTIAL_INTERVAL_MS of audio, which is `step` samples.
        let step = samples_for(VoiceConfig::default().sample_rate, PARTIAL_INTERVAL_MS);
        let gaps: Vec<usize> = heard_samples
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect();
        assert!(
            gaps.iter().all(|gap| *gap == step),
            "one caption per {step} samples: {gaps:?}"
        );
        let distinct: std::collections::HashSet<&String> = captions.iter().collect();
        assert_eq!(
            distinct.len(),
            captions.len(),
            "a caption is only reported when it changed: {captions:?}"
        );
        assert!(
            caption_calls.load(Ordering::SeqCst) >= partials.len(),
            "every partial came from the recognizer, not from the session"
        );
        assert_eq!(heard.unwrap().as_deref(), Some("hello vikram"));
        assert_eq!(
            captions.last().map(String::as_str),
            Some("hello vikram"),
            "the line ends on the final transcript, not on a partial: {captions:?}"
        );
    }

    #[test]
    fn silence_never_gets_a_caption() {
        let chunks = vec![vec![0i16; 16_000]; 30];
        let (mut session, caption_calls) = live_session(chunks, Some("invented"));
        let mut captions: Vec<String> = Vec::new();
        assert_eq!(
            session
                .listen_live(|text| captions.push(text.to_owned()))
                .unwrap(),
            None
        );
        assert!(
            captions.is_empty(),
            "a quiet room is not captioned: {captions:?}"
        );
        assert_eq!(caption_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancel_mid_utterance_stops_the_captions() {
        let (mut session, _) = live_session(spoken_chunks(), Some("hello vikram"));
        let token = session.cancel_token();
        let mut captions: Vec<String> = Vec::new();
        let result = session.listen_live(|text| {
            captions.push(text.to_owned());
            if captions.len() == 2 {
                token.cancel();
            }
        });
        assert!(matches!(result, Err(VoiceError::Cancelled)), "{result:?}");
        assert_eq!(
            captions.len(),
            2,
            "no caption after the cancel: {captions:?}"
        );
        assert_eq!(session.phase(), VoicePhase::Idle);
    }

    #[test]
    fn a_live_turn_ends_on_the_same_transcript_as_a_plain_one() {
        let (mut live, _) = live_session(spoken_chunks(), Some("hello vikram"));
        let (mut plain, _, _) = session(spoken_chunks().concat(), Some("hello vikram"));
        let live_text = live.listen_live(|_| {}).unwrap();
        let plain_text = plain.listen_once().unwrap();
        assert_eq!(live_text, plain_text);
        assert_eq!(live_text.as_deref(), Some("hello vikram"));
    }

    #[test]
    fn the_built_in_engine_captions_through_the_captioner() {
        let dir = tempfile::tempdir().unwrap();
        let config = VoiceConfig {
            enabled: true,
            models_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let mut engine = AsrEngine::new(&config);
        // A short buffer returns before the model is touched, so this exercises the delegation
        // itself: a self-recursive impl would overflow the stack here.
        assert_eq!(
            <AsrEngine as Captioner>::transcribe_partial(&mut engine, &[0i16; 10]).unwrap(),
            ""
        );
    }

    #[test]
    fn sentences_split_on_ends_and_cap_a_long_one() {
        assert_eq!(
            sentences("One. Two! Three?\nFour"),
            vec!["One.", "Two!", "Three?", "Four"]
        );
        assert_eq!(
            sentences("It takes 1.5 seconds. Then it stops."),
            vec!["It takes 1.5 seconds.", "Then it stops."],
            "a decimal point is not a sentence end"
        );
        assert_eq!(
            sentences("Wait... what? Yes."),
            vec!["Wait...", "what?", "Yes."]
        );
        assert!(sentences("   \n ").is_empty());
        let long = "word ".repeat(400);
        let pieces = sentences(&long);
        assert!(pieces.len() >= 2, "{pieces:?}");
        assert!(pieces.iter().all(|piece| piece.len() <= SPOKEN_MAX_BYTES));
        assert!(
            pieces
                .iter()
                .all(|piece| !piece.starts_with(' ') && !piece.ends_with(' ')),
            "no piece carries edge whitespace: {pieces:?}"
        );
    }

    /// Returns the text it was asked to speak as the "WAV", so playback order is visible.
    struct EchoSynth(Arc<Mutex<Vec<String>>>);

    impl Synthesizer for EchoSynth {
        fn synthesize(&self, text: &str) -> Result<Vec<u8>> {
            self.0.lock().unwrap().push(text.to_owned());
            Ok(text.as_bytes().to_vec())
        }
    }

    struct RecordingPlayer(Arc<Mutex<Vec<Vec<u8>>>>);

    impl Player for RecordingPlayer {
        fn play(&mut self, wav: &[u8]) -> Result<()> {
            self.0.lock().unwrap().push(wav.to_vec());
            Ok(())
        }
    }

    fn streaming_session<Y, P>(
        synth: Y,
        player: P,
    ) -> VoiceSession<FakeSource, FakeRecognizer, Y, P>
    where
        Y: Synthesizer,
        P: Player,
    {
        VoiceSession::with_parts(
            VoiceConfig {
                enabled: true,
                ..Default::default()
            },
            FakeSource(Vec::new()),
            FakeRecognizer {
                text: None,
                calls: Arc::new(AtomicUsize::new(0)),
            },
            synth,
            player,
        )
    }

    #[test]
    fn a_three_sentence_reply_plays_in_order() {
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::new(Mutex::new(Vec::new()));
        let mut session =
            streaming_session(EchoSynth(spoken.clone()), RecordingPlayer(played.clone()));
        session
            .speak_streaming("First one. Second one. Third one.")
            .unwrap();
        assert_eq!(
            *spoken.lock().unwrap(),
            vec!["First one.", "Second one.", "Third one."]
        );
        let played: Vec<String> = played
            .lock()
            .unwrap()
            .iter()
            .map(|wav| String::from_utf8(wav.clone()).unwrap())
            .collect();
        assert_eq!(played, vec!["First one.", "Second one.", "Third one."]);
    }

    struct SteppedSynth(Arc<AtomicUsize>);

    impl Synthesizer for SteppedSynth {
        fn synthesize(&self, _: &str) -> Result<Vec<u8>> {
            Ok(b"RIFFone".to_vec())
        }

        fn synthesize_cancellable(&self, _: &str, cancel: &crate::CancelToken) -> Result<Vec<u8>> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(b"RIFFone".to_vec());
            }
            abort_on_cancel(cancel)?;
            Ok(b"RIFFtwo".to_vec())
        }
    }

    #[test]
    fn cancel_during_the_second_sentence_stops_playback() {
        let played = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut session =
            streaming_session(SteppedSynth(calls.clone()), RecordingPlayer(played.clone()));
        cancel_soon(session.cancel_token(), 30);
        let result = session.speak_streaming("First one. Second one.");
        assert!(matches!(result, Err(VoiceError::Cancelled)), "{result:?}");
        assert_eq!(session.phase(), VoicePhase::Idle);
        assert_eq!(
            played.lock().unwrap().len(),
            1,
            "only the sentence already synthesized was heard"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the cancel landed in the second synthesis"
        );
    }

    #[test]
    fn live_fragments_play_in_order_without_waiting_for_a_whole_reply() {
        // Fragments arrive the way streamed sentences do: piecemeal, with a fragment
        // carrying more than one sentence. Playback order is the arrival order, split
        // exactly as a whole reply would be.
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::new(Mutex::new(Vec::new()));
        let mut session =
            streaming_session(EchoSynth(spoken.clone()), RecordingPlayer(played.clone()));
        let mut fragments = vec![
            "First one. ".to_owned(),
            "Second one. Third one.".to_owned(),
        ]
        .into_iter();
        session
            .speak_live_streaming(move || fragments.next())
            .unwrap();
        assert_eq!(
            *played.lock().unwrap(),
            vec![
                b"First one.".to_vec(),
                b"Second one.".to_vec(),
                b"Third one.".to_vec()
            ],
            "every arrived sentence is heard in order: {:?}",
            played.lock().unwrap()
        );
        assert_eq!(session.phase(), VoicePhase::Idle);
    }

    #[test]
    fn a_cancel_flushes_the_pending_live_queue() {
        // The second synthesis blocks until the cancel lands: nothing queued behind the
        // already-playing sentence may be synthesized or heard after it.
        let played = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut session =
            streaming_session(SteppedSynth(calls.clone()), RecordingPlayer(played.clone()));
        cancel_soon(session.cancel_token(), 30);
        let mut fragments = vec!["First one.".to_owned(), "Second one.".to_owned()].into_iter();
        let result = session.speak_live_streaming(move || fragments.next());
        assert!(matches!(result, Err(VoiceError::Cancelled)), "{result:?}");
        assert_eq!(session.phase(), VoicePhase::Idle);
        assert_eq!(
            played.lock().unwrap().len(),
            1,
            "only the first sentence was heard"
        );
    }

    #[test]
    fn a_live_turn_with_no_fragments_says_nothing_and_succeeds() {
        let played = Arc::new(Mutex::new(Vec::new()));
        let mut session = streaming_session(
            EchoSynth(Arc::new(Mutex::new(Vec::new()))),
            RecordingPlayer(played.clone()),
        );
        session.speak_live_streaming(|| None).unwrap();
        assert!(played.lock().unwrap().is_empty());
    }

    struct FailingSynth(Arc<AtomicUsize>);

    impl Synthesizer for FailingSynth {
        fn synthesize(&self, _: &str) -> Result<Vec<u8>> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(b"RIFFone".to_vec())
            } else {
                Err(VoiceError::Helper("boom".into()))
            }
        }
    }

    #[test]
    fn a_failed_sentence_still_plays_the_ones_before_it() {
        let played = Arc::new(Mutex::new(Vec::new()));
        let mut session = streaming_session(
            FailingSynth(Arc::new(AtomicUsize::new(0))),
            RecordingPlayer(played.clone()),
        );
        let err = session
            .speak_streaming("First one. Second one.")
            .unwrap_err();
        assert!(matches!(err, VoiceError::Helper(_)), "{err:?}");
        assert!(err.to_string().contains("boom"), "{err}");
        assert_eq!(*played.lock().unwrap(), vec![b"RIFFone".to_vec()]);
        assert_eq!(session.phase(), VoicePhase::Idle);
    }

    #[test]
    fn a_single_sentence_reply_takes_the_one_shot_path() {
        let heard = Arc::new(Mutex::new(String::new()));
        let played = Arc::new(Mutex::new(Vec::new()));
        let mut session = streaming_session(
            RecordingSynth(heard.clone()),
            RecordingPlayer(played.clone()),
        );
        session.speak_streaming("turn on the lights").unwrap();
        assert_eq!(*heard.lock().unwrap(), "turn on the lights");
        assert_eq!(*played.lock().unwrap(), vec![b"RIFFfake".to_vec()]);
    }

    #[test]
    fn streaming_refuses_an_empty_or_layout_only_reply() {
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::new(Mutex::new(Vec::new()));
        let mut session =
            streaming_session(EchoSynth(spoken.clone()), RecordingPlayer(played.clone()));
        assert!(matches!(
            session.speak_streaming("   "),
            Err(VoiceError::Config(_))
        ));
        assert!(matches!(
            session.speak_streaming("```rust\nlet x = 1;\n```"),
            Err(VoiceError::Config(_))
        ));
        assert!(spoken.lock().unwrap().is_empty());
        assert!(played.lock().unwrap().is_empty());
    }

    #[test]
    fn streaming_does_not_deadlock_when_player_fails_with_full_queue() {
        struct FailingPlayer;
        impl Player for FailingPlayer {
            fn play(&mut self, _wav: &[u8]) -> Result<()> {
                Err(VoiceError::NoDevice("speaker unplugged".into()))
            }
        }
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let mut session = streaming_session(EchoSynth(spoken.clone()), FailingPlayer);
        let err = session
            .speak_streaming("One. Two. Three. Four. Five. Six.")
            .unwrap_err();
        assert!(matches!(err, VoiceError::NoDevice(_)), "{err:?}");
        assert_eq!(session.phase(), VoicePhase::Idle);
    }

    #[test]
    #[ignore = "hardware test: the real microphone, the real ASR engine, and a 30 s bound"]
    fn a_live_turn_on_the_real_device_returns_instead_of_hanging() {
        if crate::probe_capture().is_none() {
            return;
        }
        // The host runs on the operator's saved settings, not on defaults: same model, same
        // gate, same devices. A test on defaults would test a different program.
        let config = VoiceConfig {
            enabled: true,
            ..VoiceConfig::load().unwrap_or_default()
        };
        // Two turns in a row: the loop the worker runs. A stream leaked by the first turn would
        // keep the second from opening, and a turn that never returns would hang here.
        for turn in 1..=2 {
            let Ok(mut session) = VoiceSession::start(config.clone()) else {
                return;
            };
            let token = session.cancel_token();
            let captions = Arc::new(AtomicUsize::new(0));
            let heard = captions.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let result = session.listen_live(|_| {
                    heard.fetch_add(1, Ordering::SeqCst);
                });
                let _ = tx.send(result);
            });
            // The bound: a call that never returns is a dead feature, so the test reports it
            // instead of hanging the suite.
            let started = std::time::Instant::now();
            let outcome = rx.recv_timeout(std::time::Duration::from_secs(30));
            let elapsed = started.elapsed();
            token.cancel();
            let result = outcome.unwrap_or_else(|_| {
                panic!("live turn {turn} never returned; it is stuck, not slow")
            });
            eprintln!(
                "live turn {turn} returned in {elapsed:?}: {result:?}, captions {}",
                captions.load(Ordering::SeqCst)
            );
            assert!(
                !matches!(result, Err(VoiceError::Cancelled)),
                "turn {turn} must finish on its own, not wait to be cancelled"
            );
            assert!(
                elapsed < std::time::Duration::from_secs(25),
                "turn {turn} took {elapsed:?} for one bounded take"
            );
            if matches!(result, Ok(Some(_))) {
                assert!(
                    captions.load(Ordering::SeqCst) >= 1,
                    "a turn that heard words must have captioned something"
                );
            }
        }
    }

    /// A local stand-in that answers with fixed bytes, so the fallback is provable without a TTS
    /// helper on PATH.
    struct FixedSynth(Vec<u8>);

    impl Synthesizer for FixedSynth {
        fn synthesize(&self, _text: &str) -> Result<Vec<u8>> {
            Ok(self.0.clone())
        }
    }

    /// A transport that never opens a socket and always fails the way a broken cloud call does.
    struct OfflineTransport(String);

    impl crate::cloud_tts::CloudTransport for OfflineTransport {
        fn post(
            &self,
            _request: &crate::cloud_tts::CloudRequest,
            _cancel: &CancelToken,
        ) -> Result<Vec<u8>> {
            Err(VoiceError::Cloud(self.0.clone()))
        }
    }

    fn cloud_config() -> VoiceConfig {
        VoiceConfig {
            tts_provider: "elevenlabs".into(),
            tts_voice_id: "abc".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_cloud_failure_speaks_through_the_local_voice_and_says_so_once() {
        let cloud = CloudSynth::with_parts(
            &cloud_config(),
            Some("test-key".into()),
            Box::new(OfflineTransport("HTTP 500: upstream".into())),
        );
        let mut synth = VoiceSynth::with_parts(cloud, Box::new(FixedSynth(b"RIFF-local".to_vec())));

        let wav = synth
            .synthesize("turn on the lights")
            .expect("the local voice speaks when the cloud does not");
        assert_eq!(wav, b"RIFF-local");

        let notes = synth.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("elevenlabs:"), "{notes:?}");
        assert!(notes[0].contains("vikram voice"), "{notes:?}");

        synth.synthesize("and again").expect("still speaks");
        assert_eq!(
            synth.notes().len(),
            1,
            "one note per session, not one per sentence"
        );
    }

    #[test]
    fn a_missing_cloud_key_falls_back_instead_of_failing_the_turn() {
        let cloud = CloudSynth::with_parts(
            &cloud_config(),
            None,
            Box::new(OfflineTransport("never reached".into())),
        );
        let mut synth = VoiceSynth::with_parts(cloud, Box::new(FixedSynth(b"RIFF-local".to_vec())));
        assert_eq!(synth.synthesize("hi").unwrap(), b"RIFF-local");
        let notes = synth.notes();
        assert!(
            notes[0].contains("ELEVENLABS_API_KEY"),
            "the note names the variable to set: {notes:?}"
        );
    }

    #[test]
    fn a_cancel_is_not_a_cloud_failure_and_never_falls_back() {
        let cloud = CloudSynth::with_parts(
            &cloud_config(),
            Some("k".into()),
            Box::new(OfflineTransport("never reached".into())),
        );
        let synth = VoiceSynth::with_parts(cloud, Box::new(FixedSynth(b"RIFF-local".to_vec())));
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            synth.synthesize_cancellable("hi", &cancel),
            Err(VoiceError::Cancelled)
        ));
    }

    #[test]
    fn the_default_backend_is_the_local_synth() {
        let local = VoiceSynth::new(&VoiceConfig::default());
        assert!(!local.is_cloud());
        assert!(local.cloud().is_none());

        let cloud = VoiceSynth::new(&cloud_config());
        assert!(cloud.is_cloud());
        assert_eq!(cloud.cloud().map(CloudSynth::voice_id), Some("abc"));
    }

    #[test]
    fn a_cartesia_failure_speaks_through_the_local_voice_and_says_so_once() {
        let config = VoiceConfig {
            tts_provider: "cartesia".into(),
            tts_voice_id: "voice-123".into(),
            ..Default::default()
        };
        let cloud = CartesiaSynth::with_parts(
            &config,
            Some("test-key".into()),
            Box::new(OfflineTransport("HTTP 500: upstream".into())),
        );
        let mut synth =
            VoiceSynth::with_cartesia_parts(cloud, Box::new(FixedSynth(b"RIFF-local".to_vec())));
        assert!(synth.is_cloud());
        assert_eq!(
            synth.cartesia().map(CartesiaSynth::voice_id),
            Some("voice-123")
        );

        assert_eq!(
            synth.synthesize("turn on the lights").unwrap(),
            b"RIFF-local"
        );
        let notes = synth.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("cartesia:"), "{notes:?}");
        assert!(notes[0].contains("vikram voice"), "{notes:?}");
        synth.synthesize("and again").unwrap();
        assert_eq!(synth.notes().len(), 1, "still one note per session");

        let selected = VoiceSynth::new(&config);
        assert!(selected.is_cloud());
        assert_eq!(
            selected.cartesia().map(CartesiaSynth::model),
            Some("sonic-3")
        );
        assert!(selected.cloud().is_none());
    }

    #[test]
    fn a_kokoro_helper_failure_falls_back_to_the_local_voice_once() {
        if crate::which("python3").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("broken_kokoro.py");
        fs::write(
            &script,
            "import sys\nprint('missing kokoro', file=sys.stderr)\nsys.exit(2)\n",
        )
        .unwrap();
        let config = VoiceConfig {
            tts_provider: "kokoro".into(),
            kokoro_helper: Some(script),
            ..Default::default()
        };
        let kokoro = KokoroSynth::from_config(&config).unwrap();
        let mut synth =
            VoiceSynth::with_kokoro_parts(kokoro, Box::new(FixedSynth(b"RIFF-local".to_vec())));
        assert!(!synth.is_cloud(), "Kokoro is a local helper, not a cloud");
        assert_eq!(synth.synthesize("hello").unwrap(), b"RIFF-local");
        let notes = synth.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("kokoro:"), "{notes:?}");
        assert!(notes[0].contains("vikram voice"), "{notes:?}");
        synth.synthesize("again").unwrap();
        assert_eq!(synth.notes().len(), 1, "still one note per session");

        let selected = VoiceSynth::new(&config);
        assert!(!selected.is_cloud());
        assert!(matches!(selected, VoiceSynth::Kokoro { .. }));
    }

    /// A transport that never opens a socket and always answers with a fixed transcript.
    struct OfflineStt(String);

    impl crate::cloud_stt::SttTransport for OfflineStt {
        fn post(
            &self,
            _request: &crate::cloud_stt::CloudSttRequest,
            _cancel: &CancelToken,
        ) -> Result<Vec<u8>> {
            Ok(self.0.clone().into_bytes())
        }
    }

    /// A transport that always fails the way a broken cloud call does.
    struct BrokenStt(String);

    impl crate::cloud_stt::SttTransport for BrokenStt {
        fn post(
            &self,
            _request: &crate::cloud_stt::CloudSttRequest,
            _cancel: &CancelToken,
        ) -> Result<Vec<u8>> {
            Err(VoiceError::Cloud(self.0.clone()))
        }
    }

    fn custom_config() -> VoiceConfig {
        VoiceConfig {
            stt_provider: "custom".into(),
            stt_base_url: "https://asr.example.test/v1".into(),
            stt_model: "whisper-1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_cloud_transcript_is_used_as_it_arrives() {
        let mut cloud = CloudRecognizer::with_parts(
            &custom_config(),
            Some("k".into()),
            Box::new(OfflineStt(r#"{"text":"hello from custom cloud"}"#.into())),
        );
        let mut local = FakeRecognizer {
            text: Some("local words".into()),
            calls: Arc::new(AtomicUsize::new(0)),
        };
        let mut note = None;
        let text = transcribe_via_cloud(
            &mut cloud,
            &mut local,
            &[1, 2],
            &CancelToken::new(),
            &mut note,
        )
        .unwrap();
        assert_eq!(text.as_deref(), Some("hello from custom cloud"));
        assert_eq!(
            local.calls.load(Ordering::SeqCst),
            0,
            "local was not needed"
        );
        assert!(note.is_none(), "a healthy cloud call leaves no note");
    }

    #[test]
    fn a_cloud_failure_transcribes_locally_and_leaves_one_note() {
        let mut cloud = CloudRecognizer::with_parts(
            &custom_config(),
            Some("k".into()),
            Box::new(BrokenStt("HTTP 503: unavailable".into())),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let mut local = FakeRecognizer {
            text: Some("local words".into()),
            calls: calls.clone(),
        };
        let mut note = None;
        let text = transcribe_via_cloud(
            &mut cloud,
            &mut local,
            &[1, 2],
            &CancelToken::new(),
            &mut note,
        )
        .unwrap();
        assert_eq!(text.as_deref(), Some("local words"));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the turn is never dead");
        let first = note.clone().expect("a failure is reported");
        assert!(first.starts_with("custom:"), "{first}");
        assert!(first.contains("503"), "{first}");
        assert!(first.contains("built-in local model"), "{first}");

        // A second failure keeps the one note: one per session, not one per utterance.
        transcribe_via_cloud(
            &mut cloud,
            &mut local,
            &[1, 2],
            &CancelToken::new(),
            &mut note,
        )
        .unwrap();
        assert_eq!(
            note.as_deref(),
            Some(first.as_str()),
            "one note per session"
        );
    }

    #[test]
    fn a_cloud_cancel_is_not_a_failure_and_never_falls_back() {
        let mut cloud = CloudRecognizer::with_parts(
            &custom_config(),
            Some("k".into()),
            Box::new(OfflineStt("{}".into())),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let mut local = FakeRecognizer {
            text: Some("local words".into()),
            calls: calls.clone(),
        };
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut note = None;
        assert!(matches!(
            transcribe_via_cloud(&mut cloud, &mut local, &[1], &cancel, &mut note),
            Err(VoiceError::Cancelled)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(note.is_none());
    }

    #[test]
    fn a_missing_cloud_key_is_a_note_not_a_dead_turn() {
        let mut cloud =
            CloudRecognizer::with_parts(&custom_config(), None, Box::new(OfflineStt("{}".into())));
        let mut local = FakeRecognizer {
            text: Some("local words".into()),
            calls: Arc::new(AtomicUsize::new(0)),
        };
        let mut note = None;
        let text =
            transcribe_via_cloud(&mut cloud, &mut local, &[1], &CancelToken::new(), &mut note)
                .unwrap();
        assert_eq!(text.as_deref(), Some("local words"));
        assert!(
            note.expect("the missing key is reported")
                .contains("GOOGLE_API_KEY"),
            "the note names the variable to set"
        );
    }

    #[test]
    fn the_default_recognizer_is_the_local_chain() {
        let local = VoiceRecognizer::new(&VoiceConfig::default());
        assert!(!local.is_cloud());
        assert!(local.cloud().is_none());

        let cloud = VoiceRecognizer::new(&custom_config());
        assert!(cloud.is_cloud());
        assert_eq!(
            cloud.cloud().map(CloudRecognizer::provider),
            Some(SttProvider::Custom)
        );
    }

    #[test]
    fn the_webspeech_provider_is_selected_and_needs_no_local_microphone() {
        let config = VoiceConfig {
            stt_provider: "webspeech".into(),
            stt_language: "en-GB".into(),
            ..Default::default()
        };
        let recognizer = VoiceRecognizer::new(&config);
        assert!(recognizer.is_webspeech());
        assert!(!recognizer.is_cloud());
        assert!(
            !recognizer.captures_audio(),
            "the page records the microphone, not this process"
        );
        assert!(recognizer.cloud().is_none());
        let bridge = recognizer.webspeech().expect("the bridge is selected");
        assert_eq!(bridge.language(), "en-GB");

        let local = VoiceRecognizer::new(&VoiceConfig::default());
        assert!(!local.is_webspeech());
        assert!(local.captures_audio());
    }

    /// A bridge that fails the way a machine without a browser does.
    struct FailingBridge;

    impl crate::webspeech::WebSpeechTransport for FailingBridge {
        fn transcribe(
            &self,
            _request: &crate::webspeech::WebSpeechRequest,
            _cancel: &CancelToken,
        ) -> Result<Option<String>> {
            Err(VoiceError::WebSpeech(
                "xdg-open is not installed, so no browser can be opened".into(),
            ))
        }
    }

    #[test]
    fn a_webspeech_failure_transcribes_locally_and_leaves_one_note() {
        let config = VoiceConfig {
            stt_provider: "webspeech".into(),
            ..Default::default()
        };
        let mut bridge = WebSpeechRecognizer::with_parts(&config, Box::new(FailingBridge));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut local = FakeRecognizer {
            text: Some("local words".into()),
            calls: calls.clone(),
        };
        let mut note = None;
        let text = transcribe_via(
            &mut bridge,
            "webspeech",
            &mut local,
            &[1, 2],
            &CancelToken::new(),
            &mut note,
        )
        .unwrap();
        assert_eq!(text.as_deref(), Some("local words"));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the turn is never dead");
        let first = note.clone().expect("a bridge failure is reported");
        assert!(first.starts_with("webspeech:"), "{first}");
        assert!(first.contains("xdg-open"), "{first}");
        assert!(first.contains("built-in local model"), "{first}");

        // A second failure keeps the one note.
        transcribe_via(
            &mut bridge,
            "webspeech",
            &mut local,
            &[1, 2],
            &CancelToken::new(),
            &mut note,
        )
        .unwrap();
        assert_eq!(
            note.as_deref(),
            Some(first.as_str()),
            "one note per session"
        );
    }

    #[test]
    fn a_webspeech_cancel_is_not_a_failure_and_never_falls_back() {
        struct NeverCalled;
        impl crate::webspeech::WebSpeechTransport for NeverCalled {
            fn transcribe(
                &self,
                _request: &crate::webspeech::WebSpeechRequest,
                cancel: &CancelToken,
            ) -> Result<Option<String>> {
                cancel.check()?;
                Ok(Some("never".into()))
            }
        }
        let config = VoiceConfig {
            stt_provider: "webspeech".into(),
            ..Default::default()
        };
        let mut bridge = WebSpeechRecognizer::with_parts(&config, Box::new(NeverCalled));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut local = FakeRecognizer {
            text: Some("local words".into()),
            calls: calls.clone(),
        };
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut note = None;
        assert!(matches!(
            transcribe_via(
                &mut bridge,
                "webspeech",
                &mut local,
                &[1],
                &cancel,
                &mut note
            ),
            Err(VoiceError::Cancelled)
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(note.is_none());
    }

    #[test]
    fn the_compatible_voice_falls_back_to_vikram_once() {
        let config = VoiceConfig {
            tts_provider: "openai".into(),
            ..Default::default()
        };
        let cloud = OpenAiSynth::with_parts(
            &config,
            Some("k".into()),
            Box::new(OfflineTransport("HTTP 502: bad gateway".into())),
        );
        let mut synth =
            VoiceSynth::with_compatible_parts(cloud, Box::new(FixedSynth(b"RIFF-vikram".to_vec())));
        assert_eq!(synth.synthesize("hi").unwrap(), b"RIFF-vikram");
        let notes = synth.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("openai:"), "{notes:?}");
        assert!(notes[0].contains("vikram voice"), "{notes:?}");
    }

    #[test]
    #[ignore = "needs a TTS helper (espeak-ng, or piper with a voice) on PATH"]
    fn a_real_helper_synthesizes_a_wav() {
        let config = VoiceConfig {
            enabled: true,
            ..Default::default()
        };
        let synth = HelperSynth::new(&config);
        let wav = synth
            .synthesize("turn on the lights")
            .expect("a TTS helper must be installed for this test");
        assert_eq!(&wav[..4], b"RIFF");
        assert!(wav.len() > 44);
    }

    #[cfg(unix)]
    fn write_mock_helper(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn helper_synth_keeps_piper_resident_and_respawns_after_crash() {
        let dir = Scratch::new().unwrap();
        let voice = dir.path().join("voice.onnx");
        fs::write(&voice, b"fake").unwrap();

        // Exits right after serving its first utterance so the second call exercises respawn.
        let crasher = write_mock_helper(
            dir.path(),
            "crash-piper.sh",
            "#!/bin/sh\nif IFS= read -r line; then\n  out=$(printf '%s' \"$line\" | sed -n 's/.*\"output_file\":\"\\([^\"]*\\)\".*/\\1/p')\n  printf 'PID=%s' \"$$\" > \"$out\"\n  printf '%s\\n' \"$out\"\nfi\nexit 0\n",
        );
        let config = VoiceConfig {
            tts_helper: crasher.to_string_lossy().into_owned(),
            tts_voice: Some(voice.clone()),
            ..Default::default()
        };
        let synth = HelperSynth::new(&config);
        let first = String::from_utf8(synth.synthesize("one").unwrap()).unwrap();
        let second = String::from_utf8(synth.synthesize("two").unwrap()).unwrap();
        assert!(first.starts_with("PID="), "{first}");
        assert!(second.starts_with("PID="), "{second}");
        assert_ne!(
            first, second,
            "after EOF/crash the helper must respawn a fresh worker"
        );
    }

    #[cfg(unix)]
    #[test]
    fn helper_synth_falls_back_to_oneshot_when_binary_rejects_json_input() {
        let dir = Scratch::new().unwrap();
        let voice = dir.path().join("voice.onnx");
        fs::write(&voice, b"fake").unwrap();

        let oneshot_only = write_mock_helper(
            dir.path(),
            "oneshot-piper.sh",
            "#!/bin/sh\nout=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    --json-input) echo 'unknown option --json-input' >&2; exit 2 ;;\n    --output_file) out=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\ntext=$(cat)\nprintf 'ONESHOT:%s' \"$text\" > \"$out\"\n",
        );
        let config = VoiceConfig {
            tts_helper: oneshot_only.to_string_lossy().into_owned(),
            tts_voice: Some(voice),
            ..Default::default()
        };
        let synth = HelperSynth::new(&config);
        let first = String::from_utf8(synth.synthesize("hello").unwrap()).unwrap();
        let second = String::from_utf8(synth.synthesize("again").unwrap()).unwrap();
        assert_eq!(first, "ONESHOT:hello");
        assert_eq!(second, "ONESHOT:again");
        assert!(
            synth.raw_producer().is_some(),
            "once resident mode is disabled, raw_producer fallback stays available"
        );
    }

    #[test]
    fn shared_cancel_token_cancels_speak_immediately() {
        let config = VoiceConfig {
            enabled: true,
            tts_enabled: true,
            ..Default::default()
        };
        let mut session = VoiceSession::with_parts(
            config,
            FakeSource(vec![]),
            FakeRecognizer {
                text: None,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
            FakeSynth(b"wav".to_vec()),
            FakePlayer(Arc::new(Mutex::new(Vec::new()))),
        );
        let shared = CancelToken::new();
        session.set_cancel_token(shared.clone());
        shared.cancel();
        assert!(matches!(session.speak("hello"), Err(VoiceError::Cancelled)));
    }
}
