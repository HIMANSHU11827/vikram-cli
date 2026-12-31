//! Real-model TinyASR checks on this machine.
//!
//! Ignored by default: needs the downloaded TinyASR files (`vikram voice model pull tinyasr`)
//! and 16 kHz mono WAV clips. Point `VIKRAM_TINYASR_TEST_ROOT` at the directory that holds the
//! `tinyasr/` model directory (normally `~/.vikram/models`) and `VIKRAM_TINYASR_TEST_AUDIO` at a
//! directory with `en_jfk.wav` and `hi_0.wav`.

use std::path::PathBuf;
use std::time::Instant;

use vikram_voice::{CancelToken, Recognizer, VoiceConfig, VoiceRecognizer};

fn wav_pcm(path: &PathBuf) -> Vec<i16> {
    let mut reader = hound::WavReader::open(path).expect("open wav");
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, 16_000, "{}", path.display());
    assert_eq!(spec.channels, 1, "{}", path.display());
    reader
        .samples::<i16>()
        .map(|sample| sample.expect("wav sample"))
        .collect()
}

fn config(root: Option<PathBuf>) -> VoiceConfig {
    let mut config = VoiceConfig {
        enabled: true,
        stt_enabled: true,
        asr_engine: vikram_voice::AsrEngineChoice::TinyAsr,
        stt_provider: "local".into(),
        models_dir: root,
        ..Default::default()
    };
    // Automatic English/Hindi choice through tinylid.
    config.asr_language = None;
    config
}

#[test]
#[ignore = "model test: needs downloaded TinyASR models (VIKRAM_TINYASR_TEST_ROOT) and clips (VIKRAM_TINYASR_TEST_AUDIO)"]
fn tinyasr_auto_detects_and_transcribes_english_and_hindi() {
    let root = std::env::var_os("VIKRAM_TINYASR_TEST_ROOT").map(PathBuf::from);
    let audio = PathBuf::from(
        std::env::var_os("VIKRAM_TINYASR_TEST_AUDIO").expect("VIKRAM_TINYASR_TEST_AUDIO"),
    );
    let config = config(root);
    let mut recognizer = VoiceRecognizer::new(&config);
    let cancel = CancelToken::new();

    for (file, needles) in [
        ("en_jfk.wav", &["Americans", "country"][..]),
        ("hi_0.wav", &["जेट", "इस्तीफा"][..]),
    ] {
        let pcm = wav_pcm(&audio.join(file));
        let started = Instant::now();
        let text = recognizer
            .transcribe_local(&pcm, &cancel)
            .expect("transcription succeeds")
            .unwrap_or_default();
        let elapsed = started.elapsed();
        let audio_secs = pcm.len() as f32 / 16_000.0;
        println!(
            "{file}: {text}\n  ({audio_secs:.2}s audio in {elapsed:?}, {:.1}x realtime)",
            audio_secs / elapsed.as_secs_f32()
        );
        assert!(!text.trim().is_empty(), "empty transcript for {file}");
        assert!(
            needles
                .iter()
                .any(|needle| text.to_lowercase().contains(&needle.to_lowercase())),
            "expected one of {needles:?} in transcript for {file}: {text:?}"
        );
    }
}
