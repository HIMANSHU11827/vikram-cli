//! The desktop's companion surface: the `vikram companion` child process this
//! app owns, the placement the operator last saved, and whether voice can
//! actually run on this machine.
//!
//! `vikram companion` hosts the sphere in its own process, attaches to the
//! live hub (which this desktop writes), and brings its own speaker and ears.
//! The desktop therefore starts it as a child, remembers the pid it spawned,
//! and never touches a sphere somebody else started: the overlay's pid record
//! ([`sphere_running_elsewhere`]) names that one honestly instead.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use vikram_runtime::config::{CompanionForm, CompanionMode, Config};

/// The CLI's executable name, runnable from its own directory or from `PATH`.
#[cfg(windows)]
const CLI_NAME: &str = "vikram.exe";
#[cfg(not(windows))]
const CLI_NAME: &str = "vikram";

/// Where the CLI was found, in the order a desktop install puts it: the
/// environment override, the directory beside this binary, then `PATH`.
///
/// The error names every place that was tried, because "vikram not found"
/// alone leaves the operator guessing which of three installs is missing.
pub fn cli_binary() -> Result<PathBuf, String> {
    let env = std::env::var_os("VIKRAM_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let current_exe = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    resolve_cli(env.as_deref(), current_exe.as_deref(), path_var.as_deref())
}

fn resolve_cli(
    env: Option<&Path>,
    current_exe: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, String> {
    if let Some(candidate) = env.filter(|path| is_executable_file(path)) {
        return Ok(candidate.to_path_buf());
    }
    if let Some(exe) = current_exe {
        let directory = exe.parent().unwrap_or_else(|| Path::new("."));
        let candidate = directory.join(CLI_NAME);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    if let Some(paths) = path_var {
        for directory in std::env::split_paths(paths) {
            let candidate = directory.join(CLI_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    let env_note = match env {
        Some(path) => format!("VIKRAM_BIN={}", path.display()),
        None => "VIKRAM_BIN is unset".to_owned(),
    };
    let beside_note = match current_exe {
        Some(exe) => {
            let directory = exe.parent().unwrap_or_else(|| Path::new("."));
            format!(
                "{} beside this program ({})",
                directory.join(CLI_NAME).display(),
                exe.display()
            )
        }
        None => "the directory beside this program (current_exe failed)".to_owned(),
    };
    let path_note = match path_var {
        Some(paths) => format!("PATH={}", paths.to_string_lossy()),
        None => "PATH is unset".to_owned(),
    };
    Err(format!(
        "cannot find the vikram CLI: {env_note}; {beside_note}; {path_note}"
    ))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The argv after the program name for one companion run. Pure, so the
/// command line a click produces can be asserted without a screen.
pub fn args_for(mode: CompanionMode, form: CompanionForm, small: bool) -> Vec<String> {
    let mut args = vec![
        "companion".to_owned(),
        "--mode".to_owned(),
        mode.as_str().to_owned(),
        "--form".to_owned(),
        form.as_str().to_owned(),
    ];
    if small {
        args.push("--small".to_owned());
    }
    args
}

/// One `vikram companion` child this app started.
///
/// The sphere lives inside the CLI process, so killing and reaping that
/// process takes the surface down with it. The pid is always the one `spawn`
/// returned: no signal here can reach a sphere this app did not start.
pub struct CompanionProcess {
    child: Child,
    mode: CompanionMode,
    form: CompanionForm,
    small: bool,
}

impl CompanionProcess {
    /// Spawn the CLI with the choices, refusing an off placement.
    ///
    /// A child that exits within 250 ms never drew a surface (no Wayland
    /// socket, no seat, a typo'd flag): that is an honest error, not a
    /// running companion.
    pub fn start(mode: CompanionMode, form: CompanionForm, small: bool) -> Result<Self, String> {
        if !mode.is_on() {
            return Err("the companion is off; choose docked or cursor to start one".to_owned());
        }
        let binary = cli_binary()?;
        let mut child = Command::new(&binary)
            .args(args_for(mode, form, small))
            // Nothing drains these pipes on the desktop side; a pipe the child
            // fills would eventually block it.
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start {}: {error}", binary.display()))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while std::time::Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "{} exited at once ({status}), so nothing was started",
                        binary.display()
                    ));
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                Err(_) => break,
            }
        }
        Ok(Self {
            child,
            mode,
            form,
            small,
        })
    }

    /// Stop this child and reap it. Consuming, so a stopped process cannot be
    /// asked to stop twice.
    pub fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Whether the child is still alive, reaping it when it is not.
    pub fn running(&mut self) -> bool {
        self.child.try_wait().is_ok_and(|status| status.is_none())
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn mode(&self) -> CompanionMode {
        self.mode
    }

    pub fn form(&self) -> CompanionForm {
        self.form
    }

    pub fn small(&self) -> bool {
        self.small
    }
}

/// The live sphere whose pid the overlay recorded, when it is not this
/// process. That includes a `vikram companion` a terminal started, which is
/// exactly the sibling the desktop must not replace.
pub fn sphere_running_elsewhere() -> Option<u32> {
    vikram_companion_overlay::instance::read()
        .filter(|pid| vikram_companion_overlay::instance::live(*pid))
}

/// The companion choices as the desktop saves them in `config.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedCompanion {
    pub mode: CompanionMode,
    pub form: CompanionForm,
    pub small: bool,
}

impl Default for SavedCompanion {
    fn default() -> Self {
        Self {
            mode: CompanionMode::Off,
            form: CompanionForm::Sphere,
            small: false,
        }
    }
}

impl From<Config> for SavedCompanion {
    fn from(config: Config) -> Self {
        Self {
            mode: config.companion,
            form: config.companion_form,
            small: config.companion_small,
        }
    }
}

/// The saved placement, form and size. A missing `config.json` means the
/// defaults; every other read error is reported, not guessed around.
pub fn load_saved() -> Result<SavedCompanion, String> {
    Config::load()
        .map(SavedCompanion::from)
        .map_err(|error| error.to_string())
}

/// Save the placement, form and size, leaving every other config key alone.
pub fn save_saved(mode: CompanionMode, form: CompanionForm, small: bool) -> Result<(), String> {
    let mut config = Config::load().map_err(|error| error.to_string())?;
    config.companion = mode;
    config.companion_form = form;
    config.companion_small = small;
    config.save().map_err(|error| error.to_string())
}

#[cfg(test)]
fn load_saved_at(path: &Path) -> Result<SavedCompanion, String> {
    read_config_at(path).map(SavedCompanion::from)
}

#[cfg(test)]
fn save_saved_at(
    path: &Path,
    mode: CompanionMode,
    form: CompanionForm,
    small: bool,
) -> Result<(), String> {
    let mut config = read_config_at(path)?;
    config.companion = mode;
    config.companion_form = form;
    config.companion_small = small;
    let body = serde_json::to_string_pretty(&config).map_err(|error| error.to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    std::fs::write(path, body).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

#[cfg(test)]
fn read_config_at(path: &Path) -> Result<Config, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("{} is not a valid config: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

/// What the companion's voice needs, in the terms `voice.json` speaks.
///
/// `None` means the piece is ready; `Some` is the honest reason it is not,
/// carrying the command that fixes it where one is known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceReadiness {
    pub enabled: bool,
    pub asr_ready: Option<String>,
    pub tts_ready: Option<String>,
}

/// Read `$VIKRAM_HOME/voice.json` as plain JSON. The desktop deliberately does
/// not link `vikram-voice` for this: it needs presence, not a runtime.
pub fn voice_readiness() -> VoiceReadiness {
    let path = vikram_runtime::config::vikram_home().join("voice.json");
    voice_readiness_at(&path, std::env::var_os("PATH").as_deref())
}

fn voice_readiness_at(path: &Path, path_var: Option<&std::ffi::OsStr>) -> VoiceReadiness {
    let value: serde_json::Value = match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                return unreadable(format!("{} is not valid JSON: {error}", path.display()));
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Object(serde_json::Map::new())
        }
        Err(error) => {
            return unreadable(format!("cannot read {}: {error}", path.display()));
        }
    };
    let enabled = value
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let asr_model = value
        .get("asr_model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim();
    let tts_helper = value
        .get("tts_helper")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("piper")
        .trim();
    VoiceReadiness {
        enabled,
        asr_ready: asr_note(asr_model),
        tts_ready: tts_note(tts_helper, path_var),
    }
}

fn unreadable(note: String) -> VoiceReadiness {
    VoiceReadiness {
        enabled: false,
        asr_ready: Some(note.clone()),
        tts_ready: Some(note),
    }
}

fn asr_note(model: &str) -> Option<String> {
    if model.is_empty() {
        return Some("no model set — run `vikram voice setup`".to_owned());
    }
    let path = Path::new(model);
    (!path.is_file()).then(|| {
        format!(
            "{} does not exist — run `vikram voice setup`",
            path.display()
        )
    })
}

fn tts_note(helper: &str, path_var: Option<&std::ffi::OsStr>) -> Option<String> {
    if helper.is_empty() {
        return Some("no tts helper set".to_owned());
    }
    if helper_available(helper, path_var) {
        None
    } else {
        Some(format!("tts helper `{helper}` not found on PATH"))
    }
}

fn helper_available(helper: &str, path_var: Option<&std::ffi::OsStr>) -> bool {
    let path = Path::new(helper);
    if path.is_absolute() || path.components().count() > 1 {
        return is_executable_file(path);
    }
    path_var.is_some_and(|paths| {
        std::env::split_paths(paths).any(|directory| is_executable_file(&directory.join(helper)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temp dir")
    }

    fn touch_executable(path: &Path) {
        std::fs::write(path, b"#!/bin/sh\n").expect("the fake binary is written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("the fake binary is executable");
        }
    }

    #[test]
    fn args_name_the_companion_and_its_choices() {
        assert_eq!(
            args_for(CompanionMode::Docked, CompanionForm::Sphere, false),
            vec!["companion", "--mode", "docked", "--form", "sphere"]
        );
        assert_eq!(
            args_for(CompanionMode::Cursor, CompanionForm::Cursor, true),
            vec![
                "companion",
                "--mode",
                "cursor",
                "--form",
                "cursor",
                "--small"
            ]
        );
    }

    #[test]
    fn the_environment_override_wins_when_it_is_executable() {
        let dir = tempdir();
        let env = dir.path().join("vikram-env");
        touch_executable(&env);
        let beside = dir.path().join("bin");
        std::fs::create_dir_all(&beside).unwrap();
        touch_executable(&beside.join(CLI_NAME));

        let resolved = resolve_cli(Some(&env), Some(&beside.join("vikram-desktop")), None).unwrap();
        assert_eq!(resolved, env);
    }

    #[test]
    fn the_binary_beside_this_program_is_the_fallback() {
        let dir = tempdir();
        let beside = dir.path().join("bin");
        std::fs::create_dir_all(&beside).unwrap();
        let binary = beside.join(CLI_NAME);
        touch_executable(&binary);

        let resolved =
            resolve_cli(None, Some(&beside.join("vikram-desktop")), None).expect("beside works");
        assert_eq!(resolved, binary);
    }

    #[test]
    fn path_is_scanned_last() {
        let dir = tempdir();
        let bin = dir.path().join("path-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join(CLI_NAME);
        touch_executable(&binary);
        let path_var = std::env::join_paths([&bin]).unwrap();

        let resolved = resolve_cli(None, None, Some(path_var.as_os_str())).expect("PATH works");
        assert_eq!(resolved, binary);
    }

    #[test]
    fn a_missing_binary_names_all_three_places() {
        let dir = tempdir();
        let env = dir.path().join("missing-env");
        let beside = dir.path().join("bin");
        std::fs::create_dir_all(&beside).unwrap();
        let path_var = std::env::join_paths([dir.path().join("empty")]).unwrap();

        let error = resolve_cli(
            Some(&env),
            Some(&beside.join("vikram-desktop")),
            Some(path_var.as_os_str()),
        )
        .expect_err("nothing exists");
        assert!(error.contains("VIKRAM_BIN"), "{error}");
        assert!(error.contains(&env.display().to_string()), "{error}");
        assert!(error.contains(CLI_NAME), "{error}");
        assert!(error.contains("PATH"), "{error}");
        assert!(error.contains("beside this program"), "{error}");
    }

    #[test]
    fn saved_choices_round_trip_at_a_temp_path_and_keep_other_keys() {
        let dir = tempdir();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"model":"kept"}"#).unwrap();

        assert_eq!(
            load_saved_at(&path).unwrap(),
            SavedCompanion {
                mode: CompanionMode::Off,
                form: CompanionForm::Sphere,
                small: false,
            }
        );

        save_saved_at(&path, CompanionMode::Cursor, CompanionForm::Cursor, true).unwrap();
        let saved = load_saved_at(&path).unwrap();
        assert_eq!(saved.mode, CompanionMode::Cursor);
        assert_eq!(saved.form, CompanionForm::Cursor);
        assert!(saved.small);

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.get("model"), Some(&serde_json::json!("kept")));
        assert_eq!(written.get("companion"), Some(&serde_json::json!("cursor")));
    }

    #[test]
    fn a_missing_config_file_is_the_defaults() {
        let dir = tempdir();
        let saved = load_saved_at(&dir.path().join("config.json")).unwrap();
        assert_eq!(saved, SavedCompanion::default());
    }

    #[test]
    fn voice_readiness_reports_missing_pieces_with_the_fix() {
        let dir = tempdir();
        let voice = dir.path().join("voice.json");
        std::fs::write(
            &voice,
            r#"{"enabled":true,"asr_model":"","tts_helper":"piper-not-installed"}"#,
        )
        .unwrap();

        let readiness = voice_readiness_at(&voice, None);
        assert!(readiness.enabled);
        assert_eq!(
            readiness.asr_ready.as_deref(),
            Some("no model set — run `vikram voice setup`")
        );
        assert_eq!(
            readiness.tts_ready.as_deref(),
            Some("tts helper `piper-not-installed` not found on PATH")
        );
    }

    #[test]
    fn voice_readiness_sees_a_model_and_a_helper_on_the_given_path() {
        let dir = tempdir();
        let model = dir.path().join("whistle.cact");
        std::fs::write(&model, b"model").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        touch_executable(&bin.join("piper"));
        let voice = dir.path().join("voice.json");
        std::fs::write(
            &voice,
            serde_json::json!({
                "enabled": true,
                "asr_model": model.display().to_string(),
                "tts_helper": "piper",
            })
            .to_string(),
        )
        .unwrap();
        let path_var = std::env::join_paths([&bin]).unwrap();

        let readiness = voice_readiness_at(&voice, Some(path_var.as_os_str()));
        assert!(readiness.enabled);
        assert_eq!(readiness.asr_ready, None);
        assert_eq!(readiness.tts_ready, None);
    }

    #[test]
    fn a_missing_voice_file_is_disabled_with_no_invented_readiness() {
        let dir = tempdir();
        let readiness = voice_readiness_at(&dir.path().join("voice.json"), None);
        assert!(!readiness.enabled);
        assert_eq!(
            readiness.asr_ready.as_deref(),
            Some("no model set — run `vikram voice setup`")
        );
    }
}
