/// Fold conversation turns to fit a token budget.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldedSummary {
    pub summary: String,
    pub token_count: usize,
    pub turns_folded: usize,
}

fn est_tokens(s: &str) -> usize {
    s.chars().count().div_ceil(4)
}

pub fn fold_turns(turns: &[String], budget_tokens: usize) -> (Vec<String>, Option<FoldedSummary>) {
    // keep most recent turns that fit
    let mut kept_rev: Vec<String> = Vec::new();
    let mut used = 0usize;
    for t in turns.iter().rev() {
        let tt = est_tokens(t);
        if used + tt <= budget_tokens {
            used += tt;
            kept_rev.push(t.clone());
        } else {
            break;
        }
    }
    kept_rev.reverse();
    let folded_count = turns.len().saturating_sub(kept_rev.len());
    if folded_count == 0 {
        return (kept_rev, None);
    }
    let summary = turns[..folded_count].join("\n");
    let token_count = est_tokens(&summary);
    let folded = FoldedSummary {
        summary,
        token_count,
        turns_folded: folded_count,
    };
    (kept_rev, Some(folded))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folds() {
        let turns = vec!["aaaa".to_string(); 10];
        let (kept, folded) = fold_turns(&turns, 4); // 4 tokens ~ 16 chars ~ 4 turns
        assert!(!kept.is_empty());
        assert!(folded.is_some());
    }
    #[test]
    fn no_fold_if_fits() {
        let turns = vec!["hi".to_string()];
        let (kept, folded) = fold_turns(&turns, 100);
        assert_eq!(kept.len(), 1);
        assert!(folded.is_none());
    }

    #[test]
    fn zero_budget_folds_short_turns() {
        let turns = vec!["hi".to_string()];
        let (kept, folded) = fold_turns(&turns, 0);
        assert!(kept.is_empty());
        let summary = folded.expect("short turn should fold under zero budget");
        assert_eq!(summary.turns_folded, 1);
        assert_eq!(summary.token_count, 1);
    }
}
