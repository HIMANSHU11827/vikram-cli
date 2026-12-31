//! Companion daily habits ported from Roamies (`sidecar/brief.mjs`, `sidecar/focus.mjs`, `sidecar/jobs.mjs`):
//! - **Morning Briefing**: 4:00 AM local day rollover tracking so the first voice/companion turn
//!   of the day summarizes today's commitments/reminders.
//! - **Focus Mode**: timed focus session with distraction-window detection.
//! - **Scheduled Jobs**: persistent recurring companion jobs stored in `~/.vikram/companion/jobs.json`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use vikram_providers::vikram_home_dir;

/// A timed focus block (`start_focus` / `stop_focus`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusSession {
    pub goal: String,
    pub started_ms: u64,
    pub ends_ms: u64,
}

impl FocusSession {
    pub fn start(goal: impl Into<String>, minutes: u64, now_ms: u64) -> Self {
        let clamped = minutes.clamp(5, 240);
        Self {
            goal: goal.into(),
            started_ms: now_ms,
            ends_ms: now_ms.saturating_add(clamped * 60_000),
        }
    }

    pub fn is_active(&self, now_ms: u64) -> bool {
        now_ms < self.ends_ms
    }

    pub fn remaining_mins(&self, now_ms: u64) -> u64 {
        self.ends_ms.saturating_sub(now_ms).div_ceil(60_000)
    }
}

/// Returns a distraction nudge if the frontmost app/title looks off-task during focus.
pub fn is_distracting_window(app: &str, title: &str) -> bool {
    let hay = format!(
        "{} {}",
        app.to_ascii_lowercase(),
        title.to_ascii_lowercase()
    );
    [
        "youtube",
        "twitch",
        "reddit",
        "twitter",
        "x.com",
        "instagram",
        "tiktok",
        "netflix",
        "steam",
        "discord",
    ]
    .iter()
    .any(|kw| hay.contains(kw))
}

/// Computes the Roamies "briefing day key" (`YYYY-MM-DD`-style day index) with a 4:00 AM rollover
/// so late-night sessions before 4 AM count as the previous day.
pub fn briefing_day_index(unix_secs: i64, tz_offset_secs: i64) -> i64 {
    let local_secs = unix_secs + tz_offset_secs - 4 * 3600;
    local_secs.div_euclid(86_400)
}

/// A recurring background job (`schedule_job` / `list_jobs`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledJob {
    pub id: String,
    pub prompt: String,
    pub cadence: String,
    pub enabled: bool,
    pub next_run_ms: u64,
    pub last_run_ms: Option<u64>,
}

pub fn jobs_file_path() -> PathBuf {
    vikram_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("companion")
        .join("jobs.json")
}

pub fn load_jobs(path: &Path) -> Vec<ScheduledJob> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<ScheduledJob>>(&s).ok())
        .unwrap_or_default()
}

pub fn save_jobs(path: &Path, jobs: &[ScheduledJob]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_string_pretty(jobs).map_err(|e| e.to_string())?;
    std::fs::write(path, body).map_err(|e| e.to_string())
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Returns a one-time morning briefing note on the first turn after 4:00 AM rollover.
pub fn take_morning_briefing(
    now_unix_secs: i64,
    marker_path: &Path,
    open_reminders: &[String],
) -> Option<String> {
    let day = briefing_day_index(now_unix_secs, 0);
    let prev = std::fs::read_to_string(marker_path)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok());
    if prev == Some(day) {
        return None;
    }
    if let Some(parent) = marker_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(marker_path, day.to_string());
    if open_reminders.is_empty() {
        None
    } else {
        Some(format!(
            "(Morning briefing — open reminders today: {})",
            open_reminders.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn morning_briefing_rolls_over_at_4am() {
        // 03:30 UTC vs 04:30 UTC on the same calendar day
        let before_4am = 20_000 * 86_400 + 3 * 3600 + 1800;
        let after_4am = 20_000 * 86_400 + 4 * 3600 + 1800;
        assert_eq!(
            briefing_day_index(before_4am, 0) + 1,
            briefing_day_index(after_4am, 0)
        );
    }

    #[test]
    fn focus_and_jobs_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let job = ScheduledJob {
            id: "j1".into(),
            prompt: "Summarize tech news".into(),
            cadence: "daily 08:00".into(),
            enabled: true,
            next_run_ms: 1_000,
            last_run_ms: None,
        };
        save_jobs(&path, &[job.clone()]).unwrap();
        assert_eq!(load_jobs(&path), vec![job]);

        let focus = FocusSession::start("Ship Roamies port", 25, 10_000);
        assert!(focus.is_active(10_000));
        assert!(is_distracting_window("firefox", "YouTube - Watch"));
        assert!(!is_distracting_window("code", "vikram-cli"));

        let marker = dir.path().join("briefing_day");
        let note = take_morning_briefing(20_000 * 86_400 + 5 * 3600, &marker, &["Ship v2".into()]);
        assert!(note.is_some());
        assert!(
            take_morning_briefing(20_000 * 86_400 + 6 * 3600, &marker, &["Ship v2".into()])
                .is_none()
        );
    }
}
