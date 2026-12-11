//! Streaming the assistant's words into the bubble, and the plan onto a card.
//!
//! This is the text half of the live half: [`crate::bridge`] turns events into a face, and this
//! module turns the same events into a bubble's text and a card's plan. Both are pure — they take
//! a [`WireEvent`] and a wall-clock reading and touch nothing — so the streaming behaviour is
//! testable without a socket or a sleep.
//!
//! # The rate, as specified
//!
//! `docs/design/ui-language.md` §6 fixes the typing rate at **38 characters a second for speech
//! and 75 for thought, with punctuation pauses**. The speech rate is what the bubble uses: one
//! character every `1_000_000 / 38` µs. The design document names the pauses but not their length,
//! so the two constants here are this module's choice: [`STOP_PAUSE_US`] after `.`, `!` and `?`,
//! and [`CLAUSE_PAUSE_US`] after `,`, `;` and `:`. Thought deltas (`StreamThinkingDelta`) are not
//! drawn at all: the bubble is the answer, not the reasoning, and mixing the two would put text
//! on screen that the runtime never committed.
//!
//! # The voice level
//!
//! The stream itself has no audio, so [`Stream::set_voice`] is how the host hands it the speaking
//! envelope it owns: `vikram companion` raises it from its speaker thread, and a run with no
//! voice leaves it at zero — the bubble's equalizer then draws its one-cell floor, which is what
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

/// Speech typing rate, from `docs/design/ui-language.md` §6.
pub const PROSE_CHARS_PER_SEC: u64 = 38;

/// Thought typing rate, from the same table. Not drawn here; kept so the numbers live together.
pub const THOUGHT_CHARS_PER_SEC: u64 = 75;

/// How long a finished bubble holds before it closes.
pub const HOLD_MS: u64 = 1_200;

/// The pause after a sentence stops: the document specifies pauses, not their length.
pub const STOP_PAUSE_US: u64 = 180_000;

/// The pause after a clause break, same caveat.
pub const CLAUSE_PAUSE_US: u64 = 90_000;

/// How much of the answer the bubble keeps: an answer can be a megabyte, and the bubble only ever
/// shows the end of it. Older text is dropped from the front as new text arrives, so memory and
/// per-frame cost stay bounded however long the turn runs.
pub const MAX_TEXT_CHARS: usize = 2_000;

/// Microseconds one character of speech takes.
const MICROS_PER_CHAR: u64 = 1_000_000 / PROSE_CHARS_PER_SEC;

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

/// A plan, as the card states it. Built from `PlanUpdated`, replaced whole by the next one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanCard {
    pub title: String,
    pub steps: Vec<String>,
}

impl PlanCard {
    fn from_plan(plan: &vikram_runtime::types::PlanView) -> Option<Self> {
        if plan.steps.is_empty() {
            return None;
        }
        Some(Self {
            title: format!("PLAN {}/{}", plan.done(), plan.steps.len()),
            steps: plan.steps.iter().map(|step| step.title.clone()).collect(),
        })
    }
}

/// The bubble and the card, between two events.
#[derive(Clone, Debug, Default)]
pub struct Stream {
    text: String,
    visible: usize,
    /// The byte offset of the character at `visible`: the typing head. Kept so [`Stream::advance`]
    /// reads one character instead of walking the answer from the start on every frame.
    head_at: usize,
    /// When the character at index `visible` becomes due, on the stream's clock, in µs.
    at_us: u64,
    session: Option<String>,
    turn: Option<String>,
    done_at: Option<u64>,
    /// Whether the post-finish hold has been restarted at the moment the typing head caught
    /// up with the finished text. The hold always runs from that catch-up, never from the
    /// finish itself: a long answer types out slower than it arrived, and expiring at
    /// finish+`HOLD_MS` would cut its last words off mid-sentence.
    hold_restarted: bool,
    plan: Option<PlanCard>,
    /// The session the live plan belongs to. The bubble is one session's words; a plan from
    /// another session is not its card, however recently it arrived.
    plan_session: Option<String>,
    /// The speaking envelope the host feeds, 0..1. The stream has no audio of its own; zero is
    /// silence and draws the equalizer's floor.
    voice: f32,
}

impl Stream {
    pub fn new() -> Self {
        Self::default()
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
                self.begin(session.as_str(), turn.as_str());
                self.append(text, event.ts_ms);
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
                self.begin(session.as_str(), "");
                self.commit(&committed_text(message), event.ts_ms);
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
            // The turn is over: the card goes at once, the bubble holds its last words briefly.
            // Only the bubble's own session may close it — a turn finishing elsewhere is not this
            // answer's end.
            EventKind::TurnFinished { session, turn, .. } => {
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
                if ours && self.done_at.is_none() && !self.text.is_empty() {
                    self.done_at = Some(event.ts_ms);
                }
            }
            EventKind::Shutdown => {
                self.plan = None;
                self.plan_session = None;
                if self.done_at.is_none() && !self.text.is_empty() {
                    self.done_at = Some(event.ts_ms);
                }
            }
            _ => {}
        }
    }

    /// What to draw at `now_ms`, if anything. Advances the typing head, closes an expired bubble.
    pub fn view(&mut self, now_ms: u64) -> Option<View<'_>> {
        if self.voice > 0.0 && self.done_at.is_some() {
            self.done_at = Some(now_ms);
        }
        if self.text.is_empty() {
            return None;
        }
        self.advance(now_ms);
        // The hold runs from when the last word was both said and shown: a backlog of
        // untyped text keeps the bubble open past the finish, and when the head catches
        // up the deadline restarts from that moment, once.
        if self.done_at.is_some() && self.head_at >= self.text.len() && !self.hold_restarted {
            self.done_at = Some(now_ms);
            self.hold_restarted = true;
        }
        if self.is_done(now_ms) {
            self.clear();
            return None;
        }
        Some(View {
            text: &self.text,
            visible_chars: self.visible,
            level: self.voice,
        })
    }

    /// Whether the bubble still has words to draw at `now_ms`, without advancing the typing head.
    ///
    /// The host asks this before it decides whether the presence is on screen: a hidden presence
    /// must not pay for reading the answer, and this is the one fact it needs from the stream.
    pub fn open(&self, now_ms: u64) -> bool {
        !self.text.is_empty() && !self.is_done(now_ms)
    }

    /// Whether the hold after the turn's last word has run out. While speech is still playing, the
    /// bubble stays open until silence returns and the post-speech hold elapses; and while
    /// untyped text remains, the hold has not started yet (see `hold_restarted`).
    fn is_done(&self, now_ms: u64) -> bool {
        if self.voice > 0.0 {
            return false;
        }
        self.head_at >= self.text.len()
            && self
                .done_at
                .is_some_and(|done| now_ms >= done.saturating_add(HOLD_MS))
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
        self.visible = 0;
        self.head_at = 0;
        self.at_us = 0;
        self.session = None;
        self.turn = None;
        self.done_at = None;
        self.hold_restarted = false;
        self.plan = None;
        self.plan_session = None;
    }

    /// A different session or turn starts a new bubble; the same one keeps typing and stops
    /// holding. The card is not touched here: a plan can arrive before its turn's first delta,
    /// and [`Stream::plan`] already keeps another session's card off the bubble's panel.
    fn begin(&mut self, session: &str, turn: &str) {
        let same = self.session.as_deref() == Some(session)
            && (turn.is_empty() || self.turn.as_deref() == Some(turn));
        if !same {
            self.text.clear();
            self.visible = 0;
            self.head_at = 0;
            self.at_us = 0;
            self.session = Some(session.to_string());
            self.turn = Some(turn.to_string());
        }
        self.done_at = None;
        self.hold_restarted = false;
    }

    fn append(&mut self, text: &str, ts_ms: u64) {
        if text.is_empty() {
            return;
        }
        // The head is at the end of the text exactly when every character so far has been typed.
        let caught_up = self.head_at == self.text.len();
        self.text.push_str(text);
        if caught_up {
            let due = ts_ms.saturating_mul(1_000).saturating_add(MICROS_PER_CHAR);
            self.at_us = self.at_us.max(due);
        }
        self.trim_tail();
    }

    /// The committed form of the answer. The deltas have usually already shown it, so it is only
    /// folded in when it says something the bubble does not.
    ///
    /// A commit is a source of text like a delta: when the typing head had caught up, the new
    /// characters are scheduled from `ts_ms`, so an answer whose only source is `MessageCommitted`
    /// still types at the documented rate instead of landing in one frame.
    fn commit(&mut self, committed: &str, ts_ms: u64) {
        let committed = committed.trim();
        if committed.is_empty() || self.text.ends_with(committed) {
            return;
        }
        // The head is at the end of the text exactly when every character so far has been typed.
        // Measure before the text grows, the same as `append`.
        let caught_up = self.head_at == self.text.len();
        if committed.starts_with(self.text.as_str()) {
            // The fuller form of what is on screen: the prefix — and the typing head inside it —
            // are unchanged, so only the tail is new.
            self.text.clear();
            self.text.push_str(committed);
        } else {
            if !self.text.is_empty() {
                self.text.push('\n');
            }
            self.text.push_str(committed);
        }
        if caught_up {
            let due = ts_ms.saturating_mul(1_000).saturating_add(MICROS_PER_CHAR);
            self.at_us = self.at_us.max(due);
        }
        self.trim_tail();
    }

    /// Keep only the newest [`MAX_TEXT_CHARS`] characters.
    ///
    /// The cut is found from the back, so it costs the kept tail rather than the whole dropped
    /// head; the typing head moves back by the bytes that went with it.
    fn trim_tail(&mut self) {
        let total = self.text.chars().count();
        if total <= MAX_TEXT_CHARS {
            return;
        }
        let Some((cut, _)) = self.text.char_indices().rev().nth(MAX_TEXT_CHARS - 1) else {
            return;
        };
        self.text.drain(..cut);
        self.visible = self.visible.saturating_sub(total - MAX_TEXT_CHARS);
        self.head_at = self.head_at.saturating_sub(cut);
    }

    /// Reveal every character whose turn has come.
    fn advance(&mut self, now_ms: u64) {
        let now_us = now_ms.saturating_mul(1_000);
        // `head_at` points at the first character not yet revealed, so each character costs one
        // `next()` however long the answer is. Running out of text ends the loop; `get` means a
        // head that ever drifted off a character boundary would stop the typing, not panic.
        while now_us >= self.at_us {
            let Some(character) = self
                .text
                .get(self.head_at..)
                .and_then(|rest| rest.chars().next())
            else {
                break;
            };
            self.head_at += character.len_utf8();
            self.visible += 1;
            self.at_us = self
                .at_us
                .saturating_add(MICROS_PER_CHAR + pause_us(character));
        }
    }
}

/// The extra wait after `character`, if it ends a sentence or a clause.
fn pause_us(character: char) -> u64 {
    match character {
        '.' | '!' | '?' => STOP_PAUSE_US,
        ',' | ';' | ':' => CLAUSE_PAUSE_US,
        _ => 0,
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
    fn a_stream_delta_grows_the_visible_text_at_the_documented_rate() {
        let mut stream = Stream::new();
        let start = 1_000_000;
        let text = "a".repeat(PROSE_CHARS_PER_SEC as usize * 2);
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text,
            },
            start,
        ));

        assert_eq!(
            stream
                .view(start)
                .expect("a delta opens a bubble")
                .visible_chars,
            0
        );
        assert_eq!(
            stream.view(start + 1_000).unwrap().visible_chars as u64,
            PROSE_CHARS_PER_SEC,
            "one second of speech is exactly the documented rate"
        );
        assert!(
            stream.view(start + 5_000).unwrap().visible_chars as u64 <= PROSE_CHARS_PER_SEC * 5 + 1
        );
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
        assert!(
            stream.view(start + 500 + HOLD_MS).is_none(),
            "and then the bubble closes"
        );
        assert_eq!(stream.view(start + 5_000), None, "nothing is left to draw");
    }

    #[test]
    fn a_long_answer_types_out_past_the_finish_before_the_hold_runs() {
        // 200 characters at ~38cps take over five seconds to type; the hold measured from
        // the finish would have closed the bubble at finish+1.2s with most of the answer
        // still untyped.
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

        let mid = stream
            .view(start + 100 + HOLD_MS + 500)
            .expect("the bubble is still typing, past finish+hold");
        assert!(
            mid.visible_chars > 0 && mid.visible_chars < 200,
            "partly typed: {}",
            mid.visible_chars
        );

        let caught_up = start + 60_000;
        let whole = stream
            .view(caught_up)
            .expect("the full answer shows before the hold runs out");
        assert_eq!(whole.visible_chars, 200);
        assert!(
            stream.view(caught_up + HOLD_MS).is_none(),
            "and only then does the bubble close"
        );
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
    fn a_commit_that_is_the_only_source_still_types_at_the_documented_rate() {
        let mut stream = Stream::new();
        let start = 2_000;
        let text = "a".repeat(PROSE_CHARS_PER_SEC as usize * 2);
        stream.absorb(&timed(
            RuntimeEvent::MessageCommitted {
                session: session(),
                message: Message::text(Role::Assistant, text, vikram_contracts::Trust::Model),
            },
            start,
        ));

        assert_eq!(
            stream
                .view(start)
                .expect("a commit opens a bubble")
                .visible_chars,
            0,
            "the committed answer does not land whole in one frame"
        );
        assert_eq!(
            stream.view(start + 1_000).unwrap().visible_chars as u64,
            PROSE_CHARS_PER_SEC,
            "a commit types at the same rate a delta does"
        );
    }

    #[test]
    fn a_longer_commit_types_the_new_tail_instead_of_showing_it_at_once() {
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
        // The deltas have caught up: all three characters are out.
        assert_eq!(stream.view(start + 100).expect("a bubble").visible_chars, 3);

        stream.absorb(&timed(
            RuntimeEvent::MessageCommitted {
                session: session(),
                message: Message::text(Role::Assistant, "abcdef", vikram_contracts::Trust::Model),
            },
            start + 200,
        ));
        assert_eq!(
            stream.view(start + 200).unwrap().visible_chars,
            3,
            "the longer commit's tail waits its turn"
        );
        assert_eq!(
            stream.view(start + 1_200).unwrap().visible_chars,
            6,
            "and then it types out from the old head"
        );
    }

    #[test]
    fn punctuation_holds_the_typing_head_for_the_named_pause() {
        let mut stream = Stream::new();
        let start = 2_000;
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "ab. and on".into(),
            },
            start,
        ));
        // Three characters take three character-times; the stop then costs its pause, so at
        // 200 ms only "ab." is out instead of the seven characters the raw rate would give.
        let view = stream.view(start + 200).expect("a bubble");
        assert_eq!(view.visible_chars, 3);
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
        // One character per ~26 ms: the whole retained tail takes under a minute to type out.
        let typed_at = ts + 60_000;
        let view = stream.view(typed_at).expect("a huge answer still draws");
        assert_eq!(view.visible_chars, MAX_TEXT_CHARS);
        let (shown, length) = crate::panel::window(view.text, view.visible_chars, 66);
        assert!(shown.ends_with("the last line"), "{shown}");
        assert_eq!(length, 66);
    }

    #[test]
    fn the_typing_head_stays_put_when_the_oldest_text_is_dropped() {
        let mut stream = Stream::new();
        let mut ts = 1_000;
        let chunk = "a".repeat(500);
        for _ in 0..10 {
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
        // Let the whole retained tail be typed, then append more: the reveal continues from where
        // it was, not from the front of the trimmed text.
        assert_eq!(
            stream.view(ts + 200_000).expect("a bubble").visible_chars,
            MAX_TEXT_CHARS
        );
        stream.absorb(&timed(
            RuntimeEvent::StreamDelta {
                session: session(),
                turn: turn(),
                text: "tail".into(),
            },
            ts + 200_001,
        ));
        // The four new characters are due one character-time after the delta, so the clock has to
        // pass the moment they become due, not just the delta's own stamp.
        assert_eq!(
            stream.view(ts + 201_000).unwrap().visible_chars,
            MAX_TEXT_CHARS
        );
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
            stream.view(start + 100 + HOLD_MS + 1).is_some(),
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
        assert!(stream.view(start + 200 + HOLD_MS + 1).is_some());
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

        // Past the normal 1.2s hold, speech is still active so the bubble remains visible.
        let while_speaking = start + 500 + HOLD_MS + 3_000;
        stream.set_voice_at(0.6, while_speaking);
        assert!(stream.open(while_speaking));
        assert!(stream.view(while_speaking).is_some());

        // Speech stops: the bubble holds for the full HOLD_MS from when speech ended.
        let speech_ended = while_speaking + 50;
        stream.set_voice_at(0.0, speech_ended);
        assert!(stream.open(speech_ended));
        assert!(stream.view(while_speaking + HOLD_MS - 1).is_some());
        assert!(!stream.open(while_speaking + HOLD_MS));
        assert!(stream.view(while_speaking + HOLD_MS).is_none());
    }

    /// A wire event with a chosen `ts_ms`, for a deterministic clock.
    fn timed(event: RuntimeEvent, ts_ms: u64) -> WireEvent {
        let mut wire = WireEvent::from(&event);
        wire.ts_ms = ts_ms;
        wire
    }
}
