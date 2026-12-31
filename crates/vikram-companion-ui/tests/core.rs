use vikram_companion_ui::gateway::protocol::redact_url;
use vikram_companion_ui::geom::Rect;
use vikram_companion_ui::input::{HitRect, KeyInput, PointerButton};
use vikram_companion_ui::model::{
    Avatar, Connection, Focus, Form, GatewayEvent, GatewayUpdate, HitTarget, Look, Mode, Mood,
    UiState, strip_emotes,
};
use vikram_companion_ui::reducer::{Command, Input, activate_target, reduce, smooth_level};

const VIEW: (f32, f32) = (1920.0, 1080.0);

fn ui(configured: bool) -> UiState {
    let mut s = UiState::new(Mode::Docked, Form::Knot, Look::Weft, configured);
    s.set_viewport(VIEW.0, VIEW.1);
    refresh(&mut s);
    s
}

// The web UI is layout-agnostic: semantic clicks arrive as hit targets. The retained
// pointer/drag tests still install a synthetic layout with the presence mark and menu button.
fn refresh(s: &mut UiState) {
    s.sync_layout(
        360.0,
        56.0,
        vec![
            HitRect {
                rect: Rect::new(0.0, 0.0, 90.0, 56.0),
                target: HitTarget::Presence,
            },
            HitRect {
                rect: Rect::new(100.0, 0.0, 40.0, 56.0),
                target: HitTarget::MenuButton,
            },
        ],
    );
}

fn hit_point(s: &mut UiState, target: &HitTarget, now: u64) -> (f32, f32) {
    s.now_ms = now;
    let hit = s
        .hits
        .iter()
        .rev()
        .find(|h| &h.target == target)
        .unwrap_or_else(|| panic!("hit target {target:?} not present"));
    (hit.rect.x + hit.rect.w * 0.5, hit.rect.y + hit.rect.h * 0.5)
}

fn click(s: &mut UiState, target: &HitTarget, now: u64) -> Vec<Command> {
    activate_target(s, target.clone(), now)
}

fn right_click(s: &mut UiState, target: &HitTarget, now: u64) -> Vec<Command> {
    let (x, y) = hit_point(s, target, now);
    let mut cmds = reduce(
        s,
        Input::PointerButton {
            button: PointerButton::Right,
            pressed: true,
            x,
            y,
        },
        now,
    );
    cmds.extend(reduce(
        s,
        Input::PointerButton {
            button: PointerButton::Right,
            pressed: false,
            x,
            y,
        },
        now,
    ));
    cmds
}

fn feed(s: &mut UiState, kind: &str, payload: serde_json::Value, now: u64) -> Vec<Command> {
    reduce(
        s,
        Input::Gateway(GatewayUpdate::Event(GatewayEvent {
            session_id: "companion".to_owned(),
            ts_ms: now,
            kind: kind.to_owned(),
            payload,
        })),
        now,
    )
}

fn action_done(
    s: &mut UiState,
    action_id: u64,
    result: Result<serde_json::Value, String>,
    now: u64,
) -> Vec<Command> {
    reduce(
        s,
        Input::Gateway(GatewayUpdate::ActionDone { action_id, result }),
        now,
    )
}

fn type_text(s: &mut UiState, text: &str, now: u64) {
    for ch in text.chars() {
        reduce(s, Input::Key(KeyInput::Char(ch)), now);
    }
}

fn key(s: &mut UiState, k: KeyInput, now: u64) -> Vec<Command> {
    reduce(s, Input::Key(k), now)
}

fn fetch_id(cmds: &[Command]) -> Option<u64> {
    cmds.iter().find_map(|c| match c {
        Command::FetchPermissions { action_id } => Some(*action_id),
        _ => None,
    })
}

fn permissions_payload() -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "permission": "ask",
        "label": "Ask",
        "options": [
            {"value": "ask", "label": "Ask"},
            {"value": "auto", "label": "Auto"},
            {"value": "plan", "label": "Plan"}
        ]
    })
}

// ---------------------------------------------------------------- shuttle / typing

#[test]
fn presence_left_click_toggles_shuttle_and_right_click_toggles_index() {
    let mut s = ui(true);
    let cmds = click(&mut s, &HitTarget::Presence, 10);
    assert!(cmds.is_empty());
    assert!(s.shuttle_open);
    assert_eq!(s.focus, Focus::Shuttle);
    assert!(s.needs_keyboard());
    click(&mut s, &HitTarget::Presence, 20);
    assert!(!s.shuttle_open);
    assert_eq!(s.focus, Focus::None);
    assert!(!s.needs_keyboard());

    right_click(&mut s, &HitTarget::Presence, 30);
    assert!(s.index_open);
    assert!(s.needs_keyboard());
    right_click(&mut s, &HitTarget::MenuButton, 40);
    assert!(!s.index_open);
}

#[test]
fn typing_unicode_editing_and_shift_enter_newline() {
    let mut s = ui(true);
    click(&mut s, &HitTarget::Presence, 10);
    type_text(&mut s, "hé 世界", 20);
    assert_eq!(s.shuttle_draft.text(), "hé 世界");
    // Left, backspace removes the astral-width char before the cursor.
    key(&mut s, KeyInput::Left, 30);
    key(&mut s, KeyInput::Backspace, 30);
    assert_eq!(s.shuttle_draft.text(), "hé 界");
    key(&mut s, KeyInput::Home, 30);
    key(&mut s, KeyInput::Delete, 30);
    assert_eq!(s.shuttle_draft.text(), "é 界");
    key(&mut s, KeyInput::End, 30);
    key(&mut s, KeyInput::Enter { shift: true }, 30);
    type_text(&mut s, "line2", 30);
    assert_eq!(s.shuttle_draft.text(), "é 界\nline2");
    assert!(s.shuttle_open, "shift+enter must not submit");
}

#[test]
fn enter_submits_trimmed_prompt_with_queued_submission_id() {
    let mut s = ui(true);
    click(&mut s, &HitTarget::Presence, 10);
    type_text(&mut s, "  hello world  ", 100);
    let cmds = key(&mut s, KeyInput::Enter { shift: false }, 250);
    assert_eq!(
        cmds,
        vec![Command::Submit {
            action_id: 1,
            submission_id: "ui-250-0".to_owned(),
            session_id: "companion".to_owned(),
            text: "hello world".to_owned(),
        }]
    );
    assert!(!s.shuttle_open);
    assert!(s.shuttle_draft.is_empty());
    assert!(s.pending_actions.contains_key(&1));
}

#[test]
fn empty_and_whitespace_submit_are_blocked() {
    let mut s = ui(true);
    click(&mut s, &HitTarget::Presence, 10);
    assert!(key(&mut s, KeyInput::Enter { shift: false }, 20).is_empty());
    assert!(s.shuttle_open, "blank submit keeps the shuttle open");
    type_text(&mut s, "  \t ", 30);
    let cmds = key(&mut s, KeyInput::Enter { shift: false }, 40);
    assert!(cmds.is_empty());
    assert!(s.pending_actions.is_empty());
}

#[test]
fn escape_clears_draft_first_then_closes() {
    let mut s = ui(true);
    click(&mut s, &HitTarget::Presence, 10);
    type_text(&mut s, "draft text", 20);
    key(&mut s, KeyInput::Escape, 30);
    assert_eq!(s.shuttle_draft.text(), "");
    assert!(s.shuttle_open, "first Esc only clears the draft");
    key(&mut s, KeyInput::Escape, 40);
    assert!(!s.shuttle_open);
    assert_eq!(s.focus, Focus::None);
}

#[test]
fn send_button_and_stop_button_reflect_turn_state() {
    let mut s = ui(true);
    click(&mut s, &HitTarget::Presence, 10);
    type_text(&mut s, "go", 20);
    let cmds = click(&mut s, &HitTarget::SendOrStop, 30);
    assert!(matches!(cmds.as_slice(), [Command::Submit { text, .. }] if text == "go"));
    assert!(!s.shuttle_open);

    // Active turn: the same control becomes Stop and emits Interrupt.
    feed(&mut s, "turn_started", serde_json::json!({}), 40);
    click(&mut s, &HitTarget::Presence, 50);
    let cmds = click(&mut s, &HitTarget::SendOrStop, 60);
    assert!(matches!(cmds.as_slice(), [Command::Interrupt { .. }]));
}

#[test]
fn ctrl_c_interrupts_only_while_a_turn_is_active() {
    let mut s = ui(true);
    click(&mut s, &HitTarget::Presence, 10);
    assert!(key(&mut s, KeyInput::CtrlC, 20).is_empty());
    feed(&mut s, "turn_started", serde_json::json!({}), 30);
    let cmds = key(&mut s, KeyInput::CtrlC, 40);
    assert!(matches!(
        cmds.as_slice(),
        [Command::Interrupt { submission_id, session_id, .. }]
            if submission_id == "ui-40-0" && session_id == "companion"
    ));
    // A second Ctrl+C while the first interrupt is pending is not queued twice.
    assert!(key(&mut s, KeyInput::CtrlC, 50).is_empty());
}

#[test]
fn actions_are_disabled_without_a_gateway() {
    let mut s = ui(false);
    assert_eq!(s.connection, Connection::NoGateway);
    click(&mut s, &HitTarget::Presence, 10);
    type_text(&mut s, "hello", 20);
    let cmds = key(&mut s, KeyInput::Enter { shift: false }, 30);
    assert!(cmds.is_empty());
    assert!(s.shuttle_error.is_some());
    assert!(s.shuttle_open, "draft stays for retry");
    feed(
        &mut s,
        "approval_requested",
        serde_json::json!({"request_id":"r1","tool":"shell","preview":"x"}),
        40,
    );
    let cmds = click(&mut s, &HitTarget::ApprovalAllow("r1".to_owned()), 50);
    assert!(cmds.is_empty());
    assert!(
        s.cards[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("No gateway")
    );
    right_click(&mut s, &HitTarget::MenuButton, 55);
    assert!(s.index_open);
    let cmds = click(&mut s, &HitTarget::IndexPermission, 60);
    assert!(cmds.is_empty());
    assert!(s.permission_row_error.is_some());
    // Permission/Look/Form/Quit remain local UI controls.
    let cmds = click(&mut s, &HitTarget::IndexQuit, 70);
    assert_eq!(cmds, vec![Command::Quit]);
}

#[test]
fn submit_action_error_restores_draft_and_keeps_stream_live() {
    let mut s = ui(true);
    feed_connection(&mut s, Connection::Live);
    click(&mut s, &HitTarget::Presence, 10);
    type_text(&mut s, "do the thing", 20);
    let cmds = key(&mut s, KeyInput::Enter { shift: false }, 30);
    let action_id = match cmds.as_slice() {
        [Command::Submit { action_id, .. }] => *action_id,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!s.shuttle_open);
    action_done(&mut s, action_id, Err("HTTP 500: boom".to_owned()), 40);
    assert_eq!(
        s.connection,
        Connection::Live,
        "action failure is not SSE offline"
    );
    assert!(s.shuttle_open);
    assert_eq!(s.shuttle_draft.text(), "do the thing");
    assert_eq!(s.shuttle_error.as_deref(), Some("HTTP 500: boom"));
    assert_eq!(s.focus, Focus::Shuttle);
}

fn feed_connection(s: &mut UiState, connection: Connection) -> Vec<Command> {
    reduce(
        s,
        Input::Gateway(GatewayUpdate::Connection(connection)),
        s.now_ms,
    )
}

// ---------------------------------------------------------------- cards

#[test]
fn approval_card_allow_deny_error_and_resolve_lifecycle() {
    let mut s = ui(true);
    feed(
        &mut s,
        "approval_requested",
        serde_json::json!({"request_id":"req-1","tool":"shell","preview":"rm -rf build","session_id":"sess-42"}),
        10,
    );
    assert_eq!(s.cards.len(), 1);
    assert_eq!(s.cards[0].session_id, "sess-42");
    s.recompute_mood(10);
    assert_eq!(s.mood, Mood::Attention);

    let cmds = click(&mut s, &HitTarget::ApprovalAllow("req-1".to_owned()), 20);
    let action_id = match cmds.as_slice() {
        [
            Command::ResolveApproval {
                action_id,
                request_id,
                session_id,
                allow_once,
                ..
            },
        ] => {
            assert_eq!(request_id, "req-1");
            assert_eq!(session_id, "sess-42");
            assert!(*allow_once);
            *action_id
        }
        other => panic!("unexpected {other:?}"),
    };
    assert!(s.cards[0].busy.is_some());
    // Duplicate clicks while busy are ignored.
    assert!(click(&mut s, &HitTarget::ApprovalDeny("req-1".to_owned()), 25).is_empty());
    // Failed HTTP action keeps the card with an inline error and allows retry.
    action_done(
        &mut s,
        action_id,
        Err("HTTP 503: unavailable".to_owned()),
        30,
    );
    assert_eq!(s.cards.len(), 1);
    assert_eq!(s.cards[0].error.as_deref(), Some("HTTP 503: unavailable"));
    assert!(s.cards[0].busy.is_none());

    let cmds = click(&mut s, &HitTarget::ApprovalDeny("req-1".to_owned()), 40);
    let action_id = match cmds.as_slice() {
        [
            Command::ResolveApproval {
                action_id,
                allow_once,
                ..
            },
        ] => {
            assert!(!*allow_once);
            *action_id
        }
        other => panic!("unexpected {other:?}"),
    };
    action_done(
        &mut s,
        action_id,
        Ok(serde_json::json!({"accepted":true})),
        50,
    );
    assert!(s.cards.is_empty());
    assert_eq!(s.mood, Mood::Neutral);
}

#[test]
fn approval_without_session_defaults_to_companion_and_resolve_event_removes() {
    let mut s = ui(true);
    feed(
        &mut s,
        "approval_requested",
        serde_json::json!({"request_id":"r2","tool":"write","preview":"p"}),
        10,
    );
    assert_eq!(s.cards[0].session_id, "companion");
    let cmds = click(&mut s, &HitTarget::ApprovalAllow("r2".to_owned()), 20);
    assert!(matches!(
        cmds.as_slice(),
        [Command::ResolveApproval { session_id, allow_once: true, .. }] if session_id == "companion"
    ));
    feed(
        &mut s,
        "approval_resolved",
        serde_json::json!({"request_id":"r2"}),
        30,
    );
    assert!(s.cards.is_empty());
    assert_eq!(s.focus, Focus::None);
}

#[test]
fn question_card_choice_and_free_text_answers() {
    let mut s = ui(true);
    feed(
        &mut s,
        "ask_user_requested",
        serde_json::json!({"request_id":"q1","question":"Pick a color","choices":["Red","Blue"],"session_id":"sess-q"}),
        10,
    );
    assert_eq!(s.focus, Focus::Card("q1".to_owned()));
    let cmds = click(
        &mut s,
        &HitTarget::QuestionChoice {
            request_id: "q1".to_owned(),
            index: 1,
        },
        20,
    );
    let action_id = match cmds.as_slice() {
        [
            Command::AnswerAsk {
                action_id,
                request_id,
                answer,
                session_id,
                ..
            },
        ] => {
            assert_eq!(request_id, "q1");
            assert_eq!(answer, "Blue");
            assert_eq!(session_id, "sess-q");
            *action_id
        }
        other => panic!("unexpected {other:?}"),
    };
    assert!(s.cards[0].busy.is_some());
    // Failure keeps the card with error; retry can answer with free text.
    action_done(&mut s, action_id, Err("HTTP 400: nope".to_owned()), 30);
    assert_eq!(s.cards.len(), 1);
    assert!(s.cards[0].error.is_some());
    assert!(s.cards[0].busy.is_none());

    click(&mut s, &HitTarget::QuestionInput("q1".to_owned()), 40);
    type_text(&mut s, "Green", 50);
    let cmds = key(&mut s, KeyInput::Enter { shift: false }, 60);
    let action_id = match cmds.as_slice() {
        [
            Command::AnswerAsk {
                action_id, answer, ..
            },
        ] => {
            assert_eq!(answer, "Green");
            *action_id
        }
        other => panic!("unexpected {other:?}"),
    };
    // Blank answers are blocked.
    action_done(&mut s, action_id, Ok(serde_json::json!({"ok":true})), 70);
    assert!(s.cards.is_empty());
    assert_eq!(s.focus, Focus::None);
}

#[test]
fn question_blank_answer_and_other_resolved_removal() {
    let mut s = ui(true);
    feed(
        &mut s,
        "ask_user_requested",
        serde_json::json!({"request_id":"q2","question":"Any thoughts?"}),
        10,
    );
    assert!(key(&mut s, KeyInput::Enter { shift: false }, 20).is_empty());
    let cmds = click(&mut s, &HitTarget::QuestionSubmit("q2".to_owned()), 30);
    assert!(cmds.is_empty());
    feed(
        &mut s,
        "ask_user_resolved",
        serde_json::json!({"request_id":"q2"}),
        40,
    );
    assert!(s.cards.is_empty());
}

#[test]
fn notice_cards_dismiss_and_pending_cards_are_keyed_by_request_id() {
    let mut s = ui(true);
    feed(
        &mut s,
        "approval_requested",
        serde_json::json!({"request_id":"dup","tool":"shell","preview":"one"}),
        10,
    );
    feed(
        &mut s,
        "approval_requested",
        serde_json::json!({"request_id":"dup","tool":"write","preview":"two"}),
        20,
    );
    assert_eq!(s.cards.len(), 1);
    assert!(matches!(
        &s.cards[0].kind,
        vikram_companion_ui::model::CardKind::Approval { tool, preview }
            if tool == "write" && preview == "two"
    ));

    feed(
        &mut s,
        "companion_say",
        serde_json::json!({"text":"hello there"}),
        30,
    );
    feed(
        &mut s,
        "reminder_due",
        serde_json::json!({"commitment_id":"c1","text":"Stand up","due_at":1}),
        40,
    );
    assert_eq!(s.cards.len(), 3);
    let reminder = s
        .cards
        .iter()
        .find(|c| c.request_id == "reminder-c1")
        .unwrap()
        .request_id
        .clone();
    click(&mut s, &HitTarget::CardDismiss(reminder), 50);
    assert!(!s.cards.iter().any(|c| c.request_id == "reminder-c1"));
    let notice = s
        .cards
        .iter()
        .find(|c| c.kind.is_notice())
        .unwrap()
        .request_id
        .clone();
    // Only notice cards can be dismissed; approval cards ignore dismiss targets.
    click(&mut s, &HitTarget::CardDismiss("dup".to_owned()), 60);
    assert!(s.cards.iter().any(|c| c.request_id == "dup"));
    click(&mut s, &HitTarget::CardDismiss(notice), 70);
    assert_eq!(s.cards.len(), 1);
}

#[test]
fn card_queue_is_bounded_to_six_dropping_notices_first() {
    let mut s = ui(true);
    feed(
        &mut s,
        "ask_user_requested",
        serde_json::json!({"request_id":"keep-question","question":"?"}),
        1,
    );
    for i in 0..10 {
        feed(
            &mut s,
            "companion_say",
            serde_json::json!({"text": format!("notice {i}")}),
            2 + i,
        );
        assert!(s.cards.len() <= 6);
    }
    assert_eq!(s.cards.len(), 6);
    assert!(s.cards.iter().any(|c| c.request_id == "keep-question"));
    assert!(s.cards.iter().any(|c| c.request_id == "notice-10"));
    assert!(!s.cards.iter().any(|c| c.request_id == "notice-1"));
}

// ---------------------------------------------------------------- permissions

#[test]
fn live_fetches_permissions_and_permission_row_cycles_with_wrap() {
    let mut s = ui(true);
    let cmds = feed_connection(&mut s, Connection::Live);
    let id1 = fetch_id(&cmds).expect("FetchPermissions on Live");
    assert!(s.permissions.loading);
    action_done(&mut s, id1, Ok(permissions_payload()), 20);
    assert!(!s.permissions.loading);
    assert_eq!(s.permissions.chip_label(), "Ask");

    // Each click cycles to the next server option and, on success, re-fetches the
    // authoritative posture instead of hard-coding it locally.
    for (now, expect_perm, expect_after) in [
        (30u64, "auto", "Auto"),
        (90, "plan", "Plan"),
        (150, "ask", "Ask"),
    ] {
        let cmds = click(&mut s, &HitTarget::IndexPermission, now);
        let (id, perm) = match cmds.as_slice() {
            [
                Command::SetPermission {
                    action_id,
                    permission,
                },
            ] => (*action_id, permission.clone()),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(perm, expect_perm);
        let cmds = action_done(&mut s, id, Ok(serde_json::json!({"ok":true})), now + 10);
        let fetch_id = fetch_id(&cmds).expect("SetPermission success queues a re-fetch");
        assert!(s.permissions.loading);
        action_done(
            &mut s,
            fetch_id,
            Ok(serde_json::json!({
                "ok": true,
                "permission": expect_perm,
                "label": expect_after,
                "options": [
                    {"value":"ask","label":"Ask"},
                    {"value":"auto","label":"Auto"},
                    {"value":"plan","label":"Plan"}
                ]
            })),
            now + 20,
        );
        assert!(!s.permissions.loading);
        assert_eq!(s.permissions.chip_label(), expect_after);
    }
}

#[test]
fn permission_errors_are_inline_and_never_mark_sse_offline() {
    let mut s = ui(true);
    let cmds = feed_connection(&mut s, Connection::Live);
    let id = fetch_id(&cmds).unwrap();
    action_done(&mut s, id, Err("HTTP 500: db down".to_owned()), 20);
    assert_eq!(s.connection, Connection::Live);
    assert!(!s.connection.is_offline());
    assert_eq!(s.permission_row_error.as_deref(), Some("HTTP 500: db down"));
    assert!(!s.permissions.disabled);
    assert_eq!(s.permissions.chip_label(), "Unavailable");

    // Non-auth failure retries fetch.
    let cmds = click(&mut s, &HitTarget::IndexPermission, 30);
    let id = fetch_id(&cmds).expect("retry fetch");
    action_done(&mut s, id, Ok(permissions_payload()), 40);
    assert_eq!(s.permission_row_error, None);

    // Auth errors disable control with an inline reason.
    let cmds = click(&mut s, &HitTarget::IndexPermission, 50);
    let id = match cmds.as_slice() {
        [Command::SetPermission { action_id, .. }] => *action_id,
        other => panic!("unexpected {other:?}"),
    };
    action_done(
        &mut s,
        id,
        Err("HTTP 403: owner bearer token required".to_owned()),
        60,
    );
    assert!(s.permissions.disabled);
    assert_eq!(s.permissions.chip_label(), "Locked");
    assert_eq!(
        s.permission_row_error.as_deref(),
        Some("HTTP 403: owner bearer token required")
    );
    assert_eq!(s.connection, Connection::Live);
}

#[test]
fn malformed_permissions_payload_is_handled_and_fatal_row_retries_stream() {
    let mut s = ui(true);
    let cmds = feed_connection(&mut s, Connection::Live);
    let id = fetch_id(&cmds).unwrap();
    action_done(&mut s, id, Ok(serde_json::json!({"ok": true})), 20);
    assert!(s.permission_row_error.is_some());
    assert!(s.permissions.data.is_none());

    feed_connection(
        &mut s,
        Connection::Fatal {
            reason: "HTTP 401 unauthorized".to_owned(),
        },
    );
    assert!(s.connection.is_offline());
    assert_eq!(s.connection.pill_label(), "Stream error");
    let cmds = click(&mut s, &HitTarget::IndexPermission, 30);
    assert_eq!(cmds, vec![Command::RetryGateway]);
    assert!(s.permission_row_error.is_none());
}

#[test]
fn menu_permission_fetch_without_data_requests_permissions() {
    let mut s = ui(true);
    let cmds = click(&mut s, &HitTarget::IndexPermission, 10);
    assert!(fetch_id(&cmds).is_some());
    // While loading, a second click does nothing.
    assert!(click(&mut s, &HitTarget::IndexPermission, 20).is_empty());
}

// ---------------------------------------------------------------- voice / mood

#[test]
fn voice_level_is_clamped_and_drives_speaking_with_envelope_decay() {
    let mut s = ui(true);
    feed(
        &mut s,
        "voice",
        serde_json::json!({"type":"level","v":5.0}),
        16,
    );
    assert_eq!(s.voice_level, 1.0);
    // Host ticks every 16ms: after 40ms (3 ticks) the 40ms attack is ~63% of target.
    reduce(&mut s, Input::Tick, 32);
    reduce(&mut s, Input::Tick, 48);
    reduce(&mut s, Input::Tick, 64);
    assert!(
        s.level_env > 0.55 && s.level_env < 0.75,
        "env {}",
        s.level_env
    );
    let mut t = 64u64;
    for _ in 0..10 {
        t += 16;
        feed(
            &mut s,
            "voice",
            serde_json::json!({"type":"level","v":5.0}),
            t,
        );
        reduce(&mut s, Input::Tick, t);
    }
    assert!(s.level_env > 0.95, "env {}", s.level_env);
    assert_eq!(s.mood, Mood::Speaking);
    assert!(s.is_animating());

    // Voice stream goes quiet; after 300ms of silence the 180ms release decays to zero.
    reduce(&mut s, Input::Tick, t + 400);
    let mid = s.level_env;
    assert!(mid > 0.05 && mid < 0.9, "mid env {mid}");
    reduce(&mut s, Input::Tick, t + 2400);
    let after = s.level_env;
    assert!(after < mid);
    assert_eq!(after, 0.0, "speaking must not be faked after silence");
    assert_ne!(s.mood, Mood::Speaking);
}

#[test]
fn smooth_level_attack_and_release_constants() {
    let a = smooth_level(0.0, 1.0, 40);
    assert!((a - (1.0 - (-1.0f32).exp())).abs() < 1e-3);
    let r = smooth_level(1.0, 0.0, 180);
    assert!((r - (-1.0f32).exp()).abs() < 1e-3);
    let c = smooth_level(2.0, -1.0, 16);
    assert!(
        (c - (-16.0f32 / 180.0).exp()).abs() < 1e-4,
        "clamped release {c}"
    );
}

#[test]
fn voice_state_controls_listening_and_invalid_levels_are_ignored() {
    let mut s = ui(true);
    feed(
        &mut s,
        "voice",
        serde_json::json!({"type":"state","state":"listening"}),
        0,
    );
    s.recompute_mood(0);
    assert_eq!(s.mood, Mood::Listening);
    assert_eq!(s.mood.label(), "LISTENING");
    feed(
        &mut s,
        "voice",
        serde_json::json!({"type":"state","state":"idle"}),
        10,
    );
    s.recompute_mood(10);
    assert_eq!(s.mood, Mood::Neutral);
    feed(
        &mut s,
        "voice_level",
        serde_json::json!({"level": "loud"}),
        20,
    );
    assert_eq!(s.voice_level, 0.0);
}

#[test]
fn mood_transitions_cover_turn_cards_pet_and_errors() {
    let mut s = ui(true);
    assert_eq!(s.mood, Mood::Neutral);
    assert_eq!(s.mood.label(), "REST");
    feed(&mut s, "turn_started", serde_json::json!({}), 10);
    assert_eq!(s.mood, Mood::Thinking);
    assert_eq!(s.cloth_status(), "VIKRAM / THINKING");
    feed(
        &mut s,
        "turn_completed",
        serde_json::json!({"outcome":"completed"}),
        20,
    );
    assert_eq!(s.mood, Mood::Neutral);
    feed(&mut s, "pet_frame", serde_json::json!({"mood":"happy"}), 30);
    assert_eq!(s.mood, Mood::Happy);
    feed(&mut s, "pet_frame", serde_json::json!({"mood":"upset"}), 40);
    assert_eq!(s.mood, Mood::Concerned);
    feed(&mut s, "pet_frame", serde_json::json!({"mood":"nope"}), 50);
    assert_eq!(s.mood, Mood::Neutral);
    feed(
        &mut s,
        "reminder_due",
        serde_json::json!({"commitment_id":"c","text":"Ping","due_at":1}),
        60,
    );
    assert_eq!(s.mood, Mood::Attention);
    assert!(!s.needs_keyboard(), "notices do not grab the keyboard");
}

#[test]
fn thinking_delta_never_shows_and_emotes_strip_and_set_mood() {
    assert_eq!(
        strip_emotes("hi [hype] there"),
        (
            "hi  there".to_owned(),
            Some(vikram_companion_ui::model::Emote::Hype)
        )
    );
    assert_eq!(strip_emotes("[HY"), ("".to_owned(), None));
    assert_eq!(
        strip_emotes("[HYpe]done"),
        (
            "done".to_owned(),
            Some(vikram_companion_ui::model::Emote::Hype)
        )
    );
    assert_eq!(
        strip_emotes("[unknown] kept"),
        ("[unknown] kept".to_owned(), None)
    );
    assert_eq!(
        strip_emotes("[error] oops"),
        (
            " oops".to_owned(),
            Some(vikram_companion_ui::model::Emote::Error)
        )
    );

    let mut s = ui(true);
    feed(&mut s, "turn_started", serde_json::json!({}), 0);
    feed(
        &mut s,
        "thinking_delta",
        serde_json::json!({"text":"hidden chain of thought"}),
        10,
    );
    assert_eq!(s.caption, "");
    feed(&mut s, "text_delta", serde_json::json!({"text":"[hy"}), 20);
    assert_eq!(s.caption, "");
    assert_eq!(s.mood, Mood::Thinking);
    feed(
        &mut s,
        "text_delta",
        serde_json::json!({"text":"pe] ship it"}),
        30,
    );
    assert_eq!(s.caption, " ship it");
    assert!(!s.caption.contains("hype"));
    assert_eq!(s.mood, Mood::Happy, "emote sets mood even mid-turn");
    feed(&mut s, "text_delta", serde_json::json!({"text":"!"}), 40);
    assert_eq!(s.caption, " ship it!");
}

#[test]
fn caption_raw_is_bounded_to_16k_chars() {
    let mut s = ui(true);
    feed(&mut s, "turn_started", serde_json::json!({}), 0);
    let chunk = "a".repeat(5000);
    for _ in 0..6 {
        feed(&mut s, "text_delta", serde_json::json!({"text": chunk}), 10);
    }
    assert!(s.caption_raw.chars().count() <= 16_000);
    assert!(s.caption.chars().count() <= 16_000);
}

#[test]
fn reconnect_countdown_and_pill_labels() {
    let mut s = ui(true);
    feed_connection(&mut s, Connection::Live);
    assert_eq!(s.connection.pill_label(), "Live");
    feed_connection(
        &mut s,
        Connection::Reconnecting {
            attempt: 2,
            next_retry_in_ms: 1500,
            reason: "connection reset".to_owned(),
        },
    );
    assert_eq!(s.connection.pill_label(), "Reconnecting in 2s");
    assert!(s.connection.is_offline());
    // Prime the tick clock, then advance in host-sized steps.
    reduce(&mut s, Input::Tick, 16);
    let Connection::Reconnecting {
        next_retry_in_ms, ..
    } = s.connection
    else {
        panic!();
    };
    assert_eq!(next_retry_in_ms, 1484);
    reduce(&mut s, Input::Tick, 416);
    let Connection::Reconnecting {
        next_retry_in_ms, ..
    } = s.connection
    else {
        panic!();
    };
    assert_eq!(next_retry_in_ms, 1084);
    reduce(&mut s, Input::Tick, 1416);
    let Connection::Reconnecting {
        next_retry_in_ms, ..
    } = s.connection
    else {
        panic!();
    };
    assert_eq!(next_retry_in_ms, 84);
    assert_eq!(s.connection.pill_label(), "Reconnecting in 1s");
    reduce(&mut s, Input::Tick, 1500);
    let Connection::Reconnecting {
        next_retry_in_ms, ..
    } = s.connection
    else {
        panic!();
    };
    assert_eq!(next_retry_in_ms, 0);
    assert_eq!(s.connection.pill_label(), "Reconnecting in 1s");
    feed_connection(
        &mut s,
        Connection::Fatal {
            reason: "HTTP 401 unauthorized".to_owned(),
        },
    );
    assert_eq!(s.connection.pill_label(), "Stream error");
    assert_eq!(s.connection.reason(), "HTTP 401 unauthorized");
    feed_connection(&mut s, Connection::NoGateway);
    assert_eq!(s.connection.pill_label(), "No gateway configured");
    feed_connection(&mut s, Connection::Connecting);
    assert_eq!(s.connection.pill_label(), "Connecting…");
}

// ---------------------------------------------------------------- index / look / form / drag

#[test]
fn index_menu_look_form_quit_ask_stop_and_escape() {
    let mut s = ui(true);
    right_click(&mut s, &HitTarget::MenuButton, 10);
    assert!(s.index_open);
    let cmds = click(&mut s, &HitTarget::IndexLook, 20);
    assert!(cmds.is_empty());
    assert_eq!(s.look, Look::Kiln);
    assert!(s.index_open, "look cycling keeps the index open");
    click(&mut s, &HitTarget::IndexLook, 30);
    assert_eq!(s.look, Look::Orchard);
    click(&mut s, &HitTarget::IndexForm, 40);
    assert_eq!(s.form, Form::Spindle);
    click(&mut s, &HitTarget::IndexForm, 50);
    assert_eq!(s.form, Form::Reed);
    click(&mut s, &HitTarget::IndexForm, 60);
    assert_eq!(s.form, Form::Knot);

    // Ask opens the shuttle and closes the index.
    click(&mut s, &HitTarget::IndexAsk, 70);
    assert!(s.shuttle_open && !s.index_open);
    assert_eq!(s.focus, Focus::Shuttle);
    // Esc with empty draft closes shuttle.
    key(&mut s, KeyInput::Escape, 80);
    assert!(!s.shuttle_open);

    // Open index again, Esc closes it.
    right_click(&mut s, &HitTarget::Presence, 90);
    assert!(s.index_open);
    key(&mut s, KeyInput::Escape, 100);
    assert!(!s.index_open);

    // Stop in index interrupts an active turn and closes the index.
    feed(&mut s, "turn_started", serde_json::json!({}), 110);
    right_click(&mut s, &HitTarget::Presence, 120);
    let cmds = click(&mut s, &HitTarget::IndexStop, 130);
    assert!(matches!(cmds.as_slice(), [Command::Interrupt { .. }]));
    assert!(!s.index_open);

    right_click(&mut s, &HitTarget::Presence, 140);
    let cmds = click(&mut s, &HitTarget::IndexQuit, 150);
    assert_eq!(cmds, vec![Command::Quit]);
}

#[test]
fn tab_cycles_focus_between_shuttle_and_question_cards() {
    let mut s = ui(true);
    feed(
        &mut s,
        "ask_user_requested",
        serde_json::json!({"request_id":"q1","question":"Name?"}),
        10,
    );
    assert_eq!(s.focus, Focus::Card("q1".to_owned()));
    click(&mut s, &HitTarget::Presence, 20);
    assert!(s.shuttle_open);
    assert_eq!(s.focus, Focus::Shuttle);
    key(&mut s, KeyInput::Tab, 30);
    assert_eq!(s.focus, Focus::Card("q1".to_owned()));
    key(&mut s, KeyInput::Tab, 40);
    assert_eq!(s.focus, Focus::Shuttle);
}

#[test]
fn float_mode_drag_moves_clamped_window_and_release_toggles_if_not_moved() {
    let mut s = UiState::new(Mode::Float, Form::Knot, Look::Weft, false);
    s.set_viewport(VIEW.0, VIEW.1);
    refresh(&mut s);
    let start = s.current_float_pos();
    let (px, py) = hit_point(&mut s, &HitTarget::Presence, 10);
    reduce(
        &mut s,
        Input::PointerButton {
            button: PointerButton::Left,
            pressed: true,
            x: px,
            y: py,
        },
        10,
    );
    assert!(s.drag.is_some());
    // Drag far beyond the top-left: position clamps to (0,0).
    reduce(
        &mut s,
        Input::PointerMotion {
            x: -5000.0,
            y: -5000.0,
        },
        20,
    );
    assert_eq!(s.float_pos, Some((0.0, 0.0)));
    reduce(
        &mut s,
        Input::PointerButton {
            button: PointerButton::Left,
            pressed: false,
            x: 1.0,
            y: 1.0,
        },
        30,
    );
    assert!(!s.shuttle_open, "a moved drag is not a click");
    // Drag back to the right by a small amount.
    let (px, py) = hit_point(&mut s, &HitTarget::Presence, 40);
    reduce(
        &mut s,
        Input::PointerButton {
            button: PointerButton::Left,
            pressed: true,
            x: px,
            y: py,
        },
        40,
    );
    reduce(
        &mut s,
        Input::PointerMotion {
            x: px + 200.0,
            y: py + 100.0,
        },
        50,
    );
    assert_eq!(s.float_pos, Some((200.0, 100.0)));
    reduce(
        &mut s,
        Input::PointerButton {
            button: PointerButton::Left,
            pressed: false,
            x: px + 200.0,
            y: py + 100.0,
        },
        60,
    );
    assert_eq!(s.float_pos, Some((200.0, 100.0)));
    assert!(!s.shuttle_open);
    // A press/release with no motion toggles the shuttle instead of dragging.
    let (px, py) = hit_point(&mut s, &HitTarget::Presence, 70);
    reduce(
        &mut s,
        Input::PointerButton {
            button: PointerButton::Left,
            pressed: true,
            x: px,
            y: py,
        },
        70,
    );
    reduce(
        &mut s,
        Input::PointerButton {
            button: PointerButton::Left,
            pressed: false,
            x: px,
            y: py,
        },
        80,
    );
    assert!(s.shuttle_open);
    assert_eq!(s.float_pos.unwrap_or(start), s.current_float_pos());
}

#[test]
fn non_float_modes_do_not_drag() {
    let mut s = ui(false);
    let (px, py) = hit_point(&mut s, &HitTarget::Presence, 10);
    reduce(
        &mut s,
        Input::PointerButton {
            button: PointerButton::Left,
            pressed: true,
            x: px,
            y: py,
        },
        10,
    );
    assert!(s.drag.is_none());
    assert!(s.shuttle_open, "docked left-click toggles immediately");
}

#[test]
fn mode_and_avatar_rows_cycle_at_runtime() {
    let mut s = ui(false);
    assert_eq!(s.avatar, Avatar::HybridCore);
    let mut seen = Vec::new();
    for _ in 0..Avatar::ALL.len() {
        seen.push(s.avatar.name());
        click(&mut s, &HitTarget::IndexAvatar, 10);
    }
    assert_eq!(seen.len(), 10);
    assert_eq!(s.avatar, Avatar::HybridCore, "cycling wraps back to the default");
    assert!(seen.contains(&"pixel-reactor"));
    assert!(seen.contains(&"digital-shard-orb"));
    assert!(seen.contains(&"mesh-pixel-sphere"));
    let mut idx = seen.iter().position(|n| *n == "digital-shard-orb").unwrap();
    assert_eq!(Avatar::parse(seen[idx]), Some(Avatar::DigitalShardOrb));
    idx = seen.iter().position(|n| *n == "pixel-reactor").unwrap();
    assert_eq!(Avatar::parse(seen[idx]), Some(Avatar::PixelReactor));

    assert_eq!(s.mode, Mode::Docked);
    click(&mut s, &HitTarget::IndexMode, 20);
    assert_eq!(s.mode, Mode::Float);
    click(&mut s, &HitTarget::IndexMode, 30);
    assert_eq!(s.mode, Mode::Rail);
    click(&mut s, &HitTarget::IndexMode, 40);
    assert_eq!(s.mode, Mode::Paired);
    click(&mut s, &HitTarget::IndexMode, 50);
    assert_eq!(s.mode, Mode::Docked);
}

// ---------------------------------------------------------------- misc helpers

#[test]
fn protocol_redaction_helpers() {
    assert_eq!(
        redact_url("http://user:pw@127.0.0.1:4096/v2/events?token=secret"),
        "http://127.0.0.1:4096/v2/events?<redacted>"
    );
    assert_eq!(
        redact_url("http://127.0.0.1:4096/v2/events"),
        "http://127.0.0.1:4096/v2/events"
    );
}

#[test]
fn mode_and_look_and_form_cycle_stay_in_known_sets() {
    let mut m = Mode::Docked;
    for _ in 0..4 {
        m = m.next();
    }
    assert_eq!(m, Mode::Docked);
    let mut l = Look::Weft;
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..Look::ALL.len() {
        seen.insert(l.name());
        l = l.next();
    }
    assert_eq!(seen.len(), Look::ALL.len());
    assert_eq!(l, Look::Weft);
    let mut f = Form::Knot;
    for _ in 0..3 {
        f = f.next();
    }
    assert_eq!(f, Form::Knot);
}
