use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct V3EntityRow {
    pub id: String,
    pub name: String,
    pub activity: String,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct V3Snapshot {
    pub connected: bool,
    pub gateway_url: String,
    pub cache_warm: bool,
    pub agents: Vec<V3EntityRow>,
    pub bots: Vec<V3EntityRow>,
    pub hives: Vec<V3EntityRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V3ActivityPayload {
    pub entity_type: String,
    pub entity_id: String,
    pub name: String,
    pub activity: String,
    pub active: bool,
    pub cache_warm: Option<bool>,
}

fn resolve_gateway_url() -> String {
    if let Ok(url) = std::env::var("VIKRAM_GATEWAY_URL") {
        let trimmed = url.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "http://127.0.0.1:18789".to_string()
}

fn resolve_gateway_token() -> Option<String> {
    std::env::var("VIKRAM_GATEWAY_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn is_active_activity(activity: &str) -> bool {
    !matches!(
        activity.to_ascii_lowercase().as_str(),
        "" | "standby" | "idle" | "completed" | "failed" | "cancelled" | "stopped"
    )
}

async fn fetch_json(client: &reqwest::Client, url: &str, token: Option<&str>) -> Option<Value> {
    let mut req = client.get(url);
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

fn build_v2_endpoint_url(base: &str, path: &str) -> String {
    let trimmed_base = base.trim().trim_end_matches('/');
    let trimmed_path = path.trim().trim_start_matches('/');
    if trimmed_path.is_empty() {
        trimmed_base.to_string()
    } else {
        format!("{trimmed_base}/{trimmed_path}")
    }
}

fn normalize_status_payload(val: Option<Value>) -> Value {
    match val {
        Some(v) if v.is_object() => v,
        _ => Value::Null,
    }
}

fn extract_json_array(val: Option<Value>, key: &str) -> Value {
    let Some(v) = val else {
        return Value::Array(Vec::new());
    };
    let arr = v
        .get(key)
        .and_then(Value::as_array)
        .or_else(|| v.as_array())
        .cloned()
        .unwrap_or_default();
    Value::Array(arr)
}

async fn fetch_v2_json(path: &str) -> Result<Option<Value>, String> {
    let base = resolve_gateway_url();
    let token = resolve_gateway_token();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()
        .map_err(|e| e.to_string())?;
    let url = build_v2_endpoint_url(&base, path);
    Ok(fetch_json(&client, &url, token.as_deref()).await)
}

fn parse_bots(val: &Value) -> Vec<V3EntityRow> {
    let items = val
        .get("bots")
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)?
                .to_string();
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let activity = item
                .get("activity")
                .or_else(|| item.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("standby")
                .to_string();
            let active = is_active_activity(&activity);
            Some(V3EntityRow {
                id,
                name,
                activity,
                active,
            })
        })
        .collect()
}

fn parse_hives(val: &Value) -> Vec<V3EntityRow> {
    let items = val
        .get("hives")
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)?
                .to_string();
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let active = item.get("active").and_then(Value::as_bool).unwrap_or(false);
            Some(V3EntityRow {
                id,
                name,
                activity: String::new(),
                active,
            })
        })
        .collect()
}

pub fn parse_sse_activity(data_json: &str) -> Option<V3ActivityPayload> {
    let v: Value = serde_json::from_str(data_json).ok()?;
    let entity_type = v
        .get("entityType")
        .or_else(|| v.get("entity_type"))
        .and_then(Value::as_str)
        .unwrap_or("agent")
        .to_ascii_lowercase();
    let entity_id = v
        .get("entityId")
        .or_else(|| v.get("entity_id"))
        .or_else(|| v.get("id"))
        .and_then(Value::as_str)?
        .to_string();
    let name = v
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&entity_id)
        .to_string();
    let activity = if entity_type == "hive" {
        String::new()
    } else {
        v.get("activity")
            .or_else(|| v.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("working")
            .to_string()
    };
    let active = v
        .get("active")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| is_active_activity(&activity));
    let cache_warm = v.get("cacheWarm").and_then(Value::as_bool);
    Some(V3ActivityPayload {
        entity_type,
        entity_id,
        name,
        activity,
        active,
        cache_warm,
    })
}

pub fn spawn_v3_sse_bridge(app: AppHandle) {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async move {
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(2))
                .build()
                .unwrap_or_default();
            loop {
                let base = resolve_gateway_url();
                let token = resolve_gateway_token();
                let url = format!("{base}/v2/events");
                let mut req = client.get(&url);
                if let Some(tok) = token.as_deref() {
                    req = req.bearer_auth(tok);
                }
                if let Ok(mut resp) = req.send().await
                    && resp.status().is_success()
                {
                    let mut buf = String::new();
                    while let Ok(Some(chunk)) = resp.chunk().await {
                        buf.push_str(&String::from_utf8_lossy(&chunk));
                        while let Some(idx) = buf.find('\n') {
                            let line = buf[..idx].trim_end_matches('\r').to_string();
                            buf.drain(..=idx);
                            if let Some(data) = line.strip_prefix("data:")
                                && let Some(payload) = parse_sse_activity(data.trim())
                            {
                                let _ = app.emit("v3-activity", payload);
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    });
}

#[tauri::command]
pub async fn v3_snapshot() -> Result<V3Snapshot, String> {
    let base = resolve_gateway_url();
    let token = resolve_gateway_token();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()
        .map_err(|e| e.to_string())?;

    let agents_url = format!("{base}/v2/agents");
    let bots_url = format!("{base}/v2/bots");
    let hives_url = format!("{base}/v2/hives");
    let sessions_url = format!("{base}/v2/sessions");
    let (agents_val, bots_val, hives_val, sessions_val) = tokio::join!(
        fetch_json(&client, &agents_url, token.as_deref()),
        fetch_json(&client, &bots_url, token.as_deref()),
        fetch_json(&client, &hives_url, token.as_deref()),
        fetch_json(&client, &sessions_url, token.as_deref()),
    );

    let connected =
        agents_val.is_some() || bots_val.is_some() || hives_val.is_some() || sessions_val.is_some();
    let agents = agents_val
        .as_ref()
        .and_then(|v| v.get("agents").or(Some(v)))
        .map(|v| {
            let wrapped = json!({ "bots": v });
            parse_bots(&wrapped)
        })
        .unwrap_or_default();
    let bots = bots_val.as_ref().map(parse_bots).unwrap_or_default();
    let hives = hives_val.as_ref().map(parse_hives).unwrap_or_default();

    Ok(V3Snapshot {
        connected,
        gateway_url: base,
        cache_warm: connected,
        agents,
        bots,
        hives,
    })
}

#[tauri::command]
pub async fn v3_status() -> Result<Value, String> {
    Ok(normalize_status_payload(fetch_v2_json("/v2/status").await?))
}

#[tauri::command]
pub async fn v3_memory() -> Result<Value, String> {
    Ok(extract_json_array(
        fetch_v2_json("/v2/memory").await?,
        "memory",
    ))
}

#[tauri::command]
pub async fn v3_tasks() -> Result<Value, String> {
    Ok(extract_json_array(
        fetch_v2_json("/v2/tasks").await?,
        "tasks",
    ))
}

#[tauri::command]
pub async fn v3_cron() -> Result<Value, String> {
    Ok(extract_json_array(fetch_v2_json("/v2/cron").await?, "cron"))
}

#[tauri::command]
pub async fn v3_approvals() -> Result<Value, String> {
    Ok(extract_json_array(
        fetch_v2_json("/v2/approvals").await?,
        "approvals",
    ))
}

#[tauri::command]
pub async fn v3_submit_message(session_id: String, text: String) -> Result<Value, String> {
    let base = resolve_gateway_url();
    let token = resolve_gateway_token();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let body = json!({
        "id": format!("desktop-{}", now_millis()),
        "session_id": session_id,
        "epoch": 0,
        "op": {
            "type": "UserTurn",
            "items": [{ "type": "Text", "text": text }]
        }
    });
    let mut req = client.post(format!("{base}/v2/submit")).json(&body);
    if let Some(tok) = token.as_deref() {
        req = req.bearer_auth(tok);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let val: Value = resp
        .json()
        .await
        .unwrap_or_else(|_| json!({ "status": status.as_u16() }));
    if !status.is_success() {
        return Err(val.to_string());
    }
    Ok(val)
}

#[tauri::command]
pub async fn v3_resolve_approval(
    session_id: String,
    approval_id: String,
    allow: bool,
) -> Result<Value, String> {
    let base = resolve_gateway_url();
    let token = resolve_gateway_token();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let body = json!({
        "id": format!("approval-{}", now_millis()),
        "session_id": session_id,
        "epoch": 0,
        "op": {
            "type": "Approve",
            "approval_id": approval_id,
            "decision": if allow { "AllowOnce" } else { "Deny" }
        }
    });
    let mut req = client
        .post(format!("{base}/v2/approvals/resolve"))
        .json(&body);
    if let Some(tok) = token.as_deref() {
        req = req.bearer_auth(tok);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let val: Value = resp
        .json()
        .await
        .unwrap_or_else(|_| json!({ "status": status.as_u16() }));
    if !status.is_success() {
        return Err(val.to_string());
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_hives_omits_status_text_and_keeps_active_flag() {
        let payload = json!({
            "hives": [
                { "id": "h1", "name": "berry", "active": true },
                { "id": "h2", "name": "potatoarmy", "active": false }
            ]
        });
        let hives = parse_hives(&payload);
        assert_eq!(hives.len(), 2);
        assert_eq!(hives[0].name, "berry");
        assert!(hives[0].active);
        assert!(hives[0].activity.is_empty());
        assert_eq!(hives[1].name, "potatoarmy");
        assert!(!hives[1].active);
    }

    #[test]
    fn parse_bots_marks_standby_as_inactive_and_deploying_as_active() {
        let payload = json!({
            "bots": [
                { "id": "b1", "name": "devops", "activity": "deploying" },
                { "id": "b2", "name": "reviewer", "activity": "standby" }
            ]
        });
        let bots = parse_bots(&payload);
        assert_eq!(bots.len(), 2);
        assert!(bots[0].active);
        assert!(!bots[1].active);
    }

    #[test]
    fn parse_sse_activity_normalizes_agent_and_hive_events() {
        let agent = parse_sse_activity(
            r#"{"entityType":"agent","entityId":"a1","name":"researcher","activity":"searching"}"#,
        )
        .expect("agent event");
        assert_eq!(agent.entity_type, "agent");
        assert_eq!(agent.name, "researcher");
        assert_eq!(agent.activity, "searching");
        assert!(agent.active);

        let hive = parse_sse_activity(
            r#"{"entityType":"hive","entityId":"h1","name":"berry","activity":"ignored","active":true}"#,
        )
        .expect("hive event");
        assert_eq!(hive.entity_type, "hive");
        assert_eq!(hive.name, "berry");
        assert!(hive.activity.is_empty());
        assert!(hive.active);
    }

    #[test]
    fn v2_url_and_json_fallbacks_handle_offline_and_wrapped_payloads() {
        assert_eq!(
            build_v2_endpoint_url("http://127.0.0.1:18789/", "/v2/status"),
            "http://127.0.0.1:18789/v2/status"
        );
        assert_eq!(
            build_v2_endpoint_url("http://127.0.0.1:18789", "v2/memory"),
            "http://127.0.0.1:18789/v2/memory"
        );

        assert_eq!(normalize_status_payload(None), Value::Null);
        assert_eq!(normalize_status_payload(Some(json!([1, 2]))), Value::Null);
        let status = json!({
            "ok": true,
            "version": "0.1.0",
            "belief_version": 3,
            "active_session_count": 2,
            "bot_count": 1,
            "hive_count": 1
        });
        assert_eq!(normalize_status_payload(Some(status.clone())), status);

        assert_eq!(extract_json_array(None, "memory"), json!([]));
        assert_eq!(
            extract_json_array(Some(json!({ "other": [1] })), "memory"),
            json!([])
        );
        assert_eq!(
            extract_json_array(Some(json!({ "memory": [{ "id": "m1" }] })), "memory"),
            json!([{ "id": "m1" }])
        );
        assert_eq!(
            extract_json_array(Some(json!([{ "id": "t1" }])), "tasks"),
            json!([{ "id": "t1" }])
        );
    }

    #[test]
    fn v2_cron_and_approvals_extract_wrapped_and_offline_payloads() {
        assert_eq!(extract_json_array(None, "cron"), json!([]));
        assert_eq!(extract_json_array(None, "approvals"), json!([]));
        assert_eq!(
            extract_json_array(
                Some(json!({ "cron": [{ "id": "c1", "schedule": "*/5 * * * *" }] })),
                "cron"
            ),
            json!([{ "id": "c1", "schedule": "*/5 * * * *" }])
        );
        assert_eq!(
            extract_json_array(
                Some(json!({ "approvals": [{ "id": "a1", "verb": "exec" }] })),
                "approvals"
            ),
            json!([{ "id": "a1", "verb": "exec" }])
        );
    }
}
