use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use vikram_companion::reminders::{self, ReminderScheduler as CompanionReminderScheduler};
use vikram_events::EventBus;
use vikram_tasks::TaskManager;

/// ReminderScheduler wrapping companion scheduler + tasks + event bus.
pub struct ReminderScheduler {
    pub inner: CompanionReminderScheduler,
    pub tasks: TaskManager,
    pub bus: EventBus,
}

impl ReminderScheduler {
    pub fn new(bus: EventBus) -> Self {
        let tasks = TaskManager::new(bus.clone());
        Self {
            inner: CompanionReminderScheduler::new(),
            tasks,
            bus,
        }
    }

    pub async fn tick(&mut self, now_ms: i64) {
        let due = self.inner.due_now(now_ms);
        reminders::deliver_due(&self.bus, &due);
        for c in &due {
            self.tasks
                .create(&c.text, "reminder", None)
                .await;
        }
        // advance repeating ones
        for c in &due {
            self.inner.advance_id(&c.id);
        }
    }

    pub fn schedule(&mut self, c: vikram_memory::commitments::Commitment) {
        self.inner.schedule(c);
    }
}

pub fn spawn_reminder_loop(scheduler: Arc<tokio::sync::Mutex<ReminderScheduler>>, interval_ms: u64) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
        loop {
            interval.tick().await;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let mut s = scheduler.lock().await;
            s.tick(now).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_memory::commitments::{Commitment, CommitmentKind, CommitmentState, RepeatRule};

    #[tokio::test]
    async fn tick_creates_tasks_and_notifies() {
        let bus = EventBus::new(16);
        let mut sched = ReminderScheduler::new(bus.clone());
        let mut rx = bus.subscribe();
        let c = Commitment {
            id: "1".into(),
            kind: CommitmentKind::Reminder,
            text: "t".into(),
            due_at: 0,
            repeat: RepeatRule::None,
            state: CommitmentState::Open,
        };
        sched.schedule(c);
        sched.tick(1000).await;
        assert_eq!(sched.tasks.list().await.len(), 1);
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.name, "reminder_due");
    }

    #[tokio::test]
    async fn tick_advances_repeating() {
        let bus = EventBus::new(16);
        let mut sched = ReminderScheduler::new(bus.clone());
        let c = Commitment {
            id: "1".into(),
            kind: CommitmentKind::Reminder,
            text: "t".into(),
            due_at: 0,
            repeat: RepeatRule::Daily,
            state: CommitmentState::Open,
        };
        sched.schedule(c);
        sched.tick(1000).await;
        // after advance, due should be future
        assert!(sched.inner.due_now(1000).is_empty());
    }
}