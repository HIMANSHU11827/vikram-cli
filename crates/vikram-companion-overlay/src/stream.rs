//! Streaming the assistant's words into the bubble, and the plan onto a card.
//!
//! This is the text half of the live half: [`crate::bridge`] turns events into a face, and this
//! module turns the same events into a bubble's text and a card's plan. Both are pure — they take
//! a [`WireEvent`] and a wall-clock reading and touch nothing — so the streaming behaviour is
//! testable without a socket or a sleep.
//!
//! # The whole answer, at once
//!
//! The bubble shows every character it holds from the first frame. An earlier design typed the
//! text out at 38 characters a second, which made a paragraph arrive as a moving line: the
//! beginning left the panel before the end was readable. The panel is now sized to the answer
//! (`crate::panel`), so the words land in one piece and the post-finish hold is stretched by
//! [`READ_MS_PER_CHAR`] to give the reader the time the typing head used to.
//!
//! Thought deltas (`StreamThinkingDelta`) are still not drawn at all: the bubble is the answer,
//! not the reasoning, and mixing the two would put text on screen that the runtime never
//! committed.
//!
//! # The voice level
//!
//! The stream itself has no audio, so [`Stream::set_voice`] is how the host hands it the speaking
//! envelope it owns: `vikram companion` raises it from its speaker thread, and a run with no
//! voice leaves it at zero — the bubble's equalizer then draws its one-pixel floor, which is what
//! silence looks like.
//!
//! # One bubble at a time
//!
//! A new session's turn replaces the bubble; a new turn in the same session starts a new one.
//! `MessageCommitted` carries the same text the deltas already streamed, so it is folded in
//! rather than appended twice: the committed body wins when it is the longer form of what is on
//! screen, and a second message in the same turn (text after a tool call) is appended.

use vikram_contracts::message::{Block, Message, Role};
use vikram_link::wire::{EventKind, WireEvent};

/// How long a finished bubble holds before it closes.
pub const HOLD_MS: u64 = 1_000;

/// Extra hold per character of the answer: long enough to actually read the words on screen
/// (the operator asked for reading time), short enough that the bubble clears soon after the
/// turn — and any speech — ends instead of lingering over the next thing.
pub const READ_MS_PER_CHAR: u64 = 16;

/// The most the per-character hold can add, so a long answer does not pin the bubble forever.
pub const MAX_READ_HOLD_MS: u64 = 5_000;

/// How much of the answer the bubble keeps: an answer can be a megabyte, and the bubble only ever
/// shows the end of it. Older text is dropped from the front as new text arrives, so memory and
/// per-frame cost stay bounded however long the turn runs.
pub const MAX_TEXT_CHARS: usize = 2_000;

/// What the bubble should draw right now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View<'a> {
    /// The text, whole; the panel windows it to the room it has.
    pub text: &'a str,
    /// How much of it has been typed.
    pub visible_chars: usize,
    /// The voice envelope the host last set with [`Stream::set_voice`], 0..1.
    pub level: f32,
}

/// An approval request waiting on the user's `[Yes]` / `[No]` decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingApproval {
    pub session_id: String,
    pub request_id: String,
    pub tool: String,
    pub preview: String,
}

/// A plan, as the card states it. Built from `PlanUpdated`, replaced whole by the next one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanCard {
    pub title: String,
    pub steps: Vec<String>,
    pub done: Vec<bool>,
    pub active_index: Option<usize>,
}

impl PlanCard {
    fn from_plan(plan: &vikram_runtime::types::PlanView) -> Option<Self> {
        if plan.steps.is_empty() {
            return None;
        }
        let done: Vec<bool> = plan
            .steps
            .iter()
            .map(|step| step.status == "done")
            .collect();
        let active_index = plan
            .steps
            .iter()
            .position(|step| step.status == "in_progress")
            .or_else(|| plan.steps.iter().position(|step| step.status != "done"));
        Some(Self {
            title: format!("PLAN {}/{}", plan.done(), plan.steps.len()),
            steps: plan.steps.iter().map(|step| step.title.clone()).collect(),
            done,
            active_index,
        })
    }
}

/// The bubble and the card, between two events.
#[derive(Clone, Debug, Default)]
pub struct Stream {
    text: String,
    session: Option<String>,
    turn: Option<String>,
    done_at: Option<u64>,
    plan: Option<PlanCard>,
    /// The session the live plan belongs to. The bubble is one session's words; a plan from
    /// another session is not its card, however recently it arrived.
    plan_session: Option<String>,
    /// Pending approval request for the interactive `[Yes]` / `[No]` bubble buttons.
    pending_approval: Option<PendingApproval>,
    /// The speaking envelope the host feeds, 0..1. The stream has no audio of its own; zero is
    /// silence and draws the equalizer's floor.
    voice: f32,
}

impl Stream {
    pub fn new() -> Self {
        Self::default()
    }

    /// The active session id for the bubble/stream, if known.
    pub fn session_id(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// The live plan, if any: at most one card, newest wins, cleared when the turn ends. A plan
    /// from a session other than the bubble's is not shown: the card belongs to the answer on
    /// screen, not to whatever the runtime is doing somewhere else.
    pub fn plan(&self) -> Option<&PlanCard> {
        match (&self.plan, &self.plan_session) {
            (Some(_), Some(plan_session))
                if self
                    .session
                    .as_deref()
                    .is_some_and(|session| session != plan_session) =>
            {
                None
            }
            (plan, _) => plan.as_ref(),
        }
    }

    /// The currently pending approval request, if any.
    pub fn pending_approval(&self) -> Option<&PendingApproval> {
        self.pending_approval.as_ref()
    }

    /// Clear the pending approval (e.g. after the user clicks `[Yes]` or `[No]`).
    pub fn clear_pending_approval(&mut self) {
        self.pending_approval = None;
    }

    /// Fold one event in. `event.ts_ms` is the clock; the overlay reads `view` on its own clock,
    /// which is the same `SystemTime` the link server stamps lines from.
    pub fn absorb(&mut self, event: &WireEvent) {
        match &event.event {
            EventKind::StreamStarted { session, turn } => {
                self.begin(session.as_str(), turn.as_str());
            }
            EventKind::StreamDelta {
                session,
                turn,
                text,
            } => {
                let late = self.finished_for(session.as_str(), turn.as_str());
                self.begin(session.as_str(), turn.as_str());
                self.append(text);
                if late {
                    self.done_at = Some(event.ts_ms);
                }
            }
            // The answer was withdrawn before delivery: the bubble must not keep words that are
            // no longer part of the reply.
            EventKind::StreamReset { session, turn } => {
                let ours = self.session.as_deref() == Some(session.as_str())
                    && self
                        .turn
                        .as_deref()
                        .is_none_or(|own| own.is_empty() || own == turn.as_str());
                if ours {
                    self.clear();
                }
            }
            EventKind::MessageCommitted { session, message } => {
                if message.role != Role::Assistant {
                    return;
                }
                let late = self.finished_for(session.as_str(), "");
                self.begin(session.as_str(), "");
                self.commit(&committed_text(message));
                if late {
                    self.done_at = Some(event.ts_ms);
                }
            }
            EventKind::PlanUpdated { session, plan } => match PlanCard::from_plan(plan) {
                Some(card) => {
                    self.plan_session = Some(session.as_str().to_string());
                    self.plan = Some(card);
                }
                // An emptied plan retires only its own session's card.
                None if self.plan_session.as_deref() == Some(session.as_str()) => {
                    self.plan = None;
                    self.plan_session = None;
                }
                None => {}
            },
            EventKind::ApprovalRequested(row) => {
                self.pending_approval = Some(PendingApproval {
                    session_id: row.session.as_str().to_string(),
                    request_id: row.approval.as_str().to_string(),
                    tool: row.verb.clone(),
                    preview: if row.reason.is_empty() {
                        row.resource.clone()
                    } else {
                        row.reason.clone()
                    },
                });
            }
            EventKind::ApprovalResolved { approval, .. } => {
                if self
                    .pending_approval
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == approval.as_str())
                {
                    self.pending_approval = None;
                }
            }
            // The turn is over: the card goes at once, the bubble holds its last words briefly.
            // Only the bubble's own session may close it — a turn finishing elsewhere is not this
            // answer's end.
            EventKind::TurnFinished { session, turn, .. } => {
                if self
                    .pending_approval
                    .as_ref()
                    .is_some_and(|pending| pending.session_id == session.as_str())
                {
                    self.pending_approval = None;
                }
                if self.plan_session.as_deref() == Some(session.as_str()) {
                    self.plan = None;
                    self.plan_session = None;
                }
                // The bubble's own turn: same session, and the same turn when the bubble knows
                // one — a commit can open a bubble without ever naming its turn.
                let ours = self.session.as_deref() == Some(session.as_str())
                    && self
                        .turn
                        .as_deref()
                        .is_none_or(|own| own.is_empty() || own == turn.as_str());
                if ours && self.done_at.is_none() {
                    self.done_at = Some(event.ts_ms);
                }
            }
            EventKind::Shutdown => {
                self.plan = None;
                self.plan_session = None;
                self.pending_approval = None;
                if self.done_at.is_none() && !self.text.is_empty() {
                    self.done_at = Some(event.ts_ms);
                }
            }
            _ => {}
        }
    }

    /// What to draw at `now_ms`, if anything. Closes an expired bubble; the text it holds is
    /// drawn whole.
    pub fn view(&mut self, now_ms: u64) -> Option<View<'_>> {
        if self.voice > 0.0 && self.done_at.is_some() {
            self.done_at = Some(now_ms);
        }
        if self.text.is_empty() {
            return None;
        }
        if self.is_done(now_ms) {
            self.clear();
            return None;
        }
        Some(View {
            text: &self.text,
            visible_chars: self.text.chars().count(),
            level: self.voice,
        })
    }

    /// Whether the bubble still has words to draw at `now_ms`.
    ///
    /// The host asks this before it decides whether the presence is on screen: a hidden presence
    /// must not pay for reading the answer, and this is the one fact it needs from the stream.
    pub fn open(&self, now_ms: u64) -> bool {
        !self.text.is_empty() && !self.is_done(now_ms)
    }

    /// Whether the hold after the turn's last word has run out. While speech is still playing,
    /// the bubble stays open until silence returns and the post-speech hold elapses.
    fn is_done(&self, now_ms: u64) -> bool {
        if self.voice > 0.0 {
            return false;
        }
        self.done_at
            .is_some_and(|done| now_ms >= done.saturating_add(self.hold_ms()))
    }

    /// The post-finish hold for the answer on screen: the floor plus reading time for the words
    /// that now arrive together, capped.
    fn hold_ms(&self) -> u64 {
        let chars = self.text.chars().count() as u64;
        HOLD_MS + (chars * READ_MS_PER_CHAR).min(MAX_READ_HOLD_MS)
    }

    /// Whether this session/turn already finished, so late-arriving final text keeps a close
    /// deadline instead of reopening a bubble that would stay up with no finish left to come.
    fn finished_for(&self, session: &str, turn: &str) -> bool {
        self.done_at.is_some()
            && self.session.as_deref() == Some(session)
            && (turn.is_empty() || self.turn.as_deref() == Some(turn))
    }

    /// The voice envelope the bubble's equalizer draws, 0..1. Called once per frame by the host
    /// with the level its own audio reports; anything outside 0..1 or not a number is silence.
    pub fn set_voice(&mut self, level: f32) {
        self.voice = if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    /// Update the voice envelope at `now_ms`, pushing any pending close deadline forward while
    /// speech is active so the full hold window runs after speech ends.
    pub fn set_voice_at(&mut self, level: f32, now_ms: u64) {
        self.set_voice(level);
        if self.voice > 0.0 && self.done_at.is_some() {
            self.done_at = Some(now_ms);
        }
    }

    /// Drop the bubble and the card: no feed, no words.
    pub fn clear(&mut self) {
        self.text.clear();
        self.session = None;
        self.turn = None;
        self.done_at = None;
        self.plan = None;
        self.plan_session = None;
        self.pending_approval = None;
    }

    /// A different session or turn starts a new bubble; the same one keeps its words and stops
    /// holding. The card is not touched here: a plan can arrive before its turn's first delta,
    /// and [`Stream::plan`] already keeps another session's card off the bubble's panel.
    fn begin(&mut self, session: &str, turn: &str) {
        let same = self.session.as_deref() == Some(session)
            && (turn.is_empty() || self.turn.as_deref() == Some(turn));
        if !same {
            self.text.clear();
            self.session = Some(session.to_string());
            self.turn = Some(turn.to_string());
        }
        self.done_at = None;
    }

    fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.text.push_str(text);
        self.trim_tail();
    }

    /// The committed form of the answer. The deltas have usually already shown it, so it is only
    /// folded in when it says something the bubble does not. A commit is a source of text like a
    /// delta: an answer whose only source is `MessageCommitted` lands whole, the same as one the
    /// deltas carried.
    fn commit(&mut self, committed: &str) {
        let committed = committed.trim();
        if committed.is_empty() || self.text.ends_with(committed) {
            return;
        }
        if committed.starts_with(self.text.as_str()) {
            // The fuller form of what is on screen: the prefix is unchanged, only the tail is new.
            self.text.clear();
            self.text.push_str(committed);
        } else {
            if !self.text.is_empty() {
                self.text.push('\n');
            }
            self.text.push_str(committed);
        }
        self.trim_tail();
    }

    /// Keep only the newest [`MAX_TEXT_CHARS`] characters.
    ///
    /// The cut is found from the back, so it costs the kept tail rather than the whole dropped
    /// head.
    fn trim_tail(&mut self) {
        let total = self.text.chars().count();
        if total <= MAX_TEXT_CHARS {
            return;
        }
        let Some((cut, _)) = self.text.char_indices().rev().nth(MAX_TEXT_CHARS - 1) else {
            return;
        };
        self.text.drain(..cut);
    }
}

/// The text blocks of a committed message, in order. Tool results are not the assistant's words
/// and are not drawn as if they were.
fn committed_text(message: &Message) -> String {
    message
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_contracts::{Message, SessionId, TurnId};
    use vikram_runtime::types::{PlanStepView, PlanView, RuntimeEvent};

    fn session() -> SessionId {
        SessionId::new("ses_1")
    }

    fn turn() -> TurnId {
        TurnId::new("turn_1")
    }

    fn wire(event: RuntimeEvent) -> WireEvent {
        WireEvent::from(&event)
    }

    fn delta(text: &str) -> WireEvent {
        wire(RuntimeEvent::StreamDelta {
            session: session(),
            turn: turn(),
            text: text.into(),
        })
    }

    fn finished() -> WireEvent {
        wire(RuntimeEvent::TurnFinished {
            session: session(),
            turn: turn(),
            state: vikram_runtime::types::TurnState::Idle,
            outcome: vikram_runtime::types::TurnOutcome::Completed,
        })
    }

    fn plan_event(steps: &[(&str, &str)]) -> WireEvent {
        wire(RuntimeEvent::PlanUpdated {
            session: session(),
            plan: PlanView {
                steps: steps
                    .iter()
                    .map(|(title, status)| PlanStepView {
                        title: (*title).to_string(),
                        status: (*status).to_string(),
                    })
                    .collect(),
            },
        })
    }

    #[test]
    fn a_delta_shows_the_whole_text_at_once() {
        let mut stream = Stream::new();
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "the whole answer, in one frame".into(),
            },
            1_000_000,
        ));

        let view = stream.view(1_000_000).expect("a delta opens a bubble");
        assert_eq!(view.visible_chars, view.text.chars().count());
        assert_eq!(view.text, "the whole answer, in one frame");
    }

    #[test]
    fn a_turn_end_clears_the_bubble_after_the_hold() {
        let mut stream = Stream::new();
        let start = 10_000;
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "done".into(),
            },
            start,
        ));
        stream.absorb(&timed(
            RuntimeEvent::TurnFinished {
                session: session(),
                turn: turn(),
                state: vikram_runtime::types::TurnState::Idle,
                outcome: vikram_runtime::types::TurnOutcome::Completed,
            },
            start + 500,
        ));

        assert!(stream.view(start + 500).is_some(), "the last words hold");
        let hold = stream.hold_ms();
        assert!(
            stream.view(start + 500 + hold - 1).is_some(),
            "the reading hold has not run out yet"
        );
        assert!(
            stream.view(start + 500 + hold).is_none(),
            "and then the bubble closes"
        );
        assert_eq!(stream.view(start + 60_000), None, "nothing is left to draw");
    }

    #[test]
    fn late_final_text_after_the_finish_still_disappears() {
        let mut stream = Stream::new();
        let start = 20_000;
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "late".into(),
            },
            start,
        ));
        stream.absorb(&timed(
            RuntimeEvent::TurnFinished {
                session: session(),
                turn: turn(),
                state: vikram_runtime::types::TurnState::Idle,
                outcome: vikram_runtime::types::TurnOutcome::Completed,
            },
            start + 100,
        ));
        // The committed fuller answer lands after the finish event; it gets a short hold from its
        // own arrival, not an open-ended stay.
        stream.absorb(&timed(
            RuntimeEvent::MessageCommitted {
                session: session(),
                message: Message::text(
                    Role::Assistant,
                    "late words",
                    vikram_contracts::Trust::Model,
                ),
            },
            start + 200,
        ));
        let view = stream.view(start + 200).expect("the late words show");
        assert_eq!(view.text, "late words");
        let hold = stream.hold_ms();
        assert!(stream.view(start + 200 + hold - 1).is_some());
        assert!(stream.view(start + 200 + hold).is_none(), "then it goes");
        assert_eq!(stream.view(start + 60_000), None);
    }

    #[test]
    fn a_long_answer_holds_long_enough_to_read() {
        // The whole 200 characters are on screen from the first frame, so the hold is what gives
        // the reader time: the floor plus a short per-character allowance, capped.
        let mut stream = Stream::new();
        let start = 10_000;
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "a".repeat(200),
            },
            start,
        ));
        stream.absorb(&timed(
            RuntimeEvent::TurnFinished {
                session: session(),
                turn: turn(),
                state: vikram_runtime::types::TurnState::Idle,
                outcome: vikram_runtime::types::TurnOutcome::Completed,
            },
            start + 100,
        ));

        let whole = stream
            .view(start + 100)
            .expect("the answer is on screen at once");
        assert_eq!(whole.visible_chars, 200);
        let hold = stream.hold_ms();
        assert_eq!(hold, HOLD_MS + 200 * READ_MS_PER_CHAR);
        assert!(
            stream.view(start + 100 + hold - 1).is_some(),
            "long enough to read the paragraph"
        );
        assert!(stream.view(start + 100 + hold).is_none());
    }

    #[test]
    fn a_plan_event_draws_one_card_and_a_second_plan_replaces_it() {
        let mut stream = Stream::new();
        stream.absorb(&plan_event(&[
            ("read the wire", "done"),
            ("compose the panel", "in_progress"),
            ("run the tests", "pending"),
        ]));
        let first = stream.plan().expect("a plan draws a card");
        assert_eq!(first.title, "PLAN 1/3");
        assert_eq!(first.steps.len(), 3);

        stream.absorb(&plan_event(&[("ship it", "in_progress")]));
        let second = stream.plan().expect("the newest plan wins");
        assert_eq!(second.steps, vec!["ship it".to_string()]);
        assert_eq!(second.title, "PLAN 0/1");

        stream.absorb(&finished());
        assert!(
            stream.plan().is_none(),
            "the card clears when the turn ends"
        );
    }

    #[test]
    fn a_committed_message_does_not_repeat_what_the_deltas_already_said() {
        let mut stream = Stream::new();
        let start = 4_000;
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "the answer".into(),
            },
            start,
        ));
        stream.absorb(&timed(
            RuntimeEvent::MessageCommitted {
                session: session(),
                message: Message::text(
                    Role::Assistant,
                    "the answer",
                    vikram_contracts::Trust::Model,
                ),
            },
            start + 10,
        ));
        assert_eq!(stream.text, "the answer");

        // A second message in the same turn (text after a tool call) is appended.
        stream.absorb(&timed(
            RuntimeEvent::MessageCommitted {
                session: session(),
                message: Message::text(
                    Role::Assistant,
                    "and the second half",
                    vikram_contracts::Trust::Model,
                ),
            },
            start + 20,
        ));
        assert_eq!(stream.text, "the answer\nand the second half");
    }

    #[test]
    fn a_commit_that_is_the_only_source_lands_whole() {
        let mut stream = Stream::new();
        let text = "a".repeat(76);
        stream.absorb(&timed(
            RuntimeEvent::MessageCommitted {
                session: session(),
                message: Message::text(
                    Role::Assistant,
                    text.clone(),
                    vikram_contracts::Trust::Model,
                ),
            },
            2_000,
        ));

        let view = stream.view(2_000).expect("a commit opens a bubble");
        assert_eq!(view.text, text);
        assert_eq!(view.visible_chars, 76);
    }

    #[test]
    fn a_longer_commit_replaces_the_shorter_text_at_once() {
        let mut stream = Stream::new();
        let start = 5_000;
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "abc".into(),
            },
            start,
        ));
        assert_eq!(stream.view(start + 100).expect("a bubble").text, "abc");

        stream.absorb(&timed(
            RuntimeEvent::MessageCommitted {
                session: session(),
                message: Message::text(Role::Assistant, "abcdef", vikram_contracts::Trust::Model),
            },
            start + 200,
        ));
        let view = stream.view(start + 200).expect("the bubble stays up");
        assert_eq!(view.text, "abcdef");
        assert_eq!(view.visible_chars, 6);
    }

    #[test]
    fn punctuation_does_not_stage_the_text() {
        let mut stream = Stream::new();
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "ab. and on".into(),
            },
            2_000,
        ));
        // No pause, no typing head: the sentence is whole on the first frame.
        let view = stream.view(2_000).expect("a bubble");
        assert_eq!(view.text, "ab. and on");
        assert_eq!(view.visible_chars, 10);
    }

    #[test]
    fn the_equalizer_is_flat_because_there_is_no_audio_to_show() {
        let mut stream = Stream::new();
        stream.absorb(&delta("hello"));
        let view = stream.view(1_000).expect("a bubble");
        assert_eq!(view.level, 0.0, "no audio, no level");
    }

    #[test]
    fn another_session_replaces_the_bubble_instead_of_mixing_two_answers() {
        let mut stream = Stream::new();
        stream.absorb(&delta("first"));
        stream.absorb(&wire(RuntimeEvent::StreamDelta {
            session: SessionId::new("ses_2"),
            turn: TurnId::new("turn_9"),
            text: "second".into(),
        }));
        assert_eq!(stream.text, "second");
    }

    #[test]
    fn a_huge_answer_keeps_only_a_bounded_tail() {
        let mut stream = Stream::new();
        let start = 1_000;
        let mut ts = start;
        // A megabyte of deltas, as a long turn would send it.
        let chunk = "lorem ipsum dolor sit amet ".repeat(4);
        for _ in 0..(1_048_576 / chunk.len() + 1) {
            stream.absorb(&timed(
                RuntimeEvent::StreamDelta {
                    session: session(),
                    turn: turn(),
                    text: chunk.clone(),
                },
                ts,
            ));
            ts += 1;
        }
        assert_eq!(
            stream.text.chars().count(),
            MAX_TEXT_CHARS,
            "the answer is trimmed to the tail instead of growing without bound"
        );
        assert!(
            stream.text.len() <= 4 * MAX_TEXT_CHARS,
            "a megabyte answer left {} bytes behind",
            stream.text.len()
        );

        // The newest words are the ones kept, and they still render.
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "the last line".into(),
            },
            ts,
        ));
        let view = stream.view(ts).expect("a huge answer still draws");
        assert_eq!(view.visible_chars, MAX_TEXT_CHARS);
        let (shown, length) = crate::panel::window(view.text, view.visible_chars, 66);
        assert!(shown.ends_with("the last line"), "{shown}");
        assert_eq!(length, 66);
    }

    #[test]
    fn the_visible_count_follows_the_trimmed_tail() {
        let mut stream = Stream::new();
        let chunk = "a".repeat(500);
        for _ in 0..10 {
            stream.absorb(&timed(
                RuntimeEvent::StreamDelta {
                    session: session(),
                    turn: turn(),
                    text: chunk.clone(),
                },
                1_000,
            ));
        }
        // The bubble shows all of the retained tail, not a typing head part-way through it.
        assert_eq!(
            stream.view(1_000).expect("a bubble").visible_chars,
            MAX_TEXT_CHARS
        );
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "tail".into(),
            },
            1_001,
        ));
        let view = stream.view(1_001).expect("the trimmed tail still draws");
        assert_eq!(view.visible_chars, MAX_TEXT_CHARS);
        assert!(view.text.ends_with("tail"), "the newest words are kept");
    }

    #[test]
    fn another_sessions_plan_is_not_this_bubbles_card() {
        let mut stream = Stream::new();
        stream.absorb(&delta("first"));
        // A plan for a different session must not ride on this bubble's panel.
        stream.absorb(&wire(RuntimeEvent::PlanUpdated {
            session: SessionId::new("ses_2"),
            plan: PlanView {
                steps: vec![PlanStepView {
                    title: "their work".into(),
                    status: "in_progress".into(),
                }],
            },
        }));
        assert!(
            stream.plan().is_none(),
            "the card belongs to the answer on screen, not another session"
        );

        // When that session's own bubble opens, its card is there.
        stream.absorb(&wire(RuntimeEvent::StreamDelta {
            session: SessionId::new("ses_2"),
            turn: TurnId::new("turn_9"),
            text: "second".into(),
        }));
        assert_eq!(
            stream.plan().expect("their plan").steps,
            vec!["their work".to_string()]
        );
    }

    #[test]
    fn another_sessions_turn_end_does_not_close_this_bubble() {
        let mut stream = Stream::new();
        let start = 10_000;
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "still typing".into(),
            },
            start,
        ));
        stream.absorb(&timed(
            RuntimeEvent::TurnFinished {
                session: SessionId::new("ses_2"),
                turn: TurnId::new("turn_9"),
                state: vikram_runtime::types::TurnState::Idle,
                outcome: vikram_runtime::types::TurnOutcome::Completed,
            },
            start + 100,
        ));
        assert!(
            stream.view(start + 60_000).is_some(),
            "a turn finishing elsewhere is not this answer's end"
        );

        // A stale finish for an older turn in the same session does not close it either.
        stream.absorb(&timed(
            RuntimeEvent::TurnFinished {
                session: session(),
                turn: TurnId::new("turn_0"),
                state: vikram_runtime::types::TurnState::Idle,
                outcome: vikram_runtime::types::TurnOutcome::Completed,
            },
            start + 200,
        ));
        assert!(stream.view(start + 120_000).is_some());
    }

    #[test]
    fn bubble_stays_open_while_speaking_then_holds_after_speech_ends() {
        let mut stream = Stream::new();
        let start = 10_000;
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "still speaking aloud".into(),
            },
            start,
        ));
        stream.absorb(&timed(
            RuntimeEvent::TurnFinished {
                session: session(),
                turn: turn(),
                state: vikram_runtime::types::TurnState::Idle,
                outcome: vikram_runtime::types::TurnOutcome::Completed,
            },
            start + 500,
        ));

        // Past the hold, speech is still active so the bubble remains visible.
        let hold = stream.hold_ms();
        let while_speaking = start + 500 + hold + 3_000;
        stream.set_voice_at(0.6, while_speaking);
        assert!(stream.open(while_speaking));
        assert!(stream.view(while_speaking).is_some());

        // Speech stops: the bubble holds for the full hold from when speech ended.
        let speech_ended = while_speaking + 50;
        stream.set_voice_at(0.0, speech_ended);
        assert!(stream.open(speech_ended));
        assert!(stream.view(while_speaking + hold - 1).is_some());
        assert!(!stream.open(while_speaking + hold));
        assert!(stream.view(while_speaking + hold).is_none());
    }

    #[test]
    fn plan_card_tracks_done_steps_and_active_index() {
        let mut stream = Stream::new();
        stream.absorb(&plan_event(&[
            ("read the wire", "done"),
            ("compose the panel", "in_progress"),
            ("run the tests", "pending"),
        ]));
        let card = stream.plan().expect("plan card");
        assert_eq!(card.done, vec![true, false, false]);
        assert_eq!(card.active_index, Some(1));
    }

    #[test]
    fn pending_approval_tracks_request_and_clears_on_resolve_or_turn_finish() {
        let mut stream = Stream::new();
        assert!(stream.pending_approval().is_none());

        stream.absorb(&wire(RuntimeEvent::ApprovalRequested(
            vikram_runtime::types::ApprovalPrompt {
                approval: vikram_contracts::ApprovalId::new("apv_1"),
                session: session(),
                verb: "fs.write".into(),
                resource: "src/main.rs".into(),
                reason: "write main.rs".into(),
                amendment: None,
                preview: None,
            },
        )));
        let pending = stream.pending_approval().expect("pending approval");
        assert_eq!(pending.session_id, "ses_1");
        assert_eq!(pending.request_id, "apv_1");
        assert_eq!(pending.tool, "fs.write");
        assert_eq!(pending.preview, "write main.rs");

        stream.absorb(&wire(RuntimeEvent::ApprovalResolved {
            approval: vikram_contracts::ApprovalId::new("apv_1"),
            allowed: true,
        }));
        assert!(stream.pending_approval().is_none());

        // TurnFinished for the same session also clears a pending approval.
        stream.absorb(&wire(RuntimeEvent::ApprovalRequested(
            vikram_runtime::types::ApprovalPrompt {
                approval: vikram_contracts::ApprovalId::new("apv_2"),
                session: session(),
                verb: "shell.exec".into(),
                resource: "cargo test".into(),
                reason: "run tests".into(),
                amendment: None,
                preview: None,
            },
        )));
        assert!(stream.pending_approval().is_some());
        stream.absorb(&finished());
        assert!(stream.pending_approval().is_none());
    }

    /// A wire event with a chosen `ts_ms`, for a deterministic clock.
    fn timed(event: RuntimeEvent, ts_ms: u64) -> WireEvent {
        let mut wire = WireEvent::from(&event);
        wire.ts_ms = ts_ms;
        wire
    }
}
