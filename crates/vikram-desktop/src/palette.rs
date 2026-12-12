//! Command-palette fuzzy ranking.
//!
//! A subsequence scorer in the spirit of Hermes Desktop's `scoreItem`: every
//! query character must appear in order; matches earn bonuses for being
//! consecutive, at a word boundary, or a prefix. `None` means no match.

pub fn score(query: &str, text: &str) -> Option<i64> {
    let query: Vec<char> = query.chars().collect();
    if query.is_empty() {
        return Some(0);
    }
    let text_chars: Vec<char> = text.chars().collect();
    let mut total: i64 = 0;
    let mut text_index = 0usize;
    let mut previous_match: Option<usize> = None;

    for &needle in &query {
        let needle = needle.to_lowercase().next().unwrap_or(needle);
        let mut found: Option<usize> = None;
        while text_index < text_chars.len() {
            let hay = text_chars[text_index]
                .to_lowercase()
                .next()
                .unwrap_or(text_chars[text_index]);
            text_index += 1;
            if hay == needle {
                found = Some(text_index - 1);
                break;
            }
        }
        let at = found?;
        total += 1;
        if let Some(previous) = previous_match
            && at == previous + 1
        {
            total += 10;
        }
        if at == 0 {
            total += 15;
        } else {
            let before = text_chars[at - 1];
            let word_boundary = !before.is_alphanumeric()
                || (before.is_lowercase() && text_chars[at].is_uppercase());
            if word_boundary {
                total += 8;
            }
        }
        previous_match = Some(at);
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_matches_all() {
        assert_eq!(score("", "anything"), Some(0));
    }

    #[test]
    fn subsequence_required() {
        assert!(score("abc", "aXbXc").is_some());
        assert!(score("abc", "acb").is_none());
        assert!(score("zzz", "abc").is_none());
    }

    #[test]
    fn prefix_and_consecutive_score_higher() {
        let prefix = score("new", "New chat").unwrap();
        let scattered = score("new", "nasty evil witch").unwrap();
        assert!(prefix > scattered, "{prefix} vs {scattered}");
        let consecutive = score("chat", "chat").unwrap();
        let spaced = score("chat", "c h a t").unwrap();
        assert!(consecutive > spaced);
    }

    #[test]
    fn case_insensitive() {
        assert!(score("VIK", "vikram").is_some());
    }

    #[test]
    fn ordering_prefers_prefix_matches() {
        let items = ["Settings", "New chat", "news digest"];
        let mut scored: Vec<(i64, &str)> = items
            .iter()
            .filter_map(|text| score("new", text).map(|value| (value, *text)))
            .collect();
        scored.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        assert_eq!(scored[0].1, "New chat");
        assert_eq!(scored.len(), 2);
    }
}
