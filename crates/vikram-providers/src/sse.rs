//! Zero-copy incremental Server-Sent Events (SSE) frame parser over `bytes::Bytes`.

use bytes::{Bytes, BytesMut};
use futures_util::{StreamExt, stream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vikram_loop::{ProviderError, ProviderEvent, ProviderStream};

/// A parsed SSE frame emitted by [`SseParser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseFrame {
    /// A complete SSE event dispatched on a blank line.
    Event(SseEvent),
    /// The OpenAI-style `data: [DONE]` terminal signal.
    Done,
}

/// Decoded fields of a single SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
}

/// Incremental SSE parser that scans complete lines directly from incoming
/// [`Bytes`] chunks without copying, buffering only incomplete line fragments
/// across chunk boundaries.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: BytesMut,
    event: Option<String>,
    data: String,
    has_data: bool,
    last_event_id: Option<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds an arbitrary chunk of bytes from an HTTP body stream and returns any
    /// complete frames ready for consumption.
    pub fn feed(&mut self, chunk: Bytes) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if chunk.is_empty() {
            return frames;
        }

        let slice = chunk.as_ref();
        let mut offset = 0usize;

        if !self.buffer.is_empty() {
            if self.buffer.ends_with(b"\r") {
                // Previous chunk ended on '\r'. Now we know whether '\n' follows.
                let line_len = self.buffer.len() - 1;
                let line = self.buffer.split_to(line_len).freeze();
                self.buffer.clear();
                self.process_line(&line, &mut frames);
                if slice[0] == b'\n' {
                    offset = 1;
                }
            } else {
                match find_line_end(slice) {
                    None => {
                        self.buffer.extend_from_slice(slice);
                        return frames;
                    }
                    Some((end, next)) => {
                        self.buffer.extend_from_slice(&slice[..end]);
                        let line = self.buffer.split().freeze();
                        self.process_line(&line, &mut frames);
                        offset = next;
                    }
                }
            }
        }

        // Zero-copy path: scan complete lines directly from `slice[offset..]`.
        while let Some((end, next)) = find_line_end(&slice[offset..]) {
            self.process_line(&slice[offset..offset + end], &mut frames);
            offset += next;
        }

        if offset < slice.len() {
            self.buffer.extend_from_slice(&slice[offset..]);
        }

        frames
    }

    /// Flushes any remaining buffered line at EOF.
    ///
    /// Incomplete events without a trailing blank line are discarded per SSE rules,
    /// except for a `[DONE]` sentinel whose trailing blank line was omitted by the peer.
    pub fn finish(&mut self) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if !self.buffer.is_empty() {
            let mut end = self.buffer.len();
            if self.buffer.ends_with(b"\r") {
                end -= 1;
            }
            let line = self.buffer.split_to(end).freeze();
            self.buffer.clear();
            self.process_line(&line, &mut frames);
        }

        if self.has_data && self.data == "[DONE]" {
            self.reset_event();
            frames.push(SseFrame::Done);
        }

        frames
    }

    fn process_line(&mut self, line: &[u8], frames: &mut Vec<SseFrame>) {
        if line.is_empty() {
            if self.has_data {
                let data = std::mem::take(&mut self.data);
                let event = self.event.take();
                self.has_data = false;

                if data == "[DONE]" {
                    frames.push(SseFrame::Done);
                } else {
                    frames.push(SseFrame::Event(SseEvent {
                        event,
                        data,
                        id: self.last_event_id.clone(),
                    }));
                }
            } else {
                self.event = None;
            }
            return;
        }

        // Comment line.
        if line[0] == b':' {
            return;
        }

        let (field, value) = match line.iter().position(|&b| b == b':') {
            Some(pos) => {
                let field = &line[..pos];
                let mut val = &line[pos + 1..];
                if val.first() == Some(&b' ') {
                    val = &val[1..];
                }
                (field, val)
            }
            None => (line, &[][..]),
        };

        match field {
            b"event" => {
                self.event = Some(String::from_utf8_lossy(value).into_owned());
            }
            b"data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(&String::from_utf8_lossy(value));
                self.has_data = true;
            }
            b"id" if !value.contains(&0) => {
                self.last_event_id = Some(String::from_utf8_lossy(value).into_owned());
            }
            _ => {}
        }
    }

    fn reset_event(&mut self) {
        self.event = None;
        self.data.clear();
        self.has_data = false;
    }
}

/// Finds `(line_end_offset, next_line_start_offset)` in `buf`, returning `None`
/// if no complete line ending is present (including a trailing `\r` that might be
/// the first half of a `\r\n` split across chunks).
fn find_line_end(buf: &[u8]) -> Option<(usize, usize)> {
    for (i, &b) in buf.iter().enumerate() {
        if b == b'\n' {
            return Some((i, i + 1));
        }
        if b == b'\r' {
            if i + 1 < buf.len() {
                if buf[i + 1] == b'\n' {
                    return Some((i, i + 2));
                }
                return Some((i, i + 1));
            }
            return None;
        }
    }
    None
}

/// Provider-specific SSE frame mapper driven by [`spawn_sse_provider_stream`].
pub(crate) trait SseEventMapper: Send + 'static {
    fn stream_error_label(&self) -> &'static str;

    /// Processes one decoded SSE frame, pushing zero or more provider events into `out`.
    /// Returns `true` when the stream has reached a terminal state.
    fn process_frame(
        &mut self,
        frame: SseFrame,
        out: &mut Vec<Result<ProviderEvent, ProviderError>>,
    ) -> bool;

    /// Called once when the HTTP byte stream reaches EOF without an earlier terminal signal.
    fn finish_eof(&mut self, out: &mut Vec<Result<ProviderEvent, ProviderError>>);
}

/// Spawns a cancellation-aware background task that incrementally parses `response`
/// into SSE frames and forwards mapped [`ProviderEvent`] items over a [`ProviderStream`].
pub(crate) fn spawn_sse_provider_stream<M: SseEventMapper>(
    response: reqwest::Response,
    mut mapper: M,
    cancel: CancellationToken,
) -> ProviderStream {
    let (tx, rx) = mpsc::channel::<Result<ProviderEvent, ProviderError>>(64);
    tokio::spawn(async move {
        let mut byte_stream = response.bytes_stream();
        let mut parser = SseParser::new();
        let mut pending = Vec::new();
        let label = mapper.stream_error_label();

        loop {
            let next_chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = tx.send(Err(ProviderError::Cancelled)).await;
                    return;
                }
                chunk = byte_stream.next() => chunk,
            };

            match next_chunk {
                Some(Ok(bytes)) => {
                    for frame in parser.feed(bytes) {
                        let stop = mapper.process_frame(frame, &mut pending);
                        for item in pending.drain(..) {
                            let is_err = item.is_err();
                            if tx.send(item).await.is_err() || is_err {
                                return;
                            }
                        }
                        if stop {
                            return;
                        }
                    }
                }
                Some(Err(err)) => {
                    tracing::debug!(provider = label, error = %err, "SSE byte stream failed");
                    let _ = tx
                        .send(Err(crate::retry::classify_transport_error(err)))
                        .await;
                    return;
                }
                None => {
                    for frame in parser.finish() {
                        let stop = mapper.process_frame(frame, &mut pending);
                        for item in pending.drain(..) {
                            let is_err = item.is_err();
                            if tx.send(item).await.is_err() || is_err {
                                return;
                            }
                        }
                        if stop {
                            return;
                        }
                    }

                    mapper.finish_eof(&mut pending);
                    for item in pending.drain(..) {
                        if tx.send(item).await.is_err() {
                            return;
                        }
                    }
                    return;
                }
            }
        }
    });

    let s = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Box::pin(s)
}
