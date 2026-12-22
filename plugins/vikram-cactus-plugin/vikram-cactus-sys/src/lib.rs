//! Raw bindings to the Cactus engine.
//!
//! `libcactus` ships as a per-platform shared object that is absent from a
//! clean checkout, so it is resolved and loaded at runtime instead of being
//! linked at build time. The prototypes below are transcribed from the
//! version-matched `cactus.h` shipped beside the library in `releases/4.1.4`.
//!
//! The C API is process-global: there is no model handle, `cactus_init` sets
//! one conversation for the whole process, and the stream transcriber keeps
//! its state implicitly. Callers must serialise every call.
//!
//! This crate exists so the rest of the workspace can stay `unsafe`-free.

use std::ffi::{CString, c_char};
use std::path::{Path, PathBuf};

/// Capability bit: a text model is loaded.
pub const CACTUS_TEXT: i32 = 1;
/// Capability bit: a speech model is loaded.
pub const CACTUS_SPEECH: i32 = 2;
/// Capability bit: a vision model is loaded.
pub const CACTUS_VISION: i32 = 4;

/// Engine release these prototypes were transcribed from.
pub const ENGINE_VERSION: &str = "4.1.4";

/// Environment variable that points at a `libcactus.so` explicitly.
pub const LIB_ENV: &str = "CACTUS_LIB_PATH";

/// Returned without calling into the engine when an argument cannot be expressed in the C ABI:
/// an interior NUL in a Rust string, or more items than the engine's `int` can count. The engine
/// itself only ever answers with a different negative value, so the two cannot be confused.
pub const ERR_INVALID_ARGUMENT: i32 = -4096;

/// File name the engine is loaded from.
pub const LIB_FILE_NAME: &str = "libcactus.so";

type FnLoad = unsafe extern "C" fn(*const u8, u64) -> i32;
type FnModels = unsafe extern "C" fn() -> i32;
type FnLastError = unsafe extern "C" fn() -> *const c_char;
type FnInit = unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> i32;
type FnComplete =
    unsafe extern "C" fn(*const c_char, *const f32, i32, i32, *mut c_char, i32) -> i32;
type FnSetAudio = unsafe extern "C" fn(*const c_char, *const c_char, i32);
type FnSetThreads = unsafe extern "C" fn(i32);
type FnReset = unsafe extern "C" fn();
type FnTranscribe = unsafe extern "C" fn(
    *const f32,
    i32,
    *const c_char,
    *const c_char,
    i32,
    *mut c_char,
    i32,
) -> i32;
type FnStreamProcess =
    unsafe extern "C" fn(*const f32, i32, *const c_char, *const c_char, *mut c_char, i32) -> i32;
type FnStreamStop = unsafe extern "C" fn(*mut c_char, i32) -> i32;
type FnDescribe = unsafe extern "C" fn(
    *const u8,
    i32,
    i32,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_char,
    i32,
) -> i32;
type FnEmbed = unsafe extern "C" fn(*const c_char, *const f32, i32, *mut f32, i32) -> i32;

/// A loaded engine library.
///
/// Every field is the exact prototype exported by the engine; the safe wrapper
/// in `vikram-cactus` is responsible for pointer and buffer discipline.
pub struct Engine {
    /// Kept only so the symbols above stay resolvable. It is deliberately never
    /// unloaded: libcactus runs worker threads of its own, and closing the shared
    /// object under them segfaults the process at exit (observed as SIGSEGV after
    /// a passing test). One mapping for the life of the process costs a few KB.
    _library: Option<libloading::Library>,
    /// `int cactus_load(const unsigned char *cact, unsigned long long n)`
    pub load: FnLoad,
    /// `int cactus_models(void)`
    pub models: FnModels,
    /// `const char *cactus_last_error(void)`
    pub last_error: FnLastError,
    /// `int cactus_init(const char *system, const char *tools, const char *tool_index)`
    pub init: FnInit,
    /// `int cactus_complete(const char *input, const float *pcm, int samples, int max_new_tokens, char *out, int cap)`
    pub complete: FnComplete,
    /// `void cactus_set_audio(const char *language, const char *keywords, int word_timestamps)`
    pub set_audio: FnSetAudio,
    /// `void cactus_set_threads(int threads)`
    pub set_threads: FnSetThreads,
    /// `void cactus_reset(void)`
    pub reset: FnReset,
    /// `int cactus_transcribe(const float *pcm, int samples, const char *language, const char *keywords, int word_timestamps, char *out, int cap)`
    pub transcribe: FnTranscribe,
    /// `int cactus_stream_transcribe_process(const float *pcm, int samples, const char *language, const char *keywords, char *out, int cap)`
    pub stream_process: FnStreamProcess,
    /// `int cactus_stream_transcribe_stop(char *out, int cap)`
    pub stream_stop: FnStreamStop,
    /// `int cactus_describe(const unsigned char *rgb, int w, int h, const char *options, const char *language, const char *keywords, char *out, int cap)`
    pub describe: FnDescribe,
    /// `int cactus_embed(const char *input, const float *pcm, int samples, float *out, int cap)`
    pub embed: FnEmbed,
}

impl Drop for Engine {
    fn drop(&mut self) {
        // `dlclose` under libcactus's own threads crashes the process, and the API has
        // no shutdown call, so the mapping outlives every handle on purpose.
        if let Some(library) = self._library.take() {
            std::mem::forget(library);
        }
    }
}

impl Engine {
    /// Load the engine from `explicit`, the environment, or the engine cache.
    pub fn open(explicit: Option<&Path>) -> Result<Self, SysError> {
        let candidates = candidates(explicit);
        let mut searched = Vec::new();
        let mut last = None;
        for path in candidates {
            if !path.is_file() {
                searched.push(format!("{} (absent)", path.display()));
                continue;
            }
            match Self::load_from(&path) {
                Ok(engine) => return Ok(engine),
                Err(error) => {
                    searched.push(format!("{} ({error})", path.display()));
                    last = Some(error);
                }
            }
        }
        Err(SysError::LibraryNotFound {
            searched,
            last: last.map(|e| e.to_string()),
        })
    }

    fn load_from(path: &Path) -> Result<Self, SysError> {
        #[cfg(target_os = "linux")]
        {
            use std::sync::OnceLock;
            static CXX_RUNTIME: OnceLock<Vec<libloading::os::unix::Library>> = OnceLock::new();
            CXX_RUNTIME.get_or_init(|| {
                let flags = libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_GLOBAL;
                let mut candidates: Vec<PathBuf> = Vec::new();
                if let Some(dir) = path.parent() {
                    candidates.push(dir.join("libc++abi.so.1"));
                    candidates.push(dir.join("libc++.so.1"));
                }
                candidates.push(PathBuf::from("libc++abi.so.1"));
                candidates.push(PathBuf::from("libc++.so.1"));
                candidates.push(PathBuf::from("libstdc++.so.6"));
                candidates
                    .into_iter()
                    .filter_map(|p| unsafe {
                        libloading::os::unix::Library::open(Some(p.as_os_str()), flags).ok()
                    })
                    .collect()
            });
        }
        let library = unsafe { libloading::Library::new(path) }.map_err(|e| SysError::Load {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;

        macro_rules! symbol {
            ($name:literal, $ty:ty) => {
                *unsafe { library.get::<$ty>(concat!($name, "\0").as_bytes()) }.map_err(|e| {
                    SysError::MissingSymbol {
                        name: $name.to_string(),
                        reason: e.to_string(),
                    }
                })?
            };
        }

        Ok(Self {
            load: symbol!("cactus_load", FnLoad),
            models: symbol!("cactus_models", FnModels),
            last_error: symbol!("cactus_last_error", FnLastError),
            init: symbol!("cactus_init", FnInit),
            complete: symbol!("cactus_complete", FnComplete),
            set_audio: symbol!("cactus_set_audio", FnSetAudio),
            set_threads: symbol!("cactus_set_threads", FnSetThreads),
            reset: symbol!("cactus_reset", FnReset),
            transcribe: symbol!("cactus_transcribe", FnTranscribe),
            stream_process: symbol!("cactus_stream_transcribe_process", FnStreamProcess),
            stream_stop: symbol!("cactus_stream_transcribe_stop", FnStreamStop),
            describe: symbol!("cactus_describe", FnDescribe),
            embed: symbol!("cactus_embed", FnEmbed),
            _library: Some(library),
        })
    }

    /// Which model capabilities are currently loaded, per `cactus_models`.
    pub fn capabilities(&self) -> i32 {
        unsafe { (self.models)() }
    }

    /// The engine's own message for its last failure.
    pub fn last_error_text(&self) -> String {
        let pointer = unsafe { (self.last_error)() };
        if pointer.is_null() {
            return String::new();
        }
        unsafe { std::ffi::CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }

    // The methods below are the safe seam over the raw pointers. Each one checks the arguments,
    // makes exactly one call, and hands back the engine's own return value — no interpretation,
    // no retries. The engine keeps one process-global model and conversation, so these are safe
    // to call but not re-entrant: the caller serialises them.
    //
    // Every `out` buffer is written as a NUL-terminated C string. The `int` that comes back is a
    // TOKEN COUNT, not a byte length; the string ends at the first NUL.

    /// `int cactus_load(const unsigned char *cact, unsigned long long n)` — load a `.cact`
    /// archive from memory. `>= 0` loaded, `< 0` rejected with [`Engine::last_error_text`].
    ///
    /// Replaces whatever model the process had loaded.
    pub fn load_archive(&self, bytes: &[u8]) -> i32 {
        unsafe { (self.load)(bytes.as_ptr(), bytes.len() as u64) }
    }

    /// `void cactus_set_threads(int threads)` — how many threads the engine may use.
    pub fn set_threads(&self, threads: i32) {
        let raw = self.set_threads;
        unsafe { raw(threads) };
    }

    /// `int cactus_init(const char *system, const char *tools, const char *tool_index)` — open the
    /// process's single conversation. `tools_json` is the function schema list (`""` to route
    /// nothing); the tool-index path is always null here, so the engine builds its own.
    ///
    /// Returns [`ERR_INVALID_ARGUMENT`] without calling the engine if either string holds a NUL.
    pub fn init_conversation(&self, system: &str, tools_json: &str) -> i32 {
        let (Ok(system), Ok(tools)) = (CString::new(system), CString::new(tools_json)) else {
            return ERR_INVALID_ARGUMENT;
        };
        unsafe { (self.init)(system.as_ptr(), tools.as_ptr(), std::ptr::null()) }
    }

    /// `int cactus_complete(const char *input, const float *pcm, int samples, int max_new_tokens, char *out, int cap)`
    /// — one completion turn. `pcm` is optional audio context and `max_new_tokens` caps how far
    /// the engine may decode.
    ///
    /// The returned `int` is a **token count**, and `out` holds a NUL-terminated document. A
    /// negative value is a failure whose reason [`Engine::last_error_text`] reports; a message
    /// shaped like `"output buffer is too small: N bytes needed"` is a request for more room
    /// rather than a fault.
    ///
    /// Returns [`ERR_INVALID_ARGUMENT`] without calling the engine for a NUL in `input` or a
    /// length wider than `int`.
    pub fn complete_into(
        &self,
        input: &str,
        pcm: Option<&[f32]>,
        max_new_tokens: i32,
        out: &mut [u8],
    ) -> i32 {
        let Some(capacity) = int_len(out.len()) else {
            return ERR_INVALID_ARGUMENT;
        };
        let Ok(input) = CString::new(input) else {
            return ERR_INVALID_ARGUMENT;
        };
        let (pcm, samples) = match pcm {
            Some(pcm) => {
                let Some(samples) = int_len(pcm.len()) else {
                    return ERR_INVALID_ARGUMENT;
                };
                (pcm.as_ptr(), samples)
            }
            None => (std::ptr::null(), 0),
        };
        unsafe {
            (self.complete)(
                input.as_ptr(),
                pcm,
                samples,
                max_new_tokens,
                out.as_mut_ptr().cast::<c_char>(),
                capacity,
            )
        }
    }

    /// `void cactus_reset(void)` — drop the conversation's history, keeping the model loaded.
    pub fn reset_conversation(&self) {
        unsafe { (self.reset)() };
    }

    /// `int cactus_transcribe(...)` — one whole utterance. `language` is the code the engine is
    /// asked for, or `None` to let it decide.
    ///
    /// Returns [`ERR_INVALID_ARGUMENT`] without calling the engine for a NUL in `language` or a
    /// count wider than `int`.
    pub fn transcribe_into(&self, pcm: &[f32], language: Option<&str>, out: &mut [u8]) -> i32 {
        self.transcribe_with_into(pcm, language, None, false, out)
    }

    /// `int cactus_transcribe(...)` with keyword biasing.
    ///
    /// `keywords` is the engine's own wire format: the words or phrases separated by newlines
    /// (`"Vikram\nKubernetes"`), not a JSON array. The engine biases its beam search towards
    /// them, which is what rescues proper nouns an acoustic model has never heard.
    pub fn transcribe_with_into(
        &self,
        pcm: &[f32],
        language: Option<&str>,
        keywords: Option<&str>,
        word_timestamps: bool,
        out: &mut [u8],
    ) -> i32 {
        let Some(samples) = int_len(pcm.len()) else {
            return ERR_INVALID_ARGUMENT;
        };
        let Some(capacity) = int_len(out.len()) else {
            return ERR_INVALID_ARGUMENT;
        };
        let Ok(language) = optional_c_string(language) else {
            return ERR_INVALID_ARGUMENT;
        };
        let Ok(keywords) = optional_c_string(keywords) else {
            return ERR_INVALID_ARGUMENT;
        };
        unsafe {
            (self.transcribe)(
                pcm.as_ptr(),
                samples,
                language
                    .as_ref()
                    .map_or(std::ptr::null(), |value| value.as_ptr()),
                keywords
                    .as_ref()
                    .map_or(std::ptr::null(), |value| value.as_ptr()),
                i32::from(word_timestamps),
                out.as_mut_ptr().cast::<c_char>(),
                capacity,
            )
        }
    }

    /// `int cactus_stream_transcribe_process(...)` — feed the next chunk of a stream. The stream
    /// has no start call: the first chunk starts it, and [`Engine::stream_stop_into`] ends it.
    ///
    /// Returns [`ERR_INVALID_ARGUMENT`] without calling the engine for a NUL in `language` or a
    /// count wider than `int`.
    pub fn stream_process_into(&self, pcm: &[f32], language: Option<&str>, out: &mut [u8]) -> i32 {
        let Some(samples) = int_len(pcm.len()) else {
            return ERR_INVALID_ARGUMENT;
        };
        let Some(capacity) = int_len(out.len()) else {
            return ERR_INVALID_ARGUMENT;
        };
        let Ok(language) = optional_c_string(language) else {
            return ERR_INVALID_ARGUMENT;
        };
        unsafe {
            (self.stream_process)(
                pcm.as_ptr(),
                samples,
                language
                    .as_ref()
                    .map_or(std::ptr::null(), |value| value.as_ptr()),
                std::ptr::null(),
                out.as_mut_ptr().cast::<c_char>(),
                capacity,
            )
        }
    }

    /// `int cactus_stream_transcribe_stop(...)` — flush the stream and reset its state.
    pub fn stream_stop_into(&self, out: &mut [u8]) -> i32 {
        let Some(capacity) = int_len(out.len()) else {
            return ERR_INVALID_ARGUMENT;
        };
        unsafe { (self.stream_stop)(out.as_mut_ptr().cast::<c_char>(), capacity) }
    }

    /// `int cactus_describe(...)` — one raw RGB frame, `width * height * 3` bytes. Options are the
    /// empty JSON object and the language is left to the engine.
    pub fn describe_into(&self, rgb: &[u8], width: i32, height: i32, out: &mut [u8]) -> i32 {
        let Some(capacity) = int_len(out.len()) else {
            return ERR_INVALID_ARGUMENT;
        };
        unsafe {
            (self.describe)(
                rgb.as_ptr(),
                width,
                height,
                c"{}".as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                out.as_mut_ptr().cast::<c_char>(),
                capacity,
            )
        }
    }

    /// `int cactus_embed(const char *input, const float *pcm, int samples, float *out, int cap)`
    /// — embed text. Call it once with an empty `out` to learn the dimension, then again with a
    /// slice that size.
    ///
    /// Returns [`ERR_INVALID_ARGUMENT`] without calling the engine for a NUL in `text` or a
    /// capacity wider than `int`.
    pub fn embed_into(&self, text: &str, out: &mut [f32]) -> i32 {
        let Some(capacity) = int_len(out.len()) else {
            return ERR_INVALID_ARGUMENT;
        };
        let Ok(text) = CString::new(text) else {
            return ERR_INVALID_ARGUMENT;
        };
        unsafe {
            (self.embed)(
                text.as_ptr(),
                std::ptr::null(),
                0,
                out.as_mut_ptr(),
                capacity,
            )
        }
    }
}

/// A Rust length as the `int` the C ABI takes, or `None` when it does not fit.
fn int_len(value: usize) -> Option<i32> {
    i32::try_from(value).ok()
}

/// `None` stays `None` (null pointer); a string is copied into a `CString`, and an interior NUL
/// is an error rather than a panic.
fn optional_c_string(value: Option<&str>) -> Result<Option<CString>, i32> {
    value
        .map(CString::new)
        .transpose()
        .map_err(|_| ERR_INVALID_ARGUMENT)
}

/// Search order: explicit path, then `CACTUS_LIB_PATH`, then the engine cache
/// (`~/.cache/cactus/engine/4.1.4/libcactus.so` and its revision subdirectories).
pub fn candidates(explicit: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    if let Some(path) = explicit {
        push(path.to_path_buf());
    }
    if let Some(path) = std::env::var_os(LIB_ENV) {
        push(PathBuf::from(path));
    }
    if let Some(root) = cache_root() {
        push(root.join(LIB_FILE_NAME));
        if let Ok(entries) = std::fs::read_dir(&root) {
            let mut revisions: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            revisions.sort();
            for revision in revisions {
                push(revision.join(LIB_FILE_NAME));
            }
        }
    }
    paths
}

/// `~/.cache/cactus/engine/<version>`, where the Cactus CLI keeps fetched engines.
pub fn cache_root() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".cache")
            .join("cactus")
            .join("engine")
            .join(ENGINE_VERSION),
    )
}

#[derive(Debug)]
pub enum SysError {
    LibraryNotFound {
        searched: Vec<String>,
        last: Option<String>,
    },
    Load {
        path: PathBuf,
        reason: String,
    },
    MissingSymbol {
        name: String,
        reason: String,
    },
}

impl std::fmt::Display for SysError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LibraryNotFound { searched, last } => {
                write!(f, "no {LIB_FILE_NAME} found (set {LIB_ENV})")?;
                if !searched.is_empty() {
                    write!(f, "; searched {}", searched.join(", "))?;
                }
                if let Some(last) = last {
                    write!(f, "; last error: {last}")?;
                }
                Ok(())
            }
            Self::Load { path, reason } => write!(f, "could not load {}: {reason}", path.display()),
            Self::MissingSymbol { name, reason } => {
                write!(f, "engine is missing {name}: {reason}")
            }
        }
    }
}

impl std::error::Error for SysError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_that_do_not_fit_an_int_are_refused_before_the_call() {
        assert_eq!(int_len(0), Some(0));
        assert_eq!(int_len(4096), Some(4096));
        assert_eq!(int_len(i32::MAX as usize), Some(i32::MAX));
        assert_eq!(int_len(i32::MAX as usize + 1), None);
    }

    #[test]
    fn an_absent_language_stays_a_null_pointer() {
        assert_eq!(optional_c_string(None).expect("none is fine"), None);
        assert_eq!(
            optional_c_string(Some("en")).expect("copied"),
            Some(CString::new("en").expect("no nul"))
        );
    }

    #[test]
    fn an_interior_nul_is_an_error_not_a_panic() {
        assert_eq!(optional_c_string(Some("e\0n")), Err(ERR_INVALID_ARGUMENT));
        assert!(
            CString::new("e\0n").is_err(),
            "CString is the guard being tested"
        );
    }
}
