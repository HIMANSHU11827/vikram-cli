use serde_json::json;
use vikram_events::{EventBus, EventContext, EventKind, VikramEvent};
use vikram_memory::commitments;

pub use vikram_memory::CommitmentStore;
pub use vikram_memory::commitments::{Commitment, CommitmentKind, CommitmentState, RepeatRule};

pub fn reminder_summary(count: usize) -> String {
    format!("{} open reminder(s)", count)
}

#[derive(Debug, Default)]
pub struct ReminderScheduler {
    pub items: Vec<(commitments::Commitment, i64)>,
}

impl ReminderScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn schedule(&mut self, c: commitments::Commitment) {
        let due = c.due_at;
        self.items.push((c, due));
    }

    pub fn due_now(&self, now_ms: i64) -> Vec<commitments::Commitment> {
        self.items
            .iter()
            .filter(|(c, due)| {
                c.state == vikram_memory::commitments::CommitmentState::Open && *due <= now_ms
            })
            .map(|(c, _)| c.clone())
            .collect()
    }

    pub fn advance(&mut self) {
        for (c, due) in self.items.iter_mut() {
            if let Some(next) = commitments::next_occurrence(&c.repeat, *due) {
                c.due_at = next;
                *due = next;
            }
        }
    }

    pub fn advance_one(&mut self, id: &str) {
        for (c, due) in self.items.iter_mut() {
            if c.id == id {
                if let Some(next) = commitments::next_occurrence(&c.repeat, *due) {
                    c.due_at = next;
                    *due = next;
                }
            }
        }
    }

    pub fn advance_id(&mut self, id: &str) {
        self.advance_one(id);
    }

    pub fn remove(&mut self, id: &str) {
        self.items.retain(|(c, _)| c.id != id);
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Deliver due commitments on the kernel (P1-C): each due item becomes a completed
/// `reminder` task record, a queued inbox announcement, and a `ReminderDue` event on the
/// kernel bus — one journal, no side bus.
pub async fn deliver_due(
    bus: &vikram_kernel::EventBus,
    kernel: &vikram_kernel::KernelStore,
    session_id: &str,
    commitments: &[commitments::Commitment],
) -> Result<(), vikram_kernel::KernelError> {
    for c in commitments {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let task_id = format!("reminder:{}-{}", c.id, c.due_at);
        kernel
            .put_task(vikram_kernel::TaskRecord {
                id: task_id.clone(),
                session_id: Some(session_id.to_owned()),
                title: c.text.clone(),
                kind: "reminder".into(),
                state: "completed".into(),
                progress: None,
                result: Some(json!({"commitment_id": c.id, "due_at": c.due_at})),
                error: None,
                created_ms: now_ms,
                updated_ms: now_ms,
            })
            .await?;
        kernel
            .enqueue_inbox(
                &task_id,
                session_id,
                vikram_kernel::DeliveryMode::Queue,
                &format!("Reminder: {}", c.text),
                now_ms,
            )
            .await?;
        bus.publish(
            session_id,
            0,
            vikram_kernel::EventMsg::ReminderDue {
                commitment_id: c.id.clone(),
                text: c.text.clone(),
                due_at: c.due_at,
            },
        )
        .await?;
    }
    Ok(())
}

/// Legacy in-memory path: publishes on the side `vikram_events` bus. Superseded by
/// [`deliver_due`] (kernel); kept only for the in-memory scheduler demos — never in prod.
pub fn deliver_due_events(bus: &EventBus, commitments: &[commitments::Commitment]) {
    for c in commitments {
        let ev = VikramEvent::new(
            EventKind::Companion,
            "reminder_due",
            EventContext::empty(),
            json!({"id": c.id, "text": c.text, "due_at": c.due_at}),
        );
        bus.publish(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_memory::commitments::{Commitment, CommitmentKind, CommitmentState};

    #[test]
    fn schedule_and_due() {
        let mut s = ReminderScheduler::new();
        let c = Commitment {
            id: "1".into(),
            kind: CommitmentKind::Reminder,
            text: "t".into(),
            due_at: 100,
            repeat: commitments::RepeatRule::None,
            state: CommitmentState::Open,
        };
        s.schedule(c);
        assert_eq!(s.due_now(50).len(), 0);
        assert_eq!(s.due_now(100).len(), 1);
    }

    #[test]
    fn advance_repeating() {
        let mut s = ReminderScheduler::new();
        let c = Commitment {
            id: "1".into(),
            kind: CommitmentKind::Reminder,
            text: "t".into(),
            due_at: 100,
            repeat: commitments::RepeatRule::Daily,
            state: CommitmentState::Open,
        };
        s.schedule(c);
        s.advance();
        assert_eq!(s.due_now(100).len(), 0);
        assert_eq!(s.items[0].1, 100 + 86_400_000);
    }

    #[test]
    fn remove_works() {
        let mut s = ReminderScheduler::new();
        let c = Commitment {
            id: "1".into(),
            kind: CommitmentKind::Reminder,
            text: "t".into(),
            due_at: 100,
            repeat: commitments::RepeatRule::None,
            state: CommitmentState::Open,
        };
        s.schedule(c);
        s.remove("1");
        assert!(s.is_empty());
    }

    #[tokio::test]
    async fn deliver_publishes() {
        let store = vikram_kernel::KernelStore::open_in_memory().await.unwrap();
        let bus = vikram_kernel::EventBus::new(store.clone());
        let mut rx = bus.subscribe();
        let c = Commitment {
            id: "1".into(),
            kind: CommitmentKind::Reminder,
            text: "t".into(),
            due_at: 100,
            repeat: commitments::RepeatRule::None,
            state: CommitmentState::Open,
        };
        deliver_due(&bus, &store, "ses-1", &[c]).await.unwrap();
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.session_id, "ses-1");
        assert!(matches!(
            ev.msg,
            vikram_kernel::EventMsg::ReminderDue {
                commitment_id,
                text,
                due_at: 100
            } if commitment_id == "1" && text == "t"
        ));
    }
}
