use gpui::{FontWeight, div, prelude::*, px};

use crate::theme::Theme;

#[derive(Clone, Debug, PartialEq)]
enum Seg {
    Text(String),
    Bold(String),
    Code(String),
}

/// Inline-lite markdown: `**bold**`, `` `code` ``, single `*` markers are
/// dropped (no italic styling), `[text](url)` keeps only its text. Headings
/// (`#`, `##`, `###`) render larger and bold. Everything else is verbatim.
fn parse_inline(line: &str) -> Vec<Seg> {
    let chars: Vec<char> = line.chars().collect();
    let mut segs: Vec<Seg> = Vec::new();
    let mut current = String::new();
    let mut index = 0usize;
    let mut bold = false;
    let mut code = false;

    let flush = |segs: &mut Vec<Seg>, current: &mut String, bold: bool, code: bool| {
        if current.is_empty() {
            return;
        }
        let text = std::mem::take(current);
        segs.push(if code {
            Seg::Code(text)
        } else if bold {
            Seg::Bold(text)
        } else {
            Seg::Text(text)
        });
    };

    while index < chars.len() {
        let ch = chars[index];
        let next = chars.get(index + 1).copied();
        if !code && ch == '*' && next == Some('*') {
            flush(&mut segs, &mut current, bold, code);
            bold = !bold;
            index += 2;
            continue;
        }
        if !bold && ch == '`' {
            flush(&mut segs, &mut current, bold, code);
            code = !code;
            index += 1;
            continue;
        }
        if !bold && !code && ch == '*' {
            index += 1;
            continue;
        }
        if !bold
            && !code
            && ch == '['
            && let Some(close) = chars[index..].iter().position(|c| *c == ']')
            && chars.get(index + close + 1) == Some(&'(')
        {
            let after = index + close + 1;
            let label: String = chars[index + 1..index + close].iter().collect();
            current.push_str(&label);
            index = after + 1;
            while index < chars.len() && chars[index] != ')' {
                index += 1;
            }
            index = (index + 1).min(chars.len());
            continue;
        }
        current.push(ch);
        index += 1;
    }
    flush(&mut segs, &mut current, bold, code);
    if segs.is_empty() {
        segs.push(Seg::Text(String::new()));
    }
    segs
}

/// Split into words keeping the trailing space on each (except the last).
fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if ch == ' ' {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() || words.is_empty() {
        words.push(current);
    }
    words
}

fn heading_size(line: &str) -> (f32, &str) {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("### ") {
        (16.0, rest)
    } else if let Some(rest) = trimmed.strip_prefix("## ") {
        (17.0, rest)
    } else if let Some(rest) = trimmed.strip_prefix("# ") {
        (18.0, rest)
    } else {
        (14.0, line)
    }
}

pub fn markdown_text(text: &str, theme: &Theme) -> impl IntoElement {
    let mut root = div().flex().flex_col().gap_1().w_full();
    for line in text.lines() {
        if line.trim().is_empty() {
            root = root.child(div().h(px(6.0)));
            continue;
        }
        let (size, content) = heading_size(line);
        let heading = size != 14.0;
        let mut row = div()
            .flex()
            .flex_wrap()
            .w_full()
            .text_size(px(size))
            .line_height(px(size + 6.0));
        // Split segments into word spans so the flex row wraps per word
        // instead of overflowing with one shrink-wrapped segment.
        for seg in parse_inline(content) {
            let (words, style): (Vec<String>, u8) = match &seg {
                Seg::Text(text) => (split_words(text), 0),
                Seg::Bold(text) => (split_words(text), 1),
                Seg::Code(text) => (vec![text.clone()], 2),
            };
            for word in words {
                row = match style {
                    1 => row.child(div().max_w_full().font_weight(FontWeight::BOLD).child(word)),
                    2 => row.child(
                        div()
                            .max_w_full()
                            .rounded_md()
                            .bg(theme.muted())
                            .px_1()
                            .font_family("monospace")
                            .text_size(px(size - 1.5))
                            .child(word),
                    ),
                    _ => row.child(div().max_w_full().child(word)),
                };
            }
        }
        if heading {
            row = row.font_weight(FontWeight::BOLD);
        }
        root = root.child(row);
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bold_and_code_segments() {
        let segs = parse_inline("a **b** c `d` e");
        assert_eq!(
            segs,
            vec![
                Seg::Text("a ".to_owned()),
                Seg::Bold("b".to_owned()),
                Seg::Text(" c ".to_owned()),
                Seg::Code("d".to_owned()),
                Seg::Text(" e".to_owned()),
            ]
        );
    }

    #[test]
    fn link_keeps_label_only() {
        assert_eq!(
            parse_inline("[docs](https://example.com/x) end"),
            vec![Seg::Text("docs end".to_owned())]
        );
    }

    #[test]
    fn single_star_is_dropped() {
        assert_eq!(parse_inline("a *b* c"), vec![Seg::Text("a b c".to_owned())]);
    }

    #[test]
    fn words_keep_trailing_spaces() {
        assert_eq!(
            split_words("hello ime test"),
            vec!["hello ".to_owned(), "ime ".to_owned(), "test".to_owned()]
        );
        assert_eq!(split_words("one"), vec!["one".to_owned()]);
    }

    #[test]
    fn heading_sizes() {
        assert_eq!(heading_size("# Title"), (18.0, "Title"));
        assert_eq!(heading_size("## Sub"), (17.0, "Sub"));
        assert_eq!(heading_size("plain"), (14.0, "plain"));
    }
}
