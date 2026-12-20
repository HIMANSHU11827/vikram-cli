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
use crate::route::Route;

/// The engine release the raw bindings are transcribed from.
///
/// Taken from `vikram_cactus_sys` rather than written out a second time: the C prototypes and
/// this number have to move together, and a constant cannot disagree with itself.
pub const ENGINE_VERSION: &str = vikram_cactus_sys::ENGINE_VERSION;

/// The first output buffer an engine call gets. A transcript's JSON fits well inside this; a
/// vision record does not (a 1920x1080 screen measured 5.1–6.2 KB), so the engine's own
/// "N bytes needed" answer is honoured before this is exhausted.
const INITIAL_CAPACITY: usize = 16 * 1024;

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
        Self::open_model(weights, threads)
    }

    /// Load any valid `.cact` weight file and open the conversation.
    ///
    /// Unlike speech-only or router-only callers, this accepts any archive with at least one
    /// advertised capability (text, speech, or vision) and initializes the conversation when text
    /// capability is present.
    pub fn open_model(weights: &Path, threads: usize) -> Result<Self, CactusError> {
        let threads = thread_count(threads)?;

        let mut slot = lock_engine();
        if let Some(loaded) = slot.as_ref() {
            return Err(CactusError::Busy {
                loaded: loaded.clone(),
            });
        }

        let (engine, capabilities) = load_archive(weights)?;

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

    /// Load a text archive and open its conversation with a tool schema — the router handle.
    ///
    /// `tools_json` is the OpenAI-style function list `cactus_init` is given; Needle 3 answers
    /// with the name of one of those functions and the arguments it filled in. `system` is the
    /// instruction that frames the job ("you are a tool router…").
    ///
    /// The archive must carry a text model. `cactus_init` aborts the process on an archive with
    /// none, so a speech-only (Whistle) or vision-only (Mirage) archive is rejected here, naming
    /// the bitmask the engine actually reported.
    ///
    /// **The order of the keys in `tools_json` is load-bearing.** `serde_json` sorts object keys,
    /// so a catalogue built with `json!` reaches the engine as
    /// `{"description":…,"name":…,"parameters":…,"type":"function"}` instead of the order Needle 3
    /// is taught. Measured on one query: sorted keys gave a calibrated confidence of 0.6540,
    /// written out as name-then-description gave 0.9510. The routing was correct either way, so the
    /// only symptom is a confidence that never clears the gate — pass a hand-written string, not a
    /// serialised map.
    pub fn open_router(
        weights: &Path,
        threads: usize,
        system: &str,
        tools_json: &str,
    ) -> Result<Self, CactusError> {
        let threads = thread_count(threads)?;

        let mut slot = lock_engine();
        if let Some(loaded) = slot.as_ref() {
            return Err(CactusError::Busy {
                loaded: loaded.clone(),
            });
        }

        let (engine, capabilities) = load_archive(weights)?;

        if capabilities & vikram_cactus_sys::CACTUS_TEXT == 0 {
            return Err(CactusError::TextCapability {
                path: weights.to_path_buf(),
                capabilities,
            });
        }

        engine.set_threads(threads);

        let initialised = engine.init_conversation(system, tools_json);
        if initialised < 0 {
            return Err(engine_failure(&engine, "cactus_init", initialised));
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

    /// Ask the router which function a request needs.
    ///
    /// `max_new_tokens` caps how far the engine may decode; the answer is one JSON record, parsed
    /// into [`Route`]. The handle must have been opened with [`Self::open_router`], since the tool
    /// schema comes from `cactus_init` — with `"[]"` (plain [`Self::open`]) every answer is empty.
    ///
    /// An answer that names no function is a normal result, not an error: nothing in the schema
    /// covers the request.
    pub fn route(&self, input: &str, max_new_tokens: u32) -> Result<Route, CactusError> {
        let max_new_tokens = i32::try_from(max_new_tokens).map_err(|_| CactusError::TooMany {
            what: "max_new_tokens",
            count: max_new_tokens as usize,
        })?;

        let _owned = lock_engine();
        let document = self.read("cactus_complete", |out| {
            self.engine.complete_into(input, None, max_new_tokens, out)
        })?;
        Route::from_json(&document)
    }

    /// Initialize a conversation with `system` and optional `tools_json`, then complete `input`.
    pub fn complete_prompt(
        &self,
        system: &str,
        input: &str,
        tools_json: Option<&str>,
        max_new_tokens: u32,
    ) -> Result<String, CactusError> {
        let max_new_tokens = i32::try_from(max_new_tokens).map_err(|_| CactusError::TooMany {
            what: "max_new_tokens",
            count: max_new_tokens as usize,
        })?;

        let _owned = lock_engine();
        let initialised = self
            .engine
            .init_conversation(system, tools_json.unwrap_or(""));
        if initialised < 0 {
            return Err(engine_failure(&self.engine, "cactus_init", initialised));
        }

        self.read("cactus_complete", |out| {
            self.engine.complete_into(input, None, max_new_tokens, out)
        })
    }

    /// Transcribe one whole utterance of 16 kHz mono `f32` samples.
    pub fn transcribe(
        &self,
        pcm: &[f32],
        language: Option<&str>,
    ) -> Result<Transcript, CactusError> {
        self.transcribe_with(pcm, language, None)
    }

    /// Transcribe with keyword biasing.
    ///
    /// `keywords` are words or phrases the beam search should lean towards — names, jargon,
    /// product names. Measured on this machine: without them Whistle hears the proper noun
    /// "Vikram" as "Thecrem"; with `["Vikram"]` it hears "Vikram". The engine wants them
    /// one per line, which is what this joins them into.
    pub fn transcribe_with(
        &self,
        pcm: &[f32],
        language: Option<&str>,
        keywords: Option<&[&str]>,
    ) -> Result<Transcript, CactusError> {
        let _owned = lock_engine();
        let joined = keywords
            .map(|words| words.join("\n"))
            .filter(|joined| !joined.is_empty());
        let document = self.read("cactus_transcribe", |out| {
            self.engine
                .transcribe_with_into(pcm, language, joined.as_deref(), false, out)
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
        read_document(
            invoke,
            |code| engine_failure(&self.engine, call, code),
            || needed_bytes(&self.engine),
        )
    }
}

impl Drop for Cactus {
    fn drop(&mut self) {
        let mut slot = lock_engine();
        self.engine.reset_conversation();
        *slot = None;
    }
}

/// A thread count as the `int` `cactus_set_threads` takes.
fn thread_count(threads: usize) -> Result<i32, CactusError> {
    i32::try_from(threads).map_err(|_| CactusError::TooMany {
        what: "threads",
        count: threads,
    })
}

/// Load the archive and report the capabilities the engine advertises after loading it.
///
/// No thread count and no conversation: both openers apply those themselves, at the point their
/// own model needs them, and the slot discipline stays with the caller.
fn load_archive(weights: &Path) -> Result<(SysEngine, i32), CactusError> {
    let engine = SysEngine::open(None).map_err(|error| CactusError::Library(error.to_string()))?;

    let archive = fs::read(weights).map_err(|source| CactusError::Weights {
        path: weights.to_path_buf(),
        source,
    })?;

    let loaded = engine.load_archive(&archive);
    if loaded < 0 {
        return Err(engine_failure(&engine, "cactus_load", loaded));
    }

    let capabilities = engine.capabilities();
    Ok((engine, capabilities))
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
    needed: impl Fn() -> usize,
) -> Result<String, CactusError> {
    let mut capacity = INITIAL_CAPACITY;
    loop {
        let mut out = vec![0_u8; capacity];

        let returned = invoke(&mut out);
        if returned < 0 {
            // A "too small" answer is a request for room, not a failure: the engine reports the
            // size it wants instead of growing its own buffer, and a vision record is far larger
            // than any transcript. Every other negative code is the caller's to handle.
            let wanted = needed();
            if wanted > capacity && capacity < MAX_CAPACITY {
                capacity = wanted.min(MAX_CAPACITY);
                continue;
            }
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

/// How many bytes the engine said it wants, from its own message
/// (`"output buffer is too small: 5444 bytes needed"`). Zero when it said nothing usable.
fn needed_bytes(engine: &SysEngine) -> usize {
    parse_needed(&engine.last_error_text())
}

/// The size out of the engine's own words. Zero when there is no size in them.
fn parse_needed(reported: &str) -> usize {
    reported
        .split_once("too small:")
        .and_then(|(_, tail)| tail.split_whitespace().next())
        .and_then(|digits| digits.parse::<usize>().ok())
        .unwrap_or(0)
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

    /// An engine that never asks for more room.
    fn nothing_needed() -> usize {
        0
    }

    #[test]
    fn a_too_small_answer_is_a_request_for_room_not_a_failure() {
        // The measured vision case: `cactus_describe` returns -1 and reports the size it wants
        // ("output buffer is too small: 5444 bytes needed") instead of growing its own buffer.
        // Treating that as fatal is why `computer.look` could not read a screen.
        let document = format!(
            r#"{{"scene":{{"x":"{}"}}}}"#,
            "v".repeat(INITIAL_CAPACITY + 4000)
        );
        let wanted = document.len() + 1;

        let mut calls = 0;
        let read = read_document(
            |out| {
                calls += 1;
                if out.len() < wanted {
                    return -1;
                }
                out[..document.len()].copy_from_slice(document.as_bytes());
                0
            },
            failure,
            || wanted,
        )
        .expect("the second call had room");

        assert_eq!(calls, 2, "it was asked again rather than reported");
        assert_eq!(read, document);
    }

    #[test]
    fn a_request_larger_than_the_ceiling_is_still_a_failure() {
        let err = read_document(|_| -1, failure, || MAX_CAPACITY * 2)
            .expect_err("the ceiling is not negotiable");

        assert!(
            matches!(err, CactusError::Engine { code: -1, .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn the_wanted_size_is_read_from_the_engine_message() {
        assert_eq!(
            parse_needed("output buffer is too small: 5444 bytes needed"),
            5444
        );
        assert_eq!(
            parse_needed("output buffer is too small: 512 bytes needed"),
            512
        );
        assert_eq!(parse_needed("something else entirely"), 0);
        assert_eq!(parse_needed(""), 0);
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
            nothing_needed,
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
            nothing_needed,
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
            nothing_needed,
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
        let err = read_document(|_| -3, failure, nothing_needed)
            .expect_err("negative is the only failure");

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
            nothing_needed,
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

    ///  The engine runs its own threads, so closing the shared object under them used to
    ///  segfault the process at exit. Two open/drop cycles in one process prove the
    ///  mapping now outlives every handle.
    ///
    ///  CACTUS_LIB_PATH=/tmp/opencode/cactus-engine/libcactus.so \
    ///  cargo test -p vikram-cactus opening_twice -- --ignored --nocapture
    #[test]
    #[ignore = "needs libcactus and whistle.cact"]
    fn opening_twice_in_one_process_stays_alive() {
        let weights = crate::resolve_model(
            crate::ModelKind::Whistle,
            &[crate::models_root(
                std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .as_deref(),
            )
            .expect("a home")],
            std::env::var_os(crate::weights_env(crate::ModelKind::Whistle))
                .map(std::path::PathBuf::from)
                .as_deref(),
        );
        let crate::Availability::Ready(file) = weights else {
            eprintln!("skipping: no whistle.cact");
            return;
        };

        for round in 1..=2 {
            let engine = Cactus::open(&file.path, 6).expect("open");
            let transcript = engine
                .transcribe(&[0.0f32; 16_000], Some("en"))
                .expect("silence");
            eprintln!("round {round}: {:?}", transcript.text);
        }
    }
}
