//! JSON bridge between the Rust core and the Loom web UI (HTML/CSS/JS).
//!
//! The Rust core owns state and gateway commands; the webview owns pixels, layout and
//! pointer/keyboard input. `snapshot` serializes [`UiState`] for the page and
//! [`parse_message`] turns page messages (`postMessage(JSON.stringify(...))`) into actions.

use serde_json::{Value, json};

use crate::input::{KeyInput, TextEditor};
use crate::model::{Card, CardAction, CardKind, Connection, Focus, HitTarget, UiState};
use crate::reducer::{self, Command, activate_target};

/// An action posted by the web UI to the native host.
#[derive(Clone, Debug, PartialEq)]
pub enum BridgeAction {
    Ready,
    Size { w: f64, h: f64 },
    Click { target: HitTarget },
    Send { text: String },
    Answer { request_id: String, text: String },
    Key { key: String },
    DragStart,
    DragMove { dx: f64, dy: f64 },
    DragEnd,
}

fn card_action_key(action: CardAction) -> &'static str {
    match action {
        CardAction::Allow => "allow",
        CardAction::Deny => "deny",
        CardAction::AnswerChoice(_) => "choice",
        CardAction::AnswerText => "text",
    }
}

fn card_json(card: &Card) -> Value {
    let busy = card.busy.map(card_action_key);
    let error = card.error.clone();
    match &card.kind {
        CardKind::Approval { tool, preview } => json!({
            "request_id": card.request_id,
            "kind": "approval",
            "tool": tool,
            "preview": preview,
            "busy": busy,
            "error": error,
        }),
        CardKind::Question {
            question,
            choices,
            answer,
        } => json!({
            "request_id": card.request_id,
            "kind": "question",
            "question": question,
            "choices": choices,
            "answer": answer.text(),
            "answer_cursor": answer.cursor_char(),
            "busy": busy,
            "error": error,
        }),
        CardKind::Notice { title, text } => json!({
            "request_id": card.request_id,
            "kind": "notice",
            "title": title,
            "text": text,
            "busy": busy,
            "error": error,
        }),
    }
}

fn connection_detail(state: &UiState) -> Option<(String, &'static str)> {
    match &state.connection {
        Connection::Fatal { reason } => {
            Some((format!("Stream error: {reason}"), "negative"))
        }
        Connection::Reconnecting {
            attempt, reason, ..
        } => Some((
            format!("Reconnecting ({attempt}): {reason}"),
            "negative",
        )),
        _ => None,
    }
}

/// Serializes the current UI state for the page.
pub fn snapshot(state: &UiState) -> Value {
    let (conn_state, conn_reason, conn_attempt, conn_next_retry) = match &state.connection {
        Connection::NoGateway => ("no_gateway", String::new(), 0u32, 0u64),
        Connection::Connecting => ("connecting", String::new(), 0u32, 0u64),
        Connection::Live => ("live", String::new(), 0u32, 0u64),
        Connection::Reconnecting {
            attempt,
            next_retry_in_ms,
            reason,
        } => (
            "reconnecting",
            reason.clone(),
            *attempt,
            *next_retry_in_ms,
        ),
        Connection::Fatal { reason } => ("fatal", reason.clone(), 0u32, 0u64),
    };
    let conn_role = match &state.connection {
        Connection::Live => "positive",
        Connection::NoGateway | Connection::Connecting => "muted",
        Connection::Reconnecting { .. } | Connection::Fatal { .. } => "negative",
    };
    let detail = connection_detail(state);
    let focus = match &state.focus {
        Focus::None => json!({ "kind": "none" }),
        Focus::Shuttle => json!({ "kind": "shuttle" }),
        Focus::Card(id) => json!({ "kind": "card", "id": id }),
    };
    let cards: Vec<Value> = state.cards.iter().map(card_json).collect();
    json!({
        "seq": state.seq,
        "mode": state.mode.name(),
        "form": state.form.name(),
        "look": state.look.name(),
        "avatar": state.avatar.name(),
        "avatar_label": state.avatar.label(),
        "avatars": crate::model::Avatar::ALL
            .iter()
            .map(|a| json!({ "id": a.name(), "label": a.label() }))
            .collect::<Vec<_>>(),
        "mood": state.mood.label(),
        "mood_key": format!("{:?}", state.mood).to_ascii_lowercase(),
        "level": state.level_env,
        "voice_level": state.voice_level,
        "gateway_configured": state.gateway_configured,
        "connection": {
            "state": conn_state,
            "label": state.connection.pill_label(),
            "reason": conn_reason,
            "attempt": conn_attempt,
            "next_retry_ms": conn_next_retry,
            "offline": state.connection.is_offline(),
            "fatal": matches!(state.connection, Connection::Fatal { .. }),
            "role": conn_role,
            "detail": detail.as_ref().map(|(d, _)| d.clone()).unwrap_or_default(),
            "detail_role": detail.as_ref().map(|(_, r)| *r).unwrap_or("muted"),
        },
        "permissions": {
            "label": state.permissions.chip_label(),
            "row_value": if matches!(state.connection, Connection::Fatal { .. }) {
                "Retry".to_owned()
            } else {
                state.permissions.row_value()
            },
            "disabled": state.permissions.disabled,
            "loading": state.permissions.loading,
            "error": state.permissions.error.clone().unwrap_or_default(),
            "row_error": state.permission_row_error.clone().unwrap_or_default(),
        },
        "cloth_visible": state.cloth_visible(),
        "cloth_status": state.cloth_status(),
        "caption": state.caption,
        "streaming": state.streaming,
        "turn_active": state.turn_active,
        "activity": state.activity.clone().unwrap_or_default(),
        "shuttle_open": state.shuttle_open,
        "shuttle_text": state.shuttle_draft.text(),
        "shuttle_error": state.shuttle_error.clone().unwrap_or_default(),
        "index_open": state.index_open,
        "focus": focus,
        "cards": cards,
    })
}

/// Parses a page→host message. Accepts a JSON string or an already-parsed value.
pub fn parse_message(raw: &str) -> Result<BridgeAction, String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| format!("invalid JSON message: {e}"))?;
    parse_message_value(&v)
}

pub fn parse_message_value(v: &Value) -> Result<BridgeAction, String> {
    let ty = v
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "message missing string `type`".to_owned())?;
    match ty {
        "ready" => Ok(BridgeAction::Ready),
        "size" => {
            let w = v.get("w").and_then(Value::as_f64).unwrap_or(0.0);
            let h = v.get("h").and_then(Value::as_f64).unwrap_or(0.0);
            if !w.is_finite() || !h.is_finite() || w < 1.0 || h < 1.0 || w > 4000.0 || h > 4000.0 {
                return Err("size message needs finite w/h in 1..4000".to_owned());
            }
            Ok(BridgeAction::Size { w, h })
        }
        "click" => {
            let target = v
                .get("target")
                .ok_or_else(|| "click message missing `target`".to_owned())?;
            Ok(BridgeAction::Click {
                target: parse_target(target)?,
            })
        }
        "send" => {
            let text = v
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "send message missing string `text`".to_owned())?;
            Ok(BridgeAction::Send {
                text: text.to_owned(),
            })
        }
        "answer" => {
            let request_id = v
                .get("request_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "answer message missing string `request_id`".to_owned())?;
            let text = v
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "answer message missing string `text`".to_owned())?;
            Ok(BridgeAction::Answer {
                request_id: request_id.to_owned(),
                text: text.to_owned(),
            })
        }
        "key" => {
            let key = v
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "key message missing string `key`".to_owned())?;
            Ok(BridgeAction::Key {
                key: key.to_owned(),
            })
        }
        "drag_start" => Ok(BridgeAction::DragStart),
        "drag" => {
            let dx = v.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = v.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
            if !dx.is_finite() || !dy.is_finite() {
                return Err("drag message needs finite dx/dy".to_owned());
            }
            Ok(BridgeAction::DragMove { dx, dy })
        }
        "drag_end" => Ok(BridgeAction::DragEnd),
        other => Err(format!("unknown message type `{other}`")),
    }
}

fn parse_target(v: &Value) -> Result<HitTarget, String> {
    if let Some(name) = v.as_str() {
        return match name {
            "presence" => Ok(HitTarget::Presence),
            "menu" => Ok(HitTarget::MenuButton),
            "shuttle_input" => Ok(HitTarget::ShuttleInput),
            "send_or_stop" => Ok(HitTarget::SendOrStop),
            "index_ask" => Ok(HitTarget::IndexAsk),
            "index_stop" => Ok(HitTarget::IndexStop),
            "index_permission" => Ok(HitTarget::IndexPermission),
            "index_look" => Ok(HitTarget::IndexLook),
            "index_form" => Ok(HitTarget::IndexForm),
            "index_mode" => Ok(HitTarget::IndexMode),
            "index_avatar" => Ok(HitTarget::IndexAvatar),
            "index_quit" => Ok(HitTarget::IndexQuit),
            other => Err(format!("unknown target `{other}`")),
        };
    }
    let obj = v
        .as_object()
        .ok_or_else(|| "target must be a string or object".to_owned())?;
    if let Some(id) = obj.get("approval_allow").and_then(Value::as_str) {
        return Ok(HitTarget::ApprovalAllow(id.to_owned()));
    }
    if let Some(id) = obj.get("approval_deny").and_then(Value::as_str) {
        return Ok(HitTarget::ApprovalDeny(id.to_owned()));
    }
    if let Some(id) = obj.get("question_input").and_then(Value::as_str) {
        return Ok(HitTarget::QuestionInput(id.to_owned()));
    }
    if let Some(id) = obj.get("question_submit").and_then(Value::as_str) {
        return Ok(HitTarget::QuestionSubmit(id.to_owned()));
    }
    if let Some(id) = obj.get("card_dismiss").and_then(Value::as_str) {
        return Ok(HitTarget::CardDismiss(id.to_owned()));
    }
    if let Some(choice) = obj.get("question_choice").and_then(Value::as_object) {
        let request_id = choice
            .get("request_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "question_choice needs `request_id`".to_owned())?;
        let index = choice
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| "question_choice needs numeric `index`".to_owned())?;
        return Ok(HitTarget::QuestionChoice {
            request_id: request_id.to_owned(),
            index: index as usize,
        });
    }
    Err("unknown target object".to_owned())
}

/// Applies a page action to the core state and returns gateway/host commands.
/// Host-only actions (size, drag) are no-ops here.
pub fn apply_action(state: &mut UiState, action: BridgeAction, now_ms: u64) -> Vec<Command> {
    match action {
        BridgeAction::Click { target } => activate_target(state, target, now_ms),
        BridgeAction::Send { text } => {
            state.now_ms = now_ms;
            state.shuttle_open = true;
            state.index_open = false;
            state.shuttle_draft = TextEditor::from_text(text);
            state.focus = Focus::Shuttle;
            activate_target(state, HitTarget::SendOrStop, now_ms)
        }
        BridgeAction::Answer { request_id, text } => {
            state.now_ms = now_ms;
            let mut touched = false;
            if let Some(card) = state.cards.iter_mut().find(|c| c.request_id == request_id)
                && let CardKind::Question { answer, .. } = &mut card.kind
            {
                answer.set_text(text);
                touched = true;
            }
            if !touched {
                return Vec::new();
            }
            activate_target(state, HitTarget::QuestionSubmit(request_id), now_ms)
        }
        BridgeAction::Key { key } if key == "escape" => reducer::reduce(
            state,
            reducer::Input::Key(KeyInput::Escape),
            now_ms,
        ),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Form, Look, Mode};

    fn state() -> UiState {
        UiState::new(Mode::Docked, Form::Knot, Look::Weft, false)
    }

    #[test]
    fn snapshot_contains_core_fields() {
        let s = state();
        let v = snapshot(&s);
        assert_eq!(v["mode"], "docked");
        assert_eq!(v["form"], "knot");
        assert_eq!(v["look"], "weft");
        assert_eq!(v["avatar"], "hybrid-core");
        assert_eq!(v["avatar_label"], "Hybrid Core");
        assert_eq!(v["mood"], "REST");
        assert_eq!(v["connection"]["label"], "No gateway configured");
        assert_eq!(v["permissions"]["label"], "Unavailable");
        assert_eq!(v["cloth_visible"], false);
        assert!(v["cards"].as_array().unwrap().is_empty());
    }

    #[test]
    fn parses_clicks_send_answer_and_drag() {
        assert_eq!(
            parse_message(r#"{"type":"click","target":"presence"}"#).unwrap(),
            BridgeAction::Click {
                target: HitTarget::Presence
            }
        );
        assert_eq!(
            parse_message(
                r#"{"type":"click","target":{"question_choice":{"request_id":"r1","index":2}}}"#
            )
            .unwrap(),
            BridgeAction::Click {
                target: HitTarget::QuestionChoice {
                    request_id: "r1".to_owned(),
                    index: 2
                }
            }
        );
        assert_eq!(
            parse_message(r#"{"type":"send","text":"hi"}"#).unwrap(),
            BridgeAction::Send {
                text: "hi".to_owned()
            }
        );
        assert_eq!(
            parse_message(r#"{"type":"answer","request_id":"q","text":"42"}"#).unwrap(),
            BridgeAction::Answer {
                request_id: "q".to_owned(),
                text: "42".to_owned()
            }
        );
        assert_eq!(
            parse_message(r#"{"type":"drag","dx":3.5,"dy":-2}"#).unwrap(),
            BridgeAction::DragMove { dx: 3.5, dy: -2.0 }
        );
        assert_eq!(
            parse_message(r#"{"type":"click","target":"index_avatar"}"#).unwrap(),
            BridgeAction::Click {
                target: HitTarget::IndexAvatar
            }
        );
        assert_eq!(
            parse_message(r#"{"type":"click","target":"index_mode"}"#).unwrap(),
            BridgeAction::Click {
                target: HitTarget::IndexMode
            }
        );
        assert_eq!(
            parse_message(r#"{"type":"size","w":360,"h":56}"#).unwrap(),
            BridgeAction::Size {
                w: 360.0,
                h: 56.0
            }
        );
    }

    #[test]
    fn rejects_unknown_messages_and_targets() {
        assert!(parse_message("not json").is_err());
        assert!(parse_message(r#"{"type":"bogus"}"#).is_err());
        assert!(parse_message(r#"{"type":"click","target":"nope"}"#).is_err());
        assert!(parse_message(r#"{"type":"size","w":0,"h":10}"#).is_err());
    }

    #[test]
    fn send_without_gateway_surfaces_shuttle_error_and_stays_open() {
        let mut s = state();
        let cmds = apply_action(
            &mut s,
            BridgeAction::Send {
                text: "hello".to_owned(),
            },
            100,
        );
        assert!(cmds.is_empty());
        assert!(s.shuttle_open);
        assert!(
            s.shuttle_error
                .as_deref()
                .unwrap_or("")
                .contains("No gateway configured")
        );
        let v = snapshot(&s);
        assert!(v["shuttle_error"].as_str().unwrap().contains("No gateway configured"));
        assert!(v["shuttle_open"].as_bool().unwrap());
    }
}
