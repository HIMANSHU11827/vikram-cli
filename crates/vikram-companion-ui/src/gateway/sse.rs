//! Incremental SSE parser (byte-boundary safe) and gateway envelope decoder.

use std::collections::VecDeque;

use serde_json::Value;

use crate::model::GatewayEvent;

pub const MAX_SSE_FRAME_BYTES: usize = 1024 * 1024;
const MAX_EVENT_NAME_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental parser: feed arbitrary byte chunks, collect complete frames on blank lines.
pub struct SseParser {
    line: Vec<u8>,
    line_overflow: bool,
    data: Vec<u8>,
    event: Option<String>,
    dropping: bool,
    max_frame: usize,
    pending: VecDeque<SseFrame>,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self::with_limit(MAX_SSE_FRAME_BYTES)
    }

    pub fn with_limit(max_frame: usize) -> Self {
        Self {
            line: Vec::new(),
            line_overflow: false,
            data: Vec::new(),
            event: None,
            dropping: false,
            max_frame: max_frame.max(16),
            pending: VecDeque::new(),
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
        for &b in bytes {
            if b == b'\n' {
                self.end_line();
            } else if self.line_overflow {
                // Current over-long line is being discarded until '\n'.
            } else if self.line.len() >= self.max_frame {
                self.line.clear();
                self.line_overflow = true;
            } else {
                self.line.push(b);
            }
        }
        self.pending.drain(..).collect()
    }

    fn end_line(&mut self) {
        if self.line_overflow {
            self.line_overflow = false;
            self.line.clear();
            self.start_drop();
            return;
        }
        let mut line = std::mem::take(&mut self.line);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.is_empty() {
            if self.dropping {
                self.dropping = false;
                self.data.clear();
                self.event = None;
                return;
            }
            if !self.data.is_empty() {
                let data = String::from_utf8_lossy(&self.data).into_owned();
                let event = self.event.take();
                self.pending.push_back(SseFrame { event, data });
                self.data.clear();
            } else {
                self.event = None;
            }
            return;
        }
        if self.dropping {
            return;
        }
        if line[0] == b':' {
            return;
        }
        let (field, value) = match line.iter().position(|&c| c == b':') {
            Some(pos) => {
                let mut value = &line[pos + 1..];
                if value.first() == Some(&b' ') {
                    value = &value[1..];
                }
                (&line[..pos], value)
            }
            None => (&line[..], &[][..]),
        };
        match field {
            b"data" => {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                if self.data.len() + value.len() > self.max_frame {
                    self.start_drop();
                    return;
                }
                self.data.extend_from_slice(value);
            }
            b"event" => {
                let name = String::from_utf8_lossy(value).into_owned();
                let name: String = name.chars().take(MAX_EVENT_NAME_BYTES).collect();
                if !name.is_empty() {
                    self.event = Some(name);
                }
            }
            // `id`, `retry` and unknown fields are ignored harmlessly.
            _ => {}
        }
    }

    fn start_drop(&mut self) {
        self.dropping = true;
        self.data.clear();
        self.event = None;
    }
}

/// Decodes a durable `{seq,session_id,epoch,ts_ms,msg}` or ephemeral `{session_id,msg}`
/// gateway envelope. Malformed JSON or missing `msg.kind` yields None.
pub fn decode_envelope(data: &str) -> Option<GatewayEvent> {
    let root: Value = serde_json::from_str(data.trim()).ok()?;
    let msg = root.get("msg")?.as_object()?;
    let kind = msg.get("kind")?.as_str()?.trim();
    if kind.is_empty() {
        return None;
    }
    let session_id = root
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gateway")
        .to_owned();
    let ts_ms = root.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
    Some(GatewayEvent {
        session_id,
        ts_ms,
        kind: kind.to_owned(),
        payload: Value::Object(msg.clone()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_one_byte_at_a_time(parser: &mut SseParser, raw: &str) -> Vec<SseFrame> {
        let mut out = Vec::new();
        for b in raw.as_bytes() {
            out.extend(parser.feed(std::slice::from_ref(b)));
        }
        out
    }

    #[test]
    fn parses_frames_byte_by_byte() {
        let raw = "event: message\ndata: {\"a\":1}\n\n";
        let mut parser = SseParser::new();
        let frames = feed_one_byte_at_a_time(&mut parser, raw);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event.as_deref(), Some("message"));
        assert_eq!(frames[0].data, "{\"a\":1}");
    }

    #[test]
    fn handles_crlf_arbitrary_splits_and_comments() {
        let raw = ": keep-alive\r\nid: 7\r\ndata: one\r\ndata:two\r\n\r\ndata: second\r\n\r\n";
        let mut parser = SseParser::new();
        let mut frames = Vec::new();
        for chunk in raw.as_bytes().chunks(3) {
            frames.extend(parser.feed(chunk));
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].data, "one\ntwo");
        assert_eq!(frames[1].data, "second");
    }

    #[test]
    fn strips_exactly_one_leading_space_after_data_colon() {
        let mut parser = SseParser::new();
        let frames = parser.feed(b"data:  two spaces\ndata:none\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, " two spaces\nnone");
    }

    #[test]
    fn ignores_retry_and_unknown_fields_and_blank_frames() {
        let mut parser = SseParser::new();
        let frames = parser.feed(b"retry: 1000\nfoo: bar\n\n\ndata: x\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "x");
    }

    #[test]
    fn oversized_frame_is_dropped_safely_and_stream_recovers() {
        let mut parser = SseParser::with_limit(32);
        let big = format!("data: {}\n\n", "x".repeat(64));
        let frames = parser.feed(big.as_bytes());
        assert!(frames.is_empty());
        let frames = parser.feed(b"data: ok\n\n");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "ok");
    }

    #[test]
    fn oversized_single_line_is_dropped_without_killing_parser() {
        let mut parser = SseParser::with_limit(16);
        let mut input = vec![b'd'; 100];
        input.extend_from_slice(b"\n\ndata: fine\n\n");
        let frames = parser.feed(&input);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, "fine");
    }

    #[test]
    fn decodes_durable_and_ephemeral_envelopes() {
        let durable = r#"{"seq":4,"session_id":"ses-a","epoch":2,"ts_ms":1234,"msg":{"kind":"text_delta","text":"hi"}}"#;
        let ev = decode_envelope(durable).expect("durable");
        assert_eq!(ev.session_id, "ses-a");
        assert_eq!(ev.ts_ms, 1234);
        assert_eq!(ev.kind, "text_delta");
        assert_eq!(ev.payload["text"], "hi");

        let ephemeral = r#"{"session_id":"ses-b","msg":{"kind":"voice_level","level":0.4}}"#;
        let ev = decode_envelope(ephemeral).expect("ephemeral");
        assert_eq!(ev.session_id, "ses-b");
        assert_eq!(ev.ts_ms, 0);
        assert_eq!(ev.kind, "voice_level");
        assert_eq!(ev.payload["level"], 0.4);
    }

    #[test]
    fn malformed_envelopes_are_ignored() {
        assert!(decode_envelope("not json").is_none());
        assert!(decode_envelope(r#"{"msg":{"kind":5}}"#).is_none());
        assert!(decode_envelope(r#"{"session_id":"x"}"#).is_none());
        assert!(decode_envelope(r#"{"msg":{"kind":""}}"#).is_none());
        let fallback = decode_envelope(r#"{"msg":{"kind":"error","message":"x"}}"#).unwrap();
        assert_eq!(fallback.session_id, "gateway");
    }
}
