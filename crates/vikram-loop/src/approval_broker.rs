use crate::permissions::ApprovalFingerprint;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    holds: AtomicUsize,
    closed: AtomicBool,
    leader: AtomicBool,
}

impl PendingApproval {
    fn new() -> Self {
        let (state, _) = watch::channel(PendingState::Initializing);
        Self {
            state,
            waiters: AtomicUsize::new(0),
            holds: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            leader: AtomicBool::new(false),
        }
    }

    fn add_waiter(&self) {
        self.waiters.fetch_add(1, Ordering::SeqCst);
    }

    fn add_hold(&self) {
        self.holds.fetch_add(1, Ordering::SeqCst);
    }

    fn drop_hold(&self) {
        self.holds.fetch_sub(1, Ordering::SeqCst);
    }

    fn claim_leadership(&self) -> bool {
        !self.leader.swap(true, Ordering::SeqCst)
    }

    pub(crate) fn initialize(&self, state: PendingState) {
        self.state.send_replace(state);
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

/// The hold a queued call keeps on its fingerprint's approval round.
///
/// The hold is taken when the call is enqueued, before the operator answers, so every
/// call that was already queued keeps the decision the operator gave. The round is
/// retired once no queued call can still take it.
#[derive(Debug)]
pub(crate) struct ApprovalClaim {
    broker: PendingApprovalBroker,
    fingerprint: ApprovalFingerprint,
    approval: Arc<PendingApproval>,
    settled: bool,
}

impl ApprovalClaim {
    /// Moves the hold to another fingerprint when a hook rewrote the call arguments.
    pub(crate) fn rekey(&mut self, fingerprint: &ApprovalFingerprint) {
        if self.fingerprint == *fingerprint {
            return;
        }
        self.release_round();
        self.approval = self.broker.join_round(fingerprint);
        self.fingerprint = fingerprint.clone();
    }

    /// Gives up the hold once the call took the shared decision.
    pub(crate) fn settle(&mut self) {
        self.release_round();
    }

    fn release_round(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        self.approval.drop_hold();
        self.broker
            .retire_if_idle(&self.fingerprint, &self.approval);
    }
}

impl Drop for ApprovalClaim {
    fn drop(&mut self) {
        self.release_round();
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PendingApprovalBroker {
    rounds: Arc<Mutex<HashMap<ApprovalFingerprint, Vec<Arc<PendingApproval>>>>>,
}

#[derive(Debug)]
pub(crate) struct AcquiredApproval {
    pub(crate) pending: Arc<PendingApproval>,
    pub(crate) leader: bool,
}

impl PendingApprovalBroker {
    /// Joins a queued call to the open round for this fingerprint, opening a fresh round
    /// when the operator already closed the previous one.
    pub(crate) fn register(&self, fingerprint: &ApprovalFingerprint) -> ApprovalClaim {
        let approval = self.join_round(fingerprint);
        ApprovalClaim {
            broker: self.clone(),
            fingerprint: fingerprint.clone(),
            approval,
            settled: false,
        }
    }

    fn join_round(&self, fingerprint: &ApprovalFingerprint) -> Arc<PendingApproval> {
        let mut rounds = self.rounds.lock().unwrap_or_else(|e| e.into_inner());
        let approval = match rounds.get_mut(fingerprint) {
            Some(list) => match list
                .iter()
                .find(|round| !round.closed.load(Ordering::SeqCst))
            {
                Some(round) => round.clone(),
                None => {
                    let round = Arc::new(PendingApproval::new());
                    list.push(round.clone());
                    round
                }
            },
            None => {
                let round = Arc::new(PendingApproval::new());
                rounds.insert(fingerprint.clone(), vec![round.clone()]);
                round
            }
        };
        approval.add_hold();
        approval
    }

    pub(crate) async fn acquire(&self, claim: &mut ApprovalClaim) -> AcquiredApproval {
        let approval = claim.approval.clone();
        approval.add_waiter();
        AcquiredApproval {
            leader: approval.claim_leadership(),
            pending: approval,
        }
    }

    /// Closes the round so a later queued call opens a new one instead of inheriting the
    /// decision that was just made.
    pub(crate) fn close(&self, approval: &Arc<PendingApproval>) {
        approval.closed.store(true, Ordering::SeqCst);
    }

    pub(crate) async fn release(
        &self,
        fingerprint: &ApprovalFingerprint,
        approval: &Arc<PendingApproval>,
    ) -> bool {
        let previous = approval.waiters.fetch_sub(1, Ordering::SeqCst);
        let last = previous == 1;
        self.retire_if_idle(fingerprint, approval);
        last
    }

    fn retire_if_idle(&self, fingerprint: &ApprovalFingerprint, approval: &Arc<PendingApproval>) {
        if approval.holds.load(Ordering::SeqCst) > 0 {
            return;
        }
        if approval.waiters.load(Ordering::SeqCst) > 0 {
            return;
        }
        let mut rounds = self.rounds.lock().unwrap_or_else(|e| e.into_inner());
        let Some(list) = rounds.get_mut(fingerprint) else {
            return;
        };
        list.retain(|round| !Arc::ptr_eq(round, approval));
        if list.is_empty() {
            rounds.remove(fingerprint);
        }
    }
}
