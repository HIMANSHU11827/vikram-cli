use crate::permissions::ApprovalFingerprint;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingState {
    Initializing,
    Ready(String),
    Cancelled,
    Failed(String),
}

#[derive(Debug)]
pub(crate) struct PendingApproval {
    state: watch::Sender<PendingState>,
    waiters: AtomicUsize,
}

impl PendingApproval {
    fn new() -> Self {
        let (state, _) = watch::channel(PendingState::Initializing);
        Self {
            state,
            waiters: AtomicUsize::new(0),
        }
    }

    fn add_waiter(&self) {
        self.waiters.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn initialize(&self, state: PendingState) {
        self.state.send_replace(state);
    }

    fn initialized(&self) -> Option<PendingState> {
        match self.state.borrow().clone() {
            PendingState::Initializing => None,
            state => Some(state),
        }
    }

    pub(crate) async fn wait_until_initialized(
        &self,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<PendingState, ()> {
        if cancel.is_cancelled() {
            return Err(());
        }
        let mut receiver = self.state.subscribe();
        loop {
            let state = receiver.borrow_and_update().clone();
            match state {
                PendingState::Initializing => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(()),
                        changed = receiver.changed() => {
                            if changed.is_err() {
                                return Err(());
                            }
                        }
                    }
                }
                state => return Ok(state),
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PendingApprovalBroker {
    pending: Arc<Mutex<HashMap<ApprovalFingerprint, Arc<PendingApproval>>>>,
}

#[derive(Debug)]
pub(crate) struct AcquiredApproval {
    pub(crate) pending: Arc<PendingApproval>,
    pub(crate) leader: bool,
    pub(crate) was_initialized: bool,
}

impl PendingApprovalBroker {
    pub(crate) async fn acquire(&self, fingerprint: &ApprovalFingerprint) -> AcquiredApproval {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        match pending.entry(fingerprint.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let approval = entry.get().clone();
                let was_initialized = approval.initialized().is_some();
                approval.add_waiter();
                AcquiredApproval {
                    pending: approval,
                    leader: false,
                    was_initialized,
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let approval = Arc::new(PendingApproval::new());
                approval.add_waiter();
                entry.insert(approval.clone());
                AcquiredApproval {
                    pending: approval,
                    leader: true,
                    was_initialized: false,
                }
            }
        }
    }

    pub(crate) async fn remove_if_same(
        &self,
        fingerprint: &ApprovalFingerprint,
        approval: &Arc<PendingApproval>,
    ) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending
            .get(fingerprint)
            .is_some_and(|current| Arc::ptr_eq(current, approval))
        {
            pending.remove(fingerprint);
            true
        } else {
            false
        }
    }

    pub(crate) async fn release(
        &self,
        fingerprint: &ApprovalFingerprint,
        approval: &Arc<PendingApproval>,
    ) -> bool {
        let previous = approval.waiters.fetch_sub(1, Ordering::SeqCst);
        let last = previous == 1;
        if last {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending
                .get(fingerprint)
                .is_some_and(|current| Arc::ptr_eq(current, approval))
            {
                pending.remove(fingerprint);
            }
        }
        last
    }
}
