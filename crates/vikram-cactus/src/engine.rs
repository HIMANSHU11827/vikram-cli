use std::path::{Path, PathBuf};

use crate::DEFAULT_ENGINE_NAME;
use crate::cactus::ENGINE_VERSION;

/// Points at the engine binary when it is not on `PATH`.
pub const ENGINE_ENV: &str = "CACTUS_BIN";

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
