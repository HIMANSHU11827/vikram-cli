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
}

impl EventBus {
    pub fn new(store: KernelStore) -> Self {
        let (tx, _) = broadcast::channel(BUS_CAPACITY);
        Self { store, tx }
    }

    pub fn store(&self) -> &KernelStore {
        &self.store
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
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

        assert_eq!(store.get_task("task-1").await.unwrap(), Some(running.clone()));
        assert_eq!(store.list_tasks(Some("ses-1"), Some("running")).await.unwrap(), vec![running.clone()]);
        assert!(store.list_tasks(Some("ses-1"), Some("completed")).await.unwrap().is_empty());
        store.shutdown().await.unwrap();

        let reopened = KernelStore::open(&db_path).await.unwrap();
        assert_eq!(reopened.get_task("task-1").await.unwrap(), Some(running));
        reopened.shutdown().await.unwrap();
    }
}
