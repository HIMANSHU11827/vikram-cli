//! Streaming reply parser ported from Roamies (`sidecar/reply.mjs`).
//!
//! - Extracts inline `[emote]` tags (even split across stream chunks) as [`ReplyChunk::Emote`].
//! - Strips emote tags from visible text.
//! - Drops duplicate turn text when a model repeats the previous turn after a tool call.
//! - Inserts a joining space when a new turn continues after earlier text.

const KNOWN_EMOTES: &[&str] = &[
    "hype", "happy", "wave", "wink", "nod", "think", "shrug", "sigh", "laugh", "upset", "sad",
    "tired", "dizzy", "shock", "love", "cool",
];

/// An item emitted by [`ReplyStream::push`] / [`ReplyStream::flush`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyChunk {
    Text(String),
    Emote(String),
}

/// Stateful streaming parser for assistant text deltas across turns.
#[derive(Clone, Debug, Default)]
pub struct ReplyStream {
    pending_tag: String,
    current_turn: String,
    prev_turn: String,
    has_emitted_any: bool,
    need_space: bool,
}

impl ReplyStream {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a new model turn (e.g. after a tool call), enabling duplicate-turn suppression
    /// and inter-turn spacing.
    pub fn start_turn(&mut self) {
        if !self.current_turn.trim().is_empty() {
            self.prev_turn = self.current_turn.trim().to_owned();
            self.need_space = true;
        }
        self.current_turn.clear();
    }

    /// Feeds a raw streamed text delta and returns visible text + emote events.
    pub fn push(&mut self, delta: &str) -> Vec<ReplyChunk> {
        let mut out = Vec::new();
        let mut buf = String::with_capacity(self.pending_tag.len() + delta.len());
        buf.push_str(&self.pending_tag);
        buf.push_str(delta);
        self.pending_tag.clear();

        let mut visible = String::new();
        let mut rest = buf.as_str();
        while !rest.is_empty() {
            if let Some(open) = rest.find('[') {
                visible.push_str(&rest[..open]);
                let after_open = &rest[open + 1..];
                if let Some(close) = after_open.find(']') {
                    let tag = &after_open[..close];
                    let lower = tag.trim().to_ascii_lowercase();
                    if is_emote_tag(&lower) {
                        if !visible.is_empty() {
                            self.emit_text(&visible, &mut out);
                            visible.clear();
                        }
                        out.push(ReplyChunk::Emote(lower));
                    } else {
                        visible.push('[');
                        visible.push_str(tag);
                        visible.push(']');
                    }
                    rest = &after_open[close + 1..];
                } else if after_open.len() <= 16 && !after_open.contains('\n') {
                    // Potential split `[emote]` tag at the end of a chunk.
                    self.pending_tag.push('[');
                    self.pending_tag.push_str(after_open);
                    rest = "";
                } else {
                    visible.push('[');
                    rest = after_open;
                }
            } else {
                visible.push_str(rest);
                rest = "";
            }
        }
        if !visible.is_empty() {
            self.emit_text(&visible, &mut out);
        }
        out
    }

    /// Flushes any trailing partial `[` buffer at the end of the turn.
    pub fn flush(&mut self) -> Vec<ReplyChunk> {
        let mut out = Vec::new();
        if !self.pending_tag.is_empty() {
            let tail = std::mem::take(&mut self.pending_tag);
            self.emit_text(&tail, &mut out);
        }
        out
    }

    fn emit_text(&mut self, text: &str, out: &mut Vec<ReplyChunk>) {
        self.current_turn.push_str(text);
        // Suppress if the entire current turn so far is an exact prefix/duplicate of prev_turn
        // when prev_turn was non-empty and we haven't diverged yet.
        let cur_trimmed = self.current_turn.trim();
        if !self.prev_turn.is_empty()
            && self.prev_turn.starts_with(cur_trimmed)
            && cur_trimmed.len() >= 12
        {
            return;
        }
        let mut chunk = String::new();
        if self.need_space && self.has_emitted_any && !text.starts_with(char::is_whitespace) {
            chunk.push(' ');
        }
        self.need_space = false;
        self.has_emitted_any = true;
        chunk.push_str(text);
        out.push(ReplyChunk::Text(chunk));
    }
}

fn is_emote_tag(lower: &str) -> bool {
    KNOWN_EMOTES.contains(&lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_split_emote_tags_and_preserves_brackets() {
        let mut s = ReplyStream::new();
        let a = s.push("Hello [hy");
        assert_eq!(a, vec![ReplyChunk::Text("Hello ".into())]);
        let b = s.push("pe] world [not_an_emote]!");
        assert_eq!(
            b,
            vec![
                ReplyChunk::Emote("hype".into()),
                ReplyChunk::Text(" world [not_an_emote]!".into())
            ]
        );
    }

    #[test]
    fn joins_new_turn_with_space_and_dedups_repeated_turn() {
        let mut s = ReplyStream::new();
        assert_eq!(
            s.push("Checking that file now."),
            vec![ReplyChunk::Text("Checking that file now.".into())]
        );
        s.start_turn();
        assert!(s.push("Checking that file now.").is_empty());
        s.start_turn();
        assert_eq!(
            s.push("Done!"),
            vec![ReplyChunk::Text(" Done!".into())]
        );
    }
}
