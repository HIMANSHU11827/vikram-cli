//! Cactus Compute: one engine, three models, and nothing invented.
//!
//! VIKRAM's default local perception is Cactus Compute — [`ModelKind::Whistle`] for speech,
//! [`ModelKind::Mirage`] for vision and [`ModelKind::Needle3`] for tool routing — while
//! `vikram-voice`'s wavo engine stays available as the operator's alternative for Whisper,
//! Parakeet and Moonshine weights.
//!
//! Two ways to reach the engine, both of them deliberately indirect:
//!
//! - [`Engine`] drives the `cactus` CLI as a child process. The engine owns one process-global
//!   model and conversation, so a supervisor process per model is required regardless; a spawned
//!   `cactus` process *is* that supervisor.
//! - `vikram-cactus-sys` loads `libcactus` at runtime instead of linking it, because the library
//!   ships per platform and is absent from a clean checkout. That crate is the only one in the
//!   workspace allowed to contain `unsafe`; this one stays `unsafe`-free and only ever sees
//!   bytes and values.
//!
//! [`Transcript`] is the typed form of the JSON the engine writes back, and the one place that
//! applies the buffer discipline the C ABI demands: outputs are NUL-terminated, and the `int`
//! returned alongside them is a token count, never a byte length.
//!
//! Nothing here invents a model file, a checksum or a version. When the binary or a weight
//! file is absent, the crate says so with an install hint and the caller degrades.
//!
//! Downloads are external by design: the engine archive and each model's
//! weights come from the publisher's own Hugging Face repositories, pinned by exact size and
//! SHA-256, and are fetched engine-first by `vikram voice model pull`. This crate only names
//! the sources and verifies what landed; the HTTP fetch lives in `vikram-voice`.

mod cactus;
mod config;
mod download;
mod engine;
mod model;
mod route;

pub use cactus::{Cactus, ENGINE_VERSION, Transcript};
pub use config::{CactusMode, CactusPluginConfig};
pub use download::{
    ENGINE_SOURCE, LINKER_PROGRAMS, Sha256, Source, download_platform_error, is_x86_64_elf_header,
    link_library_args, model_source, verify_downloaded_file,
};
pub use engine::{
    CactusError, ENGINE_ENV, ENGINE_LIBRARY_MIN_BYTES, Engine, LIBRARY_ENV, engine_archive_path,
    engine_cache_root, engine_library_path, resolve_engine_library,
};
pub use model::{
    Availability, DEFAULT_DIR_ENV, ModelFile, ModelKind, models_root, resolve_model, weights_env,
};
pub use route::{CONFIDENCE_FLOOR, FunctionCall, Route};

/// The name the engine binary is looked up under when nothing is configured.
pub const DEFAULT_ENGINE_NAME: &str = "cactus";

/// The engine version this crate is written against. Reported, not enforced: a newer build is
/// allowed to run, and a mismatch is surfaced rather than hidden.
///
/// One pin, two consumers: [`ENGINE_VERSION`] names the same release for the raw bindings, so
/// the CLI path and the in-process path can never drift apart.
pub const EXPECTED_ENGINE_VERSION: &str = ENGINE_VERSION;
