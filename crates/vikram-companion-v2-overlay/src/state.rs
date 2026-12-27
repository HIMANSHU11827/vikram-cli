//! Companion v2 state machine: absorbs Gateway v2 events, extracts `[emote]` tags,
//! promotes bullet/long replies into the Research Card, tracks background agents, and
//! drives animated teal screen ink.

use crate::sse::{GatewayMsg, PermissionState};
use serde_json::Value;
use vikram_companion_v2::CompanionScene;
use vikram_companion_v2::charts::{ChartCard, ChartKind, default_tone_for_index};
use vikram_companion_v2::ink3d::{Motion3D, MotionKind, Part3D, Shape3D, tone_color};
use vikram_companion_v2::orb::MiniPose;
use vikram_companion_v2::surfaces::{AgentRow, InkShape};
use vikram_companion_v2::theme::{
    BodyForm, ClickPulse, Emote, HitAction, Interaction, LiveViewport, Look, Mood, PlacementMode,
    QuestionPrompt,
};

const BUBBLE_HOLD_MS: u64 = 8_000;
const INK_HOLD_MS: u64 = 20_000;
const ACTIVATED_HOLD_MS: u64 = 180;
const CLICK_PULSE_MS: u64 = 360;

/// A pending `ask.user` question awaiting an answer from the overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingQuestion {
    pub request_id: String,
    pub session_id: String,
    pub question: String,
    pub choices: Vec<String>,
}

/// Connection state of the Gateway v2 SSE stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayStatus {
    Connecting,
    Ready,
    Disconnected(String),
}

/// Live state for Companion v2.
#[derive(Clone, Debug)]
pub struct CompanionState {
    pub mode: PlacementMode,
    pub form: BodyForm,
    pub look: Look,
    pub mood: Mood,
    pub emote: Emote,
    pub active_session: Option<String>,
    pub approval_session: Option<String>,
    pub speech_text: String,
    pub status_tag: Option<String>,
    pub approval: Option<(String, String)>,
    pub ask_user: Option<PendingQuestion>,
    pub research_title: Option<String>,
    pub research_items: Vec<String>,
    pub research_sources: Vec<String>,
    pub card_dismissed: bool,
    pub ask_bar_open: bool,
    pub ask_bar_draft: String,
    pub ask_bar_cursor: usize,
    pub ask_bar_pos: [f32; 2],
    pub bubble_dismissed: bool,
    pub connection_status: Option<GatewayStatus>,
    pub menu_open: bool,
    pub menu_pos: [f32; 2],
    pub permission: Option<PermissionState>,
    pub permission_error: Option<String>,
    pub notch_pos: Option<[f32; 2]>,
    pub pinned_orb: Option<[f32; 2]>,
    pub agents: Vec<AgentRow>,
    pub ink_shapes: Vec<InkShape>,
    pub guide_shapes: Vec<InkShape>,
    pub agent_cursor: Option<([f32; 2], u64)>,
    pub ink_started_ms: u64,
    pub model3d_title: Option<String>,
    pub model3d_parts: Vec<Part3D>,
    pub chart_card: Option<ChartCard>,
    pub map_card: Option<(String, Vec<vikram_companion_v2::world_map::MapHighlight>)>,
    pub live_viewport: Option<LiveViewport>,
    pub live_viewport_at_ms: u64,
    pub done_at_ms: Option<u64>,
    pub voice_level: f32,
    pub voice_level_at_ms: u64,
    pub cursor_pos: Option<[f32; 2]>,
    pub orb_pos: Option<[f32; 2]>,
    pub hovered: Option<HitAction>,
    pub pressed: Option<HitAction>,
    pub activated: Option<HitAction>,
    pub activated_at_ms: Option<u64>,
    pub click_pulse: Option<([f32; 2], u64)>,
}

impl Default for CompanionState {
    fn default() -> Self {
        Self {
            mode: PlacementMode::Cursor,
            form: BodyForm::Sphere,
            look: Look::Vikram,
            mood: Mood::Neutral,
            emote: Emote::None,
            active_session: None,
            approval_session: None,
            speech_text: String::new(),
            status_tag: None,
            approval: None,
            ask_user: None,
            research_title: None,
            research_items: Vec::new(),
            research_sources: Vec::new(),
            card_dismissed: false,
            ask_bar_open: false,
            ask_bar_draft: String::new(),
            ask_bar_cursor: 0,
            ask_bar_pos: [240.0, 200.0],
            bubble_dismissed: false,
            connection_status: None,
            menu_open: false,
            menu_pos: [240.0, 200.0],
            permission: None,
            permission_error: None,
            notch_pos: None,
            pinned_orb: None,
            agents: Vec::new(),
            ink_shapes: Vec::new(),
            guide_shapes: Vec::new(),
            agent_cursor: None,
            ink_started_ms: 0,
            model3d_title: None,
            model3d_parts: Vec::new(),
            chart_card: None,
            map_card: None,
            live_viewport: None,
            live_viewport_at_ms: 0,
            done_at_ms: None,
            voice_level: 0.0,
            voice_level_at_ms: 0,
            cursor_pos: None,
            orb_pos: None,
            hovered: None,
            pressed: None,
            activated: None,
            activated_at_ms: None,
            click_pulse: None,
        }
    }
}

impl CompanionState {
    /// Updates the hovered control; returns `true` when the visual state changed.
    pub fn set_hover(&mut self, hover: Option<HitAction>) -> bool {
        if self.hovered == hover {
            return false;
        }
        self.hovered = hover;
        true
    }

    pub fn press(&mut self, action: HitAction) {
        self.pressed = Some(action);
    }

    pub fn cancel_press(&mut self) {
        self.pressed = None;
    }

    /// Records a completed click for press/activation feedback and the click pulse.
    pub fn activate(&mut self, action: HitAction, pos: [f32; 2], now_ms: u64) {
        self.pressed = None;
        self.activated = Some(action);
        self.activated_at_ms = Some(now_ms);
        self.click_pulse = Some((pos, now_ms));
    }

    pub fn interaction(&self, now_ms: u64) -> Interaction {
        let activated = self
            .activated_at_ms
            .and_then(|at| {
                (now_ms.saturating_sub(at) < ACTIVATED_HOLD_MS).then(|| self.activated.clone())
            })
            .flatten();
        Interaction {
            hovered: self.hovered.clone(),
            pressed: self.pressed.clone(),
            activated,
        }
    }

    pub fn click_pulse_at(&self, now_ms: u64) -> Option<ClickPulse> {
        let (pos, at) = self.click_pulse?;
        let elapsed = now_ms.saturating_sub(at);
        if elapsed >= CLICK_PULSE_MS {
            return None;
        }
        Some(ClickPulse {
            x: pos[0],
            y: pos[1],
            progress: elapsed as f32 / CLICK_PULSE_MS as f32,
        })
    }

    /// Clears the pending `ask.user` card after it is answered or becomes stale.
    pub fn clear_pending_question(&mut self) {
        let had_question = self.ask_user.take().is_some();
        if had_question && self.ask_bar_open && self.ask_bar_draft.trim().is_empty() {
            self.close_ask_bar();
        }
    }

    pub fn open_ask_bar(&mut self, pos: [f32; 2]) {
        self.ask_bar_open = true;
        self.ask_bar_pos = pos;
        self.ask_bar_cursor = self.ask_bar_draft.chars().count();
    }

    pub fn close_ask_bar(&mut self) {
        self.ask_bar_open = false;
    }

    pub fn toggle_ask_bar(&mut self, pos: [f32; 2]) {
        if self.ask_bar_open {
            self.close_ask_bar();
        } else {
            self.open_ask_bar(pos);
        }
    }

    pub fn dismiss_bubble(&mut self) {
        self.bubble_dismissed = true;
    }

    pub fn dismiss_notch_content(&mut self) {
        self.speech_text.clear();
        self.status_tag = None;
        self.done_at_ms = None;
        self.research_title = None;
        self.research_items.clear();
        self.research_sources.clear();
        self.card_dismissed = true;
        self.mood = Mood::Neutral;
        self.emote = Emote::None;
    }

    pub fn dismiss_sidebar(&mut self) {
        self.mode = PlacementMode::Cursor;
        self.pinned_orb = None;
    }

    /// Label displayed in the context menu for the current permission posture.
    pub fn permission_label(&self) -> String {
        if self.permission_error.is_some() {
            return "unavailable".to_owned();
        }
        self.permission
            .as_ref()
            .map(|state| state.label.clone())
            .unwrap_or_else(|| "Accept edit".to_owned())
    }

    /// Applies a `/v2/permissions` response without touching gateway connectivity state.
    pub fn apply_permission_state(&mut self, result: Result<PermissionState, String>) {
        match result {
            Ok(state) => {
                self.permission = Some(state);
                self.permission_error = None;
            }
            Err(err) => {
                self.permission_error = Some(err);
            }
        }
    }

    /// Next posture value in gateway order, wrapping around; `None` until options load.
    pub fn next_permission_value(&self) -> Option<String> {
        let state = self.permission.as_ref()?;
        if state.options.is_empty() {
            return None;
        }
        let current = state
            .options
            .iter()
            .position(|option| option.value == state.permission)
            .unwrap_or(state.options.len() - 1);
        let next = (current + 1) % state.options.len();
        Some(state.options[next].value.clone())
    }

    pub fn absorb(&mut self, msg: GatewayMsg, now_ms: u64) {
        match msg {
            GatewayMsg::Ready => {
                self.connection_status = Some(GatewayStatus::Ready);
            }
            GatewayMsg::Disconnected(err) => {
                self.connection_status = Some(GatewayStatus::Disconnected(err));
            }
            GatewayMsg::Permissions(result) => {
                self.apply_permission_state(result);
            }
            GatewayMsg::Event {
                session_id,
                kind,
                payload,
                ..
            } => self.absorb_event(session_id, kind, payload, now_ms),
        }
    }

    fn absorb_event(&mut self, session_id: String, kind: String, payload: Value, now_ms: u64) {
        match kind.as_str() {
            "turn_started" => {
                self.clear_pending_question();
                if self.active_session.as_deref() != Some(session_id.as_str()) {
                    self.speech_text.clear();
                    self.research_title = None;
                    self.research_items.clear();
                    self.research_sources.clear();
                    self.card_dismissed = false;
                }
                self.bubble_dismissed = false;
                self.active_session = Some(session_id);
                self.done_at_ms = None;
                self.mood = Mood::Thinking;
                self.emote = Emote::None;
                if self.status_tag.is_none() {
                    self.status_tag = Some("thinking...".to_owned());
                }
            }
            "step_started" => {
                if self.active_session.as_deref() != Some(session_id.as_str()) {
                    self.speech_text.clear();
                    self.research_title = None;
                    self.research_items.clear();
                    self.research_sources.clear();
                    self.card_dismissed = false;
                }
                self.bubble_dismissed = false;
                self.active_session = Some(session_id);
                self.done_at_ms = None;
                self.mood = Mood::Thinking;
                self.emote = Emote::None;
                if self.status_tag.is_none() {
                    self.status_tag = Some("thinking...".to_owned());
                }
            }
            "thinking_delta" => {
                self.mood = Mood::Thinking;
            }
            "text_delta" => {
                if self.active_session.as_deref() != Some(session_id.as_str()) {
                    self.speech_text.clear();
                    self.research_title = None;
                    self.research_items.clear();
                    self.research_sources.clear();
                    self.card_dismissed = false;
                    self.active_session = Some(session_id);
                }
                self.done_at_ms = None;
                self.bubble_dismissed = false;
                self.mood = Mood::Speaking;
                self.status_tag = None;
                if let Some(delta) = payload.get("text").and_then(Value::as_str) {
                    self.speech_text.push_str(delta);
                    self.speech_text = extract_emotes(&self.speech_text, &mut self.emote)
                        .trim_start()
                        .to_owned();
                    if !self.card_dismissed {
                        promote_to_research_card(
                            &self.speech_text,
                            &mut self.research_title,
                            &mut self.research_items,
                            &mut self.research_sources,
                        );
                    }
                }
            }
            "tool_call_started" => {
                let tool = payload
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let mut custom_status = false;
                if tool == "draw"
                    && let Some(preview) = payload.get("input_preview").and_then(Value::as_str)
                    && let Ok(v) = serde_json::from_str::<Value>(preview)
                {
                    let shapes = parse_ink_shapes(&v);
                    let chart = parse_chart_card(&v);
                    let map_card = parse_map_card(&v);
                    let parts3d = parse_3d_parts(&v);
                    if !parts3d.is_empty() {
                        self.model3d_parts = parts3d;
                        self.model3d_title = v
                            .get("label")
                            .or_else(|| v.get("say"))
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        self.ink_shapes.clear();
                        self.chart_card = None;
                        self.map_card = None;
                        self.ink_started_ms = now_ms;
                    } else if let Some(chart) = chart {
                        self.chart_card = Some(chart);
                        self.ink_shapes.clear();
                        self.model3d_parts.clear();
                        self.model3d_title = None;
                        self.map_card = None;
                        self.ink_started_ms = now_ms;
                    } else if let Some(map_card) = map_card {
                        self.map_card = Some(map_card);
                        self.ink_shapes.clear();
                        self.model3d_parts.clear();
                        self.model3d_title = None;
                        self.chart_card = None;
                        self.ink_started_ms = now_ms;
                    } else if !shapes.is_empty() {
                        self.ink_shapes = shapes;
                        self.model3d_parts.clear();
                        self.model3d_title = None;
                        self.chart_card = None;
                        self.map_card = None;
                        self.ink_started_ms = now_ms;
                    }
                    if let Some(card) = v.get("card") {
                        if let Some(t) = card.get("title").and_then(Value::as_str) {
                            self.research_title = Some(t.to_owned());
                            self.card_dismissed = false;
                        }
                        if let Some(arr) = card.get("items").and_then(Value::as_array) {
                            let items: Vec<String> = arr
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect();
                            if !items.is_empty() {
                                self.research_items = items;
                            }
                        }
                    }
                    if let Some(cap) = v
                        .get("say")
                        .or_else(|| v.get("label"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        self.status_tag = Some(cap.trim().to_owned());
                        custom_status = true;
                    }
                } else if tool == "plan_steps"
                    && let Some(preview) = payload.get("input_preview").and_then(Value::as_str)
                    && let Ok(v) = serde_json::from_str::<Value>(preview)
                    && let Some(steps) = v.get("steps").and_then(Value::as_array)
                {
                    let items: Vec<String> = steps
                        .iter()
                        .filter_map(|s| s.get("title").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect();
                    if !items.is_empty() {
                        self.research_title = Some("PLAN".to_owned());
                        self.research_items = items;
                        self.card_dismissed = false;
                    }
                } else if tool == "computer.click" {
                    if let Some(preview) = payload.get("input_preview").and_then(Value::as_str)
                        && let Some((x, y)) = parse_cursor_coords(preview)
                    {
                        self.agent_cursor = Some(([x, y], now_ms));
                        self.status_tag = Some("clicking...".to_owned());
                        custom_status = true;
                    }
                } else if tool == "computer.guide" {
                    if let Some(preview) = payload.get("input_preview").and_then(Value::as_str)
                        && let Ok(v) = serde_json::from_str::<Value>(preview)
                        && apply_guide_preview(&mut self.guide_shapes, &v)
                    {
                        self.status_tag = Some("showing on screen...".to_owned());
                        custom_status = true;
                    }
                }
                self.mood = Mood::Thinking;
                if !custom_status {
                    self.status_tag = Some(format!("using {tool}..."));
                }
            }
            "tool_call_completed" => {
                let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(true);
                self.mood = if ok { Mood::Happy } else { Mood::Upset };
                self.status_tag = None;
            }
            "approval_requested" => {
                let req_id = payload
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("apv")
                    .to_owned();
                let tool = payload
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("action");
                let preview = payload.get("preview").and_then(Value::as_str).unwrap_or("");
                self.approval_session = Some(session_id);
                self.approval = Some((req_id, format!("Allow {tool}? {preview}")));
                self.mood = Mood::Upset;
                self.emote = Emote::Ask;
            }
            "approval_resolved" => {
                self.approval = None;
                self.approval_session = None;
                self.emote = Emote::None;
                self.mood = Mood::Neutral;
            }
            "ask_user_requested" => {
                let question = payload
                    .get("question")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|q| !q.is_empty())
                    .unwrap_or("Vikram needs your input.");
                let request_id = payload
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("ask")
                    .to_owned();
                let choices: Vec<String> = payload
                    .get("choices")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(|c| c.trim().to_owned())
                            .filter(|c| !c.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let same_request = self
                    .ask_user
                    .as_ref()
                    .is_some_and(|q| q.request_id == request_id);
                self.ask_user = Some(PendingQuestion {
                    request_id,
                    session_id,
                    question: question.to_owned(),
                    choices,
                });
                if !same_request {
                    self.ask_bar_draft.clear();
                    self.ask_bar_cursor = 0;
                }
                self.open_ask_bar(self.ask_bar_pos);
                self.active_session = self.ask_user.as_ref().map(|q| q.session_id.clone());
                self.emote = Emote::Ask;
                self.mood = Mood::Listening;
                self.status_tag = None;
                self.done_at_ms = None;
                self.bubble_dismissed = false;
            }
            "plan_updated" => {
                if let Some(steps) = payload.get("steps").and_then(Value::as_array) {
                    let items: Vec<String> = steps
                        .iter()
                        .filter_map(|s| s.get("title").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect();
                    if !items.is_empty() {
                        self.research_title = Some("PLAN".to_owned());
                        self.research_items = items;
                        self.card_dismissed = false;
                    }
                }
            }
            "live_viewport_updated" => {
                let width = payload.get("width").and_then(Value::as_u64).unwrap_or(32) as u32;
                let height = payload.get("height").and_then(Value::as_u64).unwrap_or(16) as u32;
                let rgb: Vec<u8> = payload
                    .get("rgb")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_u64)
                            .map(|n| n.min(255) as u8)
                            .collect()
                    })
                    .unwrap_or_default();
                if width > 0 && height > 0 && rgb.len() >= (width * height * 3) as usize {
                    let title = payload
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            payload
                                .get("viewport_kind")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or("browser")
                        .to_owned();
                    self.live_viewport = Some(LiveViewport {
                        title,
                        width,
                        height,
                        rgb,
                    });
                    self.live_viewport_at_ms = now_ms;
                }
            }
            "live_viewport_closed" => {
                self.live_viewport = None;
            }
            "turn_completed" | "turn_finished" => {
                self.clear_pending_question();
                self.done_at_ms = Some(now_ms);
                self.status_tag = None;
                self.agent_cursor = None;
                let outcome = payload
                    .get("outcome")
                    .and_then(|o| o.get("outcome").or(Some(o)))
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                match outcome {
                    "failed" | "cancelled" | "refused" | "budget_exhausted" => {
                        self.mood = Mood::Upset;
                        self.emote = Emote::Error;
                    }
                    _ => {
                        self.mood = Mood::Happy;
                    }
                }
            }
            "error" => {
                self.clear_pending_question();
                self.mood = Mood::Upset;
                self.emote = Emote::Error;
                self.done_at_ms = Some(now_ms);
                if let Some(msg) = payload
                    .get("message")
                    .or_else(|| payload.get("text"))
                    .and_then(Value::as_str)
                {
                    self.speech_text = msg.to_owned();
                }
            }
            "entity_activity" => {
                let id = payload
                    .get("entity_id")
                    .and_then(Value::as_str)
                    .unwrap_or("agent")
                    .to_owned();
                let name = payload
                    .get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned();
                let activity = payload
                    .get("activity")
                    .and_then(Value::as_str)
                    .unwrap_or("working")
                    .to_owned();
                let pose = match activity.as_str() {
                    "completed" | "cancelled" => MiniPose::Done,
                    "failed" => MiniPose::Fail,
                    "waiting_input" | "standby" => MiniPose::Wait,
                    _ => MiniPose::Work,
                };
                let status = payload
                    .get("task")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| activity.clone());
                if let Some(row) = self.agents.iter_mut().find(|a| a.id == id) {
                    row.status = status;
                    row.pose = pose;
                } else {
                    self.agents.push(AgentRow {
                        id,
                        name,
                        status,
                        pose,
                        waiting_approval_id: None,
                        made_files: Vec::new(),
                    });
                }
            }
            "task_changed" | "bot_changed" => {
                let id = payload
                    .get("id")
                    .or_else(|| payload.get("bot_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("agent")
                    .to_owned();
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned();
                let status = payload
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running")
                    .to_owned();
                let pose = match status.as_str() {
                    "done" | "completed" => MiniPose::Done,
                    "failed" | "error" => MiniPose::Fail,
                    "waiting" => MiniPose::Wait,
                    _ => MiniPose::Work,
                };
                let made_files: Vec<String> = payload
                    .get("made_files")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(row) = self.agents.iter_mut().find(|a| a.id == id) {
                    row.status = status;
                    row.pose = pose;
                    if !made_files.is_empty() {
                        row.made_files = made_files;
                    }
                } else {
                    self.agents.push(AgentRow {
                        id,
                        name,
                        status,
                        pose,
                        waiting_approval_id: None,
                        made_files,
                    });
                }
            }
            "voice" => {
                let voice_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
                match voice_type {
                    "state" => match payload.get("state").and_then(Value::as_str) {
                        Some("listening") => {
                            self.mood = Mood::Listening;
                            self.speech_text.clear();
                            self.done_at_ms = None;
                        }
                        Some("processing") | Some("thinking") => {
                            self.mood = Mood::Thinking;
                        }
                        Some("interrupted") => {
                            self.mood = Mood::Neutral;
                        }
                        Some("idle") => {
                            if self.mood == Mood::Listening {
                                self.mood = Mood::Neutral;
                            }
                        }
                        _ => {}
                    },
                    "partial" | "final" => {
                        if let Some(text) = payload.get("text").and_then(Value::as_str) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                self.speech_text = trimmed.to_owned();
                                self.done_at_ms = None;
                                self.mood = if voice_type == "final" {
                                    Mood::Thinking
                                } else {
                                    Mood::Listening
                                };
                            }
                        }
                    }
                    "level" => {
                        if let Some(level) = payload
                            .get("v")
                            .or_else(|| payload.get("level"))
                            .and_then(Value::as_f64)
                            .filter(|level| level.is_finite())
                        {
                            self.voice_level = (level as f32).clamp(0.0, 1.0);
                            self.voice_level_at_ms = now_ms;
                        }
                    }
                    _ => {}
                }
            }
            "live" => {
                if payload.get("on").and_then(Value::as_bool) == Some(false) {
                    self.mood = Mood::Neutral;
                }
            }
            "voice_level" => {
                let raw = payload
                    .get("level")
                    .or_else(|| payload.get("rms"))
                    .or_else(|| payload.get("voice_level"))
                    .and_then(Value::as_f64);
                if let Some(level) = raw
                    && level.is_finite()
                {
                    self.voice_level = (level as f32).clamp(0.0, 1.0);
                    self.voice_level_at_ms = now_ms;
                }
            }
            "pet_frame" => {
                let mood = payload
                    .get("mood")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .map(str::to_ascii_lowercase);
                let mapped = match mood.as_deref() {
                    Some("calm") => Some(Mood::Neutral),
                    Some("listening") => Some(Mood::Listening),
                    Some("thinking" | "working") => Some(Mood::Thinking),
                    Some("alert") => Some(Mood::Upset),
                    Some("happy") => Some(Mood::Happy),
                    Some("sleeping") => Some(Mood::Tired),
                    _ => None,
                };
                if let Some(next_mood) = mapped {
                    let active_streaming = self.mood == Mood::Speaking && self.voice_level > 0.01;
                    let active_turn = self.done_at_ms.is_none()
                        && (self.mood == Mood::Thinking || self.mood == Mood::Speaking);
                    if !active_streaming && !active_turn {
                        self.mood = next_mood;
                    }
                }
            }
            "reminder_due" => {
                let text = payload
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                if let Some(text) = text {
                    let mut emote = Emote::None;
                    let cleaned = extract_emotes(text, &mut emote);
                    self.active_session = Some(session_id);
                    self.research_title = Some("REMINDER".to_owned());
                    self.research_items = vec![cleaned.trim().to_owned()];
                    self.research_sources.clear();
                    self.card_dismissed = false;
                    self.bubble_dismissed = false;
                    self.status_tag = None;
                    self.done_at_ms = None;
                    self.speech_text = cleaned.trim().to_owned();
                    self.mood = Mood::Happy;
                    self.emote = if emote == Emote::None {
                        Emote::Note
                    } else {
                        emote
                    };
                }
            }
            _ => {}
        }
    }

    pub fn tick(&mut self, now_ms: u64) {
        if self
            .activated_at_ms
            .is_some_and(|at| now_ms.saturating_sub(at) >= ACTIVATED_HOLD_MS)
        {
            self.activated = None;
            self.activated_at_ms = None;
        }
        if self
            .click_pulse
            .is_some_and(|(_, at)| now_ms.saturating_sub(at) >= CLICK_PULSE_MS)
        {
            self.click_pulse = None;
        }
        if self
            .agent_cursor
            .is_some_and(|(_, at)| now_ms.saturating_sub(at) >= 4_000)
        {
            self.agent_cursor = None;
        }
        if self.live_viewport.is_some() && now_ms.saturating_sub(self.live_viewport_at_ms) >= 15_000
        {
            self.live_viewport = None;
        }
        if self.voice_level > 0.0 && now_ms.saturating_sub(self.voice_level_at_ms) >= 300 {
            self.voice_level = 0.0;
        }
        if let Some(done) = self.done_at_ms
            && self.voice_level <= 0.01
            && now_ms.saturating_sub(done) >= BUBBLE_HOLD_MS
        {
            self.speech_text.clear();
            self.done_at_ms = None;
            self.mood = Mood::Neutral;
            self.emote = Emote::None;
        }
        if (!self.ink_shapes.is_empty()
            || !self.model3d_parts.is_empty()
            || self.chart_card.is_some()
            || self.map_card.is_some())
            && !self.ask_bar_open
            && now_ms.saturating_sub(self.ink_started_ms) >= INK_HOLD_MS
        {
            self.ink_shapes.clear();
            self.model3d_parts.clear();
            self.model3d_title = None;
            self.chart_card = None;
            self.map_card = None;
        }
    }

    pub fn to_scene(&self, screen_w: f32, screen_h: f32, t: f32, now_ms: u64) -> CompanionScene {
        let (target_x, target_y) = if let Some([px, py]) = self.pinned_orb {
            (px, py)
        } else {
            match (self.mode, self.cursor_pos) {
                (PlacementMode::Cursor, Some([cx, cy])) => (cx + 68.0, cy + 16.0),
                _ => (screen_w - 76.0, screen_h - 76.0),
            }
        };
        let (orb_x, orb_y) = match self.orb_pos {
            Some([ox, oy]) => (ox, oy),
            None => (target_x, target_y),
        };
        let effective_voice = if self.voice_level > 0.01 {
            self.voice_level
        } else if self.mood == Mood::Speaking {
            0.35 + 0.25 * (t * 8.0).sin().abs()
        } else {
            0.0
        };
        let (look_x, look_y) = match self.cursor_pos {
            Some([cx, cy]) => (
                ((cx - orb_x) / 240.0).clamp(-1.0, 1.0),
                ((cy - orb_y) / 240.0).clamp(-1.0, 1.0),
            ),
            None => (0.0, 0.0),
        };
        let ink_progress = if self.ink_shapes.is_empty() {
            0.0
        } else {
            ((now_ms.saturating_sub(self.ink_started_ms)) as f32 / 650.0).clamp(0.05, 1.0)
        };

        let mut bubble_text = if !self.speech_text.trim().is_empty()
            && !self.research_items.is_empty()
            && !self.card_dismissed
        {
            strip_list_lines(&self.speech_text)
        } else {
            self.speech_text.clone()
        };
        if bubble_text.is_empty() && !self.speech_text.trim().is_empty() {
            bubble_text = self.speech_text.clone();
        }
        let (connection_text, connection_ok) = match &self.connection_status {
            None => (String::new(), true),
            Some(GatewayStatus::Connecting) => ("gateway: connecting".to_owned(), true),
            Some(GatewayStatus::Ready) => (String::new(), true),
            Some(GatewayStatus::Disconnected(err)) => {
                let short: String = err.trim().chars().take(40).collect();
                if short.is_empty() {
                    ("gateway offline - retrying".to_owned(), false)
                } else {
                    (format!("gateway offline - retrying ({short})"), false)
                }
            }
        };

        CompanionScene {
            mode: self.mode,
            form: self.form,
            look: self.look,
            mood: self.mood,
            emote: self.emote,
            t,
            voice_level: effective_voice,
            orb_x,
            orb_y,
            orb_radius: 44.0,
            look_x,
            look_y,
            speech_text: if self.bubble_dismissed {
                String::new()
            } else {
                bubble_text
            },
            status_tag: self.status_tag.clone(),
            approval: self.approval.clone(),
            research_title: if self.card_dismissed {
                None
            } else {
                self.research_title.clone()
            },
            research_items: if self.card_dismissed {
                Vec::new()
            } else {
                self.research_items.clone()
            },
            research_sources: self.research_sources.clone(),
            ask_bar_open: self.ask_bar_open,
            ask_bar_draft: self.ask_bar_draft.clone(),
            ask_bar_cursor: self.ask_bar_cursor,
            ask_bar_pos: self.ask_bar_pos,
            bubble_dismissed: self.bubble_dismissed,
            connection_text,
            connection_ok,
            menu_open: self.menu_open,
            menu_pos: self.menu_pos,
            permission_label: self.permission_label(),
            notch_pos: self.notch_pos,
            agents: self.agents.clone(),
            ink_shapes: self.ink_shapes.clone(),
            guide_shapes: self.guide_shapes.clone(),
            ink_progress,
            agent_cursor: self.agent_cursor.map(|([x, y], _)| (x, y)),
            model3d_title: self.model3d_title.clone(),
            model3d_parts: self.model3d_parts.clone(),
            chart_card: self.chart_card.clone(),
            map_card: self.map_card.clone(),
            live_viewport: self.live_viewport.clone(),
            ask_question: self.ask_user.as_ref().map(|q| QuestionPrompt {
                question: q.question.clone(),
                choices: q.choices.clone(),
            }),
            interaction: self.interaction(now_ms),
            click_pulse: self.click_pulse_at(now_ms),
        }
    }
}

fn strip_list_lines(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let t = line.trim();
            !t.starts_with("- ") && !t.starts_with("* ") && !t.starts_with("Sources:")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn extract_emotes(text: &str, out_emote: &mut Emote) -> String {
    let mut cleaned = text.to_owned();
    for (tag, emote) in [
        ("[hype]", Emote::Hype),
        ("[idea]", Emote::Idea),
        ("[note]", Emote::Note),
        ("[ask]", Emote::Ask),
        ("[error]", Emote::Error),
    ] {
        if cleaned.to_ascii_lowercase().contains(tag) {
            *out_emote = emote;
            cleaned = cleaned.replace(tag, "");
        }
    }
    cleaned
}

fn promote_to_research_card(
    text: &str,
    title: &mut Option<String>,
    items: &mut Vec<String>,
    sources: &mut Vec<String>,
) {
    let mut list_items = Vec::new();
    let mut srcs = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(src) = t.strip_prefix("Sources:") {
            srcs.push(src.trim().to_owned());
        } else if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            let clean = item.trim();
            if !clean.is_empty() && !list_items.iter().any(|x| x == clean) {
                list_items.push(clean.to_owned());
            }
        }
    }
    if list_items.len() >= 2 {
        *title = Some("ANSWER".to_owned());
        *items = list_items;
        *sources = srcs;
    }
}

fn parse_chart_card(v: &Value) -> Option<ChartCard> {
    let title = v
        .get("title")
        .or_else(|| v.get("label"))
        .or_else(|| v.get("say"))
        .and_then(Value::as_str)
        .unwrap_or("Diagram")
        .to_owned();

    if let Some(arr) = v.get("bars").and_then(Value::as_array) {
        let items = arr
            .iter()
            .enumerate()
            .filter_map(|(i, it)| {
                let label = it.get("label").and_then(Value::as_str)?.to_owned();
                let val = it.get("value").and_then(Value::as_f64)? as f32;
                let col = it
                    .get("tone")
                    .and_then(Value::as_str)
                    .map(|t| tone_color(Some(t)))
                    .unwrap_or_else(|| default_tone_for_index(i));
                Some((label, val, col))
            })
            .collect::<Vec<_>>();
        if !items.is_empty() {
            return Some(ChartCard {
                title,
                kind: ChartKind::Bars { items },
            });
        }
    }

    if let Some(arr) = v.get("plots").and_then(Value::as_array) {
        let plots = arr
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let lbl = p
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let pts = p
                    .get("points")
                    .and_then(Value::as_array)?
                    .iter()
                    .filter_map(|pt| {
                        let a = pt.as_array()?;
                        Some([a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32])
                    })
                    .collect::<Vec<_>>();
                let col = p
                    .get("tone")
                    .and_then(Value::as_str)
                    .map(|t| tone_color(Some(t)))
                    .unwrap_or_else(|| default_tone_for_index(i));
                (!pts.is_empty()).then_some((lbl, pts, col))
            })
            .collect::<Vec<_>>();
        if !plots.is_empty() {
            return Some(ChartCard {
                title,
                kind: ChartKind::Graph { plots },
            });
        }
    }

    if let Some(nodes_arr) = v.get("nodes").and_then(Value::as_array) {
        let nodes = nodes_arr
            .iter()
            .enumerate()
            .filter_map(|(i, n)| {
                let id = n.get("id").and_then(Value::as_str)?.to_owned();
                let text = n.get("text").and_then(Value::as_str)?.to_owned();
                let col = n
                    .get("tone")
                    .and_then(Value::as_str)
                    .map(|t| tone_color(Some(t)))
                    .unwrap_or_else(|| default_tone_for_index(i));
                Some((id, text, col))
            })
            .collect::<Vec<_>>();
        let links = v
            .get("links")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|l| {
                        Some((
                            l.get("from")?.as_str()?.to_owned(),
                            l.get("to")?.as_str()?.to_owned(),
                            l.get("label").and_then(Value::as_str).map(str::to_owned),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !nodes.is_empty() {
            return Some(ChartCard {
                title,
                kind: ChartKind::Flow { nodes, links },
            });
        }
    }

    if let (Some(cols), Some(rows_arr)) = (
        v.get("columns").and_then(Value::as_array),
        v.get("rows").and_then(Value::as_array),
    ) {
        let columns: Vec<String> = cols
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let rows: Vec<Vec<String>> = rows_arr
            .iter()
            .filter_map(|r| {
                Some(
                    r.as_array()?
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                )
            })
            .collect();
        if !columns.is_empty() {
            return Some(ChartCard {
                title,
                kind: ChartKind::Table { columns, rows },
            });
        }
    }

    if let Some(ev_arr) = v.get("events").and_then(Value::as_array) {
        let events = ev_arr
            .iter()
            .filter_map(|e| {
                Some((
                    e.get("when")?.as_str()?.to_owned(),
                    e.get("text")?.as_str()?.to_owned(),
                ))
            })
            .collect::<Vec<_>>();
        if !events.is_empty() {
            return Some(ChartCard {
                title,
                kind: ChartKind::Timeline { events },
            });
        }
    }

    None
}

fn parse_3d_parts(v: &Value) -> Vec<Part3D> {
    let Some(arr) = v
        .get("model3d")
        .or_else(|| v.get("parts3d"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|p| {
            let shape = Shape3D::parse(p.get("shape")?.as_str()?)?;
            let vec3 = |key: &str, def: [f32; 3]| -> [f32; 3] {
                p.get(key)
                    .and_then(Value::as_array)
                    .map(|a| {
                        [
                            a.first().and_then(Value::as_f64).unwrap_or(def[0] as f64) as f32,
                            a.get(1).and_then(Value::as_f64).unwrap_or(def[1] as f64) as f32,
                            a.get(2).and_then(Value::as_f64).unwrap_or(def[2] as f64) as f32,
                        ]
                    })
                    .unwrap_or(def)
            };
            let motion = p.get("motion").and_then(|m| {
                let kind = match m.get("do")?.as_str()?.trim().to_ascii_lowercase().as_str() {
                    "spin" => MotionKind::Spin,
                    "orbit" => MotionKind::Orbit,
                    "slide" => MotionKind::Slide,
                    "pulse" => MotionKind::Pulse,
                    _ => return None,
                };
                let axis = m
                    .get("axis")
                    .and_then(Value::as_str)
                    .and_then(|s| s.chars().next())
                    .unwrap_or('y');
                let secs = m.get("secs").and_then(Value::as_f64).unwrap_or(4.0) as f32;
                Some(Motion3D {
                    kind,
                    axis,
                    secs,
                    to: [0.0; 3],
                    around: [0.0; 3],
                })
            });
            Some(Part3D {
                shape,
                at: vec3("at", [0.0, 0.0, 0.0]),
                size: vec3("size", [0.6, 0.6, 0.6]),
                rot_deg: vec3("rot", [0.0, 0.0, 0.0]),
                color: tone_color(p.get("tone").and_then(Value::as_str)),
                glass: p.get("glass").and_then(Value::as_bool).unwrap_or(false),
                label: p.get("label").and_then(Value::as_str).map(str::to_owned),
                motion,
            })
        })
        .collect()
}

fn parse_map_card(
    v: &Value,
) -> Option<(String, Vec<vikram_companion_v2::world_map::MapHighlight>)> {
    let arr = v
        .get("countries")
        .or_else(|| v.get("places"))
        .and_then(Value::as_array)?;
    if arr.is_empty() {
        return None;
    }
    let title = v
        .get("title")
        .or_else(|| v.get("label"))
        .or_else(|| v.get("say"))
        .and_then(Value::as_str)
        .unwrap_or("World Map")
        .to_owned();
    let highlights = arr
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            if let Some(name) = item.as_str() {
                Some(vikram_companion_v2::world_map::MapHighlight {
                    name: name.to_owned(),
                    label: None,
                    tone: vikram_companion_v2::charts::default_tone_for_index(i),
                })
            } else {
                let name = item.get("name").and_then(Value::as_str)?;
                Some(vikram_companion_v2::world_map::MapHighlight {
                    name: name.to_owned(),
                    label: item.get("label").and_then(Value::as_str).map(str::to_owned),
                    tone: vikram_companion_v2::ink3d::tone_color(
                        item.get("tone").and_then(Value::as_str),
                    ),
                })
            }
        })
        .collect::<Vec<_>>();
    (!highlights.is_empty()).then_some((title, highlights))
}

/// Parses the `(x, y)` click preview produced by the loop's `computer.click` preview.
fn parse_cursor_coords(preview: &str) -> Option<(f32, f32)> {
    let open = preview.find('(')?;
    let close = preview[open..].find(')')? + open;
    let (xs, ys) = preview[open + 1..close].split_once(',')?;
    let x = xs.trim().parse::<f32>().ok()?;
    let y = ys.trim().parse::<f32>().ok()?;
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

/// Applies a `computer.guide` input preview to the guide overlay shapes.
fn apply_guide_preview(target: &mut Vec<InkShape>, v: &Value) -> bool {
    let action = v
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let label = v
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let num = |key: &str| v.get(key).and_then(Value::as_f64).map(|n| n as f32);
    match action.as_str() {
        "clear" => {
            target.clear();
            true
        }
        "ring" => {
            let (Some(x), Some(y)) = (num("x"), num("y")) else {
                return false;
            };
            let r = num("radius").unwrap_or(32.0).max(8.0);
            target.push(InkShape::Ring { cx: x, cy: y, r });
            if let Some(text) = label {
                target.push(InkShape::Label {
                    x: (x - 40.0).max(8.0),
                    y: (y - r - 34.0).max(8.0),
                    text,
                });
            }
            true
        }
        "rect" => {
            let (Some(x), Some(y)) = (num("x"), num("y")) else {
                return false;
            };
            let w = num("width").unwrap_or(120.0).max(8.0);
            let h = num("height").unwrap_or(60.0).max(8.0);
            target.push(InkShape::Box { x, y, w, h });
            if let Some(text) = label {
                target.push(InkShape::Label {
                    x: x.max(8.0),
                    y: (y - 34.0).max(8.0),
                    text,
                });
            }
            true
        }
        "callout" => {
            let (Some(x), Some(y)) = (num("x"), num("y")) else {
                return false;
            };
            let text = v
                .get("text")
                .and_then(Value::as_str)
                .or(label.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("here")
                .to_owned();
            target.push(InkShape::Label { x, y, text });
            true
        }
        _ => false,
    }
}

fn parse_ink_shapes(v: &Value) -> Vec<InkShape> {
    let mut out = Vec::new();
    collect_ink_shapes(v, &mut out);
    if let Some(beats) = v.get("beats").and_then(Value::as_array) {
        for beat in beats {
            collect_ink_shapes(beat, &mut out);
        }
    }
    out
}

fn collect_ink_shapes(v: &Value, out: &mut Vec<InkShape>) {
    let label_text = v
        .get("label")
        .or_else(|| v.get("say"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(ring) = v.get("ring") {
        let cx = ring.get("cx").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let cy = ring.get("cy").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let r = ring.get("r").and_then(Value::as_f64).unwrap_or(32.0) as f32;
        out.push(InkShape::Ring { cx, cy, r });
        if let Some(txt) = label_text {
            out.push(InkShape::Label {
                x: cx - 50.0,
                y: (cy - r - 28.0).max(12.0),
                text: txt.to_owned(),
            });
        }
    }
    if let Some(b) = v.get("box").or_else(|| v.get("rect")) {
        let x = b.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let y = b.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let w = b.get("w").and_then(Value::as_f64).unwrap_or(80.0) as f32;
        let h = b.get("h").and_then(Value::as_f64).unwrap_or(40.0) as f32;
        out.push(InkShape::Box { x, y, w, h });
        if let Some(txt) = label_text {
            out.push(InkShape::Label {
                x,
                y: (y - 28.0).max(12.0),
                text: txt.to_owned(),
            });
        }
    }
    if let Some(a) = v.get("arrow")
        && let (Some(from), Some(to)) = (
            a.get("from").and_then(Value::as_array),
            a.get("to").and_then(Value::as_array),
        )
    {
        let fx = from.first().and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let fy = from.get(1).and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let tx = to.first().and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let ty = to.get(1).and_then(Value::as_f64).unwrap_or(0.0) as f32;
        out.push(InkShape::Arrow {
            from: [fx, fy],
            to: [tx, ty],
        });
        if let Some(txt) = label_text {
            out.push(InkShape::Label {
                x: (fx + tx) * 0.5 - 40.0,
                y: (fy + ty) * 0.5 - 24.0,
                text: txt.to_owned(),
            });
        }
    }
    if let Some(pts_arr) = v.get("points").and_then(Value::as_array) {
        let pts: Vec<[f32; 2]> = pts_arr
            .iter()
            .filter_map(|p| {
                let a = p.as_array()?;
                Some([a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32])
            })
            .collect();
        if pts.len() >= 2 {
            out.push(InkShape::Polyline(pts));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn absorbs_stream_emotes_and_list_card() {
        let mut st = CompanionState::default();
        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 10,
                kind: "text_delta".into(),
                payload: json!({"text": "[hype] Here you go:\n- First item\n- Second item"}),
            },
            100,
        );
        assert_eq!(st.emote, Emote::Hype);
        assert_eq!(st.research_title.as_deref(), Some("ANSWER"));
        assert_eq!(st.research_items.len(), 2);
    }

    #[test]
    fn connection_status_maps_to_scene_pill() {
        let mut st = CompanionState::default();
        let scene = st.to_scene(1280.0, 720.0, 0.0, 0);
        assert!(scene.connection_text.is_empty());
        assert!(scene.connection_ok);

        st.absorb(GatewayMsg::Ready, 10);
        let scene = st.to_scene(1280.0, 720.0, 0.0, 10);
        assert!(scene.connection_text.is_empty());
        assert!(scene.connection_ok);

        st.connection_status = Some(GatewayStatus::Connecting);
        let scene = st.to_scene(1280.0, 720.0, 0.0, 10);
        assert_eq!(scene.connection_text, "gateway: connecting");
        assert!(scene.connection_ok);

        st.absorb(GatewayMsg::Disconnected("connection refused".into()), 20);
        let scene = st.to_scene(1280.0, 720.0, 0.0, 20);
        assert_eq!(
            scene.connection_text,
            "gateway offline - retrying (connection refused)"
        );
        assert!(!scene.connection_ok);

        st.absorb(GatewayMsg::Disconnected(String::new()), 30);
        let scene = st.to_scene(1280.0, 720.0, 0.0, 30);
        assert_eq!(scene.connection_text, "gateway offline - retrying");
        assert!(!scene.connection_ok);
    }

    #[test]
    fn dismiss_bubble_hides_speech_until_next_text_delta() {
        let mut st = CompanionState::default();
        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 1,
                kind: "text_delta".into(),
                payload: json!({"text": "Hello there"}),
            },
            10,
        );
        assert_eq!(
            st.to_scene(800.0, 600.0, 0.0, 10).speech_text,
            "Hello there"
        );

        st.dismiss_bubble();
        let scene = st.to_scene(800.0, 600.0, 0.0, 10);
        assert!(st.bubble_dismissed);
        assert!(scene.bubble_dismissed);
        assert!(scene.speech_text.is_empty());

        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 2,
                kind: "text_delta".into(),
                payload: json!({"text": " New reply"}),
            },
            20,
        );
        assert!(!st.bubble_dismissed);
        assert_eq!(
            st.to_scene(800.0, 600.0, 0.0, 20).speech_text,
            "Hello there New reply"
        );
    }

    #[test]
    fn dismiss_helpers_clear_overlay_content() {
        let mut st = CompanionState::default();
        st.mode = PlacementMode::Docked;
        st.pinned_orb = Some([100.0, 120.0]);
        st.speech_text = "Answer text".into();
        st.status_tag = Some("thinking...".into());
        st.research_title = Some("ANSWER".into());
        st.research_items = vec!["one".into()];
        st.research_sources = vec!["src".into()];

        st.dismiss_notch_content();
        assert!(st.speech_text.is_empty());
        assert!(st.status_tag.is_none());
        assert!(st.research_title.is_none());
        assert!(st.research_items.is_empty());
        assert!(st.research_sources.is_empty());
        assert!(st.card_dismissed);
        assert_eq!(st.to_scene(800.0, 600.0, 0.0, 0).research_title, None);

        st.dismiss_sidebar();
        assert_eq!(st.mode, PlacementMode::Cursor);
        assert!(st.pinned_orb.is_none());
    }

    #[test]
    fn ask_bar_open_close_toggle_and_cursor() {
        let mut st = CompanionState::default();
        st.ask_bar_draft = "hello".into();
        st.open_ask_bar([42.0, 64.0]);
        assert!(st.ask_bar_open);
        assert_eq!(st.ask_bar_pos, [42.0, 64.0]);
        assert_eq!(st.ask_bar_cursor, 5);

        st.toggle_ask_bar([10.0, 20.0]);
        assert!(!st.ask_bar_open);
        assert_eq!(st.ask_bar_draft, "hello");

        st.toggle_ask_bar([10.0, 20.0]);
        assert!(st.ask_bar_open);
        assert_eq!(st.ask_bar_pos, [10.0, 20.0]);

        st.close_ask_bar();
        assert!(!st.ask_bar_open);
    }
    #[test]
    fn ask_user_request_opens_ask_bar_and_renders_question_card() {
        let mut st = CompanionState::default();
        st.ask_bar_draft = "stale draft".into();
        st.absorb(
            GatewayMsg::Event {
                session_id: "ses-ask".into(),
                ts_ms: 1,
                kind: "ask_user_requested".into(),
                payload: json!({
                    "kind": "ask_user_requested",
                    "request_id": "ask-1",
                    "question": "Which artist should I play?",
                    "choices": ["Daft Punk", "Tame Impala"],
                }),
            },
            10,
        );
        assert!(st.ask_bar_open);
        assert_eq!(st.ask_bar_draft, "");
        let pending = st.ask_user.clone().expect("pending question");
        assert_eq!(pending.request_id, "ask-1");
        assert_eq!(pending.session_id, "ses-ask");
        assert_eq!(pending.choices, vec!["Daft Punk", "Tame Impala"]);

        let scene = st.to_scene(1280.0, 720.0, 0.0, 20);
        let question = scene.ask_question.expect("scene question");
        assert_eq!(question.question, "Which artist should I play?");
        assert_eq!(question.choices.len(), 2);
        assert_eq!(scene.emote, Emote::Ask);
    }

    #[test]
    fn pending_question_clears_on_turn_end_and_is_private_on_answer() {
        let mut st = CompanionState::default();
        let ask = |st: &mut CompanionState| {
            st.absorb(
                GatewayMsg::Event {
                    session_id: "s1".into(),
                    ts_ms: 1,
                    kind: "ask_user_requested".into(),
                    payload: json!({"request_id": "ask-2", "question": "Pick one", "choices": ["A"]}),
                },
                10,
            );
        };
        ask(&mut st);
        st.clear_pending_question();
        assert!(st.ask_user.is_none());
        assert!(!st.ask_bar_open);

        ask(&mut st);
        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 2,
                kind: "turn_completed".into(),
                payload: json!({}),
            },
            20,
        );
        assert!(st.ask_user.is_none());
        assert!(st.to_scene(800.0, 600.0, 0.0, 20).ask_question.is_none());
    }

    #[test]
    fn live_viewport_event_renders_and_expires() {
        let mut st = CompanionState::default();
        let mut rgb = vec![10u8; 32 * 16 * 3];
        for (i, px) in rgb.iter_mut().enumerate() {
            *px = (i % 251) as u8;
        }
        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 1,
                kind: "live_viewport_updated".into(),
                payload: json!({
                    "viewport_kind": "browser",
                    "title": "Example",
                    "width": 32,
                    "height": 16,
                    "rgb": rgb
                }),
            },
            100,
        );
        let scene = st.to_scene(1280.0, 720.0, 0.0, 100);
        let viewport = scene.live_viewport.expect("viewport shown");
        assert_eq!(viewport.title, "Example");
        assert_eq!(viewport.width, 32);
        assert_eq!(viewport.rgb.len(), 32 * 16 * 3);

        st.tick(100 + 15_000);
        assert!(
            st.to_scene(1280.0, 720.0, 0.0, 15_100)
                .live_viewport
                .is_none()
        );

        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 2,
                kind: "live_viewport_closed".into(),
                payload: json!({}),
            },
            16_000,
        );
        assert!(st.live_viewport.is_none());
    }

    #[test]
    fn computer_click_shows_agent_cursor_and_expires() {
        let mut st = CompanionState::default();
        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 1,
                kind: "tool_call_started".into(),
                payload: json!({"tool": "computer.click", "input_preview": "left (320, 180)"}),
            },
            100,
        );
        let scene = st.to_scene(1280.0, 720.0, 0.0, 100);
        assert_eq!(scene.agent_cursor, Some((320.0, 180.0)));
        assert_eq!(st.status_tag.as_deref(), Some("clicking..."));

        st.tick(100 + 4_000);
        assert!(
            st.to_scene(1280.0, 720.0, 0.0, 4_100)
                .agent_cursor
                .is_none()
        );

        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 2,
                kind: "turn_finished".into(),
                payload: json!({"outcome": {"outcome": "completed"}}),
            },
            4_200,
        );
        assert!(st.status_tag.is_none());
        assert_eq!(st.mood, Mood::Happy);
    }

    #[test]
    fn computer_guide_ring_rect_and_clear_render_in_scene() {
        let mut st = CompanionState::default();
        let guide = |st: &mut CompanionState, input: serde_json::Value| {
            st.absorb(
                GatewayMsg::Event {
                    session_id: "s1".into(),
                    ts_ms: 1,
                    kind: "tool_call_started".into(),
                    payload: json!({"tool": "computer.guide", "input_preview": input.to_string()}),
                },
                10,
            );
        };
        guide(
            &mut st,
            json!({"action": "ring", "x": 200, "y": 140, "radius": 36, "label": "button"}),
        );
        let scene = st.to_scene(1280.0, 720.0, 0.0, 10);
        assert!(
            scene.guide_shapes.iter().any(
                |s| matches!(s, InkShape::Ring { cx, cy, .. } if *cx == 200.0 && *cy == 140.0)
            )
        );
        assert!(
            scene
                .guide_shapes
                .iter()
                .any(|s| matches!(s, InkShape::Label { text, .. } if text == "button"))
        );
        assert_eq!(st.status_tag.as_deref(), Some("showing on screen..."));

        guide(&mut st, json!({"action": "clear"}));
        assert!(st.guide_shapes.is_empty());
    }

    #[test]
    fn entity_activity_tracks_agents_and_failed_turn_is_upset() {
        let mut st = CompanionState::default();
        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 1,
                kind: "entity_activity".into(),
                payload: json!({
                    "entity_id": "coder",
                    "display_name": "Coder",
                    "activity": "coding",
                    "task": "editing main.rs"
                }),
            },
            10,
        );
        assert_eq!(st.agents.len(), 1);
        assert_eq!(st.agents[0].name, "Coder");
        assert_eq!(st.agents[0].status, "editing main.rs");
        assert_eq!(st.agents[0].pose, MiniPose::Work);

        st.absorb(
            GatewayMsg::Event {
                session_id: "s1".into(),
                ts_ms: 2,
                kind: "turn_finished".into(),
                payload: json!({"outcome": {"outcome": "failed", "error": "boom"}}),
            },
            20,
        );
        assert_eq!(st.mood, Mood::Upset);
        assert_eq!(st.emote, Emote::Error);
    }

    #[test]
    fn interaction_tracks_hover_press_activate_and_pulse_expiry() {
        let mut st = CompanionState::default();
        assert!(st.set_hover(Some(HitAction::AskBar)));
        assert!(!st.set_hover(Some(HitAction::AskBar)));
        st.press(HitAction::AskBar);
        let inter = st.interaction(100);
        assert_eq!(inter.hovered, Some(HitAction::AskBar));
        assert_eq!(inter.pressed, Some(HitAction::AskBar));
        assert_eq!(inter.activated, None);

        st.activate(HitAction::AskBar, [10.0, 20.0], 100);
        let inter = st.interaction(150);
        assert_eq!(inter.pressed, None);
        assert_eq!(inter.activated, Some(HitAction::AskBar));
        let pulse = st.click_pulse_at(150).expect("pulse active");
        assert_eq!((pulse.x, pulse.y), (10.0, 20.0));

        st.tick(100 + ACTIVATED_HOLD_MS);
        assert_eq!(st.interaction(100 + ACTIVATED_HOLD_MS).activated, None);
        assert!(st.click_pulse_at(100 + ACTIVATED_HOLD_MS).is_some());
        st.tick(100 + CLICK_PULSE_MS);
        assert!(st.click_pulse_at(100 + CLICK_PULSE_MS).is_none());
    }

    fn permission_fixture(current: &str) -> crate::sse::PermissionState {
        crate::sse::PermissionState {
            permission: current.to_owned(),
            label: current.to_owned(),
            options: vec![
                crate::sse::PermissionOption {
                    value: "ask".into(),
                    label: "Ask".into(),
                },
                crate::sse::PermissionOption {
                    value: "accept edit".into(),
                    label: "Accept edit".into(),
                },
                crate::sse::PermissionOption {
                    value: "plan".into(),
                    label: "Plan".into(),
                },
            ],
        }
    }

    #[test]
    fn permissions_absorb_fetch_state_and_cycle_with_wraparound() {
        let mut st = CompanionState::default();
        assert_eq!(st.permission_label(), "Accept edit");
        assert_eq!(st.next_permission_value(), None);

        st.absorb(
            GatewayMsg::Permissions(Ok(permission_fixture("accept edit"))),
            10,
        );
        assert_eq!(st.permission_label(), "accept edit");
        assert!(!matches!(
            st.connection_status,
            Some(GatewayStatus::Disconnected(_))
        ));
        assert_eq!(st.next_permission_value().as_deref(), Some("plan"));

        st.apply_permission_state(Ok(permission_fixture("plan")));
        assert_eq!(st.next_permission_value().as_deref(), Some("ask"));

        st.apply_permission_state(Ok(permission_fixture("ask")));
        assert_eq!(st.next_permission_value().as_deref(), Some("accept edit"));
    }

    #[test]
    fn permission_errors_do_not_mark_gateway_offline() {
        let mut st = CompanionState::default();
        st.absorb(GatewayMsg::Permissions(Ok(permission_fixture("plan"))), 10);
        st.absorb(
            GatewayMsg::Permissions(Err("HTTP 403: forbidden".into())),
            20,
        );
        assert_eq!(st.permission_label(), "unavailable");
        assert!(st.connection_status.is_none());

        st.apply_permission_state(Ok(permission_fixture("accept edit")));
        assert_eq!(st.permission_label(), "accept edit");
        assert!(st.permission_error.is_none());
    }

    #[test]
    fn voice_level_clamps_and_decays_after_stale() {
        let mut st = CompanionState::default();
        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 1,
                kind: "voice_level".into(),
                payload: json!({"level": 1.7}),
            },
            100,
        );
        assert_eq!(st.voice_level, 1.0);
        let scene = st.to_scene(800.0, 600.0, 0.0, 100);
        assert!((scene.voice_level - 1.0).abs() < f32::EPSILON);

        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 2,
                kind: "voice_level".into(),
                payload: json!({"level": "not-a-number"}),
            },
            200,
        );
        assert_eq!(st.voice_level, 1.0);
        assert_eq!(st.voice_level_at_ms, 100);

        st.tick(399);
        assert_eq!(st.voice_level, 1.0);
        st.tick(400);
        assert_eq!(st.voice_level, 0.0);

        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 3,
                kind: "voice_level".into(),
                payload: json!({"rms": -0.4}),
            },
            500,
        );
        assert_eq!(st.voice_level, 0.0);
    }

    #[test]
    fn voice_events_track_listening_partial_and_processing_state() {
        let mut st = CompanionState::default();
        let event = |payload: Value| GatewayMsg::Event {
            session_id: "companion".into(),
            ts_ms: 1,
            kind: "voice".into(),
            payload,
        };
        st.absorb(event(json!({"type": "state", "state": "listening"})), 100);
        assert_eq!(st.mood, Mood::Listening);
        st.absorb(event(json!({"type": "partial", "text": "hel"})), 120);
        assert_eq!(st.mood, Mood::Listening);
        assert_eq!(st.speech_text, "hel");
        st.absorb(event(json!({"type": "final", "text": "hello vikram"})), 150);
        assert_eq!(st.mood, Mood::Thinking);
        assert_eq!(st.speech_text, "hello vikram");
        st.absorb(event(json!({"type": "state", "state": "interrupted"})), 180);
        assert_eq!(st.mood, Mood::Neutral);
    }

    #[test]
    fn pet_frame_maps_mood_but_preserves_active_turn() {
        let mut st = CompanionState::default();
        for (raw, expected) in [
            ("calm", Mood::Neutral),
            ("listening", Mood::Listening),
            ("thinking", Mood::Thinking),
            ("working", Mood::Thinking),
            ("alert", Mood::Upset),
            ("happy", Mood::Happy),
            ("sleeping", Mood::Tired),
        ] {
            st.mood = Mood::Neutral;
            st.done_at_ms = None;
            st.absorb(
                GatewayMsg::Event {
                    session_id: "companion".into(),
                    ts_ms: 1,
                    kind: "pet_frame".into(),
                    payload: json!({"mood": raw}),
                },
                10,
            );
            assert_eq!(st.mood, expected, "{raw}");
        }

        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 2,
                kind: "text_delta".into(),
                payload: json!({"text": "Speaking"}),
            },
            20,
        );
        st.voice_level = 0.6;
        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 3,
                kind: "pet_frame".into(),
                payload: json!({"mood": "sleeping"}),
            },
            30,
        );
        assert_eq!(st.mood, Mood::Speaking);

        st.voice_level = 0.0;
        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 4,
                kind: "turn_finished".into(),
                payload: json!({}),
            },
            40,
        );
        assert_eq!(st.mood, Mood::Happy);
        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 5,
                kind: "pet_frame".into(),
                payload: json!({"mood": "calm"}),
            },
            50,
        );
        assert_eq!(st.mood, Mood::Neutral);
    }

    #[test]
    fn reminder_due_sets_persistent_card_and_speech() {
        let mut st = CompanionState::default();
        st.research_sources.push("old".to_owned());
        st.card_dismissed = true;
        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 1,
                kind: "reminder_due".into(),
                payload: json!({"text": "  [hype] Stand up and stretch  "}),
            },
            1_000,
        );
        assert_eq!(st.active_session.as_deref(), Some("companion"));
        assert_eq!(st.research_title.as_deref(), Some("REMINDER"));
        assert_eq!(st.research_items, vec!["Stand up and stretch".to_owned()]);
        assert!(st.research_sources.is_empty());
        assert!(!st.card_dismissed);
        assert!(!st.bubble_dismissed);
        assert_eq!(st.mood, Mood::Happy);
        assert_eq!(st.emote, Emote::Hype);

        let scene = st.to_scene(800.0, 600.0, 0.0, 1_000);
        assert_eq!(scene.research_title.as_deref(), Some("REMINDER"));
        assert_eq!(scene.speech_text, "Stand up and stretch");

        st.tick(21_000);
        let scene = st.to_scene(800.0, 600.0, 0.0, 21_000);
        assert_eq!(st.research_title.as_deref(), Some("REMINDER"));
        assert_eq!(st.research_items, vec!["Stand up and stretch".to_owned()]);
        assert_eq!(scene.speech_text, "Stand up and stretch");
        assert_eq!(st.mood, Mood::Happy);

        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 2,
                kind: "reminder_due".into(),
                payload: json!({"text": "   "}),
            },
            22_000,
        );
        assert_eq!(st.research_title.as_deref(), Some("REMINDER"));
        assert_eq!(st.research_items.len(), 1);

        st.dismiss_bubble();
        assert!(
            st.to_scene(800.0, 600.0, 0.0, 22_000)
                .speech_text
                .is_empty()
        );
    }

    #[test]
    fn greeting_speaks_then_holds_bubble_before_neutral() {
        let mut st = CompanionState::default();
        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 1,
                kind: "text_delta".into(),
                payload: json!({"text": "Hi, I'm Vikram."}),
            },
            100,
        );
        assert_eq!(st.mood, Mood::Speaking);
        assert_eq!(
            st.to_scene(800.0, 600.0, 0.0, 100).speech_text,
            "Hi, I'm Vikram."
        );

        st.absorb(
            GatewayMsg::Event {
                session_id: "companion".into(),
                ts_ms: 2,
                kind: "turn_finished".into(),
                payload: json!({}),
            },
            200,
        );
        assert_eq!(st.mood, Mood::Happy);
        assert_eq!(
            st.to_scene(800.0, 600.0, 0.0, 200).speech_text,
            "Hi, I'm Vikram."
        );

        st.tick(200 + BUBBLE_HOLD_MS + 1_000);
        assert_eq!(st.mood, Mood::Neutral);
        assert!(
            st.to_scene(800.0, 600.0, 0.0, 200 + BUBBLE_HOLD_MS + 1_000)
                .speech_text
                .is_empty()
        );
    }

    #[test]
    fn both_mode_scene_forwards_notch_position_and_permission_label() {
        let mut st = CompanionState {
            mode: PlacementMode::Both,
            notch_pos: Some([420.0, 260.0]),
            ..CompanionState::default()
        };
        st.apply_permission_state(Ok(permission_fixture("plan")));
        let scene = st.to_scene(1280.0, 720.0, 0.0, 10);
        assert_eq!(scene.mode, PlacementMode::Both);
        assert_eq!(scene.notch_pos, Some([420.0, 260.0]));
        assert_eq!(scene.permission_label, "plan");
    }
}
