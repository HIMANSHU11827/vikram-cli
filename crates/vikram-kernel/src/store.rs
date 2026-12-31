//! Dedicated-thread SQLite WAL actor store with async non-blocking handle.

use crate::KernelError;
use crate::capability::{ToolReceipt, sha256_hex};
use crate::protocol::{DeliveryMode, Event, EventMsg};
use crate::redact::{redact_event_msg, redact_json_or_text, redact_json_value};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use vikram_contracts::ids::{EffectId, SessionId};
use vikram_contracts::journal::{EffectEntry, EffectRegistration, EffectState};

const STORE_CHANNEL_CAPACITY: usize = 512;
const READ_POOL_SIZE: usize = 4;
pub const DEFAULT_CLAIM_LEASE_MS: u64 = 300_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxItem {
    pub id: String,
    pub session_id: String,
    pub delivery: DeliveryMode,
    pub text: String,
    pub status: String,
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub session_id: Option<String>,
    pub title: String,
    pub kind: String,
    pub state: String,
    pub progress: Option<String>,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// Map an `awakeables` row (8 columns) into [`AwakeableRecord`]. A malformed stored payload
/// degrades to `None` instead of failing the whole listing.
fn awakeable_record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AwakeableRecord> {
    let payload_json: Option<String> = row.get(4)?;
    let payload = payload_json.and_then(|raw| serde_json::from_str(&raw).ok());
    Ok(AwakeableRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        label: row.get(2)?,
        status: row.get(3)?,
        payload,
        created_ms: row.get::<_, i64>(5)?.max(0) as u64,
        resolved_ms: row.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u64),
        due_ms: row.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u64),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AwakeableRecord {
    pub id: String,
    pub session_id: String,
    pub label: String,
    pub status: String,
    pub payload: Option<serde_json::Value>,
    pub created_ms: u64,
    pub resolved_ms: Option<u64>,
    /// Scheduled wake time in epoch ms; `None` is an unscheduled wait.
    pub due_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LcmNodeRecord {
    pub node_id: String,
    pub session_id: String,
    pub depth: u32,
    pub summary: String,
    pub child_ids: Vec<String>,
    pub raw_artifact_uri: String,
    pub token_estimate: u64,
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub event_count: u64,
    pub last_ts_ms: u64,
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlackboardTuple {
    pub id: String,
    pub space: String,
    pub kind: String,
    pub payload: serde_json::Value,
    pub owner: String,
    pub expires_ms: u64,
    pub created_ms: u64,
}

/// What a transcript entry records. The kind is stored verbatim so a resumed session can
/// rebuild the same path without re-deriving what each entry meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptEntryKind {
    Message,
    Compaction,
    Summary,
    BranchMarker,
}

impl TranscriptEntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Compaction => "compaction",
            Self::Summary => "summary",
            Self::BranchMarker => "branch_marker",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "message" => Some(Self::Message),
            "compaction" => Some(Self::Compaction),
            "summary" => Some(Self::Summary),
            "branch_marker" => Some(Self::BranchMarker),
            _ => None,
        }
    }
}

/// One entry of the append-only session transcript. `parent_id` names the entry this one was
/// appended after; `None` marks a root entry. Entries are never rewritten once stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub kind: TranscriptEntryKind,
    pub ts_ms: u64,
    pub payload: serde_json::Value,
}

enum AwakeableWait {
    Resolved(serde_json::Value),
    Pending(oneshot::Receiver<serde_json::Value>),
}

type SuspendedSessionClaim = (String, String, u64);

enum DbCommand {
    AppendEvent {
        session_id: String,
        epoch: u64,
        ts_ms: u64,
        payload_json: String,
        reply: oneshot::Sender<Result<u64, KernelError>>,
    },
    ListEvents {
        session_id: String,
        since_seq: u64,
        reply: oneshot::Sender<Result<Vec<Event>, KernelError>>,
    },
    LookupEffect {
        session_id: String,
        step_seq: u64,
        op_hash: String,
        reply: oneshot::Sender<Result<Option<String>, KernelError>>,
    },
    BeginEffect {
        session_id: String,
        step_seq: u64,
        effect_key: String,
        intent_json: String,
        ts_ms: u64,
        reply: oneshot::Sender<Result<EffectRegistration, KernelError>>,
    },
    LookupEffectEntry {
        session_id: String,
        step_seq: u64,
        effect_key: String,
        reply: oneshot::Sender<Result<Option<EffectEntry>, KernelError>>,
    },
    SettleEffect {
        session_id: String,
        step_seq: u64,
        effect_key: String,
        result_json: String,
        ts_ms: u64,
        reply: oneshot::Sender<Result<EffectEntry, KernelError>>,
    },
    MarkEffectUnknown {
        session_id: String,
        step_seq: u64,
        effect_key: String,
        detail_json: String,
        ts_ms: u64,
        reply: oneshot::Sender<Result<EffectEntry, KernelError>>,
    },
    RecordEffect {
        session_id: String,
        step_seq: u64,
        op_hash: String,
        result_json: String,
        ts_ms: u64,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    EnqueueInbox {
        id: String,
        session_id: String,
        delivery: DeliveryMode,
        text: String,
        created_ms: u64,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    DrainInbox {
        session_id: String,
        delivery_filter: Option<DeliveryMode>,
        reply: oneshot::Sender<Result<Vec<InboxItem>, KernelError>>,
    },
    CancelInbox {
        id: String,
        reply: oneshot::Sender<Result<bool, KernelError>>,
    },
    CreateAwakeable {
        session_id: String,
        label: String,
        created_ms: u64,
        payload: Option<serde_json::Value>,
        due_ms: Option<u64>,
        reply: oneshot::Sender<Result<String, KernelError>>,
    },
    ListDueAwakeables {
        now_ms: u64,
        session_id: Option<String>,
        label_prefix: Option<String>,
        reply: oneshot::Sender<Result<Vec<AwakeableRecord>, KernelError>>,
    },
    ResolveAwakeable {
        awakeable_id: String,
        payload: serde_json::Value,
        resolved_ms: u64,
        reply: oneshot::Sender<Result<bool, KernelError>>,
    },
    AwaitAwakeable {
        awakeable_id: String,
        reply: oneshot::Sender<Result<AwakeableWait, KernelError>>,
    },
    GetAwakeable {
        awakeable_id: String,
        reply: oneshot::Sender<Result<Option<AwakeableRecord>, KernelError>>,
    },
    PutTask {
        task: TaskRecord,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    GetTask {
        id: String,
        reply: oneshot::Sender<Result<Option<TaskRecord>, KernelError>>,
    },
    DeleteTask {
        id: String,
        reply: oneshot::Sender<Result<bool, KernelError>>,
    },
    ClaimNextInbox {
        session_id: String,
        delivery_filter: Option<DeliveryMode>,
        claimant: String,
        ttl_ms: u64,
        now_ms: u64,
        reply: oneshot::Sender<Result<Option<InboxItem>, KernelError>>,
    },
    SettleClaimedInbox {
        id: String,
        claimant: String,
        delivered: bool,
        reply: oneshot::Sender<Result<bool, KernelError>>,
    },
    ListTasks {
        session_id: Option<String>,
        state: Option<String>,
        reply: oneshot::Sender<Result<Vec<TaskRecord>, KernelError>>,
    },
    PutArtifact {
        content: Vec<u8>,
        created_ms: u64,
        reply: oneshot::Sender<Result<String, KernelError>>,
    },
    GetArtifact {
        uri: String,
        reply: oneshot::Sender<Result<Option<Vec<u8>>, KernelError>>,
    },
    PutLcmNode {
        node: LcmNodeRecord,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    GetLcmNode {
        node_id: String,
        reply: oneshot::Sender<Result<Option<LcmNodeRecord>, KernelError>>,
    },
    ListLcmNodes {
        session_id: String,
        reply: oneshot::Sender<Result<Vec<LcmNodeRecord>, KernelError>>,
    },
    PutTuple {
        tuple: BlackboardTuple,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    QueryTuples {
        space: String,
        kind: Option<String>,
        now_ms: u64,
        reply: oneshot::Sender<Result<Vec<BlackboardTuple>, KernelError>>,
    },
    DeleteTuple {
        id: String,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    RecordToolReceipt {
        session_id: String,
        receipt: ToolReceipt,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    ListToolReceipts {
        session_id: String,
        reply: oneshot::Sender<Result<Vec<ToolReceipt>, KernelError>>,
    },
    SaveSessionState {
        session_id: String,
        next_step_seq: u64,
        transcript_json: String,
        updated_ms: u64,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    LoadSessionState {
        session_id: String,
        reply: oneshot::Sender<Result<Option<(u64, String)>, KernelError>>,
    },
    ListSessions {
        limit: usize,
        reply: oneshot::Sender<Result<Vec<SessionSummary>, KernelError>>,
    },
    DeleteSession {
        session_id: String,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    RewindSession {
        session_id: String,
        target_step_seq: Option<u64>,
        reply: oneshot::Sender<Result<u64, KernelError>>,
    },
    BranchSession {
        source_session_id: String,
        new_session_id: String,
        from_step_seq: Option<u64>,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    AppendTranscriptEntry {
        session_id: String,
        entry_id: Option<String>,
        kind: TranscriptEntryKind,
        payload_json: String,
        ts_ms: u64,
        reply: oneshot::Sender<Result<TranscriptEntry, KernelError>>,
    },
    BranchTranscript {
        session_id: String,
        entry_id: String,
        reply: oneshot::Sender<Result<(), KernelError>>,
    },
    ReadTranscriptPath {
        session_id: String,
        leaf_id: Option<String>,
        reply: oneshot::Sender<Result<Vec<TranscriptEntry>, KernelError>>,
    },
    TranscriptLeaf {
        session_id: String,
        reply: oneshot::Sender<Result<Option<String>, KernelError>>,
    },
    ClaimSessionExecution {
        session_id: String,
        run_id: String,
        claimed_ms: u64,
        reply: oneshot::Sender<Result<bool, KernelError>>,
    },
    ReleaseSessionExecution {
        session_id: String,
        run_id: String,
        reply: oneshot::Sender<Result<bool, KernelError>>,
    },
    ListSuspendedSessions {
        reply: oneshot::Sender<Result<Vec<SuspendedSessionClaim>, KernelError>>,
    },
    ForceReleaseStaleClaim {
        session_id: String,
        reply: oneshot::Sender<Result<bool, KernelError>>,
    },
    SuspendSessionClaim {
        session_id: String,
        now_ms: u64,
        reply: oneshot::Sender<Result<bool, KernelError>>,
    },
    SweepExpiredSessionClaims {
        now_ms: u64,
        reply: oneshot::Sender<Result<usize, KernelError>>,
    },
    #[cfg(test)]
    StallWriter {
        duration: std::time::Duration,
        reply: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

enum DbTarget {
    File(std::path::PathBuf),
    Memory,
}

#[derive(Debug)]
struct ReaderPool {
    conns: Vec<Mutex<Connection>>,
    next: AtomicUsize,
}

impl ReaderPool {
    fn open(path: &Path) -> Result<Self, KernelError> {
        let mut conns = Vec::with_capacity(READ_POOL_SIZE);
        for _ in 0..READ_POOL_SIZE {
            let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.pragma_update(None, "busy_timeout", 5000)?;
            conns.push(Mutex::new(conn));
        }
        Ok(Self {
            conns,
            next: AtomicUsize::new(0),
        })
    }

    fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, KernelError>,
    ) -> Result<T, KernelError> {
        let start = self.next.fetch_add(1, Ordering::Relaxed) % self.conns.len();
        for offset in 0..self.conns.len() {
            let idx = (start + offset) % self.conns.len();
            if let Ok(guard) = self.conns[idx].try_lock() {
                return f(&guard);
            }
        }
        let guard = self.conns[start].lock().map_err(|_| {
            KernelError::InvalidState("reader connection mutex poisoned".to_owned())
        })?;
        f(&guard)
    }
}

#[derive(Clone, Debug)]
pub struct KernelStore {
    tx: mpsc::Sender<DbCommand>,
    readers: Option<Arc<ReaderPool>>,
}

impl KernelStore {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, KernelError> {
        let path_buf = path.as_ref().to_path_buf();
        let mut store = Self::spawn_actor(DbTarget::File(path_buf.clone())).await?;
        let readers = tokio::task::spawn_blocking(move || ReaderPool::open(&path_buf))
            .await
            .map_err(|_| KernelError::StoreClosed)??;
        store.readers = Some(Arc::new(readers));
        Ok(store)
    }

    pub async fn open_in_memory() -> Result<Self, KernelError> {
        Self::spawn_actor(DbTarget::Memory).await
    }

    async fn spawn_actor(target: DbTarget) -> Result<Self, KernelError> {
        let (tx, mut rx) = mpsc::channel::<DbCommand>(STORE_CHANNEL_CAPACITY);
        let (init_tx, init_rx) = oneshot::channel::<Result<(), KernelError>>();

        std::thread::Builder::new()
            .name("vikram-kernel-store".into())
            .spawn(move || {
                let mut conn = match open_and_migrate(target) {
                    Ok(conn) => {
                        let _ = init_tx.send(Ok(()));
                        conn
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };

                let mut waiters: HashMap<String, Vec<oneshot::Sender<serde_json::Value>>> =
                    HashMap::new();

                let mut shutdown_reply = None;
                while let Some(cmd) = rx.blocking_recv() {
                    if let DbCommand::Shutdown { reply } = cmd {
                        shutdown_reply = Some(reply);
                        break;
                    }
                    handle_command(&mut conn, &mut waiters, cmd);
                }
                drop(rx);
                if let Some(reply) = shutdown_reply {
                    let _ = reply.send(());
                }
            })?;

        init_rx.await.map_err(|_| KernelError::StoreClosed)??;
        Ok(Self { tx, readers: None })
    }

    async fn call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, KernelError>>) -> DbCommand,
    ) -> Result<T, KernelError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(build(reply_tx))
            .await
            .map_err(|_| KernelError::StoreClosed)?;
        reply_rx.await.map_err(|_| KernelError::StoreClosed)?
    }

    async fn read_query<T: Send + 'static>(
        &self,
        read_fn: impl FnOnce(&Connection) -> Result<T, KernelError> + Send + 'static,
        build_cmd: impl FnOnce(oneshot::Sender<Result<T, KernelError>>) -> DbCommand,
    ) -> Result<T, KernelError> {
        if let Some(readers) = &self.readers {
            if self.tx.is_closed() {
                return Err(KernelError::StoreClosed);
            }
            let readers = Arc::clone(readers);
            return tokio::task::spawn_blocking(move || readers.with_conn(read_fn))
                .await
                .map_err(|_| KernelError::StoreClosed)?;
        }
        self.call(build_cmd).await
    }

    pub async fn append_event(
        &self,
        session_id: &str,
        epoch: u64,
        ts_ms: u64,
        msg: &EventMsg,
    ) -> Result<u64, KernelError> {
        let mut scrubbed = msg.clone();
        redact_event_msg(&mut scrubbed);
        let payload_json = serde_json::to_string(&scrubbed)?;
        let session_id = session_id.to_owned();
        self.call(|reply| DbCommand::AppendEvent {
            session_id,
            epoch,
            ts_ms,
            payload_json,
            reply,
        })
        .await
    }

    pub async fn list_events(
        &self,
        session_id: &str,
        since_seq: u64,
    ) -> Result<Vec<Event>, KernelError> {
        let session_id = session_id.to_owned();
        let read_session_id = session_id.clone();
        self.read_query(
            move |conn| db_list_events(conn, &read_session_id, since_seq),
            |reply| DbCommand::ListEvents {
                session_id,
                since_seq,
                reply,
            },
        )
        .await
    }

    pub async fn lookup_effect(
        &self,
        session_id: &str,
        step_seq: u64,
        op_hash: &str,
    ) -> Result<Option<String>, KernelError> {
        let session_id = session_id.to_owned();
        let op_hash = op_hash.to_owned();
        let read_session_id = session_id.clone();
        let read_op_hash = op_hash.clone();
        self.read_query(
            move |conn| db_lookup_effect(conn, &read_session_id, step_seq, &read_op_hash),
            |reply| DbCommand::LookupEffect {
                session_id,
                step_seq,
                op_hash,
                reply,
            },
        )
        .await
    }

    pub async fn begin_effect(
        &self,
        session_id: &str,
        step_seq: u64,
        effect_key: &str,
        intent: &serde_json::Value,
        ts_ms: u64,
    ) -> Result<EffectRegistration, KernelError> {
        let mut intent = intent.clone();
        redact_json_value(&mut intent);
        let intent_json = serde_json::to_string(&intent)?;
        let session_id = session_id.to_owned();
        let effect_key = effect_key.to_owned();
        self.call(|reply| DbCommand::BeginEffect {
            session_id,
            step_seq,
            effect_key,
            intent_json,
            ts_ms,
            reply,
        })
        .await
    }

    pub async fn lookup_effect_entry(
        &self,
        session_id: &str,
        step_seq: u64,
        effect_key: &str,
    ) -> Result<Option<EffectEntry>, KernelError> {
        let session_id = session_id.to_owned();
        let effect_key = effect_key.to_owned();
        let read_session_id = session_id.clone();
        let read_effect_key = effect_key.clone();
        self.read_query(
            move |conn| load_effect_entry(conn, &read_session_id, step_seq, &read_effect_key),
            |reply| DbCommand::LookupEffectEntry {
                session_id,
                step_seq,
                effect_key,
                reply,
            },
        )
        .await
    }

    pub async fn settle_effect(
        &self,
        session_id: &str,
        step_seq: u64,
        effect_key: &str,
        result: &serde_json::Value,
        ts_ms: u64,
    ) -> Result<EffectEntry, KernelError> {
        let mut result = result.clone();
        redact_json_value(&mut result);
        let result_json = serde_json::to_string(&result)?;
        let session_id = session_id.to_owned();
        let effect_key = effect_key.to_owned();
        self.call(|reply| DbCommand::SettleEffect {
            session_id,
            step_seq,
            effect_key,
            result_json,
            ts_ms,
            reply,
        })
        .await
    }

    pub async fn mark_effect_unknown(
        &self,
        session_id: &str,
        step_seq: u64,
        effect_key: &str,
        detail: &serde_json::Value,
        ts_ms: u64,
    ) -> Result<EffectEntry, KernelError> {
        let mut detail = detail.clone();
        redact_json_value(&mut detail);
        let detail_json = serde_json::to_string(&detail)?;
        let session_id = session_id.to_owned();
        let effect_key = effect_key.to_owned();
        self.call(|reply| DbCommand::MarkEffectUnknown {
            session_id,
            step_seq,
            effect_key,
            detail_json,
            ts_ms,
            reply,
        })
        .await
    }

    pub async fn record_effect(
        &self,
        session_id: &str,
        step_seq: u64,
        op_hash: &str,
        result_json: &str,
        ts_ms: u64,
    ) -> Result<(), KernelError> {
        let session_id = session_id.to_owned();
        let op_hash = op_hash.to_owned();
        let result_json = redact_json_or_text(result_json);
        self.call(|reply| DbCommand::RecordEffect {
            session_id,
            step_seq,
            op_hash,
            result_json,
            ts_ms,
            reply,
        })
        .await
    }

    pub async fn enqueue_inbox(
        &self,
        id: &str,
        session_id: &str,
        delivery: DeliveryMode,
        text: &str,
        created_ms: u64,
    ) -> Result<(), KernelError> {
        let id = id.to_owned();
        let session_id = session_id.to_owned();
        let text = text.to_owned();
        self.call(|reply| DbCommand::EnqueueInbox {
            id,
            session_id,
            delivery,
            text,
            created_ms,
            reply,
        })
        .await
    }

    pub async fn drain_inbox(
        &self,
        session_id: &str,
        delivery_filter: Option<DeliveryMode>,
    ) -> Result<Vec<InboxItem>, KernelError> {
        let session_id = session_id.to_owned();
        self.call(|reply| DbCommand::DrainInbox {
            session_id,
            delivery_filter,
            reply,
        })
        .await
    }

    /// Claim the oldest pending (or lease-expired) inbox item for a session.
    /// Claimed items are not handed to another claimant until the lease expires.
    pub async fn claim_next_inbox(
        &self,
        session_id: &str,
        claimant: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Option<InboxItem>, KernelError> {
        self.claim_next_inbox_filtered(session_id, None, claimant, ttl_ms, now_ms)
            .await
    }

    /// Like [`Self::claim_next_inbox`], restricted to one delivery mode when given.
    pub async fn claim_next_inbox_filtered(
        &self,
        session_id: &str,
        delivery_filter: Option<DeliveryMode>,
        claimant: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Option<InboxItem>, KernelError> {
        let session_id = session_id.to_owned();
        let claimant = claimant.to_owned();
        self.call(|reply| DbCommand::ClaimNextInbox {
            session_id,
            delivery_filter,
            claimant,
            ttl_ms,
            now_ms,
            reply,
        })
        .await
    }

    /// Finish a claimed item: `delivered = true` marks it delivered, `false`
    /// returns it to pending for another attempt. Only the claimant may settle.
    pub async fn settle_claimed_inbox(
        &self,
        id: &str,
        claimant: &str,
        delivered: bool,
    ) -> Result<bool, KernelError> {
        let id = id.to_owned();
        let claimant = claimant.to_owned();
        self.call(|reply| DbCommand::SettleClaimedInbox {
            id,
            claimant,
            delivered,
            reply,
        })
        .await
    }

    pub async fn cancel_inbox(&self, id: &str) -> Result<bool, KernelError> {
        let id = id.to_owned();
        self.call(|reply| DbCommand::CancelInbox { id, reply })
            .await
    }

    pub async fn create_awakeable(
        &self,
        session_id: &str,
        label: &str,
        created_ms: u64,
    ) -> Result<String, KernelError> {
        self.create_awakeable_with_payload(session_id, label, created_ms, None, None)
            .await
    }

    /// Create an awakeable that carries a payload from the start and can be scheduled for
    /// `due_ms` (used by commitments/reminders; `None` = unscheduled wait).
    pub async fn create_awakeable_with_payload(
        &self,
        session_id: &str,
        label: &str,
        created_ms: u64,
        payload: Option<serde_json::Value>,
        due_ms: Option<u64>,
    ) -> Result<String, KernelError> {
        let session_id = session_id.to_owned();
        let label = label.to_owned();
        self.call(|reply| DbCommand::CreateAwakeable {
            session_id,
            label,
            created_ms,
            payload,
            due_ms,
            reply,
        })
        .await
    }

    /// Pending awakeables whose `due_ms` has passed, oldest first. Optionally narrowed by
    /// session and by label prefix (e.g. `"commitment:"`).
    pub async fn list_due_awakeables(
        &self,
        now_ms: u64,
        session_id: Option<&str>,
        label_prefix: Option<&str>,
    ) -> Result<Vec<AwakeableRecord>, KernelError> {
        let session_id = session_id.map(str::to_owned);
        let label_prefix = label_prefix.map(str::to_owned);
        let read_session_id = session_id.clone();
        let read_label_prefix = label_prefix.clone();
        self.read_query(
            move |conn| {
                db_list_due_awakeables(
                    conn,
                    now_ms,
                    read_session_id.as_deref(),
                    read_label_prefix.as_deref(),
                )
            },
            |reply| DbCommand::ListDueAwakeables {
                now_ms,
                session_id,
                label_prefix,
                reply,
            },
        )
        .await
    }

    pub async fn resolve_awakeable(
        &self,
        awakeable_id: &str,
        payload: serde_json::Value,
        resolved_ms: u64,
    ) -> Result<bool, KernelError> {
        let awakeable_id = awakeable_id.to_owned();
        self.call(|reply| DbCommand::ResolveAwakeable {
            awakeable_id,
            payload,
            resolved_ms,
            reply,
        })
        .await
    }

    pub async fn await_awakeable(
        &self,
        awakeable_id: &str,
    ) -> Result<serde_json::Value, KernelError> {
        let awakeable_id = awakeable_id.to_owned();
        let wait = self
            .call(|reply| DbCommand::AwaitAwakeable {
                awakeable_id,
                reply,
            })
            .await?;

        match wait {
            AwakeableWait::Resolved(payload) => Ok(payload),
            AwakeableWait::Pending(rx) => rx.await.map_err(|_| KernelError::StoreClosed),
        }
    }

    pub async fn put_task(&self, task: TaskRecord) -> Result<(), KernelError> {
        self.call(|reply| DbCommand::PutTask { task, reply }).await
    }

    pub async fn get_task(&self, id: &str) -> Result<Option<TaskRecord>, KernelError> {
        let id = id.to_owned();
        let read_id = id.clone();
        self.read_query(
            move |conn| db_get_task(conn, &read_id),
            |reply| DbCommand::GetTask { id, reply },
        )
        .await
    }

    pub async fn delete_task(&self, id: &str) -> Result<bool, KernelError> {
        let id = id.to_owned();
        self.call(|reply| DbCommand::DeleteTask { id, reply }).await
    }

    pub async fn list_tasks(
        &self,
        session_id: Option<&str>,
        state: Option<&str>,
    ) -> Result<Vec<TaskRecord>, KernelError> {
        let session_id = session_id.map(str::to_owned);
        let state = state.map(str::to_owned);
        let read_session_id = session_id.clone();
        let read_state = state.clone();
        self.read_query(
            move |conn| db_list_tasks(conn, read_session_id.as_deref(), read_state.as_deref()),
            |reply| DbCommand::ListTasks {
                session_id,
                state,
                reply,
            },
        )
        .await
    }

    pub async fn get_awakeable(
        &self,
        awakeable_id: &str,
    ) -> Result<Option<AwakeableRecord>, KernelError> {
        let awakeable_id = awakeable_id.to_owned();
        let read_id = awakeable_id.clone();
        self.read_query(
            move |conn| db_get_awakeable(conn, &read_id),
            |reply| DbCommand::GetAwakeable {
                awakeable_id,
                reply,
            },
        )
        .await
    }

    pub async fn put_artifact(&self, content: &[u8]) -> Result<String, KernelError> {
        match std::str::from_utf8(content) {
            Ok(text) => {
                let redacted = redact_json_or_text(text);
                self.put_artifact_raw(redacted.as_bytes()).await
            }
            Err(_) => self.put_artifact_raw(content).await,
        }
    }

    pub async fn put_artifact_raw(&self, bytes: &[u8]) -> Result<String, KernelError> {
        let content = bytes.to_vec();
        let created_ms = crate::now_ms();
        self.call(|reply| DbCommand::PutArtifact {
            content,
            created_ms,
            reply,
        })
        .await
    }

    pub async fn get_artifact(&self, uri: &str) -> Result<Option<Vec<u8>>, KernelError> {
        let uri = uri.to_owned();
        let read_uri = uri.clone();
        self.read_query(
            move |conn| db_get_artifact(conn, &read_uri),
            |reply| DbCommand::GetArtifact { uri, reply },
        )
        .await
    }

    pub async fn put_lcm_node(&self, node: LcmNodeRecord) -> Result<(), KernelError> {
        self.call(|reply| DbCommand::PutLcmNode { node, reply })
            .await
    }

    pub async fn get_lcm_node(&self, node_id: &str) -> Result<Option<LcmNodeRecord>, KernelError> {
        let node_id = node_id.to_owned();
        let read_node_id = node_id.clone();
        self.read_query(
            move |conn| db_get_lcm_node(conn, &read_node_id),
            |reply| DbCommand::GetLcmNode { node_id, reply },
        )
        .await
    }

    pub async fn list_lcm_nodes(
        &self,
        session_id: &str,
    ) -> Result<Vec<LcmNodeRecord>, KernelError> {
        let session_id = session_id.to_owned();
        let read_session_id = session_id.clone();
        self.read_query(
            move |conn| db_list_lcm_nodes(conn, &read_session_id),
            |reply| DbCommand::ListLcmNodes { session_id, reply },
        )
        .await
    }

    pub async fn put_tuple(&self, tuple: BlackboardTuple) -> Result<(), KernelError> {
        self.call(|reply| DbCommand::PutTuple { tuple, reply })
            .await
    }

    pub async fn query_tuples(
        &self,
        space: &str,
        kind: Option<&str>,
        now_ms: u64,
    ) -> Result<Vec<BlackboardTuple>, KernelError> {
        let space = space.to_owned();
        let kind = kind.map(str::to_owned);
        let read_space = space.clone();
        let read_kind = kind.clone();
        self.read_query(
            move |conn| db_query_tuples(conn, &read_space, read_kind.as_deref(), now_ms),
            |reply| DbCommand::QueryTuples {
                space,
                kind,
                now_ms,
                reply,
            },
        )
        .await
    }

    pub async fn delete_tuple(&self, id: &str) -> Result<(), KernelError> {
        let id = id.to_owned();
        self.call(|reply| DbCommand::DeleteTuple { id, reply })
            .await
    }

    pub async fn record_tool_receipt(
        &self,
        session_id: &str,
        receipt: &ToolReceipt,
    ) -> Result<(), KernelError> {
        let session_id = session_id.to_owned();
        let receipt = receipt.clone();
        self.call(|reply| DbCommand::RecordToolReceipt {
            session_id,
            receipt,
            reply,
        })
        .await
    }

    pub async fn list_tool_receipts(
        &self,
        session_id: &str,
    ) -> Result<Vec<ToolReceipt>, KernelError> {
        let session_id = session_id.to_owned();
        let read_session_id = session_id.clone();
        self.read_query(
            move |conn| db_list_tool_receipts(conn, &read_session_id),
            |reply| DbCommand::ListToolReceipts { session_id, reply },
        )
        .await
    }

    pub async fn save_session_state(
        &self,
        session_id: &str,
        next_step_seq: u64,
        transcript_json: &str,
        updated_ms: u64,
    ) -> Result<(), KernelError> {
        let session_id = session_id.to_owned();
        let transcript_json = redact_json_or_text(transcript_json);
        self.call(|reply| DbCommand::SaveSessionState {
            session_id,
            next_step_seq,
            transcript_json,
            updated_ms,
            reply,
        })
        .await
    }

    pub async fn load_session_state(
        &self,
        session_id: &str,
    ) -> Result<Option<(u64, String)>, KernelError> {
        let session_id = session_id.to_owned();
        let read_session_id = session_id.clone();
        self.read_query(
            move |conn| db_load_session_state(conn, &read_session_id),
            |reply| DbCommand::LoadSessionState { session_id, reply },
        )
        .await
    }

    pub async fn list_sessions(&self, limit: usize) -> Result<Vec<SessionSummary>, KernelError> {
        self.read_query(
            move |conn| db_list_sessions(conn, limit),
            |reply| DbCommand::ListSessions { limit, reply },
        )
        .await
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<(), KernelError> {
        let session_id = session_id.to_owned();
        self.call(|reply| DbCommand::DeleteSession { session_id, reply })
            .await
    }

    /// Rewinds session history/state to `target_step_seq` (inclusive).
    /// If `target_step_seq` is `None`, rewinds to the last safe step
    /// (`next_step_seq.saturating_sub(1)` from session state, or derived from events).
    /// Returns the resolved target step seq.
    pub async fn rewind_session(
        &self,
        session_id: &str,
        target_step_seq: Option<u64>,
    ) -> Result<u64, KernelError> {
        let session_id = session_id.to_owned();
        self.call(|reply| DbCommand::RewindSession {
            session_id,
            target_step_seq,
            reply,
        })
        .await
    }

    /// Branches a session into a new session id, copying session-scoped state.
    /// If `from_step_seq` is `Some`, copies history/effects up to that step (inclusive).
    /// If `None`, copies full session history/state.
    pub async fn branch_session(
        &self,
        source_session_id: &str,
        new_session_id: &str,
        from_step_seq: Option<u64>,
    ) -> Result<(), KernelError> {
        let source_session_id = source_session_id.to_owned();
        let new_session_id = new_session_id.to_owned();
        self.call(|reply| DbCommand::BranchSession {
            source_session_id,
            new_session_id,
            from_step_seq,
            reply,
        })
        .await
    }

    /// Appends a transcript entry as a child of the session's current leaf and advances the leaf.
    pub async fn append_transcript_entry(
        &self,
        session_id: &str,
        kind: TranscriptEntryKind,
        payload: &serde_json::Value,
        ts_ms: u64,
    ) -> Result<TranscriptEntry, KernelError> {
        self.append_transcript_entry_with_id(session_id, None, kind, payload, ts_ms)
            .await
    }

    /// Appends a transcript entry under a caller-chosen id. Re-appending an id that is already
    /// stored returns that entry unchanged instead of writing a second copy.
    pub async fn append_transcript_entry_with_id(
        &self,
        session_id: &str,
        entry_id: Option<&str>,
        kind: TranscriptEntryKind,
        payload: &serde_json::Value,
        ts_ms: u64,
    ) -> Result<TranscriptEntry, KernelError> {
        let mut payload = payload.clone();
        redact_json_value(&mut payload);
        let payload_json = serde_json::to_string(&payload)?;
        let session_id = session_id.to_owned();
        let entry_id = entry_id.map(str::to_owned);
        self.call(|reply| DbCommand::AppendTranscriptEntry {
            session_id,
            entry_id,
            kind,
            payload_json,
            ts_ms,
            reply,
        })
        .await
    }

    /// Moves the session's leaf pointer to an earlier entry. Stored entries are never modified.
    pub async fn branch_transcript(
        &self,
        session_id: &str,
        entry_id: &str,
    ) -> Result<(), KernelError> {
        let session_id = session_id.to_owned();
        let entry_id = entry_id.to_owned();
        self.call(|reply| DbCommand::BranchTranscript {
            session_id,
            entry_id,
            reply,
        })
        .await
    }

    /// Reconstructs the path from the root to the session's current leaf, in order.
    pub async fn transcript_path(
        &self,
        session_id: &str,
    ) -> Result<Vec<TranscriptEntry>, KernelError> {
        let session_id = session_id.to_owned();
        let read_session_id = session_id.clone();
        self.read_query(
            move |conn| db_read_transcript_path(conn, &read_session_id, None),
            |reply| DbCommand::ReadTranscriptPath {
                session_id,
                leaf_id: None,
                reply,
            },
        )
        .await
    }

    /// Reconstructs the path from the root to a specific entry, in order.
    pub async fn transcript_path_at(
        &self,
        session_id: &str,
        leaf_id: &str,
    ) -> Result<Vec<TranscriptEntry>, KernelError> {
        let session_id = session_id.to_owned();
        let leaf_id = leaf_id.to_owned();
        let read_session_id = session_id.clone();
        let read_leaf_id = leaf_id.clone();
        self.read_query(
            move |conn| db_read_transcript_path(conn, &read_session_id, Some(&read_leaf_id)),
            |reply| DbCommand::ReadTranscriptPath {
                session_id,
                leaf_id: Some(leaf_id),
                reply,
            },
        )
        .await
    }

    /// The session's current leaf entry id, or `None` when the session has no transcript yet.
    pub async fn transcript_leaf(&self, session_id: &str) -> Result<Option<String>, KernelError> {
        let session_id = session_id.to_owned();
        let read_session_id = session_id.clone();
        self.read_query(
            move |conn| transcript_leaf(conn, &read_session_id),
            |reply| DbCommand::TranscriptLeaf { session_id, reply },
        )
        .await
    }

    pub async fn claim_session_execution(
        &self,
        session_id: &str,
        run_id: &str,
        claimed_ms: u64,
    ) -> Result<bool, KernelError> {
        let session_id = session_id.to_owned();
        let run_id = run_id.to_owned();
        self.call(|reply| DbCommand::ClaimSessionExecution {
            session_id,
            run_id,
            claimed_ms,
            reply,
        })
        .await
    }

    pub async fn release_session_execution(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> Result<bool, KernelError> {
        let session_id = session_id.to_owned();
        let run_id = run_id.to_owned();
        self.call(|reply| DbCommand::ReleaseSessionExecution {
            session_id,
            run_id,
            reply,
        })
        .await
    }

    pub async fn list_suspended_sessions(&self) -> Result<Vec<(String, String, u64)>, KernelError> {
        self.read_query(db_list_suspended_sessions, |reply| {
            DbCommand::ListSuspendedSessions { reply }
        })
        .await
    }

    pub async fn force_release_stale_claim(&self, session_id: &str) -> Result<bool, KernelError> {
        let session_id = session_id.to_owned();
        self.call(|reply| DbCommand::ForceReleaseStaleClaim { session_id, reply })
            .await
    }

    pub async fn suspend_session_claim(
        &self,
        session_id: &str,
        now_ms: u64,
    ) -> Result<bool, KernelError> {
        let session_id = session_id.to_owned();
        self.call(|reply| DbCommand::SuspendSessionClaim {
            session_id,
            now_ms,
            reply,
        })
        .await
    }

    pub async fn sweep_expired_session_claims(&self, now_ms: u64) -> Result<usize, KernelError> {
        self.call(|reply| DbCommand::SweepExpiredSessionClaims { now_ms, reply })
            .await
    }

    #[cfg(test)]
    async fn stall_writer_for_test(&self, duration: std::time::Duration) {
        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = self
            .tx
            .send(DbCommand::StallWriter {
                duration,
                reply: reply_tx,
            })
            .await;
        let _ = reply_rx.await;
    }

    pub async fn shutdown(&self) -> Result<(), KernelError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(DbCommand::Shutdown { reply: reply_tx })
            .await
            .is_err()
        {
            return Ok(());
        }
        let _ = reply_rx.await;
        Ok(())
    }
}

fn row_to_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    let result_json: Option<String> = row.get(6)?;
    Ok(TaskRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        title: row.get(2)?,
        kind: row.get(3)?,
        state: row.get(4)?,
        progress: row.get(5)?,
        result: result_json.and_then(|raw| serde_json::from_str(&raw).ok()),
        error: row.get(7)?,
        created_ms: row.get::<_, i64>(8)? as u64,
        updated_ms: row.get::<_, i64>(9)? as u64,
    })
}

fn open_and_migrate(target: DbTarget) -> Result<Connection, KernelError> {
    let conn = match target {
        DbTarget::File(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            Connection::open(path)?
        }
        DbTarget::Memory => Connection::open_in_memory()?,
    };

    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS journal_events (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            epoch INTEGER NOT NULL,
            ts_ms INTEGER NOT NULL,
            payload_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_journal_events_session_seq
            ON journal_events(session_id, seq);

        CREATE TABLE IF NOT EXISTS effect_log (
            session_id TEXT NOT NULL,
            step_seq INTEGER NOT NULL,
            op_hash TEXT NOT NULL,
            result_json TEXT NOT NULL,
            ts_ms INTEGER NOT NULL,
            state TEXT NOT NULL DEFAULT 'settled',
            intent_json TEXT NOT NULL DEFAULT '{}',
            PRIMARY KEY (session_id, step_seq, op_hash)
        );

        CREATE TABLE IF NOT EXISTS inbox_items (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            delivery TEXT NOT NULL,
            text TEXT NOT NULL,
            status TEXT NOT NULL,
            created_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_inbox_session_status
            ON inbox_items(session_id, status, created_ms);

        CREATE TABLE IF NOT EXISTS tasks (
            id TEXT PRIMARY KEY,
            session_id TEXT,
            title TEXT NOT NULL,
            kind TEXT NOT NULL,
            state TEXT NOT NULL,
            progress TEXT,
            result_json TEXT,
            error TEXT,
            created_ms INTEGER NOT NULL,
            updated_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_tasks_session_state ON tasks(session_id, state);

        CREATE TABLE IF NOT EXISTS awakeables (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            label TEXT NOT NULL,
            status TEXT NOT NULL,
            payload_json TEXT,
            created_ms INTEGER NOT NULL,
            resolved_ms INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_awakeables_session_status
            ON awakeables(session_id, status);

        CREATE TABLE IF NOT EXISTS lcm_nodes (
            node_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            depth INTEGER NOT NULL,
            summary TEXT NOT NULL,
            child_ids_json TEXT NOT NULL,
            raw_artifact_uri TEXT NOT NULL,
            token_estimate INTEGER NOT NULL,
            created_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_lcm_nodes_session
            ON lcm_nodes(session_id, depth, created_ms);

        CREATE TABLE IF NOT EXISTS artifacts (
            uri TEXT PRIMARY KEY,
            content BLOB NOT NULL,
            size_bytes INTEGER NOT NULL,
            created_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS blackboard_tuples (
            id TEXT PRIMARY KEY,
            space TEXT NOT NULL,
            kind TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            owner TEXT NOT NULL,
            expires_ms INTEGER NOT NULL,
            created_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_blackboard_space
            ON blackboard_tuples(space, kind, expires_ms);

        CREATE TABLE IF NOT EXISTS tool_receipts (
            receipt_id TEXT PRIMARY KEY,
            lease_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            tool TEXT NOT NULL,
            input_hash TEXT NOT NULL,
            output_hash TEXT NOT NULL,
            ts_ms INTEGER NOT NULL,
            ok INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_tool_receipts_session
            ON tool_receipts(session_id, ts_ms);

        CREATE TABLE IF NOT EXISTS session_state (
            session_id TEXT PRIMARY KEY,
            next_step_seq INTEGER NOT NULL,
            transcript_json TEXT NOT NULL,
            updated_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS session_transcript_entries (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            parent_id TEXT,
            kind TEXT NOT NULL,
            ts_ms INTEGER NOT NULL,
            payload_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_session_transcript_entries_session
            ON session_transcript_entries(session_id, ts_ms);

        CREATE TABLE IF NOT EXISTS session_transcript_heads (
            session_id TEXT PRIMARY KEY,
            leaf_id TEXT,
            updated_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS session_claims (
            session_id TEXT PRIMARY KEY,
            run_id TEXT NOT NULL,
            claimed_ms INTEGER NOT NULL,
            time_suspended INTEGER,
            lease_expiry INTEGER
        );
        "#,
    )?;

    ensure_table_column(
        &conn,
        "effect_log",
        "state",
        "TEXT NOT NULL DEFAULT 'settled'",
    )?;
    ensure_table_column(
        &conn,
        "effect_log",
        "intent_json",
        "TEXT NOT NULL DEFAULT '{}'",
    )?;
    ensure_table_column(&conn, "session_claims", "time_suspended", "INTEGER")?;
    ensure_table_column(&conn, "session_claims", "lease_expiry", "INTEGER")?;
    ensure_table_column(&conn, "inbox_items", "claimed_by", "TEXT")?;
    ensure_table_column(&conn, "inbox_items", "lease_expiry_ms", "INTEGER")?;
    ensure_table_column(&conn, "awakeables", "due_ms", "INTEGER")?;

    Ok(conn)
}

fn ensure_table_column(
    conn: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<(), KernelError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(());
        }
    }
    drop(rows);
    drop(stmt);
    conn.execute(
        &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
        [],
    )?;
    Ok(())
}

fn load_effect_entry(
    conn: &Connection,
    session_id: &str,
    step_seq: u64,
    effect_key: &str,
) -> Result<Option<EffectEntry>, KernelError> {
    let row = conn
        .query_row(
            "SELECT state, intent_json, result_json FROM effect_log
             WHERE session_id = ?1 AND step_seq = ?2 AND op_hash = ?3",
            params![session_id, step_seq as i64, effect_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((state, intent_json, result_json)) = row else {
        return Ok(None);
    };
    let state = match state.as_str() {
        "pending" => EffectState::Pending,
        "settled" => EffectState::Settled,
        "unknown" => EffectState::Unknown,
        other => {
            return Err(KernelError::InvalidState(format!(
                "invalid effect state `{other}`"
            )));
        }
    };
    let intent = serde_json::from_str(&intent_json)?;
    let result = if result_json.is_empty() {
        None
    } else {
        Some(serde_json::from_str(&result_json)?)
    };
    Ok(Some(EffectEntry {
        session: SessionId::new(session_id),
        step_seq,
        effect: EffectId::new(effect_key),
        state,
        intent,
        result,
    }))
}

fn handle_command(
    conn: &mut Connection,
    waiters: &mut HashMap<String, Vec<oneshot::Sender<serde_json::Value>>>,
    cmd: DbCommand,
) {
    match cmd {
        DbCommand::AppendEvent {
            session_id,
            epoch,
            ts_ms,
            payload_json,
            reply,
        } => {
            let res = (|| {
                conn.execute(
                    "INSERT INTO journal_events (session_id, epoch, ts_ms, payload_json)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![session_id, epoch as i64, ts_ms as i64, payload_json],
                )?;
                Ok(conn.last_insert_rowid() as u64)
            })();
            let _ = reply.send(res);
        }

        DbCommand::ListEvents {
            session_id,
            since_seq,
            reply,
        } => {
            let _ = reply.send(db_list_events(conn, &session_id, since_seq));
        }

        DbCommand::LookupEffect {
            session_id,
            step_seq,
            op_hash,
            reply,
        } => {
            let _ = reply.send(db_lookup_effect(conn, &session_id, step_seq, &op_hash));
        }

        DbCommand::BeginEffect {
            session_id,
            step_seq,
            effect_key,
            intent_json,
            ts_ms,
            reply,
        } => {
            let res = (|| {
                let inserted = conn.execute(
                    "INSERT OR IGNORE INTO effect_log
                     (session_id, step_seq, op_hash, result_json, ts_ms, state, intent_json)
                     VALUES (?1, ?2, ?3, '', ?4, 'pending', ?5)",
                    params![
                        session_id,
                        step_seq as i64,
                        effect_key,
                        ts_ms as i64,
                        intent_json
                    ],
                )?;
                let entry = load_effect_entry(conn, &session_id, step_seq, &effect_key)?
                    .ok_or_else(|| KernelError::NotFound("effect intent not found".to_owned()))?;
                Ok(if inserted == 1 {
                    EffectRegistration::Started(entry)
                } else {
                    EffectRegistration::Existing(entry)
                })
            })();
            let _ = reply.send(res);
        }

        DbCommand::LookupEffectEntry {
            session_id,
            step_seq,
            effect_key,
            reply,
        } => {
            let res = load_effect_entry(conn, &session_id, step_seq, &effect_key);
            let _ = reply.send(res);
        }

        DbCommand::SettleEffect {
            session_id,
            step_seq,
            effect_key,
            result_json,
            ts_ms,
            reply,
        } => {
            let res = (|| {
                conn.execute(
                    "UPDATE effect_log
                     SET state = 'settled', result_json = ?4, ts_ms = ?5
                     WHERE session_id = ?1 AND step_seq = ?2 AND op_hash = ?3
                     AND state = 'pending'",
                    params![
                        session_id,
                        step_seq as i64,
                        effect_key,
                        result_json,
                        ts_ms as i64
                    ],
                )?;
                load_effect_entry(conn, &session_id, step_seq, &effect_key)?
                    .ok_or_else(|| KernelError::NotFound("effect intent not found".to_owned()))
            })();
            let _ = reply.send(res);
        }

        DbCommand::MarkEffectUnknown {
            session_id,
            step_seq,
            effect_key,
            detail_json,
            ts_ms,
            reply,
        } => {
            let res = (|| {
                conn.execute(
                    "UPDATE effect_log
                     SET state = 'unknown', result_json = ?4, ts_ms = ?5
                     WHERE session_id = ?1 AND step_seq = ?2 AND op_hash = ?3
                     AND state = 'pending'",
                    params![
                        session_id,
                        step_seq as i64,
                        effect_key,
                        detail_json,
                        ts_ms as i64
                    ],
                )?;
                load_effect_entry(conn, &session_id, step_seq, &effect_key)?
                    .ok_or_else(|| KernelError::NotFound("effect intent not found".to_owned()))
            })();
            let _ = reply.send(res);
        }

        DbCommand::RecordEffect {
            session_id,
            step_seq,
            op_hash,
            result_json,
            ts_ms,
            reply,
        } => {
            let res = conn
                .execute(
                    "INSERT OR IGNORE INTO effect_log
                     (session_id, step_seq, op_hash, result_json, ts_ms, state, intent_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'settled', '{}')",
                    params![
                        session_id,
                        step_seq as i64,
                        op_hash,
                        result_json,
                        ts_ms as i64
                    ],
                )
                .map(|_| ())
                .map_err(KernelError::from);
            let _ = reply.send(res);
        }

        DbCommand::EnqueueInbox {
            id,
            session_id,
            delivery,
            text,
            created_ms,
            reply,
        } => {
            let res = conn
                .execute(
                    "INSERT INTO inbox_items (id, session_id, delivery, text, status, created_ms)
                     VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
                    params![id, session_id, delivery.as_str(), text, created_ms as i64],
                )
                .map(|_| ())
                .map_err(KernelError::from);
            let _ = reply.send(res);
        }

        DbCommand::DrainInbox {
            session_id,
            delivery_filter,
            reply,
        } => {
            let res = (|| -> Result<Vec<InboxItem>, KernelError> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let mut items = Vec::new();
                {
                    let mut stmt = match delivery_filter {
                        Some(_) => tx.prepare(
                            "SELECT id, session_id, delivery, text, created_ms
                             FROM inbox_items
                             WHERE session_id = ?1 AND status = 'pending' AND delivery = ?2
                             ORDER BY created_ms ASC, rowid ASC",
                        )?,
                        None => tx.prepare(
                            "SELECT id, session_id, delivery, text, created_ms
                             FROM inbox_items
                             WHERE session_id = ?1 AND status = 'pending'
                             ORDER BY created_ms ASC, rowid ASC",
                        )?,
                    };

                    let map_row = |row: &rusqlite::Row<'_>| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    };

                    let rows = match delivery_filter {
                        Some(mode) => {
                            stmt.query_map(params![session_id, mode.as_str()], map_row)?
                        }
                        None => stmt.query_map(params![session_id], map_row)?,
                    };

                    for row in rows {
                        let (id, ses, delivery_raw, text, created_ms) = row?;
                        let delivery = DeliveryMode::parse(&delivery_raw).ok_or_else(|| {
                            KernelError::InvalidState(format!(
                                "invalid inbox delivery mode `{delivery_raw}`"
                            ))
                        })?;
                        items.push(InboxItem {
                            id,
                            session_id: ses,
                            delivery,
                            text,
                            status: "delivered".to_owned(),
                            created_ms: created_ms.max(0) as u64,
                        });
                    }
                }

                if !items.is_empty() {
                    let mut upd =
                        tx.prepare("UPDATE inbox_items SET status = 'delivered' WHERE id = ?1")?;
                    for item in &items {
                        upd.execute(params![item.id])?;
                    }
                }

                tx.commit()?;
                Ok(items)
            })();
            let _ = reply.send(res);
        }

        DbCommand::CancelInbox { id, reply } => {
            let res = conn
                .execute(
                    "UPDATE inbox_items SET status = 'cancelled'
                     WHERE id = ?1 AND status = 'pending'",
                    params![id],
                )
                .map(|changed| changed > 0)
                .map_err(KernelError::from);
            let _ = reply.send(res);
        }

        DbCommand::CreateAwakeable {
            session_id,
            label,
            created_ms,
            payload,
            due_ms,
            reply,
        } => {
            let id = format!("awk-{}", Uuid::new_v4());
            let res = (|| -> Result<String, KernelError> {
                let payload_json = match payload {
                    Some(value) => Some(redact_json_or_text(&serde_json::to_string(&value)?)),
                    None => None,
                };
                conn.execute(
                    "INSERT INTO awakeables
                     (id, session_id, label, status, payload_json, created_ms, resolved_ms, due_ms)
                     VALUES (?1, ?2, ?3, 'pending', ?4, ?5, NULL, ?6)",
                    params![
                        id,
                        session_id,
                        label,
                        payload_json,
                        created_ms as i64,
                        due_ms.map(|v| v as i64)
                    ],
                )?;
                Ok(id)
            })();
            let _ = reply.send(res);
        }

        DbCommand::ListDueAwakeables {
            now_ms,
            session_id,
            label_prefix,
            reply,
        } => {
            let _ = reply.send(db_list_due_awakeables(
                conn,
                now_ms,
                session_id.as_deref(),
                label_prefix.as_deref(),
            ));
        }

        DbCommand::ResolveAwakeable {
            awakeable_id,
            payload,
            resolved_ms,
            reply,
        } => {
            let res = (|| -> Result<bool, KernelError> {
                let payload_json = serde_json::to_string(&payload)?;
                let changed = conn.execute(
                    "UPDATE awakeables
                     SET status = 'resolved', payload_json = ?2, resolved_ms = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![awakeable_id, payload_json, resolved_ms as i64],
                )?;
                if changed > 0 {
                    if let Some(senders) = waiters.remove(&awakeable_id) {
                        for sender in senders {
                            let _ = sender.send(payload.clone());
                        }
                    }
                    Ok(true)
                } else {
                    Ok(false)
                }
            })();
            let _ = reply.send(res);
        }

        DbCommand::AwaitAwakeable {
            awakeable_id,
            reply,
        } => {
            let res = (|| -> Result<AwakeableWait, KernelError> {
                let row = conn
                    .query_row(
                        "SELECT status, payload_json FROM awakeables WHERE id = ?1",
                        params![awakeable_id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                    )
                    .optional()?;

                match row {
                    None => Err(KernelError::NotFound(format!(
                        "awakeable `{awakeable_id}` not found"
                    ))),
                    Some((status, payload_json)) if status == "resolved" => {
                        let payload = match payload_json {
                            Some(raw) => serde_json::from_str(&raw)?,
                            None => serde_json::Value::Null,
                        };
                        Ok(AwakeableWait::Resolved(payload))
                    }
                    Some(_) => {
                        let (tx, rx) = oneshot::channel();
                        waiters.entry(awakeable_id).or_default().push(tx);
                        Ok(AwakeableWait::Pending(rx))
                    }
                }
            })();
            let _ = reply.send(res);
        }

        DbCommand::PutTask { task, reply } => {
            let res = conn
                .execute(
                    "INSERT INTO tasks (id, session_id, title, kind, state, progress, result_json, error, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(id) DO UPDATE SET
                       session_id = excluded.session_id, title = excluded.title, kind = excluded.kind,
                       state = excluded.state, progress = excluded.progress, result_json = excluded.result_json,
                       error = excluded.error, updated_ms = excluded.updated_ms",
                    params![
                        task.id,
                        task.session_id,
                        task.title,
                        task.kind,
                        task.state,
                        task.progress,
                        task.result.map(|v| v.to_string()),
                        task.error,
                        task.created_ms as i64,
                        task.updated_ms as i64,
                    ],
                )
                .map(|_| ())
                .map_err(KernelError::from);
            let _ = reply.send(res);
        }

        DbCommand::GetTask { id, reply } => {
            let _ = reply.send(db_get_task(conn, &id));
        }

        DbCommand::ClaimNextInbox {
            session_id,
            delivery_filter,
            claimant,
            ttl_ms,
            now_ms,
            reply,
        } => {
            let res = (|| -> Result<Option<InboxItem>, KernelError> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                // Claim the oldest item that is pending, or whose lease expired.
                let candidate: Option<(String, String, String, String, i64)> = tx
                    .query_row(
                        "SELECT id, session_id, delivery, text, created_ms
                         FROM inbox_items
                         WHERE session_id = ?1
                           AND (status = 'pending'
                                OR (status = 'claimed' AND COALESCE(lease_expiry_ms, 0) <= ?2))
                           AND (?3 IS NULL OR delivery = ?3)
                         ORDER BY created_ms ASC, rowid ASC
                         LIMIT 1",
                        params![
                            session_id,
                            now_ms as i64,
                            delivery_filter.map(|d| d.as_str())
                        ],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some((id, ses, delivery_raw, text, created_ms)) = candidate else {
                    tx.commit()?;
                    return Ok(None);
                };
                let lease_expiry_ms = now_ms.saturating_add(ttl_ms) as i64;
                let changed = tx.execute(
                    "UPDATE inbox_items
                     SET status = 'claimed', claimed_by = ?2, lease_expiry_ms = ?3
                     WHERE id = ?1",
                    params![id, claimant, lease_expiry_ms],
                )?;
                tx.commit()?;
                if changed == 0 {
                    return Ok(None);
                }
                let delivery = DeliveryMode::parse(&delivery_raw).ok_or_else(|| {
                    KernelError::InvalidState(format!(
                        "invalid inbox delivery mode `{delivery_raw}`"
                    ))
                })?;
                Ok(Some(InboxItem {
                    id,
                    session_id: ses,
                    delivery,
                    text,
                    status: "claimed".to_owned(),
                    created_ms: created_ms.max(0) as u64,
                }))
            })();
            let _ = reply.send(res);
        }

        DbCommand::SettleClaimedInbox {
            id,
            claimant,
            delivered,
            reply,
        } => {
            let res = if delivered {
                conn.execute(
                    "UPDATE inbox_items SET status = 'delivered', lease_expiry_ms = NULL
                     WHERE id = ?1 AND status = 'claimed' AND claimed_by = ?2",
                    params![id, claimant],
                )
            } else {
                conn.execute(
                    "UPDATE inbox_items SET status = 'pending', claimed_by = NULL, lease_expiry_ms = NULL
                     WHERE id = ?1 AND status = 'claimed' AND claimed_by = ?2",
                    params![id, claimant],
                )
            }
            .map(|n| n > 0)
            .map_err(KernelError::from);
            let _ = reply.send(res);
        }

        DbCommand::DeleteTask { id, reply } => {
            let res = conn
                .execute("DELETE FROM tasks WHERE id = ?1", params![id])
                .map(|n| n > 0)
                .map_err(KernelError::from);
            let _ = reply.send(res);
        }

        DbCommand::ListTasks {
            session_id,
            state,
            reply,
        } => {
            let _ = reply.send(db_list_tasks(conn, session_id.as_deref(), state.as_deref()));
        }

        DbCommand::GetAwakeable {
            awakeable_id,
            reply,
        } => {
            let _ = reply.send(db_get_awakeable(conn, &awakeable_id));
        }

        DbCommand::PutArtifact {
            content,
            created_ms,
            reply,
        } => {
            let res = (|| -> Result<String, KernelError> {
                let uri = format!("cas://{}", sha256_hex(&content));
                let size_bytes = content.len() as i64;
                conn.execute(
                    "INSERT OR IGNORE INTO artifacts (uri, content, size_bytes, created_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![uri, content, size_bytes, created_ms as i64],
                )?;
                Ok(uri)
            })();
            let _ = reply.send(res);
        }

        DbCommand::GetArtifact { uri, reply } => {
            let _ = reply.send(db_get_artifact(conn, &uri));
        }

        DbCommand::PutLcmNode { node, reply } => {
            let res = (|| -> Result<(), KernelError> {
                let child_ids_json = serde_json::to_string(&node.child_ids)?;
                conn.execute(
                    "INSERT OR REPLACE INTO lcm_nodes
                     (node_id, session_id, depth, summary, child_ids_json, raw_artifact_uri, token_estimate, created_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        node.node_id,
                        node.session_id,
                        node.depth as i64,
                        node.summary,
                        child_ids_json,
                        node.raw_artifact_uri,
                        node.token_estimate as i64,
                        node.created_ms as i64,
                    ],
                )?;
                Ok(())
            })();
            let _ = reply.send(res);
        }

        DbCommand::GetLcmNode { node_id, reply } => {
            let _ = reply.send(db_get_lcm_node(conn, &node_id));
        }

        DbCommand::ListLcmNodes { session_id, reply } => {
            let _ = reply.send(db_list_lcm_nodes(conn, &session_id));
        }

        DbCommand::PutTuple { tuple, reply } => {
            let res = (|| -> Result<(), KernelError> {
                let payload_json = serde_json::to_string(&tuple.payload)?;
                conn.execute(
                    "INSERT OR REPLACE INTO blackboard_tuples
                     (id, space, kind, payload_json, owner, expires_ms, created_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        tuple.id,
                        tuple.space,
                        tuple.kind,
                        payload_json,
                        tuple.owner,
                        tuple.expires_ms as i64,
                        tuple.created_ms as i64,
                    ],
                )?;
                Ok(())
            })();
            let _ = reply.send(res);
        }

        DbCommand::QueryTuples {
            space,
            kind,
            now_ms,
            reply,
        } => {
            let _ = reply.send(db_query_tuples(conn, &space, kind.as_deref(), now_ms));
        }

        DbCommand::DeleteTuple { id, reply } => {
            let res = (|| -> Result<(), KernelError> {
                conn.execute("DELETE FROM blackboard_tuples WHERE id = ?1", params![id])?;
                Ok(())
            })();
            let _ = reply.send(res);
        }

        DbCommand::RecordToolReceipt {
            session_id,
            receipt,
            reply,
        } => {
            let res = conn
                .execute(
                    "INSERT OR REPLACE INTO tool_receipts
                     (receipt_id, lease_id, session_id, tool, input_hash, output_hash, ts_ms, ok)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        receipt.receipt_id,
                        receipt.lease_id,
                        session_id,
                        receipt.tool,
                        receipt.input_hash,
                        receipt.output_hash,
                        receipt.ts_ms as i64,
                        i64::from(receipt.ok),
                    ],
                )
                .map(|_| ())
                .map_err(KernelError::from);
            let _ = reply.send(res);
        }

        DbCommand::ListToolReceipts { session_id, reply } => {
            let _ = reply.send(db_list_tool_receipts(conn, &session_id));
        }

        DbCommand::SaveSessionState {
            session_id,
            next_step_seq,
            transcript_json,
            updated_ms,
            reply,
        } => {
            let res = conn
                .execute(
                    "INSERT OR REPLACE INTO session_state
                     (session_id, next_step_seq, transcript_json, updated_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        session_id,
                        next_step_seq as i64,
                        transcript_json,
                        updated_ms as i64
                    ],
                )
                .map(|_| ())
                .map_err(KernelError::from);
            let _ = reply.send(res);
        }

        DbCommand::LoadSessionState { session_id, reply } => {
            let _ = reply.send(db_load_session_state(conn, &session_id));
        }

        DbCommand::ListSessions { limit, reply } => {
            let _ = reply.send(db_list_sessions(conn, limit));
        }

        DbCommand::DeleteSession { session_id, reply } => {
            let res = (|| -> Result<(), KernelError> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

                let mut awakeable_stmt =
                    tx.prepare("SELECT id FROM awakeables WHERE session_id = ?1")?;
                let awakeable_ids = awakeable_stmt
                    .query_map(params![session_id], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                drop(awakeable_stmt);

                let mut deleted: usize = 0;
                deleted += tx.execute(
                    "DELETE FROM journal_events WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM effect_log WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM inbox_items WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM awakeables WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM lcm_nodes WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM tool_receipts WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM session_state WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM session_transcript_entries WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM session_transcript_heads WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM tasks WHERE session_id = ?1",
                    params![session_id],
                )?;
                deleted += tx.execute(
                    "DELETE FROM session_claims WHERE session_id = ?1",
                    params![session_id],
                )?;

                if deleted == 0 {
                    return Err(KernelError::NotFound(format!(
                        "session `{session_id}` not found"
                    )));
                }

                tx.commit()?;

                for id in awakeable_ids {
                    waiters.remove(&id);
                }

                Ok(())
            })();
            let _ = reply.send(res);
        }

        DbCommand::RewindSession {
            session_id,
            target_step_seq,
            reply,
        } => {
            let res = (|| -> Result<u64, KernelError> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let exists = session_exists_tx(&tx, &session_id)?;
                if !exists {
                    return Err(KernelError::NotFound(format!(
                        "session `{session_id}` not found"
                    )));
                }

                let state = load_session_state_tx(&tx, &session_id)?;
                let events = load_session_events_meta_tx(&tx, &session_id)?;
                let resolved_target = resolve_target_step(target_step_seq, state.as_ref(), &events);
                let cutoff = cutoff_for_step(&events, Some(resolved_target));

                let (cutoff_seq, cutoff_ts): (i64, Option<i64>) = match cutoff {
                    Some(c) => (c.seq as i64, Some(c.ts_ms as i64)),
                    None if events.is_empty() => (-1_i64, None),
                    None => (-1_i64, Some(-1_i64)), // target before first event
                };

                tx.execute(
                    "DELETE FROM journal_events WHERE session_id = ?1 AND seq > ?2",
                    params![session_id, cutoff_seq],
                )?;
                tx.execute(
                    "DELETE FROM effect_log WHERE session_id = ?1 AND step_seq > ?2",
                    params![session_id, resolved_target as i64],
                )?;
                // Best-effort: remove session-scoped rows after cutoff timestamp.
                // If there is no event timeline, skip time-based truncation.
                let mut removed_awakeables: Vec<String> = Vec::new();
                if let Some(cutoff_ts) = cutoff_ts {
                    tx.execute(
                        "DELETE FROM inbox_items WHERE session_id = ?1 AND created_ms > ?2",
                        params![session_id, cutoff_ts],
                    )?;
                    let mut awk_stmt = tx.prepare(
                        "SELECT id FROM awakeables WHERE session_id = ?1 AND created_ms > ?2",
                    )?;
                    removed_awakeables = awk_stmt
                        .query_map(params![session_id, cutoff_ts], |row| {
                            row.get::<_, String>(0)
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    drop(awk_stmt);
                    tx.execute(
                        "DELETE FROM awakeables WHERE session_id = ?1 AND created_ms > ?2",
                        params![session_id, cutoff_ts],
                    )?;
                    tx.execute(
                        "DELETE FROM lcm_nodes WHERE session_id = ?1 AND created_ms > ?2",
                        params![session_id, cutoff_ts],
                    )?;
                    tx.execute(
                        "DELETE FROM tool_receipts WHERE session_id = ?1 AND ts_ms > ?2",
                        params![session_id, cutoff_ts],
                    )?;
                }

                if let Some((_, transcript_json)) = state {
                    let next_step_seq = resolved_target.saturating_add(1);
                    let updated_ms = cutoff_ts.unwrap_or_else(|| crate::now_ms() as i64).max(0);
                    tx.execute(
                        "UPDATE session_state
                         SET next_step_seq = ?2, updated_ms = ?3
                         WHERE session_id = ?1",
                        params![session_id, next_step_seq as i64, updated_ms],
                    )?;
                    // transcript_json preserved as-is (minimal rewind); callers may rebuild.
                    let _ = transcript_json;
                }

                tx.commit()?;
                for id in removed_awakeables {
                    waiters.remove(&id);
                }
                Ok(resolved_target)
            })();
            let _ = reply.send(res);
        }

        DbCommand::BranchSession {
            source_session_id,
            new_session_id,
            from_step_seq,
            reply,
        } => {
            let res = (|| -> Result<(), KernelError> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if !session_exists_tx(&tx, &source_session_id)? {
                    return Err(KernelError::NotFound(format!(
                        "session `{source_session_id}` not found"
                    )));
                }
                if session_exists_tx(&tx, &new_session_id)? {
                    return Err(KernelError::InvalidState(format!(
                        "session `{new_session_id}` already exists"
                    )));
                }

                let events = load_session_events_meta_tx(&tx, &source_session_id)?;
                let cutoff = cutoff_for_step(&events, from_step_seq);
                let (event_seq_limit, time_limit): (i64, i64) = match from_step_seq {
                    None => (i64::MAX, i64::MAX), // copy all
                    Some(_) => match cutoff {
                        Some(c) => (c.seq as i64, c.ts_ms as i64),
                        None if events.is_empty() => (-1_i64, i64::MAX), // no timeline; keep time-based rows
                        None => (-1_i64, -1_i64), // target before first event
                    },
                };

                tx.execute(
                    "INSERT INTO journal_events (session_id, epoch, ts_ms, payload_json)
                     SELECT ?2, epoch, ts_ms, payload_json
                     FROM journal_events
                     WHERE session_id = ?1 AND seq <= ?3
                     ORDER BY seq ASC",
                    params![source_session_id, new_session_id, event_seq_limit],
                )?;

                if let Some((next_step_seq, transcript_json)) =
                    load_session_state_tx(&tx, &source_session_id)?
                {
                    let branched_next = match from_step_seq {
                        Some(step) => next_step_seq.min(step.saturating_add(1)),
                        None => next_step_seq,
                    };
                    tx.execute(
                        "INSERT INTO session_state (session_id, next_step_seq, transcript_json, updated_ms)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            new_session_id,
                            branched_next as i64,
                            transcript_json,
                            crate::now_ms() as i64
                        ],
                    )?;
                }

                let effect_step_limit = match from_step_seq {
                    Some(step) => step as i64,
                    None => i64::MAX,
                };
                tx.execute(
                    "INSERT INTO effect_log
                     (session_id, step_seq, op_hash, result_json, ts_ms, state, intent_json)
                     SELECT ?2, step_seq, op_hash, result_json, ts_ms, state, intent_json
                     FROM effect_log
                     WHERE session_id = ?1 AND step_seq <= ?3",
                    params![source_session_id, new_session_id, effect_step_limit],
                )?;

                tx.execute(
                    "INSERT INTO inbox_items (id, session_id, delivery, text, status, created_ms)
                     SELECT ('branched-' || ?2 || '-' || id), ?2, delivery, text, status, created_ms
                     FROM inbox_items
                     WHERE session_id = ?1 AND created_ms <= ?3",
                    params![source_session_id, new_session_id, time_limit],
                )?;

                tx.execute(
                    "INSERT INTO awakeables (id, session_id, label, status, payload_json, created_ms, resolved_ms)
                     SELECT ('branched-' || ?2 || '-' || id), ?2, label, status, payload_json, created_ms, resolved_ms
                     FROM awakeables
                     WHERE session_id = ?1 AND created_ms <= ?3",
                    params![source_session_id, new_session_id, time_limit],
                )?;

                tx.execute(
                    "INSERT INTO lcm_nodes (node_id, session_id, depth, summary, child_ids_json, raw_artifact_uri, token_estimate, created_ms)
                     SELECT ('branched-' || ?2 || '-' || node_id), ?2, depth, summary, child_ids_json, raw_artifact_uri, token_estimate, created_ms
                     FROM lcm_nodes
                     WHERE session_id = ?1 AND created_ms <= ?3",
                    params![source_session_id, new_session_id, time_limit],
                )?;

                tx.execute(
                    "INSERT INTO tool_receipts (receipt_id, lease_id, session_id, tool, input_hash, output_hash, ts_ms, ok)
                     SELECT ('branched-' || ?2 || '-' || receipt_id), lease_id, ?2, tool, input_hash, output_hash, ts_ms, ok
                     FROM tool_receipts
                     WHERE session_id = ?1 AND ts_ms <= ?3",
                    params![source_session_id, new_session_id, time_limit],
                )?;

                tx.commit()?;
                Ok(())
            })();
            let _ = reply.send(res);
        }

        DbCommand::AppendTranscriptEntry {
            session_id,
            entry_id,
            kind,
            payload_json,
            ts_ms,
            reply,
        } => {
            let res = (|| -> Result<TranscriptEntry, KernelError> {
                let payload: serde_json::Value = serde_json::from_str(&payload_json)?;
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let requested_id = entry_id.unwrap_or_else(|| format!("tx-{}", Uuid::new_v4()));

                if let Some(existing) = load_transcript_entry(&tx, &requested_id)? {
                    if existing.session_id != session_id {
                        return Err(KernelError::InvalidState(format!(
                            "transcript entry `{requested_id}` belongs to session `{}`",
                            existing.session_id
                        )));
                    }
                    tx.commit()?;
                    return Ok(existing.entry);
                }

                let parent_id = transcript_leaf(&tx, &session_id)?;
                if let Some(parent) = parent_id.as_deref()
                    && load_transcript_entry(&tx, parent)?.is_none()
                {
                    return Err(KernelError::InvalidState(format!(
                        "transcript leaf `{parent}` is missing"
                    )));
                }

                tx.execute(
                    "INSERT INTO session_transcript_entries
                     (id, session_id, parent_id, kind, ts_ms, payload_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        requested_id,
                        session_id,
                        parent_id,
                        kind.as_str(),
                        ts_ms as i64,
                        payload_json
                    ],
                )?;

                tx.execute(
                    "INSERT INTO session_transcript_heads (session_id, leaf_id, updated_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(session_id) DO UPDATE SET leaf_id = ?2, updated_ms = ?3",
                    params![session_id, requested_id, ts_ms as i64],
                )?;

                tx.commit()?;

                Ok(TranscriptEntry {
                    id: requested_id,
                    parent_id,
                    kind,
                    ts_ms,
                    payload,
                })
            })();
            let _ = reply.send(res);
        }

        DbCommand::BranchTranscript {
            session_id,
            entry_id,
            reply,
        } => {
            let res = (|| -> Result<(), KernelError> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(existing) = load_transcript_entry(&tx, &entry_id)? else {
                    return Err(KernelError::NotFound(format!(
                        "transcript entry `{entry_id}` not found"
                    )));
                };
                if existing.session_id != session_id {
                    return Err(KernelError::NotFound(format!(
                        "transcript entry `{entry_id}` not found"
                    )));
                }
                tx.execute(
                    "INSERT INTO session_transcript_heads (session_id, leaf_id, updated_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(session_id) DO UPDATE SET leaf_id = ?2, updated_ms = ?3",
                    params![session_id, entry_id, crate::now_ms() as i64],
                )?;
                tx.commit()?;
                Ok(())
            })();
            let _ = reply.send(res);
        }

        DbCommand::ReadTranscriptPath {
            session_id,
            leaf_id,
            reply,
        } => {
            let _ = reply.send(db_read_transcript_path(
                conn,
                &session_id,
                leaf_id.as_deref(),
            ));
        }

        DbCommand::TranscriptLeaf { session_id, reply } => {
            let res = transcript_leaf(conn, &session_id);
            let _ = reply.send(res);
        }

        DbCommand::ClaimSessionExecution {
            session_id,
            run_id,
            claimed_ms,
            reply,
        } => {
            let res = (|| -> Result<bool, KernelError> {
                let lease_expiry = claimed_ms
                    .saturating_add(DEFAULT_CLAIM_LEASE_MS)
                    .min(i64::MAX as u64) as i64;
                let changed = conn.execute(
                    "INSERT OR IGNORE INTO session_claims (session_id, run_id, claimed_ms, lease_expiry)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![session_id, run_id, claimed_ms as i64, lease_expiry],
                )?;
                Ok(changed > 0)
            })();
            let _ = reply.send(res);
        }

        DbCommand::ReleaseSessionExecution {
            session_id,
            run_id,
            reply,
        } => {
            let res = (|| -> Result<bool, KernelError> {
                let changed = conn.execute(
                    "DELETE FROM session_claims WHERE session_id = ?1 AND run_id = ?2",
                    params![session_id, run_id],
                )?;
                Ok(changed > 0)
            })();
            let _ = reply.send(res);
        }

        DbCommand::ListSuspendedSessions { reply } => {
            let _ = reply.send(db_list_suspended_sessions(conn));
        }

        DbCommand::ForceReleaseStaleClaim { session_id, reply } => {
            let res = (|| -> Result<bool, KernelError> {
                let changed = conn.execute(
                    "DELETE FROM session_claims WHERE session_id = ?1",
                    params![session_id],
                )?;
                Ok(changed > 0)
            })();
            let _ = reply.send(res);
        }

        DbCommand::SuspendSessionClaim {
            session_id,
            now_ms,
            reply,
        } => {
            let res = (|| -> Result<bool, KernelError> {
                let changed = conn.execute(
                    "UPDATE session_claims SET time_suspended = ?1 WHERE session_id = ?2",
                    params![now_ms as i64, session_id],
                )?;
                Ok(changed > 0)
            })();
            let _ = reply.send(res);
        }

        DbCommand::SweepExpiredSessionClaims { now_ms, reply } => {
            let res = (|| -> Result<usize, KernelError> {
                let deleted = conn.execute(
                    "DELETE FROM session_claims
                     WHERE lease_expiry IS NOT NULL AND lease_expiry <= ?1",
                    params![now_ms as i64],
                )?;
                Ok(deleted)
            })();
            let _ = reply.send(res);
        }

        #[cfg(test)]
        DbCommand::StallWriter { duration, reply } => {
            std::thread::sleep(duration);
            let _ = reply.send(());
        }

        DbCommand::Shutdown { .. } => {}
    }
}

fn db_list_events(
    conn: &Connection,
    session_id: &str,
    since_seq: u64,
) -> Result<Vec<Event>, KernelError> {
    let mut stmt = conn.prepare(
        "SELECT seq, session_id, epoch, ts_ms, payload_json
         FROM journal_events
         WHERE session_id = ?1 AND seq > ?2
         ORDER BY seq ASC",
    )?;
    let rows = stmt.query_map(params![session_id, since_seq as i64], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;

    let mut events = Vec::new();
    for row in rows {
        let (seq, ses, epoch, ts_ms, payload_json) = row?;
        let msg: EventMsg = serde_json::from_str(&payload_json)?;
        events.push(Event {
            seq: seq.max(0) as u64,
            session_id: ses,
            epoch: epoch.max(0) as u64,
            ts_ms: ts_ms.max(0) as u64,
            msg,
        });
    }
    Ok(events)
}

fn db_lookup_effect(
    conn: &Connection,
    session_id: &str,
    step_seq: u64,
    op_hash: &str,
) -> Result<Option<String>, KernelError> {
    conn.query_row(
        "SELECT result_json FROM effect_log
         WHERE session_id = ?1 AND step_seq = ?2 AND op_hash = ?3
         AND state = 'settled'",
        params![session_id, step_seq as i64, op_hash],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(KernelError::from)
}

fn db_list_due_awakeables(
    conn: &Connection,
    now_ms: u64,
    session_id: Option<&str>,
    label_prefix: Option<&str>,
) -> Result<Vec<AwakeableRecord>, KernelError> {
    let prefix = label_prefix.map(|p| format!("{p}%"));
    let mut stmt = conn.prepare(
        "SELECT id, session_id, label, status, payload_json, created_ms, resolved_ms, due_ms
         FROM awakeables
         WHERE status = 'pending'
           AND due_ms IS NOT NULL
           AND due_ms <= ?1
           AND (?2 IS NULL OR session_id = ?2)
           AND (?3 IS NULL OR label LIKE ?3 ESCAPE '\\')
         ORDER BY due_ms ASC, created_ms ASC, rowid ASC",
    )?;
    let rows = stmt.query_map(
        params![now_ms as i64, session_id, prefix],
        awakeable_record_from_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn db_get_task(conn: &Connection, id: &str) -> Result<Option<TaskRecord>, KernelError> {
    conn.query_row(
        "SELECT id, session_id, title, kind, state, progress, result_json, error, created_ms, updated_ms
         FROM tasks WHERE id = ?1",
        params![id],
        row_to_task,
    )
    .optional()
    .map_err(KernelError::from)
}

fn db_list_tasks(
    conn: &Connection,
    session_id: Option<&str>,
    state: Option<&str>,
) -> Result<Vec<TaskRecord>, KernelError> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, title, kind, state, progress, result_json, error, created_ms, updated_ms
         FROM tasks
         WHERE (?1 IS NULL OR session_id = ?1) AND (?2 IS NULL OR state = ?2)
         ORDER BY updated_ms ASC",
    )?;
    let rows = stmt
        .query_map(params![session_id, state], row_to_task)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn db_get_awakeable(
    conn: &Connection,
    awakeable_id: &str,
) -> Result<Option<AwakeableRecord>, KernelError> {
    conn.query_row(
        "SELECT id, session_id, label, status, payload_json, created_ms, resolved_ms, due_ms
         FROM awakeables WHERE id = ?1",
        params![awakeable_id],
        awakeable_record_from_row,
    )
    .optional()
    .map_err(KernelError::from)
}

fn db_get_artifact(conn: &Connection, uri: &str) -> Result<Option<Vec<u8>>, KernelError> {
    conn.query_row(
        "SELECT content FROM artifacts WHERE uri = ?1",
        params![uri],
        |row| row.get::<_, Vec<u8>>(0),
    )
    .optional()
    .map_err(KernelError::from)
}

fn db_get_lcm_node(conn: &Connection, node_id: &str) -> Result<Option<LcmNodeRecord>, KernelError> {
    let row = conn
        .query_row(
            "SELECT node_id, session_id, depth, summary, child_ids_json, raw_artifact_uri, token_estimate, created_ms
             FROM lcm_nodes WHERE node_id = ?1",
            params![node_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            },
        )
        .optional()?;

    match row {
        None => Ok(None),
        Some((
            node_id,
            session_id,
            depth,
            summary,
            child_ids_json,
            raw_artifact_uri,
            token_estimate,
            created_ms,
        )) => {
            let child_ids: Vec<String> = serde_json::from_str(&child_ids_json)?;
            Ok(Some(LcmNodeRecord {
                node_id,
                session_id,
                depth: depth.max(0) as u32,
                summary,
                child_ids,
                raw_artifact_uri,
                token_estimate: token_estimate.max(0) as u64,
                created_ms: created_ms.max(0) as u64,
            }))
        }
    }
}

fn db_list_lcm_nodes(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<LcmNodeRecord>, KernelError> {
    let mut stmt = conn.prepare(
        "SELECT node_id, session_id, depth, summary, child_ids_json, raw_artifact_uri, token_estimate, created_ms
         FROM lcm_nodes
         WHERE session_id = ?1
         ORDER BY depth ASC, created_ms ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, i64>(7)?,
        ))
    })?;

    let mut nodes = Vec::new();
    for row in rows {
        let (
            node_id,
            session_id,
            depth,
            summary,
            child_ids_json,
            raw_artifact_uri,
            token_estimate,
            created_ms,
        ) = row?;
        let child_ids: Vec<String> = serde_json::from_str(&child_ids_json)?;
        nodes.push(LcmNodeRecord {
            node_id,
            session_id,
            depth: depth.max(0) as u32,
            summary,
            child_ids,
            raw_artifact_uri,
            token_estimate: token_estimate.max(0) as u64,
            created_ms: created_ms.max(0) as u64,
        });
    }
    Ok(nodes)
}

fn db_query_tuples(
    conn: &Connection,
    space: &str,
    kind: Option<&str>,
    now_ms: u64,
) -> Result<Vec<BlackboardTuple>, KernelError> {
    let mut stmt = match kind {
        Some(_) => conn.prepare(
            "SELECT id, space, kind, payload_json, owner, expires_ms, created_ms
             FROM blackboard_tuples
             WHERE space = ?1 AND expires_ms > ?2 AND kind = ?3
             ORDER BY created_ms ASC",
        )?,
        None => conn.prepare(
            "SELECT id, space, kind, payload_json, owner, expires_ms, created_ms
             FROM blackboard_tuples
             WHERE space = ?1 AND expires_ms > ?2
             ORDER BY created_ms ASC",
        )?,
    };

    let map_row = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
        ))
    };

    let rows = match kind {
        Some(k) => stmt.query_map(params![space, now_ms as i64, k], map_row)?,
        None => stmt.query_map(params![space, now_ms as i64], map_row)?,
    };

    let mut tuples = Vec::new();
    for row in rows {
        let (id, space, kind, payload_json, owner, expires_ms, created_ms) = row?;
        let payload: serde_json::Value = serde_json::from_str(&payload_json)?;
        tuples.push(BlackboardTuple {
            id,
            space,
            kind,
            payload,
            owner,
            expires_ms: expires_ms.max(0) as u64,
            created_ms: created_ms.max(0) as u64,
        });
    }
    Ok(tuples)
}

fn db_list_tool_receipts(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<ToolReceipt>, KernelError> {
    let mut stmt = conn.prepare(
        "SELECT receipt_id, lease_id, tool, input_hash, output_hash, ts_ms, ok
         FROM tool_receipts
         WHERE session_id = ?1
         ORDER BY ts_ms ASC, rowid ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;

    let mut receipts = Vec::new();
    for row in rows {
        let (receipt_id, lease_id, tool, input_hash, output_hash, ts_ms, ok) = row?;
        receipts.push(ToolReceipt {
            receipt_id,
            lease_id,
            tool,
            input_hash,
            output_hash,
            ts_ms: ts_ms.max(0) as u64,
            ok: ok != 0,
        });
    }
    Ok(receipts)
}

fn db_load_session_state(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<(u64, String)>, KernelError> {
    conn.query_row(
        "SELECT next_step_seq, transcript_json
         FROM session_state
         WHERE session_id = ?1",
        params![session_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )
    .optional()
    .map(|opt| opt.map(|(seq, json)| (seq.max(0) as u64, json)))
    .map_err(KernelError::from)
}

fn db_list_sessions(conn: &Connection, limit: usize) -> Result<Vec<SessionSummary>, KernelError> {
    let capped = limit.max(1) as i64;
    let mut stmt = conn.prepare(
        "SELECT session_id, COUNT(*), MAX(ts_ms)
         FROM journal_events
         GROUP BY session_id
         ORDER BY MAX(ts_ms) DESC, MAX(seq) DESC
         LIMIT ?1",
    )?;
    let mut preview_stmt = conn.prepare(
        "SELECT payload_json
         FROM journal_events
         WHERE session_id = ?1
         ORDER BY seq ASC
         LIMIT 24",
    )?;
    let rows = stmt.query_map(params![capped], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;

    let mut sessions = Vec::new();
    for row in rows {
        let (session_id, count, last_ts) = row?;
        let raw_events = preview_stmt
            .query_map(params![&session_id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let preview = extract_session_preview(&session_id, &raw_events);
        sessions.push(SessionSummary {
            session_id,
            event_count: count.max(0) as u64,
            last_ts_ms: last_ts.max(0) as u64,
            preview,
        });
    }
    Ok(sessions)
}

fn db_read_transcript_path(
    conn: &Connection,
    session_id: &str,
    leaf_id: Option<&str>,
) -> Result<Vec<TranscriptEntry>, KernelError> {
    let leaf = match leaf_id {
        Some(id) => Some(id.to_owned()),
        None => transcript_leaf(conn, session_id)?,
    };
    read_transcript_path(conn, session_id, leaf.as_deref())
}

fn db_list_suspended_sessions(
    conn: &Connection,
) -> Result<Vec<SuspendedSessionClaim>, KernelError> {
    let mut stmt = conn.prepare(
        "SELECT session_id, run_id, claimed_ms
         FROM session_claims
         ORDER BY claimed_ms ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            let session_id: String = row.get(0)?;
            let run_id: String = row.get(1)?;
            let claimed_ms: i64 = row.get(2)?;
            Ok((session_id, run_id, claimed_ms.max(0) as u64))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[derive(Debug, Clone, Copy)]
struct EventMeta {
    seq: u64,
    ts_ms: u64,
    step: Option<u64>,
    is_step_started: bool,
}

fn session_exists_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
) -> Result<bool, KernelError> {
    let has_state = tx
        .query_row(
            "SELECT 1 FROM session_state WHERE session_id = ?1 LIMIT 1",
            params![session_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if has_state {
        return Ok(true);
    }
    let has_event = tx
        .query_row(
            "SELECT 1 FROM journal_events WHERE session_id = ?1 LIMIT 1",
            params![session_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    Ok(has_event)
}

fn load_session_state_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
) -> Result<Option<(u64, String)>, KernelError> {
    tx.query_row(
        "SELECT next_step_seq, transcript_json FROM session_state WHERE session_id = ?1",
        params![session_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )
    .optional()
    .map(|opt| opt.map(|(seq, json)| (seq.max(0) as u64, json)))
    .map_err(KernelError::from)
}

fn load_session_events_meta_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
) -> Result<Vec<EventMeta>, KernelError> {
    let mut stmt = tx.prepare(
        "SELECT seq, ts_ms, payload_json
         FROM journal_events
         WHERE session_id = ?1
         ORDER BY seq ASC",
    )?;
    let rows = stmt.query_map(params![session_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (seq, ts_ms, payload_json) = row?;
        let msg: EventMsg = serde_json::from_str(&payload_json)?;
        let (step, is_step_started) = match msg {
            EventMsg::StepStarted { step } => (Some(step as u64), true),
            _ => (None, false),
        };
        out.push(EventMeta {
            seq: seq.max(0) as u64,
            ts_ms: ts_ms.max(0) as u64,
            step,
            is_step_started,
        });
    }
    Ok(out)
}

fn resolve_target_step(
    target_step_seq: Option<u64>,
    state: Option<&(u64, String)>,
    events: &[EventMeta],
) -> u64 {
    if let Some(target) = target_step_seq {
        return target;
    }
    if let Some((next_step_seq, _)) = state {
        return next_step_seq.saturating_sub(1);
    }
    // Fallback: last step seen in events, else 0.
    events.iter().filter_map(|e| e.step).max().unwrap_or(0)
}

fn cutoff_for_step(events: &[EventMeta], target_step_seq: Option<u64>) -> Option<EventMeta> {
    if events.is_empty() {
        return None;
    }
    let Some(target) = target_step_seq else {
        return events.last().copied();
    };

    let mut current_step: Option<u64> = None;
    let mut last_kept: Option<EventMeta> = None;
    for ev in events {
        if ev.is_step_started {
            current_step = ev.step;
        }
        let event_step = ev.step.or(current_step);
        let allowed = match event_step {
            Some(step) => step <= target,
            // Pre-step events (before any StepStarted) are kept.
            None => true,
        };
        if allowed {
            last_kept = Some(*ev);
            // If this was a StepFinished, don't change current_step; next StepStarted will.
        } else {
            // First disallowed event: stop.
            break;
        }
    }
    last_kept
}

fn extract_session_preview(session_id: &str, raw_events: &[String]) -> String {
    let mut text_buf = String::new();
    let mut fallback: Option<String> = None;

    for raw in raw_events {
        let Ok(msg) = serde_json::from_str::<EventMsg>(raw) else {
            continue;
        };
        match msg {
            EventMsg::TextDelta { text } => {
                text_buf.push_str(&text);
                if text_buf.len() >= 120 {
                    break;
                }
            }
            EventMsg::ToolCallStarted { tool, summary, .. } if fallback.is_none() => {
                fallback = Some(match summary {
                    Some(s) if !s.trim().is_empty() => format!("{tool}: {s}"),
                    _ => tool,
                });
            }
            EventMsg::Error { message } if fallback.is_none() => {
                fallback = Some(message);
            }
            _ => {}
        }
    }

    let raw_preview = text_buf
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned)
        .or(fallback)
        .unwrap_or_else(|| session_id.to_owned());

    let mut clipped = String::new();
    for (idx, ch) in raw_preview.chars().enumerate() {
        if idx >= 64 {
            clipped.push('…');
            break;
        }
        clipped.push(ch);
    }
    clipped
}

struct TranscriptEntryRow {
    session_id: String,
    entry: TranscriptEntry,
}

fn load_transcript_entry(
    conn: &Connection,
    entry_id: &str,
) -> Result<Option<TranscriptEntryRow>, KernelError> {
    let row = conn
        .query_row(
            "SELECT session_id, parent_id, kind, ts_ms, payload_json
             FROM session_transcript_entries
             WHERE id = ?1",
            params![entry_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;

    let Some((session_id, parent_id, kind, ts_ms, payload_json)) = row else {
        return Ok(None);
    };
    let kind = TranscriptEntryKind::parse(&kind).ok_or_else(|| {
        KernelError::InvalidState(format!("invalid transcript entry kind `{kind}`"))
    })?;

    Ok(Some(TranscriptEntryRow {
        session_id,
        entry: TranscriptEntry {
            id: entry_id.to_owned(),
            parent_id,
            kind,
            ts_ms: ts_ms.max(0) as u64,
            payload: serde_json::from_str(&payload_json)?,
        },
    }))
}

fn transcript_leaf(conn: &Connection, session_id: &str) -> Result<Option<String>, KernelError> {
    conn.query_row(
        "SELECT leaf_id FROM session_transcript_heads WHERE session_id = ?1",
        params![session_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map(|opt| opt.flatten())
    .map_err(KernelError::from)
}

fn read_transcript_path(
    conn: &Connection,
    session_id: &str,
    leaf_id: Option<&str>,
) -> Result<Vec<TranscriptEntry>, KernelError> {
    let Some(mut current) = leaf_id.map(str::to_owned) else {
        return Ok(Vec::new());
    };

    let mut path = Vec::new();
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(current.clone()) {
            return Err(KernelError::InvalidState(format!(
                "transcript path revisits entry `{current}`"
            )));
        }
        let Some(row) = load_transcript_entry(conn, &current)? else {
            return Err(KernelError::NotFound(format!(
                "transcript entry `{current}` not found"
            )));
        };
        if row.session_id != session_id {
            return Err(KernelError::NotFound(format!(
                "transcript entry `{current}` not found"
            )));
        }
        let parent_id = row.entry.parent_id.clone();
        path.push(row.entry);
        match parent_id {
            Some(parent) => current = parent,
            None => break,
        }
    }

    path.reverse();
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn wal_actor_handles_concurrent_event_appends_and_lists() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kernel.db");
        let store = KernelStore::open(&db_path).await.unwrap();

        let mut handles = Vec::new();
        for task_id in 0..8u64 {
            let s = store.clone();
            handles.push(tokio::spawn(async move {
                for step in 0..10u32 {
                    s.append_event(
                        "ses-concurrent",
                        task_id,
                        1_000 + u64::from(step),
                        &EventMsg::StepStarted { step },
                    )
                    .await
                    .unwrap();
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let events = store.list_events("ses-concurrent", 0).await.unwrap();
        assert_eq!(events.len(), 80);
        // Strictly ascending sequences
        for pair in events.windows(2) {
            assert!(pair[0].seq < pair[1].seq);
        }
        let tail = store
            .list_events("ses-concurrent", events[74].seq)
            .await
            .unwrap();
        assert_eq!(tail.len(), 5);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn effect_intent_is_durable_and_a_duplicate_begin_does_not_start_again() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let intent = serde_json::json!({"tool": "fs.write", "args": {"path": "main.rs"}});

        let started = store
            .begin_effect("ses-effect", 4, "effect-1", &intent, 5_000)
            .await
            .unwrap();
        let EffectRegistration::Started(entry) = started else {
            panic!("first begin must start the effect");
        };
        assert_eq!(entry.state, EffectState::Pending);
        assert_eq!(entry.intent, intent);
        assert_eq!(entry.result, None);

        let persisted = store
            .lookup_effect_entry("ses-effect", 4, "effect-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.state, EffectState::Pending);
        assert_eq!(persisted.intent, intent);

        let duplicate = store
            .begin_effect("ses-effect", 4, "effect-1", &intent, 5_001)
            .await
            .unwrap();
        let EffectRegistration::Existing(entry) = duplicate else {
            panic!("duplicate begin must expose the existing effect");
        };
        assert_eq!(entry.state, EffectState::Pending);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn one_idempotency_key_settles_once_and_preserves_the_first_result() {
        let store = KernelStore::open_in_memory().await.unwrap();
        store
            .begin_effect(
                "ses-effect",
                4,
                "effect-1",
                &serde_json::json!({"tool": "fs.write"}),
                5_000,
            )
            .await
            .unwrap();

        let settled = store
            .settle_effect(
                "ses-effect",
                4,
                "effect-1",
                &serde_json::json!({"text": "first", "is_error": false}),
                5_001,
            )
            .await
            .unwrap();
        assert_eq!(settled.state, EffectState::Settled);
        assert_eq!(
            settled.result,
            Some(serde_json::json!({"text": "first", "is_error": false}))
        );

        let duplicate = store
            .settle_effect(
                "ses-effect",
                4,
                "effect-1",
                &serde_json::json!({"text": "second", "is_error": false}),
                5_002,
            )
            .await
            .unwrap();
        assert_eq!(duplicate.state, EffectState::Settled);
        assert_eq!(
            duplicate.result,
            Some(serde_json::json!({"text": "first", "is_error": false}))
        );

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unknown_effect_is_never_promoted_to_settled() {
        let store = KernelStore::open_in_memory().await.unwrap();
        store
            .begin_effect(
                "ses-effect",
                4,
                "effect-1",
                &serde_json::json!({"tool": "fs.write"}),
                5_000,
            )
            .await
            .unwrap();

        let unknown = store
            .mark_effect_unknown(
                "ses-effect",
                4,
                "effect-1",
                &serde_json::json!({"reason": "tool outcome was not established"}),
                5_001,
            )
            .await
            .unwrap();
        assert_eq!(unknown.state, EffectState::Unknown);

        let settled = store
            .settle_effect(
                "ses-effect",
                4,
                "effect-1",
                &serde_json::json!({"text": "must not settle", "is_error": false}),
                5_002,
            )
            .await
            .unwrap();
        assert_eq!(settled.state, EffectState::Unknown);
        assert_eq!(
            settled.result,
            Some(serde_json::json!({"reason": "tool outcome was not established"}))
        );

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn effect_log_provides_crash_replay_idempotency() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("effects.db");

        {
            let store = KernelStore::open(&db_path).await.unwrap();
            assert_eq!(
                store.lookup_effect("ses-1", 4, "hash-abc").await.unwrap(),
                None
            );
            store
                .record_effect("ses-1", 4, "hash-abc", r#"{"ok":true}"#, 5_000)
                .await
                .unwrap();
            // Recording duplicate is idempotent and preserves original result
            store
                .record_effect("ses-1", 4, "hash-abc", r#"{"ok":false}"#, 6_000)
                .await
                .unwrap();
            store.shutdown().await.unwrap();
        }

        // Reopen simulates crash recovery
        let reopened = KernelStore::open(&db_path).await.unwrap();
        assert_eq!(
            reopened
                .lookup_effect("ses-1", 4, "hash-abc")
                .await
                .unwrap(),
            Some(r#"{"ok":true}"#.to_owned())
        );
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn awakeables_persist_across_reopen_and_wake_live_waiters() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("awakeables.db");

        let awakeable_id = {
            let store = KernelStore::open(&db_path).await.unwrap();
            let id = store
                .create_awakeable("ses-1", "human-approval", 1_000)
                .await
                .unwrap();
            store.shutdown().await.unwrap();
            id
        };

        // Reopen and test live async wake
        let store = KernelStore::open(&db_path).await.unwrap();
        let waiter_store = store.clone();
        let wait_id = awakeable_id.clone();
        let waiter = tokio::spawn(async move { waiter_store.await_awakeable(&wait_id).await });

        // Give waiter a moment to register in the actor
        tokio::time::sleep(Duration::from_millis(20)).await;

        let resolved = store
            .resolve_awakeable(&awakeable_id, serde_json::json!({"approved": true}), 2_000)
            .await
            .unwrap();
        assert!(resolved);

        // Resolving a second time returns false
        let resolved_again = store
            .resolve_awakeable(&awakeable_id, serde_json::json!({"approved": false}), 3_000)
            .await
            .unwrap();
        assert!(!resolved_again);

        let payload = timeout(Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(payload, serde_json::json!({"approved": true}));

        // Awaiting an already-resolved awakeable returns immediately even after reopen
        store.shutdown().await.unwrap();
        let reopened = KernelStore::open(&db_path).await.unwrap();
        let cached = reopened.await_awakeable(&awakeable_id).await.unwrap();
        assert_eq!(cached, serde_json::json!({"approved": true}));
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn inbox_steer_queue_and_cancel_semantics() {
        let store = KernelStore::open_in_memory().await.unwrap();
        store
            .enqueue_inbox("m1", "ses-1", DeliveryMode::Queue, "first queued", 100)
            .await
            .unwrap();
        store
            .enqueue_inbox("m2", "ses-1", DeliveryMode::Steer, "urgent steer", 101)
            .await
            .unwrap();
        store
            .enqueue_inbox("m3", "ses-1", DeliveryMode::Queue, "to cancel", 102)
            .await
            .unwrap();

        assert!(store.cancel_inbox("m3").await.unwrap());
        // Cancelling already-cancelled item returns false
        assert!(!store.cancel_inbox("m3").await.unwrap());

        // Drain only steer messages
        let steers = store
            .drain_inbox("ses-1", Some(DeliveryMode::Steer))
            .await
            .unwrap();
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0].id, "m2");
        assert_eq!(steers[0].status, "delivered");

        // Cancelling already-delivered item returns false
        assert!(!store.cancel_inbox("m2").await.unwrap());

        // Drain remaining pending items
        let rest = store.drain_inbox("ses-1", None).await.unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, "m1");

        // Nothing left to drain
        assert!(store.drain_inbox("ses-1", None).await.unwrap().is_empty());
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cas_artifacts_deduplicate_and_retrieve() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let uri1 = store.put_artifact(b"hello world").await.unwrap();
        let uri2 = store.put_artifact(b"hello world").await.unwrap();
        assert_eq!(uri1, uri2);
        assert!(uri1.starts_with("cas://"));

        assert_eq!(
            store.get_artifact(&uri1).await.unwrap(),
            Some(b"hello world".to_vec())
        );
        assert_eq!(store.get_artifact("cas://missing").await.unwrap(), None);
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn lcm_nodes_and_blackboard_tuples_persist_and_filter() {
        let store = KernelStore::open_in_memory().await.unwrap();
        let node = LcmNodeRecord {
            node_id: "lcm-1".into(),
            session_id: "ses-1".into(),
            depth: 1,
            summary: "folded 12 messages".into(),
            child_ids: vec!["lcm-0a".into(), "lcm-0b".into()],
            raw_artifact_uri: "cas://deadbeef".into(),
            token_estimate: 256,
            created_ms: 1_000,
        };
        store.put_lcm_node(node.clone()).await.unwrap();
        assert_eq!(
            store.get_lcm_node("lcm-1").await.unwrap(),
            Some(node.clone())
        );
        assert_eq!(store.list_lcm_nodes("ses-1").await.unwrap(), vec![node]);

        store
            .put_tuple(BlackboardTuple {
                id: "t1".into(),
                space: "hive-1".into(),
                kind: "finding".into(),
                payload: serde_json::json!({"ok": true}),
                owner: "agent-a".into(),
                expires_ms: 5_000,
                created_ms: 1_000,
            })
            .await
            .unwrap();
        store
            .put_tuple(BlackboardTuple {
                id: "t2".into(),
                space: "hive-1".into(),
                kind: "status".into(),
                payload: serde_json::json!({"step": 2}),
                owner: "agent-b".into(),
                expires_ms: 2_000,
                created_ms: 1_100,
            })
            .await
            .unwrap();

        let all_at_1500 = store.query_tuples("hive-1", None, 1_500).await.unwrap();
        assert_eq!(all_at_1500.len(), 2);

        let findings_at_3000 = store
            .query_tuples("hive-1", Some("finding"), 3_000)
            .await
            .unwrap();
        assert_eq!(findings_at_3000.len(), 1);
        assert_eq!(findings_at_3000[0].id, "t1");

        // Expired at 5_000
        assert!(
            store
                .query_tuples("hive-1", None, 5_000)
                .await
                .unwrap()
                .is_empty()
        );

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn put_artifact_and_record_effect_redact_secrets_before_persisting() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("redact-store.db");
        let store = KernelStore::open(&db_path).await.unwrap();

        let artifact_uri = store
            .put_artifact(b"Authorization: Bearer tok_artifact_secret_123\nAKIAIOSFODNN7EXAMPLE")
            .await
            .unwrap();
        let raw_uri = store
            .put_artifact_raw(b"Bearer raw_non_secret_blob_123")
            .await
            .unwrap();

        store
            .record_effect(
                "ses-redact",
                1,
                "op-1",
                r#"{"api_key":"sk-live-secret-999","output":"xoxb-12345-67890-abcdef"}"#,
                1_000,
            )
            .await
            .unwrap();

        store
            .append_event(
                "ses-redact",
                1,
                1_001,
                &EventMsg::Error {
                    message: "failed with sk-ant-api03-verysecretkey".into(),
                },
            )
            .await
            .unwrap();

        let stored_artifact = store.get_artifact(&artifact_uri).await.unwrap().unwrap();
        let artifact_text = String::from_utf8(stored_artifact).unwrap();
        assert!(!artifact_text.contains("tok_artifact_secret_123"));
        assert!(!artifact_text.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(artifact_text.contains("[REDACTED]"));

        let stored_raw = store.get_artifact(&raw_uri).await.unwrap().unwrap();
        assert_eq!(stored_raw, b"Bearer raw_non_secret_blob_123");

        let stored_effect = store
            .lookup_effect("ses-redact", 1, "op-1")
            .await
            .unwrap()
            .unwrap();
        assert!(!stored_effect.contains("sk-live-secret-999"));
        assert!(!stored_effect.contains("xoxb-12345-67890-abcdef"));
        assert!(stored_effect.contains("[REDACTED]"));

        store.shutdown().await.unwrap();

        // Confirm raw SQLite tables contain zero plaintext secrets.
        let conn = Connection::open(&db_path).unwrap();
        let raw_effect: String = conn
            .query_row(
                "SELECT result_json FROM effect_log WHERE session_id = 'ses-redact'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!raw_effect.contains("sk-live-secret-999"));
        assert!(!raw_effect.contains("xoxb-12345-67890-abcdef"));

        let raw_art: Vec<u8> = conn
            .query_row(
                "SELECT content FROM artifacts WHERE uri = ?1",
                params![artifact_uri],
                |row| row.get(0),
            )
            .unwrap();
        let raw_art_str = String::from_utf8(raw_art).unwrap();
        assert!(!raw_art_str.contains("tok_artifact_secret_123"));
        assert!(!raw_art_str.contains("AKIAIOSFODNN7EXAMPLE"));

        let raw_evt: String = conn
            .query_row(
                "SELECT payload_json FROM journal_events WHERE session_id = 'ses-redact'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!raw_evt.contains("sk-ant-api03-verysecretkey"));
        assert!(raw_evt.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn tool_receipts_and_session_state_persist_across_reopen() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("durable-state.db");

        let r1 = ToolReceipt::compute("lease-1", "fs.read", b"in1", b"out1", 1_000, true);
        let r2 = ToolReceipt::compute("lease-1", "shell", b"in2", b"err2", 1_000, false);

        {
            let store = KernelStore::open(&db_path).await.unwrap();
            assert_eq!(store.load_session_state("ses-durable").await.unwrap(), None);

            store.record_tool_receipt("ses-durable", &r1).await.unwrap();
            store.record_tool_receipt("ses-durable", &r2).await.unwrap();
            store
                .record_tool_receipt(
                    "ses-other",
                    &ToolReceipt::compute("lease-2", "fs.write", b"a", b"b", 999, true),
                )
                .await
                .unwrap();

            store
                .save_session_state("ses-durable", 1, r#"[{"role":"user","text":"hi"}]"#, 1_100)
                .await
                .unwrap();
            store
                .save_session_state(
                    "ses-durable",
                    5,
                    r#"[{"role":"user","text":"hi"},{"role":"assistant","text":"ok"}]"#,
                    1_200,
                )
                .await
                .unwrap();

            store.shutdown().await.unwrap();
        }

        let reopened = KernelStore::open(&db_path).await.unwrap();
        let receipts = reopened.list_tool_receipts("ses-durable").await.unwrap();
        assert_eq!(receipts, vec![r1, r2]);

        let state = reopened.load_session_state("ses-durable").await.unwrap();
        assert_eq!(
            state,
            Some((
                5,
                r#"[{"role":"user","text":"hi"},{"role":"assistant","text":"ok"}]"#.to_owned()
            ))
        );
        assert_eq!(
            reopened.load_session_state("ses-missing").await.unwrap(),
            None
        );

        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn list_sessions_orders_by_recent_ts_and_counts_events() {
        let store = KernelStore::open_in_memory().await.unwrap();
        store
            .append_event(
                "ses-old",
                0,
                1_000,
                &EventMsg::TextDelta {
                    text: "earlier answer".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-new",
                0,
                2_000,
                &EventMsg::ToolCallStarted {
                    call_id: "c1".into(),
                    tool: "fs.read".into(),
                    effect_class: "PureRead".into(),
                    summary: Some("Cargo.toml".into()),
                    input_preview: None,
                },
            )
            .await
            .unwrap();
        store
            .append_event(
                "ses-new",
                0,
                2_500,
                &EventMsg::TextDelta {
                    text: "Cargo workspace summary\nmore details".into(),
                },
            )
            .await
            .unwrap();

        let list = store.list_sessions(10).await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].session_id, "ses-new");
        assert_eq!(list[0].event_count, 2);
        assert_eq!(list[0].last_ts_ms, 2_500);
        assert_eq!(list[0].preview, "Cargo workspace summary");
        assert_eq!(list[1].session_id, "ses-old");
        assert_eq!(list[1].event_count, 1);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn delete_session_cascades_session_scoped_rows_and_reports_not_found() {
        let store = KernelStore::open_in_memory().await.unwrap();

        // Populate session to delete across all session-scoped tables.
        store
            .append_event(
                "ses-del",
                0,
                1_000,
                &EventMsg::TextDelta {
                    text: "delete me".into(),
                },
            )
            .await
            .unwrap();
        store
            .record_effect("ses-del", 1, "hash-del", r#"{"ok":true}"#, 1_001)
            .await
            .unwrap();
        store
            .enqueue_inbox("in-del", "ses-del", DeliveryMode::Queue, "queued", 1_002)
            .await
            .unwrap();
        let awakeable_id = store
            .create_awakeable("ses-del", "needs-approval", 1_003)
            .await
            .unwrap();
        store
            .put_lcm_node(LcmNodeRecord {
                node_id: "lcm-del".into(),
                session_id: "ses-del".into(),
                depth: 0,
                summary: "summary".into(),
                child_ids: vec![],
                raw_artifact_uri: "cas://deadbeef".into(),
                token_estimate: 1,
                created_ms: 1_004,
            })
            .await
            .unwrap();
        let receipt = ToolReceipt::compute("lease-del", "fs.read", b"in", b"out", 1_005, true);
        store
            .record_tool_receipt("ses-del", &receipt)
            .await
            .unwrap();
        store
            .save_session_state("ses-del", 7, r#"[{"role":"user","text":"hi"}]"#, 1_006)
            .await
            .unwrap();

        // Populate a different session that must survive.
        store
            .append_event(
                "ses-keep",
                0,
                2_000,
                &EventMsg::TextDelta {
                    text: "keep me".into(),
                },
            )
            .await
            .unwrap();
        store
            .record_effect("ses-keep", 1, "hash-keep", r#"{"ok":true}"#, 2_001)
            .await
            .unwrap();
        store
            .enqueue_inbox("in-keep", "ses-keep", DeliveryMode::Queue, "queued", 2_002)
            .await
            .unwrap();
        let keep_awakeable = store
            .create_awakeable("ses-keep", "keep", 2_003)
            .await
            .unwrap();
        store
            .put_lcm_node(LcmNodeRecord {
                node_id: "lcm-keep".into(),
                session_id: "ses-keep".into(),
                depth: 0,
                summary: "keep".into(),
                child_ids: vec![],
                raw_artifact_uri: "cas://cafebabe".into(),
                token_estimate: 2,
                created_ms: 2_004,
            })
            .await
            .unwrap();
        let keep_receipt =
            ToolReceipt::compute("lease-keep", "fs.read", b"kin", b"kout", 2_005, true);
        store
            .record_tool_receipt("ses-keep", &keep_receipt)
            .await
            .unwrap();
        store
            .save_session_state("ses-keep", 3, r#"[{"role":"user","text":"keep"}]"#, 2_006)
            .await
            .unwrap();

        store.delete_session("ses-del").await.unwrap();

        assert!(store.list_events("ses-del", 0).await.unwrap().is_empty());
        assert_eq!(
            store.lookup_effect("ses-del", 1, "hash-del").await.unwrap(),
            None
        );
        assert!(store.drain_inbox("ses-del", None).await.unwrap().is_empty());
        assert_eq!(store.get_awakeable(&awakeable_id).await.unwrap(), None);
        assert!(store.list_lcm_nodes("ses-del").await.unwrap().is_empty());
        assert!(
            store
                .list_tool_receipts("ses-del")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.load_session_state("ses-del").await.unwrap(), None);
        assert!(
            store
                .list_sessions(10)
                .await
                .unwrap()
                .iter()
                .all(|s| s.session_id != "ses-del")
        );

        // Other session remains intact.
        assert_eq!(store.list_events("ses-keep", 0).await.unwrap().len(), 1);
        assert_eq!(
            store
                .lookup_effect("ses-keep", 1, "hash-keep")
                .await
                .unwrap(),
            Some(r#"{"ok":true}"#.to_owned())
        );
        let keep_inbox = store.drain_inbox("ses-keep", None).await.unwrap();
        assert_eq!(keep_inbox.len(), 1);
        assert_eq!(keep_inbox[0].id, "in-keep");
        assert!(
            store
                .get_awakeable(&keep_awakeable)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(store.list_lcm_nodes("ses-keep").await.unwrap().len(), 1);
        assert_eq!(store.list_tool_receipts("ses-keep").await.unwrap().len(), 1);
        assert_eq!(
            store.load_session_state("ses-keep").await.unwrap(),
            Some((3, r#"[{"role":"user","text":"keep"}]"#.to_owned()))
        );

        let err = store.delete_session("ses-del").await.unwrap_err();
        assert!(matches!(err, KernelError::NotFound(_)));

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rewind_session_truncates_history_and_updates_state() {
        let store = KernelStore::open_in_memory().await.unwrap();
        store
            .append_event("ses-rw", 0, 100, &EventMsg::TurnStarted)
            .await
            .unwrap();
        store
            .append_event("ses-rw", 0, 101, &EventMsg::StepStarted { step: 0 })
            .await
            .unwrap();
        store
            .append_event("ses-rw", 0, 102, &EventMsg::TextDelta { text: "s0".into() })
            .await
            .unwrap();
        store
            .append_event("ses-rw", 0, 103, &EventMsg::StepStarted { step: 1 })
            .await
            .unwrap();
        store
            .append_event("ses-rw", 0, 104, &EventMsg::TextDelta { text: "s1".into() })
            .await
            .unwrap();
        store
            .append_event("ses-rw", 0, 105, &EventMsg::StepStarted { step: 2 })
            .await
            .unwrap();
        store
            .append_event("ses-rw", 0, 106, &EventMsg::TextDelta { text: "s2".into() })
            .await
            .unwrap();

        store
            .record_effect("ses-rw", 0, "h0", r#"{"step":0}"#, 101)
            .await
            .unwrap();
        store
            .record_effect("ses-rw", 1, "h1", r#"{"step":1}"#, 103)
            .await
            .unwrap();
        store
            .record_effect("ses-rw", 2, "h2", r#"{"step":2}"#, 105)
            .await
            .unwrap();
        store
            .enqueue_inbox("in-old", "ses-rw", DeliveryMode::Queue, "old", 100)
            .await
            .unwrap();
        store
            .enqueue_inbox("in-new", "ses-rw", DeliveryMode::Queue, "new", 106)
            .await
            .unwrap();
        let awk_old = store.create_awakeable("ses-rw", "old", 100).await.unwrap();
        let awk_new = store.create_awakeable("ses-rw", "new", 106).await.unwrap();
        store
            .put_lcm_node(LcmNodeRecord {
                node_id: "l-old".into(),
                session_id: "ses-rw".into(),
                depth: 0,
                summary: "old".into(),
                child_ids: vec![],
                raw_artifact_uri: "cas://o".into(),
                token_estimate: 1,
                created_ms: 100,
            })
            .await
            .unwrap();
        store
            .put_lcm_node(LcmNodeRecord {
                node_id: "l-new".into(),
                session_id: "ses-rw".into(),
                depth: 0,
                summary: "new".into(),
                child_ids: vec![],
                raw_artifact_uri: "cas://n".into(),
                token_estimate: 1,
                created_ms: 106,
            })
            .await
            .unwrap();
        let r_old = ToolReceipt::compute("l", "t", b"o", b"o", 100, true);
        let r_new = ToolReceipt::compute("l", "t", b"n", b"n", 106, true);
        store.record_tool_receipt("ses-rw", &r_old).await.unwrap();
        store.record_tool_receipt("ses-rw", &r_new).await.unwrap();
        store
            .save_session_state("ses-rw", 3, r#"{"transcript":"big"}"#, 106)
            .await
            .unwrap();

        let resolved = store.rewind_session("ses-rw", Some(1)).await.unwrap();
        assert_eq!(resolved, 1);

        let events = store.list_events("ses-rw", 0).await.unwrap();
        assert_eq!(events.len(), 5); // TurnStarted + step0 start + s0 + step1 start + s1
        assert!(matches!(
            events.last().unwrap().msg,
            EventMsg::TextDelta { ref text } if text == "s1"
        ));

        assert_eq!(
            store.lookup_effect("ses-rw", 0, "h0").await.unwrap(),
            Some(r#"{"step":0}"#.to_owned())
        );
        assert_eq!(
            store.lookup_effect("ses-rw", 1, "h1").await.unwrap(),
            Some(r#"{"step":1}"#.to_owned())
        );
        assert_eq!(store.lookup_effect("ses-rw", 2, "h2").await.unwrap(), None);

        let inbox = store.drain_inbox("ses-rw", None).await.unwrap();
        assert_eq!(
            inbox.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            vec!["in-old"]
        );
        assert!(store.get_awakeable(&awk_old).await.unwrap().is_some());
        assert!(store.get_awakeable(&awk_new).await.unwrap().is_none());
        assert_eq!(
            store
                .list_lcm_nodes("ses-rw")
                .await
                .unwrap()
                .iter()
                .map(|n| n.node_id.as_str())
                .collect::<Vec<_>>(),
            vec!["l-old"]
        );
        assert_eq!(
            store.list_tool_receipts("ses-rw").await.unwrap(),
            vec![r_old]
        );
        assert_eq!(
            store.load_session_state("ses-rw").await.unwrap(),
            Some((2, r#"{"transcript":"big"}"#.to_owned()))
        );

        // None defaults to last safe step (next_step_seq-1 from state) and is idempotent.
        let resolved2 = store.rewind_session("ses-rw", None).await.unwrap();
        assert_eq!(resolved2, 1);
        let events2 = store.list_events("ses-rw", 0).await.unwrap();
        assert_eq!(events2.len(), 5);

        let err = store.rewind_session("missing", Some(0)).await.unwrap_err();
        assert!(matches!(err, KernelError::NotFound(_)));

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn branch_session_copies_scoped_rows_and_reports_not_found() {
        let store = KernelStore::open_in_memory().await.unwrap();
        store
            .append_event("ses-src", 0, 100, &EventMsg::TurnStarted)
            .await
            .unwrap();
        store
            .append_event("ses-src", 0, 101, &EventMsg::StepStarted { step: 0 })
            .await
            .unwrap();
        store
            .append_event(
                "ses-src",
                0,
                102,
                &EventMsg::TextDelta { text: "s0".into() },
            )
            .await
            .unwrap();
        store
            .append_event("ses-src", 0, 103, &EventMsg::StepStarted { step: 1 })
            .await
            .unwrap();
        store
            .append_event(
                "ses-src",
                0,
                104,
                &EventMsg::TextDelta { text: "s1".into() },
            )
            .await
            .unwrap();
        store
            .record_effect("ses-src", 0, "h0", r#"{"step":0}"#, 101)
            .await
            .unwrap();
        store
            .record_effect("ses-src", 1, "h1", r#"{"step":1}"#, 103)
            .await
            .unwrap();
        store
            .enqueue_inbox("in-src", "ses-src", DeliveryMode::Queue, "q", 100)
            .await
            .unwrap();
        store
            .enqueue_inbox("in-src2", "ses-src", DeliveryMode::Queue, "q2", 104)
            .await
            .unwrap();
        let _awk = store.create_awakeable("ses-src", "awk", 100).await.unwrap();
        store
            .put_lcm_node(LcmNodeRecord {
                node_id: "lcm-src".into(),
                session_id: "ses-src".into(),
                depth: 0,
                summary: "s".into(),
                child_ids: vec![],
                raw_artifact_uri: "cas://x".into(),
                token_estimate: 1,
                created_ms: 100,
            })
            .await
            .unwrap();
        let receipt = ToolReceipt::compute("l", "t", b"i", b"o", 100, true);
        store
            .record_tool_receipt("ses-src", &receipt)
            .await
            .unwrap();
        store
            .save_session_state("ses-src", 2, r#"{"t":1}"#, 104)
            .await
            .unwrap();

        store
            .branch_session("ses-src", "ses-br", Some(0))
            .await
            .unwrap();

        let src_events = store.list_events("ses-src", 0).await.unwrap();
        assert_eq!(src_events.len(), 5); // source untouched
        let br_events = store.list_events("ses-br", 0).await.unwrap();
        assert_eq!(br_events.len(), 3); // TurnStarted, StepStarted(0), TextDelta(s0)
        assert!(matches!(
            br_events.last().unwrap().msg,
            EventMsg::TextDelta { ref text } if text == "s0"
        ));

        assert_eq!(
            store.lookup_effect("ses-br", 0, "h0").await.unwrap(),
            Some(r#"{"step":0}"#.to_owned())
        );
        assert_eq!(store.lookup_effect("ses-br", 1, "h1").await.unwrap(), None);
        assert_eq!(
            store.load_session_state("ses-br").await.unwrap(),
            Some((1, r#"{"t":1}"#.to_owned()))
        );
        // time-based rows: cutoff ts is 102 (last kept event), so in-src (100) kept, in-src2 (104) dropped
        let br_inbox = store.drain_inbox("ses-br", None).await.unwrap();
        assert_eq!(br_inbox.len(), 1);
        assert!(br_inbox[0].id.contains("in-src"));
        assert!(!br_inbox[0].id.contains("in-src2"));
        assert_eq!(store.list_lcm_nodes("ses-br").await.unwrap().len(), 1);
        assert_eq!(store.list_tool_receipts("ses-br").await.unwrap().len(), 1);

        let err = store
            .branch_session("missing", "ses-x", None)
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::NotFound(_)));
        let err2 = store
            .branch_session("ses-src", "ses-br", None)
            .await
            .unwrap_err();
        assert!(matches!(err2, KernelError::InvalidState(_)));

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_older_database_gains_the_append_only_transcript_tables() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kernel.db");

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_state (
                    session_id TEXT PRIMARY KEY,
                    next_step_seq INTEGER NOT NULL,
                    transcript_json TEXT NOT NULL,
                    updated_ms INTEGER NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_state (session_id, next_step_seq, transcript_json, updated_ms)
                 VALUES ('ses-legacy', 3, '[]', 1)",
                [],
            )
            .unwrap();
        }

        let store = KernelStore::open(&db_path).await.unwrap();

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let tables = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            tables.iter().any(|t| t == "session_transcript_entries"),
            "expected an append-only transcript table, found {tables:?}"
        );
        assert!(
            tables.iter().any(|t| t == "session_transcript_heads"),
            "expected a transcript leaf-pointer table, found {tables:?}"
        );

        assert_eq!(
            store.load_session_state("ses-legacy").await.unwrap(),
            Some((3, "[]".to_owned()))
        );

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn append_only_transcript_reconstructs_the_root_to_leaf_path() {
        let store = KernelStore::open_in_memory().await.unwrap();

        let first = store
            .append_transcript_entry(
                "ses-transcript",
                TranscriptEntryKind::Message,
                &serde_json::json!({"text": "one"}),
                1_000,
            )
            .await
            .unwrap();
        let second = store
            .append_transcript_entry(
                "ses-transcript",
                TranscriptEntryKind::Message,
                &serde_json::json!({"text": "two"}),
                2_000,
            )
            .await
            .unwrap();
        let third = store
            .append_transcript_entry(
                "ses-transcript",
                TranscriptEntryKind::Summary,
                &serde_json::json!({"text": "three"}),
                3_000,
            )
            .await
            .unwrap();

        assert_eq!(first.parent_id, None);
        assert_eq!(second.parent_id.as_deref(), Some(first.id.as_str()));
        assert_eq!(third.parent_id.as_deref(), Some(second.id.as_str()));

        let path = store.transcript_path("ses-transcript").await.unwrap();
        assert_eq!(path.len(), 3);
        assert_eq!(
            path.iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![first.id.as_str(), second.id.as_str(), third.id.as_str()]
        );
        assert_eq!(path[0].payload["text"], "one");
        assert_eq!(path[1].payload["text"], "two");
        assert_eq!(path[2].payload["text"], "three");
        assert_eq!(path[2].kind, TranscriptEntryKind::Summary);
        assert_eq!(path[2].ts_ms, 3_000);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn append_only_transcript_branching_keeps_the_original_entries_unmodified() {
        let store = KernelStore::open_in_memory().await.unwrap();

        let first = store
            .append_transcript_entry(
                "ses-transcript",
                TranscriptEntryKind::Message,
                &serde_json::json!({"text": "one"}),
                1_000,
            )
            .await
            .unwrap();
        let second = store
            .append_transcript_entry(
                "ses-transcript",
                TranscriptEntryKind::Message,
                &serde_json::json!({"text": "two"}),
                2_000,
            )
            .await
            .unwrap();
        let third = store
            .append_transcript_entry(
                "ses-transcript",
                TranscriptEntryKind::Message,
                &serde_json::json!({"text": "three"}),
                3_000,
            )
            .await
            .unwrap();

        store
            .branch_transcript("ses-transcript", &first.id)
            .await
            .unwrap();
        let branch = store
            .append_transcript_entry(
                "ses-transcript",
                TranscriptEntryKind::BranchMarker,
                &serde_json::json!({"text": "branch"}),
                4_000,
            )
            .await
            .unwrap();
        assert_eq!(branch.parent_id.as_deref(), Some(first.id.as_str()));

        let current = store.transcript_path("ses-transcript").await.unwrap();
        assert_eq!(
            current
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![first.id.as_str(), branch.id.as_str()]
        );
        assert_eq!(current[1].payload["text"], "branch");

        let original = store
            .transcript_path_at("ses-transcript", &third.id)
            .await
            .unwrap();
        assert_eq!(
            original
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![first.id.as_str(), second.id.as_str(), third.id.as_str()]
        );
        assert_eq!(original[1].payload["text"], "two");
        assert_eq!(original[2].payload["text"], "three");
        assert_eq!(original[2].parent_id.as_deref(), Some(second.id.as_str()));

        let missing = store
            .branch_transcript("ses-transcript", "entry-does-not-exist")
            .await
            .unwrap_err();
        assert!(matches!(missing, KernelError::NotFound(_)));

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn append_only_transcript_survives_close_and_reopen() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kernel.db");

        let first_id;
        let second_id;
        {
            let store = KernelStore::open(&db_path).await.unwrap();
            let first = store
                .append_transcript_entry(
                    "ses-transcript",
                    TranscriptEntryKind::Message,
                    &serde_json::json!({"text": "one"}),
                    1_000,
                )
                .await
                .unwrap();
            let second = store
                .append_transcript_entry(
                    "ses-transcript",
                    TranscriptEntryKind::Message,
                    &serde_json::json!({"text": "two"}),
                    2_000,
                )
                .await
                .unwrap();
            first_id = first.id.clone();
            second_id = second.id.clone();
            store.shutdown().await.unwrap();
        }

        let store = KernelStore::open(&db_path).await.unwrap();
        assert_eq!(
            store.transcript_leaf("ses-transcript").await.unwrap(),
            Some(second_id.clone())
        );
        let path = store.transcript_path("ses-transcript").await.unwrap();
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].id, first_id);
        assert_eq!(path[1].id, second_id);
        assert_eq!(path[1].payload["text"], "two");
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn append_only_transcript_redacts_payload_secrets_before_persisting() {
        let store = KernelStore::open_in_memory().await.unwrap();

        let entry = store
            .append_transcript_entry(
                "ses-transcript",
                TranscriptEntryKind::Message,
                &serde_json::json!({"text": "key sk-proj-secret1234567890abcdef"}),
                1_000,
            )
            .await
            .unwrap();
        let stored = entry.payload["text"].as_str().unwrap();
        assert!(!stored.contains("secret1234567890abcdef"));
        assert!(stored.contains("[REDACTED]"));

        let path = store.transcript_path("ses-transcript").await.unwrap();
        let persisted = path[0].payload["text"].as_str().unwrap();
        assert!(!persisted.contains("secret1234567890abcdef"));
        assert!(persisted.contains("[REDACTED]"));

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn append_only_transcript_accepts_a_caller_supplied_entry_id_without_duplicating() {
        let store = KernelStore::open_in_memory().await.unwrap();

        let first = store
            .append_transcript_entry_with_id(
                "ses-transcript",
                Some("entry-1"),
                TranscriptEntryKind::Message,
                &serde_json::json!({"text": "one"}),
                1_000,
            )
            .await
            .unwrap();
        assert_eq!(first.id, "entry-1");

        let repeat = store
            .append_transcript_entry_with_id(
                "ses-transcript",
                Some("entry-1"),
                TranscriptEntryKind::Message,
                &serde_json::json!({"text": "one"}),
                1_100,
            )
            .await
            .unwrap();
        assert_eq!(repeat.id, "entry-1");
        assert_eq!(repeat.ts_ms, 1_000);

        let path = store.transcript_path("ses-transcript").await.unwrap();
        assert_eq!(path.len(), 1);
        assert_eq!(path[0].id, "entry-1");

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_claims_are_exclusive_and_require_matching_run_id_to_release() {
        let store = KernelStore::open_in_memory().await.unwrap();

        assert!(
            store
                .claim_session_execution("ses-1", "run-a", 1_000)
                .await
                .unwrap()
        );
        // Competing run cannot claim while held.
        assert!(
            !store
                .claim_session_execution("ses-1", "run-b", 1_100)
                .await
                .unwrap()
        );

        // Non-matching run_id cannot release.
        assert!(
            !store
                .release_session_execution("ses-1", "run-b")
                .await
                .unwrap()
        );
        assert_eq!(
            store.list_suspended_sessions().await.unwrap(),
            vec![("ses-1".to_string(), "run-a".to_string(), 1_000)]
        );

        // Matching run_id releases the claim so a new run can acquire it.
        assert!(
            store
                .release_session_execution("ses-1", "run-a")
                .await
                .unwrap()
        );
        assert!(store.list_suspended_sessions().await.unwrap().is_empty());
        assert!(
            store
                .claim_session_execution("ses-1", "run-b", 1_200)
                .await
                .unwrap()
        );

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_claims_survive_reopen_and_can_be_force_released() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kernel.db");

        {
            let store = KernelStore::open(&db_path).await.unwrap();
            assert!(
                store
                    .claim_session_execution("ses-late", "run-2", 2_000)
                    .await
                    .unwrap()
            );
            assert!(
                store
                    .claim_session_execution("ses-early", "run-1", 1_000)
                    .await
                    .unwrap()
            );
            store.shutdown().await.unwrap();
        }

        let store = KernelStore::open(&db_path).await.unwrap();
        let suspended = store.list_suspended_sessions().await.unwrap();
        assert_eq!(
            suspended,
            vec![
                ("ses-early".to_string(), "run-1".to_string(), 1_000),
                ("ses-late".to_string(), "run-2".to_string(), 2_000),
            ]
        );

        // Competing run is still blocked after reopen until force-released.
        assert!(
            !store
                .claim_session_execution("ses-early", "run-3", 3_000)
                .await
                .unwrap()
        );
        assert!(store.force_release_stale_claim("ses-early").await.unwrap());
        assert!(!store.force_release_stale_claim("ses-early").await.unwrap());
        assert!(
            store
                .claim_session_execution("ses-early", "run-3", 3_000)
                .await
                .unwrap()
        );

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_claims_migration_adds_suspend_and_lease_columns_idempotently() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("legacy-claims.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_claims (
                    session_id TEXT PRIMARY KEY,
                    run_id TEXT NOT NULL,
                    claimed_ms INTEGER NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_claims (session_id, run_id, claimed_ms) VALUES (?1, ?2, ?3)",
                params!["ses-legacy", "run-legacy", 5_000i64],
            )
            .unwrap();
        }

        // First open runs the ALTER TABLE migrations; second open verifies idempotency.
        for _ in 0..2 {
            let store = KernelStore::open(&db_path).await.unwrap();
            assert_eq!(
                store.list_suspended_sessions().await.unwrap(),
                vec![("ses-legacy".to_string(), "run-legacy".to_string(), 5_000)]
            );
            store.shutdown().await.unwrap();
        }

        let conn = Connection::open(&db_path).unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(session_claims)").unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(cols.iter().any(|c| c == "time_suspended"));
        assert!(cols.iter().any(|c| c == "lease_expiry"));

        let (time_suspended, lease_expiry): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT time_suspended, lease_expiry FROM session_claims WHERE session_id = ?1",
                params!["ses-legacy"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(time_suspended, None);
        assert_eq!(lease_expiry, None);
    }

    #[tokio::test]
    async fn suspend_session_claim_sets_time_suspended_when_claimed() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("suspend-claims.db");
        let store = KernelStore::open(&db_path).await.unwrap();

        assert!(
            !store
                .suspend_session_claim("missing-ses", 1_500)
                .await
                .unwrap()
        );

        assert!(
            store
                .claim_session_execution("ses-suspend", "run-1", 1_000)
                .await
                .unwrap()
        );
        assert!(
            store
                .suspend_session_claim("ses-suspend", 1_500)
                .await
                .unwrap()
        );
        store.shutdown().await.unwrap();

        let conn = Connection::open(&db_path).unwrap();
        let time_suspended: Option<i64> = conn
            .query_row(
                "SELECT time_suspended FROM session_claims WHERE session_id = ?1",
                params!["ses-suspend"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(time_suspended, Some(1_500));
    }

    #[tokio::test]
    async fn sweep_expired_session_claims_only_deletes_expired_leases() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("sweep-claims.db");
        let store = KernelStore::open(&db_path).await.unwrap();

        assert!(
            store
                .claim_session_execution("ses-no-lease", "run-1", 1_000)
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_session_execution("ses-active", "run-2", 1_000)
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_session_execution("ses-boundary", "run-3", 1_000)
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_session_execution("ses-expired", "run-4", 1_000)
                .await
                .unwrap()
        );
        store.shutdown().await.unwrap();

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE session_claims SET lease_expiry = 3_000 WHERE session_id = 'ses-active'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE session_claims SET lease_expiry = 2_000 WHERE session_id = 'ses-boundary'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE session_claims SET lease_expiry = 1_500 WHERE session_id = 'ses-expired'",
                [],
            )
            .unwrap();
        }

        let store = KernelStore::open(&db_path).await.unwrap();
        let swept = store.sweep_expired_session_claims(2_000).await.unwrap();
        assert_eq!(swept, 2);

        // Swept sessions can be reclaimed; non-expired and null-lease sessions remain claimed.
        assert!(
            store
                .claim_session_execution("ses-boundary", "run-3b", 2_100)
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_session_execution("ses-expired", "run-4b", 2_100)
                .await
                .unwrap()
        );
        assert!(
            !store
                .claim_session_execution("ses-no-lease", "run-1b", 2_100)
                .await
                .unwrap()
        );
        assert!(
            !store
                .claim_session_execution("ses-active", "run-2b", 2_100)
                .await
                .unwrap()
        );

        assert_eq!(store.sweep_expired_session_claims(2_500).await.unwrap(), 0);
        assert_eq!(store.sweep_expired_session_claims(3_000).await.unwrap(), 1);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn claim_session_execution_populates_lease_expiry_and_expires_after_default_lease() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("default-lease.db");
        let store = KernelStore::open(&db_path).await.unwrap();

        let claimed_ms = 10_000;
        assert!(
            store
                .claim_session_execution("ses-default-lease", "run-1", claimed_ms)
                .await
                .unwrap()
        );

        // Before DEFAULT_CLAIM_LEASE_MS elapses, the claim is not swept.
        assert_eq!(
            store
                .sweep_expired_session_claims(claimed_ms + DEFAULT_CLAIM_LEASE_MS - 1)
                .await
                .unwrap(),
            0
        );
        assert!(
            !store
                .claim_session_execution("ses-default-lease", "run-2", claimed_ms + 1_000)
                .await
                .unwrap()
        );

        // At claimed_ms + DEFAULT_CLAIM_LEASE_MS, the claim is swept and can be reclaimed.
        assert_eq!(
            store
                .sweep_expired_session_claims(claimed_ms + DEFAULT_CLAIM_LEASE_MS)
                .await
                .unwrap(),
            1
        );
        assert!(
            store
                .claim_session_execution(
                    "ses-default-lease",
                    "run-2",
                    claimed_ms + DEFAULT_CLAIM_LEASE_MS
                )
                .await
                .unwrap()
        );

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn delete_session_removes_tasks_and_session_claims() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("delete-session.db");
        let store = KernelStore::open(&db_path).await.unwrap();

        store
            .put_task(TaskRecord {
                id: "task-1".to_owned(),
                session_id: Some("ses-del".to_owned()),
                title: "Background job".to_owned(),
                kind: "subagent".to_owned(),
                state: "running".to_owned(),
                progress: None,
                result: None,
                error: None,
                created_ms: 100,
                updated_ms: 100,
            })
            .await
            .unwrap();
        store
            .put_task(TaskRecord {
                id: "task-other".to_owned(),
                session_id: Some("ses-keep".to_owned()),
                title: "Other job".to_owned(),
                kind: "subagent".to_owned(),
                state: "running".to_owned(),
                progress: None,
                result: None,
                error: None,
                created_ms: 100,
                updated_ms: 100,
            })
            .await
            .unwrap();
        assert!(
            store
                .claim_session_execution("ses-del", "run-del", 100)
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_session_execution("ses-keep", "run-keep", 100)
                .await
                .unwrap()
        );

        store.delete_session("ses-del").await.unwrap();

        assert!(store.get_task("task-1").await.unwrap().is_none());
        assert!(store.get_task("task-other").await.unwrap().is_some());
        let suspended = store.list_suspended_sessions().await.unwrap();
        assert_eq!(suspended.len(), 1);
        assert_eq!(suspended[0].0, "ses-keep");

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn file_store_concurrent_reads_do_not_queue_behind_busy_writer() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("dual-path-reads.db");
        let store = KernelStore::open(&db_path).await.unwrap();

        store
            .append_event("ses-fast", 1, 100, &EventMsg::TurnStarted)
            .await
            .unwrap();
        store
            .save_session_state("ses-fast", 2, "{\"ok\":true}", 100)
            .await
            .unwrap();
        store
            .put_task(TaskRecord {
                id: "task-fast".to_owned(),
                session_id: Some("ses-fast".to_owned()),
                title: "Fast read task".to_owned(),
                kind: "subagent".to_owned(),
                state: "running".to_owned(),
                progress: None,
                result: None,
                error: None,
                created_ms: 100,
                updated_ms: 100,
            })
            .await
            .unwrap();
        let uri = store.put_artifact(b"hello wal").await.unwrap();
        store
            .put_tuple(BlackboardTuple {
                id: "tup-fast".to_owned(),
                space: "team".to_owned(),
                kind: "note".to_owned(),
                payload: serde_json::json!({"v": 1}),
                owner: "agent".to_owned(),
                expires_ms: 999_999,
                created_ms: 100,
            })
            .await
            .unwrap();
        store
            .append_transcript_entry(
                "ses-fast",
                TranscriptEntryKind::Message,
                &serde_json::json!({"role": "user", "text": "hi"}),
                100,
            )
            .await
            .unwrap();
        store
            .begin_effect(
                "ses-fast",
                1,
                "eff-1",
                &serde_json::json!({"op": "ping"}),
                100,
            )
            .await
            .unwrap();
        store
            .create_awakeable_with_payload("ses-fast", "commitment:1", 100, None, Some(50))
            .await
            .unwrap();
        assert!(
            store
                .claim_session_execution("ses-fast", "run-fast", 100)
                .await
                .unwrap()
        );

        // Block the single writer thread for 250ms.
        let writer_store = store.clone();
        let stall_handle = tokio::spawn(async move {
            writer_store
                .stall_writer_for_test(std::time::Duration::from_millis(250))
                .await;
        });
        // Give the stall command a moment to enter the actor thread.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let start = std::time::Instant::now();
        let (
            events,
            state,
            task,
            tasks,
            sessions,
            artifact,
            tuples,
            transcript,
            leaf,
            effect,
            due,
            suspended,
        ) = tokio::join!(
            store.list_events("ses-fast", 0),
            store.load_session_state("ses-fast"),
            store.get_task("task-fast"),
            store.list_tasks(Some("ses-fast"), None),
            store.list_sessions(10),
            store.get_artifact(&uri),
            store.query_tuples("team", Some("note"), 200),
            store.transcript_path("ses-fast"),
            store.transcript_leaf("ses-fast"),
            store.lookup_effect_entry("ses-fast", 1, "eff-1"),
            store.list_due_awakeables(100, Some("ses-fast"), Some("commitment:")),
            store.list_suspended_sessions(),
        );
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(150),
            "reads took {elapsed:?} and appeared to queue behind the stalled writer"
        );
        assert_eq!(events.unwrap().len(), 1);
        assert_eq!(state.unwrap().unwrap().0, 2);
        assert_eq!(task.unwrap().unwrap().id, "task-fast");
        assert_eq!(tasks.unwrap().len(), 1);
        assert_eq!(sessions.unwrap().len(), 1);
        assert_eq!(artifact.unwrap().unwrap(), b"hello wal");
        assert_eq!(tuples.unwrap().len(), 1);
        assert_eq!(transcript.unwrap().len(), 1);
        assert!(leaf.unwrap().is_some());
        assert!(effect.unwrap().is_some());
        assert_eq!(due.unwrap().len(), 1);
        assert_eq!(suspended.unwrap().len(), 1);

        stall_handle.await.unwrap();
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn file_store_wal_read_your_writes_and_shutdown_consistency() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("wal-ryw.db");
        let store = KernelStore::open(&db_path).await.unwrap();

        for i in 1..=25u64 {
            let seq = store
                .append_event("ses-ryw", 1, 1000 + i, &EventMsg::TurnStarted)
                .await
                .unwrap();
            assert_eq!(seq, i);
            // Immediate read via the read-only pool must observe the committed write.
            let events = store.list_events("ses-ryw", i - 1).await.unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].seq, i);
        }

        // Concurrent readers + writer.
        let mut readers = Vec::new();
        for _ in 0..8 {
            let s = store.clone();
            readers.push(tokio::spawn(async move {
                for _ in 0..10 {
                    let evs = s.list_events("ses-ryw", 0).await.unwrap();
                    assert!(evs.len() >= 25);
                }
            }));
        }
        for i in 26..=35u64 {
            store
                .append_event("ses-ryw", 1, 1000 + i, &EventMsg::TurnStarted)
                .await
                .unwrap();
        }
        for r in readers {
            r.await.unwrap();
        }
        assert_eq!(store.list_events("ses-ryw", 0).await.unwrap().len(), 35);

        store.shutdown().await.unwrap();
        assert!(matches!(
            store.list_events("ses-ryw", 0).await,
            Err(KernelError::StoreClosed)
        ));
    }
}
