//! Host-local access to Cactus local models
//! (see `docs/hermes-desktop-phase3.md` §8 Cactus local models, appended).
//!
//! Catalog: the three weights the `vikram-cactus` crate itself defines in
//! `ModelKind::ALL` (`crates/vikram-cactus/src/model.rs:19`) — `whistle`
//! (speech-to-text, `:10`), `mirage` (vision, `:12-13`) and `needle3`
//! (tool routing, `:14-15`). No catalog is invented here, and no exact
//! download sizes are claimed: the crate publishes only approximate sizes
//! in comments (16.9 MB for Whistle, `:10`) and per-model floors below
//! which a file is treated as a truncated download
//! (`min_plausible_bytes`, `:51-56`). So `size_bytes` is `None` until a
//! model is downloaded, then it is the on-disk file length.
//!
//! Download: there is no download function in `vikram-cactus`. The engine's
//! own downloader is the external `cactus` CLI — `cactus download <slug>` —
//! which is what the CLI voice setup runs
//! (`crates/vikram-cli/src/voice.rs:956-962`) and what the crate's missing-
//! model message names (`model.rs:155`). [`download_model`] locates that
//! binary the way `Engine::locate` does (`CACTUS_BIN`, then `PATH`;
//! `crates/vikram-cactus/src/engine.rs:7,109-142`) and runs it blocking, so
//! the bridge thread can call it. Weights are `.cact` archives the engine
//! loads from memory (`load_archive`,
//! `crates/vikram-cactus-sys/src/lib.rs:207`); there is no GGUF or
//! HuggingFace handling anywhere in `vikram-cactus` — GGUF hub models are
//! the separate wavo voice engine.
//!
//! Where weights live: `CACTUS_MODELS_DIR` when set
//! (`DEFAULT_DIR_ENV`, `model.rs:4`), else `~/.cache/cactus/models`
//! (`models_root`, `model.rs:94-98`) — the directory `cactus download`
//! writes and the directory both consumers search. That is deliberately
//! *not* `$VIKRAM_HOME/models`: that root holds wavo/Hub GGUF models
//! (`crates/vikram-voice/src/asr.rs:87-105`) and the Cactus consumers do
//! not search it for `.cact` files (Whistle searches the voice config's
//! `models_dir` first, but Mirage does not — below). A per-model env file
//! (`CACTUS_WHISTLE_WEIGHTS`, `CACTUS_MIRAGE_WEIGHTS`,
//! `CACTUS_NEEDLE_WEIGHTS`, `model.rs:31-36`) overrides the directory
//! search entirely, exactly as in `resolve_model` (`model.rs:108-121`).
//!
//! How a downloaded model is then USED — verified in source, and there is
//! no chat-provider config for Cactus: the runtime's `provider` field is
//! the backend kind `"openai"` or `"anthropic"` (`crates/vikram-runtime/
//! src/config.rs:18-21`) and the local-model presets are external servers
//! (Ollama, LM Studio, llama.cpp; `crates/vikram-runtime/src/providers.rs:
//! 132-145,313-315`). Nothing accepts `provider = "cactus"` or a model id
//! like `whistle`, and `base_url` has no Cactus meaning. Instead:
//!
//! - **Whistle (speech):** enabled by `$VIKRAM_HOME/voice.json` carrying
//!   `"cactus_enabled": true` and `"asr_engine": "cactus"` (`VoiceConfig`,
//!   `crates/vikram-voice/src/lib.rs:279-291`; the CLI writes exactly these
//!   after a successful download, `voice.rs:963-964`; set them with
//!   `vikram voice config set cactus_enabled true` and
//!   `vikram voice config set asr_engine cactus`). Whistle is resolved from
//!   the voice config's `models_dir`, then `CACTUS_MODELS_DIR`, then
//!   `~/.cache/cactus/models`, with `CACTUS_WHISTLE_WEIGHTS` overriding
//!   (`crates/vikram-voice/src/engines.rs:186-200`).
//! - **Mirage (vision):** the same `cactus_enabled` switch in
//!   `$VIKRAM_HOME/voice.json` gates the runtime's `computer.look` tool
//!   (`crates/vikram-runtime/src/computer.rs:780-810`), which resolves
//!   `CACTUS_MODELS_DIR` then `~/.cache/cactus/models`, with
//!   `CACTUS_MIRAGE_WEIGHTS` overriding (`computer.rs:820-839`).
//! - **Needle3 (tool routing):** no consumer in `vikram-runtime` or
//!   `vikram-voice` wires it today. It is usable only programmatically via
//!   `Cactus::open_router(weights, threads, system, tools_json)` and
//!   `route()` (`crates/vikram-cactus/src/cactus.rs:153,204`).
//!
//! In-process use additionally needs `libcactus`, found via
//! `CACTUS_LIB_PATH` or the engine cache
//! `~/.cache/cactus/engine/4.1.4/libcactus.so` (`vikram-cactus-sys`
//! `lib.rs:27-28,426-464`).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use vikram_cactus::{
    Availability, DEFAULT_DIR_ENV, ENGINE_ENV, Engine, ModelKind, models_root, resolve_model,
    weights_env,
};
use vikram_runtime::config::vikram_home;

/// One Cactus model for a settings list: `id` is the engine slug the
/// downloader takes (`whistle`, `mirage`, `needle3`), `name` is display
/// text built from the crate's own model descriptions, and `path` is set
/// only when the model resolves as downloaded. `size_bytes` is the
/// on-disk size once downloaded, `None` before that.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct LocalModelInfo {
    pub id: String,
    pub name: String,
    pub size_bytes: Option<u64>,
    pub downloaded: bool,
    pub path: Option<String>,
}

/// The primary directory weights are downloaded into and searched in:
/// `CACTUS_MODELS_DIR` when set and non-empty, else
/// `~/.cache/cactus/models`, else `$VIKRAM_HOME/models` when there is no
/// home directory to anchor the cache layout.
#[allow(dead_code)]
pub fn models_dir() -> PathBuf {
    models_dir_from(
        std::env::var_os(DEFAULT_DIR_ENV).as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn models_dir_from(env_dir: Option<&OsStr>, home: Option<&OsStr>) -> PathBuf {
    if let Some(dir) = env_dir.filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(root) = models_root(home.map(Path::new)) {
        return root;
    }
    vikram_home().join("models")
}

/// Every directory the Cactus consumers search, in order: the primary
/// [`models_dir`], then the engine cache root when the primary came from
/// `CACTUS_MODELS_DIR` (mirrors `computer.rs:820-825`).
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![models_dir()];
    if let Some(root) = models_root(std::env::var_os("HOME").map(PathBuf::from).as_deref())
        && !dirs.contains(&root)
    {
        dirs.push(root);
    }
    dirs
}

/// The three-model catalog with download state from [`models_dir`] (plus
/// the cache root, and any per-model `CACTUS_*_WEIGHTS` override file —
/// the same resolution the voice engine and `computer.look` apply).
#[allow(dead_code)]
pub fn list_models() -> Vec<LocalModelInfo> {
    let dirs = search_dirs();
    ModelKind::ALL
        .iter()
        .map(|kind| {
            let override_file = std::env::var_os(weights_env(*kind)).map(PathBuf::from);
            info_in(*kind, &dirs, override_file.as_deref())
        })
        .collect()
}

#[allow(dead_code)]
fn list_models_in(dir: &Path) -> Vec<LocalModelInfo> {
    ModelKind::ALL
        .iter()
        .map(|kind| info_in(*kind, &[dir.to_path_buf()], None))
        .collect()
}

/// Whether `id` (a slug from [`list_models`]) resolves to a downloaded,
/// plausible-sized weight file. Unknown ids and truncated downloads are
/// `false`, matching `resolve_model`.
#[allow(dead_code)]
pub fn is_downloaded(id: &str) -> bool {
    let Some(kind) = kind_for_id(id) else {
        return false;
    };
    let override_file = std::env::var_os(weights_env(kind)).map(PathBuf::from);
    resolved_path_in(kind, &search_dirs(), override_file.as_deref()).is_some()
}

#[allow(dead_code)]
fn is_downloaded_in(id: &str, dir: &Path) -> bool {
    kind_for_id(id).is_some_and(|kind| resolved_path_in(kind, &[dir.to_path_buf()], None).is_some())
}

/// Download one model by slug via the engine's own
/// `cactus download <slug>` and return the final weight-file path.
/// Blocking; call from the bridge thread. An already-downloaded model
/// returns its existing path without running the downloader again.
#[allow(dead_code)]
pub fn download_model(id: &str) -> Result<String, String> {
    let Some(kind) = kind_for_id(id) else {
        return Err(unknown_model_error(id));
    };
    let dirs = search_dirs();
    let override_file = std::env::var_os(weights_env(kind)).map(PathBuf::from);
    if let Some(path) = resolved_path_in(kind, &dirs, override_file.as_deref()) {
        return Ok(path.display().to_string());
    }
    let binary = locate_engine()?;
    download_model_with(id, &dirs, &binary)
}

fn download_model_with(id: &str, dirs: &[PathBuf], binary: &Path) -> Result<String, String> {
    let Some(kind) = kind_for_id(id) else {
        return Err(unknown_model_error(id));
    };
    if let Some(path) = resolved_path_in(kind, dirs, None) {
        return Ok(path.display().to_string());
    }
    let dir = dirs.first().cloned().unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let status = std::process::Command::new(binary)
        .args(["download", kind.slug()])
        .env(DEFAULT_DIR_ENV, &dir)
        .status()
        .map_err(|error| format!("cannot run {}: {error}", binary.display()))?;
    if !status.success() {
        return Err(format!(
            "`cactus download {}` failed with {status}; see its output above",
            kind.slug()
        ));
    }
    match resolve_model(kind, dirs, None) {
        Availability::Ready(file) => Ok(file.path.display().to_string()),
        Availability::Missing(reason) => Err(format!(
            "`cactus download {}` finished but {} was not found under {}: {reason}",
            kind.slug(),
            kind.file_name(),
            dir.display()
        )),
    }
}

fn locate_engine() -> Result<PathBuf, String> {
    let configured = std::env::var_os(ENGINE_ENV).map(PathBuf::from);
    let path_var = std::env::var("PATH").ok();
    Engine::locate(None, configured.as_deref(), path_var.as_deref(), &[])
        .map(|engine| engine.binary().to_path_buf())
        .map_err(|error| error.to_string())
}

fn info_in(kind: ModelKind, dirs: &[PathBuf], override_file: Option<&Path>) -> LocalModelInfo {
    match resolve_model(kind, dirs, override_file) {
        Availability::Ready(file) => LocalModelInfo {
            id: kind.slug().to_string(),
            name: name_for(kind).to_string(),
            size_bytes: std::fs::metadata(&file.path).ok().map(|meta| meta.len()),
            downloaded: true,
            path: Some(file.path.display().to_string()),
        },
        Availability::Missing(_) => LocalModelInfo {
            id: kind.slug().to_string(),
            name: name_for(kind).to_string(),
            size_bytes: None,
            downloaded: false,
            path: None,
        },
    }
}

fn resolved_path_in(
    kind: ModelKind,
    dirs: &[PathBuf],
    override_file: Option<&Path>,
) -> Option<PathBuf> {
    match resolve_model(kind, dirs, override_file) {
        Availability::Ready(file) => Some(file.path),
        Availability::Missing(_) => None,
    }
}

/// The slug match is trimmed and case-insensitive, like the voice config's
/// `asr_engine` parsing (`AsrEngineChoice::parse`).
fn kind_for_id(id: &str) -> Option<ModelKind> {
    let normalized = id.trim().to_ascii_lowercase();
    ModelKind::ALL
        .iter()
        .copied()
        .find(|kind| kind.slug() == normalized)
}

fn name_for(kind: ModelKind) -> &'static str {
    match kind {
        ModelKind::Whistle => "Cactus Whistle (speech-to-text)",
        ModelKind::Mirage => "Cactus Mirage (vision)",
        ModelKind::Needle3 => "Cactus Needle 3 (tool routing)",
    }
}

fn unknown_model_error(id: &str) -> String {
    format!(
        "unknown cactus model '{id}'\nvalid models: {}",
        ModelKind::ALL
            .iter()
            .map(|kind| kind.slug())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_model(dir: &Path, kind: ModelKind, bytes: u64) -> PathBuf {
        let path = dir.join(kind.file_name());
        std::fs::write(&path, vec![0u8; bytes as usize]).expect("write model");
        path
    }

    fn model<'a>(models: &'a [LocalModelInfo], id: &str) -> &'a LocalModelInfo {
        models
            .iter()
            .find(|info| info.id == id)
            .unwrap_or_else(|| panic!("model {id} listed"))
    }

    #[test]
    fn an_empty_dir_lists_the_whole_catalog_as_not_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let models = list_models_in(dir.path());
        let ids: Vec<&str> = models.iter().map(|info| info.id.as_str()).collect();
        assert_eq!(ids, ["whistle", "mirage", "needle3"], "{models:?}");
        assert!(models.iter().all(|info| !info.downloaded));
        assert!(models.iter().all(|info| info.path.is_none()));
        assert!(models.iter().all(|info| info.size_bytes.is_none()));
        assert!(model(&models, "whistle").name.starts_with("Cactus Whistle"));
        assert!(model(&models, "mirage").name.starts_with("Cactus Mirage"));
        assert!(
            model(&models, "needle3")
                .name
                .starts_with("Cactus Needle 3")
        );
    }

    #[test]
    fn a_seeded_model_reports_its_path_and_on_disk_size() {
        let dir = tempfile::tempdir().unwrap();
        let size = ModelKind::Whistle.min_plausible_bytes();
        let path = seed_model(dir.path(), ModelKind::Whistle, size);

        let models = list_models_in(dir.path());
        let whistle = model(&models, "whistle");
        assert!(whistle.downloaded);
        let expected_path = path.display().to_string();
        assert_eq!(whistle.path.as_deref(), Some(expected_path.as_str()));
        assert_eq!(whistle.size_bytes, Some(size));
        assert!(is_downloaded_in("whistle", dir.path()));
        assert!(is_downloaded_in(" Whistle ", dir.path()));
        assert!(!is_downloaded_in("mirage", dir.path()));
    }

    #[test]
    fn a_truncated_download_is_not_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        seed_model(dir.path(), ModelKind::Whistle, 4096);

        let models = list_models_in(dir.path());
        let whistle = model(&models, "whistle");
        assert!(!whistle.downloaded, "{whistle:?}");
        assert_eq!(whistle.path, None);
        assert_eq!(whistle.size_bytes, None);
        assert!(!is_downloaded_in("whistle", dir.path()));
    }

    #[test]
    fn an_unknown_id_is_never_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        seed_model(
            dir.path(),
            ModelKind::Mirage,
            ModelKind::Mirage.min_plausible_bytes(),
        );
        assert!(is_downloaded_in("mirage", dir.path()));
        assert!(!is_downloaded_in("gpt-4", dir.path()));
        assert!(!is_downloaded_in("", dir.path()));
    }

    #[test]
    fn the_explicit_override_wins_and_a_bad_override_blocks_the_search() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let override_path = seed_model(
            other.path(),
            ModelKind::Mirage,
            ModelKind::Mirage.min_plausible_bytes(),
        );

        let info = info_in(
            ModelKind::Mirage,
            &[dir.path().to_path_buf()],
            Some(&override_path),
        );
        assert!(info.downloaded);
        let expected_path = override_path.display().to_string();
        assert_eq!(info.path.as_deref(), Some(expected_path.as_str()));

        // resolve_model refuses to fall back to the directory search when
        // an override file is configured but absent (model.rs:113-121).
        seed_model(
            dir.path(),
            ModelKind::Mirage,
            ModelKind::Mirage.min_plausible_bytes(),
        );
        let absent = dir.path().join("nowhere.cact");
        let info = info_in(
            ModelKind::Mirage,
            &[dir.path().to_path_buf()],
            Some(&absent),
        );
        assert!(!info.downloaded, "{info:?}");
    }

    #[test]
    fn models_dir_prefers_the_env_dir_then_the_cache_root() {
        let env_dir = Path::new("/tmp/opencode/cactus-models");
        assert_eq!(
            models_dir_from(
                Some(env_dir.as_os_str()),
                Some(Path::new("/home/someone").as_os_str())
            ),
            env_dir.to_path_buf()
        );
        assert_eq!(
            models_dir_from(None, Some(Path::new("/home/someone").as_os_str())),
            PathBuf::from("/home/someone/.cache/cactus/models")
        );
        // Neither source: still a `models` directory, anchored wherever
        // vikram_home() resolves on this machine.
        let fallback = models_dir_from(None, None);
        assert_eq!(fallback.file_name().and_then(OsStr::to_str), Some("models"));
    }

    #[test]
    fn downloading_an_unknown_id_is_refused_before_any_command_runs() {
        let dir = tempfile::tempdir().unwrap();
        let err = download_model_with(
            "bogus",
            &[dir.path().to_path_buf()],
            Path::new("/nonexistent/cactus"),
        )
        .expect_err("no such model");
        assert!(err.contains("unknown cactus model 'bogus'"), "{err}");
        assert!(err.contains("whistle"), "{err}");
        assert!(err.contains("needle3"), "{err}");
        assert!(!dir.path().join("bogus.cact").exists());
    }

    #[test]
    fn an_already_downloaded_model_returns_its_path_without_the_downloader() {
        let dir = tempfile::tempdir().unwrap();
        let path = seed_model(
            dir.path(),
            ModelKind::Whistle,
            ModelKind::Whistle.min_plausible_bytes(),
        );
        let got = download_model_with(
            "whistle",
            &[dir.path().to_path_buf()],
            Path::new("/nonexistent/cactus"),
        )
        .expect("already there");
        assert_eq!(got, path.display().to_string());
    }

    #[test]
    fn a_missing_downloader_binary_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-cactus-here");
        let err = download_model_with("whistle", &[dir.path().to_path_buf()], &missing)
            .expect_err("nothing to run");
        assert!(err.contains("cannot run"), "{err}");
        assert!(err.contains("no-cactus-here"), "{err}");
    }

    #[cfg(unix)]
    fn fake_cactus(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("cactus");
        std::fs::write(&path, body).expect("write fake cactus");
        let mut perms = std::fs::metadata(&path).expect("stat").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    /// 16,000,000 bytes clears every model's `min_plausible_bytes` floor.
    #[cfg(unix)]
    const SEEDED_BYTES: u64 = 16_000_000;

    #[cfg(unix)]
    #[test]
    fn download_runs_the_engine_downloader_into_the_models_dir() {
        let bin = tempfile::tempdir().unwrap();
        let models = tempfile::tempdir().unwrap();
        let fake = fake_cactus(
            bin.path(),
            "#!/bin/sh\nhead -c 16000000 /dev/zero > \"$CACTUS_MODELS_DIR/$2.cact\"\n",
        );

        let got = download_model_with("whistle", &[models.path().to_path_buf()], &fake)
            .expect("fake downloader seeds the file");
        let expected = models.path().join("whistle.cact");
        assert_eq!(got, expected.display().to_string());
        assert!(is_downloaded_in("whistle", models.path()));
        assert_eq!(
            model(&list_models_in(models.path()), "whistle").size_bytes,
            Some(SEEDED_BYTES)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_engine_download_is_reported_with_its_slug() {
        let bin = tempfile::tempdir().unwrap();
        let models = tempfile::tempdir().unwrap();
        let fake = fake_cactus(bin.path(), "#!/bin/sh\nexit 3\n");

        let err = download_model_with("mirage", &[models.path().to_path_buf()], &fake)
            .expect_err("exit 3 is a failed download");
        assert!(err.contains("`cactus download mirage` failed"), "{err}");
    }
}
