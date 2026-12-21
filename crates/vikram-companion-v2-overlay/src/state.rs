//! Companion v2 state machine: absorbs Gateway v2 events, extracts `[emote]` tags,
//! promotes bullet/long replies into the Research Card, tracks background agents, and
//! drives animated teal screen ink.

use crate::sse::GatewayMsg;
use serde_json::Value;
use vikram_companion_v2::CompanionScene;
use vikram_companion_v2::charts::{ChartCard, ChartKind, default_tone_for_index};
use vikram_companion_v2::ink3d::{Motion3D, MotionKind, Part3D, Shape3D, tone_color};
use vikram_companion_v2::orb::MiniPose;
use vikram_companion_v2::surfaces::{AgentRow, InkShape};
use vikram_companion_v2::theme::{BodyForm, Emote, Look, Mood, PlacementMode};

const BUBBLE_HOLD_MS: u64 = 8_000;
const INK_HOLD_MS: u64 = 20_000;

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
    pub research_title: Option<String>,
    pub research_items: Vec<String>,
    pub research_sources: Vec<String>,
    pub card_dismissed: bool,
    pub ask_bar_open: bool,
    pub ask_bar_draft: String,
    pub ask_bar_pos: [f32; 2],
    pub menu_open: bool,
    pub menu_pos: [f32; 2],
    pub pinned_orb: Option<[f32; 2]>,
    pub agents: Vec<AgentRow>,
    pub ink_shapes: Vec<InkShape>,
    pub ink_started_ms: u64,
    pub model3d_title: Option<String>,
    pub model3d_parts: Vec<Part3D>,
    pub chart_card: Option<ChartCard>,
    pub map_card: Option<(String, Vec<vikram_companion_v2::world_map::MapHighlight>)>,
    pub done_at_ms: Option<u64>,
    pub voice_level: f32,
    pub cursor_pos: Option<[f32; 2]>,
    pub orb_pos: Option<[f32; 2]>,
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
            research_title: None,
            research_items: Vec::new(),
            research_sources: Vec::new(),
            card_dismissed: false,
            ask_bar_open: false,
            ask_bar_draft: String::new(),
            ask_bar_pos: [240.0, 200.0],
            menu_open: false,
            menu_pos: [240.0, 200.0],
            pinned_orb: None,
            agents: Vec::new(),
            ink_shapes: Vec::new(),
            ink_started_ms: 0,
            model3d_title: None,
            model3d_parts: Vec::new(),
            chart_card: None,
            map_card: None,
            done_at_ms: None,
            voice_level: 0.0,
            cursor_pos: None,
            orb_pos: None,
        }
    }
}

impl CompanionState {
    pub fn absorb(&mut self, msg: GatewayMsg, now_ms: u64) {
        let GatewayMsg::Event {
            session_id,
            kind,
            payload,
            ..
        } = msg
        else {
            return;
        };

        match kind.as_str() {
            "turn_started" | "step_started" => {
                if self.active_session.as_deref() != Some(session_id.as_str()) {
                    self.speech_text.clear();
                    self.research_title = None;
                    self.research_items.clear();
                    self.research_sources.clear();
                    self.card_dismissed = false;
                }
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
                }
                self.mood = Mood::Thinking;
                self.status_tag = Some(format!("using {tool}..."));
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
                let preview = payload
                    .get("preview")
                    .and_then(Value::as_str)
                    .unwrap_or("");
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
            "turn_completed" | "turn_finished" => {
                self.done_at_ms = Some(now_ms);
                self.status_tag = None;
                self.mood = Mood::Happy;
            }
            "error" => {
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
            _ => {}
        }
    }

    pub fn tick(&mut self, now_ms: u64) {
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

        let mut bubble_text = if !self.speech_text.trim().is_empty() && !self.research_items.is_empty() && !self.card_dismissed {
            strip_list_lines(&self.speech_text)
        } else {
            self.speech_text.clone()
        };
        if bubble_text.is_empty() && !self.speech_text.trim().is_empty() {
            bubble_text = self.speech_text.clone();
        }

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
            speech_text: bubble_text,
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
            ask_bar_pos: self.ask_bar_pos,
            menu_open: self.menu_open,
            menu_pos: self.menu_pos,
            agents: self.agents.clone(),
            ink_shapes: self.ink_shapes.clone(),
            ink_progress,
            model3d_title: self.model3d_title.clone(),
            model3d_parts: self.model3d_parts.clone(),
            chart_card: self.chart_card.clone(),
            map_card: self.map_card.clone(),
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
}
