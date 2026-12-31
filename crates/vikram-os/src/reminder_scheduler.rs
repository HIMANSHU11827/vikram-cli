use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use vikram_companion::reminders;
use vikram_kernel::{EventBus, KernelStore};
use vikram_memory::CommitmentStore;

/// ReminderScheduler over the kernel (P1-C): commitments come from the
/// [`vikram_memory::KernelCommitmentStore`], delivery writes the reminder task record, the
/// inbox announcement, and the `ReminderDue` event — all through the one kernel journal.
pub struct ReminderScheduler {
    pub kernel: KernelStore,
    pub bus: EventBus,
    pub session_id: String,
    pub commitments: vikram_memory::KernelCommitmentStore,
}

impl ReminderScheduler {
    pub async fn new(
        kernel: KernelStore,
        session_id: &str,
    ) -> Result<Self, vikram_kernel::KernelError> {
        let bus = EventBus::new(kernel.clone());
        let commitments =
            vikram_memory::KernelCommitmentStore::open(kernel.clone(), session_id).await?;
        Ok(Self {
            kernel,
            bus,
            session_id: session_id.to_owned(),
            commitments,
        })
    }

    pub async fn tick(&self, now_ms: i64) -> Result<(), vikram_kernel::KernelError> {
        let due = self.commitments.take_due(now_ms).await;
        reminders::deliver_due(&self.bus, &self.kernel, &self.session_id, &due).await?;
        Ok(())
    }

    pub async fn schedule(
        &self,
        c: vikram_memory::commitments::Commitment,
    ) -> Result<(), vikram_kernel::KernelError> {
        self.commitments.add(c).await;
        Ok(())
    }
}

pub fn spawn_reminder_loop(
    scheduler: Arc<tokio::sync::Mutex<ReminderScheduler>>,
    interval_ms: u64,
) -> JoinHandle<()> {
    spawn_reminder_loop_with_cancel(
        scheduler,
        interval_ms,
        tokio_util::sync::CancellationToken::new(),
    )
}

/// Spawn the reminder loop until `cancel` is triggered; awaiting the handle then completes
/// cleanly so `vikram companion` can tear down reminders before exiting.
pub fn spawn_reminder_loop_with_cancel(
    scheduler: Arc<tokio::sync::Mutex<ReminderScheduler>>,
    interval_ms: u64,
    cancel: tokio_util::sync::CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    if let Err(err) = scheduler.lock().await.tick(now).await {
                        tracing::warn!("reminder tick failed: {err}");
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_kernel::EventMsg;
    use vikram_memory::commitments::{Commitment, CommitmentKind, RepeatRule};

    #[tokio::test]
    async fn tick_delivers_due_reminders_through_the_kernel() {
        let dir = tempfile::TempDir::new().unwrap();
        let kernel = KernelStore::open(&dir.path().join("rem.db")).await.unwrap();
        let sched = ReminderScheduler::new(kernel.clone(), "ses-a")
            .await
            .unwrap();
        let mut rx = sched.bus.subscribe();
        sched
            .schedule(Commitment {
                id: "r1".into(),
                kind: CommitmentKind::Reminder,
                text: "stand up".into(),
                due_at: 100,
                repeat: RepeatRule::None,
                state: vikram_memory::commitments::CommitmentState::Open,
            })
            .await
            .unwrap();

        sched.tick(50).await.unwrap();
        assert!(rx.try_recv().is_err(), "nothing delivered before due");
        sched.tick(100).await.unwrap();
        let task = kernel
            .get_task("reminder:r1-100")
            .await
            .unwrap()
            .expect("reminder task record");
        assert_eq!(task.kind, "reminder");
        assert_eq!(task.state, "completed");
        assert_eq!(task.title, "stand up");
        let queued = kernel
            .claim_next_inbox_filtered(
                "ses-a",
                Some(vikram_kernel::DeliveryMode::Queue),
                "test",
                1000,
                1000,
            )
            .await
            .unwrap()
            .expect("reminder announcement queued in the inbox");
        assert_eq!(queued.text, "Reminder: stand up");
        kernel
            .settle_claimed_inbox(&queued.id, "test", true)
            .await
            .unwrap();
        let ev = rx.try_recv().expect("ReminderDue event");
        assert!(matches!(ev.msg, EventMsg::ReminderDue { ref text, .. } if text == "stand up"));
        // One-shot commitment is finished: a second tick delivers nothing new.
        sched.tick(200).await.unwrap();
        assert!(rx.try_recv().is_err());
        kernel.shutdown().await.unwrap();
    }
}
