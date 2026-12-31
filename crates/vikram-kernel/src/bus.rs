//! Durable + live event bus backing every kernel session.

use crate::KernelError;
use crate::protocol::{Event, EventMsg};
use crate::redact::redact_event_msg;
use crate::store::KernelStore;
use tokio::sync::broadcast;

const BUS_CAPACITY: usize = 4096;

#[derive(Clone, Debug)]
pub struct EventBus {
    store: KernelStore,
    tx: broadcast::Sender<Event>,
    ephemeral_tx: broadcast::Sender<serde_json::Value>,
}

impl EventBus {
    pub fn new(store: KernelStore) -> Self {
        let (tx, _) = broadcast::channel(BUS_CAPACITY);
        let (ephemeral_tx, _) = broadcast::channel(BUS_CAPACITY);
        Self {
            store,
            tx,
            ephemeral_tx,
        }
    }

    pub fn store(&self) -> &KernelStore {
        &self.store
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    /// Subscribe to non-persisted ephemeral JSON events (e.g. `voice_level`, `pet_frame`).
    pub fn subscribe_ephemeral(&self) -> broadcast::Receiver<serde_json::Value> {
        self.ephemeral_tx.subscribe()
    }

    /// Broadcast a non-persisted ephemeral event onto the live bus without writing to SQLite.
    ///
    /// Formatted as `{ "session_id": ..., "msg": payload }` so SSE consumers receive `payload`
    /// with its `"kind"` tag directly.
    pub fn publish_ephemeral(&self, session_id: impl Into<String>, payload: serde_json::Value) {
        let envelope = serde_json::json!({
            "session_id": session_id.into(),
            "msg": payload,
        });
        let _ = self.ephemeral_tx.send(envelope);
    }

    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    pub async fn publish(
        &self,
        session_id: impl Into<String>,
        epoch: u64,
        mut msg: EventMsg,
    ) -> Result<Event, KernelError> {
        let session_id = session_id.into();
        let ts_ms = crate::now_ms();
        redact_event_msg(&mut msg);
        let seq = self
            .store
            .append_event(&session_id, epoch, ts_ms, &msg)
            .await?;
        let event = Event {
            seq,
            session_id,
            epoch,
            ts_ms,
            msg,
        };
        let _ = self.tx.send(event.clone());
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TurnOutcome;

    #[tokio::test]
    async fn event_bus_persists_sequence_and_broadcasts_live() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let bus = EventBus::new(store.clone());

        let mut rx1 = bus.subscribe();
        let mut rx2 = bus.subscribe();

        let e1 = bus
            .publish("ses-1", 1, EventMsg::TurnStarted)
            .await
            .unwrap();
        let e2 = bus
            .publish(
                "ses-1",
                1,
                EventMsg::TurnFinished {
                    outcome: TurnOutcome::Completed,
                    usage: Default::default(),
                },
            )
            .await
            .unwrap();

        assert!(e1.seq < e2.seq);
        assert_eq!(rx1.recv().await.unwrap(), e1);
        assert_eq!(rx1.recv().await.unwrap(), e2);
        assert_eq!(rx2.recv().await.unwrap(), e1);
        assert_eq!(rx2.recv().await.unwrap(), e2);

        // Durable store matches broadcast events
        let stored = store.list_events("ses-1", 0).await.unwrap();
        assert_eq!(stored, vec![e1, e2]);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn event_bus_publish_scrubs_secrets_before_persisting_and_broadcasting() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("bus-redact.db");
        let store = KernelStore::open(&db_path).await.unwrap();
        let bus = EventBus::new(store.clone());
        let mut rx = bus.subscribe();

        let published = bus
            .publish(
                "ses-secret",
                1,
                EventMsg::TextDelta {
                    text: "Authorization: Bearer supersecret_tok_999 and sk-ant-api03-secretkey123"
                        .into(),
                },
            )
            .await
            .unwrap();
        let failed = bus
            .publish(
                "ses-secret",
                1,
                EventMsg::TurnFinished {
                    outcome: TurnOutcome::Failed {
                        error: "failed with ghp_secretgithubtoken12345".into(),
                    },
                    usage: Default::default(),
                },
            )
            .await
            .unwrap();

        let live1 = rx.recv().await.unwrap();
        let live2 = rx.recv().await.unwrap();
        assert_eq!(live1, published);
        assert_eq!(live2, failed);

        match &published.msg {
            EventMsg::TextDelta { text } => {
                assert!(!text.contains("supersecret_tok_999"));
                assert!(!text.contains("sk-ant-api03-secretkey123"));
                assert!(text.contains("[REDACTED]"));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        store.shutdown().await.unwrap();

        // Inspect raw SQLite file directly to confirm no plaintext secret was persisted.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let raw_payloads: Vec<String> = conn
            .prepare("SELECT payload_json FROM journal_events ORDER BY seq ASC")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(raw_payloads.len(), 2);
        for raw in &raw_payloads {
            assert!(!raw.contains("supersecret_tok_999"));
            assert!(!raw.contains("sk-ant-api03-secretkey123"));
            assert!(!raw.contains("ghp_secretgithubtoken12345"));
            assert!(raw.contains("[REDACTED]"));
        }
    }

    #[tokio::test]
    async fn ambient_signal_promoted_round_trips_and_persists() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("bus-ambient.db");
        let store = KernelStore::open(&db_path).await.unwrap();
        let bus = EventBus::new(store.clone());
        let mut rx = bus.subscribe();

        let published = bus
            .publish(
                "ses-ambient",
                1,
                EventMsg::AmbientSignalPromoted {
                    signal_id: "sig-1".into(),
                    source: "CiWebhook".into(),
                    summary: "build failed on master".into(),
                    urgency: 90,
                },
            )
            .await
            .unwrap();

        assert_eq!(rx.recv().await.unwrap(), published);
        store.shutdown().await.unwrap();

        let reopened = KernelStore::open(&db_path).await.unwrap();
        let stored = reopened.list_events("ses-ambient", 0).await.unwrap();
        assert_eq!(stored, vec![published]);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn task_records_persist_update_and_survive_reopen() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("tasks.db");
        let store = KernelStore::open(&db_path).await.unwrap();
        let task = crate::TaskRecord {
            id: "task-1".into(),
            session_id: Some("ses-1".into()),
            title: "clean downloads".into(),
            kind: "computer".into(),
            state: "queued".into(),
            progress: None,
            result: None,
            error: None,
            created_ms: 10,
            updated_ms: 10,
        };
        store.put_task(task.clone()).await.unwrap();
        let mut running = task.clone();
        running.state = "running".into();
        running.progress = Some("step 1/3".into());
        running.updated_ms = 20;
        store.put_task(running.clone()).await.unwrap();

        assert_eq!(
            store.get_task("task-1").await.unwrap(),
            Some(running.clone())
        );
        assert_eq!(
            store
                .list_tasks(Some("ses-1"), Some("running"))
                .await
                .unwrap(),
            vec![running.clone()]
        );
        assert!(
            store
                .list_tasks(Some("ses-1"), Some("completed"))
                .await
                .unwrap()
                .is_empty()
        );
        store.shutdown().await.unwrap();

        let reopened = KernelStore::open(&db_path).await.unwrap();
        assert_eq!(reopened.get_task("task-1").await.unwrap(), Some(running));
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn inbox_claim_lease_prevents_double_claim_and_reclaims_on_expiry() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = KernelStore::open(&dir.path().join("inbox.db"))
            .await
            .unwrap();
        store
            .enqueue_inbox("item-1", "ses-a", crate::DeliveryMode::Queue, "hello", 10)
            .await
            .unwrap();

        // First claimant wins.
        let claim = store
            .claim_next_inbox("ses-a", "worker-1", 1000, 100)
            .await
            .unwrap()
            .expect("first claim");
        assert_eq!(claim.id, "item-1");
        assert_eq!(claim.status, "claimed");

        // Second claimant gets nothing while the lease is live.
        assert!(
            store
                .claim_next_inbox("ses-a", "worker-2", 1000, 200)
                .await
                .unwrap()
                .is_none()
        );

        // Only the claimant can settle; release puts it back to pending.
        assert!(
            !store
                .settle_claimed_inbox("item-1", "worker-2", true)
                .await
                .unwrap()
        );
        assert!(
            store
                .settle_claimed_inbox("item-1", "worker-1", false)
                .await
                .unwrap()
        );

        // Re-claim, let the lease expire, and a different worker reclaims it.
        let again = store
            .claim_next_inbox("ses-a", "worker-1", 1000, 1000)
            .await
            .unwrap()
            .expect("re-claimed");
        assert_eq!(again.id, "item-1");
        assert!(
            store
                .claim_next_inbox("ses-a", "worker-2", 1000, 1500)
                .await
                .unwrap()
                .is_none()
        );
        let reclaimed = store
            .claim_next_inbox("ses-a", "worker-2", 1000, 2001)
            .await
            .unwrap()
            .expect("lease expired, reclaimable");
        assert!(
            store
                .settle_claimed_inbox("item-1", "worker-2", true)
                .await
                .unwrap()
        );
        // Delivered items are never handed out again.
        assert!(
            store
                .claim_next_inbox("ses-a", "worker-1", 1000, 9999)
                .await
                .unwrap()
                .is_none()
        );

        store.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod inbox_filter_tests {
    use crate::{DeliveryMode, KernelStore};

    #[tokio::test]
    async fn inbox_claim_filtered_by_delivery_mode() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = KernelStore::open(&dir.path().join("inbox-filter.db"))
            .await
            .unwrap();
        store
            .enqueue_inbox("q-1", "ses-a", DeliveryMode::Queue, "queued", 10)
            .await
            .unwrap();
        store
            .enqueue_inbox("s-1", "ses-a", DeliveryMode::Steer, "steer me", 20)
            .await
            .unwrap();

        let steer = store
            .claim_next_inbox_filtered("ses-a", Some(DeliveryMode::Steer), "turn", 1000, 100)
            .await
            .unwrap()
            .expect("steer claim skips the older queued item");
        assert_eq!(steer.id, "s-1");
        assert!(
            store
                .claim_next_inbox_filtered("ses-a", Some(DeliveryMode::Steer), "turn", 1000, 100)
                .await
                .unwrap()
                .is_none()
        );

        let queued = store
            .claim_next_inbox_filtered("ses-a", Some(DeliveryMode::Queue), "other", 1000, 100)
            .await
            .unwrap()
            .expect("queued item still there");
        assert_eq!(queued.id, "q-1");
        store.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod awakeable_schedule_tests {
    use crate::KernelStore;

    #[tokio::test]
    async fn scheduled_awakeable_is_due_and_carries_payload() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = KernelStore::open(&dir.path().join("awk-due.db"))
            .await
            .unwrap();
        let id = store
            .create_awakeable_with_payload(
                "ses-a",
                "commitment:send-report",
                100,
                Some(serde_json::json!({"text": "send the weekly report"})),
                Some(500),
            )
            .await
            .unwrap();

        let before = store
            .list_due_awakeables(400, Some("ses-a"), Some("commitment:"))
            .await
            .unwrap();
        assert!(before.is_empty(), "not due yet");

        let due = store
            .list_due_awakeables(500, Some("ses-a"), Some("commitment:"))
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id);
        assert_eq!(due[0].status, "pending");
        assert_eq!(
            due[0].payload,
            Some(serde_json::json!({"text": "send the weekly report"}))
        );

        // Wake it: the waker resolves it like any awakeable.
        store
            .resolve_awakeable(&id, serde_json::json!({"delivered": true}), 1000)
            .await
            .unwrap();
        let after = store
            .list_due_awakeables(5000, None, Some("commitment:"))
            .await
            .unwrap();
        assert!(after.is_empty(), "resolved awakeables are not due");

        // Another session's awakeables are not visible through the filter.
        let other = store
            .create_awakeable_with_payload("ses-b", "commitment:x", 100, None, Some(300))
            .await
            .unwrap();
        let filtered = store
            .list_due_awakeables(400, Some("ses-a"), Some("commitment:"))
            .await
            .unwrap();
        assert!(filtered.iter().all(|r| r.session_id == "ses-a"));
        let unf = store.list_due_awakeables(400, None, None).await.unwrap();
        assert!(unf.iter().any(|r| r.id == other));
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unscheduled_awakeable_never_appears_as_due() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = KernelStore::open(&dir.path().join("awk-unsched.db"))
            .await
            .unwrap();
        store
            .create_awakeable("ses-a", "wait:semaphore", 100)
            .await
            .unwrap();
        let due = store
            .list_due_awakeables(u64::MAX, None, None)
            .await
            .unwrap();
        assert!(due.is_empty(), "due_ms IS NULL stays out of the due list");
        store.shutdown().await.unwrap();
    }
}
