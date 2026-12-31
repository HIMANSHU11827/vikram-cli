use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vikram_gateway_v2::{
    AcpHandler, ChannelKind, ChannelPolicy, ChannelRouter, GatewayAuth, GatewayConfig,
    GatewayError, GatewayServer, GatewayState, InboundMessage, NodeRegistry, SenderRole,
    WebhookSecrets, adapters::hmac_sha256_hex,
};
use vikram_kernel::{
    BeliefSnapshot, CapabilityLease, DeliveryMode, Event, EventBus, EventMsg, KernelStore, Op,
    SharedBeliefStore, Submission, TokenUsage, TurnOutcome, now_ms,
};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput, ToolRegistry};

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo.test"
    }

    fn description(&self) -> &str {
        "Echoes the provided message input."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "message": { "type": "string" }
            },
            "required": ["message"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        let msg = input
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments("missing `message`".to_owned()))?;
        Ok(ToolOutput::ok(format!("echo:{msg}")))
    }
}

struct ForbiddenTool;

#[async_trait]
impl Tool for ForbiddenTool {
    fn name(&self) -> &str {
        "danger.exec"
    }

    fn description(&self) -> &str {
        "Should be denied by root capability lease."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("should-not-run"))
    }
}

struct InspectLeaseTool;

#[async_trait]
impl Tool for InspectLeaseTool {
    fn name(&self) -> &str {
        "inspect.lease"
    }

    fn description(&self) -> &str {
        "Returns details of the execution CapabilityLease."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok(
            json!({
                "lease_id": ctx.lease.lease_id,
                "allowed_tools": ctx.lease.allowed_tools,
                "writable_roots": ctx.lease.writable_roots,
                "allow_network": ctx.lease.allow_network,
                "max_delegation_depth": ctx.lease.max_delegation_depth,
            })
            .to_string(),
        ))
    }
}

struct MutatingTestTool;

#[async_trait]
impl Tool for MutatingTestTool {
    fn name(&self) -> &str {
        "mutate.test"
    }

    fn description(&self) -> &str {
        "Mutating tool blocked by default read-only MCP lease."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, _ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("mutated"))
    }
}

fn tool_set(names: &[&str]) -> HashSet<String> {
    names.iter().map(|s| (*s).to_owned()).collect()
}

async fn read_acp_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::Lines<BufReader<R>>,
) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    let line = tokio::time::timeout_at(deadline, reader.next_line())
        .await
        .expect("timed out waiting for ACP line")
        .unwrap()
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn read_acp_response<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::Lines<BufReader<R>>,
    id: &Value,
) -> Value {
    loop {
        let val = read_acp_line(reader).await;
        if val.get("id") == Some(id) {
            return val;
        }
        assert_eq!(
            val["method"], "session/update",
            "unexpected ACP line: {val}"
        );
    }
}

async fn send_acp_json<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

fn test_http_client() -> reqwest::Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::new()
}

async fn setup_test_gateway(
    allowed_tools: Option<HashSet<String>>,
) -> (
    TempDir,
    GatewayState,
    mpsc::Receiver<Submission>,
    vikram_gateway_v2::GatewayHandle,
) {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open(dir.path().join("kernel.db"))
        .await
        .unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::from_snapshot(BeliefSnapshot::default());
    let registry = Arc::new(ToolRegistry::with_builtins());
    registry.register_core(Arc::new(EchoTool));
    registry.register_core(Arc::new(ForbiddenTool));

    let (submit_tx, submit_rx) = mpsc::channel(32);
    let now = now_ms();
    let root_lease = CapabilityLease::new_root(
        now,
        now + 3_600_000,
        allowed_tools,
        vec![dir.path().to_path_buf()],
        true,
        3,
    );

    let state = GatewayState::new(
        bus,
        belief,
        store,
        registry,
        submit_tx,
        root_lease,
        dir.path().to_path_buf(),
    )
    .with_auth(GatewayAuth {
        bearer_token: None,
        allow_unauthenticated_loopback: true,
    });

    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), state.clone())
        .await
        .unwrap();
    (dir, state, submit_rx, handle)
}

async fn bind_authed_handle(
    state: &GatewayState,
    token: &str,
) -> (String, vikram_gateway_v2::GatewayHandle) {
    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some(token.to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", handle.local_addr());
    (base, handle)
}

#[tokio::test]
async fn health_and_submit_and_live_sse_events_stream() {
    let (_dir, state, mut submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    state.belief.update(|snap| {
        snap.version = 41; // update() increments to 42
    });

    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], Value::Bool(true));
    assert!(health["belief_version"].as_u64().unwrap() >= 1);

    let mut sse_resp = client
        .get(format!("{base}/v2/events?session_id=ses-sse"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        sse_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "text/event-stream"
    );

    let sub = Submission {
        id: "sub-http-1".to_owned(),
        session_id: "ses-sse".to_owned(),
        epoch: 1,
        lease: None,
        op: Op::UserPrompt {
            text: "hello gateway".to_owned(),
            delivery: DeliveryMode::Queue,
        },
    };
    let submit_resp = client
        .post(format!("{base}/v2/submit"))
        .json(&sub)
        .send()
        .await
        .unwrap();
    assert_eq!(submit_resp.status(), reqwest::StatusCode::ACCEPTED);
    let submit_json: Value = submit_resp.json().await.unwrap();
    assert_eq!(submit_json["accepted"], Value::Bool(true));
    assert_eq!(submit_json["id"], "sub-http-1");

    let received_sub = submit_rx.recv().await.unwrap();
    assert_eq!(received_sub, sub);

    state
        .bus
        .publish("ses-sse", 1, EventMsg::TurnStarted)
        .await
        .unwrap();
    state
        .bus
        .publish(
            "ses-sse",
            1,
            EventMsg::TextDelta {
                text: "streamed-ok".to_owned(),
            },
        )
        .await
        .unwrap();

    let mut buffer = String::new();
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while events.len() < 2 {
        let chunk = tokio::time::timeout_at(deadline, sse_resp.chunk())
            .await
            .expect("timed out waiting for SSE chunk")
            .unwrap()
            .expect("SSE stream ended prematurely");
        buffer.push_str(&String::from_utf8_lossy(&chunk));

        while let Some(pos) = buffer.find("\n\n") {
            let frame = buffer[..pos].to_owned();
            buffer.drain(..pos + 2);
            if let Some(data) = frame.strip_prefix("data: ") {
                let evt: Event = serde_json::from_str(data).unwrap();
                events.push(evt);
            }
        }
    }

    assert_eq!(events[0].session_id, "ses-sse");
    assert_eq!(events[0].msg, EventMsg::TurnStarted);
    assert_eq!(
        events[1].msg,
        EventMsg::TextDelta {
            text: "streamed-ok".to_owned()
        }
    );

    drop(sse_resp);
    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn a2a_agent_card_and_jsonrpc_task_lifecycle() {
    let (_dir, state, mut submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let card: Value = client
        .get(format!("{base}/.well-known/agent-card.json"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(card["name"], "vikram");
    assert!(card["version"].as_str().is_some());
    assert_eq!(card["capabilities"]["streaming"], Value::Bool(true));
    assert_eq!(card["endpoints"]["a2a"], "/a2a");
    assert_eq!(card["endpoints"]["mcp"], "/mcp");

    let send_resp: Value = client
        .post(format!("{base}/a2a"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tasks/send",
            "params": {
                "id": "task-42",
                "sessionId": "ses-a2a",
                "message": {
                    "role": "user",
                    "parts": [{ "type": "text", "text": "analyze crate" }]
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(send_resp["result"]["id"], "task-42");
    assert_eq!(send_resp["result"]["status"]["state"], "submitted");

    let dispatched = submit_rx.recv().await.unwrap();
    assert_eq!(dispatched.session_id, "ses-a2a");
    assert_eq!(
        dispatched.op,
        Op::UserPrompt {
            text: "analyze crate".to_owned(),
            delivery: DeliveryMode::Queue,
        }
    );

    let get_resp: Value = client
        .post(format!("{base}/a2a"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tasks/get",
            "params": { "id": "task-42" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_resp["result"]["status"]["state"], "submitted");

    let cancel_resp: Value = client
        .post(format!("{base}/a2a"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tasks/cancel",
            "params": { "id": "task-42" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancel_resp["result"]["status"]["state"], "canceled");

    let cancel_sub = submit_rx.recv().await.unwrap();
    assert_eq!(cancel_sub.session_id, "ses-a2a");
    assert_eq!(cancel_sub.op, Op::Interrupt);

    let get_after: Value = client
        .post(format!("{base}/a2a"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tasks/get",
            "params": { "id": "task-42" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_after["result"]["status"]["state"], "canceled");

    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_streamable_http_initialize_list_and_call_tool() {
    let allowed = Some(tool_set(&["tools.search", "lcm.expand", "echo.test"]));
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(allowed).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let init_resp: Value = client
        .post(format!("{base}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "init-1",
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        "vikram-gateway-v2"
    );
    assert!(init_resp["result"]["capabilities"]["tools"].is_object());

    let list_resp: Value = client
        .post(format!("{base}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "list-1",
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"echo.test"));
    assert!(names.contains(&"tools.search"));
    assert!(!names.contains(&"danger.exec"));

    let call_resp: Value = client
        .post(format!("{base}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "call-1",
            "method": "tools/call",
            "params": {
                "name": "echo.test",
                "arguments": { "message": "mcp-ping" }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(call_resp["result"]["isError"], Value::Bool(false));
    assert_eq!(call_resp["result"]["content"][0]["text"], "echo:mcp-ping");

    let denied_resp: Value = client
        .post(format!("{base}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "call-2",
            "method": "tools/call",
            "params": {
                "name": "danger.exec",
                "arguments": {}
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(denied_resp["error"]["code"], -32003);

    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn acp_jsonrpc_initialize_session_prompt_and_cancel() {
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let (submit_tx, mut submit_rx) = mpsc::channel(16);
    let handler = AcpHandler::new(submit_tx).with_event_bus(bus.clone());
    let cancel = CancellationToken::new();

    let (client_in, server_out) = tokio::io::duplex(4096);
    let (server_in, mut client_out) = tokio::io::duplex(4096);

    let loop_handler = handler.clone();
    let loop_cancel = cancel.clone();
    let serve_task = tokio::spawn(async move {
        loop_handler
            .serve_stdio(server_in, server_out, loop_cancel)
            .await
            .unwrap();
    });

    let mut reader = BufReader::new(client_in).lines();

    client_out
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n",
        )
        .await
        .unwrap();
    let init_line = reader.next_line().await.unwrap().unwrap();
    let init_val: Value = serde_json::from_str(&init_line).unwrap();
    assert_eq!(init_val["result"]["agentInfo"]["name"], "vikram");

    client_out
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n",
        )
        .await
        .unwrap();
    let new_line = reader.next_line().await.unwrap().unwrap();
    let new_val: Value = serde_json::from_str(&new_line).unwrap();
    let session_id = new_val["result"]["sessionId"].as_str().unwrap().to_owned();
    assert!(session_id.starts_with("acp-"));

    let prompt_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "fix tests" }]
        }
    });
    client_out
        .write_all(format!("{prompt_req}\n").as_bytes())
        .await
        .unwrap();

    let sub1 = submit_rx.recv().await.unwrap();
    assert_eq!(sub1.session_id, session_id);
    assert_eq!(sub1.epoch, 0);
    assert_eq!(
        sub1.op,
        Op::UserPrompt {
            text: "fix tests".to_owned(),
            delivery: DeliveryMode::Queue,
        }
    );

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), reader.next_line())
            .await
            .is_err(),
        "session/prompt must stay pending until the turn finishes"
    );

    let cancel_req = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    });
    client_out
        .write_all(format!("{cancel_req}\n").as_bytes())
        .await
        .unwrap();
    let cancel_val = read_acp_line(&mut reader).await;
    assert_eq!(cancel_val["id"], 4);
    assert_eq!(cancel_val["result"]["canceled"], Value::Bool(true));
    assert_eq!(cancel_val["result"]["epoch"], 1);

    let sub2 = submit_rx.recv().await.unwrap();
    assert_eq!(sub2.session_id, session_id);
    assert_eq!(sub2.epoch, 1);
    assert_eq!(sub2.op, Op::Interrupt);

    bus.publish(
        &session_id,
        1,
        EventMsg::TurnFinished {
            outcome: TurnOutcome::Cancelled,
            usage: Default::default(),
        },
    )
    .await
    .unwrap();

    let prompt_val = read_acp_response(&mut reader, &json!(3)).await;
    assert_eq!(prompt_val["result"]["stopReason"], "cancelled");

    drop(client_out);
    cancel.cancel();
    serve_task.await.unwrap();
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn acp_goal_status_reports_persisted_session_goal() {
    let store = KernelStore::open_in_memory().await.unwrap();
    let goal = vikram_loop::goal::GoalState::new("goal-acp-1", "cargo test passes");
    vikram_loop::goal::save_session_goal(&store, "ses-acp-goal", &goal)
        .await
        .unwrap();
    let (submit_tx, _submit_rx) = mpsc::channel(16);
    let handler = AcpHandler::new(submit_tx).with_goal_store(store.clone());

    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "vikram/session/goal/status",
        "params": { "sessionId": "ses-acp-goal" }
    });
    let response = handler.handle_line(&req.to_string()).await;
    let val: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(val["error"], Value::Null, "{val}");
    assert_eq!(val["result"]["sessionId"], "ses-acp-goal");
    assert_eq!(val["result"]["goalId"], "goal-acp-1");
    assert_eq!(val["result"]["completionCondition"], "cargo test passes");
    assert_eq!(val["result"]["status"], "Active");
    assert!(val["result"].get("budget").is_none());
    assert_eq!(val["result"]["verification"], Value::Null);

    let missing = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "vikram/session/goal/status",
        "params": { "sessionId": "ses-other" }
    });
    let response = handler.handle_line(&missing.to_string()).await;
    let val: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(val["error"]["code"], -32601);
    assert!(
        val["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("unavailable")
    );
}

#[tokio::test]
async fn acp_namespaced_status_extensions_return_clean_unavailable_errors() {
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let (submit_tx, mut submit_rx) = mpsc::channel(16);
    let handler = AcpHandler::new(submit_tx).with_event_bus(bus.clone());
    let cancel = CancellationToken::new();

    let (client_in, server_out) = tokio::io::duplex(4096);
    let (server_in, mut client_out) = tokio::io::duplex(4096);

    let loop_handler = handler.clone();
    let loop_cancel = cancel.clone();
    let serve_task = tokio::spawn(async move {
        loop_handler
            .serve_stdio(server_in, server_out, loop_cancel)
            .await
            .unwrap();
    });

    let mut reader = BufReader::new(client_in).lines();

    client_out
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n",
        )
        .await
        .unwrap();
    let _ = reader.next_line().await.unwrap().unwrap();

    client_out
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n",
        )
        .await
        .unwrap();
    let new_line = reader.next_line().await.unwrap().unwrap();
    let new_val: Value = serde_json::from_str(&new_line).unwrap();
    let session_id = new_val["result"]["sessionId"].as_str().unwrap().to_owned();

    for (id, method) in [
        (3, "vikram/session/safety/status"),
        (4, "vikram/session/goal/status"),
        (5, "vikram/session/queue/status"),
    ] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": { "sessionId": session_id }
        });
        client_out
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        let line = reader.next_line().await.unwrap().unwrap();
        let val: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(val["id"], id, "method {method}");
        assert_eq!(val["error"]["code"], -32601, "method {method}: {val}");
        let msg = val["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("unavailable"),
            "method {method} should report unavailable: {msg}"
        );
    }

    // Malformed params => invalid params.
    let bad = json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "vikram/session/safety/status",
        "params": {}
    });
    client_out
        .write_all(format!("{bad}\n").as_bytes())
        .await
        .unwrap();
    let bad_line = reader.next_line().await.unwrap().unwrap();
    let bad_val: Value = serde_json::from_str(&bad_line).unwrap();
    assert_eq!(bad_val["error"]["code"], -32602);

    // Standard method still works after extension errors.
    let prompt_req = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session/prompt",
        "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "ok" }] }
    });
    client_out
        .write_all(format!("{prompt_req}\n").as_bytes())
        .await
        .unwrap();
    let prompt_sub = submit_rx.recv().await.unwrap();
    assert_eq!(prompt_sub.session_id, session_id);
    bus.publish(
        &session_id,
        0,
        EventMsg::TurnFinished {
            outcome: TurnOutcome::Completed,
            usage: Default::default(),
        },
    )
    .await
    .unwrap();
    let prompt_val = read_acp_response(&mut reader, &json!(7)).await;
    assert_eq!(prompt_val["result"]["stopReason"], "end_turn");

    drop(client_out);
    cancel.cancel();
    serve_task.await.unwrap();
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn acp_streams_approval_and_ask_user_updates() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open(dir.path().join("kernel.db"))
        .await
        .unwrap();
    let bus = EventBus::new(store.clone());
    let (submit_tx, _submit_rx) = mpsc::channel(16);
    let handler = AcpHandler::new(submit_tx).with_event_bus(bus.clone());
    let cancel = CancellationToken::new();

    let (client_in, server_out) = tokio::io::duplex(4096);
    let (server_in, mut client_out) = tokio::io::duplex(4096);

    let loop_handler = handler.clone();
    let loop_cancel = cancel.clone();
    let loop_bus = bus.clone();
    let serve_task = tokio::spawn(async move {
        loop_handler
            .serve_stdio_with_bus(server_in, server_out, loop_cancel, Some(loop_bus))
            .await
            .unwrap();
    });

    let mut reader = BufReader::new(client_in).lines();
    client_out
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n")
        .await
        .unwrap();
    let _ = reader.next_line().await.unwrap().unwrap();
    client_out
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
        .await
        .unwrap();
    let new_line = reader.next_line().await.unwrap().unwrap();
    let new_val: Value = serde_json::from_str(&new_line).unwrap();
    let session_id = new_val["result"]["sessionId"].as_str().unwrap().to_owned();

    bus.publish(
        &session_id,
        0,
        EventMsg::ApprovalRequested {
            request_id: "req-1".into(),
            tool: "fs.write".into(),
            preview: "write hello".into(),
        },
    )
    .await
    .unwrap();
    bus.publish(
        &session_id,
        0,
        EventMsg::AskUserRequested {
            request_id: "ask-1".into(),
            question: "Continue?".into(),
            choices: vec!["yes".into(), "no".into()],
        },
    )
    .await
    .unwrap();

    let n1: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    let n2: Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(n1["method"], "session/update");
    assert_eq!(
        n1["params"]["update"]["sessionUpdate"],
        "approval_requested"
    );
    assert_eq!(n1["params"]["update"]["requestId"], "req-1");
    assert_eq!(n1["params"]["update"]["tool"], "fs.write");
    assert_eq!(
        n2["params"]["update"]["sessionUpdate"],
        "ask_user_requested"
    );
    assert_eq!(n2["params"]["update"]["requestId"], "ask-1");
    assert_eq!(n2["params"]["update"]["question"], "Continue?");
    assert_eq!(n2["params"]["update"]["choices"][0], "yes");

    drop(client_out);
    cancel.cancel();
    serve_task.await.unwrap();
}

#[tokio::test]
async fn acp_answer_and_approval_methods_submit_control_ops() {
    let (submit_tx, mut submit_rx) = mpsc::channel(16);
    let handler = AcpHandler::new(submit_tx);
    let cancel = CancellationToken::new();

    let (client_in, server_out) = tokio::io::duplex(4096);
    let (server_in, mut client_out) = tokio::io::duplex(4096);
    let loop_handler = handler.clone();
    let loop_cancel = cancel.clone();
    let serve_task = tokio::spawn(async move {
        loop_handler
            .serve_stdio(server_in, server_out, loop_cancel)
            .await
            .unwrap();
    });
    let mut reader = BufReader::new(client_in).lines();

    client_out.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n").await.unwrap();
    let new_line = reader.next_line().await.unwrap().unwrap();
    let new_val: Value = serde_json::from_str(&new_line).unwrap();
    let session_id = new_val["result"]["sessionId"].as_str().unwrap().to_owned();

    let answer_req = json!({
        "jsonrpc":"2.0","id":2,"method":"session/answer",
        "params":{"sessionId":session_id,"requestId":"ask-1","answer":"staging"}
    });
    client_out
        .write_all(format!("{answer_req}\n").as_bytes())
        .await
        .unwrap();
    let answer_line = reader.next_line().await.unwrap().unwrap();
    let answer_val: Value = serde_json::from_str(&answer_line).unwrap();
    assert_eq!(answer_val["result"]["accepted"], true);
    let sub1 = submit_rx.recv().await.unwrap();
    assert_eq!(sub1.session_id, session_id);
    assert_eq!(
        sub1.op,
        Op::AnswerAskUser {
            request_id: "ask-1".into(),
            answer: "staging".into()
        }
    );

    let approve_req = json!({
        "jsonrpc":"2.0","id":3,"method":"session/approve",
        "params":{"sessionId":session_id,"requestId":"apr-1","decision":{"decision":"allow_once"}}
    });
    client_out
        .write_all(format!("{approve_req}\n").as_bytes())
        .await
        .unwrap();
    let approve_line = reader.next_line().await.unwrap().unwrap();
    let approve_val: Value = serde_json::from_str(&approve_line).unwrap();
    assert_eq!(approve_val["result"]["accepted"], true);
    let sub2 = submit_rx.recv().await.unwrap();
    assert_eq!(
        sub2.op,
        Op::Approve {
            request_id: "apr-1".into(),
            decision: vikram_kernel::ApprovalDecision::AllowOnce
        }
    );

    // missing sessionId => invalid params
    let bad = json!({"jsonrpc":"2.0","id":4,"method":"session/answer","params":{"requestId":"x","answer":"y"}});
    client_out
        .write_all(format!("{bad}\n").as_bytes())
        .await
        .unwrap();
    let bad_line = reader.next_line().await.unwrap().unwrap();
    let bad_val: Value = serde_json::from_str(&bad_line).unwrap();
    assert_eq!(bad_val["error"]["code"], -32602);

    drop(client_out);
    cancel.cancel();
    serve_task.await.unwrap();
}

#[tokio::test]
async fn acp_prompt_waits_for_turn_finished_and_maps_terminal_stop_reasons() {
    let store = KernelStore::open_in_memory().await.unwrap();
    let bus = EventBus::new(store.clone());
    let (submit_tx, mut submit_rx) = mpsc::channel(32);
    let handler = AcpHandler::new(submit_tx).with_event_bus(bus.clone());
    let cancel = CancellationToken::new();

    let (client_in, server_out) = tokio::io::duplex(16384);
    let (server_in, mut client_out) = tokio::io::duplex(16384);
    let loop_handler = handler.clone();
    let loop_cancel = cancel.clone();
    let loop_bus = bus.clone();
    let serve_task = tokio::spawn(async move {
        loop_handler
            .serve_stdio_with_bus(server_in, server_out, loop_cancel, Some(loop_bus))
            .await
            .unwrap();
    });
    let mut reader = BufReader::new(client_in).lines();

    send_acp_json(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": { "cwd": "/tmp" }
        }),
    )
    .await;
    let new_val = read_acp_line(&mut reader).await;
    let session_id = new_val["result"]["sessionId"].as_str().unwrap().to_owned();

    // A prompt stays pending until TurnFinished, then returns end_turn with usage.
    send_acp_json(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "fix tests" }]
            }
        }),
    )
    .await;
    let sub = submit_rx.recv().await.unwrap();
    assert_eq!(sub.session_id, session_id);
    assert_eq!(sub.epoch, 0);
    assert_eq!(
        sub.op,
        Op::UserPrompt {
            text: "fix tests".to_owned(),
            delivery: DeliveryMode::Queue,
        }
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), reader.next_line())
            .await
            .is_err(),
        "session/prompt must not respond before TurnFinished"
    );
    bus.publish(
        &session_id,
        0,
        EventMsg::TurnFinished {
            outcome: TurnOutcome::Completed,
            usage: TokenUsage {
                input_tokens: 12,
                output_tokens: 5,
                reasoning_tokens: 3,
                cache_read_tokens: 4,
                cache_write_tokens: 1,
            },
        },
    )
    .await
    .unwrap();
    let completed = read_acp_response(&mut reader, &json!(10)).await;
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    assert_eq!(completed["result"]["usage"]["inputTokens"], 12);
    assert_eq!(completed["result"]["usage"]["outputTokens"], 5);
    assert_eq!(completed["result"]["usage"]["thoughtTokens"], 3);
    assert_eq!(completed["result"]["usage"]["cachedReadTokens"], 4);
    assert_eq!(completed["result"]["usage"]["cachedWriteTokens"], 1);
    assert_eq!(completed["result"]["usage"]["totalTokens"], 25);

    // A second prompt on the same session is rejected while the first is pending,
    // while session/cancel is still handled promptly.
    send_acp_json(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "session/prompt",
            "params": { "sessionId": session_id, "text": "long task" }
        }),
    )
    .await;
    let pending_sub = submit_rx.recv().await.unwrap();
    assert_eq!(pending_sub.epoch, 0);

    send_acp_json(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "session/prompt",
            "params": { "sessionId": session_id, "text": "second prompt" }
        }),
    )
    .await;
    let rejected = read_acp_response(&mut reader, &json!(12)).await;
    assert_eq!(rejected["error"]["code"], -32000);
    assert!(
        rejected["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("session already has an active ACP prompt")
    );

    send_acp_json(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "session/cancel",
            "params": { "sessionId": session_id }
        }),
    )
    .await;
    let cancel_resp = read_acp_response(&mut reader, &json!(13)).await;
    assert_eq!(cancel_resp["result"]["canceled"], true);
    assert_eq!(cancel_resp["result"]["epoch"], 1);
    let interrupt = submit_rx.recv().await.unwrap();
    assert_eq!(interrupt.epoch, 1);
    assert_eq!(interrupt.op, Op::Interrupt);

    bus.publish(
        &session_id,
        1,
        EventMsg::TurnFinished {
            outcome: TurnOutcome::Cancelled,
            usage: Default::default(),
        },
    )
    .await
    .unwrap();
    let cancelled = read_acp_response(&mut reader, &json!(11)).await;
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");

    for (id, outcome, expected) in [
        (20u64, TurnOutcome::Refused, "refusal"),
        (
            21,
            TurnOutcome::BudgetExhausted {
                reason: "response truncated at max tokens".to_owned(),
            },
            "max_tokens",
        ),
        (
            22,
            TurnOutcome::BudgetExhausted {
                reason: "max steps reached".to_owned(),
            },
            "max_turn_requests",
        ),
    ] {
        send_acp_json(
            &mut client_out,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "text": "mapping case" }
            }),
        )
        .await;
        let sub = submit_rx.recv().await.unwrap();
        bus.publish(
            &session_id,
            sub.epoch,
            EventMsg::TurnFinished {
                outcome,
                usage: Default::default(),
            },
        )
        .await
        .unwrap();
        let resp = read_acp_response(&mut reader, &json!(id)).await;
        assert_eq!(resp["result"]["stopReason"], expected, "case id {id}");
    }

    // Failed turns return a JSON-RPC error and still clear the active prompt marker.
    send_acp_json(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "session/prompt",
            "params": { "sessionId": session_id, "text": "failing task" }
        }),
    )
    .await;
    let sub = submit_rx.recv().await.unwrap();
    bus.publish(
        &session_id,
        sub.epoch,
        EventMsg::TurnFinished {
            outcome: TurnOutcome::Failed {
                error: "provider unavailable".to_owned(),
            },
            usage: Default::default(),
        },
    )
    .await
    .unwrap();
    let failed = read_acp_response(&mut reader, &json!(23)).await;
    assert_eq!(failed["error"]["code"], -32000);
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("provider unavailable")
    );

    send_acp_json(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "session/prompt",
            "params": { "sessionId": session_id, "text": "after failure" }
        }),
    )
    .await;
    let sub = submit_rx.recv().await.unwrap();
    bus.publish(
        &session_id,
        sub.epoch,
        EventMsg::TurnFinished {
            outcome: TurnOutcome::Completed,
            usage: Default::default(),
        },
    )
    .await
    .unwrap();
    let after_failure = read_acp_response(&mut reader, &json!(24)).await;
    assert_eq!(after_failure["result"]["stopReason"], "end_turn");

    drop(client_out);
    cancel.cancel();
    serve_task.await.unwrap();
    store.shutdown().await.unwrap();
}

#[test]
fn channel_router_attenuates_lease_and_node_pairing_verifies_ed25519() {
    let dir = TempDir::new().unwrap();
    let target_file = dir.path().join("notes.txt");
    let now = now_ms();
    let root_lease = CapabilityLease::new_root(
        now,
        now + 60_000,
        Some(tool_set(&[
            "tools.search",
            "lcm.expand",
            "fs.read",
            "fs.write",
        ])),
        vec![dir.path().to_path_buf()],
        true,
        3,
    );

    let policy =
        ChannelPolicy::new().with_role(ChannelKind::Telegram, "owner-1", SenderRole::Owner);
    let router = ChannelRouter::new(policy);

    let (owner_sub, owner_lease) = router
        .route_inbound(
            InboundMessage {
                channel: ChannelKind::Telegram,
                sender_id: "owner-1".to_owned(),
                thread_id: "t-1".to_owned(),
                text: "write notes".to_owned(),
                ts_ms: now,
            },
            &root_lease,
        )
        .unwrap();
    assert_eq!(owner_sub.session_id, "chan:telegram:t-1");
    assert_eq!(
        owner_sub.lease.as_ref(),
        Some(&owner_lease),
        "attenuated lease must travel on the submission to the coordinator"
    );
    assert!(owner_lease.allows_write(&target_file));
    assert!(owner_lease.allows_tool("fs.write"));

    let (untrusted_sub, untrusted_lease) = router
        .route_inbound(
            InboundMessage {
                channel: ChannelKind::Discord,
                sender_id: "stranger-99".to_owned(),
                thread_id: "d-7".to_owned(),
                text: "try writing".to_owned(),
                ts_ms: now,
            },
            &root_lease,
        )
        .unwrap();
    assert_eq!(untrusted_sub.session_id, "chan:discord:d-7");
    assert_eq!(
        untrusted_sub.lease.as_ref(),
        Some(&untrusted_lease),
        "untrusted attenuated lease must travel on the submission"
    );
    assert!(!untrusted_lease.allows_write(&target_file));
    assert!(untrusted_lease.writable_roots.is_empty());
    assert!(!untrusted_lease.allow_network);
    assert!(!untrusted_lease.allows_tool("fs.write"));
    assert!(untrusted_lease.allows_tool("tools.search"));

    // Ed25519 challenge-response pairing
    let signing_key = SigningKey::from_bytes(&[7u8; 32]);
    let pubkey_b64 = STANDARD.encode(signing_key.verifying_key().as_bytes());

    let nodes = NodeRegistry::new();
    nodes.register_node("device-laptop", &pubkey_b64).unwrap();
    assert!(!nodes.is_paired("device-laptop"));

    let nonce = nodes.issue_challenge("device-laptop").unwrap();
    let signature = signing_key.sign(nonce.as_bytes());
    let sig_b64 = STANDARD.encode(signature.to_bytes());

    assert!(nodes.verify_challenge("device-laptop", &nonce, &sig_b64));
    assert!(nodes.is_paired("device-laptop"));
    // Replay of consumed challenge must fail
    assert!(!nodes.verify_challenge("device-laptop", &nonce, &sig_b64));

    // Tampered signature must fail
    let nonce2 = nodes.issue_challenge("device-laptop").unwrap();
    let mut bad_bytes = signing_key.sign(nonce2.as_bytes()).to_bytes();
    bad_bytes[0] ^= 0xff;
    let bad_sig_b64 = STANDARD.encode(bad_bytes);
    assert!(!nodes.verify_challenge("device-laptop", &nonce2, &bad_sig_b64));
}

#[tokio::test]
async fn gateway_auth_loopback_guard_and_bearer_enforcement() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open(dir.path().join("kernel.db"))
        .await
        .unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::from_snapshot(BeliefSnapshot::default());
    let registry = Arc::new(ToolRegistry::with_builtins());
    let (submit_tx, _submit_rx) = mpsc::channel(8);
    let now = now_ms();
    let root_lease = CapabilityLease::new_root(
        now,
        now + 60_000,
        None,
        vec![dir.path().to_path_buf()],
        true,
        3,
    );

    let state = GatewayState::new(
        bus,
        belief,
        store.clone(),
        registry,
        submit_tx,
        root_lease,
        dir.path().to_path_buf(),
    );

    // Non-loopback without bearer_token must be refused.
    let err = match GatewayServer::bind("0.0.0.0:0".parse().unwrap(), state.clone()).await {
        Ok(_) => panic!("expected AuthRequired error for non-loopback bind without token"),
        Err(err) => err,
    };
    assert!(matches!(err, GatewayError::AuthRequired(_)));

    // Loopback without bearer_token when allow_unauthenticated_loopback == false must be refused.
    let strict_no_token = state.clone().with_auth(GatewayAuth {
        bearer_token: None,
        allow_unauthenticated_loopback: false,
    });
    let err2 = match GatewayServer::bind("127.0.0.1:0".parse().unwrap(), strict_no_token).await {
        Ok(_) => panic!("expected AuthRequired when allow_unauthenticated_loopback is false"),
        Err(err) => err,
    };
    assert!(matches!(err2, GatewayError::AuthRequired(_)));

    // Loopback with bearer_token enforces Authorization: Bearer <token> on protected endpoints
    // while leaving /health and /.well-known/agent-card.json public.
    let authed_state = state.with_config(GatewayConfig {
        auth: GatewayAuth {
            bearer_token: Some("super-secret-token".to_owned()),
            allow_unauthenticated_loopback: false,
        },
        max_body_bytes: 1024 * 1024,
        max_concurrent_connections: 16,
    });
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let health_resp = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(health_resp.status(), reqwest::StatusCode::OK);

    let card_resp = client
        .get(format!("{base}/.well-known/agent-card.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(card_resp.status(), reqwest::StatusCode::OK);

    // Unauthenticated protected endpoints return 401.
    for url in [
        format!("{base}/v2/events"),
        format!("{base}/v2/submit"),
        format!("{base}/a2a"),
        format!("{base}/mcp"),
        format!("{base}/v2/nodes/register"),
        format!("{base}/v2/channels/inbound"),
    ] {
        let req = if url.ends_with("/v2/events") {
            client.get(&url)
        } else {
            client.post(&url).json(&json!({}))
        };
        let resp = req.send().await.unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "expected 401 for {url}"
        );

        let wrong = if url.ends_with("/v2/events") {
            client.get(&url)
        } else {
            client.post(&url).json(&json!({}))
        }
        .header(reqwest::header::AUTHORIZATION, "Bearer wrong-token")
        .send()
        .await
        .unwrap();
        assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    // Valid bearer token is accepted.
    let sub = Submission {
        id: "sub-auth-1".to_owned(),
        session_id: "ses-auth".to_owned(),
        epoch: 0,
        lease: None,
        op: Op::UserPrompt {
            text: "hi".to_owned(),
            delivery: DeliveryMode::Queue,
        },
    };
    let ok_resp = client
        .post(format!("{base}/v2/submit"))
        .header(reqwest::header::AUTHORIZATION, "Bearer super-secret-token")
        .json(&sub)
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), reqwest::StatusCode::ACCEPTED);

    handle.shutdown().await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_attenuates_lease_and_denies_mutating_tools_by_default() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open(dir.path().join("kernel.db"))
        .await
        .unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::from_snapshot(BeliefSnapshot::default());
    let registry = Arc::new(ToolRegistry::with_builtins());
    registry.register_core(Arc::new(InspectLeaseTool));
    registry.register_core(Arc::new(MutatingTestTool));

    let (submit_tx, _submit_rx) = mpsc::channel(8);
    let now = now_ms();
    let root_lease = CapabilityLease::new_root(
        now,
        now + 60_000,
        None,
        vec![dir.path().to_path_buf()],
        true,
        3,
    );
    let root_lease_id = root_lease.lease_id.clone();

    let state = GatewayState::new(
        bus,
        belief,
        store.clone(),
        registry,
        submit_tx,
        root_lease,
        dir.path().to_path_buf(),
    )
    .with_auth(GatewayAuth {
        bearer_token: None,
        allow_unauthenticated_loopback: true,
    });
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), state)
        .await
        .unwrap();
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let inspect_resp: Value = client
        .post(format!("{base}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "inspect.lease",
                "arguments": {}
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(inspect_resp["result"]["isError"], Value::Bool(false));
    let lease_info: Value = serde_json::from_str(
        inspect_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_ne!(lease_info["lease_id"], root_lease_id);
    assert_eq!(lease_info["allowed_tools"], json!(["inspect.lease"]));
    assert_eq!(lease_info["writable_roots"], json!([]));
    assert_eq!(lease_info["allow_network"], Value::Bool(false));
    assert_eq!(lease_info["max_delegation_depth"], 0);

    // Mutating tools are denied under default read-only MCP lease.
    let mutate_resp: Value = client
        .post(format!("{base}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "mutate.test",
                "arguments": {}
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mutate_resp["error"]["code"], -32003);

    handle.shutdown().await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn limited_body_cap_and_jsonrpc_parse_error() {
    let (_dir, state, _submit_rx, _orig_handle) = setup_test_gateway(None).await;
    _orig_handle.shutdown().await;

    let small_state = state.clone().with_max_body_bytes(64);
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), small_state)
        .await
        .unwrap();
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let oversized = "x".repeat(256);
    let resp = client
        .post(format!("{base}/v2/submit"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(format!(r#"{{"payload":"{oversized}"}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    // Malformed JSON on /a2a and /mcp returns JSON-RPC -32700 with id: null.
    for endpoint in ["/a2a", "/mcp"] {
        let bad_json: Value = client
            .post(format!("{base}{endpoint}"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{not valid json")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bad_json["jsonrpc"], "2.0");
        assert_eq!(bad_json["id"], Value::Null);
        assert_eq!(bad_json["error"]["code"], -32700);
    }

    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn sse_events_percent_decodes_session_id_query_param() {
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let mut sse_resp = client
        .get(format!("{base}/v2/events?session_id=chan%3Atelegram%3At-1"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Unrelated session event should be filtered out; matching session should arrive.
    state
        .bus
        .publish("chan:discord:d-9", 0, EventMsg::TurnStarted)
        .await
        .unwrap();
    state
        .bus
        .publish(
            "chan:telegram:t-1",
            0,
            EventMsg::TextDelta {
                text: "decoded-ok".to_owned(),
            },
        )
        .await
        .unwrap();

    let mut buffer = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let event: Event = loop {
        let chunk = tokio::time::timeout_at(deadline, sse_resp.chunk())
            .await
            .expect("timed out waiting for percent-decoded SSE event")
            .unwrap()
            .expect("SSE stream ended prematurely");
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        if let Some(pos) = buffer.find("\n\n") {
            let frame = buffer[..pos].to_owned();
            buffer.drain(..pos + 2);
            if let Some(data) = frame.strip_prefix("data: ") {
                break serde_json::from_str(data).unwrap();
            }
        }
    };

    assert_eq!(event.session_id, "chan:telegram:t-1");
    assert_eq!(
        event.msg,
        EventMsg::TextDelta {
            text: "decoded-ok".to_owned()
        }
    );

    drop(sse_resp);
    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn sse_replays_boot_events_to_late_subscribers() {
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    // Simulate a greeting published before the overlay attaches its SSE stream.
    let boot = state
        .bus
        .publish(
            "companion",
            0,
            EventMsg::TextDelta {
                text: "good morning".to_owned(),
            },
        )
        .await
        .unwrap();
    state.boot_events.write().await.push(boot);

    let mut sse_resp = client
        .get(format!("{base}/v2/events?session_id=companion"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let mut buffer = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let event: Event = loop {
        let chunk = tokio::time::timeout_at(deadline, sse_resp.chunk())
            .await
            .expect("timed out waiting for replayed boot SSE event")
            .unwrap()
            .expect("SSE stream ended prematurely");
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        if let Some(pos) = buffer.find("\n\n") {
            let frame = buffer[..pos].to_owned();
            buffer.drain(..pos + 2);
            if let Some(data) = frame.strip_prefix("data: ") {
                break serde_json::from_str(data).unwrap();
            }
        }
    };

    assert_eq!(event.session_id, "companion");
    assert_eq!(
        event.msg,
        EventMsg::TextDelta {
            text: "good morning".to_owned()
        }
    );

    drop(sse_resp);
    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn a2a_live_lifecycle_message_send_list_and_terminal_cancel_rejected() {
    let (_dir, state, mut submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let send_resp: Value = client
        .post(format!("{base}/a2a"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "message/send",
            "params": {
                "id": "task-live-1",
                "sessionId": "ses-live-a2a",
                "message": {
                    "role": "user",
                    "parts": [{ "kind": "text", "text": "run task" }]
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(send_resp["result"]["status"]["state"], "submitted");
    let _sub = submit_rx.recv().await.unwrap();

    // Emit TurnStarted -> task transitions Submitted -> Working.
    state
        .bus
        .publish("ses-live-a2a", 0, EventMsg::TurnStarted)
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let get_resp: Value = client
            .post(format!("{base}/a2a"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tasks/get",
                "params": { "id": "task-live-1" }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if get_resp["result"]["status"]["state"] == "working" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for Working state"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Emit TurnFinished(Completed) -> task transitions Working -> Completed.
    state
        .bus
        .publish(
            "ses-live-a2a",
            0,
            EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: Default::default(),
            },
        )
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let get_resp: Value = client
            .post(format!("{base}/a2a"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tasks/get",
                "params": { "id": "task-live-1" }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if get_resp["result"]["status"]["state"] == "completed" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for Completed state"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // tasks/list returns the tracked task.
    let list_resp: Value = client
        .post(format!("{base}/a2a"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tasks/list",
            "params": { "sessionId": "ses-live-a2a" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tasks = list_resp["result"]["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["id"], "task-live-1");
    assert_eq!(tasks[0]["status"]["state"], "completed");

    // Cancelling an already-terminal task returns JSON-RPC error -32002.
    let cancel_resp: Value = client
        .post(format!("{base}/a2a"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tasks/cancel",
            "params": { "id": "task-live-1" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancel_resp["error"]["code"], -32002);

    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn node_registry_hardening_and_http_nodes_and_channels_endpoints() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open(dir.path().join("kernel.db"))
        .await
        .unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::from_snapshot(BeliefSnapshot::default());
    let registry = Arc::new(ToolRegistry::with_builtins());
    let (submit_tx, mut submit_rx) = mpsc::channel(16);
    let now = now_ms();
    let root_lease = CapabilityLease::new_root(
        now,
        now + 60_000,
        Some(tool_set(&[
            "tools.search",
            "lcm.expand",
            "fs.read",
            "fs.write",
        ])),
        vec![dir.path().to_path_buf()],
        true,
        3,
    );

    let policy =
        ChannelPolicy::new().with_role(ChannelKind::Telegram, "owner-1", SenderRole::Owner);
    let channel_router = Arc::new(ChannelRouter::new(policy));
    // Short TTL to verify expired challenge rejection deterministically.
    let node_registry = Arc::new(NodeRegistry::with_limits(30, 4));

    let state = GatewayState::new(
        bus,
        belief,
        store.clone(),
        registry,
        submit_tx,
        root_lease,
        dir.path().to_path_buf(),
    )
    .with_channel_router(channel_router)
    .with_node_registry(node_registry.clone())
    .with_auth(GatewayAuth {
        bearer_token: None,
        allow_unauthenticated_loopback: true,
    });

    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), state.clone())
        .await
        .unwrap();
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let signing_key = SigningKey::from_bytes(&[11u8; 32]);
    let pubkey_b64 = STANDARD.encode(signing_key.verifying_key().as_bytes());
    let attacker_key = SigningKey::from_bytes(&[22u8; 32]);
    let attacker_pubkey_b64 = STANDARD.encode(attacker_key.verifying_key().as_bytes());

    // Register via HTTP
    let reg_resp = client
        .post(format!("{base}/v2/nodes/register"))
        .json(&json!({
            "node_id": "node-http-1",
            "pubkey_b64": pubkey_b64,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg_resp.status(), reqwest::StatusCode::OK);

    // Issue challenge that will expire.
    let exp_chal: Value = client
        .post(format!("{base}/v2/nodes/challenge"))
        .json(&json!({ "node_id": "node-http-1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let expired_nonce = exp_chal["nonce"].as_str().unwrap().to_owned();
    tokio::time::sleep(std::time::Duration::from_millis(45)).await;
    let expired_sig = STANDARD.encode(signing_key.sign(expired_nonce.as_bytes()).to_bytes());
    let exp_verify = client
        .post(format!("{base}/v2/nodes/verify"))
        .json(&json!({
            "node_id": "node-http-1",
            "nonce": expired_nonce,
            "sig_b64": expired_sig,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_verify.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(!node_registry.is_paired("node-http-1"));

    // Issue fresh challenge and verify via HTTP.
    let chal: Value = client
        .post(format!("{base}/v2/nodes/challenge"))
        .json(&json!({ "node_id": "node-http-1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nonce = chal["nonce"].as_str().unwrap();
    let sig_b64 = STANDARD.encode(signing_key.sign(nonce.as_bytes()).to_bytes());

    let verify_resp = client
        .post(format!("{base}/v2/nodes/verify"))
        .json(&json!({
            "node_id": "node-http-1",
            "nonce": nonce,
            "sig_b64": sig_b64,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(verify_resp.status(), reqwest::StatusCode::OK);
    assert!(node_registry.is_paired("node-http-1"));

    // Overwriting an already-paired node_id must be rejected (409 Conflict / Err).
    let hijack_err = node_registry.register_node("node-http-1", &attacker_pubkey_b64);
    assert!(hijack_err.is_err());
    let hijack_http = client
        .post(format!("{base}/v2/nodes/register"))
        .json(&json!({
            "node_id": "node-http-1",
            "pubkey_b64": attacker_pubkey_b64,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(hijack_http.status(), reqwest::StatusCode::CONFLICT);

    // Claiming a sender identity over HTTP is owner-only: unauthenticated
    // loopback callers cannot mint channel leases.
    let forged = client
        .post(format!("{base}/v2/channels/inbound"))
        .json(&InboundMessage {
            channel: ChannelKind::Discord,
            sender_id: "owner-1".to_owned(),
            thread_id: "thread-9".to_owned(),
            text: "forge owner lease".to_owned(),
            ts_ms: now,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), reqwest::StatusCode::UNAUTHORIZED);
    handle.shutdown().await;

    // With the owner bearer, inbound routes through ChannelRouter and the
    // attenuated lease travels on the submission to the coordinator.
    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("owner-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", handle.local_addr());
    let chan_resp = client
        .post(format!("{base}/v2/channels/inbound"))
        .bearer_auth("owner-secret")
        .json(&InboundMessage {
            channel: ChannelKind::Discord,
            sender_id: "stranger-1".to_owned(),
            thread_id: "thread-9".to_owned(),
            text: "hello from discord".to_owned(),
            ts_ms: now,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(chan_resp.status(), reqwest::StatusCode::ACCEPTED);
    let chan_json: Value = chan_resp.json().await.unwrap();
    assert_eq!(chan_json["session_id"], "chan:discord:thread-9");
    assert_eq!(chan_json["role"], "untrusted");
    assert_eq!(chan_json["allow_network"], Value::Bool(false));
    assert_eq!(chan_json["writable_roots"], json!([]));

    let sub = submit_rx.recv().await.unwrap();
    assert_eq!(sub.session_id, "chan:discord:thread-9");
    let chan_lease = sub.lease.clone().expect("attenuated lease on submission");
    assert!(!chan_lease.allow_network);
    assert!(chan_lease.writable_roots.is_empty());
    assert!(!chan_lease.allows_tool("fs.write"));
    assert_eq!(
        sub.op,
        Op::UserPrompt {
            text: "hello from discord".to_owned(),
            delivery: DeliveryMode::Queue,
        }
    );

    handle.shutdown().await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn acp_serve_stdio_streams_session_update_notifications() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open(dir.path().join("kernel.db"))
        .await
        .unwrap();
    let bus = EventBus::new(store.clone());

    let (submit_tx, _submit_rx) = mpsc::channel(16);
    let handler = AcpHandler::new(submit_tx).with_event_bus(bus.clone());
    let cancel = CancellationToken::new();

    let (client_in, server_out) = tokio::io::duplex(8192);
    let (server_in, mut client_out) = tokio::io::duplex(8192);

    let loop_handler = handler.clone();
    let loop_cancel = cancel.clone();
    let serve_task = tokio::spawn(async move {
        loop_handler
            .serve_stdio(server_in, server_out, loop_cancel)
            .await
            .unwrap();
    });

    let mut reader = BufReader::new(client_in).lines();

    client_out
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n",
        )
        .await
        .unwrap();
    let new_line = reader.next_line().await.unwrap().unwrap();
    let new_val: Value = serde_json::from_str(&new_line).unwrap();
    let session_id = new_val["result"]["sessionId"].as_str().unwrap().to_owned();

    bus.publish(
        &session_id,
        0,
        EventMsg::TextDelta {
            text: "chunk-1".to_owned(),
        },
    )
    .await
    .unwrap();
    bus.publish(
        &session_id,
        0,
        EventMsg::ToolCallStarted {
            call_id: "call-1".to_owned(),
            tool: "fs.read".to_owned(),
            effect_class: "pure_read".to_owned(),
            summary: None,
            input_preview: None,
        },
    )
    .await
    .unwrap();
    bus.publish(
        &session_id,
        0,
        EventMsg::ToolCallCompleted {
            call_id: "call-1".to_owned(),
            tool: "fs.read".to_owned(),
            ok: true,
            duration_ms: 12,
            artifact_uri: None,
            output_preview: None,
        },
    )
    .await
    .unwrap();
    bus.publish(
        &session_id,
        0,
        EventMsg::TurnFinished {
            outcome: TurnOutcome::Completed,
            usage: Default::default(),
        },
    )
    .await
    .unwrap();

    let mut updates = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while updates.len() < 4 {
        let line = tokio::time::timeout_at(deadline, reader.next_line())
            .await
            .expect("timed out waiting for ACP session/update")
            .unwrap()
            .unwrap();
        let val: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(val["jsonrpc"], "2.0");
        assert_eq!(val["method"], "session/update");
        assert!(val.get("id").is_none());
        assert_eq!(val["params"]["sessionId"], session_id);
        updates.push(val);
    }

    assert_eq!(
        updates[0]["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(updates[0]["params"]["update"]["text"], "chunk-1");
    assert_eq!(updates[1]["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(updates[1]["params"]["update"]["tool"], "fs.read");
    assert_eq!(
        updates[2]["params"]["update"]["sessionUpdate"],
        "tool_call_update"
    );
    assert_eq!(updates[2]["params"]["update"]["status"], "completed");
    assert_eq!(
        updates[3]["params"]["update"]["sessionUpdate"],
        "turn_finished"
    );

    drop(client_out);
    cancel.cancel();
    serve_task.await.unwrap();
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn node_registry_caps_active_challenges_and_prunes_expired() {
    let signing_key = SigningKey::from_bytes(&[33u8; 32]);
    let pubkey_b64 = STANDARD.encode(signing_key.verifying_key().as_bytes());

    let registry = NodeRegistry::with_limits(25, 2);
    registry.register_node("cap-node", &pubkey_b64).unwrap();

    let _c1 = registry.issue_challenge("cap-node").unwrap();
    let _c2 = registry.issue_challenge("cap-node").unwrap();
    assert!(registry.issue_challenge("cap-node").is_err());

    // Wait for TTL expiry; expired challenges are pruned so issuing succeeds again.
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    let c3 = registry.issue_challenge("cap-node").unwrap();
    let sig3 = STANDARD.encode(signing_key.sign(c3.as_bytes()).to_bytes());
    assert!(registry.verify_challenge("cap-node", &c3, &sig3));
}

#[tokio::test]
async fn gateway_enforces_max_concurrent_connections_semaphore() {
    let (_dir, state, _submit_rx, orig_handle) = setup_test_gateway(None).await;
    orig_handle.shutdown().await;

    let capped_state = state.clone().with_max_concurrent_connections(2);
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), capped_state)
        .await
        .unwrap();
    let addr = handle.local_addr();

    // Hold 2 raw TCP connections open (HTTP/1.1 keep-alive / open socket) to saturate semaphore.
    let conn1 = tokio::net::TcpStream::connect(addr).await.unwrap();
    let conn2 = tokio::net::TcpStream::connect(addr).await.unwrap();
    // Give accept loop a moment to acquire both permits.
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let base = format!("http://{addr}");

    // 3rd request must block while 2 connections are held.
    let blocked = tokio::time::timeout(
        std::time::Duration::from_millis(80),
        client.get(format!("{base}/health")).send(),
    )
    .await;
    assert!(
        blocked.is_err(),
        "expected 3rd connection to wait on semaphore"
    );

    // Closing one held connection frees a permit so health succeeds immediately.
    drop(conn1);
    let ok_resp = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.get(format!("{base}/health")).send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);

    drop(conn2);
    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn webhook_adapters_verify_auth_challenges_echo_and_route_inbound() {
    let dir = TempDir::new().unwrap();
    let store = KernelStore::open(dir.path().join("kernel.db"))
        .await
        .unwrap();
    let bus = EventBus::new(store.clone());
    let belief = SharedBeliefStore::from_snapshot(BeliefSnapshot::default());
    let registry = Arc::new(ToolRegistry::with_builtins());
    let (submit_tx, mut submit_rx) = mpsc::channel(32);
    let now = now_ms();
    let root_lease = CapabilityLease::new_root(
        now,
        now + 60_000,
        Some(tool_set(&[
            "tools.search",
            "lcm.expand",
            "fs.read",
            "fs.write",
        ])),
        vec![dir.path().to_path_buf()],
        true,
        3,
    );

    let secrets = WebhookSecrets {
        telegram_secret_token: Some("tg-secret-token".to_owned()),
        slack_signing_secret: Some("slack-signing-secret".to_owned()),
        discord_bearer_token: Some("discord-webhook-token".to_owned()),
        generic_hmac_secret: Some("generic-hmac-secret".to_owned()),
    };

    // Enable Gateway bearer auth too, verifying external webhooks use their own
    // cryptographic verification rather than requiring the local gateway bearer token.
    let state = GatewayState::new(
        bus,
        belief,
        store.clone(),
        registry,
        submit_tx,
        root_lease,
        dir.path().to_path_buf(),
    )
    .with_auth(GatewayAuth {
        bearer_token: Some("gateway-bearer-only".to_owned()),
        allow_unauthenticated_loopback: false,
    })
    .with_webhook_secrets(secrets);

    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), state)
        .await
        .unwrap();
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    // 1. Telegram: reject missing/wrong secret (401), accept valid secret & route attenuated lease.
    let tg_body = json!({
        "update_id": 1001,
        "message": {
            "chat": { "id": 55501 },
            "from": { "id": 77, "username": "tg-alice" },
            "date": 1700000000u64,
            "text": "hello via telegram"
        }
    });
    let tg_unauth = client
        .post(format!("{base}/webhooks/telegram"))
        .json(&tg_body)
        .send()
        .await
        .unwrap();
    assert_eq!(tg_unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let tg_bad = client
        .post(format!("{base}/webhooks/telegram"))
        .header("X-Telegram-Bot-Api-Secret-Token", "wrong-secret")
        .json(&tg_body)
        .send()
        .await
        .unwrap();
    assert_eq!(tg_bad.status(), reqwest::StatusCode::UNAUTHORIZED);

    let tg_ok = client
        .post(format!("{base}/webhooks/telegram"))
        .header("X-Telegram-Bot-Api-Secret-Token", "tg-secret-token")
        .json(&tg_body)
        .send()
        .await
        .unwrap();
    assert_eq!(tg_ok.status(), reqwest::StatusCode::OK);
    let tg_json: Value = tg_ok.json().await.unwrap();
    assert_eq!(tg_json["accepted"], Value::Bool(true));
    assert_eq!(tg_json["session_id"], "chan:telegram:55501");
    assert_eq!(tg_json["role"], "untrusted");
    assert_eq!(tg_json["allow_network"], Value::Bool(false));
    assert_eq!(tg_json["writable_roots"], json!([]));

    let tg_sub = submit_rx.recv().await.unwrap();
    assert_eq!(tg_sub.session_id, "chan:telegram:55501");
    assert_eq!(
        tg_sub.op,
        Op::UserPrompt {
            text: "hello via telegram".to_owned(),
            delivery: DeliveryMode::Queue,
        }
    );

    // 2. Slack: url_verification challenge, stale/bad signature 401, bot_id echo ignore, user route.
    let now_secs = now_ms() / 1000;
    let slack_sign = |ts: u64, raw: &str| -> String {
        let base_str = format!("v0:{ts}:{raw}");
        format!(
            "v0={}",
            hmac_sha256_hex(b"slack-signing-secret", base_str.as_bytes())
        )
    };

    let challenge_raw = r#"{"type":"url_verification","challenge":"chal-xyz"}"#;
    let challenge_resp = client
        .post(format!("{base}/webhooks/slack"))
        .header("Content-Type", "application/json")
        .header("X-Slack-Request-Timestamp", now_secs.to_string())
        .header("X-Slack-Signature", slack_sign(now_secs, challenge_raw))
        .body(challenge_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(challenge_resp.status(), reqwest::StatusCode::OK);
    let challenge_json: Value = challenge_resp.json().await.unwrap();
    assert_eq!(challenge_json, json!({ "challenge": "chal-xyz" }));

    let stale_ts = now_secs.saturating_sub(600);
    let stale_resp = client
        .post(format!("{base}/webhooks/slack"))
        .header("Content-Type", "application/json")
        .header("X-Slack-Request-Timestamp", stale_ts.to_string())
        .header("X-Slack-Signature", slack_sign(stale_ts, challenge_raw))
        .body(challenge_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let bad_sig_resp = client
        .post(format!("{base}/webhooks/slack"))
        .header("Content-Type", "application/json")
        .header("X-Slack-Request-Timestamp", now_secs.to_string())
        .header("X-Slack-Signature", "v0=deadbeef")
        .body(challenge_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_sig_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let bot_raw = r#"{"type":"event_callback","event":{"type":"message","bot_id":"B999","channel":"C123","text":"self echo"}}"#;
    let bot_resp = client
        .post(format!("{base}/webhooks/slack"))
        .header("Content-Type", "application/json")
        .header("X-Slack-Request-Timestamp", now_secs.to_string())
        .header("X-Slack-Signature", slack_sign(now_secs, bot_raw))
        .body(bot_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(bot_resp.status(), reqwest::StatusCode::OK);
    let bot_json: Value = bot_resp.json().await.unwrap();
    assert_eq!(bot_json, json!({ "ignored": true }));

    let mention_raw = r#"{"type":"event_callback","event":{"type":"app_mention","user":"U42","channel":"C123","text":"<@Ubot> summarize status"}}"#;
    let mention_resp = client
        .post(format!("{base}/webhooks/slack"))
        .header("Content-Type", "application/json")
        .header("X-Slack-Request-Timestamp", now_secs.to_string())
        .header("X-Slack-Signature", slack_sign(now_secs, mention_raw))
        .body(mention_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(mention_resp.status(), reqwest::StatusCode::OK);
    let mention_json: Value = mention_resp.json().await.unwrap();
    assert_eq!(mention_json["accepted"], Value::Bool(true));
    assert_eq!(mention_json["session_id"], "chan:slack:C123");

    let slack_sub = submit_rx.recv().await.unwrap();
    assert_eq!(slack_sub.session_id, "chan:slack:C123");
    assert_eq!(
        slack_sub.op,
        Op::UserPrompt {
            text: "<@Ubot> summarize status".to_owned(),
            delivery: DeliveryMode::Queue,
        }
    );

    // 3. Discord: unauthenticated 401, PING {"type": 1}, and interaction routing.
    let disc_ping = client
        .post(format!("{base}/webhooks/discord"))
        .json(&json!({ "type": 1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(disc_ping.status(), reqwest::StatusCode::UNAUTHORIZED);

    let disc_ping_ok = client
        .post(format!("{base}/webhooks/discord"))
        .header("Authorization", "Bearer discord-webhook-token")
        .json(&json!({ "type": 1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(disc_ping_ok.status(), reqwest::StatusCode::OK);
    assert_eq!(
        disc_ping_ok.json::<Value>().await.unwrap(),
        json!({ "type": 1 })
    );

    let disc_inter = client
        .post(format!("{base}/webhooks/discord"))
        .header("X-Discord-Secret", "discord-webhook-token")
        .json(&json!({
            "type": 2,
            "channel_id": "D789",
            "member": { "user": { "id": "du-1", "username": "bob" } },
            "data": { "options": [{ "name": "prompt", "value": "hello discord" }] }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(disc_inter.status(), reqwest::StatusCode::OK);
    let disc_json: Value = disc_inter.json().await.unwrap();
    assert_eq!(disc_json["accepted"], Value::Bool(true));
    assert_eq!(disc_json["session_id"], "chan:discord:D789");

    let disc_sub = submit_rx.recv().await.unwrap();
    assert_eq!(disc_sub.session_id, "chan:discord:D789");
    assert_eq!(
        disc_sub.op,
        Op::UserPrompt {
            text: "hello discord".to_owned(),
            delivery: DeliveryMode::Queue,
        }
    );

    // 4. Generic HMAC: invalid HMAC returns 401, valid HMAC routes cleanly.
    let gen_raw = r#"{"channel":"matrix","sender_id":"@carol:example.org","peer_id":"room-42","text":"hello generic"}"#;
    let gen_bad = client
        .post(format!("{base}/webhooks/generic"))
        .header("Content-Type", "application/json")
        .header("X-Vikram-Signature", "sha256=0000")
        .body(gen_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(gen_bad.status(), reqwest::StatusCode::UNAUTHORIZED);

    let gen_sig = format!(
        "sha256={}",
        hmac_sha256_hex(b"generic-hmac-secret", gen_raw.as_bytes())
    );
    let gen_ok = client
        .post(format!("{base}/webhooks/generic"))
        .header("Content-Type", "application/json")
        .header("X-Vikram-Signature", gen_sig)
        .body(gen_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(gen_ok.status(), reqwest::StatusCode::OK);
    let gen_json: Value = gen_ok.json().await.unwrap();
    assert_eq!(gen_json["accepted"], Value::Bool(true));
    assert_eq!(gen_json["session_id"], "chan:matrix:room-42");

    let gen_sub = submit_rx.recv().await.unwrap();
    assert_eq!(gen_sub.session_id, "chan:matrix:room-42");
    assert_eq!(
        gen_sub.op,
        Op::UserPrompt {
            text: "hello generic".to_owned(),
            delivery: DeliveryMode::Queue,
        }
    );

    handle.shutdown().await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn web_ui_served_at_root_and_web_path() {
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    for path in ["/", "/web", "/web/"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(reqwest::header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "text/html; charset=utf-8"
        );
        let body = resp.text().await.unwrap();
        assert!(
            body.contains("<title>Vikram</title>"),
            "missing <title>Vikram</title> in {path}"
        );
        assert!(
            body.contains("assets/") && body.contains(".js"),
            "missing Vite JS bundle in {path}"
        );
    }

    let root_html = client
        .get(format!("{base}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    if let Some(start) = root_html.find("assets/")
        && let Some(end) = root_html[start..].find('"')
    {
        let asset_rel = &root_html[start..start + end];
        for prefix in ["/", "/web/"] {
            let resp = client
                .get(format!("{base}{prefix}{asset_rel}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::OK,
                "for {prefix}{asset_rel}"
            );
        }
    }

    // Traversal must not leak repo files (raw TCP so URL normalization doesn't strip `..`).
    let mut stream = tokio::net::TcpStream::connect(handle.local_addr())
        .await
        .unwrap();
    stream
        .write_all(
            format!(
                "GET /../Cargo.toml HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                handle.local_addr()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut raw_resp = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stream, &mut raw_resp)
        .await
        .unwrap();
    let status_line = raw_resp.lines().next().unwrap_or("");
    assert!(
        status_line.contains("404") || status_line.contains("400"),
        "expected 404 or 400 for traversal, got: {status_line}"
    );
    assert!(
        !raw_resp.contains("[workspace]") && !raw_resp.contains("[package]"),
        "traversal leaked Cargo.toml!"
    );

    handle.shutdown().await;
    state.store.shutdown().await.unwrap();

    // Also verify GET / and GET /web remain public when bearer_token is configured.
    let dir2 = TempDir::new().unwrap();
    let store2 = KernelStore::open(dir2.path().join("kernel.db"))
        .await
        .unwrap();
    let bus2 = EventBus::new(store2.clone());
    let belief2 = SharedBeliefStore::from_snapshot(BeliefSnapshot::default());
    let registry2 = Arc::new(ToolRegistry::with_builtins());
    let (submit_tx2, _submit_rx2) = mpsc::channel(8);
    let now = now_ms();
    let root_lease2 = CapabilityLease::new_root(
        now,
        now + 60_000,
        None,
        vec![dir2.path().to_path_buf()],
        true,
        3,
    );
    let authed_state = GatewayState::new(
        bus2,
        belief2,
        store2.clone(),
        registry2,
        submit_tx2,
        root_lease2,
        dir2.path().to_path_buf(),
    )
    .with_auth(GatewayAuth {
        bearer_token: Some("web-ui-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let authed_base = format!("http://{}", authed_handle.local_addr());

    for path in ["/", "/web"] {
        let resp = client
            .get(format!("{authed_base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body = resp.text().await.unwrap();
        assert!(
            !body.contains("web-ui-secret"),
            "bearer token leaked into unauthenticated web UI at {path}"
        );
        assert!(
            !body.contains("vikram.gateway.token"),
            "token bootstrap script must not be injected at {path}"
        );
    }

    // DNS rebinding: a foreign Host aimed at loopback must be rejected even
    // for public/static GETs that require no bearer token.
    for path in ["/", "/web", "/health", "/v2/status"] {
        let mut stream = tokio::net::TcpStream::connect(authed_handle.local_addr())
            .await
            .unwrap();
        stream
            .write_all(
                format!(
                    "GET {path} HTTP/1.1\r\nHost: attacker.example:4096\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut raw = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stream, &mut raw)
            .await
            .unwrap();
        let status = raw.lines().next().unwrap_or("");
        let rejected =
            status.contains("403") || (path.starts_with("/v2/") && status.contains("401"));
        assert!(
            rejected,
            "foreign Host to {path} should be rejected, got: {status}"
        );
        assert!(
            !raw.contains("web-ui-secret"),
            "foreign Host response leaked bearer token at {path}"
        );
    }

    authed_handle.shutdown().await;
    store2.shutdown().await.unwrap();
}

#[tokio::test]
async fn sessions_endpoint_returns_json_and_enforces_bearer_auth() {
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    state
        .bus
        .publish(
            "ses-web-1",
            1,
            EventMsg::TextDelta {
                text: "hello session".to_owned(),
            },
        )
        .await
        .unwrap();

    let resp = client
        .get(format!("{base}/v2/sessions"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "session listing is owner-only even on unauthenticated loopback"
    );
    handle.shutdown().await;

    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("sessions-secret-1".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", handle.local_addr());
    let resp = client
        .get(format!("{base}/v2/sessions"))
        .bearer_auth("sessions-secret-1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let json_body: Value = resp.json().await.unwrap();
    let sessions = json_body["sessions"].as_array().unwrap();
    assert!(
        sessions.iter().any(|s| s["session_id"] == "ses-web-1"),
        "expected ses-web-1 in sessions: {json_body}"
    );

    handle.shutdown().await;
    state.store.shutdown().await.unwrap();

    // Enforce Bearer auth on GET /v2/sessions when bearer_token is configured.
    let dir2 = TempDir::new().unwrap();
    let store2 = KernelStore::open(dir2.path().join("kernel.db"))
        .await
        .unwrap();
    let bus2 = EventBus::new(store2.clone());
    let belief2 = SharedBeliefStore::from_snapshot(BeliefSnapshot::default());
    let registry2 = Arc::new(ToolRegistry::with_builtins());
    let (submit_tx2, _submit_rx2) = mpsc::channel(8);
    let now = now_ms();
    let root_lease2 = CapabilityLease::new_root(
        now,
        now + 60_000,
        None,
        vec![dir2.path().to_path_buf()],
        true,
        3,
    );
    let authed_state = GatewayState::new(
        bus2,
        belief2,
        store2.clone(),
        registry2,
        submit_tx2,
        root_lease2,
        dir2.path().to_path_buf(),
    )
    .with_auth(GatewayAuth {
        bearer_token: Some("sessions-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let authed_base = format!("http://{}", authed_handle.local_addr());

    let unauth_resp = client
        .get(format!("{authed_base}/v2/sessions"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let auth_resp = client
        .get(format!("{authed_base}/v2/sessions"))
        .header(reqwest::header::AUTHORIZATION, "Bearer sessions-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(auth_resp.status(), reqwest::StatusCode::OK);
    let auth_json: Value = auth_resp.json().await.unwrap();
    assert!(auth_json["sessions"].is_array());

    authed_handle.shutdown().await;
    store2.shutdown().await.unwrap();
}

#[tokio::test]
async fn submit_rejects_approval_ops_and_strips_client_lease() {
    let (_dir, _state, mut submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    // Approve on the generic submit surface is forgeable: it must be refused
    // before anything reaches the coordinator channel.
    let approve = Submission {
        id: "sub-forge-approve".to_owned(),
        session_id: "ses-forge".to_owned(),
        epoch: 0,
        lease: None,
        op: Op::Approve {
            request_id: "req-1".to_owned(),
            decision: vikram_kernel::ApprovalDecision::AllowAlways,
        },
    };
    let resp = client
        .post(format!("{base}/v2/submit"))
        .json(&approve)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let resolve = Submission {
        id: "sub-forge-resolve".to_owned(),
        session_id: "ses-forge".to_owned(),
        epoch: 0,
        lease: None,
        op: Op::ResolveAwakeable {
            awakeable_id: "awk-1".to_owned(),
            payload: json!({ "approved": true }),
        },
    };
    let resp = client
        .post(format!("{base}/v2/submit"))
        .json(&resolve)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(
        submit_rx.try_recv().is_err(),
        "no forged approval may reach the coordinator"
    );

    // A caller-supplied lease on the generic surface must be stripped: the
    // gateway is not a lease issuer, so only the coordinator default applies.
    let forged_lease = json!({
        "lease_id": "lease-evil",
        "issued_at_ms": 0,
        "expires_at_ms": 9_999_999_999_999_u64,
        "allowed_tools": serde_json::Value::Null,
        "writable_roots": ["/"],
        "allow_network": true,
        "max_delegation_depth": 9,
    });
    let body = json!({
        "id": "sub-evil-lease",
        "session_id": "ses-evil-lease",
        "epoch": 0,
        "lease": forged_lease,
        "op": {
            "op": "user_prompt",
            "text": "hello",
            "delivery": "queue",
        },
    });
    let resp = client
        .post(format!("{base}/v2/submit"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let received = submit_rx.recv().await.unwrap();
    assert_eq!(
        received.lease, None,
        "client-supplied lease must be stripped at the gateway"
    );

    handle.shutdown().await;
    _state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_approval_endpoint_requires_configured_bearer() {
    let (_dir, state, mut submit_rx, handle) = setup_test_gateway(None).await;
    let approve = Submission {
        id: "sub-owner-approve".to_owned(),
        session_id: "ses-owner".to_owned(),
        epoch: 0,
        lease: None,
        op: Op::Approve {
            request_id: "req-owner".to_owned(),
            decision: vikram_kernel::ApprovalDecision::AllowOnce,
        },
    };

    // Unauthenticated loopback mode: the owner endpoint stays closed.
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();
    let resp = client
        .post(format!("{base}/v2/approvals/resolve"))
        .json(&approve)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    handle.shutdown().await;

    // Bearer-configured mode: only the correct bearer may resolve approvals.
    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("owner-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let authed_base = format!("http://{}", authed_handle.local_addr());

    let resp = client
        .post(format!("{authed_base}/v2/approvals/resolve"))
        .json(&approve)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let resp = client
        .post(format!("{authed_base}/v2/approvals/resolve"))
        .bearer_auth("owner-secret")
        .json(&approve)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let received = submit_rx.recv().await.unwrap();
    assert_eq!(received.op, approve.op);
    assert_eq!(received.lease, None);

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_rejects_browser_shaped_requests_in_loopback_mode() {
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();
    let sub = json!({
        "id": "sub-browser",
        "session_id": "ses-browser",
        "epoch": 0,
        "op": { "op": "user_prompt", "text": "hi", "delivery": "queue" },
    });

    // A cross-origin browser POST (simple request, no preflight) carries Origin.
    let resp = client
        .post(format!("{base}/v2/submit"))
        .header("Origin", "https://evil.example")
        .json(&sub)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Non-JSON content types are not the JSON API surface.
    let resp = client
        .post(format!("{base}/v2/submit"))
        .header("Content-Type", "text/plain")
        .body(sub.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // DNS-rebinding shape: a foreign Host aimed at loopback must be refused.
    let raw_body = sub.to_string();
    let request = format!(
        "POST /v2/submit HTTP/1.1\r\nHost: evil.example\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        raw_body.len(),
        raw_body
    );
    let mut stream = tokio::net::TcpStream::connect(handle.local_addr())
        .await
        .unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    use tokio::io::AsyncReadExt as _;
    let mut response = String::new();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_string(&mut response),
    )
    .await
    .expect("raw request should be answered promptly")
    .unwrap();
    let _ = read;
    assert!(
        response.contains("403"),
        "foreign Host must be refused, got: {response}"
    );

    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn sse_without_session_filter_requires_bearer_auth() {
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    // Unauthenticated loopback subscribers must name a session: an unfiltered
    // stream would broadcast other sessions' awakeable IDs to anyone local.
    let resp = client
        .get(format!("{base}/v2/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_state_endpoints_return_blackboard_tuples_and_enforce_bearer_auth() {
    use vikram_kernel::BlackboardTuple;

    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let unauth_base = format!("http://{}", handle.local_addr());
    let client = test_http_client();
    let now = now_ms();
    let expires_ms = now + 3_600_000;

    state
        .store
        .put_tuple(BlackboardTuple {
            id: "bot-1".to_owned(),
            space: "bots".to_owned(),
            kind: "bot".to_owned(),
            payload: json!({ "id": "bot-1", "name": "planner", "status": "idle" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "hive-1".to_owned(),
            space: "hives".to_owned(),
            kind: "hive".to_owned(),
            payload: json!({ "id": "hive-1", "goal": "ship v3", "status": "active" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "cron-active".to_owned(),
            space: "cron_jobs".to_owned(),
            kind: "cron_job".to_owned(),
            payload: json!({
                "id": "cron-active",
                "name": "Active job",
                "schedule": "0 * * * *",
                "prompt": "tick",
                "enabled": true,
                "one_shot": false,
                "created_ms": now,
                "last_run_ms": null,
                "next_run_ms": null,
                "run_count": 0,
                "deleted": false,
            }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "cron-deleted".to_owned(),
            space: "cron_jobs".to_owned(),
            kind: "cron_job".to_owned(),
            payload: json!({
                "id": "cron-deleted",
                "name": "Deleted job",
                "schedule": "*/5 * * * *",
                "prompt": "tick",
                "enabled": false,
                "one_shot": false,
                "created_ms": now,
                "last_run_ms": null,
                "next_run_ms": null,
                "run_count": 0,
                "deleted": true,
            }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "rule-1".to_owned(),
            space: "approval_rules".to_owned(),
            kind: "approval_rule".to_owned(),
            payload: json!({ "id": "rule-1", "tool": "shell.exec", "decision": "ask" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();

    // Unauthenticated loopback must still be rejected for owner-only state endpoints.
    for path in ["/v2/bots", "/v2/hives", "/v2/cron", "/v2/approvals"] {
        let resp = client
            .get(format!("{unauth_base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} should reject unauthenticated loopback"
        );
    }
    handle.shutdown().await;

    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("state-secret-1".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    // Without Authorization header -> 401.
    for path in ["/v2/bots", "/v2/hives", "/v2/cron", "/v2/approvals"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} should return 401 without Authorization header"
        );
    }

    // With Bearer token -> seeded payloads returned, soft-deleted cron job excluded.
    let bots_resp = client
        .get(format!("{base}/v2/bots"))
        .bearer_auth("state-secret-1")
        .send()
        .await
        .unwrap();
    assert_eq!(bots_resp.status(), reqwest::StatusCode::OK);
    let bots_json: Value = bots_resp.json().await.unwrap();
    assert_eq!(
        bots_json["bots"],
        json!([{ "id": "bot-1", "name": "planner", "status": "idle" }])
    );

    let hives_resp = client
        .get(format!("{base}/v2/hives"))
        .bearer_auth("state-secret-1")
        .send()
        .await
        .unwrap();
    assert_eq!(hives_resp.status(), reqwest::StatusCode::OK);
    let hives_json: Value = hives_resp.json().await.unwrap();
    assert_eq!(
        hives_json["hives"],
        json!([{ "id": "hive-1", "goal": "ship v3", "status": "active" }])
    );

    let cron_resp = client
        .get(format!("{base}/v2/cron"))
        .bearer_auth("state-secret-1")
        .send()
        .await
        .unwrap();
    assert_eq!(cron_resp.status(), reqwest::StatusCode::OK);
    let cron_json: Value = cron_resp.json().await.unwrap();
    let cron_jobs = cron_json["jobs"].as_array().unwrap();
    assert_eq!(cron_jobs.len(), 1);
    assert_eq!(cron_jobs[0]["id"], "cron-active");
    assert_eq!(cron_jobs[0]["schedule"], "0 * * * *");
    assert_eq!(cron_jobs[0]["deleted"], Value::Bool(false));

    let approvals_resp = client
        .get(format!("{base}/v2/approvals"))
        .bearer_auth("state-secret-1")
        .send()
        .await
        .unwrap();
    assert_eq!(approvals_resp.status(), reqwest::StatusCode::OK);
    let approvals_json: Value = approvals_resp.json().await.unwrap();
    assert_eq!(
        approvals_json["rules"],
        json!([{ "id": "rule-1", "tool": "shell.exec", "decision": "ask" }])
    );

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_agents_and_status_endpoints_require_auth_and_return_expected_shapes() {
    use vikram_kernel::BlackboardTuple;

    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let client = test_http_client();
    let unauth_base = format!("http://{}", handle.local_addr());

    // Unauthenticated loopback must still be rejected for owner-only state endpoints.
    for path in ["/v2/agents", "/v2/status"] {
        let resp = client
            .get(format!("{unauth_base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} should reject unauthenticated loopback"
        );
    }
    handle.shutdown().await;

    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("agents-status-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    // Without Authorization header -> 401.
    for path in ["/v2/agents", "/v2/status"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} should return 401 without Authorization header"
        );
    }

    // Empty store -> clean empty list for /v2/agents and zero counts for /v2/status.
    let agents_empty: Value = client
        .get(format!("{base}/v2/agents"))
        .bearer_auth("agents-status-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(agents_empty, json!({ "agents": [] }));

    let status_empty: Value = client
        .get(format!("{base}/v2/status"))
        .bearer_auth("agents-status-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status_empty["ok"], Value::Bool(true));
    assert!(
        status_empty["version"]
            .as_str()
            .is_some_and(|v| !v.is_empty()),
        "expected non-empty version: {status_empty}"
    );
    assert!(status_empty["belief_version"].is_u64());
    assert_eq!(status_empty["active_session_count"], json!(0));
    assert_eq!(status_empty["bot_count"], json!(0));
    assert_eq!(status_empty["hive_count"], json!(0));
    assert_eq!(status_empty["mcp_pool_count"], json!(0));

    // Seed a normal session, a subagent session, a bot tuple, and a hive tuple.
    state
        .bus
        .publish(
            "ses-main-1",
            1,
            EventMsg::TextDelta {
                text: "main session".to_owned(),
            },
        )
        .await
        .unwrap();
    state
        .bus
        .publish(
            "subagent-researcher-deadbeef",
            1,
            EventMsg::TextDelta {
                text: "subagent working".to_owned(),
            },
        )
        .await
        .unwrap();

    let now = now_ms();
    let expires_ms = now + 60_000;
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "bot-status-1".to_owned(),
            space: "bots".to_owned(),
            kind: "bot_definition".to_owned(),
            payload: json!({ "id": "bot-status-1", "name": "reviewer" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "hive-status-1".to_owned(),
            space: "hives".to_owned(),
            kind: "hive_definition".to_owned(),
            payload: json!({ "id": "hive-status-1", "goal": "audit" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();

    let agents_populated: Value = client
        .get(format!("{base}/v2/agents"))
        .bearer_auth("agents-status-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let agents = agents_populated["agents"].as_array().unwrap();
    assert_eq!(
        agents.len(),
        1,
        "expected only subagent session: {agents_populated}"
    );
    assert_eq!(agents[0]["id"], json!("subagent-researcher-deadbeef"));
    assert_eq!(
        agents[0]["session_id"],
        json!("subagent-researcher-deadbeef")
    );
    assert_eq!(agents[0]["name"], json!("researcher"));

    let status_populated: Value = client
        .get(format!("{base}/v2/status"))
        .bearer_auth("agents-status-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status_populated["ok"], Value::Bool(true));
    assert_eq!(status_populated["active_session_count"], json!(2));
    assert_eq!(status_populated["bot_count"], json!(1));
    assert_eq!(status_populated["hive_count"], json!(1));

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_memory_and_tasks_endpoints_require_auth_and_filter_deleted() {
    use vikram_kernel::BlackboardTuple;

    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let client = test_http_client();
    let unauth_base = format!("http://{}", handle.local_addr());

    // Unauthenticated loopback must still be rejected for owner-only state endpoints.
    for path in ["/v2/memory", "/v2/tasks"] {
        let resp = client
            .get(format!("{unauth_base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} should reject unauthenticated loopback"
        );
    }
    handle.shutdown().await;

    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("memory-tasks-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    // Without Authorization header -> 401.
    for path in ["/v2/memory", "/v2/tasks"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} should return 401 without Authorization header"
        );
    }

    // Empty store -> clean empty lists.
    let memory_empty: Value = client
        .get(format!("{base}/v2/memory"))
        .bearer_auth("memory-tasks-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(memory_empty, json!({ "memory": [] }));

    let tasks_empty: Value = client
        .get(format!("{base}/v2/tasks"))
        .bearer_auth("memory-tasks-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tasks_empty, json!({ "tasks": [] }));

    // Seed active and soft-deleted memory and task tuples.
    let now = now_ms();
    let expires_ms = now + 60_000;
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "mem-active".to_owned(),
            space: "memory".to_owned(),
            kind: "memory_entry".to_owned(),
            payload: json!({ "id": "mem-active", "key": "user_pref", "value": "concise" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "mem-deleted".to_owned(),
            space: "memory".to_owned(),
            kind: "memory_entry".to_owned(),
            payload: json!({ "id": "mem-deleted", "key": "old_pref", "deleted": true }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "task-active".to_owned(),
            space: "tasks".to_owned(),
            kind: "task_item".to_owned(),
            payload: json!({ "id": "task-active", "title": "ship v2", "status": "open" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "task-deleted".to_owned(),
            space: "tasks".to_owned(),
            kind: "task_item".to_owned(),
            payload: json!({ "id": "task-deleted", "title": "obsolete", "deleted": true }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();

    let memory_populated: Value = client
        .get(format!("{base}/v2/memory"))
        .bearer_auth("memory-tasks-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        memory_populated,
        json!({ "memory": [{ "id": "mem-active", "key": "user_pref", "value": "concise" }] })
    );

    let tasks_populated: Value = client
        .get(format!("{base}/v2/tasks"))
        .bearer_auth("memory-tasks-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        tasks_populated,
        json!({ "tasks": [{ "id": "task-active", "title": "ship v2", "status": "open" }] })
    );

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_dreamer_skills_and_tools_endpoints_require_auth_and_return_expected_shapes() {
    use vikram_kernel::BlackboardTuple;

    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let client = test_http_client();
    let unauth_base = format!("http://{}", handle.local_addr());

    // Unauthenticated loopback must still be rejected for owner-only state endpoints.
    for path in ["/v2/dreamer", "/v2/skills", "/v2/tools"] {
        let resp = client
            .get(format!("{unauth_base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} should reject unauthenticated loopback"
        );
    }
    handle.shutdown().await;

    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("dreamer-skills-tools-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    // Without Authorization header -> 401.
    for path in ["/v2/dreamer", "/v2/skills", "/v2/tools"] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path} should return 401 without Authorization header"
        );
    }

    // Empty store -> zero counts for /v2/dreamer and empty lists for /v2/skills and /v2/tools.
    let dreamer_empty: Value = client
        .get(format!("{base}/v2/dreamer"))
        .bearer_auth("dreamer-skills-tools-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        dreamer_empty,
        json!({
            "ok": true,
            "total_episodes": 0,
            "pending_count": 0,
            "consolidated_count": 0,
            "compiled_skills": 0,
        })
    );

    let skills_empty: Value = client
        .get(format!("{base}/v2/skills"))
        .bearer_auth("dreamer-skills-tools-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(skills_empty, json!({ "skills": [] }));

    let tools_empty: Value = client
        .get(format!("{base}/v2/tools"))
        .bearer_auth("dreamer-skills-tools-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tools_empty, json!({ "tools": [] }));

    // Seed two sessions, one consolidated dreamer tuple, active & deleted skills, and active & deleted tools.
    for sid in ["ses-dream-1", "ses-dream-2"] {
        state
            .bus
            .publish(
                sid,
                1,
                EventMsg::TextDelta {
                    text: format!("episode {sid}"),
                },
            )
            .await
            .unwrap();
    }

    let now = now_ms();
    let expires_ms = now + 60_000;
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "dream-1".to_owned(),
            space: "dreamer".to_owned(),
            kind: "episode".to_owned(),
            payload: json!({ "session_id": "ses-dream-1", "status": "consolidated" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "skill-active".to_owned(),
            space: "skills".to_owned(),
            kind: "skill_entry".to_owned(),
            payload: json!({ "id": "skill-active", "name": "rust-audit" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "skill-deleted".to_owned(),
            space: "skills".to_owned(),
            kind: "skill_entry".to_owned(),
            payload: json!({ "id": "skill-deleted", "name": "old-skill", "deleted": true }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "tool-active".to_owned(),
            space: "tools".to_owned(),
            kind: "tool_entry".to_owned(),
            payload: json!({ "id": "tool-active", "name": "cargo.test" }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();
    state
        .store
        .put_tuple(BlackboardTuple {
            id: "tool-deleted".to_owned(),
            space: "tools".to_owned(),
            kind: "tool_entry".to_owned(),
            payload: json!({ "id": "tool-deleted", "name": "old.tool", "deleted": true }),
            owner: "gateway".to_owned(),
            expires_ms,
            created_ms: now,
        })
        .await
        .unwrap();

    let dreamer_populated: Value = client
        .get(format!("{base}/v2/dreamer"))
        .bearer_auth("dreamer-skills-tools-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        dreamer_populated,
        json!({
            "ok": true,
            "total_episodes": 2,
            "pending_count": 1,
            "consolidated_count": 1,
            "compiled_skills": 1,
        })
    );

    let skills_populated: Value = client
        .get(format!("{base}/v2/skills"))
        .bearer_auth("dreamer-skills-tools-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        skills_populated,
        json!({ "skills": [{ "id": "skill-active", "name": "rust-audit" }] })
    );

    let tools_populated: Value = client
        .get(format!("{base}/v2/tools"))
        .bearer_auth("dreamer-skills-tools-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        tools_populated,
        json!({ "tools": [{ "id": "tool-active", "name": "cargo.test" }] })
    );

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_mcp_pool_endpoint_requires_auth_and_returns_expected_shape() {
    use vikram_gateway_v2::PooledMcpServer;

    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let client = test_http_client();
    let unauth_base = format!("http://{}", handle.local_addr());

    // Unauthenticated loopback must still be rejected for owner-only state endpoints.
    let resp = client
        .get(format!("{unauth_base}/v2/mcp/pool"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    handle.shutdown().await;

    let authed_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("mcp-pool-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    // Without Authorization header -> 401.
    let resp = client
        .get(format!("{base}/v2/mcp/pool"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Empty pool -> 200 OK with empty servers array.
    let empty_body: Value = client
        .get(format!("{base}/v2/mcp/pool"))
        .bearer_auth("mcp-pool-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty_body, json!({ "servers": [] }));

    // Seed pooled MCP servers -> 200 OK with expected JSON shape.
    {
        let mut pool = state.mcp_pool.write().await;
        pool.push(PooledMcpServer {
            name: "filesystem".to_owned(),
            transport: "stdio".to_owned(),
            healthy: true,
            tool_count: 4,
            last_ping_ms: Some(1_700_000_000_000),
        });
        pool.push(PooledMcpServer {
            name: "github".to_owned(),
            transport: "http".to_owned(),
            healthy: false,
            tool_count: 0,
            last_ping_ms: None,
        });
    }

    let populated_body: Value = client
        .get(format!("{base}/v2/mcp/pool"))
        .bearer_auth("mcp-pool-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        populated_body,
        json!({
            "servers": [
                {
                    "name": "filesystem",
                    "transport": "stdio",
                    "healthy": true,
                    "tool_count": 4,
                    "last_ping_ms": 1_700_000_000_000u64,
                },
                {
                    "name": "github",
                    "transport": "http",
                    "healthy": false,
                    "tool_count": 0,
                    "last_ping_ms": null,
                }
            ]
        })
    );

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_guide_endpoint_requires_auth_and_manages_mode_and_overlays() {
    use vikram_tools::{ComputerControlMode, ComputerController, GuideOverlayShape};

    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let client = test_http_client();
    let unauth_base = format!("http://{}", handle.local_addr());

    let resp = client
        .get(format!("{unauth_base}/v2/guide"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    handle.shutdown().await;

    // Without computer controller configured -> 503.
    let no_comp_state = state.clone().with_auth(GatewayAuth {
        bearer_token: Some("guide-secret".to_owned()),
        allow_unauthenticated_loopback: false,
    });
    let no_comp_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), no_comp_state)
        .await
        .unwrap();
    let no_comp_base = format!("http://{}", no_comp_handle.local_addr());
    let resp = client
        .get(format!("{no_comp_base}/v2/guide"))
        .bearer_auth("guide-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    no_comp_handle.shutdown().await;

    // With computer controller wired.
    let computer = Arc::new(ComputerController::new(None));
    computer.apply_guide_action(GuideOverlayShape::Ring {
        x: 100,
        y: 200,
        radius: 24,
        label: Some("Click here".to_owned()),
    });

    let authed_state = state
        .clone()
        .with_computer(Arc::clone(&computer))
        .with_auth(GatewayAuth {
            bearer_token: Some("guide-secret".to_owned()),
            allow_unauthenticated_loopback: false,
        });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    let body: Value = client
        .get(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["mode"], json!("drive"));
    assert_eq!(body["overlays"].as_array().unwrap().len(), 1);

    // /v2/status includes guide_overlays count.
    let status_body: Value = client
        .get(format!("{base}/v2/status"))
        .bearer_auth("guide-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status_body["guide_overlays"], json!(1));

    // POST /v2/guide switches mode to guide.
    let post_mode: Value = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({ "mode": "guide" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(post_mode["mode"], json!("guide"));
    assert_eq!(computer.mode(), ComputerControlMode::Guide);

    // POST /v2/guide clears overlays.
    let post_clear: Value = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({ "action": "clear" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(post_clear["overlays"], json!([]));
    assert!(computer.guide_overlays().shapes.is_empty());

    // Invalid action -> 400.
    let bad_resp = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({ "action": "unknown" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_guide_endpoint_exposes_human_preemption_controls() {
    use vikram_tools::ComputerController;

    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let client = test_http_client();
    let computer = Arc::new(ComputerController::new(None));

    let authed_state = state
        .clone()
        .with_computer(Arc::clone(&computer))
        .with_auth(GatewayAuth {
            bearer_token: Some("guide-secret".to_owned()),
            allow_unauthenticated_loopback: false,
        });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    // Non-owner requests are rejected with 401.
    let wrong_token = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("wrong-secret")
        .json(&json!({ "action": "take_control" }))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_token.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Initial state: unpaused, no pilot, empty counters, existing fields intact.
    let body: Value = client
        .get(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["mode"], json!("drive"));
    assert_eq!(body["overlays"], json!([]));
    assert!(body["updated_ms"].is_u64());
    assert_eq!(body["paused"], json!(false));
    assert_eq!(body["preempt_reason"], json!(null));
    assert_eq!(body["pilot"], json!(null));
    assert_eq!(body["screenshot_count"], json!(0));
    assert_eq!(body["audit_count"], json!(0));

    // POST take_control pauses autonomous control with a preemption reason.
    let taken: Value = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({ "action": "take_control" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(taken["paused"], json!(true));
    assert_eq!(taken["preempt_reason"], json!("esc_or_manual"));
    assert!(computer.is_control_paused());

    // GET reflects the paused state.
    let paused_get: Value = client
        .get(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(paused_get["paused"], json!(true));
    assert_eq!(paused_get["preempt_reason"], json!("esc_or_manual"));

    // POST resume_control clears the pause and preemption reason.
    let resumed: Value = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({ "action": "resume_control" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed["paused"], json!(false));
    assert_eq!(resumed["preempt_reason"], json!(null));
    assert!(!computer.is_control_paused());

    // stop_pilot without an active pilot session -> 400 with error message.
    let no_pilot = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({ "action": "stop_pilot" }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_pilot.status(), reqwest::StatusCode::BAD_REQUEST);

    // Start a pilot and an audit entry; GET reports the status snapshot and counts.
    computer.start_pilot("open settings", Some(5)).unwrap();
    computer.record_action_audit("computer.click", "clicked settings", true, "ok");
    let pilot_get: Value = client
        .get(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pilot_get["pilot"]["running"], json!(true));
    assert_eq!(pilot_get["pilot"]["status"], json!("running"));
    assert_eq!(pilot_get["pilot"]["goal"], json!("open settings"));
    assert_eq!(pilot_get["pilot"]["steps_used"], json!(0));
    assert_eq!(pilot_get["pilot"]["max_steps"], json!(5));
    assert_eq!(pilot_get["audit_count"], json!(1));

    // POST stop_pilot stops the running pilot.
    let stopped: Value = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({ "action": "stop_pilot" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stopped["pilot"]["running"], json!(false));
    assert_eq!(stopped["pilot"]["status"], json!("stopped"));

    // Unknown action -> 400 with a clear message.
    let bad_resp = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({ "action": "unknown" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let bad_body: Value = bad_resp.json().await.unwrap();
    assert!(
        bad_body["error"]
            .as_str()
            .unwrap()
            .contains("unsupported guide action `unknown`")
    );

    // Missing mode/action -> 400 mentioning the supported actions.
    let empty_resp = client
        .post(format!("{base}/v2/guide"))
        .bearer_auth("guide-secret")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty_resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let empty_body: Value = empty_resp.json().await.unwrap();
    assert!(
        empty_body["error"]
            .as_str()
            .unwrap()
            .contains("take_control")
    );

    authed_handle.shutdown().await;
    handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_inbox_endpoint_lists_untold_and_acknowledges_ids() {
    use tokio::sync::RwLock;
    use vikram_hive::{AgentInbox, AgentNewsItem, AgentNewsKind};

    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let client = test_http_client();
    let unauth_base = format!("http://{}", handle.local_addr());

    let resp = client
        .get(format!("{unauth_base}/v2/inbox"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    handle.shutdown().await;

    let mut inbox = AgentInbox::new(1_000);
    inbox.push(AgentNewsItem {
        id: "n1".to_owned(),
        title: "Build check".to_owned(),
        role: "verifier".to_owned(),
        kind: AgentNewsKind::Done,
        summary: "All checks passed".to_owned(),
        files: vec!["src/lib.rs".to_owned()],
        question: None,
        told: false,
        timestamp_ms: 2_000,
    });
    inbox.push(AgentNewsItem {
        id: "n2".to_owned(),
        title: "Deploy gate".to_owned(),
        role: "ops".to_owned(),
        kind: AgentNewsKind::WaitingApproval,
        summary: "Ready for approval".to_owned(),
        files: vec![],
        question: Some("Proceed?".to_owned()),
        told: false,
        timestamp_ms: 3_000,
    });
    let inbox = Arc::new(RwLock::new(inbox));

    let authed_state = state
        .clone()
        .with_agent_inbox(Arc::clone(&inbox))
        .with_auth(GatewayAuth {
            bearer_token: Some("inbox-secret".to_owned()),
            allow_unauthenticated_loopback: false,
        });
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    let body: Value = client
        .get(format!("{base}/v2/inbox"))
        .bearer_auth("inbox-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["total"], json!(2));
    let untold = body["untold"].as_array().unwrap();
    assert_eq!(untold.len(), 2);
    // WaitingApproval sorts first.
    assert_eq!(untold[0]["id"], json!("n2"));
    assert_eq!(untold[1]["id"], json!("n1"));

    // /v2/status includes untold_inbox count.
    let status_body: Value = client
        .get(format!("{base}/v2/status"))
        .bearer_auth("inbox-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status_body["untold_inbox"], json!(2));

    // POST /v2/inbox/ack marks n2 as told.
    let ack_body: Value = client
        .post(format!("{base}/v2/inbox/ack"))
        .bearer_auth("inbox-secret")
        .json(&json!({ "ids": ["n2"] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ack_body["ok"], json!(true));
    assert_eq!(ack_body["acked"], json!(1));
    assert_eq!(ack_body["untold_remaining"], json!(1));

    let after_body: Value = client
        .get(format!("{base}/v2/inbox"))
        .bearer_auth("inbox-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_body["total"], json!(2));
    assert_eq!(after_body["untold"].as_array().unwrap().len(), 1);
    assert_eq!(after_body["untold"][0]["id"], json!("n1"));

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

struct HomeOverride {
    previous: Option<std::ffi::OsString>,
}

impl HomeOverride {
    fn set(path: &std::path::Path) -> Self {
        let previous = std::env::var_os("VIKRAM_HOME");
        // SAFETY: only this integration test mutates VIKRAM_HOME in this test binary.
        unsafe { std::env::set_var("VIKRAM_HOME", path) };
        Self { previous }
    }
}

impl Drop for HomeOverride {
    fn drop(&mut self) {
        // SAFETY: only this integration test mutates VIKRAM_HOME in this test binary.
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var("VIKRAM_HOME", value),
                None => std::env::remove_var("VIKRAM_HOME"),
            }
        }
    }
}

#[tokio::test]
async fn permissions_endpoint_requires_owner_and_roundtrips_postures() {
    let (dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let client = test_http_client();
    let loopback_base = format!("http://{}", handle.local_addr());

    // Loopback without a bearer is not the owner: both routes must reject it.
    let unauth_get = client
        .get(format!("{loopback_base}/v2/permissions"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_get.status(), reqwest::StatusCode::UNAUTHORIZED);
    let unauth_post = client
        .post(format!("{loopback_base}/v2/permissions"))
        .json(&json!({ "permission": "plan" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_post.status(), reqwest::StatusCode::UNAUTHORIZED);
    handle.shutdown().await;

    let applied = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let applied_log = applied.clone();
    let authed_state = state
        .clone()
        .with_auth(GatewayAuth {
            bearer_token: Some("perm-secret".to_owned()),
            allow_unauthenticated_loopback: false,
        })
        .with_permissions_listener(Arc::new(move |posture| {
            applied_log
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(posture.as_str().to_owned());
        }));
    let authed_handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), authed_state)
        .await
        .unwrap();
    let base = format!("http://{}", authed_handle.local_addr());

    let _home = HomeOverride::set(dir.path());

    // Missing bearer -> 401.
    let no_auth = client
        .get(format!("{base}/v2/permissions"))
        .send()
        .await
        .unwrap();
    assert_eq!(no_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Default payload exposes the canonical posture and all 7 options in order.
    let initial: Value = client
        .get(format!("{base}/v2/permissions"))
        .bearer_auth("perm-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial["ok"], json!(true));
    assert_eq!(initial["permission"], json!("accept edit"));
    assert_eq!(initial["label"], json!("Accept edit"));
    let options = initial["options"].as_array().unwrap();
    let values: Vec<&str> = options
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    let labels: Vec<&str> = options
        .iter()
        .map(|o| o["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        values,
        vec![
            "ask",
            "accept edit",
            "plan",
            "auto",
            "unattended",
            "bypass",
            "allow list",
        ]
    );
    assert_eq!(
        labels,
        vec![
            "Ask",
            "Accept edit",
            "Plan",
            "Auto",
            "Unattended",
            "Bypass",
            "Allow list",
        ]
    );

    // Unknown posture -> 400 and leaves the live posture unchanged.
    let bad = client
        .post(format!("{base}/v2/permissions"))
        .bearer_auth("perm-secret")
        .json(&json!({ "permission": "bogus" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
    let after_bad: Value = client
        .get(format!("{base}/v2/permissions"))
        .bearer_auth("perm-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_bad["permission"], json!("accept edit"));
    assert!(applied.lock().unwrap().is_empty());

    // Valid change through `permission` persists canonically and updates status.
    let plan: Value = client
        .post(format!("{base}/v2/permissions"))
        .bearer_auth("perm-secret")
        .json(&json!({ "permission": "Plan" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(plan["permission"], json!("plan"));
    assert_eq!(plan["label"], json!("Plan"));
    let status: Value = client
        .get(format!("{base}/v2/status"))
        .bearer_auth("perm-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["mode"], json!("plan"));
    assert_eq!(status["permission"], json!("plan"));
    assert_eq!(status["permission_label"], json!("Plan"));
    let persisted: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("config.json")).unwrap())
            .unwrap();
    assert_eq!(persisted["permission_posture"], json!("plan"));
    assert!(persisted.get("permissions").is_none());

    // `mode` alias is accepted and canonicalized (yolo -> bypass).
    let bypass: Value = client
        .post(format!("{base}/v2/permissions"))
        .bearer_auth("perm-secret")
        .json(&json!({ "mode": "yolo" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bypass["permission"], json!("bypass"));
    assert_eq!(bypass["label"], json!("Bypass"));

    // Generic config update applies the live posture too.
    let updated: Value = client
        .post(format!("{base}/v2/config/update"))
        .bearer_auth("perm-secret")
        .json(&json!({ "permissions": "allow_list" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated["permission_posture"], json!("allow list"));
    assert!(updated.get("permissions").is_none());
    let final_get: Value = client
        .get(format!("{base}/v2/permissions"))
        .bearer_auth("perm-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(final_get["permission"], json!("allow list"));
    assert_eq!(final_get["label"], json!("Allow list"));
    assert_eq!(
        applied.lock().unwrap().as_slice(),
        &[
            "plan".to_owned(),
            "bypass".to_owned(),
            "allow list".to_owned()
        ]
    );

    // An OpenCode-style permissions rules array is stored as rules, not
    // mistaken for a posture, and does not disturb the live posture.
    let rules = json!([{ "action": "bash", "resource": "rm *", "effect": "deny" }]);
    let updated_rules: Value = client
        .post(format!("{base}/v2/config/update"))
        .bearer_auth("perm-secret")
        .json(&json!({ "permissions": rules }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated_rules["permissions"], rules);
    assert_eq!(updated_rules["permission_posture"], json!("allow list"));
    assert_eq!(
        applied.lock().unwrap().as_slice(),
        &[
            "plan".to_owned(),
            "bypass".to_owned(),
            "allow list".to_owned()
        ]
    );

    // The gateway advertises the config blocks it can unset, and `unset`
    // removes a named entry before the deep merge adds the rest of the patch.
    let status: Value = client
        .get(format!("{base}/v2/status"))
        .bearer_auth("perm-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        status["config_unset"],
        json!(["personalities", "agent.personalities"])
    );
    let seeded: Value = client
        .post(format!("{base}/v2/config/update"))
        .bearer_auth("perm-secret")
        .json(&json!({
            "patch": {
                "display": { "personality": "poet" },
                "personalities": {
                    "poet": { "system_prompt": "rhyme" },
                    "bard": "sing"
                }
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(seeded["personalities"]["poet"]["system_prompt"], "rhyme");
    let removed: Value = client
        .post(format!("{base}/v2/config/update"))
        .bearer_auth("perm-secret")
        .json(&json!({
            "patch": {
                "display": { "personality": "" },
                "personalities": { "bard": "sing" }
            },
            "unset": [["personalities", "poet"]]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(removed["display"]["personality"], "");
    assert!(removed["personalities"].get("poet").is_none());
    assert_eq!(removed["personalities"]["bard"], "sing");
    let rejected = client
        .post(format!("{base}/v2/config/update"))
        .bearer_auth("perm-secret")
        .json(&json!({ "patch": { "model": "x" }, "unset": [["model"]] }))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn platforms_endpoints_list_catalog_and_reject_invalid_mutations() {
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    let loopback_base = format!("http://{}", handle.local_addr());
    let client = test_http_client();

    let unauth = client
        .get(format!("{loopback_base}/v2/platforms"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
    handle.shutdown().await;

    let (base, authed_handle) = bind_authed_handle(&state, "platforms-secret").await;

    let list_resp = client
        .get(format!("{base}/v2/platforms"))
        .bearer_auth("platforms-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
    let body: Value = list_resp.json().await.unwrap();
    let rows = body["platforms"].as_array().unwrap();
    assert!(
        rows.len() >= 25,
        "expected at least the 25-platform catalog, got {}",
        rows.len()
    );
    for id in ["telegram", "discord", "whatsapp", "slack"] {
        assert!(
            rows.iter().any(|r| r["id"] == id),
            "missing expected platform `{id}`"
        );
    }
    for row in rows {
        for field in [
            "id",
            "name",
            "configured",
            "state",
            "gateway_running",
            "adapter_available",
            "env_vars",
        ] {
            assert!(
                row.get(field).is_some(),
                "platform row missing `{field}`: {row}"
            );
        }
        assert!(row["configured"].is_boolean(), "configured: {row}");
        assert!(
            row["gateway_running"].is_boolean(),
            "gateway_running: {row}"
        );
        assert!(
            row["adapter_available"].is_boolean(),
            "adapter_available: {row}"
        );
        assert!(row["env_vars"].is_array(), "env_vars: {row}");
        let state_str = row["state"].as_str().unwrap();
        assert!(
            ["not_configured", "configured", "pending_restart"].contains(&state_str),
            "unexpected platform state `{state_str}` in row {row}"
        );
    }

    // Catalog env-var metadata is exposed for a known platform (read-only check;
    // the ambient environment is not mutated by this test).
    let telegram = rows
        .iter()
        .find(|r| r["id"] == "telegram")
        .expect("telegram row present");
    let telegram_env = telegram["env_vars"].as_array().unwrap();
    let bot_token = telegram_env
        .iter()
        .find(|v| v["key"] == "TELEGRAM_BOT_TOKEN")
        .expect("telegram bot token env spec present");
    assert_eq!(bot_token["name"], "TELEGRAM_BOT_TOKEN");
    assert_eq!(bot_token["required"], Value::Bool(true));
    assert!(bot_token["is_set"].is_boolean());

    // Unknown platform credential is rejected.
    let unknown_platform = client
        .post(format!("{base}/v2/platforms/credential"))
        .bearer_auth("platforms-secret")
        .json(&json!({ "id": "nope", "field": "NOPE_TOKEN", "value": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_platform.status(), reqwest::StatusCode::BAD_REQUEST);

    // Known platform with an unknown credential field is rejected without writing
    // config or env files.
    let unknown_field = client
        .post(format!("{base}/v2/platforms/credential"))
        .bearer_auth("platforms-secret")
        .json(&json!({ "id": "telegram", "key": "PATH", "value": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_field.status(), reqwest::StatusCode::BAD_REQUEST);
    let unknown_field_body: Value = unknown_field.json().await.unwrap();
    assert!(
        unknown_field_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not a recognized credential"),
        "unexpected error body: {unknown_field_body}"
    );

    // Unknown platform toggle is rejected (known toggles would write config).
    let unknown_toggle = client
        .post(format!("{base}/v2/platforms/toggle"))
        .bearer_auth("platforms-secret")
        .json(&json!({ "id": "nope", "enabled": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_toggle.status(), reqwest::StatusCode::BAD_REQUEST);

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn cron_http_lifecycle_create_list_update_toggle_run_history_delete() {
    let (_dir, state, mut submit_rx, handle) = setup_test_gateway(None).await;
    handle.shutdown().await;

    let (base, authed_handle) = bind_authed_handle(&state, "cron-secret").await;
    let client = test_http_client();

    // Invalid schedule is rejected at create time.
    let bad_schedule = client
        .post(format!("{base}/v2/cron/create"))
        .bearer_auth("cron-secret")
        .json(&json!({
            "name": "Broken job",
            "schedule": "not a valid schedule",
            "prompt": "should never be persisted",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_schedule.status(), reqwest::StatusCode::BAD_REQUEST);

    let create_resp = client
        .post(format!("{base}/v2/cron/create"))
        .bearer_auth("cron-secret")
        .json(&json!({
            "name": "Cron smoke job",
            "schedule": "@every 60s",
            "prompt": "Run cron smoke check",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), reqwest::StatusCode::OK);
    let created: Value = create_resp.json().await.unwrap();
    let job_id = created["id"].as_str().unwrap().to_owned();
    assert!(job_id.starts_with("cron-"), "unexpected job id: {created}");
    assert_eq!(created["enabled"], Value::Bool(true));
    assert_eq!(created["one_shot"], Value::Bool(false));
    assert_eq!(created["name"], "Cron smoke job");
    assert_eq!(created["schedule"], "@every 60s");
    assert_eq!(created["prompt"], "Run cron smoke check");
    assert!(
        created["next_run_ms"].as_u64().is_some(),
        "expected next_run_ms on create: {created}"
    );
    assert_eq!(created["run_count"], 0);

    let list_resp: Value = client
        .get(format!("{base}/v2/cron"))
        .bearer_auth("cron-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let jobs = list_resp["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "expected one cron job: {list_resp}");
    assert_eq!(jobs[0]["id"], job_id);

    let update_resp: Value = client
        .post(format!("{base}/v2/cron/update"))
        .bearer_auth("cron-secret")
        .json(&json!({
            "id": job_id,
            "name": "Renamed cron job",
            "schedule": "@every 120s",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(update_resp["id"], job_id);
    assert_eq!(update_resp["name"], "Renamed cron job");
    assert_eq!(update_resp["schedule"], "@every 120s");

    let toggle_resp: Value = client
        .post(format!("{base}/v2/cron/toggle"))
        .bearer_auth("cron-secret")
        .json(&json!({ "id": job_id, "enabled": false }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(toggle_resp["id"], job_id);
    assert_eq!(toggle_resp["enabled"], Value::Bool(false));
    assert_eq!(toggle_resp["next_run_ms"], Value::Null);

    let run_resp: Value = client
        .post(format!("{base}/v2/cron/run"))
        .bearer_auth("cron-secret")
        .json(&json!({ "id": job_id }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(run_resp["id"], job_id);
    assert_eq!(run_resp["run_count"], 1);
    assert!(
        run_resp["last_run_ms"].as_u64().is_some(),
        "expected last_run_ms after run: {run_resp}"
    );

    let dispatched = submit_rx.recv().await.unwrap();
    assert_eq!(dispatched.epoch, 0);
    match dispatched.op {
        Op::UserPrompt { text, .. } => {
            assert!(
                text.contains("Run cron smoke check"),
                "dispatched prompt missing cron prompt: {text}"
            );
            assert!(
                text.contains("Renamed cron job"),
                "dispatched prompt missing job name: {text}"
            );
        }
        other => panic!("expected UserPrompt submission, got {other:?}"),
    }

    let history_resp: Value = client
        .get(format!("{base}/v2/cron/history?needle={job_id}"))
        .bearer_auth("cron-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let history = history_resp["history"].as_array().unwrap();
    assert_eq!(history.len(), 1, "expected one run record: {history_resp}");
    assert_eq!(history[0]["jobId"], job_id);
    assert_eq!(history[0]["status"], "dispatched");

    let delete_resp: Value = client
        .post(format!("{base}/v2/cron/delete"))
        .bearer_auth("cron-secret")
        .json(&json!({ "id": job_id }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(delete_resp["ok"], Value::Bool(true));

    let get_after = client
        .get(format!("{base}/v2/cron/get?needle={job_id}"))
        .bearer_auth("cron-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(get_after.status(), reqwest::StatusCode::NOT_FOUND);

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_metadata_endpoint_merges_and_archives_sessions() {
    let (_dir, state, _submit_rx, handle) = setup_test_gateway(None).await;
    handle.shutdown().await;

    state
        .bus
        .publish(
            "ses-meta-1",
            1,
            EventMsg::TextDelta {
                text: "metadata session".to_owned(),
            },
        )
        .await
        .unwrap();

    let (base, authed_handle) = bind_authed_handle(&state, "meta-secret").await;
    let client = test_http_client();

    let meta_resp: Value = client
        .post(format!("{base}/v2/sessions/meta"))
        .bearer_auth("meta-secret")
        .json(&json!({
            "sessionId": "ses-meta-1",
            "title": "Renamed",
            "pinned": true,
            "unread": true,
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(meta_resp["sessionId"], "ses-meta-1");
    assert_eq!(meta_resp["title"], "Renamed");
    assert_eq!(meta_resp["pinned"], Value::Bool(true));
    assert_eq!(meta_resp["unread"], Value::Bool(true));

    let sessions: Value = client
        .get(format!("{base}/v2/sessions"))
        .bearer_auth("meta-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == "ses-meta-1")
        .expect("ses-meta-1 in session listing");
    assert_eq!(listed["title"], "Renamed");
    assert_eq!(listed["pinned"], Value::Bool(true));
    assert_eq!(listed["unread"], Value::Bool(true));
    assert_eq!(listed["archived"], Value::Null);

    let detail: Value = client
        .get(format!("{base}/v2/sessions/ses-meta-1"))
        .bearer_auth("meta-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["sessionId"], "ses-meta-1");
    assert_eq!(detail["title"], "Renamed");
    assert_eq!(detail["pinned"], Value::Bool(true));
    assert_eq!(detail["unread"], Value::Bool(true));

    let archive_resp: Value = client
        .post(format!("{base}/v2/sessions/meta"))
        .bearer_auth("meta-secret")
        .json(&json!({
            "sessionId": "ses-meta-1",
            "archived": true,
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(archive_resp["sessionId"], "ses-meta-1");
    assert_eq!(archive_resp["archived"], Value::Bool(true));
    assert_eq!(archive_resp["pinned"], Value::Bool(false));
    assert_eq!(archive_resp["title"], "Renamed");

    let archived: Value = client
        .get(format!("{base}/v2/sessions/archived"))
        .bearer_auth("meta-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let archived_list = archived["sessions"].as_array().unwrap();
    let entry = archived_list
        .iter()
        .find(|s| s["id"] == "ses-meta-1")
        .unwrap_or_else(|| panic!("ses-meta-1 missing from archived list: {archived}"));
    assert_eq!(entry["title"], "Renamed");

    authed_handle.shutdown().await;
    state.store.shutdown().await.unwrap();
}
