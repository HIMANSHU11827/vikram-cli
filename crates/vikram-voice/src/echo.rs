//! Guards against the TTS -> microphone -> TTS feedback loop.
//!
//! Ported from the desktop voice client's `voice-tts-echo.ts` and
//! `isSttSilenceHallucination` contract:
//! - [`is_tts_echo`] catches the companion hearing its own spoken reply through the
//!   speakers, using a faithful `difflib.SequenceMatcher(None, a, b).ratio()` port
//!   (including autojunk) with a transcript-sized sliding window for long replies.
//! - [`is_stt_silence_hallucination`] drops the stock filler Whisper invents when
//!   handed silence ("Thank you.", "The end...", "ok ok ok").

use std::collections::HashMap;

/// Minimum similarity before a transcript is considered the companion's own speech.
pub const DEFAULT_TTS_ECHO_SIMILARITY_THRESHOLD: f32 = 0.6;

/// Average token log-probability below which a scored transcript is treated as noise.
pub const DEFAULT_MIN_AVG_LOGPROB: f32 = -1.0;

/// Below this length a genuine one-word barge ("yes") could match a same-size window.
pub const MIN_FRAGMENT_LENGTH_FOR_ECHO: usize = 10;

/// Normalizes like the desktop guard: collapse whitespace, trim, lowercase, then
/// compare by Unicode code point (not UTF-16 units).
fn normalize_for_echo_compare(text: &str) -> Vec<char> {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            in_space = false;
            out.extend(ch.to_lowercase());
        }
    }
    out.trim().chars().collect()
}

/// `difflib.SequenceMatcher(None, a, b).ratio()` with `isjunk=None`, `autojunk=True`.
pub fn sequence_matcher_ratio(a: &[char], b: &[char]) -> f32 {
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }

    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, &ch) in b.iter().enumerate() {
        b2j.entry(ch).or_default().push(j);
    }

    // autojunk: elements more common than 1% of a 200+-long b are "popular" and
    // never seed a match (they can still extend one, as in CPython).
    if b.len() >= 200 {
        let ntest = b.len() / 100 + 1;
        b2j.retain(|_, indices| indices.len() <= ntest);
    }

    let find_longest_match =
        |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
            let mut besti = alo;
            let mut bestj = blo;
            let mut bestsize = 0usize;
            let mut j2len: HashMap<usize, usize> = HashMap::new();

            for (i, &ai) in a.iter().enumerate().skip(alo).take(ahi - alo) {
                let mut next: HashMap<usize, usize> = HashMap::new();
                if let Some(indices) = b2j.get(&ai) {
                    for &j in indices {
                        if j < blo {
                            continue;
                        }
                        if j >= bhi {
                            break;
                        }
                        let k = if j == 0 {
                            1
                        } else {
                            j2len.get(&(j - 1)).copied().unwrap_or(0) + 1
                        };
                        next.insert(j, k);
                        if k > bestsize {
                            besti = i + 1 - k;
                            bestj = j + 1 - k;
                            bestsize = k;
                        }
                    }
                }
                j2len = next;
            }

            // bjunk is empty, so CPython's "extend with non-junk" loops always run;
            // this is how popular elements join a match.
            while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
                besti -= 1;
                bestj -= 1;
                bestsize += 1;
            }
            while besti + bestsize < ahi
                && bestj + bestsize < bhi
                && a[besti + bestsize] == b[bestj + bestsize]
            {
                bestsize += 1;
            }

            (besti, bestj, bestsize)
        };

    let mut matches = 0usize;
    let mut queue: Vec<(usize, usize, usize, usize)> = vec![(0, a.len(), 0, b.len())];
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(alo, ahi, blo, bhi);
        if k > 0 {
            matches += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }

    (2.0 * matches as f32) / total as f32
}

/// True when `transcript` looks like a self-capture of `spoken_text` (the reply
/// the companion was speaking). For long replies the transcript may only cover a
/// fragment, so a transcript-sized window slides across the spoken text.
pub fn is_tts_echo(transcript: &str, spoken_text: &str, threshold: f32) -> bool {
    let a = normalize_for_echo_compare(transcript);
    let b = normalize_for_echo_compare(spoken_text);
    if a.is_empty() || b.is_empty() {
        return false;
    }

    let similar = |x: &[char], y: &[char]| sequence_matcher_ratio(x, y) >= threshold;
    if similar(&a, &b) {
        return true;
    }

    if a.len() < MIN_FRAGMENT_LENGTH_FOR_ECHO || a.len() >= b.len() {
        return false;
    }

    for start in 0..=b.len() - a.len() {
        if similar(&a, &b[start..start + a.len()]) {
            return true;
        }
    }
    false
}

/// True when `transcript` looks like the companion's own echo at the default threshold.
pub fn is_tts_echo_default(transcript: &str, spoken_text: &str) -> bool {
    is_tts_echo(
        transcript,
        spoken_text,
        DEFAULT_TTS_ECHO_SIMILARITY_THRESHOLD,
    )
}

const DEFAULT_PHRASES: &[&str] = &["thank you", "bye", "you", "ok", "okay", "the end"];
const REPEAT_TOKENS: &[&str] = &["thank you", "thanks", "the end", "okay", "bye", "you", "ok"];

fn repeat_filler(ch: char) -> bool {
    ch == '.' || ch == ',' || ch == '!' || ch.is_whitespace()
}

/// Manual equivalent of `^(?:thank you|thanks|bye|you|ok|okay|the end|[.,!\s])+$`.
fn is_repeat_filler(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return false;
    }
    let mut reachable = vec![false; chars.len() + 1];
    reachable[0] = true;
    for i in 0..chars.len() {
        if !reachable[i] {
            continue;
        }
        if repeat_filler(chars[i]) {
            reachable[i + 1] = true;
        }
        for token in REPEAT_TOKENS {
            let token_chars: Vec<char> = token.chars().collect();
            if i + token_chars.len() <= chars.len()
                && chars[i..i + token_chars.len()] == token_chars[..]
            {
                reachable[i + token_chars.len()] = true;
            }
        }
    }
    reachable[chars.len()]
}

/// True when a transcript is empty, one of Whisper's stock silence phrases, or
/// repetitive filler ("Thank you. Thank you." / "ok ok ok"). Only trailing `.`
/// and `!` are stripped before the exact-phrase check, so `"thank. you"` stays a
/// real utterance while `"Thank you.!"` and `"The end..."` are hallucinations.
pub fn is_stt_silence_hallucination(transcript: &str) -> bool {
    let cleaned = transcript.trim().to_lowercase();
    if cleaned.is_empty() {
        return true;
    }

    let without_trailing = cleaned.trim_end_matches(['.', '!']);
    if DEFAULT_PHRASES.contains(&without_trailing) {
        return true;
    }

    is_repeat_filler(&cleaned)
}

/// True when a non-empty transcript comes from a model that scored its output and the mean
/// token log-probability is below `threshold`. `None` — an engine that does not score its
/// output — is never treated as low confidence.
pub fn is_low_confidence_transcript(
    transcript: &str,
    avg_logprob: Option<f32>,
    threshold: f32,
) -> bool {
    !transcript.trim().is_empty() && avg_logprob.is_some_and(|logprob| logprob < threshold)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_whitespace_and_case() {
        assert_eq!(
            normalize_for_echo_compare("  Hello\t\tWORLD\n "),
            vec!['h', 'e', 'l', 'l', 'o', ' ', 'w', 'o', 'r', 'l', 'd']
        );
    }

    #[test]
    fn sequence_matcher_ratio_matches_reference_values() {
        let a: Vec<char> = "abcdef".chars().collect();
        let b: Vec<char> = "abcdxf".chars().collect();
        assert!((sequence_matcher_ratio(&a, &b) - (2.0 * 5.0 / 12.0)).abs() < 1e-6);
        assert_eq!(sequence_matcher_ratio(&[], &[]), 1.0);
        assert_eq!(sequence_matcher_ratio(&['a'], &[]), 0.0);
    }

    #[test]
    fn autojunk_ignores_popular_elements_as_seeds_but_extends_matches() {
        // Every 'x' is too common to seed a match in a 200+ length string, but
        // CPython's extension loop still lets a popular char extend a zero-size
        // match, yielding 2/211 rather than 0.
        let b: Vec<char> = "x".repeat(210).chars().collect();
        let ratio = sequence_matcher_ratio(&['x'], &b);
        assert!((ratio - (2.0 / 211.0)).abs() < 1e-6);

        // The rare 'a' seeds a match, after which popular 'x' chars extend it.
        let mut mixed_b = vec!['a'];
        mixed_b.extend(std::iter::repeat_n('x', 205));
        let a: Vec<char> = "xax".chars().collect();
        let mixed_ratio = sequence_matcher_ratio(&a, &mixed_b);
        assert!((mixed_ratio - (4.0 / 209.0)).abs() < 1e-6);
    }

    #[test]
    fn echo_detects_similar_and_windowed_transcripts() {
        let spoken = "The weather today is sunny with a high of seventy two degrees in the city.";
        assert!(is_tts_echo_default("the weather today is sunny", spoken));
        assert!(is_tts_echo_default(
            "Thank you for asking. The weather today is sunny with a high of seventy two degrees.",
            spoken
        ));
        assert!(!is_tts_echo_default("what time is it", spoken));
        assert!(!is_tts_echo_default("yes", spoken));
        assert!(!is_tts_echo_default("", spoken));
        assert!(!is_tts_echo_default("hello", ""));
    }

    #[test]
    fn echo_handles_unicode_code_points() {
        let spoken = "今天天气很好，我们去公园散步吧。";
        assert!(is_tts_echo_default("今天天气很好，我们去公园", spoken));
        assert!(!is_tts_echo_default("打开浏览器", spoken));
        assert!(!is_tts_echo_default("你好世界，今天想做什么", spoken));
    }

    #[test]
    fn echo_honors_custom_threshold() {
        let spoken = "alpha beta gamma delta epsilon";
        assert!(is_tts_echo("alpha beta gamma zeta", spoken, 0.5));
        assert!(!is_tts_echo("alpha beta gamma zeta", spoken, 0.95));
    }

    #[test]
    fn silence_hallucinations_are_detected() {
        for phrase in [
            "",
            "   ",
            "Thank you.",
            "Thank you!",
            "Thank you.!",
            "The end...",
            "ok ok ok",
            "Thank you. Thank you.",
            "bye",
            "you",
            "okay",
            "thanks!",
        ] {
            assert!(
                is_stt_silence_hallucination(phrase),
                "expected hallucination: {phrase:?}"
            );
        }
    }

    #[test]
    fn low_confidence_transcripts_are_flagged() {
        assert!(is_low_confidence_transcript(
            "gibberish words",
            Some(DEFAULT_MIN_AVG_LOGPROB - 0.01),
            DEFAULT_MIN_AVG_LOGPROB
        ));
        assert!(is_low_confidence_transcript(
            "gibberish words",
            Some(-1.5),
            DEFAULT_MIN_AVG_LOGPROB
        ));
        assert!(!is_low_confidence_transcript(
            "hello there",
            Some(-0.4),
            DEFAULT_MIN_AVG_LOGPROB
        ));
        assert!(!is_low_confidence_transcript(
            "hello there",
            Some(DEFAULT_MIN_AVG_LOGPROB),
            DEFAULT_MIN_AVG_LOGPROB
        ));
        assert!(!is_low_confidence_transcript(
            "hello there",
            None,
            DEFAULT_MIN_AVG_LOGPROB
        ));
        assert!(!is_low_confidence_transcript(
            "   ",
            Some(-2.0),
            DEFAULT_MIN_AVG_LOGPROB
        ));
    }

    #[test]
    fn real_utterances_are_kept() {
        for phrase in [
            "OK, do it",
            "thank. you",
            "Than-k you. thank! you",
            "what is the weather",
            "hello there",
        ] {
            assert!(
                !is_stt_silence_hallucination(phrase),
                "expected real utterance: {phrase:?}"
            );
        }
    }
}
