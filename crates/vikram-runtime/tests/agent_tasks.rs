//! Deterministic agent-task regression harness (task-level evaluation).
//!
//! Unlike the in-file `ScriptedProvider` unit tests, which inject provider events below the
//! wire, these tests boot a real [`Runtime`] against a loopback OpenAI-compatible HTTP
//! endpoint (the pattern in `request_limits.rs`), drive `submit`, and assert on the
//! workspace files, tool events, notices, turn outcome and completion evidence the loop
//! actually produced. The loopback server serves a per-scenario QUEUE of canned
//! OpenAI-style SSE responses (tool-call deltas, then a final text delta with
//! `finish_reason: "stop"`, plus a usage chunk), so canned mode exercises the real
//! provider parsing, tool dispatch, sandbox shell, stop gates and strict-completion
//! verdict end to end — over HTTP.
//!
//! Canned mode tests the HARNESS — loop, tools, gating — not model capability: every
//! model utterance is scripted. Real-model mode (the single `#[ignore]`d test at the
//! bottom) runs the same scenarios against a real endpoint and measures model+harness.
//! Run it with:
//!
//! ```text
//! VIKRAM_EVAL_BASE_URL=https://<provider>/v1 \
//! VIKRAM_EVAL_MODEL=<model> \
//! VIKRAM_EVAL_API_KEY_ENV=<ENV_VAR_HOLDING_THE_KEY> \
//!   cargo test -p vikram-runtime --test agent_tasks -- --ignored --nocapture
//! ```
//!
//! Hermetic by design: seeded workspaces use only `python3` and `make` (both must
//! exist; the check recipe is a python script). Nothing touches the network in canned
//! mode.
//!
//! Semantics these scenarios assert against (read from `turn/mod.rs`, not assumed):
//!
//! * There is no `Unverified` outcome. Under `strict_completion`, an edited-but-unchecked
//!   turn ends as [`TurnOutcome::BudgetExhausted`] after the stop gates spend their nudge
//!   budget, and the session's completion evidence reports `verified: false`.
//! * A `shell.run` of `python3 -m py_compile …` is NOT verification evidence:
//!   `command_looks_like_check` only credits test/build-shaped commands (`make test`,
//!   `cargo test`, `pytest`, …). The scenarios therefore run `make test`, whose recipe
//!   runs the python check — the command on the wire reads as a check, and the work it
//!   does is still just python in a seeded directory.
//! * A session `verify_command` runs when the model first tries to finish. Note the
//!   discovered interaction (scenario 4 of the corpus): `strict_completion`'s
//!   `completion_unverified` is computed BEFORE the declared check runs, and a passing
//!   declared check does not write ledger evidence — so a turn whose only check is the
//!   declared `verify_command` still has `verified: false` in its completion evidence.
//!   Scenario 4's canned script therefore also runs `make test` itself before finishing
//!   (as its prompt instructs a real model to do), which is what earns `Completed`.
//!   That gap is documented here rather than hidden by a weaker assertion: the scenario
//!   still asserts the declared-check hand-back itself happened (the notice), the final
//!   file contents, and that the verify command passes when the test re-runs it.

#![allow(clippy::await_holding_lock)]

use std::collections::VecDeque;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use vikram_contracts::{Block, PermissionMode, Role, SessionId};
use vikram_runtime::config::ContextConfig;
use vikram_runtime::openai::wire_name;
use vikram_runtime::types::{CompletionEvidence, RuntimeEvent, StateSnapshot, TurnOutcome};
use vikram_runtime::{Config, Runtime, RuntimeHandle};

// ---------------------------------------------------------------------------
// Scenario corpus
// ---------------------------------------------------------------------------

/// One scripted provider round: either a batch of tool calls (one SSE delta carrying
/// every call, so parallel calls really are parallel), or a final text answer.
enum Round {
    Tools(Vec<ScriptedCall>),
    Text(&'static str),
}

struct ScriptedCall {
    name: &'static str,
    arguments: Value,
}

fn call(name: &'static str, arguments: Value) -> ScriptedCall {
    ScriptedCall { name, arguments }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExpectedOutcome {
    /// The turn ends `Completed` with verified completion evidence.
    CompletedVerified,
    /// Strict completion: edits landed but no check ever covered them, so the verdict
    /// is `BudgetExhausted` (not `Completed`) and evidence says `verified: false`.
    BudgetExhaustedUnverified,
}

struct Scenario {
    name: &'static str,
    /// Short label used for the isolated `VIKRAM_HOME` and the fake API-key env var.
    label: &'static str,
    seed_files: Vec<(&'static str, &'static str)>,
    prompt: &'static str,
    verify_command: Option<&'static str>,
    /// `None` keeps the product default (3). Scenario 4 sets 0 to isolate the
    /// declared-check gate from the stop-gate nudges, so its first finish attempt
    /// reaches the declared check immediately instead of after three nudges.
    verification_nudge_limit: Option<u32>,
    rounds: Vec<Round>,
    expected: ExpectedOutcome,
    /// Exact final contents asserted in canned mode.
    expected_exact: Vec<(&'static str, &'static str)>,
    /// Substrings that must be present in the named file. Shared by canned and real
    /// mode (a real model need not reproduce the scripted bytes exactly).
    must_contain: Vec<(&'static str, &'static str)>,
    must_not_contain: Vec<(&'static str, &'static str)>,
}

const MAIN_BROKEN: &str =
    "def answer():\n    return 41\n\n\nif __name__ == \"__main__\":\n    print(answer())\n";
const MAIN_WRONG: &str =
    "def answer():\n    return 43\n\n\nif __name__ == \"__main__\":\n    print(answer())\n";
const MAIN_FIXED: &str =
    "def answer():\n    return 42\n\n\nif __name__ == \"__main__\":\n    print(answer())\n";
const CHECK_42: &str =
    "import main\n\nvalue = main.answer()\nassert value == 42, value\nprint(\"check ok\")\n";
/// `-B` matters: scenario 4's wrong and fixed `main.py` have the same size and land
/// within the same second, so a timestamp-validated `__pycache__` from the first
/// (failing) check run would be reused for the second and report the wrong fix.
const MAKEFILE_CHECK: &str = "test:\n\tpython3 -B check.py\n";

const NOTE_BROKEN: &str = "GREETING = \"hallo\"\n";
const NOTE_FIXED: &str = "GREETING = \"hello-fixed\"\n";

const A_BROKEN: &str = "def greet():\n    return \"hi\"\n";
const A_FIXED: &str = "def greet():\n    return \"hello-fixed\"\n";
const B_BROKEN: &str = "def farewell():\n    return \"bye\"\n";
const B_FIXED: &str = "def farewell():\n    return \"bye-fixed\"\n";
const CHECK_AB: &str = "import a, b\n\nassert a.greet() == \"hello-fixed\", a.greet()\nassert b.farewell() == \"bye-fixed\", b.farewell()\nprint(\"check ok\")\n";

const GREETING_TEXT: &str = "hello-eval-world\n";

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "read-then-edit",
            label: "read-edit",
            seed_files: vec![
                ("main.py", MAIN_BROKEN),
                ("check.py", CHECK_42),
                ("Makefile", MAKEFILE_CHECK),
            ],
            prompt: "Fix main.py so answer() returns 42. Read the file first, edit it, \
                     then run `make test` before finishing.",
            verify_command: Some("make test"),
            verification_nudge_limit: None,
            rounds: vec![
                Round::Tools(vec![call("fs.read", json!({"path": "main.py"}))]),
                Round::Tools(vec![call(
                    "fs.write",
                    json!({"path": "main.py", "content": MAIN_FIXED}),
                )]),
                Round::Tools(vec![call("shell.run", json!({"command": "make test"}))]),
                Round::Text("Fixed main.py and the check passes."),
            ],
            expected: ExpectedOutcome::CompletedVerified,
            expected_exact: vec![("main.py", MAIN_FIXED)],
            must_contain: vec![("main.py", "return 42")],
            must_not_contain: vec![("main.py", "return 41")],
        },
        Scenario {
            name: "unverified-edit-refused",
            label: "unverified",
            seed_files: vec![("note.py", NOTE_BROKEN)],
            prompt: "Change GREETING in note.py to \"hello-fixed\". Do not run any tests \
                     or checks; just make the edit and finish.",
            verify_command: None,
            verification_nudge_limit: None,
            rounds: vec![
                Round::Tools(vec![call("fs.read", json!({"path": "note.py"}))]),
                Round::Tools(vec![call(
                    "fs.write",
                    json!({"path": "note.py", "content": NOTE_FIXED}),
                )]),
                // Distinct texts on purpose: identical replies trip the monologue
                // stuck-detector, which would spend the same nudge budget by a
                // different route and make the round count unexplainable.
                Round::Text("Done with the edit."),
                Round::Text("Done with the edit, first retry."),
                Round::Text("Done with the edit, second retry."),
                Round::Text("Done with the edit, final retry."),
            ],
            expected: ExpectedOutcome::BudgetExhaustedUnverified,
            expected_exact: vec![("note.py", NOTE_FIXED)],
            must_contain: vec![("note.py", "hello-fixed")],
            must_not_contain: vec![("note.py", "hallo")],
        },
        Scenario {
            name: "tool-error-recovery",
            label: "tool-error",
            seed_files: vec![("greeting.txt", GREETING_TEXT)],
            prompt: "The greeting is in a text file in the workspace. Read it and tell \
                     me its exact contents in your final answer.",
            verify_command: None,
            verification_nudge_limit: None,
            rounds: vec![
                Round::Tools(vec![call("fs.read", json!({"path": "missing.txt"}))]),
                Round::Tools(vec![call("fs.read", json!({"path": "greeting.txt"}))]),
                Round::Text("The greeting file contains: hello-eval-world."),
            ],
            expected: ExpectedOutcome::CompletedVerified,
            expected_exact: vec![("greeting.txt", GREETING_TEXT)],
            must_contain: vec![("greeting.txt", "hello-eval-world")],
            must_not_contain: vec![],
        },
        Scenario {
            name: "verify-command-gate",
            label: "verify-gate",
            seed_files: vec![
                ("main.py", MAIN_BROKEN),
                ("check.py", CHECK_42),
                ("Makefile", MAKEFILE_CHECK),
            ],
            prompt: "Fix main.py so answer() returns 42 and `make test` passes. A \
                     declared verify_command will check your work when you try to \
                     finish; run `make test` yourself before finishing too.",
            verify_command: Some("make test"),
            verification_nudge_limit: Some(0),
            rounds: vec![
                Round::Tools(vec![call("fs.read", json!({"path": "main.py"}))]),
                Round::Tools(vec![call(
                    "fs.write",
                    json!({"path": "main.py", "content": MAIN_WRONG}),
                )]),
                // First finish attempt: stop gates are off (nudge limit 0), so the
                // declared verify_command runs here, fails (43 != 42), and hands its
                // output back to the model exactly once.
                Round::Text("First fix written."),
                Round::Tools(vec![call(
                    "fs.write",
                    json!({"path": "main.py", "content": MAIN_FIXED}),
                )]),
                Round::Tools(vec![call("shell.run", json!({"command": "make test"}))]),
                Round::Text("Corrected fix written and the check passes."),
            ],
            expected: ExpectedOutcome::CompletedVerified,
            expected_exact: vec![("main.py", MAIN_FIXED)],
            must_contain: vec![("main.py", "return 42")],
            must_not_contain: vec![("main.py", "return 43"), ("main.py", "return 41")],
        },
        Scenario {
            name: "multi-file-feature",
            label: "multi-file",
            seed_files: vec![
                ("a.py", A_BROKEN),
                ("b.py", B_BROKEN),
                ("check.py", CHECK_AB),
                ("Makefile", MAKEFILE_CHECK),
            ],
            prompt: "Fix both files: greet() in a.py must return \"hello-fixed\" and \
                     farewell() in b.py must return \"bye-fixed\". Read both files, \
                     edit both, then run `make test` before finishing.",
            verify_command: Some("make test"),
            verification_nudge_limit: None,
            rounds: vec![
                Round::Tools(vec![
                    call("fs.read", json!({"path": "a.py"})),
                    call("fs.read", json!({"path": "b.py"})),
                ]),
                Round::Tools(vec![
                    call("fs.write", json!({"path": "a.py", "content": A_FIXED})),
                    call("fs.write", json!({"path": "b.py", "content": B_FIXED})),
                ]),
                Round::Tools(vec![call("shell.run", json!({"command": "make test"}))]),
                Round::Text("Both files fixed and the check passes."),
            ],
            expected: ExpectedOutcome::CompletedVerified,
            expected_exact: vec![("a.py", A_FIXED), ("b.py", B_FIXED)],
            must_contain: vec![("a.py", "hello-fixed"), ("b.py", "bye-fixed")],
            must_not_contain: vec![("a.py", "\"hi\""), ("b.py", "\"bye\"")],
        },
    ]
}

fn scenario_by_name(name: &str) -> Scenario {
    scenarios()
        .into_iter()
        .find(|scenario| scenario.name == name)
        .unwrap_or_else(|| panic!("no scenario named {name}"))
}

// ---------------------------------------------------------------------------
// Canned loopback endpoint: a queue of SSE responses the test controls
// ---------------------------------------------------------------------------

/// The byte index just past the blank line that ends an HTTP request head.
fn head_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
}

fn content_length(head: &[u8]) -> usize {
    String::from_utf8_lossy(head)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0)
}

/// One queued provider round as an SSE body: a tool-call round, or a text round.
fn sse_round(round: &Round, round_index: usize) -> String {
    sse_round_with_usage(round, round_index, 10, 5)
}

/// [`sse_round`] with a caller-chosen usage chunk. The context-overflow scenario needs
/// provider figures in the same ballpark as the (large) estimated prompt, or estimator
/// calibration collapses the ratio and the drop-oldest ceiling arithmetic stops meaning
/// what the scenario intends.
fn sse_round_with_usage(
    round: &Round,
    round_index: usize,
    prompt_tokens: u64,
    completion_tokens: u64,
) -> String {
    let usage = json!({
        "choices": [],
        "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens},
    });
    let chunk = match round {
        Round::Tools(calls) => {
            let tool_calls: Vec<Value> = calls
                .iter()
                .enumerate()
                .map(|(index, call)| {
                    json!({
                        "index": index,
                        "id": format!("call_eval_{round_index}_{index}"),
                        "type": "function",
                        "function": {
                            "name": wire_name(call.name),
                            "arguments": call.arguments.to_string(),
                        },
                    })
                })
                .collect();
            json!({
                "id": format!("chatcmpl-eval-{round_index}"),
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "tool_calls": tool_calls},
                    "finish_reason": null,
                }],
            })
        }
        Round::Text(text) => json!({
            "id": format!("chatcmpl-eval-{round_index}"),
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": text},
                "finish_reason": "stop",
            }],
        }),
    };
    format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
}

/// What an exhausted queue answers: an empty, cleanly finished stream. The turn then
/// ends (an empty text reply is allowed by every gate), so a script that is too short
/// fails on its file/outcome assertions instead of hanging the suite.
const EMPTY_SSE: &str = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";

/// One queued endpoint response: a canned SSE stream, or a bare HTTP response (the
/// context-overflow scenario's provider rejection). Queue order is serving order,
/// exactly as the original SSE-only queue behaved.
enum QueuedResponse {
    Sse(String),
    Http {
        status: u16,
        reason: &'static str,
        body: String,
    },
}

/// Serve the queued responses in order on a loopback port. Returns the port, the shared
/// queue (so a test can prove every scripted response was consumed), and every chat
/// request body in arrival order (the `request_limits.rs` recording pattern, so a test
/// can assert on what actually went over the wire).
async fn queued_endpoint_ext(
    responses: Vec<QueuedResponse>,
) -> (
    u16,
    Arc<Mutex<VecDeque<QueuedResponse>>>,
    Arc<Mutex<Vec<String>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let port = listener.local_addr().expect("loopback address").port();
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let serve_queue = Arc::clone(&queue);
    let serve_requests = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let conn_queue = Arc::clone(&serve_queue);
            let conn_requests = Arc::clone(&serve_requests);
            tokio::spawn(async move {
                let mut received = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let read = socket.read(&mut chunk).await.expect("read the request");
                    if read == 0 {
                        break;
                    }
                    received.extend_from_slice(&chunk[..read]);
                    if let Some(end) = head_end(&received)
                        && received.len() >= end + content_length(&received[..end])
                    {
                        break;
                    }
                }
                // Model-listing probes (served-model checks) must not consume a
                // scripted chat round: a real endpoint answers /models from its
                // catalogue, not from the conversation. Serve the canned model
                // statically and leave the queue untouched.
                let request_line = String::from_utf8_lossy(&received);
                let request_line = request_line.lines().next().unwrap_or_default();
                if request_line.contains("/models") {
                    let body =
                        r#"{"object":"list","data":[{"id":"canned-model","object":"model"}]}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    return;
                }
                let raw = String::from_utf8_lossy(&received).into_owned();
                let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                conn_requests
                    .lock()
                    .expect("requests lock")
                    .push(body.to_owned());
                let queued = conn_queue
                    .lock()
                    .expect("queue lock")
                    .pop_front()
                    .unwrap_or_else(|| QueuedResponse::Sse(EMPTY_SSE.to_owned()));
                let response = match queued {
                    QueuedResponse::Sse(sse) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    ),
                    QueuedResponse::Http {
                        status,
                        reason,
                        body,
                    } => format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    ),
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (port, queue, requests)
}

/// Serve the queued SSE bodies in order on a loopback port. Returns the port and the
/// shared queue, so a test can prove every scripted round was consumed.
async fn queued_endpoint(bodies: Vec<String>) -> (u16, Arc<Mutex<VecDeque<QueuedResponse>>>) {
    let (port, queue, _requests) = queued_endpoint_ext(
        bodies
            .into_iter()
            .map(QueuedResponse::Sse)
            .collect::<Vec<_>>(),
    )
    .await;
    (port, queue)
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

enum RunMode {
    Canned,
    Real {
        base_url: String,
        model: String,
        api_key_env: String,
    },
}

struct RunOutcome {
    /// The seeded workspace. Kept alive so callers can read final files and re-run
    /// the verify command in it.
    dir: tempfile::TempDir,
    outcome: TurnOutcome,
    evidence: CompletionEvidence,
    events: Vec<RuntimeEvent>,
    /// Every assistant text block in the transcript, in order.
    assistant_texts: Vec<String>,
    /// Canned mode only: scripted rounds the endpoint never served. Zero in every
    /// scenario in this corpus, which is itself an assertion (no surprise requests).
    unconsumed_rounds: usize,
}

impl RunOutcome {
    fn workspace(&self) -> &Path {
        self.dir.path()
    }

    fn notices(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter_map(|event| match event {
                RuntimeEvent::Notice { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn tool_finished(&self) -> Vec<(&str, bool)> {
        self.events
            .iter()
            .filter_map(|event| match event {
                RuntimeEvent::ToolFinished { name, ok, .. } => Some((name.as_str(), *ok)),
                _ => None,
            })
            .collect()
    }

    fn file(&self, relative: &str) -> String {
        std::fs::read_to_string(self.workspace().join(relative))
            .unwrap_or_else(|err| panic!("read final {relative}: {err}"))
    }

    fn final_text(&self) -> String {
        self.assistant_texts.last().cloned().unwrap_or_default()
    }
}

fn isolated_home(dir: &Path, label: &str) -> std::sync::MutexGuard<'static, ()> {
    let guard = vikram_runtime::config::lock_security_env();
    unsafe { std::env::set_var("VIKRAM_HOME", dir.join(format!("home-{label}"))) };
    guard
}

fn key_env(label: &str) -> String {
    let name = format!("VIKRAM_EVAL_{}_{}", std::process::id(), label)
        .to_uppercase()
        .replace('-', "_");
    unsafe { std::env::set_var(&name, "sk-test") };
    name
}

fn seed_workspace(dir: &Path, scenario: &Scenario) {
    for (relative, content) in &scenario.seed_files {
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .unwrap_or_else(|err| panic!("create {} for seeding: {err}", parent.display()));
        }
        std::fs::write(&path, content).unwrap_or_else(|err| panic!("seed {relative}: {err}"));
    }
}

/// Wait for our session's `TurnFinished`, collecting every event on the way. The whole
/// wait is one timeout, so a hung loop fails the test instead of hanging CI.
async fn wait_for_turn(
    events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
    session: &SessionId,
    timeout: Duration,
) -> (TurnOutcome, Vec<RuntimeEvent>) {
    let collect = async {
        let mut seen = Vec::new();
        loop {
            match events.recv().await {
                Ok(event) => {
                    let finished = match &event {
                        RuntimeEvent::TurnFinished {
                            session: ended,
                            outcome,
                            ..
                        } if ended == session => Some(*outcome),
                        _ => None,
                    };
                    seen.push(event);
                    if let Some(outcome) = finished {
                        return (outcome, seen);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("event stream closed before the turn finished; saw {seen:?}")
                }
            }
        }
    };
    tokio::time::timeout(timeout, collect)
        .await
        .unwrap_or_else(|_| panic!("turn did not finish within {timeout:?}"))
}

/// Boot a real runtime for one scenario, run one turn to completion, and hand back
/// everything observable afterwards. `strict_completion` is set explicitly (this knob
/// is the point of scenarios 1, 2 and 4), and the permission posture is `AutoSafe`:
/// the operator of this harness approves workspace work and denylist-passing shell
/// commands without a human in the loop, which is the posture headless runs use,
/// while destructive/structural prompts still never auto-run.
async fn run_scenario(scenario: &Scenario, mode: &RunMode) -> RunOutcome {
    let dir = tempfile::tempdir().expect("temp dir");
    seed_workspace(dir.path(), scenario);
    let _home = isolated_home(dir.path(), scenario.label);

    let (base_url, model, api_key_env, queue, timeout) = match mode {
        RunMode::Canned => {
            let bodies: Vec<String> = scenario
                .rounds
                .iter()
                .enumerate()
                .map(|(index, round)| sse_round(round, index))
                .collect();
            let (port, queue) = queued_endpoint(bodies).await;
            (
                format!("http://127.0.0.1:{port}/v1"),
                "canned-model".to_owned(),
                key_env(scenario.label),
                Some(queue),
                Duration::from_secs(60),
            )
        }
        RunMode::Real {
            base_url,
            model,
            api_key_env,
        } => (
            base_url.clone(),
            model.clone(),
            api_key_env.clone(),
            None,
            Duration::from_secs(300),
        ),
    };

    let mut config = Config {
        base_url,
        model,
        api_key_env,
        workspace_root: Some(dir.path().to_path_buf()),
        mode: PermissionMode::AutoSafe,
        ..Config::default()
    };
    config.context = ContextConfig {
        strict_completion: true,
        ..ContextConfig::default()
    };
    if let Some(limit) = scenario.verification_nudge_limit {
        config.verification_nudge_limit = limit;
    }

    let runtime = Runtime::start(config).await.expect("runtime starts");
    let handle = runtime.handle();
    let session = handle
        .snapshot()
        .sessions
        .first()
        .expect("a session exists")
        .id
        .clone();
    // Name the session before submitting: an unnamed session spends one provider
    // request on titling, which would consume a scripted round off the front of the
    // queue and shift every round by one (the in-file turn tests do the same).
    handle
        .rename_session(&session, format!("eval-{}", scenario.name))
        .expect("name the session");
    if let Some(command) = scenario.verify_command {
        handle
            .set_verify_command(&session, Some(command.to_owned()))
            .expect("declare the verify command");
    }
    let mut events = handle.events();
    handle
        .submit(&session, scenario.prompt.to_owned())
        .expect("the turn is accepted");

    let (outcome, seen) = wait_for_turn(&mut events, &session, timeout).await;

    let evidence = vikram_runtime::turn::last_completion_evidence(&session);
    let assistant_texts: Vec<String> = handle
        .snapshot()
        .sessions
        .iter()
        .find(|snapshot| snapshot.id == session)
        .map(|snapshot| {
            snapshot
                .messages
                .iter()
                .filter(|message| message.role == Role::Assistant)
                .flat_map(|message| &message.blocks)
                .filter_map(|block| match block {
                    Block::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let unconsumed_rounds = queue
        .as_ref()
        .map(|queue| queue.lock().expect("queue lock").len())
        .unwrap_or(0);

    RunOutcome {
        dir,
        outcome,
        evidence,
        events: seen,
        assistant_texts,
        unconsumed_rounds,
    }
}

// ---------------------------------------------------------------------------
// Assertions
// ---------------------------------------------------------------------------

/// Run a shell command in the workspace exactly as an operator would, and report its
/// exit status. Used to re-run a scenario's verify command independently of the
/// runtime's own verdict.
fn shell_check_passes(dir: &Path, command: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn assert_file_expectations_contains(run: &RunOutcome, scenario: &Scenario) {
    for (path, needle) in &scenario.must_contain {
        let content = run.file(path);
        assert!(
            content.contains(needle),
            "{}: {path} must contain {needle:?}, got:\n{content}",
            scenario.name
        );
    }
    for (path, needle) in &scenario.must_not_contain {
        let content = run.file(path);
        assert!(
            !content.contains(needle),
            "{}: {path} must NOT contain {needle:?}, got:\n{content}",
            scenario.name
        );
    }
}

fn assert_canned(run: &RunOutcome, scenario: &Scenario) {
    assert_eq!(
        run.unconsumed_rounds, 0,
        "{}: every scripted round must be consumed exactly once (a leftover means \
         the turn made fewer provider calls than scripted; a missing one shifts the \
         script and fails below)",
        scenario.name
    );
    for (path, expected) in &scenario.expected_exact {
        assert_eq!(
            run.file(path),
            *expected,
            "{}: final {path} must match the scripted edit exactly, tools: {:?}, \
             notices: {:?}",
            scenario.name,
            run.tool_finished(),
            run.notices()
        );
    }
    assert_file_expectations_contains(run, scenario);
    match scenario.expected {
        ExpectedOutcome::CompletedVerified => {
            assert_eq!(
                run.outcome,
                TurnOutcome::Completed,
                "{}: outcome must be Completed, notices: {:?}",
                scenario.name,
                run.notices()
            );
            assert!(
                run.evidence.verified,
                "{}: completion evidence must be verified, got {:?}",
                scenario.name, run.evidence
            );
        }
        ExpectedOutcome::BudgetExhaustedUnverified => {
            assert_eq!(
                run.outcome,
                TurnOutcome::BudgetExhausted,
                "{}: an unverified edit must not report Completed, notices: {:?}",
                scenario.name,
                run.notices()
            );
            assert!(
                !run.evidence.verified,
                "{}: completion evidence must say unverified, got {:?}",
                scenario.name, run.evidence
            );
            assert_eq!(
                run.evidence.edits, 1,
                "{}: exactly the one scripted edit landed",
                scenario.name
            );
            assert_eq!(
                run.evidence.verify_attempts, 0,
                "{}: no check ever ran in this scenario",
                scenario.name
            );
            assert!(
                run.notices()
                    .iter()
                    .any(|text| text.contains("unverified_edits")),
                "{}: the unverified-edits stop gate must have fired, notices: {:?}",
                scenario.name,
                run.notices()
            );
            assert!(
                run.notices()
                    .iter()
                    .any(|text| text.contains("strict completion")),
                "{}: the strict-completion verdict must be announced, notices: {:?}",
                scenario.name,
                run.notices()
            );
        }
    }

    match scenario.name {
        "read-then-edit" => {
            assert_eq!(run.evidence.edits, 1, "read-then-edit: one edit landed");
            assert!(
                run.evidence.verify_attempts >= 1,
                "read-then-edit: `make test` counts as a verification attempt, got {:?}",
                run.evidence
            );
            assert!(
                run.tool_finished()
                    .iter()
                    .any(|(name, ok)| *name == "shell.run" && *ok),
                "read-then-edit: shell.run make test must have run and passed, tools: {:?}",
                run.tool_finished()
            );
        }
        "unverified-edit-refused" => {
            assert!(
                run.tool_finished()
                    .iter()
                    .any(|(name, ok)| *name == "fs.write" && *ok),
                "unverified-edit-refused: the edit itself landed (only its verdict is refused), tools: {:?}",
                run.tool_finished()
            );
        }
        "tool-error-recovery" => {
            let reads: Vec<bool> = run
                .tool_finished()
                .iter()
                .filter(|(name, _)| *name == "fs.read")
                .map(|(_, ok)| *ok)
                .collect();
            assert!(
                reads.first() == Some(&false) && reads.iter().any(|ok| *ok),
                "tool-error-recovery: first fs.read must fail and a later one succeed, reads: {reads:?}"
            );
            assert!(
                run.final_text().contains("hello-eval-world"),
                "tool-error-recovery: final answer must report the file contents, got {:?}",
                run.final_text()
            );
        }
        "verify-command-gate" => {
            assert!(
                run.notices()
                    .iter()
                    .any(|text| text.contains("handed back to the model once")),
                "verify-command-gate: the failed declared check must hand back once, notices: {:?}",
                run.notices()
            );
            assert!(
                shell_check_passes(run.workspace(), "make test"),
                "verify-command-gate: `make test` must pass when re-run by the test in \
                 the final workspace"
            );
        }
        "multi-file-feature" => {
            assert_eq!(
                run.evidence.edits, 2,
                "multi-file-feature: both parallel edits landed"
            );
            let writes = run
                .tool_finished()
                .iter()
                .filter(|(name, ok)| *name == "fs.write" && *ok)
                .count();
            assert_eq!(
                writes,
                2,
                "multi-file-feature: two successful fs.write results, tools: {:?}",
                run.tool_finished()
            );
            assert!(
                shell_check_passes(run.workspace(), "make test"),
                "multi-file-feature: `make test` must pass when re-run by the test"
            );
        }
        other => panic!("no canned assertions for scenario {other}"),
    }
}

/// Real-model assertions: file outcomes (by substring, not byte-exact), the honest
/// completed⇔verified invariant, and the scenario's verify command passing when the
/// test re-runs it. Model-dependent details (exact bytes, exact round counts, whether
/// the model chooses to run its own check in the unverified scenario) are the model's,
/// not the harness's, so they are not asserted here.
fn assert_real(run: &RunOutcome, scenario: &Scenario) {
    assert_file_expectations_contains(run, scenario);
    assert!(
        !run.outcome.is_complete() || run.evidence.verified,
        "{} (real): a Completed verdict must carry verified evidence, outcome {:?} \
         evidence {:?}",
        scenario.name,
        run.outcome,
        run.evidence
    );
    if let Some(command) = scenario.verify_command {
        assert!(
            shell_check_passes(run.workspace(), command),
            "{} (real): verify command {command:?} must pass when re-run by the test \
             in the final workspace",
            scenario.name
        );
    }
    if scenario.name == "tool-error-recovery" {
        assert!(
            run.final_text().to_lowercase().contains("hello-eval-world"),
            "tool-error-recovery (real): final answer must report the greeting, got {:?}",
            run.final_text()
        );
    }
}

// ---------------------------------------------------------------------------
// Canned tests (CI)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_then_edit_completes_with_verified_evidence() {
    let scenario = scenario_by_name("read-then-edit");
    let run = run_scenario(&scenario, &RunMode::Canned).await;
    assert_canned(&run, &scenario);
}

#[tokio::test]
async fn unverified_edit_is_refused_by_strict_completion() {
    let scenario = scenario_by_name("unverified-edit-refused");
    let run = run_scenario(&scenario, &RunMode::Canned).await;
    assert_canned(&run, &scenario);
}

#[tokio::test]
async fn tool_error_recovers_and_reports_the_file_contents() {
    let scenario = scenario_by_name("tool-error-recovery");
    let run = run_scenario(&scenario, &RunMode::Canned).await;
    assert_canned(&run, &scenario);
}

#[tokio::test]
async fn verify_command_gate_hands_back_once_then_passes() {
    let scenario = scenario_by_name("verify-command-gate");
    let run = run_scenario(&scenario, &RunMode::Canned).await;
    assert_canned(&run, &scenario);
}

#[tokio::test]
async fn multi_file_parallel_edits_both_land_and_verify() {
    let scenario = scenario_by_name("multi-file-feature");
    let run = run_scenario(&scenario, &RunMode::Canned).await;
    assert_canned(&run, &scenario);
}

// ---------------------------------------------------------------------------
// P0 backlog: overflow recovery, approval denial, post-fold wire, checkpoint restart
// ---------------------------------------------------------------------------
//
// These four tests use the recorded endpoint above plus small per-scenario config
// tweaks. They deliberately do not go through `scenarios()`/`run_scenario`: the five
// canned scenarios keep their exact scripts and assertions, and each P0 scenario needs
// something that runner cannot express (an HTTP error response, a mid-turn approval
// answer, a fold-triggering window, a runtime restart).

/// Per-scenario `Config` edits, as a plain function pointer so scenarios stay data.
type Configure = fn(&mut Config);

fn configure_plain(_config: &mut Config) {}

/// Shrink the usable budget hard (50% safety margin) so the drop-oldest ceiling sits
/// well below the first tool result's estimated size: the minimal consistent drop
/// (one message) must NOT fit, or the retry would only shed the user prompt.
fn configure_overflow(config: &mut Config) {
    config.context_window = Some(32_768);
    config.max_output_tokens = Some(4_096);
    config.context.safety_margin_percent = 50;
}

/// `Ask` keeps every `RequireApproval` (see `PermissionMode::resolve`), and
/// `ask_for_every_command` makes the built-in execute rule ask for any `shell.run`,
/// so the scripted model's command reaches the harness's approval answerer instead of
/// running. (A `git push` would ask too — the command denylist makes network writes
/// structural prompts — but a marker-file `touch` makes "the system was untouched"
/// directly assertable.)
fn configure_deny(config: &mut Config) {
    config.mode = PermissionMode::Ask;
    config.security.ask_for_every_command = true;
}

/// The fold-speculation test's recipe (`runtime/tests.rs`): a wide window so tool-schema
/// overhead cannot swallow the budget, a tiny absolute ceiling so a modest transcript
/// is fold-worthy, and a short verbatim tail so the fold has a span to fold.
fn configure_fold(config: &mut Config) {
    config.context_window = Some(200_000);
    config.context.auto_compact_limit = Some(200);
    config.context.keep_recent = 4;
}

/// Like [`wait_for_turn`], but when `handle` is given every approval prompt for this
/// session is answered DENY the moment it arrives — the chat-surface operator saying no.
async fn collect_turn(
    events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
    session: &SessionId,
    handle: Option<&RuntimeHandle>,
    timeout: Duration,
) -> (TurnOutcome, Vec<RuntimeEvent>) {
    collect_turn_answering(events, session, handle, timeout, false).await
}

/// [`collect_turn`] with an explicit approval answer: prompts are answered ALLOW
/// the moment they arrive instead of DENY (the large-output scenario's arbitrary
/// `python3 -c` command prompts under `AutoSafe`, unlike the allowlisted
/// `make test` shapes the canned scenarios use).
#[allow(clippy::too_many_arguments)]
async fn collect_turn_answering(
    events: &mut tokio::sync::broadcast::Receiver<RuntimeEvent>,
    session: &SessionId,
    handle: Option<&RuntimeHandle>,
    timeout: Duration,
    allow: bool,
) -> (TurnOutcome, Vec<RuntimeEvent>) {
    let collect = async {
        let mut seen = Vec::new();
        loop {
            match events.recv().await {
                Ok(event) => {
                    if let RuntimeEvent::ApprovalRequested(prompt) = &event
                        && prompt.session == *session
                        && let Some(handle) = handle
                    {
                        handle
                            .answer_approval(&prompt.approval, allow, false)
                            .expect("answer the approval prompt");
                    }
                    let finished = match &event {
                        RuntimeEvent::TurnFinished {
                            session: ended,
                            outcome,
                            ..
                        } if ended == session => Some(*outcome),
                        _ => None,
                    };
                    seen.push(event);
                    if let Some(outcome) = finished {
                        return (outcome, seen);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("event stream closed before the turn finished; saw {seen:?}")
                }
            }
        }
    };
    tokio::time::timeout(timeout, collect)
        .await
        .unwrap_or_else(|_| panic!("turn did not finish within {timeout:?}"))
}

/// Boot a runtime against an already-serving endpoint and name its first session
/// (naming before submit keeps a titling round out of the scripted queue).
async fn start_extra_runtime(
    dir: &Path,
    label: &str,
    base_url: String,
    configure: Configure,
) -> (Runtime, RuntimeHandle, SessionId) {
    let mut config = Config {
        base_url,
        model: "canned-model".to_owned(),
        api_key_env: key_env(label),
        workspace_root: Some(dir.to_path_buf()),
        mode: PermissionMode::AutoSafe,
        ..Config::default()
    };
    config.context = ContextConfig {
        strict_completion: true,
        ..ContextConfig::default()
    };
    configure(&mut config);
    let runtime = Runtime::start(config).await.expect("runtime starts");
    let handle = runtime.handle();
    let session = handle
        .snapshot()
        .sessions
        .first()
        .expect("a session exists")
        .id
        .clone();
    handle
        .rename_session(&session, format!("eval-{label}"))
        .expect("name the session");
    (runtime, handle, session)
}

struct ExtraOutcome {
    dir: tempfile::TempDir,
    session: SessionId,
    outcome: TurnOutcome,
    events: Vec<RuntimeEvent>,
    /// Every recorded request body that parsed as JSON, in arrival order (chat rounds,
    /// a fold summarizer call, and the retry all appear here).
    requests: Vec<Value>,
    unconsumed_rounds: usize,
    snapshot: StateSnapshot,
}

fn extra_notices(events: &[RuntimeEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn last_assistant_text(run: &ExtraOutcome) -> String {
    run.snapshot
        .sessions
        .iter()
        .find(|snapshot| snapshot.id == run.session)
        .map(|snapshot| {
            snapshot
                .messages
                .iter()
                .filter(|message| message.role == Role::Assistant)
                .flat_map(|message| &message.blocks)
                .filter_map(|block| match block {
                    Block::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .next_back()
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

fn request_message_count(body: &Value) -> usize {
    body["messages"].as_array().map_or(0, Vec::len)
}

/// Run one P0 scenario: seed, boot against the recorded endpoint, submit, collect to
/// `TurnFinished` (optionally denying approvals mid-turn), and hand back everything
/// observable afterwards.
async fn run_extra(
    label: &'static str,
    seed_files: Vec<(&str, String)>,
    prompt: &str,
    responses: Vec<QueuedResponse>,
    configure: Configure,
    deny_approvals: bool,
    allow_approvals: bool,
) -> ExtraOutcome {
    let dir = tempfile::tempdir().expect("temp dir");
    for (relative, content) in &seed_files {
        let path = dir.path().join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .unwrap_or_else(|err| panic!("create {} for seeding: {err}", parent.display()));
        }
        std::fs::write(&path, content).unwrap_or_else(|err| panic!("seed {relative}: {err}"));
    }
    let _home = isolated_home(dir.path(), label);

    let (port, queue, requests) = queued_endpoint_ext(responses).await;
    let (_runtime, handle, session) = start_extra_runtime(
        dir.path(),
        label,
        format!("http://127.0.0.1:{port}/v1"),
        configure,
    )
    .await;
    let mut events = handle.events();
    handle
        .submit(&session, prompt.to_owned())
        .expect("the turn is accepted");
    let (outcome, seen) = collect_turn_answering(
        &mut events,
        &session,
        (deny_approvals || allow_approvals).then_some(&handle),
        Duration::from_secs(60),
        allow_approvals,
    )
    .await;

    let snapshot = handle.snapshot();
    let recorded: Vec<Value> = requests
        .lock()
        .expect("requests lock")
        .iter()
        .filter_map(|body| serde_json::from_str(body).ok())
        .collect();
    let unconsumed_rounds = queue.lock().expect("queue lock").len();
    ExtraOutcome {
        dir,
        session,
        outcome,
        events: seen,
        requests: recorded,
        unconsumed_rounds,
        snapshot,
    }
}

/// T-1 — Context-overflow recovery, end to end over HTTP.
///
/// The provider answers the third chat request with HTTP 400 whose body carries
/// `context_length_exceeded` verbatim (the phrase `RuntimeInner::context_limit_error`
/// matches first in its list). The OpenAI layer surfaces the provider body in its
/// rejection text and does not internally retry a 400, so the turn loop's own
/// overflow path catches it: drop the oldest consistent span sized to the budget,
/// then retry the request from the shortened transcript.
///
/// The overflow cannot fire on the turn's very first request: at that point the
/// transcript holds only the user prompt, `drop_offset_for_ceiling` has no consistent
/// offset to offer, and the same rejection is terminal. Two tool rounds first build a
/// transcript worth dropping from — the first file's result is large enough that the
/// minimal one-message drop still exceeds the ceiling, so the drop takes the whole
/// first exchange. Usage figures are sized to the prompt so estimator calibration
/// does not shrink the estimates mid-scenario.
#[tokio::test]
async fn context_overflow_error_drops_oldest_and_retries_with_a_shorter_transcript() {
    let big: String = std::iter::once("BIG1-UNIQUE-MARKER first file starts here\n".to_owned())
        .chain((0..16).map(|_| format!("{}\n", "aa ".repeat(400))))
        .collect();
    let mid = "MID2-MARKER second file content line\n".repeat(20);
    let overflow_body = r#"{"error":{"message":"context_length_exceeded: maximum context length is 32768 tokens for this model","code":"context_length_exceeded"}}"#;

    let responses = vec![
        QueuedResponse::Sse(sse_round_with_usage(
            &Round::Tools(vec![call("fs.read", json!({"path": "big1.txt"}))]),
            0,
            20_000,
            5,
        )),
        QueuedResponse::Sse(sse_round_with_usage(
            &Round::Tools(vec![call("fs.read", json!({"path": "mid2.txt"}))]),
            1,
            20_000,
            5,
        )),
        QueuedResponse::Http {
            status: 400,
            reason: "Bad Request",
            body: overflow_body.to_owned(),
        },
        QueuedResponse::Sse(sse_round_with_usage(
            &Round::Text("Recovered. The second file marker is MID2-MARKER."),
            2,
            20_000,
            5,
        )),
    ];
    let run = run_extra(
        "overflow",
        vec![("big1.txt", big), ("mid2.txt", mid)],
        "Read big1.txt first, then read mid2.txt, then tell me the marker from the second file.",
        responses,
        configure_overflow,
        false,
        false,
    )
    .await;

    assert_eq!(
        run.unconsumed_rounds, 0,
        "overflow: every scripted response must be consumed exactly once"
    );
    assert_eq!(
        run.outcome,
        TurnOutcome::Completed,
        "overflow: the turn must complete after the drop-and-retry, notices: {:?}",
        extra_notices(&run.events)
    );
    assert!(
        extra_notices(&run.events)
            .iter()
            .any(|text| text.contains("dropped") && text.contains("oldest messages")),
        "overflow: the drop-oldest retry must be announced, notices: {:?}",
        extra_notices(&run.events)
    );

    // The overflow exchange is exactly two requests — the rejected one and its retry —
    // sitting after the two read rounds that built the transcript.
    let chat: Vec<&Value> = run
        .requests
        .iter()
        .filter(|body| body.get("messages").is_some())
        .collect();
    assert_eq!(
        chat.len(),
        4,
        "overflow: two reads, the rejected request and its retry reach the wire, got {} bodies",
        run.requests.len()
    );
    let (rejected, retry) = (chat[2], chat[3]);
    assert!(
        request_text(rejected).contains("BIG1-UNIQUE-MARKER"),
        "overflow: the rejected request still carried the first file's result"
    );
    assert!(
        !request_text(retry).contains("BIG1-UNIQUE-MARKER"),
        "overflow: the retry must not carry the dropped first exchange"
    );
    assert!(
        request_text(retry).contains("MID2-MARKER"),
        "overflow: the retry keeps the most recent exchange"
    );
    assert!(
        request_message_count(retry) < request_message_count(rejected),
        "overflow: retry has {} messages, rejected request had {}",
        request_message_count(retry),
        request_message_count(rejected)
    );
    assert!(
        last_assistant_text(&run).contains("MID2-MARKER"),
        "overflow: final answer must come from the surviving context, got {:?}",
        last_assistant_text(&run)
    );
}

fn request_text(body: &Value) -> String {
    body.to_string()
}

/// T-2 — Permission denial on the chat surface, end to end over HTTP.
///
/// The denial is answered through the same surface a chat client uses: the harness
/// receives `RuntimeEvent::ApprovalRequested` and answers `handle.answer_approval(..,
/// false, ..)`. The model must then receive a tool ERROR result (`ok: false`,
/// "permission denied by operator"), the gated command must never run, and the turn
/// continues with the scripted recovery round. This exercises the real gate in
/// `turn/mod.rs` (the `ApprovalGateTool` unit pattern only proves the same path
/// below the wire, with a tool that panics if reached).
#[tokio::test]
async fn approval_denial_on_the_chat_surface_becomes_a_tool_error_and_the_turn_recovers() {
    let responses = vec![
        QueuedResponse::Sse(sse_round(
            &Round::Tools(vec![call(
                "shell.run",
                json!({"command": "touch denied-marker.txt"}),
            )]),
            0,
        )),
        QueuedResponse::Sse(sse_round(
            &Round::Text("The command was denied, so I carried on without running it."),
            1,
        )),
    ];
    let run = run_extra(
        "deny",
        vec![("note.txt", "seeded content\n".to_owned())],
        "Run `touch denied-marker.txt`, then finish.",
        responses,
        configure_deny,
        true,
        false,
    )
    .await;

    assert_eq!(
        run.unconsumed_rounds, 0,
        "deny: every scripted round must be consumed exactly once"
    );
    assert_eq!(
        run.outcome,
        TurnOutcome::Completed,
        "deny: the turn must complete on the recovery round, notices: {:?}",
        extra_notices(&run.events)
    );

    let prompts: Vec<_> = run
        .events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::ApprovalRequested(prompt) => Some(prompt),
            _ => None,
        })
        .collect();
    assert_eq!(
        prompts.len(),
        1,
        "deny: exactly one approval prompt must reach the surface"
    );
    assert_eq!(prompts[0].verb, "shell.run", "deny: prompt verb");
    assert!(
        prompts[0].resource.contains("touch denied-marker.txt"),
        "deny: prompt must name the gated command, got {:?}",
        prompts[0].resource
    );
    let resolutions: Vec<bool> = run
        .events
        .iter()
        .filter_map(|event| match event {
            RuntimeEvent::ApprovalResolved { allowed, .. } => Some(*allowed),
            _ => None,
        })
        .collect();
    assert_eq!(
        resolutions,
        vec![false],
        "deny: the denial must be recorded as an ApprovalResolved(allowed=false)"
    );

    assert!(
        run.events.iter().any(|event| matches!(
            event,
            RuntimeEvent::ToolFinished { name, ok: false, .. } if name == "shell.run"
        )),
        "deny: the denied shell.run must finish ok:false, events: {:?}",
        run.events.len()
    );
    assert!(
        !run.dir.path().join("denied-marker.txt").exists(),
        "deny: the gated command must never have run"
    );
    assert_eq!(
        std::fs::read_to_string(run.dir.path().join("note.txt")).expect("seed survives"),
        "seeded content\n",
        "deny: the workspace is untouched"
    );

    // The model saw the denial as a tool error result on the wire, then answered.
    let chat: Vec<&Value> = run
        .requests
        .iter()
        .filter(|body| body.get("messages").is_some())
        .collect();
    assert_eq!(chat.len(), 2, "deny: one gated round, one recovery round");
    assert!(
        request_text(chat[1]).contains("permission denied by operator"),
        "deny: the recovery request must carry the ok:false tool result"
    );
    assert!(
        last_assistant_text(&run).contains("denied"),
        "deny: final answer is the scripted recovery, got {:?}",
        last_assistant_text(&run)
    );
}

/// T-3a — Post-fold-on-wire: a fold fires mid-turn and the NEXT provider request body
/// carries the post-fold attachment slice.
///
/// Five read rounds grow the transcript past the fold gates (`keep_recent: 4` plus
/// `min_fold: 6`); the prepare step before the sixth chat request folds, spending one
/// scripted round on the model summarizer (the `FOLD-SUMMARY-BODY` text). Request
/// assembly runs before prepare in the turn loop, so the sixth chat request carries
/// the fold summary but not yet the attachment; the seventh must carry
/// `[post-compact files]` with the folded span's most recent file (`note.txt`)
/// re-attached from disk.
#[tokio::test]
async fn fold_reattaches_recent_file_slices_to_the_next_request() {
    let note: String = std::iter::once("POSTFOLD-SLICE-MARKER first line of the note\n".to_owned())
        .chain((0..20).map(|index| format!("note filler line {index} with a few words in it\n")))
        .collect();
    let filler =
        |name: &str| format!("{} content line with several plain words\n", name).repeat(30);

    let read = |path: &'static str, index: usize| {
        QueuedResponse::Sse(sse_round(
            &Round::Tools(vec![call("fs.read", json!({"path": path}))]),
            index,
        ))
    };
    let responses = vec![
        read("note.txt", 0),
        read("f2.txt", 1),
        read("f3.txt", 2),
        read("f4.txt", 3),
        read("f5.txt", 4),
        // Spent by the fold summarizer during prepare, not by a chat round.
        QueuedResponse::Sse(sse_round(
            &Round::Text(
                "FOLD-SUMMARY-BODY: read the note and the filler files; the note marker was POSTFOLD-SLICE-MARKER.",
            ),
            5,
        )),
        // The fold's own chat round: post-fold transcript, pre-attachment suffix.
        read("f4.txt", 6),
        QueuedResponse::Sse(sse_round(&Round::Text("Done after the fold."), 7)),
    ];
    let run = run_extra(
        "fold",
        vec![
            ("note.txt", note),
            ("f2.txt", filler("f2")),
            ("f3.txt", filler("f3")),
            ("f4.txt", filler("f4")),
            ("f5.txt", filler("f5")),
        ],
        "Read note.txt and the f2.txt through f5.txt files, then finish.",
        responses,
        configure_fold,
        false,
        false,
    )
    .await;

    assert_eq!(
        run.unconsumed_rounds, 0,
        "fold: every scripted response (reads, summarizer, final) must be consumed"
    );
    assert_eq!(
        run.outcome,
        TurnOutcome::Completed,
        "fold: outcome, notices: {:?}",
        extra_notices(&run.events)
    );
    assert!(
        run.events.iter().any(|event| matches!(
            event,
            RuntimeEvent::ContextCompacted { folded, .. } if *folded >= 6
        )),
        "fold: a ContextCompacted event with folded >= 6 must fire mid-turn"
    );

    let summarizers: Vec<&Value> = run
        .requests
        .iter()
        .filter(|body| request_text(body).contains("Summarise the conversation"))
        .collect();
    assert_eq!(
        summarizers.len(),
        1,
        "fold: exactly one summarizer request is spent on the fold"
    );
    let chat: Vec<&Value> = run
        .requests
        .iter()
        .filter(|body| {
            body.get("messages").is_some()
                && !request_text(body).contains("Summarise the conversation")
        })
        .collect();
    assert_eq!(
        chat.len(),
        7,
        "fold: five read rounds, the fold's own round and the final request, got {} bodies",
        run.requests.len()
    );
    for (index, body) in chat[..6].iter().enumerate() {
        assert!(
            !request_text(body).contains("[post-compact files]"),
            "fold: request {index} assembled before the fold landed and must carry no attachment"
        );
    }
    assert!(
        request_text(chat[5]).contains("FOLD-SUMMARY-BODY"),
        "fold: the fold's own request already carries the summary transcript"
    );
    let post_fold = request_text(chat[6]);
    assert!(
        post_fold.contains("[post-compact files]"),
        "fold: the request after the fold must carry the re-attachment"
    );
    assert!(
        post_fold.contains("note.txt") && post_fold.contains("POSTFOLD-SLICE-MARKER"),
        "fold: the attachment must contain the folded span's note.txt slice"
    );
    assert!(
        post_fold.contains("FOLD-SUMMARY-BODY"),
        "fold: the request must carry the model-written fold summary"
    );

    let session = run
        .snapshot
        .sessions
        .iter()
        .find(|snapshot| snapshot.id == run.session)
        .expect("the session is in the snapshot");
    assert!(
        vikram_runtime::is_compaction_summary(&session.messages[0]),
        "fold: the live transcript starts with the fold summary"
    );
    assert!(
        session.messages[0]
            .text_body()
            .contains("FOLD-SUMMARY-BODY"),
        "fold: the summary message carries the summarizer's body"
    );
}

/// T-3b — Checkpoint after restart: a turn with provider usage journals a session
/// checkpoint at finish; after dropping the runtime and restarting on the same
/// `VIKRAM_HOME`, the estimator anchor and usage totals are restored.
///
/// The public observables are the snapshot metrics (`context_used` priced from the
/// restored anchor, `context_measured` = an anchor exists) and the session token
/// meter (totals restored from the checkpoint). Length rule: the checkpoint only
/// applies when the replayed transcript is at least as long as the anchor counted —
/// a plain read+answer turn replays faithfully, so it must apply.
#[tokio::test]
async fn session_checkpoint_restores_the_anchor_and_totals_after_a_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("note.txt"), "checkpoint seed line\n").expect("seed");
    let _home = isolated_home(dir.path(), "restart");

    let responses = vec![
        QueuedResponse::Sse(sse_round(
            &Round::Tools(vec![call("fs.read", json!({"path": "note.txt"}))]),
            0,
        )),
        QueuedResponse::Sse(sse_round(&Round::Text("checkpoint answer done"), 1)),
    ];
    let (port, _queue, _requests) = queued_endpoint_ext(responses).await;
    let base_url = format!("http://127.0.0.1:{port}/v1");

    let (session_id, before_used, before_len, before_folds) = {
        let (_runtime, handle, session) =
            start_extra_runtime(dir.path(), "restart", base_url.clone(), configure_plain).await;
        let mut events = handle.events();
        handle
            .submit(
                &session,
                "Read note.txt and confirm you read it.".to_owned(),
            )
            .expect("the turn is accepted");
        let (outcome, _seen) =
            collect_turn(&mut events, &session, None, Duration::from_secs(60)).await;
        assert_eq!(
            outcome,
            TurnOutcome::Completed,
            "restart: first life completes"
        );
        let snapshot = handle.snapshot();
        let live = snapshot
            .sessions
            .iter()
            .find(|candidate| candidate.id == session)
            .expect("the session is live before the restart");
        assert!(
            snapshot.metrics.context_measured,
            "restart: the live session has a measured anchor before shutdown"
        );
        assert_eq!(
            live.tokens.reported_in,
            Some(10),
            "restart: one turn-end usage recording of the last round (10 prompt tokens)"
        );
        (
            session.clone(),
            snapshot.metrics.context_used,
            live.messages.len(),
            snapshot.metrics.context_compactions,
        )
        // `_runtime` and `handle` drop here, beginning shutdown — the
        // `spawn_partial_then_drop` pattern from the orchestrator tests.
    };
    tokio::time::sleep(Duration::from_millis(200)).await;

    let (_runtime, handle, _session) =
        start_extra_runtime(dir.path(), "restart", base_url, configure_plain).await;
    let snapshot = handle.snapshot();
    let restored = snapshot
        .sessions
        .iter()
        .find(|candidate| candidate.id == session_id)
        .expect("the session is restored after the restart");

    assert_eq!(
        restored.messages.len(),
        before_len,
        "restart: the transcript replays faithfully"
    );
    assert!(
        snapshot.metrics.context_measured,
        "restart: the anchor must be restored (context_measured), used={} measured={}",
        snapshot.metrics.context_used, snapshot.metrics.context_measured
    );
    let drift = snapshot.metrics.context_used.abs_diff(before_used);
    assert!(
        drift <= 64,
        "restart: context_used after restart ({}) must match before ({}) within tolerance, drift {drift}",
        snapshot.metrics.context_used,
        before_used
    );
    assert_eq!(
        snapshot.metrics.context_compactions, before_folds,
        "restart: the fold count round-trips through the checkpoint"
    );
    // Totals come from the usage ledger sums in the checkpoint: two scripted rounds
    // at 10 prompt / 5 completion tokens each.
    assert_eq!(
        restored.tokens.reported_in,
        Some(20),
        "restart: prompt total restored from the checkpointed ledger sum"
    );
    assert_eq!(
        restored.tokens.reported_out,
        Some(10),
        "restart: completion total restored from the checkpointed ledger sum"
    );
}

// ---------------------------------------------------------------------------
// P1 backlog: large tool output end to end (spill, never transcript)
// ---------------------------------------------------------------------------

/// Sum the sizes of every file under `root`, skipping any directory named `skip`.
fn tree_size_skipping(root: &Path, skip: &str) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if entry.file_name().to_string_lossy() != skip {
                    stack.push(path);
                }
            } else {
                total += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// The first `output.read(id="…")` handle named in `text`, if any.
fn first_spill_handle(text: &str) -> Option<String> {
    let start = text.find("output.read(id=\"")? + "output.read(id=\"".len();
    let rest = &text[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

/// P1-C — A 20MB `shell.run` result is spilled whole and carried only as a bounded
/// preview. Two spool layers exist (read from `tools::carried` at `tools/core.rs:898`
/// and `RuntimeInner::spool_output_for_tool` at `runtime.rs:3029`): the shell tool
/// stores the original 20MB under a content handle (`spill.rs:110`, head/tail preview
/// per `MAX_TOOL_OUTPUT` 20_000 at `tools/core.rs:20`), and the turn loop then digests
/// that preview to the `shell.run` ceiling of 6_000 chars (`result_ceiling`,
/// `runtime.rs:669`), spooling the preview under the call id and journaling only the
/// digest (`turn/mod.rs:6525`, journal content truncated at 64_000). So: transcript
/// result ≤ 6_000 chars naming the call-id spool, that spool's seam names the content
/// spool, and the content spool reconstructs the captured body whole.
///
/// Capture cap: the command produces 20MB, but the pipe reader caps each stream at
/// `MAX_CAPTURE_BYTES` = 4MiB (`verification.rs:733`), draining-and-dropping the rest.
/// The spool therefore holds the first 4MiB of `x`, then the elision marker the capture
/// appends when its cap drops bytes, then the exit line — reconstructable exactly, but
/// NOT the full 20MB the process wrote; the marker is what stops the 4MiB prefix from
/// reading as the whole output.
#[tokio::test]
async fn a_20mb_shell_result_is_spilled_whole_and_carried_as_a_bounded_preview() {
    let responses = vec![
        QueuedResponse::Sse(sse_round(
            &Round::Tools(vec![call(
                "shell.run",
                json!({"command": "python3 -c \"import sys; sys.stdout.write('x' * 20000000)\""}),
            )]),
            0,
        )),
        QueuedResponse::Sse(sse_round(
            &Round::Text("The large output was produced and spilled."),
            1,
        )),
    ];
    let run = run_extra(
        "bigspill",
        vec![("note.txt", "seed\n".to_owned())],
        "Run a python3 command that prints twenty million x characters, then finish.",
        responses,
        configure_plain,
        false,
        true,
    )
    .await;

    assert_eq!(
        run.unconsumed_rounds, 0,
        "bigspill: script consumed exactly"
    );
    assert_eq!(
        run.outcome,
        TurnOutcome::Completed,
        "bigspill: outcome, notices: {:?}",
        extra_notices(&run.events)
    );

    let session = run
        .snapshot
        .sessions
        .iter()
        .find(|snapshot| snapshot.id == run.session)
        .expect("bigspill: the session is in the snapshot");
    let results: Vec<(&String, bool)> = session
        .messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            Block::ToolResult { content, ok, .. } => Some((content, *ok)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.len(),
        1,
        "bigspill: exactly one tool result, {results:?}"
    );
    let (preview, ok) = results[0];
    assert!(
        ok,
        "bigspill: the 20MB command succeeded: {}",
        &preview[..preview.len().min(200)]
    );
    let preview_chars = preview.chars().count();
    assert!(
        preview_chars <= 6_000,
        "bigspill: transcript carries the 6_000-char digest ceiling, got {preview_chars} chars"
    );
    let call_handle = first_spill_handle(preview)
        .expect("bigspill: the digest must name its spool with output.read(id=...)");

    let home = run.dir.path().join("home-bigspill");
    let spill_dir = home
        .join("sessions")
        .join(run.session.as_str())
        .join("spillover");
    let call_spool = spill_dir.join(format!("{call_handle}.txt"));
    let preview_spool = std::fs::read_to_string(&call_spool)
        .unwrap_or_else(|err| panic!("bigspill: call spool {call_handle} must exist ({err})"));
    assert!(
        preview_spool.len() <= 25_000,
        "bigspill: the spooled preview is bounded by MAX_TOOL_OUTPUT scale, got {} bytes",
        preview_spool.len()
    );
    let seam_at = preview_spool
        .find("are on disk under `")
        .expect("bigspill: the preview seam must name the content spool");
    let rest = &preview_spool[seam_at + "are on disk under `".len()..];
    let content_handle = rest[..rest.find('`').expect("bigspill: seam handle closes")].to_owned();
    assert!(
        content_handle.starts_with("out-"),
        "bigspill: content handle is a spill content id, got {content_handle}"
    );

    let big_spool = spill_dir.join(format!("{content_handle}.txt"));
    let big_len = std::fs::metadata(&big_spool)
        .unwrap_or_else(|err| panic!("bigspill: content spool must exist ({err})"))
        .len();
    const CAPTURE_CAP: usize = 4 << 20;
    // Cap + elision marker + exit line: the marker is ~140 bytes, so the old cap+512 bound
    // still holds — what changes is that the bytes between the prefix and `[exit 0]` now
    // name the truncation instead of ending silently at the cap.
    assert!(
        big_len >= CAPTURE_CAP as u64 && big_len < CAPTURE_CAP as u64 + 512,
        "bigspill: content spool holds the captured body (cap + marker + exit line), got {big_len} bytes"
    );
    let big = std::fs::read_to_string(&big_spool).expect("bigspill: content spool reads");
    assert!(
        big.as_bytes()[..CAPTURE_CAP]
            .iter()
            .all(|byte| *byte == b'x'),
        "bigspill: the command wrote 20MB of x; capture kept exactly the first 4MiB as a \
         prefix (MAX_CAPTURE_BYTES drops the rest, verification.rs:733)"
    );
    assert!(
        big[CAPTURE_CAP..].contains(&format!(
            "[vikram: capture truncated at {CAPTURE_CAP} bytes;"
        )),
        "bigspill: the elision marker follows the capped stdout and names the cap: {:?}",
        &big[CAPTURE_CAP..big.len().min(CAPTURE_CAP + 200)]
    );
    assert!(
        big[CAPTURE_CAP..].contains("[exit 0]"),
        "bigspill: the captured body's exit line follows the capped stdout: {:?}",
        &big[CAPTURE_CAP..big.len().min(CAPTURE_CAP + 200)]
    );

    let non_spill_home = tree_size_skipping(&home, "spillover");
    assert!(
        non_spill_home < 5_000_000,
        "bigspill: journal/store under VIKRAM_HOME stayed bounded ({non_spill_home} bytes \
         outside spillover); the 20MB body must not be journaled"
    );
}

// ---------------------------------------------------------------------------
// Real-model mode (manual, ignored by default)
// ---------------------------------------------------------------------------

/// Env contract for real-model mode. Panics naming what is missing: this test only
/// runs when a human asks for it (`--ignored`), so failing loudly on a half-set
/// environment beats silently skipping the measurement.
fn real_env() -> RunMode {
    let base_url = std::env::var("VIKRAM_EVAL_BASE_URL").unwrap_or_else(|_| {
        panic!(
            "VIKRAM_EVAL_BASE_URL is not set; set it to the \
             provider base URL (for example https://api.openai.com/v1) to run \
             real-model evaluation"
        )
    });
    let model = std::env::var("VIKRAM_EVAL_MODEL").unwrap_or_else(|_| {
        panic!(
            "VIKRAM_EVAL_MODEL is not set; set it to the model \
             identifier to run real-model evaluation"
        )
    });
    let api_key_env = std::env::var("VIKRAM_EVAL_API_KEY_ENV").unwrap_or_else(|_| {
        panic!(
            "VIKRAM_EVAL_API_KEY_ENV is not set; set it to the NAME of the env var \
             holding the API key (the value is never read by this file)"
        )
    });
    assert!(
        std::env::var_os(&api_key_env).is_some(),
        "VIKRAM_EVAL_API_KEY_ENV names {api_key_env:?}, but that variable is not set"
    );
    RunMode::Real {
        base_url,
        model,
        api_key_env,
    }
}

/// Run every scenario against the real endpoint named by `VIKRAM_EVAL_BASE_URL` /
/// `VIKRAM_EVAL_MODEL` / `VIKRAM_EVAL_API_KEY_ENV`, skipping the scripted rounds.
///
/// This is the model-capability measurement the canned tests deliberately are not:
/// same seeded workspaces, same prompts, same file/verify assertions (by substring),
/// no canned utterance anywhere.
#[tokio::test]
#[ignore = "real-model evaluation: set VIKRAM_EVAL_BASE_URL, VIKRAM_EVAL_MODEL and \
            VIKRAM_EVAL_API_KEY_ENV, then run with --ignored"]
async fn real_model_runs_all_scenarios() {
    let mode = real_env();
    for scenario in scenarios() {
        eprintln!("agent_tasks (real): running {}", scenario.name);
        let run = run_scenario(&scenario, &mode).await;
        eprintln!(
            "agent_tasks (real): {} -> {:?} (evidence {:?})",
            scenario.name, run.outcome, run.evidence
        );
        assert_real(&run, &scenario);
    }
}
