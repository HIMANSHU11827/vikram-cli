//! Live conversation turn rules ported from Roamies `live.mjs`.

/// How long the mic waits for the user to start talking again after each reply.
pub const LIVE_WAIT_SECS: u64 = 12;
/// Idle timeout (ms) before ending a live conversation automatically.
pub const LIVE_IDLE_MS: u64 = 60_000;

fn clean(text: &str) -> String {
    let lower = text.to_ascii_lowercase().replace('’', "'");
    let mut out = String::with_capacity(lower.len());
    let mut last_space = true;
    for ch in lower.chars() {
        if ch.is_alphanumeric() || ch == '\'' {
            out.push(ch);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_owned()
}

pub fn wants_live(text: &str) -> bool {
    let c = clean(text);
    let stripped = ["hey ", "ok ", "okay ", "so "]
        .iter()
        .find_map(|p| c.strip_prefix(p))
        .unwrap_or(&c);
    [
        "let's talk",
        "let's chat",
        "let's have a chat",
        "let's have a conversation",
        "live mode",
        "live conversation",
        "live chat",
        "start a conversation",
        "start a chat",
        "start live mode",
        "begin a conversation",
        "talk to me",
        "can we talk",
        "can we chat",
    ]
    .iter()
    .any(|p| stripped == *p || stripped.starts_with(&format!("{p} ")))
}

pub fn says_goodbye(text: &str) -> bool {
    let mut c = clean(text);
    loop {
        let mut changed = false;
        for p in [
            "ok ",
            "okay ",
            "alright ",
            "right ",
            "thanks ",
            "thank you ",
            "cool ",
            "great ",
            "perfect ",
            "awesome ",
            "nice ",
            "that's it ",
            "yeah ",
            "yes ",
            "no ",
            "nope ",
        ] {
            if let Some(rest) = c.strip_prefix(p) {
                c = rest.trim().to_owned();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    loop {
        let mut changed = false;
        for s in [
            " for now",
            " then",
            " now",
            " thanks",
            " thank you",
            " bye",
            " buddy",
            " vikram",
            " mate",
        ] {
            if let Some(rest) = c.strip_suffix(s) {
                c = rest.trim().to_owned();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    matches!(
        c.as_str(),
        "bye"
            | "goodbye"
            | "good bye"
            | "bye bye"
            | "see you"
            | "see ya"
            | "see you later"
            | "see ya later"
            | "talk later"
            | "talk to you later"
            | "later"
            | "that's all"
            | "that's everything"
            | "i'm done"
            | "we're done"
            | "done"
            | "end conversation"
            | "end the conversation"
            | "end chat"
            | "end live mode"
            | "stop talking"
            | "stop listening"
            | "stop live mode"
            | "exit live mode"
            | "good night"
            | "goodnight"
            | "cheers"
    )
}

pub fn live_line(on: bool, ending: bool) -> String {
    if !on {
        return String::new();
    }
    let end_note = if ending {
        " They just said goodbye: say a short, warm goodbye and nothing else."
    } else {
        ""
    };
    format!(
        "- Live conversation: on. You're talking out loud with them, back and forth, and your words aren't shown on screen, only heard. Talk like a person, not a report: usually one or two short spoken sentences, react to what they just said, and ask back when it fits; give longer detail only when they ask for it. Cards and drawings still help when something is easier to see. No lists or markdown in what you say.{end_note}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_live_start_and_goodbye() {
        assert!(wants_live("Hey, let's talk about Rust!"));
        assert!(wants_live("start live mode"));
        assert!(!wants_live("how do I say bye in French"));
        assert!(says_goodbye("ok thanks see ya later vikram"));
        assert!(says_goodbye("that's all for now"));
    }
}
