//! Pure state transitions: `reduce(&mut UiState, Input, now_ms) -> Vec<Command>`.
//!
//! No I/O, no clocks, no threads: the host feeds inputs and forwards returned commands to the
//! gateway worker.

use crate::events;
use crate::gateway::protocol::parse_permissions_payload;
use crate::geom::clamp_float_pos;
use crate::input::{KeyInput, MAX_EDITOR_CHARS, PointerButton, TextEditor, hit_at};
use crate::model::{
    ActionKind, CardAction, CardKind, Connection, DragState, Focus, GatewayUpdate, HitTarget, Mode,
    PendingAction, PermissionsState, PressedState, UiState, is_auth_error,
};

#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Tick,
    Gateway(GatewayUpdate),
    Key(KeyInput),
    PointerMotion {
        x: f32,
        y: f32,
    },
    PointerLeave,
    PointerButton {
        button: PointerButton,
        pressed: bool,
        x: f32,
        y: f32,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    RetryGateway,
    FetchPermissions {
        action_id: u64,
    },
    Submit {
        action_id: u64,
        submission_id: String,
        session_id: String,
        text: String,
    },
    Interrupt {
        action_id: u64,
        submission_id: String,
        session_id: String,
    },
    ResolveApproval {
        action_id: u64,
        submission_id: String,
        session_id: String,
        request_id: String,
        allow_once: bool,
    },
    AnswerAsk {
        action_id: u64,
        submission_id: String,
        session_id: String,
        request_id: String,
        answer: String,
    },
    SetPermission {
        action_id: u64,
        permission: String,
    },
    Quit,
}

const COMPANION_SESSION: &str = "companion";

/// Smooths a voice level with a 40ms attack and 180ms release envelope.
pub fn smooth_level(current: f32, target: f32, dt_ms: u64) -> f32 {
    let cur = current.clamp(0.0, 1.0);
    let tgt = target.clamp(0.0, 1.0);
    let tau = if tgt > cur { 40.0 } else { 180.0 };
    let alpha = 1.0 - (-(dt_ms as f32) / tau).exp();
    (cur + (tgt - cur) * alpha).clamp(0.0, 1.0)
}

/// Applies one input and returns the commands the host should perform.
pub fn reduce(state: &mut UiState, input: Input, now_ms: u64) -> Vec<Command> {
    state.now_ms = now_ms;
    let mut cmds = Vec::new();
    match input {
        Input::Tick => tick(state, now_ms),
        Input::Gateway(update) => handle_gateway(state, update, now_ms, &mut cmds),
        Input::Key(key) => handle_key(state, key, &mut cmds),
        Input::PointerMotion { x, y } => handle_motion(state, x, y),
        Input::PointerLeave => {
            if state.drag.is_none() {
                state.hover = None;
            }
        }
        Input::PointerButton {
            button,
            pressed,
            x,
            y,
        } => handle_pointer(state, button, pressed, x, y, &mut cmds),
    }
    normalize_focus(state);
    state.recompute_mood(now_ms);
    cmds
}

fn tick(state: &mut UiState, now_ms: u64) {
    let dt = match state.last_tick_ms {
        Some(prev) => now_ms.saturating_sub(prev).min(1_000),
        None => 16,
    };
    state.last_tick_ms = Some(now_ms);
    if let Connection::Reconnecting {
        next_retry_in_ms, ..
    } = &mut state.connection
    {
        *next_retry_in_ms = next_retry_in_ms.saturating_sub(dt);
    }
    // Voice level decays smoothly once the stream has been quiet for ~300ms.
    let target = if now_ms.saturating_sub(state.voice_last_ms) <= 300 {
        state.voice_level
    } else {
        0.0
    };
    state.level_env = smooth_level(state.level_env, target, dt);
    if state.level_env < 0.001 {
        state.level_env = 0.0;
    }
}

fn handle_gateway(
    state: &mut UiState,
    update: GatewayUpdate,
    now_ms: u64,
    cmds: &mut Vec<Command>,
) {
    match update {
        GatewayUpdate::Connection(conn) => {
            let became_live = conn == Connection::Live && state.connection != Connection::Live;
            state.connection = conn;
            if became_live && state.gateway_configured {
                state.permissions.error = None;
                state.permissions.disabled = false;
                state.permission_row_error = None;
                if !state.permissions.loading {
                    request_permissions(state, cmds);
                }
            }
        }
        GatewayUpdate::Event(ev) => events::apply(state, &ev, now_ms),
        GatewayUpdate::ActionDone { action_id, result } => {
            handle_action_done(state, action_id, result, cmds);
        }
    }
}

fn apply_permission_error(state: &mut UiState, error: String) {
    state.permissions.loading = false;
    state.permissions.attempted = true;
    state.permissions.error = Some(error.clone());
    state.permission_row_error = Some(error.clone());
    if is_auth_error(&error) {
        state.permissions.disabled = true;
    }
}

fn handle_action_done(
    state: &mut UiState,
    action_id: u64,
    result: Result<serde_json::Value, String>,
    cmds: &mut Vec<Command>,
) {
    let Some(pending) = state.pending_actions.remove(&action_id) else {
        return;
    };
    match pending.kind {
        ActionKind::Submit => {
            if let Err(error) = result {
                state.shuttle_error = Some(error);
                if state.shuttle_draft.is_blank()
                    && let Some(prompt) = pending.prompt
                {
                    state.shuttle_draft = TextEditor::from_text(prompt);
                }
                state.shuttle_open = true;
                state.index_open = false;
                state.focus = Focus::Shuttle;
            } else if !state.shuttle_open && state.first_question_id().is_none() {
                state.focus = Focus::None;
            }
        }
        ActionKind::Interrupt => {
            if let Err(error) = result {
                state.shuttle_error = Some(error);
            }
        }
        ActionKind::Allow | ActionKind::Deny => {
            let request_id = pending.request_id.unwrap_or_default();
            match result {
                Ok(_) => events::remove_card(state, &request_id),
                Err(error) => {
                    if let Some(card) = state.card_mut(&request_id) {
                        card.busy = None;
                        card.error = Some(error);
                    }
                }
            }
        }
        ActionKind::Answer => {
            let request_id = pending.request_id.unwrap_or_default();
            match result {
                Ok(_) => events::remove_card(state, &request_id),
                Err(error) => {
                    if let Some(card) = state.card_mut(&request_id) {
                        card.busy = None;
                        card.error = Some(error);
                    }
                }
            }
        }
        ActionKind::FetchPermissions => match result {
            Ok(value) => match parse_permissions_payload(&value) {
                Ok(data) => {
                    state.permissions = PermissionsState {
                        data: Some(data),
                        error: None,
                        loading: false,
                        disabled: false,
                        attempted: true,
                    };
                    state.permission_row_error = None;
                }
                Err(error) => apply_permission_error(state, error),
            },
            Err(error) => apply_permission_error(state, error),
        },
        ActionKind::SetPermission => match result {
            Ok(_) => {
                // Re-fetch so the chip reflects the server's actual posture.
                state.permissions.loading = true;
                let id = state.next_action_id();
                state.pending_actions.insert(
                    id,
                    PendingAction {
                        kind: ActionKind::FetchPermissions,
                        request_id: None,
                        prompt: None,
                        session_id: None,
                        allow: false,
                        answer: None,
                    },
                );
                cmds.push(Command::FetchPermissions { action_id: id });
            }
            Err(error) => apply_permission_error(state, error),
        },
    }
}

fn request_permissions(state: &mut UiState, cmds: &mut Vec<Command>) {
    if !state.gateway_configured {
        state.permission_row_error = Some("No gateway configured".to_owned());
        return;
    }
    if state.permissions.loading {
        return;
    }
    state.permissions.loading = true;
    state.permissions.attempted = true;
    state.permissions.error = None;
    state.permissions.disabled = false;
    state.permission_row_error = None;
    let id = state.next_action_id();
    state.pending_actions.insert(
        id,
        PendingAction {
            kind: ActionKind::FetchPermissions,
            request_id: None,
            prompt: None,
            session_id: None,
            allow: false,
            answer: None,
        },
    );
    cmds.push(Command::FetchPermissions { action_id: id });
}

fn on_permission(state: &mut UiState, cmds: &mut Vec<Command>) {
    if !state.gateway_configured {
        state.permission_row_error = Some("No gateway configured".to_owned());
        return;
    }
    if state.permissions.loading {
        return;
    }
    if matches!(state.connection, Connection::Fatal { .. }) {
        state.permissions.error = None;
        state.permissions.disabled = false;
        state.permission_row_error = None;
        cmds.push(Command::RetryGateway);
        return;
    }
    if state.permissions.disabled || state.permissions.data.is_none() {
        request_permissions(state, cmds);
        return;
    }
    let Some(next) = state.permissions.next_value() else {
        request_permissions(state, cmds);
        return;
    };
    state.permissions.loading = true;
    state.permissions.error = None;
    state.permission_row_error = None;
    let id = state.next_action_id();
    state.pending_actions.insert(
        id,
        PendingAction {
            kind: ActionKind::SetPermission,
            request_id: None,
            prompt: None,
            session_id: None,
            allow: false,
            answer: None,
        },
    );
    cmds.push(Command::SetPermission {
        action_id: id,
        permission: next,
    });
}

fn submit_prompt(state: &mut UiState, cmds: &mut Vec<Command>) {
    if state.shuttle_draft.is_blank() {
        return;
    }
    if !state.gateway_configured {
        state.shuttle_error = Some("No gateway configured; actions are disabled.".to_owned());
        return;
    }
    let prompt = state.shuttle_draft.text().trim().to_owned();
    let submission_id = state.next_submission_id(state.now_ms);
    let action_id = state.next_action_id();
    state.pending_actions.insert(
        action_id,
        PendingAction {
            kind: ActionKind::Submit,
            request_id: None,
            prompt: Some(prompt.clone()),
            session_id: Some(COMPANION_SESSION.to_owned()),
            allow: false,
            answer: None,
        },
    );
    state.shuttle_draft.clear();
    state.shuttle_open = false;
    state.shuttle_error = None;
    cmds.push(Command::Submit {
        action_id,
        submission_id,
        session_id: COMPANION_SESSION.to_owned(),
        text: prompt,
    });
}

fn interrupt(state: &mut UiState, cmds: &mut Vec<Command>) {
    if !state.turn_active {
        return;
    }
    if !state.gateway_configured {
        state.shuttle_error = Some("No gateway configured; actions are disabled.".to_owned());
        return;
    }
    if state
        .pending_actions
        .values()
        .any(|p| p.kind == ActionKind::Interrupt)
    {
        return;
    }
    let submission_id = state.next_submission_id(state.now_ms);
    let action_id = state.next_action_id();
    state.pending_actions.insert(
        action_id,
        PendingAction {
            kind: ActionKind::Interrupt,
            request_id: None,
            prompt: None,
            session_id: Some(COMPANION_SESSION.to_owned()),
            allow: false,
            answer: None,
        },
    );
    cmds.push(Command::Interrupt {
        action_id,
        submission_id,
        session_id: COMPANION_SESSION.to_owned(),
    });
}

fn resolve_approval(state: &mut UiState, cmds: &mut Vec<Command>, request_id: &str, allow: bool) {
    let configured = state.gateway_configured;
    let Some(card) = state.card_mut(request_id) else {
        return;
    };
    if !matches!(card.kind, CardKind::Approval { .. }) || card.busy.is_some() {
        return;
    }
    if !configured {
        card.error = Some("No gateway configured; actions are disabled.".to_owned());
        return;
    }
    let session_id = if card.session_id.trim().is_empty() {
        COMPANION_SESSION.to_owned()
    } else {
        card.session_id.clone()
    };
    card.busy = Some(if allow {
        CardAction::Allow
    } else {
        CardAction::Deny
    });
    card.error = None;
    let submission_id = state.next_submission_id(state.now_ms);
    let action_id = state.next_action_id();
    state.pending_actions.insert(
        action_id,
        PendingAction {
            kind: if allow {
                ActionKind::Allow
            } else {
                ActionKind::Deny
            },
            request_id: Some(request_id.to_owned()),
            prompt: None,
            session_id: Some(session_id.clone()),
            allow,
            answer: None,
        },
    );
    cmds.push(Command::ResolveApproval {
        action_id,
        submission_id,
        session_id,
        request_id: request_id.to_owned(),
        allow_once: allow,
    });
}

fn send_answer(
    state: &mut UiState,
    cmds: &mut Vec<Command>,
    request_id: &str,
    answer: String,
    action: CardAction,
) {
    let configured = state.gateway_configured;
    let Some(card) = state.card_mut(request_id) else {
        return;
    };
    if !card.is_question() || card.busy.is_some() {
        return;
    }
    if answer.trim().is_empty() {
        return;
    }
    if !configured {
        card.error = Some("No gateway configured; actions are disabled.".to_owned());
        return;
    }
    let session_id = if card.session_id.trim().is_empty() {
        COMPANION_SESSION.to_owned()
    } else {
        card.session_id.clone()
    };
    card.busy = Some(action);
    card.error = None;
    let submission_id = state.next_submission_id(state.now_ms);
    let action_id = state.next_action_id();
    state.pending_actions.insert(
        action_id,
        PendingAction {
            kind: ActionKind::Answer,
            request_id: Some(request_id.to_owned()),
            prompt: None,
            session_id: Some(session_id.clone()),
            allow: false,
            answer: Some(answer.clone()),
        },
    );
    cmds.push(Command::AnswerAsk {
        action_id,
        submission_id,
        session_id,
        request_id: request_id.to_owned(),
        answer,
    });
}

fn answer_choice(state: &mut UiState, cmds: &mut Vec<Command>, request_id: &str, index: usize) {
    let Some(choice) = state
        .question_card(request_id)
        .and_then(|card| match &card.kind {
            CardKind::Question { choices, .. } => choices.get(index).cloned(),
            _ => None,
        })
    else {
        return;
    };
    send_answer(
        state,
        cmds,
        request_id,
        choice,
        CardAction::AnswerChoice(index),
    );
}

fn submit_answer(state: &mut UiState, cmds: &mut Vec<Command>, request_id: &str) {
    let Some(card) = state.question_card(request_id) else {
        return;
    };
    let CardKind::Question { answer, .. } = &card.kind else {
        return;
    };
    let text = answer.text().trim().to_owned();
    if text.is_empty() {
        return;
    }
    send_answer(state, cmds, request_id, text, CardAction::AnswerText);
}

pub fn toggle_presence(state: &mut UiState) {
    state.shuttle_open = !state.shuttle_open;
    if state.shuttle_open {
        state.index_open = false;
        state.focus = Focus::Shuttle;
    } else {
        state.shuttle_error = None;
        state.focus = state
            .first_question_id()
            .map(Focus::Card)
            .unwrap_or(Focus::None);
    }
}

fn toggle_index(state: &mut UiState, cmds: &mut Vec<Command>) {
    state.index_open = !state.index_open;
    if state.index_open {
        if state.gateway_configured
            && !state.permissions.attempted
            && !state.permissions.loading
            && state.connection.is_live()
        {
            request_permissions(state, cmds);
        }
    } else {
        normalize_focus(state);
    }
}

fn normalize_focus(state: &mut UiState) {
    match &state.focus {
        Focus::Shuttle if state.shuttle_open => return,
        Focus::Card(id) if state.question_card(id).is_some() => return,
        _ => {}
    }
    state.focus = if state.shuttle_open {
        Focus::Shuttle
    } else if let Some(id) = state.first_question_id() {
        Focus::Card(id)
    } else {
        Focus::None
    };
}

fn handle_motion(state: &mut UiState, x: f32, y: f32) {
    if state.mode == Mode::Float && state.drag.is_some() {
        let cluster = state.cluster_size;
        let viewport = state.viewport;
        let current = state.current_float_pos();
        let Some(drag) = state.drag.as_mut() else {
            return;
        };
        // Pointer coordinates are surface-local; moving the window under the pointer by the
        // same delta keeps the mark glued to the cursor while it is dragged.
        let dx = x - drag.last_x;
        let dy = y - drag.last_y;
        if dx.abs() < 0.01 && dy.abs() < 0.01 {
            return;
        }
        drag.last_x = x;
        drag.last_y = y;
        drag.acc_x += dx;
        drag.acc_y += dy;
        let target = clamp_float_pos(
            (drag.start_pos.0 + drag.acc_x, drag.start_pos.1 + drag.acc_y),
            cluster,
            viewport,
        );
        if (target.0 - current.0).abs() + (target.1 - current.1).abs() > 0.01 {
            drag.moved = true;
            state.float_pos = Some(target);
        }
        state.hover = Some(HitTarget::Presence);
        return;
    }
    state.hover = hit_at(&state.hits, x, y);
}

fn handle_pointer(
    state: &mut UiState,
    button: PointerButton,
    pressed: bool,
    x: f32,
    y: f32,
    cmds: &mut Vec<Command>,
) {
    if !pressed {
        state.pressed = None;
        if button == PointerButton::Left
            && let Some(drag) = state.drag.take()
        {
            if !drag.moved {
                toggle_presence(state);
            }
            state.hover = Some(HitTarget::Presence);
        }
        return;
    }
    if button == PointerButton::Right {
        if let Some(target) = hit_at(&state.hits, x, y)
            && matches!(target, HitTarget::Presence | HitTarget::MenuButton)
        {
            toggle_index(state, cmds);
        }
        return;
    }
    let Some(target) = hit_at(&state.hits, x, y) else {
        state.index_open = false;
        return;
    };
    state.pressed = Some(PressedState {
        target: target.clone(),
        x,
        y,
    });
    if matches!(target, HitTarget::Presence) && state.mode == Mode::Float {
        let origin = state.current_float_pos();
        state.float_pos = Some(origin);
        state.drag = Some(DragState {
            start_pos: origin,
            last_x: x,
            last_y: y,
            acc_x: 0.0,
            acc_y: 0.0,
            moved: false,
        });
        return;
    }
    let mut activated = activate_target(state, target, state.now_ms);
    cmds.append(&mut activated);
}

/// Applies a semantic click on a hit target (used by the web UI bridge and tests).
pub fn activate_target(state: &mut UiState, target: HitTarget, now_ms: u64) -> Vec<Command> {
    state.now_ms = now_ms;
    let mut cmds = Vec::new();
    match target {
        HitTarget::Presence => toggle_presence(state),
        HitTarget::MenuButton => toggle_index(state, &mut cmds),
        HitTarget::ShuttleInput => {
            if state.shuttle_open {
                state.focus = Focus::Shuttle;
            }
        }
        HitTarget::SendOrStop => {
            if state.turn_active {
                interrupt(state, &mut cmds);
            } else {
                submit_prompt(state, &mut cmds);
            }
        }
        HitTarget::IndexAsk => {
            state.index_open = false;
            state.shuttle_open = true;
            state.focus = Focus::Shuttle;
        }
        HitTarget::IndexStop => {
            interrupt(state, &mut cmds);
            state.index_open = false;
        }
        HitTarget::IndexPermission => on_permission(state, &mut cmds),
        HitTarget::IndexLook => {
            state.look = state.look.next();
        }
        HitTarget::IndexForm => {
            state.form = state.form.next();
            state.avatar = crate::model::Avatar::from_form(state.form);
        }
        HitTarget::IndexMode => {
            state.mode = state.mode.next();
        }
        HitTarget::IndexAvatar => {
            state.avatar = state.avatar.next();
        }
        HitTarget::IndexQuit => cmds.push(Command::Quit),
        HitTarget::ApprovalAllow(id) => resolve_approval(state, &mut cmds, &id, true),
        HitTarget::ApprovalDeny(id) => resolve_approval(state, &mut cmds, &id, false),
        HitTarget::QuestionChoice { request_id, index } => {
            answer_choice(state, &mut cmds, &request_id, index);
        }
        HitTarget::QuestionInput(id) => {
            if state.question_card(&id).is_some() {
                state.focus = Focus::Card(id);
            }
        }
        HitTarget::QuestionSubmit(id) => submit_answer(state, &mut cmds, &id),
        HitTarget::CardDismiss(id) => {
            if state.card(&id).is_some_and(|c| c.kind.is_notice()) {
                events::remove_card(state, &id);
            }
        }
    }
    normalize_focus(state);
    state.recompute_mood(now_ms);
    cmds
}

fn handle_key(state: &mut UiState, key: KeyInput, cmds: &mut Vec<Command>) {
    normalize_focus(state);
    if key == KeyInput::CtrlC {
        interrupt(state, cmds);
        return;
    }
    if key == KeyInput::Escape {
        match state.focus.clone() {
            Focus::Shuttle => {
                if !state.shuttle_draft.is_empty() {
                    state.shuttle_draft.clear();
                    state.shuttle_error = None;
                } else {
                    state.shuttle_open = false;
                    state.shuttle_error = None;
                    normalize_focus(state);
                }
            }
            Focus::Card(_) | Focus::None => {
                state.index_open = false;
            }
        }
        return;
    }
    if key == KeyInput::Tab {
        let ring = focus_ring(state);
        if ring.len() > 1 {
            let idx = ring.iter().position(|f| *f == state.focus).unwrap_or(0);
            state.focus = ring[(idx + 1) % ring.len()].clone();
        }
        return;
    }
    match state.focus.clone() {
        Focus::Shuttle => match key {
            KeyInput::Enter { shift: false } => submit_prompt(state, cmds),
            KeyInput::Enter { shift: true } => {
                state.shuttle_draft.apply_edit(key, MAX_EDITOR_CHARS);
            }
            other => {
                if state.shuttle_draft.apply_edit(other, MAX_EDITOR_CHARS) {
                    state.shuttle_error = None;
                }
            }
        },
        Focus::Card(id) => match key {
            KeyInput::Enter { shift: false } => submit_answer(state, cmds, &id),
            other => {
                let Some(card) = state.question_card_mut(&id) else {
                    return;
                };
                if card.busy.is_some() {
                    return;
                }
                let CardKind::Question { answer, .. } = &mut card.kind else {
                    return;
                };
                if answer.apply_edit(other, MAX_EDITOR_CHARS) {
                    card.error = None;
                }
            }
        },
        Focus::None => {}
    }
}

fn focus_ring(state: &UiState) -> Vec<Focus> {
    let mut ring = Vec::new();
    if state.shuttle_open {
        ring.push(Focus::Shuttle);
    }
    for card in &state.cards {
        if card.is_question() {
            ring.push(Focus::Card(card.request_id.clone()));
        }
    }
    ring
}
