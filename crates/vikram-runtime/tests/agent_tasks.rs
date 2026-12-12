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
use vikram_runtime::types::{CompletionEvidence, RuntimeEvent, TurnOutcome};
use vikram_runtime::{Config, Runtime};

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
    let usage = json!({
        "choices": [],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5},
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

/// Serve the queued SSE bodies in order on a loopback port. Returns the port and the
/// shared queue, so a test can prove every scripted round was consumed.
async fn queued_endpoint(bodies: Vec<String>) -> (u16, Arc<Mutex<VecDeque<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let port = listener.local_addr().expect("loopback address").port();
    let queue = Arc::new(Mutex::new(VecDeque::from(bodies)));

    let serve_queue = Arc::clone(&queue);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let conn_queue = Arc::clone(&serve_queue);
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
                let sse = conn_queue
                    .lock()
                    .expect("queue lock")
                    .pop_front()
                    .unwrap_or_else(|| EMPTY_SSE.to_owned());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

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
