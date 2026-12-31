//! Heuristic skill learning from user feedback and recent tool calls.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackKind {
    Positive,
    Negative,
    SaveRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDraft {
    pub slug: String,
    pub title: String,
    pub steps: Vec<String>,
}

pub struct FeedbackDetector;

impl FeedbackDetector {
    pub fn detect_feedback(text: &str) -> Option<FeedbackKind> {
        let lower = text.to_ascii_lowercase();
        if lower.contains("save") || lower.contains("remember") || lower.contains("skill") {
            // Distinguish an explicit save request from casual mention.
            if lower.contains("save")
                || lower.contains("remember this")
                || lower.contains("as a skill")
            {
                return Some(FeedbackKind::SaveRequest);
            }
        }
        if lower.contains("wrong")
            || lower.contains("incorrect")
            || lower.contains("not right")
            || lower.contains("fix")
            || lower.contains("bad")
        {
            return Some(FeedbackKind::Negative);
        }
        if lower.contains("thanks")
            || lower.contains("thank you")
            || lower.contains("great")
            || lower.contains("perfect")
            || lower.contains("good job")
            || lower.contains("nice")
        {
            return Some(FeedbackKind::Positive);
        }
        None
    }
}

pub fn detect_feedback(text: &str) -> Option<FeedbackKind> {
    FeedbackDetector::detect_feedback(text)
}

pub struct SkillLearner;

impl SkillLearner {
    pub fn process_feedback(
        feedback: FeedbackKind,
        last_tool_calls: &[String],
    ) -> Option<SkillDraft> {
        match feedback {
            FeedbackKind::Negative => None,
            FeedbackKind::Positive | FeedbackKind::SaveRequest => {
                if last_tool_calls.is_empty() {
                    return None;
                }
                let slug_source = last_tool_calls
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "learned-skill".to_owned());
                let slug = slugify(&slug_source);
                let title = titleize(&slug);
                Some(SkillDraft {
                    slug,
                    title,
                    steps: last_tool_calls.to_vec(),
                })
            }
        }
    }
}

pub fn process_feedback(feedback: FeedbackKind, last_tool_calls: &[String]) -> Option<SkillDraft> {
    SkillLearner::process_feedback(feedback, last_tool_calls)
}

pub fn maybe_learn_skill(feedback: FeedbackKind, tool_calls: &[String]) -> Option<SkillDraft> {
    SkillLearner::process_feedback(feedback, tool_calls)
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    for c in input.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if c == '-' || c == '_' || c == '.' || c == ' ' {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
        }
    }
    let out = out.trim_matches('-').to_owned();
    if out.is_empty() {
        "learned-skill".to_owned()
    } else {
        out
    }
}

fn titleize(slug: &str) -> String {
    slug.split('-')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut chars = p.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_positive() {
        assert_eq!(
            FeedbackDetector::detect_feedback("Thanks, that was great!"),
            Some(FeedbackKind::Positive)
        );
    }

    #[test]
    fn detect_negative() {
        assert_eq!(
            FeedbackDetector::detect_feedback("That is wrong, fix it"),
            Some(FeedbackKind::Negative)
        );
    }

    #[test]
    fn detect_save_request() {
        assert_eq!(
            FeedbackDetector::detect_feedback("Please save this as a skill"),
            Some(FeedbackKind::SaveRequest)
        );
    }

    #[test]
    fn detect_none() {
        assert_eq!(detect_feedback("hello world"), None);
    }

    #[test]
    fn process_feedback_creates_draft() {
        let calls = vec!["fs.read".to_owned(), "shell.run".to_owned()];
        let draft = SkillLearner::process_feedback(FeedbackKind::SaveRequest, &calls).unwrap();
        assert_eq!(draft.steps, calls);
        assert!(!draft.slug.is_empty());
        assert!(!draft.title.is_empty());
    }

    #[test]
    fn negative_feedback_no_draft() {
        let calls = vec!["fs.read".to_owned()];
        assert!(maybe_learn_skill(FeedbackKind::Negative, &calls).is_none());
    }

    #[test]
    fn empty_calls_no_draft() {
        assert!(process_feedback(FeedbackKind::Positive, &[]).is_none());
    }
}
