//! `vikram-presence`: Plane 0 Reflex Bus + GUM + 4-State Attention Gate and
//! Plane 1 `<200ms` System 1 Talker + Stateless Companion Pet FSM.

pub mod arbiter;
pub mod barge_in;
pub mod gate;
pub mod gum;
pub mod pet;
pub mod reflex;
pub mod talker;

pub use arbiter::{
    Arbiter, ArbiterAction, ArbiterSignal, ArbiterSource, BUTTON_PRIORITY, STOP_PRIORITY,
    USER_INPUT_PRIORITY, VOICE_PRIORITY,
};
pub use barge_in::BargeInController;
pub use gate::{
    AnnouncementWindow, AnnouncementWindowState, Attention, AttentionGate, AttentionPresence,
    AttentionSeverity, AttentionVerdict, GateDecision, MAX_PROACTIVE_INTERRUPTIONS_PER_HOUR,
    QueuedAnnouncement, QuietMode, SLIDING_WINDOW_HOUR_MS, Urgency,
};
pub use gum::{FlowState, GumProposition, GumSnapshot, GumStore};
pub use pet::{PetFrame, PetMood, PetStateMachine, PointTarget};
pub use reflex::{
    AMBIENT_BUS_CAPACITY, AmbientEvent, AmbientEventBus, AmbientSignal, AmbientSource,
    DEFAULT_MIN_SALIENCE_URGENCY, ReflexAction, ReflexRouter,
};
pub use talker::{TalkerEngine, TalkerResponse, TalkerState};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PresenceError {
    #[error("kernel error: {0}")]
    Kernel(#[from] vikram_kernel::KernelError),

    #[error("memory error: {0}")]
    Memory(#[from] vikram_memory::MemoryError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("plane 2 coordinator dispatch queue is full")]
    DispatchQueueFull,

    #[error("plane 2 coordinator channel is closed")]
    CoordinatorClosed,
}

pub type Result<T> = std::result::Result<T, PresenceError>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{
        BeliefSnapshot, DeliveryMode, EventMsg, Op, OutcomeSummary, PendingAwakeable,
        SessionBelief, SessionState, SharedBeliefStore, Submission, TurnOutcome,
    };
    use vikram_memory::BiTemporalStore;

    #[test]
    fn reflex_router_drops_routine_heartbeats_at_zero_cost_and_promotes_salient_events() {
        let router = ReflexRouter::new(40);

        let routine_hb = AmbientEvent {
            id: "evt-hb-1".into(),
            source: AmbientSource::CronHeartbeat,
            summary: "HEARTBEAT_OK".into(),
            urgency: 80,
            payload: json!({ "status": "ok" }),
            ts_ms: 1_000,
            is_routine_heartbeat: true,
        };
        assert_eq!(router.evaluate(routine_hb), ReflexAction::DropHeartbeatOk);

        let low_urgency_git = AmbientEvent {
            id: "evt-git-1".into(),
            source: AmbientSource::GitWatch,
            summary: "tmp file touched".into(),
            urgency: 15,
            payload: json!({ "path": ".git/index.lock" }),
            ts_ms: 1_005,
            is_routine_heartbeat: false,
        };
        assert_eq!(
            router.evaluate(low_urgency_git),
            ReflexAction::DropHeartbeatOk
        );

        let ci_failure = AmbientEvent {
            id: "evt-ci-1".into(),
            source: AmbientSource::CiWebhook,
            summary: "main build failed on cargo test".into(),
            urgency: 85,
            payload: json!({ "workflow": "ci", "conclusion": "failure" }),
            ts_ms: 1_010,
            is_routine_heartbeat: false,
        };
        let action = router.evaluate(ci_failure);
        match action {
            ReflexAction::PromoteSignal(sig) => {
                assert_eq!(sig.id, "evt-ci-1");
                assert_eq!(sig.source, AmbientSource::CiWebhook);
                assert_eq!(sig.urgency, 85);
            }
            ReflexAction::DropHeartbeatOk => panic!("expected CI failure to be promoted"),
        }

        let speech = AmbientEvent {
            id: "evt-vad-1".into(),
            source: AmbientSource::AudioVad,
            summary: "what are the workers doing".into(),
            urgency: 75,
            payload: json!({ "transcript": "what are the workers doing" }),
            ts_ms: 1_020,
            is_routine_heartbeat: false,
        };
        assert!(matches!(
            router.evaluate(speech),
            ReflexAction::PromoteSignal(_)
        ));

        assert_eq!(router.dropped_count(), 2);
        assert_eq!(router.promoted_count(), 2);
    }

    #[tokio::test]
    async fn attention_gate_respects_deep_focus_and_escalates_pending_awakeables() {
        let gum_store = GumStore::new();
        gum_store.observe_flow(FlowState::DeepFocus).await;
        gum_store
            .observe_window("neovim", Some("editing kernel".into()))
            .await;
        gum_store
            .upsert_proposition("focus", "deep coding session", 0.9, 1_000)
            .await
            .unwrap();
        let deep_focus = gum_store.snapshot().await;
        assert_eq!(deep_focus.flow_state, FlowState::DeepFocus);
        assert_eq!(deep_focus.active_window.as_deref(), Some("neovim"));

        let empty_belief = BeliefSnapshot::default();

        // Non-critical CI update during DeepFocus must NOT interrupt
        let non_critical = AmbientSignal {
            id: "sig-1".into(),
            source: AmbientSource::CiWebhook,
            summary: "PR preview deployed".into(),
            urgency: 70,
            payload: json!({}),
            ts_ms: 1_100,
        };
        let decision = AttentionGate::decide(&non_critical, &deep_focus, &empty_belief);
        assert!(
            matches!(decision, GateDecision::AmbientSurface { .. }),
            "expected AmbientSurface during DeepFocus, got {decision:?}"
        );

        // Low-urgency noise drops to Silence
        let noise = AmbientSignal {
            id: "sig-noise".into(),
            source: AmbientSource::ScreenA11y,
            summary: "cursor blink".into(),
            urgency: 10,
            payload: json!({}),
            ts_ms: 1_150,
        };
        assert!(matches!(
            AttentionGate::decide(&noise, &deep_focus, &empty_belief),
            GateDecision::Silence { .. }
        ));

        // Pending Awakeable escalates to InterruptNow even during DeepFocus
        let belief_with_awakeable = BeliefSnapshot {
            version: 4,
            pending_awakeables: vec![PendingAwakeable {
                awakeable_id: "awk-deploy-1".into(),
                session_id: "ses-1".into(),
                label: "Approve prod deploy".into(),
                created_ms: 1_180,
            }],
            ..Default::default()
        };
        let approval_sig = AmbientSignal {
            id: "sig-awk".into(),
            source: AmbientSource::HiveEvent,
            summary: "Approval requested for prod deploy".into(),
            urgency: 78,
            payload: json!({ "awakeable_id": "awk-deploy-1" }),
            ts_ms: 1_200,
        };
        let escalated = AttentionGate::decide(&approval_sig, &deep_focus, &belief_with_awakeable);
        match escalated {
            GateDecision::InterruptNow {
                awakeable_id,
                priority,
                ..
            } => {
                assert_eq!(awakeable_id.as_deref(), Some("awk-deploy-1"));
                assert!(priority >= 85);
            }
            other => panic!("expected InterruptNow for pending awakeable, got {other:?}"),
        }

        // InCall suppresses non-critical awakeable to AmbientSurface, unless critical
        gum_store.observe_flow(FlowState::InCall).await;
        let in_call = gum_store.snapshot().await;
        let suppressed = AttentionGate::decide(&approval_sig, &in_call, &belief_with_awakeable);
        assert!(matches!(suppressed, GateDecision::AmbientSurface { .. }));

        // Active flow batches medium urgency into BatchDigest
        gum_store.observe_flow(FlowState::Active).await;
        let active = gum_store.snapshot().await;
        assert!(matches!(
            AttentionGate::decide(&non_critical, &active, &empty_belief),
            GateDecision::BatchDigest { .. }
        ));
    }

    #[tokio::test]
    async fn talker_reads_shared_belief_lock_free_under_5ms_and_dispatches_non_blocking() {
        let belief_store = SharedBeliefStore::new();
        belief_store.update(|snap| {
            snap.active_sessions.insert(
                "ses-alpha".into(),
                SessionBelief {
                    session_id: "ses-alpha".into(),
                    epoch: 3,
                    state: SessionState::Running,
                    active_step: 4,
                    active_tools: vec!["cargo.test".into()],
                    summary: Some("running integration suite".into()),
                },
            );
        });

        let kg = Arc::new(BiTemporalStore::open_in_memory().await.unwrap());
        let (tx, mut rx) = mpsc::channel::<Submission>(16);
        let talker = TalkerEngine::new(belief_store, Some(kg.clone()), tx);

        // 1. Status query reads belief lock-free in <5ms and does NOT touch Plane 2 channel
        let status_resp = talker
            .handle_utterance("ses-alpha", "what are the workers doing right now?")
            .await
            .unwrap();
        assert_eq!(status_resp.state, TalkerState::Speaking);
        assert_eq!(status_resp.delegated_epoch, None);
        assert!(
            status_resp.elapsed_us < 5_000,
            "status query took {}us (>= 5ms)",
            status_resp.elapsed_us
        );
        assert!(status_resp.text.contains("ses-alpha"));
        assert!(status_resp.text.contains("running integration suite"));
        assert!(
            rx.try_recv().is_err(),
            "status query must not dispatch to Plane 2"
        );

        // 2. Engineering utterance dispatches non-blocking Steer Submission in <5ms
        let dispatch_resp = talker
            .handle_utterance("ses-alpha", "fix the clippy warnings in vikram-presence")
            .await
            .unwrap();
        assert_eq!(dispatch_resp.state, TalkerState::FastDispatch);
        assert_eq!(dispatch_resp.delegated_epoch, Some(4));
        assert!(
            dispatch_resp.elapsed_us < 5_000,
            "fast dispatch took {}us (>= 5ms)",
            dispatch_resp.elapsed_us
        );

        let sub = rx.try_recv().expect("expected non-blocking submission");
        assert_eq!(sub.session_id, "ses-alpha");
        assert_eq!(sub.epoch, 4);
        assert_eq!(
            sub.op,
            Op::UserPrompt {
                text: "fix the clippy warnings in vikram-presence".into(),
                delivery: DeliveryMode::Steer,
            }
        );

        kg.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn talker_barge_in_flushes_speech_and_increments_epoch() {
        let belief_store = SharedBeliefStore::new();
        let (tx, mut rx) = mpsc::channel::<Submission>(16);
        let talker = TalkerEngine::new(belief_store, None, tx);

        let speech_token = CancellationToken::new();
        talker.register_speech_token(speech_token.clone());
        assert_eq!(talker.state(), TalkerState::Speaking);
        assert!(!speech_token.is_cancelled());

        let epoch_before = talker.epoch();
        let new_epoch = talker.barge_in("ses-voice").unwrap();

        assert_eq!(new_epoch, epoch_before + 1);
        assert_eq!(talker.epoch(), new_epoch);
        assert_eq!(talker.state(), TalkerState::Flushing);
        assert!(
            speech_token.is_cancelled(),
            "active speech CancellationToken must be cancelled immediately"
        );

        let interrupt_sub = rx.try_recv().expect("expected Op::Interrupt submission");
        assert_eq!(interrupt_sub.session_id, "ses-voice");
        assert_eq!(interrupt_sub.epoch, new_epoch);
        assert_eq!(interrupt_sub.op, Op::Interrupt);
    }

    #[test]
    fn pet_fsm_folds_belief_and_gate_into_frames() {
        let idle_belief = BeliefSnapshot::default();
        let sleeping = PetStateMachine::compute_frame(&idle_belief, TalkerState::Idle, None);
        assert_eq!(sleeping.mood, PetMood::Sleeping);
        assert_eq!(sleeping.active_sessions, 0);
        assert_eq!(sleeping.pending_approvals, 0);

        let mut sessions = HashMap::new();
        sessions.insert(
            "ses-1".into(),
            SessionBelief {
                session_id: "ses-1".into(),
                epoch: 2,
                state: SessionState::Running,
                active_step: 3,
                active_tools: vec!["fs.edit".into()],
                summary: Some("updating pet fsm".into()),
            },
        );
        let working_belief = BeliefSnapshot {
            version: 7,
            active_sessions: sessions,
            pending_awakeables: Vec::new(),
            recent_outcomes: vec![OutcomeSummary {
                session_id: "ses-0".into(),
                epoch: 1,
                outcome: TurnOutcome::Completed,
                ts_ms: 900,
            }],
        };

        let working = PetStateMachine::compute_frame(&working_belief, TalkerState::Idle, None);
        assert_eq!(working.mood, PetMood::Working);
        assert_eq!(working.active_sessions, 1);
        assert_eq!(working.version, 7);

        let gate_alert = GateDecision::InterruptNow {
            prompt: "Approve database migration".into(),
            priority: 95,
            awakeable_id: Some("awk-9".into()),
        };
        let alerted =
            PetStateMachine::compute_frame(&working_belief, TalkerState::Idle, Some(&gate_alert));
        assert_eq!(alerted.mood, PetMood::Alert);
        assert_eq!(alerted.badge.as_deref(), Some("P95"));
        assert_eq!(
            alerted.speech_bubble.as_deref(),
            Some("Approve database migration")
        );

        let mut fsm = PetStateMachine::new();
        let ev_frame = fsm.on_event(
            &EventMsg::ApprovalRequested {
                request_id: "req-42".into(),
                tool: "shell.exec".into(),
                preview: "rm -rf target".into(),
            },
            &working_belief,
        );
        assert_eq!(ev_frame.mood, PetMood::Alert);
        assert_eq!(ev_frame.badge.as_deref(), Some("approve:shell.exec"));
        assert_eq!(ev_frame.pending_approvals, 1);
    }

    #[tokio::test]
    async fn talker_does_not_hijack_engineering_utterances_with_status_or_worker_substrings() {
        let belief_store = SharedBeliefStore::new();
        belief_store.update(|snap| {
            snap.active_sessions.insert(
                "ses-eng".into(),
                SessionBelief {
                    session_id: "ses-eng".into(),
                    epoch: 1,
                    state: SessionState::Running,
                    active_step: 2,
                    active_tools: vec!["cargo.check".into()],
                    summary: Some("checking status handler".into()),
                },
            );
        });

        let (tx, mut rx) = mpsc::channel::<Submission>(16);
        let talker = TalkerEngine::new(belief_store, None, tx);

        for prompt in [
            "fix the HTTP status code bug",
            "add a worker pool",
            "remember to refactor the hives module",
        ] {
            let resp = talker.handle_utterance("ses-eng", prompt).await.unwrap();
            assert_eq!(
                resp.state,
                TalkerState::FastDispatch,
                "expected FastDispatch for `{prompt}`"
            );
            assert!(
                resp.delegated_epoch.is_some(),
                "expected delegated epoch for `{prompt}`"
            );
            let sub = rx
                .try_recv()
                .unwrap_or_else(|_| panic!("expected Plane 2 submission for `{prompt}`"));
            assert_eq!(
                sub.op,
                Op::UserPrompt {
                    text: prompt.to_owned(),
                    delivery: DeliveryMode::Steer,
                }
            );
        }

        let status_resp = talker
            .handle_utterance("ses-eng", "what's the status?")
            .await
            .unwrap();
        assert_eq!(status_resp.state, TalkerState::Speaking);
        assert_eq!(status_resp.delegated_epoch, None);
        assert!(status_resp.text.contains("ses-eng"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn talker_inherits_existing_session_epoch_on_barge_in() {
        let belief_store = SharedBeliefStore::new();
        belief_store.update(|snap| {
            snap.active_sessions.insert(
                "ses-3".into(),
                SessionBelief {
                    session_id: "ses-3".into(),
                    epoch: 3,
                    state: SessionState::Running,
                    active_step: 1,
                    active_tools: Vec::new(),
                    summary: None,
                },
            );
        });

        let (tx, mut rx) = mpsc::channel::<Submission>(16);
        let talker = TalkerEngine::new(belief_store, None, tx);

        assert_eq!(talker.session_epoch("ses-3"), 3);
        let new_epoch = talker.barge_in("ses-3").unwrap();
        assert_eq!(new_epoch, 4);
        assert_eq!(talker.session_epoch("ses-3"), 4);

        let sub = rx.try_recv().expect("expected Op::Interrupt");
        assert_eq!(sub.session_id, "ses-3");
        assert_eq!(sub.epoch, 4);
        assert_eq!(sub.op, Op::Interrupt);
    }

    #[tokio::test]
    async fn attention_gate_ignores_spoofed_awakeable_id_and_unrelated_hive_events() {
        let gum_store = GumStore::new();
        gum_store.observe_flow(FlowState::DeepFocus).await;
        let deep_focus = gum_store.snapshot().await;

        let belief_with_awakeable = BeliefSnapshot {
            version: 5,
            pending_awakeables: vec![PendingAwakeable {
                awakeable_id: "awk-real-1".into(),
                session_id: "ses-real".into(),
                label: "Approve prod deploy".into(),
                created_ms: 1_000,
            }],
            ..Default::default()
        };

        let spoofed_sig = AmbientSignal {
            id: "sig-spoof".into(),
            source: AmbientSource::HiveEvent,
            summary: "Approval requested".into(),
            urgency: 75,
            payload: json!({ "awakeable_id": "awk-spoofed-999" }),
            ts_ms: 1_100,
        };
        let spoof_decision =
            AttentionGate::decide(&spoofed_sig, &deep_focus, &belief_with_awakeable);
        assert!(
            matches!(spoof_decision, GateDecision::AmbientSurface { .. }),
            "spoofed awakeable_id must not escalate, got {spoof_decision:?}"
        );

        let unrelated_hive = AmbientSignal {
            id: "sig-hive-unrelated".into(),
            source: AmbientSource::HiveEvent,
            summary: "worker pool scaled up".into(),
            urgency: 75,
            payload: json!({ "workers": 4 }),
            ts_ms: 1_200,
        };
        let hive_decision =
            AttentionGate::decide(&unrelated_hive, &deep_focus, &belief_with_awakeable);
        assert!(
            matches!(hive_decision, GateDecision::AmbientSurface { .. }),
            "unrelated HiveEvent must not bind to pending_awakeables.first(), got {hive_decision:?}"
        );

        let session_approval = AmbientSignal {
            id: "sig-ses-approval".into(),
            source: AmbientSource::HiveEvent,
            summary: "Approval requested for session".into(),
            urgency: 70,
            payload: json!({ "session_id": "ses-real" }),
            ts_ms: 1_300,
        };
        match AttentionGate::decide(&session_approval, &deep_focus, &belief_with_awakeable) {
            GateDecision::InterruptNow { awakeable_id, .. } => {
                assert_eq!(awakeable_id.as_deref(), Some("awk-real-1"));
            }
            other => panic!("expected matching session approval to interrupt, got {other:?}"),
        }
    }

    #[test]
    fn pet_points_and_waits_until_user_confirms() {
        let belief = BeliefSnapshot::default();
        let mut fsm = PetStateMachine::new();
        let target = PointTarget {
            label: "Save button".into(),
            x: 42,
            y: 17,
        };
        let frame = fsm.point_and_wait(target.clone(), &belief);
        assert_eq!(frame.point_target.as_ref(), Some(&target));
        // A later event frame keeps pointing until the user confirms.
        let next = fsm.on_event(&EventMsg::TurnStarted, &belief);
        assert_eq!(next.point_target.as_ref(), Some(&target));
        assert_eq!(fsm.confirm_point(), Some(target));
        assert_eq!(fsm.confirm_point(), None);
        let after = fsm.on_event(&EventMsg::TurnStarted, &belief);
        assert_eq!(after.point_target, None);
    }

    #[test]
    fn pet_shows_and_clears_answer_card() {
        let belief = BeliefSnapshot::default();
        let mut fsm = PetStateMachine::new();
        let frame = fsm.show_answer_card("Done: 12 files moved to Trash.", &belief);
        assert_eq!(
            frame.answer_card.as_deref(),
            Some("Done: 12 files moved to Trash.")
        );
        let next = fsm.on_event(&EventMsg::TurnStarted, &belief);
        assert_eq!(
            next.answer_card.as_deref(),
            Some("Done: 12 files moved to Trash.")
        );
        fsm.clear_answer_card();
        let cleared = fsm.on_event(&EventMsg::TurnStarted, &belief);
        assert_eq!(cleared.answer_card, None);
    }

    #[test]
    fn pet_fsm_accumulates_text_deltas_with_bounded_buffer_and_resets() {
        let belief = BeliefSnapshot::default();
        let mut fsm = PetStateMachine::new();

        let f1 = fsm.on_event(
            &EventMsg::TextDelta {
                text: "Hello".into(),
            },
            &belief,
        );
        assert_eq!(f1.speech_bubble.as_deref(), Some("Hello"));

        let f2 = fsm.on_event(
            &EventMsg::TextDelta {
                text: ", world".into(),
            },
            &belief,
        );
        assert_eq!(f2.speech_bubble.as_deref(), Some("Hello, world"));

        let f3 = fsm.on_event(&EventMsg::TextDelta { text: ".".into() }, &belief);
        assert_eq!(f3.speech_bubble.as_deref(), Some("Hello, world."));

        // Rolling cap at 120 chars
        let long_chunk = "x".repeat(130);
        let f_long = fsm.on_event(&EventMsg::TextDelta { text: long_chunk }, &belief);
        let bubble = f_long.speech_bubble.expect("expected speech bubble");
        assert_eq!(bubble.chars().count(), 120);
        assert!(bubble.ends_with("xxx"));

        // Reset on StepStarted / TurnStarted / TurnFinished
        fsm.on_event(&EventMsg::StepStarted { step: 2 }, &belief);
        let f_after_step = fsm.on_event(
            &EventMsg::TextDelta {
                text: "Next step".into(),
            },
            &belief,
        );
        assert_eq!(f_after_step.speech_bubble.as_deref(), Some("Next step"));

        fsm.on_event(
            &EventMsg::TurnFinished {
                outcome: TurnOutcome::Completed,
                usage: Default::default(),
            },
            &belief,
        );
        let f_after_turn = fsm.on_event(
            &EventMsg::TextDelta {
                text: "Fresh turn".into(),
            },
            &belief,
        );
        assert_eq!(f_after_turn.speech_bubble.as_deref(), Some("Fresh turn"));
    }

    #[test]
    fn startup_greeting_shows_in_the_pet_speech_bubble() {
        let belief = BeliefSnapshot::default();
        let mut fsm = PetStateMachine::new();
        let frame = fsm.startup_greeting("  Hey, I'm Vikram.  ", &belief);
        assert_eq!(frame.speech_bubble.as_deref(), Some("Hey, I'm Vikram."));
        assert_eq!(frame.mood, PetMood::Happy);
        assert_eq!(frame.animation, "greeting");

        let quiet = fsm.startup_greeting("   ", &belief);
        assert!(
            quiet.speech_bubble.is_none(),
            "empty greeting shows nothing"
        );
    }
}
