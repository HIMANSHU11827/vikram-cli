//! Pure mapping from gateway v2 events onto [`UiState`].

use serde_json::Value;

use crate::input::TextEditor;
use crate::model::{
    Card, CardKind, Emote, GatewayEvent, MAX_ACTIVITY_CHARS, MAX_CAPTION_RAW_CHARS,
    MAX_CARD_TEXT_CHARS, MAX_CARDS, MAX_CHOICES, MAX_PREVIEW_CHARS, Mood, UiState, keep_tail_chars,
    strip_emotes, truncate_chars,
};

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn apply_voice_level(state: &mut UiState, raw: f64, now_ms: u64) {
    if !raw.is_finite() {
        return;
    }
    state.voice_level = raw.clamp(0.0, 1.0) as f32;
    state.voice_last_ms = now_ms;
}

/// Applies one gateway event. Returns nothing; unknown kinds are ignored safely.
pub fn apply(state: &mut UiState, ev: &GatewayEvent, now_ms: u64) {
    let p = &ev.payload;
    match ev.kind.as_str() {
        "turn_started" => {
            state.turn_active = true;
            state.streaming = true;
            state.turn_mood = Mood::Thinking;
            state.caption_raw.clear();
            state.caption.clear();
            state.caption_session = Some(ev.session_id.clone());
            state.emote_mood = None;
            state.activity = None;
        }
        "step_started" => {
            state.turn_active = true;
            let step = match p.get("step") {
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            state.activity = Some(if step.is_empty() {
                "working".to_owned()
            } else {
                format!("step {step}")
            });
        }
        "thinking_delta" => {
            // Thinking text is deliberately never displayed.
            state.turn_active = true;
            if !state.streaming {
                state.turn_mood = Mood::Thinking;
            }
        }
        "text_delta" => {
            let Some(text) = p.get("text").and_then(Value::as_str) else {
                return;
            };
            state.turn_active = true;
            state.streaming = true;
            state.turn_mood = Mood::Thinking;
            state.activity = None;
            state.caption_raw.push_str(text);
            keep_tail_chars(&mut state.caption_raw, MAX_CAPTION_RAW_CHARS);
            state.caption_session = Some(ev.session_id.clone());
            let (visible, emote) = strip_emotes(&state.caption_raw);
            state.caption = visible;
            state.emote_mood = emote.and_then(Emote::mood);
        }
        "tool_call_started" | "tool_call_completed" => {
            if ev.kind == "tool_call_completed" {
                if p.get("ok").and_then(Value::as_bool) == Some(false) {
                    state.activity = Some("tool call failed".to_owned());
                }
                return;
            }
            state.turn_active = true;
            let tool = str_field(p, "tool").unwrap_or("tool");
            let summary = str_field(p, "summary");
            let label = match tool {
                "plan_steps" => "planning steps".to_owned(),
                "draw" => "sketching".to_owned(),
                _ => summary
                    .map(str::to_owned)
                    .unwrap_or_else(|| tool.to_owned()),
            };
            state.activity = Some(truncate_chars(&label, MAX_ACTIVITY_CHARS));
        }
        "turn_finished" | "turn_completed" => {
            let outcome = str_field(p, "outcome").unwrap_or("completed");
            state.turn_active = false;
            state.streaming = false;
            state.activity = None;
            match outcome {
                "completed" => {
                    state.turn_mood = Mood::Neutral;
                }
                "cancelled" => {
                    state.turn_mood = Mood::Neutral;
                }
                "failed" | "refused" | "budget_exhausted" => {
                    state.turn_mood = Mood::Concerned;
                    state.pet_mood = Mood::Concerned;
                }
                _ => {
                    state.turn_mood = Mood::Neutral;
                }
            }
        }
        "error" => {
            let message = str_field(p, "message").unwrap_or("Something went wrong");
            state.turn_active = false;
            state.streaming = false;
            state.activity = None;
            state.turn_mood = Mood::Concerned;
            state.pet_mood = Mood::Concerned;
            push_notice(
                state,
                "ERROR",
                &truncate_chars(message, MAX_CARD_TEXT_CHARS),
                None,
                now_ms,
            );
        }
        "approval_requested" => {
            let Some(request_id) = str_field(p, "request_id") else {
                return;
            };
            let tool = truncate_chars(str_field(p, "tool").unwrap_or("tool"), 80);
            let preview = truncate_chars(
                p.get("preview")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim(),
                MAX_PREVIEW_CHARS,
            );
            let session_id = str_field(p, "session_id").unwrap_or("companion").to_owned();
            if let Some(card) = state.card_mut(request_id) {
                if !matches!(card.kind, CardKind::Approval { .. }) {
                    return;
                }
                card.session_id = session_id;
                card.kind = CardKind::Approval { tool, preview };
                card.error = None;
                return;
            }
            push_card(
                state,
                Card {
                    request_id: request_id.to_owned(),
                    session_id,
                    kind: CardKind::Approval { tool, preview },
                    created_ms: now_ms,
                    busy: None,
                    error: None,
                },
            );
        }
        "approval_resolved" | "ask_user_resolved" => {
            let Some(request_id) = str_field(p, "request_id") else {
                return;
            };
            remove_card(state, request_id);
        }
        "ask_user_requested" => {
            let Some(request_id) = str_field(p, "request_id") else {
                return;
            };
            let question = truncate_chars(
                str_field(p, "question").unwrap_or("Vikram has a question."),
                MAX_CARD_TEXT_CHARS,
            );
            let choices: Vec<String> = p
                .get("choices")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .take(MAX_CHOICES)
                        .map(|s| truncate_chars(s, 240))
                        .collect()
                })
                .unwrap_or_default();
            let session_id = str_field(p, "session_id").unwrap_or("companion").to_owned();
            if let Some(card) = state.card_mut(request_id) {
                if let CardKind::Question {
                    question: q,
                    choices: c,
                    ..
                } = &mut card.kind
                {
                    *q = question;
                    *c = choices;
                    card.session_id = session_id;
                }
                return;
            }
            push_card(
                state,
                Card {
                    request_id: request_id.to_owned(),
                    session_id,
                    kind: CardKind::Question {
                        question,
                        choices,
                        answer: TextEditor::new(),
                    },
                    created_ms: now_ms,
                    busy: None,
                    error: None,
                },
            );
        }
        "voice" => {
            let kind = str_field(p, "type").unwrap_or_default();
            match kind {
                "state" => {
                    let voice_state = str_field(p, "state")
                        .or_else(|| str_field(p, "text"))
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    state.voice_listening = matches!(
                        voice_state.as_str(),
                        "listening" | "recording" | "capturing" | "hearing"
                    );
                    if !state.voice_listening && voice_state.is_empty() {
                        state.voice_listening = false;
                    }
                }
                "level" => {
                    let level = p
                        .get("level")
                        .or_else(|| p.get("v"))
                        .and_then(Value::as_f64)
                        .or_else(|| {
                            p.get("v")
                                .and_then(Value::as_str)
                                .and_then(|s| s.trim().parse::<f64>().ok())
                        });
                    if let Some(level) = level {
                        apply_voice_level(state, level, now_ms);
                    }
                }
                "final" => {
                    state.voice_listening = false;
                }
                "partial" => {}
                _ => {
                    if let Some(level) = p.get("v").and_then(Value::as_f64) {
                        apply_voice_level(state, level, now_ms);
                    }
                }
            }
        }
        "voice_level" => {
            if let Some(level) = p
                .get("level")
                .or_else(|| p.get("v"))
                .and_then(Value::as_f64)
            {
                apply_voice_level(state, level, now_ms);
            }
        }
        "live" => {}
        "pet_frame" => {
            state.pet_mood = Mood::from_pet_frame(str_field(p, "mood").unwrap_or("neutral"));
        }
        "companion_say" => {
            let text = truncate_chars(
                str_field(p, "text").unwrap_or_default(),
                MAX_CARD_TEXT_CHARS,
            );
            if text.is_empty() {
                return;
            }
            if let Some(mood) = str_field(p, "mood").and_then(Mood::from_companion_mood)
                && mood != Mood::Attention
            {
                state.pet_mood = mood;
            }
            push_notice(state, "VIKRAM", &text, None, now_ms);
        }
        "reminder_due" => {
            let text = truncate_chars(
                str_field(p, "text").unwrap_or("Reminder due"),
                MAX_CARD_TEXT_CHARS,
            );
            let commitment = str_field(p, "commitment_id");
            let explicit = commitment.map(|id| format!("reminder-{id}"));
            push_notice(state, "REMINDER", &text, explicit, now_ms);
        }
        "task_updated" => {
            let title = str_field(p, "title").unwrap_or("task");
            let task_state = str_field(p, "state").unwrap_or("updated");
            let mut line = format!("task {task_state}: {title}");
            if let Some(err) = str_field(p, "error") {
                line.push_str(" — ");
                line.push_str(err);
            }
            state.activity = Some(truncate_chars(&line, MAX_ACTIVITY_CHARS));
        }
        "entity_activity" => {
            let label = str_field(p, "summary")
                .or_else(|| str_field(p, "label"))
                .or_else(|| str_field(p, "description"))
                .or_else(|| str_field(p, "text"))
                .map(str::to_owned)
                .or_else(|| {
                    let subject = str_field(p, "entity")
                        .or_else(|| str_field(p, "name"))
                        .or_else(|| str_field(p, "kind"));
                    let verb = str_field(p, "action").or_else(|| str_field(p, "state"));
                    match (subject, verb) {
                        (Some(s), Some(v)) => Some(format!("{s} {v}")),
                        (Some(s), None) => Some(s.to_owned()),
                        (None, Some(v)) => Some(v.to_owned()),
                        (None, None) => None,
                    }
                })
                .unwrap_or_else(|| "activity".to_owned());
            state.activity = Some(truncate_chars(&label, MAX_ACTIVITY_CHARS));
        }
        _ => {}
    }
}

/// Adds a card honoring the bounded card queue. Questions are preferred survivors.
pub fn push_card(state: &mut UiState, card: Card) {
    state.cards.push(card);
    while state.cards.len() > MAX_CARDS {
        let drop_idx = state
            .cards
            .iter()
            .position(|c| c.kind.is_notice())
            .unwrap_or(0);
        let removed = state.cards.remove(drop_idx);
        fix_focus_after_remove(state, &removed.request_id);
    }
}

pub fn remove_card(state: &mut UiState, request_id: &str) {
    let before = state.cards.len();
    state.cards.retain(|c| c.request_id != request_id);
    if state.cards.len() != before {
        fix_focus_after_remove(state, request_id);
    }
}

pub fn fix_focus_after_remove(state: &mut UiState, removed_id: &str) {
    if matches!(&state.focus, crate::model::Focus::Card(id) if id == removed_id) {
        state.focus = crate::model::Focus::None;
    }
}

fn push_notice(
    state: &mut UiState,
    title: &str,
    text: &str,
    explicit_id: Option<String>,
    now_ms: u64,
) {
    let request_id = explicit_id.unwrap_or_else(|| {
        state.notice_seq = state.notice_seq.wrapping_add(1);
        format!("notice-{}", state.notice_seq)
    });
    if let Some(existing) = state.card_mut(&request_id) {
        existing.kind = CardKind::Notice {
            title: title.to_owned(),
            text: text.to_owned(),
        };
        existing.created_ms = now_ms;
        existing.error = None;
        return;
    }
    push_card(
        state,
        Card {
            request_id,
            session_id: "companion".to_owned(),
            kind: CardKind::Notice {
                title: title.to_owned(),
                text: text.to_owned(),
            },
            created_ms: now_ms,
            busy: None,
            error: None,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Form, Look, Mode, Mood};

    fn state() -> UiState {
        UiState::new(Mode::Docked, Form::Knot, Look::Weft, true)
    }

    fn apply_ev(state: &mut UiState, kind: &str, payload: Value, now: u64) {
        let ev = GatewayEvent {
            session_id: "companion".to_owned(),
            ts_ms: now,
            kind: kind.to_owned(),
            payload,
        };
        apply(state, &ev, now);
    }

    #[test]
    fn turn_lifecycle_and_thinking_hidden() {
        let mut s = state();
        apply_ev(&mut s, "turn_started", serde_json::json!({}), 1);
        assert!(s.turn_active && s.streaming);
        s.recompute_mood(1);
        assert_eq!(s.mood, Mood::Thinking);
        apply_ev(
            &mut s,
            "thinking_delta",
            serde_json::json!({"text": "secret reasoning"}),
            2,
        );
        assert_eq!(s.caption, "");
        assert!(!s.caption.contains("secret"));
        apply_ev(
            &mut s,
            "text_delta",
            serde_json::json!({"text": "Hello"}),
            3,
        );
        apply_ev(
            &mut s,
            "text_delta",
            serde_json::json!({"text": " world"}),
            4,
        );
        assert_eq!(s.caption, "Hello world");
        apply_ev(
            &mut s,
            "tool_call_started",
            serde_json::json!({"call_id":"c1","tool":"shell","effect_class":"exec","summary":"running tests"}),
            5,
        );
        assert_eq!(s.activity.as_deref(), Some("running tests"));
        // Special-cased tools never render ink or plan text.
        apply_ev(
            &mut s,
            "tool_call_started",
            serde_json::json!({"call_id":"c2","tool":"plan_steps","input_preview":"{\"steps\":[1,2]}"}),
            6,
        );
        assert_eq!(s.activity.as_deref(), Some("planning steps"));
        apply_ev(
            &mut s,
            "tool_call_started",
            serde_json::json!({"call_id":"c3","tool":"draw","input_preview":"<svg/>"}),
            7,
        );
        assert_eq!(s.activity.as_deref(), Some("sketching"));
        apply_ev(
            &mut s,
            "turn_completed",
            serde_json::json!({"outcome":"completed"}),
            8,
        );
        assert!(!s.turn_active && !s.streaming);
        assert_eq!(s.activity, None);
        s.recompute_mood(8);
        assert_eq!(s.mood, Mood::Neutral);
    }

    #[test]
    fn failed_and_refused_turns_become_concerned() {
        for outcome in ["failed", "refused", "budget_exhausted"] {
            let mut s = state();
            apply_ev(&mut s, "turn_started", serde_json::json!({}), 1);
            apply_ev(
                &mut s,
                "turn_finished",
                serde_json::json!({"outcome": outcome}),
                2,
            );
            s.recompute_mood(2);
            assert_eq!(s.mood, Mood::Concerned, "{outcome}");
        }
        let mut c = state();
        apply_ev(&mut c, "turn_started", serde_json::json!({}), 1);
        apply_ev(
            &mut c,
            "turn_completed",
            serde_json::json!({"outcome":"cancelled"}),
            2,
        );
        c.recompute_mood(2);
        assert_eq!(c.mood, Mood::Neutral);
    }

    #[test]
    fn error_event_adds_error_notice_and_concern() {
        let mut s = state();
        apply_ev(
            &mut s,
            "error",
            serde_json::json!({"message":"provider unreachable"}),
            5,
        );
        s.recompute_mood(5);
        assert_eq!(s.mood, Mood::Concerned);
        let card = s.cards.last().expect("error card");
        match &card.kind {
            CardKind::Notice { title, text } => {
                assert_eq!(title, "ERROR");
                assert_eq!(text, "provider unreachable");
            }
            other => panic!("unexpected card {other:?}"),
        }
    }

    #[test]
    fn emote_tags_are_stripped_and_set_mood() {
        let mut s = state();
        apply_ev(&mut s, "turn_started", serde_json::json!({}), 1);
        apply_ev(&mut s, "text_delta", serde_json::json!({"text":"[hy"}), 2);
        // Partial tag is withheld until it can be resolved.
        assert_eq!(s.caption, "");
        apply_ev(
            &mut s,
            "text_delta",
            serde_json::json!({"text":"pe] done!"}),
            3,
        );
        assert_eq!(s.caption, " done!");
        assert_eq!(s.emote_mood, Some(Mood::Happy));
        apply_ev(
            &mut s,
            "turn_completed",
            serde_json::json!({"outcome":"completed"}),
            4,
        );
        s.recompute_mood(4);
        assert_eq!(s.mood, Mood::Happy);
        // Tag in the middle is removed; text around it is kept.
        apply_ev(
            &mut s,
            "text_delta",
            serde_json::json!({"text":"\n[idea] plan"}),
            5,
        );
        assert_eq!(s.caption, " done!\n plan");
        assert_eq!(s.emote_mood, Some(Mood::Happy));
    }

    #[test]
    fn approval_and_ask_cards_are_keyed_by_request_id() {
        let mut s = state();
        apply_ev(
            &mut s,
            "approval_requested",
            serde_json::json!({"request_id":"r1","tool":"shell","preview":"ls -la","session_id":"s-9"}),
            1,
        );
        apply_ev(
            &mut s,
            "approval_requested",
            serde_json::json!({"request_id":"r1","tool":"shell","preview":"ls -la","session_id":"s-9"}),
            2,
        );
        assert_eq!(s.cards.len(), 1, "same request_id must not duplicate");
        assert_eq!(s.cards[0].session_id, "s-9");
        apply_ev(
            &mut s,
            "approval_resolved",
            serde_json::json!({"request_id":"r1"}),
            3,
        );
        assert!(s.cards.is_empty());
        apply_ev(
            &mut s,
            "ask_user_requested",
            serde_json::json!({"request_id":"q1","question":"Which?","choices":["A","B"]}),
            4,
        );
        let card = s.cards.last().unwrap();
        assert_eq!(card.session_id, "companion");
        match &card.kind {
            CardKind::Question {
                question, choices, ..
            } => {
                assert_eq!(question, "Which?");
                assert_eq!(choices, &vec!["A".to_owned(), "B".to_owned()]);
            }
            other => panic!("unexpected {other:?}"),
        }
        apply_ev(
            &mut s,
            "ask_user_resolved",
            serde_json::json!({"request_id":"q1"}),
            5,
        );
        assert!(s.cards.is_empty());
    }

    #[test]
    fn voice_events_drive_listening_and_level_clamped() {
        let mut s = state();
        apply_ev(
            &mut s,
            "voice",
            serde_json::json!({"type":"state","state":"listening"}),
            1,
        );
        assert!(s.voice_listening);
        s.recompute_mood(1);
        assert_eq!(s.mood, Mood::Listening);
        apply_ev(
            &mut s,
            "voice",
            serde_json::json!({"type":"level","v":2.5}),
            2,
        );
        assert!((s.voice_level - 1.0).abs() < 1e-6);
        apply_ev(&mut s, "voice_level", serde_json::json!({"level":-3}), 3);
        assert_eq!(s.voice_level, 0.0);
        apply_ev(
            &mut s,
            "voice",
            serde_json::json!({"type":"state","state":"idle"}),
            4,
        );
        assert!(!s.voice_listening);
        apply_ev(
            &mut s,
            "voice",
            serde_json::json!({"type":"final","text":"done"}),
            5,
        );
        assert!(!s.voice_listening);
    }

    #[test]
    fn pet_frame_mood_mapping_and_unknown_is_neutral() {
        for (raw, expect) in [
            ("happy", Mood::Happy),
            ("hype", Mood::Happy),
            ("upset", Mood::Concerned),
            ("dizzy", Mood::Neutral),
            ("shout", Mood::Concerned),
            ("thinking", Mood::Thinking),
            ("sad", Mood::Concerned),
            ("tired", Mood::Neutral),
            ("sleepy", Mood::Neutral),
            ("neutral", Mood::Neutral),
            ("something-new", Mood::Neutral),
        ] {
            let mut s = state();
            apply_ev(&mut s, "pet_frame", serde_json::json!({"mood": raw}), 1);
            assert_eq!(s.pet_mood, expect, "{raw}");
        }
    }

    #[test]
    fn companion_say_reminder_task_and_entity_activity() {
        let mut s = state();
        apply_ev(
            &mut s,
            "companion_say",
            serde_json::json!({"text":"Standup in 5","mood":"happy"}),
            1,
        );
        assert_eq!(s.cards.len(), 1);
        assert_eq!(s.pet_mood, Mood::Happy);
        apply_ev(
            &mut s,
            "reminder_due",
            serde_json::json!({"commitment_id":"c7","text":"Drink water","due_at":123}),
            2,
        );
        assert_eq!(s.cards.len(), 2);
        let rem = s.cards.last().unwrap();
        assert_eq!(rem.request_id, "reminder-c7");
        // Same reminder id replaces the existing notice rather than duplicating.
        apply_ev(
            &mut s,
            "reminder_due",
            serde_json::json!({"commitment_id":"c7","text":"Drink water now","due_at":124}),
            3,
        );
        assert_eq!(s.cards.len(), 2);
        apply_ev(
            &mut s,
            "task_updated",
            serde_json::json!({"task_id":"t1","title":"Write report","state":"running","error":"slow"}),
            4,
        );
        let act = s.activity.clone().unwrap();
        assert!(act.contains("running") && act.contains("Write report") && act.contains("slow"));
        apply_ev(
            &mut s,
            "entity_activity",
            serde_json::json!({"entity":"repo","action":"indexed","summary":"indexed repo"}),
            5,
        );
        assert_eq!(s.activity.as_deref(), Some("indexed repo"));
        apply_ev(
            &mut s,
            "entity_activity",
            serde_json::json!({"entity":"mail","action":"synced"}),
            6,
        );
        assert_eq!(s.activity.as_deref(), Some("mail synced"));
    }

    #[test]
    fn cards_are_capped_and_notices_dropped_before_questions() {
        let mut s = state();
        apply_ev(
            &mut s,
            "ask_user_requested",
            serde_json::json!({"request_id":"q1","question":"Keep me?"}),
            1,
        );
        for i in 0..8 {
            apply_ev(
                &mut s,
                "companion_say",
                serde_json::json!({"text": format!("note {i}")}),
                2 + i,
            );
            assert!(s.cards.len() <= MAX_CARDS);
        }
        assert_eq!(s.cards.len(), MAX_CARDS);
        assert!(s.cards.iter().any(|c| c.request_id == "q1"));
        // When only approvals/questions overflow, the oldest is dropped.
        let mut q = state();
        for i in 0..8 {
            apply_ev(
                &mut q,
                "approval_requested",
                serde_json::json!({"request_id": format!("a{i}"), "tool":"shell", "preview":"p"}),
                i,
            );
        }
        assert_eq!(q.cards.len(), MAX_CARDS);
        assert!(!q.cards.iter().any(|c| c.request_id == "a0"));
        assert!(q.cards.iter().any(|c| c.request_id == "a7"));
    }

    #[test]
    fn activity_is_bounded_and_unknown_events_ignored() {
        let mut s = state();
        apply_ev(&mut s, "totally_unknown", serde_json::json!({"x":1}), 1);
        assert!(s.cards.is_empty());
        let long = "x".repeat(500);
        apply_ev(
            &mut s,
            "tool_call_completed",
            serde_json::json!({"call_id":"c","ok":false}),
            2,
        );
        assert_eq!(s.activity.as_deref(), Some("tool call failed"));
        apply_ev(
            &mut s,
            "tool_call_started",
            serde_json::json!({"call_id":"c2","tool":"shell","summary": long}),
            3,
        );
        assert!(s.activity.as_ref().unwrap().chars().count() <= MAX_ACTIVITY_CHARS);
        apply_ev(&mut s, "turn_completed", serde_json::json!({}), 4);
        assert!(!s.turn_active);
    }
}
