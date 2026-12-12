use std::io::Read;
use std::path::{Path, PathBuf};

use crate::Availability;
use crate::DEFAULT_ENGINE_NAME;
use crate::cactus::ENGINE_VERSION;
use crate::download::is_x86_64_elf_header;

/// Points at the engine binary when it is not on `PATH`.
pub const ENGINE_ENV: &str = "CACTUS_BIN";

/// Points at a `libcactus.so` explicitly; the variable the in-process
/// bindings search first.
pub const LIBRARY_ENV: &str = vikram_cactus_sys::LIB_ENV;

/// Everything that can stop the engine from being usable. Every variant carries the reason a
/// person can act on; none of them pretend the engine is present.
#[derive(Debug, thiserror::Error)]
pub enum CactusError {
    #[error("no cactus engine binary: {0}")]
    BinaryMissing(String),
    #[error("could not run {}: {source}", path.display())]
    Spawn {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{} exited with {status}: {stderr}", path.display())]
    Failed {
        path: PathBuf,
        status: String,
        stderr: String,
    },
    /// The engine used the whole buffer and still did not terminate its own string. There is no
    /// honest length to report, so the caller is told to grow the buffer and ask again rather
    /// than hand back a truncated document.
    #[error(
        "the engine wrote {capacity} bytes without a NUL terminator; grow the buffer and retry"
    )]
    Unterminated { capacity: usize },
    /// The engine answered with something that is not the JSON document it promises.
    #[error("the engine's JSON did not parse: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    /// The weight file exists but could not be read.
    #[error("cannot read weights {}: {source}", path.display())]
    Weights {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// No `libcactus` anywhere the bindings look.
    #[error("no Cactus engine library: {0}")]
    Library(String),
    /// The archive was read but the engine refused it.
    #[error("cactus_load rejected {}: {reason}", path.display())]
    Load { path: PathBuf, reason: String },
    /// The archive loaded but does not carry the model the call needs.
    #[error(
        "{} loaded but advertises no speech capability (models bitmask {capabilities})",
        path.display()
    )]
    Capability { path: PathBuf, capabilities: i32 },
    /// The archive loaded but holds no text model, which is the one thing a router cannot do
    /// without.
    #[error(
        "{} loaded but advertises no text capability (models bitmask {capabilities}); tool routing needs a text model",
        path.display()
    )]
    TextCapability { path: PathBuf, capabilities: i32 },
    /// A call answered with a negative status; the reason is the engine's own message.
    #[error("{call} failed with {code}: {reason}")]
    Engine {
        call: &'static str,
        code: i32,
        reason: String,
    },
    /// A second handle would overwrite the first one's model and conversation.
    #[error(
        "the engine is already loaded from {}; the C ABI keeps one model and one conversation per process",
        loaded.display()
    )]
    Busy { loaded: PathBuf },
    /// A length the C ABI cannot express in its `int` parameters.
    #[error("{what} ({count}) does not fit the engine's int")]
    TooMany { what: &'static str, count: usize },
    /// The RGB buffer is not the `width * height * 3` bytes the engine will read.
    #[error("expected {expected} RGB bytes for {width}x{height}, got {actual}")]
    ImageSize {
        width: u32,
        height: u32,
        expected: u64,
        actual: usize,
    },
}

/// A located Cactus engine binary. Holding one means the file exists and is executable; it does
/// not mean a model is loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Engine {
    binary: PathBuf,
}

impl Engine {
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// Locate the engine. `explicit` wins, then the `CACTUS_BIN` value the caller passes in,
    /// then `PATH`, then `extra` directories such as a vendored copy.
    ///
    /// The caller supplies the environment rather than this function reading it, so the lookup
    /// is testable without mutating process state.
    pub fn locate(
        explicit: Option<&Path>,
        configured: Option<&Path>,
        path_var: Option<&str>,
        extra: &[PathBuf],
    ) -> Result<Self, CactusError> {
        for candidate in explicit.into_iter().chain(configured) {
            if is_executable(candidate) {
                return Ok(Self {
                    binary: candidate.to_path_buf(),
                });
            }
        }

        let mut searched = Vec::new();
        for dir in path_var
            .unwrap_or_default()
            .split(':')
            .filter(|dir| !dir.is_empty())
            .chain(extra.iter().map(|dir| dir.to_str().unwrap_or_default()))
        {
            let candidate = Path::new(dir).join(DEFAULT_ENGINE_NAME);
            if is_executable(&candidate) {
                return Ok(Self { binary: candidate });
            }
            searched.push(candidate);
        }

        let mut hint = format!("install the Cactus engine, or set {ENGINE_ENV} to its path");
        if let Some(first) = searched.first() {
            hint.push_str(&format!(" (looked in {})", first.display()));
        }
        Err(CactusError::BinaryMissing(hint))
    }

    /// The engine release this crate is written against.
    ///
    /// The `cactus` CLI has no `--version` flag, so nothing is asked of the binary: this reports
    /// the pinned release, the same number the raw bindings were transcribed from. A build that
    /// disagrees is surfaced through [`crate::EXPECTED_ENGINE_VERSION`], never guessed from
    /// `--help` text or an exit status.
    pub fn version(&self) -> &'static str {
        ENGINE_VERSION
    }
}

/// Where the downloaded engine lives: `~/.cache/cactus/engine/<version>`,
/// the engine-cache layout the in-process bindings search.
pub fn engine_cache_root(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|home| {
        home.join(".cache")
            .join("cactus")
            .join("engine")
            .join(ENGINE_VERSION)
    })
}

/// The shared library the bindings load, inside [`engine_cache_root`].
pub fn engine_library_path(home: Option<&Path>) -> Option<PathBuf> {
    engine_cache_root(home).map(|root| root.join(vikram_cactus_sys::LIB_FILE_NAME))
}

/// The downloaded engine archive the library was linked from, kept beside
/// the library as provenance.
pub fn engine_archive_path(home: Option<&Path>) -> Option<PathBuf> {
    engine_cache_root(home).map(|root| root.join("libcactus.a"))
}

/// The smallest plausible engine library. The published 4.1.4 build links
/// to about 1.7 MB; the floor sits far below it so a truncated link is
/// refused while a real build never trips it.
pub const ENGINE_LIBRARY_MIN_BYTES: u64 = 100_000;

/// Resolve the engine library: an explicit override file wins, then the
/// cached one. A candidate that exists but is implausible — truncated, or
/// not an x86-64 ELF object — is reported as itself rather than accepted,
/// the same discipline [`crate::resolve_model`] applies to weights.
pub fn resolve_engine_library(
    home: Option<&Path>,
    override_file: Option<&Path>,
) -> Availability<PathBuf> {
    if let Some(path) = override_file {
        return match check_engine_library(path) {
            Ok(()) => Availability::Ready(path.to_path_buf()),
            Err(reason) => {
                Availability::Missing(format!("{}: {reason}", vikram_cactus_sys::LIB_ENV))
            }
        };
    }

    let Some(path) = engine_library_path(home) else {
        return Availability::Missing(
            "no home directory to anchor the engine cache; set HOME or CACTUS_LIB_PATH".to_string(),
        );
    };
    match check_engine_library(&path) {
        Ok(()) => Availability::Ready(path),
        Err(reason) if path.exists() => {
            Availability::Missing(format!("{}: {reason}", path.display()))
        }
        Err(_) => Availability::Missing(format!(
            "{} is not downloaded; download the engine first: vikram voice model pull whistle",
            path.display()
        )),
    }
}

fn check_engine_library(path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|_| "not found".to_string())?;
    if !meta.is_file() {
        return Err("not a file".to_string());
    }
    if meta.len() < ENGINE_LIBRARY_MIN_BYTES {
        return Err(format!(
            "truncated: {} bytes, expected at least {ENGINE_LIBRARY_MIN_BYTES}",
            meta.len()
        ));
    }
    let mut header = [0u8; 20];
    let mut file = std::fs::File::open(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    file.read_exact(&mut header)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    if !is_x86_64_elf_header(&header) {
        return Err("not an x86-64 ELF shared object".to_string());
    }
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_engine(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join(DEFAULT_ENGINE_NAME);
        std::fs::write(&path, body).expect("write fake engine");
        let mut perms = std::fs::metadata(&path).expect("stat").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    #[test]
    fn an_explicit_path_wins_over_path_lookup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let explicit = fake_engine(dir.path(), "#!/bin/sh\n");

        let engine = Engine::locate(Some(&explicit), None, Some("/nonexistent"), &[])
            .expect("explicit path should be used");

        assert_eq!(engine.binary(), explicit);
    }

    #[test]
    fn the_configured_path_is_used_when_there_is_no_explicit_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let configured = fake_engine(dir.path(), "#!/bin/sh\n");

        let engine = Engine::locate(None, Some(&configured), None, &[])
            .expect("configured path should be used");

        assert_eq!(engine.binary(), configured);
    }

    #[test]
    fn path_and_extra_directories_are_searched_in_order() {
        let first = tempfile::tempdir().expect("tempdir");
        let second = tempfile::tempdir().expect("tempdir");
        let found = fake_engine(second.path(), "#!/bin/sh\n");

        let engine = Engine::locate(
            None,
            None,
            Some(first.path().to_str().expect("utf8")),
            &[second.path().to_path_buf()],
        )
        .expect("second directory holds the engine");

        assert_eq!(engine.binary(), found);
    }

    #[test]
    fn a_missing_engine_names_the_variable_that_fixes_it() {
        let dir = tempfile::tempdir().expect("tempdir");

        let err = Engine::locate(None, None, Some(dir.path().to_str().expect("utf8")), &[])
            .expect_err("no engine anywhere");

        assert!(
            err.to_string().contains(ENGINE_ENV),
            "the error must name {ENGINE_ENV}: {err}"
        );
    }

    #[test]
    fn a_non_executable_file_is_not_an_engine() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DEFAULT_ENGINE_NAME);
        std::fs::write(&path, "#!/bin/sh\n").expect("write");

        let err = Engine::locate(Some(&path), None, None, &[]).expect_err("not executable");

        assert!(matches!(err, CactusError::BinaryMissing(_)));
    }

    #[test]
    fn the_version_is_the_pinned_release_not_a_guess() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = fake_engine(dir.path(), "#!/bin/sh\necho 'cactus 9.9.9'\n");
        let engine = Engine::locate(Some(&path), None, None, &[]).expect("located");

        assert_eq!(engine.version(), ENGINE_VERSION);
        assert_eq!(crate::EXPECTED_ENGINE_VERSION, "4.1.4");
    }

    fn elf_library(dir: &Path, bytes: u64) -> PathBuf {
        let root = engine_cache_root(Some(dir)).expect("cache root");
        std::fs::create_dir_all(&root).expect("create engine cache");
        let path = root.join(vikram_cactus_sys::LIB_FILE_NAME);
        let mut header = [0u8; 20];
        header[..4].copy_from_slice(b"\x7fELF");
        header[4] = 2;
        header[5] = 1;
        header[18] = 62;
        let mut body = header.to_vec();
        body.resize(bytes as usize, 0);
        std::fs::write(&path, body).expect("write library");
        path
    }

    #[test]
    fn the_engine_cache_paths_follow_the_pinned_layout() {
        let home = Path::new("/home/someone");
        assert_eq!(
            engine_cache_root(Some(home)),
            Some(PathBuf::from("/home/someone/.cache/cactus/engine/4.1.4"))
        );
        assert_eq!(
            engine_library_path(Some(home))
                .expect("library path")
                .file_name()
                .expect("name"),
            "libcactus.so"
        );
        assert_eq!(engine_cache_root(None), None);
        assert_eq!(engine_library_path(None), None);
        assert_eq!(
            engine_archive_path(Some(home))
                .expect("archive path")
                .file_name()
                .expect("name"),
            "libcactus.a"
        );
    }

    #[test]
    fn a_linked_engine_library_is_ready_and_a_missing_one_names_the_download() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = resolve_engine_library(Some(dir.path()), None);
        let reason = missing.reason().expect("missing");
        assert!(reason.contains("libcactus.so"), "{reason}");
        assert!(reason.contains("vikram voice model pull"), "{reason}");

        let path = elf_library(dir.path(), 200_000);
        assert_eq!(
            resolve_engine_library(Some(dir.path()), None),
            Availability::Ready(path)
        );
    }

    #[test]
    fn a_truncated_or_non_elf_engine_library_is_refused_with_its_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        elf_library(dir.path(), 4096);
        let truncated = resolve_engine_library(Some(dir.path()), None);
        let reason = truncated.reason().expect("truncated is missing");
        assert!(reason.contains("truncated"), "{reason}");
        assert!(reason.contains("4096"), "{reason}");

        let plain = dir.path().join("plain.so");
        std::fs::write(&plain, vec![b'x'; 200_000]).expect("write");
        let rejected = resolve_engine_library(None, Some(&plain));
        let reason = rejected.reason().expect("a text file is not an engine");
        assert!(reason.contains("CACTUS_LIB_PATH"), "{reason}");
        assert!(reason.contains("ELF"), "{reason}");
    }

    #[test]
    fn asking_for_the_version_does_not_run_the_binary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let body = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        let path = fake_engine(dir.path(), &body);
        let engine = Engine::locate(Some(&path), None, None, &[]).expect("located");

        assert_eq!(engine.version(), "4.1.4");
        assert!(
            !marker.exists(),
            "`cactus` has no --version flag, so it must not be invoked"
        );
    }
}
