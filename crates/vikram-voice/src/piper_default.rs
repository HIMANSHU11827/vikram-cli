//! Default companion Piper voice: vishalrao8/piper-jarvis-high (MIT), downloaded on demand
//! into `<vikram home>/models/piper/` the first time voice is needed.

use crate::VoiceError;
use crate::asr::models_dir;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_PIPER_VOICE_FILE: &str = "en_GB-jarvis-high.onnx";
pub const DEFAULT_PIPER_VOICE_CONFIG_FILE: &str = "en_GB-jarvis-high.onnx.json";
pub const DEFAULT_PIPER_VOICE_URL: &str =
    "https://huggingface.co/vishalrao8/piper-jarvis-high/resolve/main/en_GB-jarvis-high.onnx";
pub const DEFAULT_PIPER_VOICE_CONFIG_URL: &str =
    "https://huggingface.co/vishalrao8/piper-jarvis-high/resolve/main/en_GB-jarvis-high.onnx.json";

const MIN_MODEL_BYTES: u64 = 1_000_000;
const MIN_CONFIG_BYTES: u64 = 1_000;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct DefaultVoiceDownload {
    pub path: PathBuf,
    pub config_path: PathBuf,
    pub downloaded: bool,
    pub bytes: u64,
}

/// Where the default JARVIS Piper voice lives under the Vikram models directory.
pub fn default_piper_voice_path() -> PathBuf {
    models_dir().join("piper").join(DEFAULT_PIPER_VOICE_FILE)
}

/// Ensure the default JARVIS Piper voice + sidecar JSON are on disk, downloading them from
/// Hugging Face when missing or incomplete. Returns the model path and whether a download ran.
pub fn ensure_default_piper_voice() -> Result<DefaultVoiceDownload, VoiceError> {
    let dir = models_dir().join("piper");
    let path = dir.join(DEFAULT_PIPER_VOICE_FILE);
    let config_path = dir.join(DEFAULT_PIPER_VOICE_CONFIG_FILE);
    fs::create_dir_all(&dir).map_err(|err| {
        VoiceError::Helper(format!(
            "create piper voice directory {}: {err}",
            dir.display()
        ))
    })?;

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = agent.into();

    let mut downloaded = false;
    if !valid_file(&path, MIN_MODEL_BYTES) {
        download_file(&agent, DEFAULT_PIPER_VOICE_URL, &path, MIN_MODEL_BYTES)?;
        downloaded = true;
    }
    if !valid_file(&config_path, MIN_CONFIG_BYTES) {
        download_file(
            &agent,
            DEFAULT_PIPER_VOICE_CONFIG_URL,
            &config_path,
            MIN_CONFIG_BYTES,
        )?;
        downloaded = true;
    }
    let bytes = fs::metadata(&path)
        .map_err(|err| VoiceError::Helper(format!("stat {}: {err}", path.display())))?
        .len();
    Ok(DefaultVoiceDownload {
        path,
        config_path,
        downloaded,
        bytes,
    })
}

fn valid_file(path: &Path, min_bytes: u64) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() >= min_bytes)
        .unwrap_or(false)
}

fn download_file(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    min_bytes: u64,
) -> Result<(), VoiceError> {
    let mut response = agent
        .get(url)
        .call()
        .map_err(|err| VoiceError::Helper(format!("download {}: {err}", dest.display())))?;
    let status = response.status();
    if !status.is_success() {
        return Err(VoiceError::Helper(format!(
            "download {}: HTTP {}",
            dest.display(),
            status.as_u16()
        )));
    }
    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("voice");
    let tmp = dest.with_file_name(format!(".{file_name}.download"));
    let write_result = (|| -> io::Result<u64> {
        let mut reader = response.body_mut().as_reader();
        let mut file = fs::File::create(&tmp)?;
        let bytes = io::copy(&mut reader, &mut file)?;
        file.sync_all()?;
        Ok(bytes)
    })();
    let bytes = match write_result {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(VoiceError::Helper(format!(
                "write {}: {err}",
                tmp.display()
            )));
        }
    };
    if bytes < min_bytes {
        let _ = fs::remove_file(&tmp);
        return Err(VoiceError::Helper(format!(
            "download {}: incomplete ({bytes} bytes)",
            dest.display()
        )));
    }
    fs::rename(&tmp, dest).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        VoiceError::Helper(format!("install {}: {err}", dest.display()))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_voice_path_uses_models_piper_dir() {
        let path = default_piper_voice_path();
        assert!(path.ends_with(DEFAULT_PIPER_VOICE_FILE));
        assert_eq!(
            path.parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("piper")
        );
    }

    #[test]
    fn valid_file_checks_size_and_existence() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("voice.onnx");
        assert!(!valid_file(&path, 10));
        fs::write(&path, b"short").unwrap();
        assert!(!valid_file(&path, 10));
        fs::write(&path, b"long enough").unwrap();
        assert!(valid_file(&path, 10));
    }
}
