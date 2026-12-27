//! Durable per-workspace session tab persistence.
//!
//! Tabs are stored in a small JSON file keyed by canonicalized workspace path so
//! relaunching the TUI in the same directory restores the user's open tabs until
//! they explicitly close them. Missing or corrupt files fall back to defaults.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Serializable representation of a workspace entity tab target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PersistedEntity {
    Session { id: String },
    Agent { id: String },
    Bot { id: String },
    Hive { id: String },
}

impl PersistedEntity {
    pub fn session_id(&self) -> String {
        match self {
            Self::Session { id } | Self::Agent { id } => id.clone(),
            Self::Bot { id } => format!("bot-chat-{id}"),
            Self::Hive { id } => format!("hive-chat-{id}"),
        }
    }
}

/// One persisted tab entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedTab {
    pub session_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<PersistedEntity>,
}

/// Persisted tab state for one workspace directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedCwdState {
    #[serde(default)]
    pub tabs: Vec<PersistedTab>,
    #[serde(default)]
    pub active_session_id: Option<String>,
}

/// Whole tabs file: a map from workspace directory key to its tab state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PersistedTabsFile(pub BTreeMap<String, PersistedCwdState>);

/// Normalize a workspace path for use as a persistence key.
pub fn cwd_key(cwd: &Path) -> String {
    let normalized = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    normalized.to_string_lossy().into_owned()
}

/// Candidate keys for a workspace path, preferring the canonical form but also
/// accepting the raw path string for files written before canonicalization.
fn cwd_keys(cwd: &Path) -> Vec<String> {
    let canonical = cwd_key(cwd);
    let raw = cwd.to_string_lossy().into_owned();
    if raw == canonical {
        vec![canonical]
    } else {
        vec![canonical, raw]
    }
}

fn read_file(path: &Path) -> PersistedTabsFile {
    let Ok(raw) = fs::read_to_string(path) else {
        return PersistedTabsFile::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Load persisted tab state for `cwd`, returning `None` if missing or invalid.
pub fn load_for_cwd(path: &Path, cwd: &Path) -> Option<PersistedCwdState> {
    let file = read_file(path);
    for key in cwd_keys(cwd) {
        if let Some(state) = file.0.get(&key) {
            return Some(state.clone());
        }
    }
    None
}

/// Persist tab state for `cwd`, preserving entries for other workspaces.
///
/// Writes through a temporary sibling file and renames it into place so a crash
/// cannot leave a partially-written tabs file behind.
pub fn save_for_cwd(path: &Path, cwd: &Path, state: &PersistedCwdState) -> io::Result<()> {
    let mut file = read_file(path);
    file.0.insert(cwd_key(cwd), state.clone());

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let json = serde_json::to_vec_pretty(&file)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let temp_path = temp_sibling(path);
    if let Err(err) = write_temp(&temp_path, &json).and_then(|()| fs::rename(&temp_path, path)) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    Ok(())
}

fn temp_sibling(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("tui-tabs.json");
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp_name = format!(".{file_name}.{pid}.{nanos}.tmp");
    path.with_file_name(temp_name)
}

fn write_temp(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::write(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_tabs() -> PersistedCwdState {
        PersistedCwdState {
            tabs: vec![
                PersistedTab {
                    session_id: "ses-one".into(),
                    title: "First task".into(),
                    entity: Some(PersistedEntity::Session {
                        id: "ses-one".into(),
                    }),
                },
                PersistedTab {
                    session_id: "bot-chat-review".into(),
                    title: "Review bot".into(),
                    entity: Some(PersistedEntity::Bot {
                        id: "review".into(),
                    }),
                },
            ],
            active_session_id: Some("bot-chat-review".into()),
        }
    }

    #[test]
    fn save_then_load_roundtrips_per_cwd() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("tui-tabs.json");
        let cwd_a = dir.path().join("workspace-a");
        let cwd_b = dir.path().join("workspace-b");
        fs::create_dir_all(&cwd_a).unwrap();
        fs::create_dir_all(&cwd_b).unwrap();

        let state_a = sample_tabs();
        let state_b = PersistedCwdState {
            tabs: vec![PersistedTab {
                session_id: "ses-b".into(),
                title: "Workspace B".into(),
                entity: None,
            }],
            active_session_id: Some("ses-b".into()),
        };

        save_for_cwd(&store, &cwd_a, &state_a).unwrap();
        save_for_cwd(&store, &cwd_b, &state_b).unwrap();

        assert_eq!(load_for_cwd(&store, &cwd_a), Some(state_a));
        assert_eq!(load_for_cwd(&store, &cwd_b), Some(state_b));
        // Saving B must not clobber A.
        let raw: PersistedTabsFile =
            serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(raw.0.len(), 2);
    }

    #[test]
    fn missing_or_corrupt_file_falls_back_to_none() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("missing.json");
        let cwd = dir.path();
        assert_eq!(load_for_cwd(&store, cwd), None);

        fs::write(&store, b"{not valid json").unwrap();
        assert_eq!(load_for_cwd(&store, cwd), None);
        assert_eq!(load_for_cwd(&store, &dir.path().join("other")), None);
    }

    #[test]
    fn save_replaces_existing_cwd_entry_and_leaves_no_temp_files() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("nested").join("tui-tabs.json");
        let cwd = dir.path();
        let first = sample_tabs();
        save_for_cwd(&store, cwd, &first).unwrap();

        let second = PersistedCwdState {
            tabs: vec![PersistedTab {
                session_id: "ses-two".into(),
                title: "Second".into(),
                entity: None,
            }],
            active_session_id: Some("ses-two".into()),
        };
        save_for_cwd(&store, cwd, &second).unwrap();
        assert_eq!(load_for_cwd(&store, cwd), Some(second));

        let leftovers: Vec<_> = fs::read_dir(store.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }
}
