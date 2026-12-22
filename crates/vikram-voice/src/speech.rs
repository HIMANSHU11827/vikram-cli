//! Prose-only sentence splitter for streaming TTS, ported from Roamies (`sidecar/speech.mjs`).
//!
//! Splits incoming assistant text into speakable sentences while skipping:
//! - fenced code blocks (`` ``` ``)
//! - markdown list items (`- `, `* `, `1. `), blockquotes (`> `), headings (`#`), tables (`|`)
//! - closing `Sources:` lines
//! - inline markdown (`**bold**`, `*italic*`, `` `code` ``, `[label](url)` -> `label`) and raw URLs.

/// Extracts speakable prose sentences from a streaming reply.
#[derive(Clone, Debug, Default)]
pub struct SpeechSplitter {
    line_buf: String,
    in_code_block: bool,
    prose_buf: String,
}

impl SpeechSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pushes streamed text and returns any complete speakable sentences ready for TTS.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        let mut out = Vec::new();
        for ch in delta.chars() {
            if ch == '\n' {
                let line = std::mem::take(&mut self.line_buf);
                self.accept_line(&line, &mut out);
            } else {
                self.line_buf.push(ch);
            }
        }
        // Also flush complete sentences inside an active prose line for low-latency TTS.
        if !self.in_code_block && is_prose_line(&self.line_buf) {
            let trimmed = self.line_buf.trim_start();
            if let Some(end) = sentence_end_idx(trimmed) {
                let sentence = clean_for_speech(&trimmed[..=end]);
                if !sentence.is_empty() {
                    out.push(sentence);
                }
                let rest = trimmed[end + 1..].trim_start().to_owned();
                self.line_buf = rest;
            }
        }
        out
    }

    /// Flushes any remaining speakable prose at the end of the reply.
    pub fn flush(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            self.accept_line(&line, &mut out);
        }
        if !self.prose_buf.trim().is_empty() {
            let tail = clean_for_speech(&std::mem::take(&mut self.prose_buf));
            if !tail.is_empty() {
                out.push(tail);
            }
        }
        out
    }

    fn accept_line(&mut self, line: &str, out: &mut Vec<String>) {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            self.in_code_block = !self.in_code_block;
            return;
        }
        if self.in_code_block || trimmed.is_empty() || !is_prose_line(trimmed) {
            return;
        }
        if !self.prose_buf.is_empty() {
            self.prose_buf.push(' ');
        }
        self.prose_buf.push_str(trimmed);
        while let Some(end) = sentence_end_idx(&self.prose_buf) {
            let sentence = clean_for_speech(&self.prose_buf[..=end]);
            if !sentence.is_empty() {
                out.push(sentence);
            }
            self.prose_buf = self.prose_buf[end + 1..].trim_start().to_owned();
        }
    }
}

fn is_prose_line(line: &str) -> bool {
    let t = line.trim_start();
    if t.is_empty() {
        return false;
    }
    if t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("> ")
        || t.starts_with('#')
        || t.starts_with('|')
        || t.starts_with("---")
        || t.starts_with("Sources:")
    {
        return false;
    }
    // Numbered list (`1. item`, `2) item`)
    let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0
        && t.as_bytes()
            .get(digits)
            .is_some_and(|b| *b == b'.' || *b == b')')
        && t.as_bytes().get(digits + 1) == Some(&b' ')
    {
        return false;
    }
    true
}

fn sentence_end_idx(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    for (i, ch) in text.char_indices() {
        if matches!(ch, '.' | '!' | '?') {
            let next = i + ch.len_utf8();
            if next < bytes.len() && bytes[next].is_ascii_whitespace() {
                // Avoid splitting on decimals like `3.14`
                if ch == '.'
                    && i > 0
                    && bytes[i - 1].is_ascii_digit()
                    && bytes.get(next + 1).is_some_and(|b| b.is_ascii_digit())
                {
                    continue;
                }
                return Some(i);
            }
        }
    }
    None
}

/// Strips markdown formatting and raw URLs so TTS reads natural spoken text.
pub fn clean_for_speech(input: &str) -> String {
    let mut s = strip_markdown_links(input);
    // Strip inline code and emphasis markers
    s = s
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace('`', "");
    // Strip standalone URLs
    let words: Vec<&str> = s
        .split_whitespace()
        .filter(|w| !w.starts_with("http://") && !w.starts_with("https://"))
        .collect();
    words.join(" ").trim().to_owned()
}

fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find("](") {
            let label = &after[..close];
            let url_part = &after[close + 2..];
            if let Some(end_paren) = url_part.find(')') {
                out.push_str(label);
                rest = &url_part[end_paren + 1..];
                continue;
            }
        }
        out.push('[');
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_code_lists_tables_and_urls() {
        let mut sp = SpeechSplitter::new();
        let mut got = Vec::new();
        got.extend(sp.push("Here is the summary. "));
        got.extend(sp.push("- Bullet one\n1. Item two\n```rust\nfn main() {}\n```\n"));
        got.extend(sp.push("Check [the docs](https://example.com) for **details**.\n"));
        got.extend(sp.push("Sources: https://example.com\n"));
        got.extend(sp.flush());
        assert_eq!(
            got,
            vec!["Here is the summary.", "Check the docs for details."]
        );
    }
}
