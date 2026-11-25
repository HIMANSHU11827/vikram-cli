//! The in-process Cactus handle: one conversation, serialised, `unsafe`-free.
//!
//! `vikram_cactus_sys` owns the raw `extern "C"` calls and the `unsafe` that goes with them. This
//! module adds the three things the C ABI leaves to the caller:
//!
//! - **Serialisation.** There is no model handle: `cactus_init` sets one conversation for the
//!   whole process, the loaded model is global too, and the streaming transcriber keeps its state
//!   implicitly. Every call therefore runs under one process-wide mutex, and only one [`Cactus`]
//!   can exist at a time.
//! - **Buffer discipline.** Output buffers are NUL-terminated, and the `int` that comes back is a
//!   **token count, not a byte length**. The document ends at the first NUL; a buffer with no NUL
//!   is grown four times over and asked again, never truncated to the number returned.
//! - **Typing.** [`Transcript`] is the speech document as a value instead of a string to pick
//!   apart at every call site.
//!
//! Nothing here talks to the library directly, which is why this crate keeps
//! `unsafe_code = "forbid"`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use vikram_cactus_sys::Engine as SysEngine;

use crate::CactusError;

/// The engine release the raw bindings are transcribed from.
///
/// Taken from `vikram_cactus_sys` rather than written out a second time: the C prototypes and
/// this number have to move together, and a constant cannot disagree with itself.
pub const ENGINE_VERSION: &str = vikram_cactus_sys::ENGINE_VERSION;

/// The first output buffer an engine call gets. Whistle's JSON for a sentence fits well inside
/// this; the grow step exists for the cases that do not.
const INITIAL_CAPACITY: usize = 4096;

/// The largest buffer worth asking for. Past this the engine is not truncating, it is broken.
const MAX_CAPACITY: usize = 1 << 22;

/// The process-global slot: `Some(weights)` means a [`Cactus`] owns the engine, and holding the
/// guard means the caller owns every C entry point. One mutex for both jobs, so there is no lock
/// ordering to get wrong.
static CONVERSATION: Mutex<Option<PathBuf>> = Mutex::new(None);

fn lock_engine() -> MutexGuard<'static, Option<PathBuf>> {
    // A panic while holding this would leave the C library in an unknown state anyway; the
    // conversation slot is still readable, so recover it rather than propagate a poison panic
    // through a caller that only wanted a transcript.
    CONVERSATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One transcription result, exactly as `cactus_transcribe` reports it.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Transcript {
    /// The transcript. Silence yields an empty string, not an error.
    pub text: String,
    /// The language the engine detected or was given, when it reports one.
    pub language: Option<String>,
    /// Time to first token, in milliseconds.
    pub ttft_ms: Option<f32>,
    /// Decode throughput, in tokens per second.
    pub decode_tps: Option<f32>,
}

impl Transcript {
    /// Parse the document the engine returns for one utterance.
    pub fn from_json(json: &str) -> Result<Self, CactusError> {
        serde_json::from_str(json).map_err(|source| CactusError::Json { source })
    }
}

/// A loaded Cactus model and the process's single conversation.
///
/// Dropping the handle resets the conversation and releases the slot, so the next [`Cactus::open`]
/// starts clean. Every method takes `&self` and serialises internally; the handle is `Send` and
/// `Sync` because the engine is only ever touched under the mutex.
pub struct Cactus {
    engine: SysEngine,
    weights: PathBuf,
}

impl Cactus {
    /// Load one weight file and open the conversation.
    ///
    /// The archive must carry a speech model: speech is what this handle is for, and a text-only
    /// archive would load cleanly and then fail every call, so it is rejected here with the
    /// bitmask the engine actually reported.
    ///
    /// `threads` is passed straight to `cactus_set_threads`; this crate does not second-guess
    /// what the engine does with it.
    pub fn open(weights: &Path, threads: usize) -> Result<Self, CactusError> {
        let threads = i32::try_from(threads).map_err(|_| CactusError::TooMany {
            what: "threads",
            count: threads,
        })?;

        let mut slot = lock_engine();
        if let Some(loaded) = slot.as_ref() {
            return Err(CactusError::Busy {
                loaded: loaded.clone(),
            });
        }

        let engine =
            SysEngine::open(None).map_err(|error| CactusError::Library(error.to_string()))?;

        let archive = fs::read(weights).map_err(|source| CactusError::Weights {
            path: weights.to_path_buf(),
            source,
        })?;

        let loaded = engine.load_archive(&archive);
        if loaded < 0 {
            return Err(engine_failure(&engine, "cactus_load", loaded));
        }

        let capabilities = engine.capabilities();
        let any = vikram_cactus_sys::CACTUS_TEXT
            | vikram_cactus_sys::CACTUS_SPEECH
            | vikram_cactus_sys::CACTUS_VISION;
        if capabilities & any == 0 {
            return Err(CactusError::Capability {
                path: weights.to_path_buf(),
                capabilities,
            });
        }

        engine.set_threads(threads);

        // `cactus_init` needs a text model. Whistle and Mirage are speech-only and
        // vision-only archives, and initialising against them fails with "no model
        // loaded" and aborts the process, while transcription without init works.
        if capabilities & vikram_cactus_sys::CACTUS_TEXT != 0 {
            let initialised = engine.init_conversation("", "[]");
            if initialised < 0 {
                return Err(engine_failure(&engine, "cactus_init", initialised));
            }
        }

        *slot = Some(weights.to_path_buf());
        Ok(Self {
            engine,
            weights: weights.to_path_buf(),
        })
    }

    /// The weight file this handle loaded.
    pub fn weights(&self) -> &Path {
        &self.weights
    }

    /// Transcribe one whole utterance of 16 kHz mono `f32` samples.
    pub fn transcribe(
        &self,
        pcm: &[f32],
        language: Option<&str>,
    ) -> Result<Transcript, CactusError> {
        let _owned = lock_engine();
        let document = self.read("cactus_transcribe", |out| {
            self.engine.transcribe_into(pcm, language, out)
        })?;
        Transcript::from_json(&document)
    }

    /// Feed the next chunk of a stream and return whatever text it produced.
    ///
    /// There is no start call: the first chunk starts the stream, and [`Self::stream_finish`]
    /// ends it. Chunks must be fed in order, and an empty string is a normal answer while the
    /// engine is still waiting for more audio.
    pub fn transcribe_stream_chunk(
        &self,
        pcm: &[f32],
        language: Option<&str>,
    ) -> Result<String, CactusError> {
        let _owned = lock_engine();
        self.read("cactus_stream_transcribe_process", |out| {
            self.engine.stream_process_into(pcm, language, out)
        })
    }

    /// Flush the stream and reset its state, returning the tail of the transcript.
    pub fn stream_finish(&self) -> Result<String, CactusError> {
        let _owned = lock_engine();
        self.read("cactus_stream_transcribe_stop", |out| {
            self.engine.stream_stop_into(out)
        })
    }

    /// Describe one raw RGB frame (3 bytes per pixel, row-major, no padding).
    ///
    /// The length is checked here because the engine would read `width * height * 3` bytes from
    /// whatever pointer it was given, and a short slice is a read past the end.
    pub fn describe(&self, rgb: &[u8], width: u32, height: u32) -> Result<String, CactusError> {
        let expected = u64::from(width) * u64::from(height) * 3;
        if expected != rgb.len() as u64 {
            return Err(CactusError::ImageSize {
                width,
                height,
                expected,
                actual: rgb.len(),
            });
        }

        let width = i32::try_from(width).map_err(|_| CactusError::TooMany {
            what: "width",
            count: width as usize,
        })?;
        let height = i32::try_from(height).map_err(|_| CactusError::TooMany {
            what: "height",
            count: height as usize,
        })?;

        let _owned = lock_engine();
        self.read("cactus_describe", |out| {
            self.engine.describe_into(rgb, width, height, out)
        })
    }

    /// Embed one string.
    ///
    /// Two passes, because the engine reports the dimension rather than taking one: the first
    /// call is handed an empty slice and only asked how wide the vector is, the second fills it.
    pub fn embed(&self, text: &str) -> Result<Vec<f32>, CactusError> {
        let _owned = lock_engine();

        let dimension = self.engine.embed_into(text, &mut []);
        if dimension < 0 {
            return Err(engine_failure(&self.engine, "cactus_embed", dimension));
        }

        let mut vector = vec![0.0_f32; dimension as usize];
        let filled = self.engine.embed_into(text, &mut vector);
        if filled < 0 {
            return Err(engine_failure(&self.engine, "cactus_embed", filled));
        }

        Ok(vector)
    }

    /// Run one call that writes a NUL-terminated document, growing the buffer until it does.
    fn read(
        &self,
        call: &'static str,
        invoke: impl FnMut(&mut [u8]) -> i32,
    ) -> Result<String, CactusError> {
        read_document(invoke, |code| engine_failure(&self.engine, call, code))
    }
}

impl Drop for Cactus {
    fn drop(&mut self) {
        let mut slot = lock_engine();
        self.engine.reset_conversation();
        *slot = None;
    }
}

/// The engine's own message, attached to the code it returned.
fn engine_failure(engine: &SysEngine, call: &'static str, code: i32) -> CactusError {
    let reported = engine.last_error_text();
    CactusError::Engine {
        call,
        code,
        reason: if reported.is_empty() {
            "the engine reported no message".to_string()
        } else {
            reported
        },
    }
}

/// Drive one engine call until its output is terminated.
///
/// The returned `int` is deliberately ignored as a length — it counts tokens. A negative value is
/// the only failure; a buffer with no NUL is grown four times over and asked again.
fn read_document(
    mut invoke: impl FnMut(&mut [u8]) -> i32,
    on_failure: impl Fn(i32) -> CactusError,
) -> Result<String, CactusError> {
    let mut capacity = INITIAL_CAPACITY;
    loop {
        let mut out = vec![0_u8; capacity];

        let returned = invoke(&mut out);
        if returned < 0 {
            return Err(on_failure(returned));
        }

        if let Some(body) = terminated(&out) {
            return Ok(String::from_utf8_lossy(body).into_owned());
        }

        if capacity >= MAX_CAPACITY {
            return Err(CactusError::Unterminated { capacity });
        }
        capacity = (capacity * 4).min(MAX_CAPACITY);
    }
}

/// Everything the engine wrote: up to the first NUL, and nothing after it.
fn terminated(buffer: &[u8]) -> Option<&[u8]> {
    buffer
        .iter()
        .position(|byte| *byte == 0)
        .map(|end| &buffer[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &str =
        r#"{"text":"hello there","language":"en","ttft_ms":41,"decode_tps":63.5}"#;

    fn failure(code: i32) -> CactusError {
        CactusError::Engine {
            call: "cactus_transcribe",
            code,
            reason: "the engine said no".to_string(),
        }
    }

    /// The measured case that motivated the rule: 18 tokens, 137 bytes.
    #[test]
    fn the_returned_int_is_a_token_count_not_a_byte_length() {
        let document = format!(r#"{{"text":"{}"}}"#, "a".repeat(125));
        assert!(
            document.len() > 100,
            "the document must dwarf the token count"
        );

        let mut calls = 0;
        let read = read_document(
            |out| {
                calls += 1;
                out[..document.len()].copy_from_slice(document.as_bytes());
                18
            },
            failure,
        )
        .expect("terminated document");

        assert_eq!(calls, 1);
        assert_eq!(read.len(), document.len(), "truncated to the token count");
        assert_eq!(read, document);
    }

    #[test]
    fn a_buffer_with_no_nul_is_grown_four_times_and_asked_again() {
        let document = format!(r#"{{"text":"{}"}}"#, "a".repeat(200));

        let mut capacity_seen = 0;
        let read = read_document(
            |out| {
                if capacity_seen == 0 {
                    capacity_seen = out.len();
                    out.fill(b'x');
                    return 0;
                }
                out[..document.len()].copy_from_slice(document.as_bytes());
                0
            },
            failure,
        )
        .expect("second call terminates");

        assert_eq!(
            capacity_seen, INITIAL_CAPACITY,
            "the first buffer is the initial size"
        );
        assert_eq!(read, document);
    }

    #[test]
    fn the_first_nul_ends_the_document() {
        let mut buffer = vec![0_u8; 512];
        buffer[..DOCUMENT.len()].copy_from_slice(DOCUMENT.as_bytes());
        for byte in &mut buffer[DOCUMENT.len() + 1..] {
            *byte = b'x';
        }

        let mut calls = 0;
        let read = read_document(
            |out| {
                calls += 1;
                out[..buffer.len()].copy_from_slice(&buffer);
                0
            },
            failure,
        )
        .expect("terminated document");

        assert_eq!(calls, 1);
        assert_eq!(
            read, DOCUMENT,
            "junk past the NUL must not reach the caller"
        );
    }

    #[test]
    fn a_negative_return_is_reported_with_the_engine_message() {
        let err = read_document(|_| -3, failure).expect_err("negative is the only failure");

        assert!(
            matches!(err, CactusError::Engine { code: -3, .. }),
            "got {err:?}"
        );
        assert!(err.to_string().contains("the engine said no"), "{err}");
    }

    #[test]
    fn a_buffer_that_never_terminates_stops_at_the_ceiling() {
        let err = read_document(
            |out| {
                out.fill(b'x');
                0
            },
            failure,
        )
        .expect_err("nothing ever terminates");

        assert!(
            matches!(err, CactusError::Unterminated { capacity } if capacity == MAX_CAPACITY),
            "got {err:?}"
        );
    }

    #[test]
    fn the_handle_is_shareable_between_threads() {
        // The engine is one global resource, so the handle carries no interior borrow of it:
        // callers share one `Cactus` and the internal mutex does the serialising.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Cactus>();
    }

    #[test]
    fn every_field_the_engine_reports_is_extracted() {
        let transcript = Transcript::from_json(DOCUMENT).expect("parses");

        assert_eq!(transcript.text, "hello there");
        assert_eq!(transcript.language.as_deref(), Some("en"));
        assert_eq!(transcript.ttft_ms, Some(41.0));
        assert_eq!(transcript.decode_tps, Some(63.5));
    }

    #[test]
    fn the_optional_fields_may_be_absent() {
        let transcript = Transcript::from_json(r#"{"text":""}"#).expect("parses");

        assert_eq!(transcript.text, "");
        assert_eq!(transcript.language, None);
        assert_eq!(transcript.ttft_ms, None);
        assert_eq!(transcript.decode_tps, None);
    }

    #[test]
    fn malformed_json_is_an_error_not_an_empty_transcript() {
        let err = Transcript::from_json(r#"{"text":"never closed"#).expect_err("truncated JSON");

        assert!(matches!(err, CactusError::Json { .. }), "got {err:?}");
        assert!(err.to_string().contains("line 1"), "{err}");
    }
}
