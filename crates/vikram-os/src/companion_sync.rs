//! Folder-based tombstone memory & commitment sync ported from Roamies `sync.mjs`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const SYNC_SUBDIR: &str = "Vikram Sync";
pub const TOMB_DAYS_MS: u64 = 60 * 24 * 3600 * 1000;
const SKEW_MS: u64 = 24 * 3600 * 1000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncEntry {
    pub id: String,
    pub text: String,
    pub status: String,
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncEnvelope {
    pub v: SyncEntry,
    pub at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceSyncFile {
    pub version: u32,
    pub device: String,
    #[serde(default)]
    pub items: BTreeMap<String, SyncEnvelope>,
    #[serde(default)]
    pub tombs: BTreeMap<String, u64>,
}

pub fn merge_sync_files(
    local: &mut DeviceSyncFile,
    remotes: &[DeviceSyncFile],
    now_ms: u64,
) -> (usize, usize) {
    let mut added_or_updated = 0usize;
    let mut deleted = 0usize;
    let cutoff = now_ms.saturating_sub(TOMB_DAYS_MS);
    local.tombs.retain(|_, &mut ts| ts >= cutoff);

    for remote in remotes {
        if remote.version != 1 {
            continue;
        }
        for (key, &tomb_at) in &remote.tombs {
            if tomb_at > now_ms + SKEW_MS {
                continue;
            }
            let local_tomb = local.tombs.get(key).copied().unwrap_or(0);
            if tomb_at > local_tomb {
                local.tombs.insert(key.clone(), tomb_at);
            }
            if let Some(existing) = local.items.get(key) {
                if tomb_at >= existing.at {
                    local.items.remove(key);
                    deleted += 1;
                }
            }
        }
        for (key, env) in &remote.items {
            if env.at > now_ms + SKEW_MS || env.v.text.trim().is_empty() {
                continue;
            }
            let tomb_at = local.tombs.get(key).copied().unwrap_or(0);
            if tomb_at >= env.at {
                continue;
            }
            let replace = local
                .items
                .get(key)
                .is_none_or(|cur| env.at > cur.at);
            if replace {
                local.items.insert(key.clone(), env.clone());
                added_or_updated += 1;
            }
        }
    }
    (added_or_updated, deleted)
}

pub fn sync_folder(folder: &Path, device_id: &str, local: &mut DeviceSyncFile, now_ms: u64) -> Result<(usize, usize), String> {
    let dir = folder.join(SYNC_SUBDIR);
    fs::create_dir_all(&dir).map_err(|e| format!("create sync dir failed: {e}"))?;
    let mut remotes = Vec::new();
    let entries = fs::read_dir(&dir).map_err(|e| format!("read sync dir failed: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || name == format!("{device_id}.json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<DeviceSyncFile>(&raw) {
                remotes.push(parsed);
            }
        }
    }
    let stats = merge_sync_files(local, &remotes, now_ms);
    local.version = 1;
    local.device = device_id.to_owned();
    let out_path = dir.join(format!("{device_id}.json"));
    let json = serde_json::to_string_pretty(local).map_err(|e| e.to_string())?;
    fs::write(&out_path, json).map_err(|e| format!("write sync file failed: {e}"))?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_newest_item_and_respects_tombstone() {
        let mut local = DeviceSyncFile {
            version: 1,
            device: "dev-a".into(),
            items: BTreeMap::from([(
                "c:1".into(),
                SyncEnvelope {
                    v: SyncEntry {
                        id: "1".into(),
                        text: "Old".into(),
                        status: "open".into(),
                        created_at: 100,
                        updated_at: 100,
                    },
                    at: 100,
                },
            )]),
            tombs: BTreeMap::new(),
        };
        let remote = DeviceSyncFile {
            version: 1,
            device: "dev-b".into(),
            items: BTreeMap::from([(
                "c:1".into(),
                SyncEnvelope {
                    v: SyncEntry {
                        id: "1".into(),
                        text: "Updated".into(),
                        status: "done".into(),
                        created_at: 100,
                        updated_at: 200,
                    },
                    at: 200,
                },
            )]),
            tombs: BTreeMap::new(),
        };
        let (up, del) = merge_sync_files(&mut local, &[remote], 300);
        assert_eq!((up, del), (1, 0));
        assert_eq!(local.items["c:1"].v.text, "Updated");

        let remote_del = DeviceSyncFile {
            version: 1,
            device: "dev-b".into(),
            items: BTreeMap::new(),
            tombs: BTreeMap::from([("c:1".into(), 250)]),
        };
        let (up2, del2) = merge_sync_files(&mut local, &[remote_del], 300);
        assert_eq!((up2, del2), (0, 1));
        assert!(!local.items.contains_key("c:1"));
    }
}
