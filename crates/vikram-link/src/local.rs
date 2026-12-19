//! The local hub: one live runtime on this machine, discovered through a file, reached over
//! loopback.
//!
//! A surface that already owns a runtime (the terminal, a companion) can serve it instead of
//! keeping it to itself. The server is the same [`crate::Server`] a linked device reaches, bound
//! to a kernel-chosen loopback port, with a secret minted for this run and written to
//! `$VIKRAM_HOME/hub.json` (mode 0600) together with the address. A second surface reads that file,
//! proves the secret with `GET /link/ping`, and attaches: one runtime, one journal, one live turn.
//!
//! Three rules hold here:
//!
//! * the file is the only discovery mechanism, and a file that cannot be read, is readable by
//!   anyone else, or does not answer a ping is treated as absent, never as a hub;
//! * the secret is this run's, not the operator's: minting a hub never writes a token into the
//!   link token store, and the hub's audit lines go to `hub/audit.jsonl` so the remote-access log
//!   stays about remote access;
//! * a hub that exits removes its own file, so a crash is the only way a stale one survives — and
//!   a stale file fails the same ping a live one passes.

use crate::server::{Server, ServerConfig, Shutdown, TriggerSink};
use crate::token::new_secret;
use crate::wire::{ApprovalRow, WireEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::client::IntoClientRequest;
use vikram_contracts::{ApprovalId, HiveId, Message, SessionId};
use vikram_runtime::RuntimeHandle;
use vikram_runtime::types::{
    ApprovalPrompt, NoticeLevel, RuntimeEvent, RuntimeStatus, StateSnapshot,
};

/// The file a surface reads to find the live runtime on this machine.
pub fn hub_path() -> PathBuf {
    vikram_runtime::config::vikram_home().join("hub.json")
}

const VERSION: u32 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const WS_READ_TICK: Duration = Duration::from_millis(100);
/// How long [`Client::discover`] keeps retrying a ping that fails transiently (a hub still
/// starting under load answers late or not at all on the first tries), and how long it waits
/// between tries. Bounded so discovery of a genuinely absent hub stays a quick `None` on the
/// fast-fail paths — a missing file never waits, and only a refused/timed-out connect spends
/// the budget.
const DISCOVER_BUDGET: Duration = Duration::from_secs(5);
const DISCOVER_BACKOFF: Duration = Duration::from_millis(75);

/// What `hub.json` says. It is small on purpose: address, secret, and enough identity to tell a
/// live hub from a file left by a process that died.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubFile {
    pub version: u32,
    pub pid: u32,
    /// `127.0.0.1:41234`, the kernel's choice.
    pub addr: String,
    /// The secret this run minted. Never in the link token store.
    pub token: String,
    /// What kind of surface owns the runtime, for an honest `vikram connections` line.
    pub surface: String,
    pub started_ms: u64,
}

impl HubFile {
    /// Read the discovery file. A missing, unreadable, malformed, foreign-version or group/world
    /// readable file is `None`: only a file this crate wrote for this version is a hub.
    pub fn read() -> Option<HubFile> {
        let path = hub_path();
        if !permissions_are_private(&path) {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        let file: HubFile = serde_json::from_slice(&bytes).ok()?;
        (file.version == VERSION && !file.addr.trim().is_empty()).then_some(file)
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

#[cfg(unix)]
fn permissions_are_private(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o077 == 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn permissions_are_private(path: &Path) -> bool {
    path.exists()
}

/// The host side: a bound server plus its discovery file and the thread serving it.
pub struct Hub {
    shutdown: Shutdown,
    thread: Option<JoinHandle<()>>,
    addr: SocketAddr,
    token: String,
}

/// What [`Hub::start`] found.
pub enum Hosted {
    /// This call bound a port and wrote the discovery file.
    Started(Hub),
    /// A live hub was already serving this home; nothing was started.
    AlreadyLive(HubFile),
}

impl Hub {
    /// Serve `handle` on loopback and make it discoverable, unless a live hub already is.
    ///
    /// The port is chosen by the kernel. The discovery file is claimed with `create_new` so two
    /// surfaces starting at the same moment cannot both believe they own the machine; the loser
    /// reads the winner's file and reports it as live.
    pub fn start(
        handle: RuntimeHandle,
        tokio: tokio::runtime::Handle,
        surface: &str,
    ) -> Result<Hosted, String> {
        Self::start_with_triggers(handle, tokio, surface, None)
    }

    /// Like [`Self::start`], with an optional trigger sink so this hub can serve
    /// `GET /triggers` and `POST /triggers/<name>` (for example the daemon's webhook hooks).
    pub fn start_with_triggers(
        handle: RuntimeHandle,
        tokio: tokio::runtime::Handle,
        surface: &str,
        triggers: Option<Arc<dyn TriggerSink>>,
    ) -> Result<Hosted, String> {
        if let Some(live) = HubFile::read()
            && Client::from_file(live.clone()).ping()
        {
            return Ok(Hosted::AlreadyLive(live));
        }
        let token = new_secret()?;
        let dir = hub_path()
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "the hub file has no directory".to_owned())?;
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let audit = dir.join("hub").join("audit.jsonl");
        let server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tls_cert: None,
            tls_key: None,
            env_token: Some(token.clone()),
        })?
        .with_audit(audit)?;
        let server = match triggers {
            Some(sink) => server.with_triggers(sink),
            None => server,
        };
        let addr = server.local_addr();
        let file = HubFile {
            version: VERSION,
            pid: std::process::id(),
            addr: addr.to_string(),
            token: token.clone(),
            surface: surface.to_owned(),
            started_ms: now_ms(),
        };
        // Claim the file, retrying past a stale one: a host killed before its cleanup leaves a
        // file nobody answers, and treating it as live would leave this machine hub-less until
        // someone deletes it by hand. A taken file is therefore pinged, and only an answering
        // one is a hub; a silent one is removed (if it is still the file that was read) and the
        // claim retried.
        let mut attempts = 0;
        loop {
            match claim(&file) {
                Ok(()) => break,
                Err(Claim::Taken) => {
                    let mut live = HubFile::read();
                    for _ in 0..10 {
                        if live.is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                        live = HubFile::read();
                    }
                    let live = live.ok_or_else(|| {
                        "another hub claimed the file but did not write it; this surface runs \
                         its own runtime"
                            .to_owned()
                    })?;
                    if Client::from_file(live.clone()).ping() {
                        return Ok(Hosted::AlreadyLive(live));
                    }
                    attempts += 1;
                    if attempts > 2 {
                        return Err(
                            "a stale hub file is still there but will not clear; this surface \
                             runs its own runtime"
                                .to_owned(),
                        );
                    }
                    if HubFile::read().as_ref() == Some(&live) {
                        let _ = std::fs::remove_file(hub_path());
                    }
                }
                Err(Claim::Failed(err)) => return Err(err),
            }
        }
        let shutdown = server.shutdown();
        let stop = shutdown.clone();
        let thread = match std::thread::Builder::new()
            .name("vikram-hub".to_owned())
            .spawn(move || {
                if let Err(err) = server.serve_until(handle, tokio, stop) {
                    eprintln!("vikram hub: {err}");
                }
            }) {
            Ok(thread) => thread,
            Err(err) => {
                let _ = std::fs::remove_file(hub_path());
                return Err(format!("cannot start the hub thread: {err}"));
            }
        };
        Ok(Hosted::Started(Hub {
            shutdown,
            thread: Some(thread),
            addr,
            token,
        }))
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// A client aimed at this hub, for a surface that started one and wants to use the same door
    /// every other surface does.
    pub fn client(&self) -> Client {
        Client {
            base: self.url(),
            token: self.token.clone(),
        }
    }

    /// Stop the accept loop and wait for its thread. The discovery file is removed first, so a
    /// surface that starts while this one is going down does not try a port that is closing.
    pub fn stop(mut self) {
        remove_if_ours(&self.addr);
        self.shutdown.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        remove_if_ours(&self.addr);
        self.shutdown.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn remove_if_ours(addr: &SocketAddr) {
    let Some(file) = HubFile::read() else {
        return;
    };
    if file.pid == std::process::id() && file.addr == addr.to_string() {
        let _ = std::fs::remove_file(hub_path());
    }
}

enum Claim {
    Taken,
    Failed(String),
}

/// Write the discovery file if nobody else has. `create_new` is the claim: the write after it is
/// short, and a crash in between leaves a file that fails [`HubFile::read`] or the ping and is
/// therefore replaceable.
fn claim(file: &HubFile) -> Result<(), Claim> {
    let path = hub_path();
    let body = serde_json::to_vec_pretty(file)
        .map_err(|e| Claim::Failed(format!("cannot encode the hub file: {e}")))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut handle) => {
            handle
                .write_all(&body)
                .and_then(|()| handle.flush())
                .map_err(|e| {
                    let _ = std::fs::remove_file(&path);
                    Claim::Failed(format!("cannot write {}: {e}", path.display()))
                })?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(Claim::Taken),
        Err(err) => Err(Claim::Failed(format!(
            "cannot claim {}: {err}",
            path.display()
        ))),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// One row of `GET /sessions`: the catalogue fields a surface needs to pick a conversation. The
/// session's transcript is not here — a surface reads what it needs from the event stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBrief {
    pub id: SessionId,
    pub title: String,
    pub model: Option<String>,
    /// `root`, `bot` or `team`.
    pub kind: String,
    /// The bot or team name, when the kind has one.
    pub entity: Option<String>,
    pub status: String,
    pub messages: usize,
    pub queued: usize,
    pub updated_ms: u64,
}

/// A hive run the hosting runtime accepted: the run's own id (what [`Client::hive_run_get`]
/// and the event-stream notices name) beside the hive it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveRunStarted {
    pub run: String,
    pub hive: HiveId,
}

/// One hive run's outcome, as [`Client::hive_run_get`] reads it back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveRunStatus {
    /// `running`, `finished` or `failed`.
    pub status: String,
    pub run: String,
    pub hive: HiveId,
    /// The transcript rows this run added; populated only once finished.
    pub messages: Vec<vikram_store::HiveMessageRow>,
    /// The runtime's error when the run failed — the same sentence a direct run returns.
    pub error: Option<String>,
}

/// What a hive run's notice on the event stream says about the run it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HiveRunNotice {
    Started,
    Finished,
    Failed,
}

/// Read one notice's text as a hive-run lifecycle line for `run`, when it is one. The server
/// emits `hive-run <run> started|finished|failed hive=<id>` as session-less notices — carrying
/// ids and outcomes only, never transcript text, which the stream would otherwise broadcast
/// to every tier that can open it. The transcript itself is read back over
/// [`Client::hive_run_get`], whose gate is the run's own.
pub fn hive_run_notice(text: &str, run: &str) -> Option<HiveRunNotice> {
    let rest = text
        .strip_prefix("hive-run ")?
        .strip_prefix(run)?
        .strip_prefix(' ')?;
    match rest.split_whitespace().next()? {
        "started" => Some(HiveRunNotice::Started),
        "finished" => Some(HiveRunNotice::Finished),
        "failed" => Some(HiveRunNotice::Failed),
        _ => None,
    }
}

/// Whether a failed ping is worth another try inside [`Client::discover`]'s budget: transient
/// transport failures only (refused or timed-out connect while a hub starts, a send or read
/// that broke mid-flight). An answered request is never retried — a 401 means the secret is
/// wrong, and a reply with no HTTP status means something else owns the port; both are
/// "not this machine's hub" and fail fast, exactly as before.
fn ping_error_retryable(err: &str) -> bool {
    err.starts_with("cannot connect to")
        || err.starts_with("cannot resolve")
        || err.contains("resolved to no address")
        || err.starts_with("cannot send to the hub")
        || err.starts_with("cannot read the hub's reply")
}

/// The wait before the next discover attempt: the fixed backoff, capped by what is left of
/// the budget so the loop never sleeps past its deadline.
fn discover_sleep(remaining: Duration) -> Duration {
    remaining.min(DISCOVER_BACKOFF)
}

/// Whether a failed event-stream handshake is worth another try: the same transient class
/// as [`ping_error_retryable`] (a hub still starting under load misses the 400ms handshake
/// window), plus a 5xx refusal from a hub mid-startup. A 401 refusal is final — the hub
/// answered and said no.
fn event_open_retryable(err: &str) -> bool {
    err.starts_with("cannot connect to the hub")
        || err.starts_with("cannot resolve the hub")
        || err.contains("resolved to no address")
        || err.starts_with("the event stream's upgrade failed")
        || err.starts_with("the event stream's upgrade was interrupted")
        || err.starts_with("the hub refused the event stream (5")
}

/// The client side: the same apex a linked device reaches, with this machine's secret.
#[derive(Clone, Debug)]
pub struct Client {
    base: String,
    token: String,
}

impl Client {
    /// The live hub on this machine, if there is one. Discovery includes a ping, so a stale file, a
    /// port now used by something else, or a hub whose secret changed is `None`.
    ///
    /// A ping that fails transiently — the hub file is written just before the serve thread
    /// starts accepting, and under load that gap can outlast one 400ms connect — is retried
    /// until [`DISCOVER_BUDGET`] runs out, re-reading the file each attempt so a hub that
    /// restarts inside the budget is found at its new address. Failures that answer (a wrong
    /// secret) or arrive from something that is not a hub are not retried, and a missing file
    /// is `None` at once: the retry budget is spent only on connects that go nowhere yet.
    pub fn discover() -> Option<Client> {
        let deadline = Instant::now() + DISCOVER_BUDGET;
        loop {
            let file = HubFile::read()?;
            let client = Client::from_file(file);
            match client.ping_result() {
                Ok(()) => return Some(client),
                Err(err) => {
                    let now = Instant::now();
                    if !ping_error_retryable(&err) || now >= deadline {
                        return None;
                    }
                    std::thread::sleep(discover_sleep(deadline - now));
                }
            }
        }
    }

    pub fn from_file(file: HubFile) -> Client {
        Client {
            base: file.url(),
            token: file.token,
        }
    }

    pub fn url(&self) -> &str {
        &self.base
    }

    /// Whether the hub answers an authenticated request. This is the only liveness test: a bound
    /// port alone is not a hub, and a wrong secret is not this machine's hub.
    ///
    /// One attempt, no retries: [`Hub::start`] uses this to tell a live hub from a stale file
    /// it is about to replace, where waiting out a retry budget would only delay the
    /// replacement. Callers attaching as surfaces use [`Client::discover`], which retries.
    pub fn ping(&self) -> bool {
        self.ping_result().is_ok()
    }

    fn ping_result(&self) -> Result<(), String> {
        self.request("GET", "/link/ping", None).map(|_| ())
    }

    /// The full runtime snapshot — transcripts, bots, approvals with previews — for a
    /// surface attaching to this runtime as a peer, not watching it as a device.
    pub fn snapshot(&self) -> Result<vikram_runtime::types::StateSnapshot, String> {
        let body = self.request("GET", "/snapshot", None)?;
        serde_json::from_value(body).map_err(|e| format!("cannot read the snapshot: {e}"))
    }

    /// The runtime's meters alone, without pulling every live transcript the
    /// way [`Client::snapshot`] does to reach them.
    pub fn metrics(&self) -> Result<vikram_runtime::types::Metrics, String> {
        let body = self.request("GET", "/link/metrics", None)?;
        let metrics = body
            .get("metrics")
            .cloned()
            .ok_or_else(|| "the hub's metrics reply has no `metrics`".to_owned())?;
        serde_json::from_value(metrics).map_err(|e| format!("cannot read the metrics: {e}"))
    }

    /// Bot snapshots alone, serialized as the snapshot's `bots` field carries them.
    pub fn bots(&self) -> Result<Vec<vikram_runtime::types::BotSnapshot>, String> {
        let body = self.request("GET", "/link/bots", None)?;
        let rows = body
            .get("bots")
            .cloned()
            .ok_or_else(|| "the hub's bots reply has no `bots`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the bots: {e}"))
    }

    /// Background tasks alone, serialized as the snapshot's `tasks` field carries them.
    pub fn tasks(&self) -> Result<Vec<vikram_runtime::types::BackgroundTask>, String> {
        let body = self.request("GET", "/link/tasks", None)?;
        let rows = body
            .get("tasks")
            .cloned()
            .ok_or_else(|| "the hub's tasks reply has no `tasks`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the tasks: {e}"))
    }

    /// The workspace root alone, serialized as the snapshot's `workspace_root` field.
    pub fn workspace_root(&self) -> Result<PathBuf, String> {
        let body = self.request("GET", "/link/workspace", None)?;
        let root = body
            .get("workspace_root")
            .cloned()
            .ok_or_else(|| "the hub's workspace reply has no `workspace_root`".to_owned())?;
        serde_json::from_value(root).map_err(|e| format!("cannot read the workspace root: {e}"))
    }

    /// The runtime status alone, serialized as the snapshot's `status` field.
    pub fn status(&self) -> Result<RuntimeStatus, String> {
        let body = self.request("GET", "/link/status", None)?;
        let status = body
            .get("status")
            .cloned()
            .ok_or_else(|| "the hub's status reply has no `status`".to_owned())?;
        serde_json::from_value(status).map_err(|e| format!("cannot read the status: {e}"))
    }

    /// The full session catalogue: every session the store knows, closed tabs included,
    /// with titles and message counts — what a peer surface's session picker lists.
    pub fn session_catalogue(&self) -> Result<Vec<vikram_runtime::types::SessionSummary>, String> {
        let body = self.request("GET", "/link/catalogue", None)?;
        let rows = body
            .get("sessions")
            .cloned()
            .ok_or_else(|| "the hub's catalogue reply has no `sessions`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the catalogue: {e}"))
    }

    pub fn sessions(&self) -> Result<Vec<SessionBrief>, String> {
        let body = self.request("GET", "/sessions", None)?;
        let rows = body
            .get("sessions")
            .cloned()
            .ok_or_else(|| "the hub's /sessions reply has no `sessions`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the session list: {e}"))
    }

    pub fn create_session(&self, title: Option<&str>) -> Result<SessionId, String> {
        let body = json!({ "title": title });
        let reply = self.request("POST", "/sessions", Some(&body))?;
        reply
            .get("session")
            .cloned()
            .ok_or_else(|| "the hub's session reply has no `session`".to_owned())
            .and_then(|id| {
                serde_json::from_value(id).map_err(|e| format!("cannot read the new session: {e}"))
            })
    }

    pub fn submit(&self, session: &SessionId, text: &str) -> Result<(), String> {
        self.submit_with_model(session, text, None)
    }

    /// Submit one turn pinned to `model` for that turn alone — the hosting runtime's standing
    /// model (and this session's) is not switched, unlike [`Self::set_model`]. `None` is an
    /// ordinary submit and sends no `model` field at all.
    pub fn submit_with_model(
        &self,
        session: &SessionId,
        text: &str,
        model: Option<&str>,
    ) -> Result<(), String> {
        let mut body = json!({ "text": text });
        if let Some(model) = model {
            body["model"] = json!(model);
        }
        self.request("POST", &format!("/sessions/{session}/submit"), Some(&body))?;
        Ok(())
    }

    /// Submit a whole message — image blocks included — exactly as an in-process caller
    /// hands one to `submit_message`.
    pub fn submit_message(&self, session: &SessionId, message: &Message) -> Result<(), String> {
        let body = json!({ "message": message });
        self.request("POST", &format!("/sessions/{session}/message"), Some(&body))?;
        Ok(())
    }

    /// Post a host message into a session without starting a turn.
    pub fn post_message(&self, session: &SessionId, text: &str) -> Result<(), String> {
        let body = json!({ "text": text });
        self.request("POST", &format!("/sessions/{session}/post"), Some(&body))?;
        Ok(())
    }

    pub fn cancel(&self, session: &SessionId) -> Result<(), String> {
        self.request("POST", &format!("/sessions/{session}/cancel"), None)?;
        Ok(())
    }

    pub fn approvals(&self) -> Result<Vec<ApprovalRow>, String> {
        let body = self.request("GET", "/link/approvals", None)?;
        let rows = body
            .get("approvals")
            .cloned()
            .ok_or_else(|| "the hub's approval reply has no `approvals`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the approvals: {e}"))
    }

    pub fn answer_approval(
        &self,
        approval: &ApprovalId,
        allow: bool,
        persist: bool,
    ) -> Result<(), String> {
        let body = json!({ "allow": allow, "persist": persist });
        self.request("POST", &format!("/link/approvals/{approval}"), Some(&body))?;
        Ok(())
    }

    /// The runtime's permission posture and the postures it may take, spelled as the CLI
    /// accepts them (`ask`, …).
    pub fn mode(&self) -> Result<(String, Vec<String>), String> {
        let body = self.request("GET", "/link/mode", None)?;
        let mode = body
            .get("mode")
            .and_then(Value::as_str)
            .ok_or_else(|| "the hub's mode reply has no `mode`".to_owned())?
            .to_owned();
        let modes = body
            .get("modes")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok((mode, modes))
    }

    /// Change a session's permission posture on the hosting runtime.
    pub fn set_mode(&self, session: &SessionId, mode: &str) -> Result<(), String> {
        let body = json!({ "mode": mode });
        self.request("POST", &format!("/sessions/{session}/mode"), Some(&body))?;
        Ok(())
    }

    /// Declare a session's acceptance check on the hosting runtime, or clear it with `None`.
    pub fn set_verify_command(
        &self,
        session: &SessionId,
        command: Option<&str>,
    ) -> Result<(), String> {
        let body = json!({ "command": command });
        self.request("POST", &format!("/sessions/{session}/verify"), Some(&body))?;
        Ok(())
    }

    /// Annotate the last turn's recorded experience; the reply is the runtime's own note.
    pub fn record_feedback(&self, session: &SessionId, text: &str) -> Result<String, String> {
        let body = json!({ "text": text });
        let reply = self.request(
            "POST",
            &format!("/sessions/{session}/feedback"),
            Some(&body),
        )?;
        reply
            .get("note")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "the hub's feedback reply has no `note`".to_owned())
    }

    /// Load a durable session into the hosting runtime and name it back.
    pub fn open_session(&self, session: &SessionId) -> Result<SessionId, String> {
        let reply = self.request("POST", &format!("/sessions/{session}/open"), None)?;
        reply
            .get("session")
            .cloned()
            .ok_or_else(|| "the hub's open reply has no `session`".to_owned())
            .and_then(|id| {
                serde_json::from_value(id)
                    .map_err(|e| format!("cannot read the opened session: {e}"))
            })
    }

    /// Hand the running turn a follow-up instruction.
    pub fn steer(&self, session: &SessionId, text: &str) -> Result<(), String> {
        let body = json!({ "text": text });
        self.request("POST", &format!("/sessions/{session}/steer"), Some(&body))?;
        Ok(())
    }

    /// Set a session aside on the hosting runtime: its tab closes, its journal stays.
    pub fn close_session(&self, session: &SessionId) -> Result<(), String> {
        self.request("POST", &format!("/sessions/{session}/close"), None)?;
        Ok(())
    }

    /// Retitle a session on the hosting runtime.
    pub fn rename_session(&self, session: &SessionId, title: &str) -> Result<(), String> {
        let body = json!({ "title": title });
        self.request("POST", &format!("/sessions/{session}/rename"), Some(&body))?;
        Ok(())
    }

    /// Answer a question the agent put to its operator.
    pub fn answer_question(&self, request_id: &str, answer: &str) -> Result<(), String> {
        let body = json!({ "answer": answer });
        self.request(
            "POST",
            &format!("/link/questions/{request_id}/answer"),
            Some(&body),
        )?;
        Ok(())
    }

    /// Set a pending question aside without answering.
    pub fn dismiss_question(&self, request_id: &str) -> Result<(), String> {
        self.request(
            "POST",
            &format!("/link/questions/{request_id}/dismiss"),
            None,
        )?;
        Ok(())
    }

    /// Rewrite one pending message (`target` as `pending_list` names it: `steer` or `q<n>`).
    pub fn pending_update(
        &self,
        session: &SessionId,
        target: &str,
        text: &str,
    ) -> Result<(), String> {
        let body = json!({ "op": "update", "target": target, "text": text });
        self.pending(session, &body)
    }

    /// Remove one pending message.
    pub fn pending_remove(&self, session: &SessionId, target: &str) -> Result<(), String> {
        let body = json!({ "op": "remove", "target": target });
        self.pending(session, &body)
    }

    /// Reorder one pending message by `delta` places.
    pub fn pending_move(
        &self,
        session: &SessionId,
        target: &str,
        delta: isize,
    ) -> Result<(), String> {
        let body = json!({ "op": "move", "target": target, "delta": delta });
        self.pending(session, &body)
    }

    /// Flip one pending message between steer and queue (or back).
    pub fn pending_flip(&self, session: &SessionId, target: &str) -> Result<(), String> {
        let body = json!({ "op": "flip", "target": target });
        self.pending(session, &body)
    }

    fn pending(&self, session: &SessionId, body: &Value) -> Result<(), String> {
        self.request("POST", &format!("/sessions/{session}/pending"), Some(body))?;
        Ok(())
    }

    /// Run a user command in the session on the hosting runtime.
    pub fn run_user_command(&self, session: &SessionId, command: &str) -> Result<(), String> {
        let body = json!({ "command": command });
        self.request(
            "POST",
            &format!("/sessions/{session}/run-command"),
            Some(&body),
        )?;
        Ok(())
    }

    /// Compact the session's context on the hosting runtime and report what it did.
    pub fn compact_now(
        &self,
        session: &SessionId,
    ) -> Result<vikram_runtime::compaction::CompactionReport, String> {
        let reply = self.request("POST", &format!("/sessions/{session}/compact"), None)?;
        let report = reply
            .get("report")
            .cloned()
            .ok_or_else(|| "the hub's compact reply has no `report`".to_owned())?;
        serde_json::from_value(report).map_err(|e| format!("cannot read the compact report: {e}"))
    }

    /// Export a session's transcript (`json` or `markdown`) from the hosting runtime.
    pub fn export_session(&self, session: &SessionId, format: &str) -> Result<String, String> {
        let reply = self.request(
            "GET",
            &format!("/sessions/{session}/export?format={format}"),
            None,
        )?;
        reply
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "the hub's export reply has no `text`".to_owned())
    }

    /// The durable allow-list on the hosting runtime.
    pub fn allow_list(&self) -> Result<Vec<vikram_policy::Rule>, String> {
        let body = self.request("GET", "/link/allowlist", None)?;
        let rows = body
            .get("rules")
            .cloned()
            .ok_or_else(|| "the hub's allow-list reply has no `rules`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the allow-list: {e}"))
    }

    /// Keep an approval past this request by saving its amendment as a durable rule.
    pub fn allow(&self, session: &SessionId, amendment: &str) -> Result<(), String> {
        let body = json!({ "amendment": amendment });
        self.request("POST", &format!("/sessions/{session}/allow"), Some(&body))?;
        Ok(())
    }

    /// Drop the allow-list rule at `index`, returning what was removed.
    pub fn unallow(&self, index: usize) -> Result<vikram_policy::Rule, String> {
        let body = json!({ "index": index });
        let reply = self.request("POST", "/link/allowlist/remove", Some(&body))?;
        let rule = reply
            .get("rule")
            .cloned()
            .ok_or_else(|| "the hub's unallow reply has no `rule`".to_owned())?;
        serde_json::from_value(rule).map_err(|e| format!("cannot read the removed rule: {e}"))
    }

    /// Create a bot on the hosting runtime.
    pub fn bot_create(
        &self,
        name: &str,
        role: &str,
        description: &str,
    ) -> Result<vikram_contracts::BotId, String> {
        let body = json!({ "name": name, "role": role, "description": description });
        let reply = self.request("POST", "/link/bots", Some(&body))?;
        reply
            .get("bot")
            .cloned()
            .ok_or_else(|| "the hub's bot reply has no `bot`".to_owned())
            .and_then(|id| {
                serde_json::from_value(id).map_err(|e| format!("cannot read the new bot: {e}"))
            })
    }

    fn bot_op(
        &self,
        bot: &vikram_contracts::BotId,
        op: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        self.request("POST", &format!("/link/bots/{bot}/{op}"), body)
    }

    pub fn bot_rename(&self, bot: &vikram_contracts::BotId, name: &str) -> Result<(), String> {
        self.bot_op(bot, "rename", Some(&json!({ "name": name })))?;
        Ok(())
    }

    pub fn bot_set_role(&self, bot: &vikram_contracts::BotId, role: &str) -> Result<(), String> {
        self.bot_op(bot, "role", Some(&json!({ "role": role })))?;
        Ok(())
    }

    pub fn bot_set_soul(&self, bot: &vikram_contracts::BotId, soul: &str) -> Result<(), String> {
        self.bot_op(bot, "soul", Some(&json!({ "soul": soul })))?;
        Ok(())
    }

    pub fn bot_delete(&self, bot: &vikram_contracts::BotId) -> Result<(), String> {
        self.bot_op(bot, "delete", None)?;
        Ok(())
    }

    fn bot_session(&self, bot: &vikram_contracts::BotId, op: &str) -> Result<SessionId, String> {
        let reply = self.bot_op(bot, op, None)?;
        reply
            .get("session")
            .cloned()
            .ok_or_else(|| "the hub's bot reply has no `session`".to_owned())
            .and_then(|id| {
                serde_json::from_value(id).map_err(|e| format!("cannot read the bot session: {e}"))
            })
    }

    /// The bot's own conversation, opened on the hosting runtime.
    pub fn bot_chat(&self, bot: &vikram_contracts::BotId) -> Result<SessionId, String> {
        self.bot_session(bot, "chat")
    }

    /// A fresh conversation for the bot, opened on the hosting runtime.
    pub fn bot_new_chat(&self, bot: &vikram_contracts::BotId) -> Result<SessionId, String> {
        self.bot_session(bot, "new-chat")
    }

    /// Pause, resume or stop a bot (`control` is one of those words).
    pub fn control_bot(&self, bot: &vikram_contracts::BotId, control: &str) -> Result<(), String> {
        self.bot_op(bot, "control", Some(&json!({ "control": control })))?;
        Ok(())
    }

    /// Create a HIVE roster on the hosting runtime.
    pub fn hive_roster_create(&self, name: &str) -> Result<(), String> {
        self.request("POST", "/link/hives", Some(&json!({ "name": name })))?;
        Ok(())
    }

    /// Every HIVE roster on the hosting runtime.
    pub fn hive_roster_list(&self) -> Result<Vec<vikram_runtime::hive_roster::HiveRoster>, String> {
        let body = self.request("GET", "/link/hives", None)?;
        let rows = body
            .get("rosters")
            .cloned()
            .ok_or_else(|| "the hub's hive reply has no `rosters`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the rosters: {e}"))
    }

    /// One HIVE roster by name, when the hosting runtime has it.
    pub fn hive_roster_get(
        &self,
        name: &str,
    ) -> Result<Option<vikram_runtime::hive_roster::HiveRoster>, String> {
        match self.request("POST", "/link/hives/get", Some(&json!({ "name": name }))) {
            Ok(reply) => {
                let roster = reply
                    .get("roster")
                    .cloned()
                    .ok_or_else(|| "the hub's hive reply has no `roster`".to_owned())?;
                serde_json::from_value(roster)
                    .map(Some)
                    .map_err(|e| format!("cannot read the roster: {e}"))
            }
            Err(err) if err.contains("404") => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Take a bot out of a roster on the hosting runtime.
    pub fn hive_roster_remove_member(
        &self,
        roster: &str,
        bot: &vikram_contracts::BotId,
    ) -> Result<(), String> {
        self.request(
            "POST",
            "/link/hives/remove-member",
            Some(&json!({ "roster": roster, "bot": bot })),
        )?;
        Ok(())
    }

    /// Delete a HIVE roster on the hosting runtime.
    pub fn hive_roster_delete(&self, name: &str) -> Result<(), String> {
        self.request("POST", "/link/hives/delete", Some(&json!({ "name": name })))?;
        Ok(())
    }

    /// Start a hive run on the hosting runtime. The host accepts and returns at once (202): a
    /// run goes to its transcript end and can take minutes, far past this client's request
    /// timeout, so completion is followed on the event stream (see [`hive_run_notice`]) and
    /// the outcome read back with [`Client::hive_run_get`].
    pub fn hive_run(
        &self,
        hive: &HiveId,
        message: &str,
        parallel: bool,
    ) -> Result<HiveRunStarted, String> {
        let body = json!({ "hive": hive, "message": message, "parallel": parallel });
        let reply = self.request("POST", "/link/hives/run", Some(&body))?;
        let run = reply
            .get("run")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "the hub's hive-run reply has no `run`".to_owned())?;
        let hive = reply
            .get("hive")
            .cloned()
            .and_then(|id| serde_json::from_value(id).ok())
            .unwrap_or_else(|| hive.clone());
        Ok(HiveRunStarted { run, hive })
    }

    /// One started hive run's outcome: `running`, `finished` (with the transcript rows the
    /// run added) or `failed` (with the runtime's own error). While running, `messages` is
    /// empty — the run's rows land in the store as it goes, but the caller reads the run's
    /// output once, at the end, exactly as a direct `hive_run` hands it back.
    pub fn hive_run_get(&self, run: &str) -> Result<HiveRunStatus, String> {
        let reply = self.request("POST", "/link/hives/run/get", Some(&json!({ "run": run })))?;
        let status = reply
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "the hub's hive-run reply has no `status`".to_owned())?;
        let hive = reply
            .get("hive")
            .cloned()
            .ok_or_else(|| "the hub's hive-run reply has no `hive`".to_owned())
            .and_then(|id| {
                serde_json::from_value(id).map_err(|e| format!("cannot read the hive: {e}"))
            })?;
        let messages = reply
            .get("messages")
            .cloned()
            .map(|rows| {
                serde_json::from_value(rows).map_err(|e| format!("cannot read the messages: {e}"))
            })
            .transpose()?
            .unwrap_or_default();
        let error = reply
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(HiveRunStatus {
            run: run.to_owned(),
            hive,
            status,
            messages,
            error,
        })
    }

    /// Mark a background task done (or failed, per its state) on the hosting runtime.
    pub fn complete_task(
        &self,
        id: &str,
        state: &vikram_runtime::types::TaskState,
    ) -> Result<(), String> {
        self.request(
            "POST",
            "/link/tasks/complete",
            Some(&json!({ "id": id, "state": state })),
        )?;
        Ok(())
    }

    /// Every discovered skill on the hosting runtime (metadata; bodies load on demand).
    pub fn skill_list(&self) -> Result<Vec<vikram_runtime::skills::Skill>, String> {
        let body = self.request("GET", "/link/skills", None)?;
        let rows = body
            .get("skills")
            .cloned()
            .ok_or_else(|| "the hub's skill reply has no `skills`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the skills: {e}"))
    }

    /// One skill by name, instructions included, when the hosting runtime has it.
    pub fn skill_get(&self, name: &str) -> Result<Option<vikram_runtime::skills::Skill>, String> {
        match self.request("POST", "/link/skills/get", Some(&json!({ "name": name }))) {
            Ok(reply) => {
                let skill = reply
                    .get("skill")
                    .cloned()
                    .ok_or_else(|| "the hub's skill reply has no `skill`".to_owned())?;
                serde_json::from_value(skill)
                    .map(Some)
                    .map_err(|e| format!("cannot read the skill: {e}"))
            }
            Err(err) if err.contains("404") => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn skill_named(&self, op: &str, body: &Value) -> Result<(), String> {
        let path = if op.is_empty() {
            "/link/skills".to_owned()
        } else {
            format!("/link/skills/{op}")
        };
        self.request("POST", &path, Some(body))?;
        Ok(())
    }

    pub fn skill_create(&self, name: &str, description: &str, body: &str) -> Result<(), String> {
        self.skill_named(
            "",
            &json!({ "name": name, "description": description, "body": body }),
        )
    }

    pub fn skill_rename(&self, name: &str, new_name: &str) -> Result<(), String> {
        self.skill_named("rename", &json!({ "name": name, "new_name": new_name }))
    }

    pub fn skill_delete(&self, name: &str) -> Result<(), String> {
        self.skill_named("delete", &json!({ "name": name }))
    }

    pub fn skill_import(&self, path: &str) -> Result<(), String> {
        self.skill_named("import", &json!({ "path": path }))
    }

    pub fn skill_enable(&self, name: &str) -> Result<(), String> {
        self.skill_named("enable", &json!({ "name": name }))
    }

    pub fn skill_disable(&self, name: &str) -> Result<(), String> {
        self.skill_named("disable", &json!({ "name": name }))
    }

    /// Installed plugins and their states on the hosting runtime.
    pub fn plugin_states(&self) -> Result<Vec<(String, String, String)>, String> {
        let body = self.request("GET", "/link/plugins", None)?;
        let rows = body
            .get("plugins")
            .cloned()
            .ok_or_else(|| "the hub's plugin reply has no `plugins`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the plugins: {e}"))
    }

    /// Install a plugin from a host path; returns its id.
    pub fn plugin_install(&self, path: &std::path::Path) -> Result<String, String> {
        let reply = self.request(
            "POST",
            "/link/plugins/install",
            Some(&json!({ "path": path })),
        )?;
        reply
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "the hub's install reply has no `id`".to_owned())
    }

    pub fn plugin_uninstall(&self, id: &str) -> Result<(), String> {
        self.request(
            "POST",
            "/link/plugins/uninstall",
            Some(&json!({ "id": id })),
        )?;
        Ok(())
    }

    pub fn plugin_set_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        self.request(
            "POST",
            "/link/plugins/enabled",
            Some(&json!({ "id": id, "enabled": enabled })),
        )?;
        Ok(())
    }

    /// Every active memory entry across scopes: (scope, key, value).
    pub fn memory_list_all(&self) -> Result<Vec<(String, String, String)>, String> {
        let body = self.request("GET", "/link/memory", None)?;
        let rows = body
            .get("entries")
            .cloned()
            .ok_or_else(|| "the hub's memory reply has no `entries`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the memory entries: {e}"))
    }

    pub fn memory_save(&self, key: &str, value: &str, scope: &str) -> Result<(), String> {
        self.request(
            "POST",
            "/link/memory",
            Some(&json!({ "key": key, "value": value, "scope": scope })),
        )?;
        Ok(())
    }

    pub fn memory_delete(&self, key: &str, scope: &str) -> Result<bool, String> {
        let reply = self.request(
            "POST",
            "/link/memory/delete",
            Some(&json!({ "key": key, "scope": scope })),
        )?;
        reply
            .get("deleted")
            .and_then(Value::as_bool)
            .ok_or_else(|| "the hub's memory-delete reply has no `deleted`".to_owned())
    }

    /// MCP servers on the hosting runtime: (name, transport, tool count).
    pub fn mcp_servers(&self) -> Result<Vec<(String, String, usize)>, String> {
        let body = self.request("GET", "/link/mcp", None)?;
        let rows = body
            .get("servers")
            .cloned()
            .ok_or_else(|| "the hub's MCP reply has no `servers`".to_owned())?;
        serde_json::from_value(rows).map_err(|e| format!("cannot read the MCP servers: {e}"))
    }

    /// Flip one MCP server's visibility; the reply is the runtime's own sentence.
    pub fn toggle_mcp_visibility(&self, server: &str) -> Result<String, String> {
        let reply = self.request(
            "POST",
            "/link/mcp/visibility",
            Some(&json!({ "server": server })),
        )?;
        reply
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "the hub's MCP reply has no `message`".to_owned())
    }

    /// The tool registry on the hosting runtime: each spec beside its enabled flag.
    pub fn tool_specs(&self) -> Result<Vec<(vikram_runtime::provider::ToolSpec, bool)>, String> {
        let body = self.request("GET", "/link/tools", None)?;
        let rows = body
            .get("tools")
            .cloned()
            .ok_or_else(|| "the hub's tools reply has no `tools`".to_owned())?;
        let rows = rows
            .as_array()
            .ok_or_else(|| "the hub's tools reply is not a list".to_owned())?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let spec: vikram_runtime::provider::ToolSpec = serde_json::from_value(
                row.get("spec")
                    .cloned()
                    .ok_or_else(|| "a tool row has no `spec`".to_owned())?,
            )
            .map_err(|e| format!("cannot read a tool spec: {e}"))?;
            let enabled = row.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            out.push((spec, enabled));
        }
        Ok(out)
    }

    pub fn tool_enable(&self, name: &str) -> Result<(), String> {
        self.request("POST", &format!("/link/tools/{name}/enable"), None)?;
        Ok(())
    }

    pub fn tool_disable(&self, name: &str) -> Result<(), String> {
        self.request("POST", &format!("/link/tools/{name}/disable"), None)?;
        Ok(())
    }

    /// Rewire the hosting runtime's provider (endpoint, key env var, provider name).
    pub fn set_provider(
        &self,
        base_url: &str,
        api_key_env: &str,
        provider: &str,
    ) -> Result<(), String> {
        self.request(
            "POST",
            "/link/provider",
            Some(&json!({
                "base_url": base_url,
                "api_key_env": api_key_env,
                "provider": provider,
            })),
        )?;
        Ok(())
    }

    /// Switch one session's model on the hosting runtime.
    pub fn set_model(&self, session: &SessionId, model: &str) -> Result<(), String> {
        self.request(
            "POST",
            &format!("/sessions/{session}/model"),
            Some(&json!({ "model": model })),
        )?;
        Ok(())
    }

    /// Ask the hosting runtime to refresh its model list.
    pub fn refresh_models(&self) -> Result<(), String> {
        self.request("POST", "/link/models/refresh", None)?;
        Ok(())
    }

    /// Reload the hosting runtime's configuration from disk.
    pub fn reload_config(&self) -> Result<(), String> {
        self.request("POST", "/link/config/reload", None)?;
        Ok(())
    }

    /// Hook names the hub's trigger backend subscribes to (`GET /triggers`). A hub with no
    /// trigger backend answers 503, which surfaces as an error here rather than an empty list.
    pub fn list_triggers(&self) -> Result<Vec<String>, String> {
        let value = self.request("GET", "/triggers", None)?;
        value
            .get("hooks")
            .and_then(Value::as_array)
            .map(|hooks| {
                hooks
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .ok_or_else(|| "the hub's trigger list has no `hooks` field".to_string())
    }

    /// Fire hook `name` (`POST /triggers/<name>`). The optional detail is stored verbatim as
    /// the event payload; an empty value or `None` posts an empty body.
    pub fn fire_trigger(&self, name: &str, detail: Option<&Value>) -> Result<Value, String> {
        if !vikram_contracts::hook::hook_name_ok(name) {
            return Err(format!(
                "`{name}` is not a hook name: letters, digits and `-._~`, at most {} characters",
                vikram_contracts::hook::HOOK_NAME_MAX
            ));
        }
        self.request("POST", &format!("/triggers/{name}"), detail)
    }

    /// The live event stream. The thread ends when the stream closes, the hub goes away, or the
    /// receiver is dropped. A full queue parks the reader and lets the server's own lag accounting
    /// report the gap, exactly as the in-process feed does.
    pub fn events(&self) -> Result<Receiver<WireEvent>, String> {
        let (sender, receiver) = sync_channel(1024);
        let url = format!("ws://{}/events?token={}", self.addr(), self.token);
        std::thread::Builder::new()
            .name("vikram-hub-events".to_owned())
            .spawn(move || {
                // The handshake gets the same retry budget as discovery: one 400ms attempt
                // against a hub whose serve thread is starved under load would end the
                // stream before it began, silently for the receiver.
                let deadline = Instant::now() + DISCOVER_BUDGET;
                let mut socket = loop {
                    match open(&url) {
                        Ok(socket) => break socket,
                        Err(err) => {
                            let now = Instant::now();
                            if !event_open_retryable(&err) || now >= deadline {
                                eprintln!("vikram hub: {err}");
                                return;
                            }
                            std::thread::sleep(discover_sleep(deadline - now));
                        }
                    }
                };
                let _ = socket.get_mut().set_read_timeout(Some(WS_READ_TICK));
                loop {
                    match socket.read() {
                        Ok(tungstenite::Message::Text(text)) => {
                            let event = match serde_json::from_str::<WireEvent>(text.as_str()) {
                                Ok(event) => event,
                                Err(err) => {
                                    eprintln!("vikram hub: skipping an unreadable event ({err})");
                                    continue;
                                }
                            };
                            if sender.send(event).is_err() {
                                return;
                            }
                        }
                        Ok(tungstenite::Message::Close(_)) => return,
                        Ok(_) => {}
                        Err(tungstenite::Error::Io(err))
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(
                            tungstenite::Error::ConnectionClosed
                            | tungstenite::Error::AlreadyClosed,
                        ) => return,
                        Err(err) => {
                            eprintln!("vikram hub: the event stream ended ({err})");
                            return;
                        }
                    }
                }
            })
            .map_err(|e| format!("cannot start the hub event thread: {e}"))?;
        Ok(receiver)
    }

    fn addr(&self) -> &str {
        self.base.trim_start_matches("http://")
    }

    /// One request, one reply. The body is JSON in and JSON out; a non-2xx answer is an `Err` that
    /// carries the server's own reason rather than a status a caller has to decode.
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let payload = match body {
            Some(value) => {
                serde_json::to_vec(value).map_err(|e| format!("cannot encode the request: {e}"))?
            }
            None => Vec::new(),
        };
        let mut stream = connect(self.addr())?;
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.addr(),
            self.token,
            payload.len()
        );
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(&payload))
            .and_then(|()| stream.flush())
            .map_err(|e| format!("cannot send to the hub: {e}"))?;
        let raw = read_to_end(&mut stream)?;
        let text = String::from_utf8_lossy(&raw);
        let (status, body) = split_response(&text)?;
        let value: Value = serde_json::from_str(body.trim()).unwrap_or_else(|_| json!({}));
        if (200..300).contains(&status) {
            return Ok(value);
        }
        let reason = value
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| body.trim().to_owned());
        Err(format!("the hub answered {status}: {reason}"))
    }
}

/// One event from a bridged hub feed: a runtime event, or the gap where some were dropped
/// (the same signal the in-process bus gives a lagging reader, answered by a resync).
#[derive(Clone, Debug)]
pub enum BridgeEvent {
    Event(Box<RuntimeEvent>),
    Lagged(u64),
}

/// Project one wire event back into the runtime event a local consumer would have received
/// in process. Lossless kinds copy field for field. The three summarised kinds
/// (`SessionCreated`/`SessionUpdated`/`BotChanged`) resolve against `snapshot` — the caller
/// fetches it fresh for those — and are dropped (`None`) when the snapshot does not carry
/// the row, rather than fabricating a partial snapshot the consumer would trust. `Lagged`
/// also maps to `None`; the bridge surfaces it as [`BridgeEvent::Lagged`] instead.
pub fn runtime_event(wire: &WireEvent, snapshot: Option<&StateSnapshot>) -> Option<RuntimeEvent> {
    use crate::wire::{EventKind, WireLevel};

    let event = match &wire.event {
        EventKind::Status { status } => RuntimeEvent::Status(status.clone()),
        EventKind::Metrics { metrics } => RuntimeEvent::Metrics(metrics.clone()),
        EventKind::SessionCreated(row) => RuntimeEvent::SessionCreated(
            snapshot?
                .sessions
                .iter()
                .find(|session| session.id == row.session)?
                .clone(),
        ),
        EventKind::SessionUpdated(row) => RuntimeEvent::SessionUpdated(
            snapshot?
                .sessions
                .iter()
                .find(|session| session.id == row.session)?
                .clone(),
        ),
        EventKind::SessionClosed { session } => RuntimeEvent::SessionClosed(session.clone()),
        EventKind::UserMessage {
            session,
            turn,
            text,
        } => RuntimeEvent::UserMessage {
            session: session.clone(),
            turn: turn.clone(),
            text: text.clone(),
        },
        EventKind::StreamStarted { session, turn } => RuntimeEvent::StreamStarted {
            session: session.clone(),
            turn: turn.clone(),
        },
        EventKind::StreamDelta {
            session,
            turn,
            text,
        } => RuntimeEvent::StreamDelta {
            session: session.clone(),
            turn: turn.clone(),
            text: text.clone(),
        },
        EventKind::StreamThinkingDelta {
            session,
            turn,
            text,
        } => RuntimeEvent::StreamThinkingDelta {
            session: session.clone(),
            turn: turn.clone(),
            text: text.clone(),
        },
        EventKind::StreamReset { session, turn } => RuntimeEvent::StreamReset {
            session: session.clone(),
            turn: turn.clone(),
        },
        EventKind::MessageCommitted { session, message } => RuntimeEvent::MessageCommitted {
            session: session.clone(),
            message: message.clone(),
        },
        EventKind::ToolStarted {
            session,
            call,
            name,
            summary,
            resource,
            arguments,
            cwd,
        } => RuntimeEvent::ToolStarted {
            session: session.clone(),
            call: call.clone(),
            name: name.clone(),
            summary: summary.clone(),
            resource: resource.clone(),
            arguments: arguments.clone(),
            cwd: cwd.clone(),
        },
        EventKind::ToolFinished {
            session,
            call,
            name,
            ok,
            summary,
            content,
            resource,
            arguments,
            cwd,
            duration_ms,
        } => RuntimeEvent::ToolFinished {
            session: session.clone(),
            call: call.clone(),
            name: name.clone(),
            ok: *ok,
            summary: summary.clone(),
            content: content.clone(),
            resource: resource.clone(),
            arguments: arguments.clone(),
            cwd: cwd.clone(),
            duration_ms: *duration_ms,
        },
        EventKind::TurnFinished {
            session,
            turn,
            state,
            outcome,
        } => RuntimeEvent::TurnFinished {
            session: session.clone(),
            turn: turn.clone(),
            state: *state,
            outcome: *outcome,
        },
        EventKind::BotChanged(row) => RuntimeEvent::BotChanged(
            snapshot?
                .bots
                .iter()
                .find(|bot| bot.profile.id == row.bot)?
                .clone(),
        ),
        EventKind::AgentRemoved { bot } => RuntimeEvent::AgentRemoved(bot.clone()),
        EventKind::HiveRosterChanged { team } => RuntimeEvent::HiveRosterChanged(team.clone()),
        EventKind::TeamRemoved { team } => RuntimeEvent::TeamRemoved(team.clone()),
        EventKind::TaskChanged { task } => RuntimeEvent::TaskChanged(task.clone()),
        EventKind::ApprovalRequested(row) => RuntimeEvent::ApprovalRequested(ApprovalPrompt {
            approval: row.approval.clone(),
            session: row.session.clone(),
            verb: row.verb.clone(),
            resource: row.resource.clone(),
            reason: row.reason.clone(),
            amendment: row.amendment.clone(),
            preview: row.preview.clone(),
        }),
        EventKind::ModeChanged {
            session,
            previous,
            mode,
        } => RuntimeEvent::ModeChanged {
            session: session.clone(),
            previous: *previous,
            mode: *mode,
        },
        EventKind::ApprovalResolved { approval, allowed } => RuntimeEvent::ApprovalResolved {
            approval: approval.clone(),
            allowed: *allowed,
        },
        EventKind::UserQuestion {
            session,
            question,
            choices,
            request_id,
        } => RuntimeEvent::UserQuestion {
            session: session.clone(),
            question: question.clone(),
            choices: choices.clone(),
            request_id: request_id.clone(),
        },
        EventKind::UserAnswerResolved { request_id, answer } => RuntimeEvent::UserAnswerResolved {
            request_id: request_id.clone(),
            answer: answer.clone(),
        },
        EventKind::McpChanged {
            configured,
            connected,
            tools,
        } => RuntimeEvent::McpChanged {
            configured: *configured,
            connected: *connected,
            tools: *tools,
        },
        EventKind::PluginsChanged { installed, loaded } => RuntimeEvent::PluginsChanged {
            installed: *installed,
            loaded: *loaded,
        },
        EventKind::SkillsChanged { discovered, loaded } => RuntimeEvent::SkillsChanged {
            discovered: *discovered,
            loaded: *loaded,
        },
        EventKind::ContextCompacted {
            session,
            folded,
            kept,
            before_tokens,
            after_tokens,
            through_seq,
        } => RuntimeEvent::ContextCompacted {
            session: session.clone(),
            folded: *folded,
            kept: *kept,
            before_tokens: *before_tokens,
            after_tokens: *after_tokens,
            through_seq: *through_seq,
        },
        EventKind::ContextPruned {
            session,
            replaced,
            saved_tokens,
        } => RuntimeEvent::ContextPruned {
            session: session.clone(),
            replaced: *replaced,
            saved_tokens: *saved_tokens,
        },
        EventKind::ContextMetered { session, meter } => RuntimeEvent::ContextMetered {
            session: session.clone(),
            meter: meter.clone(),
        },
        EventKind::ModelsListed { models, error } => RuntimeEvent::ModelsListed {
            models: models.clone(),
            error: error.clone(),
        },
        EventKind::Notice { level, text } => RuntimeEvent::Notice {
            level: match level {
                WireLevel::Info => NoticeLevel::Info,
                WireLevel::Warn => NoticeLevel::Warn,
                WireLevel::Error => NoticeLevel::Error,
            },
            text: text.clone(),
        },
        EventKind::PlanUpdated { session, plan } => RuntimeEvent::PlanUpdated {
            session: session.clone(),
            plan: plan.clone(),
        },
        EventKind::Error { text } => RuntimeEvent::Error { text: text.clone() },
        EventKind::Shutdown => RuntimeEvent::Shutdown,
        EventKind::Activity { activity } => RuntimeEvent::Activity(activity.clone()),
        EventKind::Lagged { .. } => return None,
    };
    Some(event)
}

/// The hub's event stream as runtime events, refetching the snapshot only for the summarised
/// kinds. The refetch runs on this bridge thread, never on the consumer's: a snapshot is an
/// HTTP round-trip a frame loop must not pay inline.
pub fn runtime_bridge(client: &Client) -> Result<tokio::sync::mpsc::Receiver<BridgeEvent>, String> {
    use crate::wire::EventKind;

    let (sender, receiver) = tokio::sync::mpsc::channel(512);
    let wire_events = client.events()?;
    let client = client.clone();
    std::thread::Builder::new()
        .name("vikram-hub-runtime-bridge".to_owned())
        .spawn(move || {
            while let Ok(wire) = wire_events.recv() {
                let mapped = match &wire.event {
                    EventKind::Lagged { missed } => Some(BridgeEvent::Lagged(*missed)),
                    EventKind::SessionCreated(_)
                    | EventKind::SessionUpdated(_)
                    | EventKind::BotChanged(_) => {
                        let snapshot = client.snapshot().ok();
                        runtime_event(&wire, snapshot.as_ref())
                            .map(|event| BridgeEvent::Event(Box::new(event)))
                    }
                    _ => {
                        runtime_event(&wire, None).map(|event| BridgeEvent::Event(Box::new(event)))
                    }
                };
                if let Some(mapped) = mapped
                    && sender.blocking_send(mapped).is_err()
                {
                    return;
                }
            }
        })
        .map_err(|e| format!("cannot start the hub bridge thread: {e}"))?;
    Ok(receiver)
}

fn connect(addr: &str) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {addr}: {e}"))?
        .collect();
    let mut last = format!("{addr} resolved to no address");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
                let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
                return Ok(stream);
            }
            Err(err) => last = format!("cannot connect to {addr}: {err}"),
        }
    }
    Err(last)
}

fn read_to_end(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("cannot read the hub's reply: {e}"))?;
    Ok(raw)
}

/// Split `HTTP/1.1 <status> ...` from the body. Header lines are skipped; nothing here reads one.
fn split_response(text: &str) -> Result<(u16, &str), String> {
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some(split) => split,
        None => match text.split_once("\n\n") {
            Some(split) => split,
            None => return Err("the hub's reply has no body".to_owned()),
        },
    };
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "the hub's reply has no status line".to_owned())?;
    Ok((status, body))
}

fn open(url: &str) -> Result<tungstenite::WebSocket<TcpStream>, String> {
    let uri: tungstenite::http::Uri = url
        .parse()
        .map_err(|e| format!("the hub's event address is not a URL: {e}"))?;
    let host = uri
        .host()
        .ok_or_else(|| "the hub's event address names no host".to_owned())?;
    let port = uri.port_u16().unwrap_or(80);
    let addr: SocketAddr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve the hub: {e}"))?
        .next()
        .ok_or_else(|| "the hub's event address resolved to no address".to_owned())?;
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("cannot connect to the hub at {addr}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(CONNECT_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECT_TIMEOUT));
    let request = uri
        .into_client_request()
        .map_err(|e| format!("cannot build the upgrade request: {e}"))?;
    match tungstenite::client::client(request, stream) {
        Ok((socket, response)) if response.status().as_u16() == 101 => Ok(socket),
        Ok((_, response)) => Err(format!(
            "the hub refused the event stream ({})",
            response.status()
        )),
        Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => Err(
            format!("the hub refused the event stream ({})", response.status()),
        ),
        Err(tungstenite::HandshakeError::Failure(error)) => {
            Err(format!("the event stream's upgrade failed: {error}"))
        }
        Err(tungstenite::HandshakeError::Interrupted(_)) => {
            Err("the event stream's upgrade was interrupted".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::EventKind;
    use vikram_runtime::Config;

    fn boot(dir: &Path) -> (tokio::runtime::Runtime, vikram_runtime::Runtime) {
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio");
        let runtime = tokio
            .block_on(vikram_runtime::Runtime::start(Config {
                model: "test-model".into(),
                workspace_root: Some(dir.to_path_buf()),
                ..Config::default()
            }))
            .expect("runtime starts");
        (tokio, runtime)
    }

    /// The file is the discovery mechansim, the ping is the proof, and every surface reaches the
    /// runtime through the same routes a linked device uses.
    #[test]
    fn a_hub_is_discoverable_and_serves_its_runtime_through_the_link_routes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let _guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        let (tokio, runtime) = boot(dir.path());
        let hub = match Hub::start(runtime.handle(), tokio.handle().clone(), "test").expect("hub") {
            Hosted::Started(hub) => hub,
            Hosted::AlreadyLive(_) => panic!("a fresh home had a hub"),
        };

        let file = HubFile::read().expect("the hub file is written");
        assert_eq!(file.pid, std::process::id());
        assert_eq!(file.addr, hub.addr().to_string());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(hub_path())
                .expect("the file exists")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "only this user can read the hub's secret");
        }
        assert!(
            std::fs::metadata(dir.path().join("home/hub/audit.jsonl")).is_ok(),
            "the hub's audit lives beside it, not in link/audit.jsonl"
        );

        let client = Client::discover().expect("the hub answers an authenticated ping");
        let events = client.events().expect("the event stream opens");
        // The server subscribes the stream asynchronously, after the handshake: a session
        // created in that gap has its SessionCreated broadcast to nobody, and no wait can
        // recover it (recorded flake under full-suite load: the full 30s elapsed with
        // nothing arrived). So create probe sessions until one's creation event is
        // observed — normally the first probe lands it, and once one event has arrived
        // the subscription is proven live. The deadline stays generous on purpose: under
        // a loaded workspace build the runtime boot plus event delivery can take most of
        // five seconds (recorded flake, VIKRAM_PROGRESS.md P2).
        let mut watched = vec![
            client
                .create_session(Some("Hub probe"))
                .expect("a session is opened through the hub"),
        ];
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut since_create = Instant::now();
        let created = loop {
            match events.recv_timeout(Duration::from_millis(200)) {
                Ok(event) => {
                    if let EventKind::SessionCreated(row) = &event.event
                        && watched.contains(&row.session)
                    {
                        break row.session.clone();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        panic!(
                            "no SessionCreated for a hub-opened session within 30s; watched {watched:?}"
                        );
                    }
                    if since_create.elapsed() >= Duration::from_secs(2) {
                        watched.push(
                            client
                                .create_session(Some("Hub probe"))
                                .expect("a session is opened through the hub"),
                        );
                        since_create = Instant::now();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "the event stream closed before a SessionCreated arrived; watched {watched:?}"
                    )
                }
            }
        };
        let sessions = client.sessions().expect("the list answers");
        assert!(
            sessions.iter().any(|row| row.id == created),
            "the session the hub opened is in its list: {sessions:?}"
        );
        let snapshot = client.snapshot().expect("the full snapshot answers");
        assert!(
            snapshot
                .sessions
                .iter()
                .any(|session| session.id == created),
            "and the same session is in the full snapshot, transcript included: {:?}",
            snapshot
                .sessions
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>()
        );
        // The slim routes carry the snapshot's own fields, without its transcripts.
        let bots = client.bots().expect("the slim bots route answers");
        assert_eq!(bots, snapshot.bots);
        let tasks = client.tasks().expect("the slim tasks route answers");
        assert_eq!(tasks, snapshot.tasks);
        let metrics = client.metrics().expect("the slim metrics route answers");
        assert_eq!(metrics.context_used, snapshot.metrics.context_used);
        assert_eq!(
            metrics.background_tasks, snapshot.metrics.background_tasks,
            "the meters are the snapshot's meters (`elapsed_ms` aside, which moves)"
        );
        assert_eq!(metrics.bots_active, snapshot.metrics.bots_active);
        let workspace_root = client
            .workspace_root()
            .expect("the slim workspace route answers");
        assert_eq!(workspace_root, snapshot.workspace_root);
        let status = client.status().expect("the slim status route answers");
        assert_eq!(status, snapshot.status);
        let approvals = client
            .approvals()
            .expect("the slim approvals route answers");
        assert_eq!(
            serde_json::to_value(&approvals).unwrap(),
            serde_json::to_value(&snapshot.approvals).unwrap(),
            "the slim approvals are the snapshot's approvals, key for key"
        );

        hub.stop();
        assert!(
            HubFile::read().is_none(),
            "a hub that stops takes its discovery file with it"
        );
        assert!(
            Client::discover().is_none(),
            "and nothing answers after it is gone"
        );
    }

    fn write_hub_file(file: &HubFile) {
        std::fs::create_dir_all(hub_path().parent().expect("parent")).expect("home");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write as _;
        options
            .open(hub_path())
            .expect("file")
            .write_all(&serde_json::to_vec(file).unwrap())
            .expect("write");
    }

    fn stale_file() -> HubFile {
        HubFile {
            version: VERSION,
            pid: 999_999,
            // A port nobody is listening on: the connect fails, which is the whole point.
            addr: "127.0.0.1:1".into(),
            token: "vlink_stale".into(),
            surface: "test".into(),
            started_ms: 0,
        }
    }

    /// A file left by a process that died is not a hub: discovery pings it and refuses.
    #[test]
    fn a_stale_discovery_file_is_not_a_hub() {
        let dir = tempfile::tempdir().expect("temp dir");
        let _guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        std::fs::create_dir_all(hub_path().parent().expect("parent")).expect("home");
        let file = HubFile {
            version: VERSION,
            pid: 999_999,
            // A port nobody is listening on: the connect fails, which is the whole point.
            addr: "127.0.0.1:1".into(),
            token: "vlink_stale".into(),
            surface: "test".into(),
            started_ms: 0,
        };
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write as _;
        options
            .open(hub_path())
            .expect("file")
            .write_all(&serde_json::to_vec(&file).unwrap())
            .expect("write");
        assert!(HubFile::read().is_some(), "the file parses");
        assert!(Client::discover().is_none(), "but it is not a live hub");
    }

    /// Discover retries only the failures a starting hub produces; an answer that says no
    /// (wrong secret, something else on the port) is final on the first attempt.
    #[test]
    fn discover_retries_only_transient_ping_failures() {
        for err in [
            "cannot connect to 127.0.0.1:41234: Connection refused (os error 111)",
            "cannot connect to 127.0.0.1:41234: Connection timed out (os error 110)",
            "cannot resolve 127.0.0.1:41234: failed to lookup address information",
            "127.0.0.1:41234 resolved to no address",
            "cannot send to the hub: Broken pipe (os error 32)",
            "cannot read the hub's reply: Connection reset by peer (os error 104)",
        ] {
            assert!(ping_error_retryable(err), "retryable: {err}");
        }
        for err in [
            "the hub answered 401: unknown token",
            "the hub answered 403: revoke it first",
            "the hub's reply has no body",
            "the hub's reply has no status line",
            "cannot encode the request: data did not match any variant of untagged enum",
        ] {
            assert!(!ping_error_retryable(err), "final: {err}");
        }
        assert_eq!(discover_sleep(Duration::from_secs(5)), DISCOVER_BACKOFF);
        assert_eq!(
            discover_sleep(Duration::from_millis(10)),
            Duration::from_millis(10),
            "the last sleep ends at the deadline, not past it"
        );
        assert_eq!(discover_sleep(Duration::ZERO), Duration::ZERO);
        for err in [
            "cannot connect to the hub at 127.0.0.1:41234: Connection refused (os error 111)",
            "the event stream's upgrade failed: Connection timed out (os error 110)",
            "the event stream's upgrade was interrupted",
            "the hub refused the event stream (503 Service Unavailable)",
        ] {
            assert!(event_open_retryable(err), "retryable: {err}");
        }
        for err in [
            "the hub refused the event stream (401 Unauthorized)",
            "the hub's event address is not a URL: invalid format",
            "cannot build the upgrade request: invalid uri",
        ] {
            assert!(!event_open_retryable(err), "final: {err}");
        }
    }

    /// A host that was killed leaves its file behind; the next host must take the claim instead
    /// of reporting the corpse as live, or the machine stays hub-less until a manual cleanup.
    #[test]
    fn a_new_host_replaces_a_stale_discovery_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let _guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        write_hub_file(&stale_file());
        let (tokio, runtime) = boot(dir.path());
        let hub = match Hub::start(runtime.handle(), tokio.handle().clone(), "test").expect("hub") {
            Hosted::Started(hub) => hub,
            Hosted::AlreadyLive(_) => panic!("a stale file is not a live hub"),
        };
        let file = HubFile::read().expect("the new hub wrote its file");
        assert_eq!(file.addr, hub.addr().to_string());
        assert_ne!(file.token, "vlink_stale", "the stale secret is gone");
        assert!(
            Client::discover().is_some(),
            "and the replacement answers a ping"
        );
        hub.stop();
    }

    fn session_snapshot(id: &str) -> vikram_runtime::types::SessionSnapshot {
        use vikram_runtime::types::{SessionSnapshot, TurnState};
        SessionSnapshot {
            id: SessionId::new(id),
            title: "t".to_owned(),
            cwd: PathBuf::from("/tmp"),
            model: None,
            messages: Vec::new(),
            turn: TurnState::Idle,
            outcome: None,
            tokens: Default::default(),
            created_ms: 1,
            updated_ms: 2,
            bot: None,
            queued: 0,
            queue: Vec::new(),
            steer_text: None,
            queue_text: None,
            project_id: None,
            status: "active".to_owned(),
            title_source: "generic".to_owned(),
            title_status: "ready".to_owned(),
            turn_times: Vec::new(),
        }
    }

    fn state_snapshot(
        sessions: Vec<vikram_runtime::types::SessionSnapshot>,
    ) -> vikram_runtime::types::StateSnapshot {
        use vikram_contracts::PermissionMode;
        use vikram_runtime::types::{Metrics, RuntimeStatus, StateSnapshot};
        StateSnapshot {
            status: RuntimeStatus::Idle,
            metrics: Metrics::default(),
            sessions,
            bots: Vec::new(),
            rosters: Vec::new(),
            tasks: Vec::new(),
            workers: Vec::new(),
            approvals: Vec::new(),
            skills: Vec::new(),
            workspace_root: PathBuf::from("/tmp"),
            mode: PermissionMode::AcceptEdits,
        }
    }

    #[test]
    fn hive_run_notices_name_one_run_and_no_other() {
        for (word, expected) in [
            ("started", HiveRunNotice::Started),
            ("finished", HiveRunNotice::Finished),
            ("failed", HiveRunNotice::Failed),
        ] {
            let text = format!("hive-run run-1 {word} hive=hive-1");
            assert_eq!(
                hive_run_notice(&text, "run-1"),
                Some(expected),
                "`{text}` reads as {word}"
            );
            assert_eq!(
                hive_run_notice(&text, "run-2"),
                None,
                "`{text}` is not run-2's notice"
            );
        }
        assert_eq!(hive_run_notice("some other notice", "run-1"), None);
        assert_eq!(
            hive_run_notice("hive-run run-12 finished hive=hv", "run-1"),
            None,
            "a run id that is only a prefix does not match"
        );
    }

    #[test]
    fn wire_events_project_back_to_runtime_events() {
        use crate::wire::{ApprovalRow, EventKind, SessionRow, WireEvent};
        use vikram_contracts::{ApprovalId, TurnId};
        use vikram_runtime::types::ApprovalPreview;
        use vikram_runtime::types::{RuntimeEvent, TurnState};

        let session = SessionId::new("ses-1");
        let turn = TurnId::new("turn-1");
        let ts = 7;

        // Lossless kinds need no snapshot.
        let delta = WireEvent {
            event: EventKind::StreamDelta {
                session: session.clone(),
                turn: turn.clone(),
                text: "hi".to_owned(),
            },
            ts_ms: ts,
        };
        assert!(matches!(
            runtime_event(&delta, None),
            Some(RuntimeEvent::StreamDelta { ref text, .. }) if text == "hi"
        ));

        // Summarised kinds resolve only against a snapshot carrying the row.
        let row = SessionRow {
            session: session.clone(),
            title: "t".to_owned(),
            cwd: "/tmp".to_owned(),
            model: None,
            bot: None,
            turn: TurnState::Idle,
            status: "active".to_owned(),
            messages: 0,
            queued: 0,
            created_ms: 1,
            updated_ms: 2,
        };
        let updated = WireEvent {
            event: EventKind::SessionUpdated(row),
            ts_ms: ts,
        };
        assert!(
            runtime_event(&updated, None).is_none(),
            "no snapshot, no fabrication"
        );
        let snapshot = state_snapshot(vec![session_snapshot("ses-1")]);
        assert!(matches!(
            runtime_event(&updated, Some(&snapshot)),
            Some(RuntimeEvent::SessionUpdated(found)) if found.id == session && found.title == "t"
        ));
        let other = state_snapshot(vec![session_snapshot("ses-2")]);
        assert!(runtime_event(&updated, Some(&other)).is_none());

        // Approvals carry their preview across.
        let approval = WireEvent {
            event: EventKind::ApprovalRequested(ApprovalRow {
                approval: ApprovalId::new("ap-1"),
                session: session.clone(),
                verb: "shell.run".to_owned(),
                resource: "cargo test".to_owned(),
                reason: "runs a process".to_owned(),
                amendment: None,
                preview: Some(ApprovalPreview::Command {
                    program: "cargo".to_owned(),
                    args: vec!["test".to_owned()],
                    cwd: "/work".to_owned(),
                }),
            }),
            ts_ms: ts,
        };
        assert!(matches!(
            runtime_event(&approval, None),
            Some(RuntimeEvent::ApprovalRequested(prompt))
                if prompt.preview
                    == Some(vikram_runtime::types::ApprovalPreview::Command {
                        program: "cargo".to_owned(),
                        args: vec!["test".to_owned()],
                        cwd: "/work".to_owned(),
                    })
        ));

        let lagged = WireEvent {
            event: EventKind::Lagged { missed: 3 },
            ts_ms: ts,
        };
        assert!(
            runtime_event(&lagged, None).is_none(),
            "the bridge owns lagged"
        );
    }

    /// A world-readable file is refused before it is parsed: the token is the credential.
    #[cfg(unix)]
    #[test]
    fn a_hub_file_anyone_can_read_is_not_a_hub() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let _guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        std::fs::create_dir_all(hub_path().parent().expect("parent")).expect("home");
        std::fs::write(hub_path(), br#"{"version":1,"pid":1,"addr":"127.0.0.1:1","token":"vlink_x","surface":"test","started_ms":0}"#).expect("file");
        std::fs::set_permissions(hub_path(), std::fs::Permissions::from_mode(0o644)).expect("mode");
        assert!(
            HubFile::read().is_none(),
            "a secret the whole machine can read is not a secret"
        );
    }
}
