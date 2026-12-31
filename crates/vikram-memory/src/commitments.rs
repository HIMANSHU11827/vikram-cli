use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitmentKind {
    Reminder,
    Commitment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitmentState {
    Open,
    Done,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepeatRule {
    None,
    Daily,
    Weekdays,
    EveryHours(u32),
    Days(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct Commitment {
    pub id: String,
    pub kind: CommitmentKind,
    pub text: String,
    pub due_at: i64,
    pub repeat: RepeatRule,
    pub state: CommitmentState,
}

/// Kernel-backed commitment store: each commitment is a scheduled awakeable with the
/// `commitment:` label prefix and the commitment as its payload, so it survives restarts and
/// rides the same WAL as every other kernel state. Mutations go through the kernel; the
/// in-memory mirror is a read cache. The trait is async (P1-C): persistence touches the
/// kernel's async store actor and must never block a runtime thread.
#[async_trait::async_trait]
pub trait CommitmentStore: Send + Sync {
    async fn add(&self, c: Commitment);
    async fn update(&self, c: Commitment);
    async fn get(&self, id: &str) -> Option<Commitment>;
    async fn list_open(&self) -> Vec<Commitment>;
    async fn take_due(&self, now_ms: i64) -> Vec<Commitment>;
    async fn clear_finished(&self);
}

/// Kernel-backed commitment store: each commitment is a scheduled awakeable with the
/// `commitment:` label prefix and the commitment as its payload, so it survives restarts and
/// rides the same WAL as every other kernel state. Mutations go through the kernel; the
/// in-memory mirror is a read cache.
pub struct KernelCommitmentStore {
    kernel: vikram_kernel::KernelStore,
    session_id: String,
    mirror: Mutex<Vec<Commitment>>,
    awakeable_ids: Mutex<HashMap<String, String>>,
}

impl KernelCommitmentStore {
    /// Build over a kernel store, hydrating the mirror from persisted commitments.
    pub async fn open(
        kernel: vikram_kernel::KernelStore,
        session_id: &str,
    ) -> Result<Self, vikram_kernel::KernelError> {
        let store = Self {
            kernel,
            session_id: session_id.to_owned(),
            mirror: Mutex::new(Vec::new()),
            awakeable_ids: Mutex::new(HashMap::new()),
        };
        store.reload().await?;
        Ok(store)
    }

    /// Persist one commitment as a scheduled `commitment:` awakeable.
    pub async fn add_commitment(&self, c: &Commitment) -> Result<(), vikram_kernel::KernelError> {
        self.persist_commitment_awakeable(c).await?;
        self.mirror
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(c.clone());
        Ok(())
    }

    /// Re-read every open commitment awakeable from the kernel into the mirror.
    pub async fn reload(&self) -> Result<(), vikram_kernel::KernelError> {
        let due = self
            .kernel
            .list_due_awakeables(i64::MAX as u64, Some(&self.session_id), Some("commitment:"))
            .await?;
        let mut mirror = self.mirror.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids = self.awakeable_ids.lock().unwrap_or_else(|e| e.into_inner());
        mirror.clear();
        ids.clear();
        for rec in due {
            if let Some(c) = commitment_from_record(&rec) {
                ids.insert(c.id.clone(), rec.id.clone());
                mirror.push(c);
            }
        }
        Ok(())
    }

    fn label(commitment_id: &str) -> String {
        format!("commitment:{commitment_id}")
    }

    async fn resolve_commitment_awakeable(
        &self,
        commitment_id: &str,
        state: CommitmentState,
    ) -> Result<(), vikram_kernel::KernelError> {
        let cached_id = self
            .awakeable_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(commitment_id);
        let payload = serde_json::json!({
            "state": match state {
                CommitmentState::Open => "open",
                CommitmentState::Done => "done",
                CommitmentState::Dropped => "dropped",
            }
        });
        let now = now_ms();
        if let Some(awk_id) = cached_id {
            self.kernel.resolve_awakeable(&awk_id, payload, now).await?;
            return Ok(());
        }
        let label = Self::label(commitment_id);
        let pending = self
            .kernel
            .list_due_awakeables(i64::MAX as u64, Some(&self.session_id), Some(&label))
            .await?;
        for rec in pending {
            if rec.label == label {
                self.kernel
                    .resolve_awakeable(&rec.id, payload.clone(), now)
                    .await?;
            }
        }
        Ok(())
    }

    async fn persist_commitment_awakeable(
        &self,
        c: &Commitment,
    ) -> Result<(), vikram_kernel::KernelError> {
        self.resolve_commitment_awakeable(&c.id, c.state).await?;
        if c.state == CommitmentState::Open {
            let awk_id = self
                .kernel
                .create_awakeable_with_payload(
                    &self.session_id,
                    &Self::label(&c.id),
                    now_ms(),
                    Some(commitment_payload(c)),
                    Some(c.due_at.max(0) as u64),
                )
                .await?;
            self.awakeable_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(c.id.clone(), awk_id);
        }
        Ok(())
    }
}

fn commitment_from_record(rec: &vikram_kernel::AwakeableRecord) -> Option<Commitment> {
    let id = rec.label.strip_prefix("commitment:")?.to_owned();
    let payload = rec.payload.as_ref()?.as_object()?;
    let kind = match payload.get("kind").and_then(|v| v.as_str()) {
        Some("reminder") => CommitmentKind::Reminder,
        _ => CommitmentKind::Commitment,
    };
    let repeat = match payload.get("repeat").and_then(|v| v.as_str()) {
        Some("daily") => RepeatRule::Daily,
        Some("weekdays") => RepeatRule::Weekdays,
        Some(other) if other.starts_with("every_hours:") => {
            RepeatRule::EveryHours(other.strip_prefix("every_hours:")?.parse().ok()?)
        }
        Some(other) if other.starts_with("days:") => {
            let days = other
                .strip_prefix("days:")?
                .split(',')
                .filter_map(|d| d.parse().ok())
                .collect();
            RepeatRule::Days(days)
        }
        _ => RepeatRule::None,
    };
    Some(Commitment {
        id,
        kind,
        text: payload.get("text")?.as_str()?.to_owned(),
        due_at: rec.due_ms? as i64,
        repeat,
        state: CommitmentState::Open,
    })
}

fn commitment_payload(c: &Commitment) -> serde_json::Value {
    let repeat = match &c.repeat {
        RepeatRule::None => "none".to_owned(),
        RepeatRule::Daily => "daily".to_owned(),
        RepeatRule::Weekdays => "weekdays".to_owned(),
        RepeatRule::EveryHours(h) => format!("every_hours:{h}"),
        RepeatRule::Days(days) => format!(
            "days:{}",
            days.iter().map(u8::to_string).collect::<Vec<_>>().join(",")
        ),
    };
    serde_json::json!({
        "text": c.text,
        "kind": match c.kind {
            CommitmentKind::Reminder => "reminder",
            CommitmentKind::Commitment => "commitment",
        },
        "repeat": repeat,
    })
}

fn repeat_to_repeat_ms(repeat: &RepeatRule) -> Option<i64> {
    match repeat {
        RepeatRule::None => None,
        RepeatRule::Daily => Some(86_400_000),
        RepeatRule::Weekdays => Some(86_400_000),
        RepeatRule::EveryHours(h) => Some(i64::from(*h) * 3_600_000),
        RepeatRule::Days(_) => Some(86_400_000),
    }
}

#[async_trait::async_trait]
impl CommitmentStore for KernelCommitmentStore {
    async fn add(&self, c: Commitment) {
        if let Err(err) = self.add_commitment(&c).await {
            tracing::warn!("kernel commitment add failed: {err}");
        }
    }
    async fn update(&self, c: Commitment) {
        if let Err(err) = self.persist_commitment_awakeable(&c).await {
            tracing::warn!("kernel commitment update failed: {err}");
        }
        let mut g = self.mirror.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = g.iter_mut().find(|x| x.id == c.id) {
            *slot = c;
        }
    }
    async fn get(&self, id: &str) -> Option<Commitment> {
        self.mirror
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|x| x.id == id)
            .cloned()
    }
    async fn list_open(&self) -> Vec<Commitment> {
        self.mirror
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|x| x.state == CommitmentState::Open)
            .cloned()
            .collect()
    }
    async fn take_due(&self, now_ms: i64) -> Vec<Commitment> {
        let (due, updated) = {
            let mut g = self.mirror.lock().unwrap_or_else(|e| e.into_inner());
            let due: Vec<Commitment> = g
                .iter()
                .filter(|c| c.state == CommitmentState::Open && c.due_at <= now_ms)
                .cloned()
                .collect();
            let mut updated = Vec::new();
            for c in g.iter_mut() {
                if c.state == CommitmentState::Open && c.due_at <= now_ms {
                    match repeat_to_repeat_ms(&c.repeat) {
                        Some(step) => c.due_at += step,
                        None => c.state = CommitmentState::Done,
                    }
                    updated.push(c.clone());
                }
            }
            (due, updated)
        };
        for c in &updated {
            if let Err(err) = self.persist_commitment_awakeable(c).await {
                tracing::warn!("kernel commitment take_due persist failed: {err}");
            }
        }
        due
    }
    async fn clear_finished(&self) {
        let finished: Vec<(String, CommitmentState)> = {
            let mut g = self.mirror.lock().unwrap_or_else(|e| e.into_inner());
            let finished = g
                .iter()
                .filter(|x| x.state != CommitmentState::Open)
                .map(|x| (x.id.clone(), x.state))
                .collect();
            g.retain(|x| x.state == CommitmentState::Open);
            finished
        };
        for (id, state) in finished {
            if let Err(err) = self.resolve_commitment_awakeable(&id, state).await {
                tracing::warn!("kernel commitment clear_finished persist failed: {err}");
            }
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Default)]
pub struct InMemoryCommitmentStore {
    items: Mutex<Vec<Commitment>>,
}

impl InMemoryCommitmentStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl CommitmentStore for InMemoryCommitmentStore {
    async fn add(&self, c: Commitment) {
        self.items.lock().unwrap_or_else(|e| e.into_inner()).push(c);
    }
    async fn update(&self, c: Commitment) {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(x) = g.iter_mut().find(|x| x.id == c.id) {
            *x = c;
        }
    }
    async fn get(&self, id: &str) -> Option<Commitment> {
        let g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.iter().find(|x| x.id == id).cloned()
    }
    async fn list_open(&self) -> Vec<Commitment> {
        let g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.iter()
            .filter(|x| x.state == CommitmentState::Open)
            .cloned()
            .collect()
    }
    async fn take_due(&self, now_ms: i64) -> Vec<Commitment> {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for c in g.iter_mut() {
            if c.state == CommitmentState::Open && c.due_at <= now_ms {
                out.push(c.clone());
            }
        }
        out
    }
    async fn clear_finished(&self) {
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|x| x.state == CommitmentState::Open);
    }
}

pub fn parse_due(text: &str, now_ms: i64) -> Option<i64> {
    let t = text.trim();
    // relative "in 90s", "in 5m", "in 2h"
    if let Some(rest) = t.strip_prefix("in ") {
        let rest = rest.trim();
        // parse number + unit
        let mut num_str = String::new();
        let mut unit = String::new();
        for ch in rest.chars() {
            if ch.is_ascii_digit() {
                num_str.push(ch);
            } else {
                unit.push(ch);
            }
        }
        if let Ok(n) = num_str.parse::<i64>() {
            let unit = unit.trim();
            let ms = match unit {
                "s" | "sec" | "secs" | "second" | "seconds" => n * 1000,
                "m" | "min" | "mins" | "minute" | "minutes" => n * 60_000,
                "h" | "hr" | "hrs" | "hour" | "hours" => n * 3_600_000,
                "d" | "day" | "days" => n * 86_400_000,
                _ => return None,
            };
            return Some(now_ms + ms);
        }
    }
    // absolute ms (numeric)
    if let Ok(n) = t.parse::<i64>() {
        return Some(n);
    }
    None
}

pub fn parse_repeat(text: &str) -> RepeatRule {
    let t = text.to_lowercase();
    if t.contains("daily") {
        return RepeatRule::Daily;
    }
    if t.contains("weekday") {
        return RepeatRule::Weekdays;
    }
    // "every 2 hours"
    if t.contains("every") && t.contains("hour") {
        // extract number
        let mut num = String::new();
        for ch in t.chars() {
            if ch.is_ascii_digit() {
                num.push(ch);
            } else if !num.is_empty() {
                break;
            }
        }
        let n = num.parse::<u32>().unwrap_or(1).max(1);
        return RepeatRule::EveryHours(n);
    }
    // days list like "days 1,3,5" (0=Sunday)
    if t.contains("days") {
        let mut nums = Vec::new();
        let mut cur = String::new();
        for ch in t.chars() {
            if ch.is_ascii_digit() {
                cur.push(ch);
            } else {
                if !cur.is_empty() {
                    if let Ok(n) = cur.parse::<u8>() {
                        nums.push(n);
                    }
                    cur.clear();
                }
            }
        }
        if !cur.is_empty() {
            if let Ok(n) = cur.parse::<u8>() {
                nums.push(n);
            }
        }
        if !nums.is_empty() {
            return RepeatRule::Days(nums);
        }
    }
    RepeatRule::None
}

pub fn next_occurrence(repeat: &RepeatRule, from_ms: i64) -> Option<i64> {
    match repeat {
        RepeatRule::None => None,
        RepeatRule::Daily => Some(from_ms + 86_400_000),
        RepeatRule::Weekdays => {
            // advance day by day until weekday (Mon-Fri). from_ms is ms; assume 1 day steps
            let mut t = from_ms + 86_400_000;
            // determine weekday via (days since epoch). Use simple: day index
            for _ in 0..7 {
                let day = (t / 86_400_000) as i64;
                // 1970-01-01 is Thursday (4). weekday 0=Sun..6=Sat
                let wd = ((day + 4) % 7) as i64;
                if wd != 0 && wd != 6 {
                    return Some(t);
                }
                t += 86_400_000;
            }
            None
        }
        RepeatRule::EveryHours(h) => Some(from_ms + (*h as i64) * 3_600_000),
        RepeatRule::Days(days) => {
            // find next day in list within next 7 days
            for i in 1..=7i64 {
                let t = from_ms + i * 86_400_000;
                let day = (t / 86_400_000) as i64;
                let wd = ((day + 4) % 7) as u8;
                if days.contains(&wd) {
                    return Some(t);
                }
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_due_relative() {
        assert_eq!(parse_due("in 90s", 1000), Some(91000));
        assert_eq!(parse_due("in 5m", 0), Some(300000));
        assert_eq!(parse_due("in 2h", 0), Some(7200000));
    }

    #[test]
    fn parse_due_absolute() {
        assert_eq!(parse_due("12345", 0), Some(12345));
    }

    #[test]
    fn parse_repeat_rules() {
        assert_eq!(parse_repeat("daily reminder"), RepeatRule::Daily);
        assert_eq!(parse_repeat("weekdays"), RepeatRule::Weekdays);
        assert_eq!(parse_repeat("every 2 hours"), RepeatRule::EveryHours(2));
        assert_eq!(parse_repeat("days 1,3,5"), RepeatRule::Days(vec![1, 3, 5]));
    }

    #[test]
    fn next_occurrence_daily() {
        assert_eq!(next_occurrence(&RepeatRule::Daily, 0), Some(86400000));
    }

    #[tokio::test]
    async fn store_basic() {
        let s = InMemoryCommitmentStore::new();
        let c = Commitment {
            id: "1".into(),
            kind: CommitmentKind::Reminder,
            text: "t".into(),
            due_at: 100,
            repeat: RepeatRule::None,
            state: CommitmentState::Open,
        };
        s.add(c.clone()).await;
        assert!(s.get("1").await.is_some());
        assert_eq!(s.list_open().await.len(), 1);
        let due = s.take_due(200).await;
        assert_eq!(due.len(), 1);
        let mut c2 = c.clone();
        c2.state = CommitmentState::Done;
        s.update(c2).await;
        s.clear_finished().await;
        assert!(s.get("1").await.is_none());
    }

    #[tokio::test]
    async fn kernel_store_survives_reopen_and_lists_due() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = dir.path().join("commitments.db");
        let c = Commitment {
            id: "send-report".into(),
            kind: CommitmentKind::Reminder,
            text: "send the weekly report".into(),
            due_at: 500,
            repeat: RepeatRule::None,
            state: CommitmentState::Open,
        };
        {
            let kernel = vikram_kernel::KernelStore::open(&db).await.unwrap();
            let store = KernelCommitmentStore::open(kernel.clone(), "ses-a")
                .await
                .unwrap();
            store.add(c.clone()).await;
            let open = store.list_open().await;
            assert_eq!(open.len(), 1);
            assert_eq!(open[0].text, "send the weekly report");
            let draft = kernel
                .list_due_awakeables(500, Some("ses-a"), Some("commitment:"))
                .await
                .unwrap();
            assert_eq!(draft.len(), 1);
            assert_eq!(draft[0].label, "commitment:send-report");
            kernel.shutdown().await.unwrap();
        }
        // Reopen: the commitment comes back from the kernel WAL.
        let kernel = vikram_kernel::KernelStore::open(&db).await.unwrap();
        let store = KernelCommitmentStore::open(kernel.clone(), "ses-a")
            .await
            .unwrap();
        let open = store.list_open().await;
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, "send-report");
        assert_eq!(open[0].due_at, 500);
        assert_eq!(open[0].kind, CommitmentKind::Reminder);
        let due = store.take_due(499).await;
        assert!(due.is_empty(), "not due before 500");
        let due = store.take_due(500).await;
        assert_eq!(due.len(), 1);
        assert_eq!(
            store.list_open().await.len(),
            0,
            "one-shot commitment finishes after delivery"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn kernel_store_update_take_due_and_clear_finished_persist_across_reload() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = dir.path().join("commitments-persist.db");

        let kernel = vikram_kernel::KernelStore::open(&db).await.unwrap();
        let store = KernelCommitmentStore::open(kernel.clone(), "ses-p")
            .await
            .unwrap();

        let one_shot = Commitment {
            id: "c-once".into(),
            kind: CommitmentKind::Commitment,
            text: "one-shot".into(),
            due_at: 100,
            repeat: RepeatRule::None,
            state: CommitmentState::Open,
        };
        let to_drop = Commitment {
            id: "c-drop".into(),
            kind: CommitmentKind::Reminder,
            text: "drop me".into(),
            due_at: 200,
            repeat: RepeatRule::None,
            state: CommitmentState::Open,
        };
        let repeating = Commitment {
            id: "c-repeat".into(),
            kind: CommitmentKind::Reminder,
            text: "daily check".into(),
            due_at: 100,
            repeat: RepeatRule::Daily,
            state: CommitmentState::Open,
        };

        store.add(one_shot).await;
        store.add(to_drop.clone()).await;
        store.add(repeating).await;

        // Mark to_drop as Dropped and clear_finished.
        let mut dropped = to_drop;
        dropped.state = CommitmentState::Dropped;
        store.update(dropped).await;
        store.clear_finished().await;
        assert!(store.get("c-drop").await.is_none());

        // Trigger take_due at 100: c-once becomes Done, c-repeat advances by 86_400_000.
        let due = store.take_due(100).await;
        assert_eq!(due.len(), 2);

        // Reload on the same store and across a fresh KernelStore reopen.
        store.reload().await.unwrap();
        assert!(
            store.get("c-once").await.is_none(),
            "done commitment must not resurrect"
        );
        assert!(
            store.get("c-drop").await.is_none(),
            "dropped commitment must not resurrect"
        );
        let rep = store
            .get("c-repeat")
            .await
            .expect("repeating commitment stays open");
        assert_eq!(rep.due_at, 100 + 86_400_000);

        kernel.shutdown().await.unwrap();

        let kernel2 = vikram_kernel::KernelStore::open(&db).await.unwrap();
        let store2 = KernelCommitmentStore::open(kernel2.clone(), "ses-p")
            .await
            .unwrap();
        let open = store2.list_open().await;
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, "c-repeat");
        assert_eq!(open[0].due_at, 100 + 86_400_000);

        kernel2.shutdown().await.unwrap();
    }
}
