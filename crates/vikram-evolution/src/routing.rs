//! Model routing from measured outcomes.
//!
//! The only input is recorded [`Experience`] rows: a model earns its place by
//! succeeding on that category, not by what its name looks like. The model a
//! turn used is read from `metadata.model`, which producers may omit — an
//! experience without one is not evidence for any model and is skipped.

use crate::types::{Experience, ExperienceOutcome};
use std::cmp::Ordering;
use std::collections::HashMap;

/// Producer-provided `metadata` key holding the model an experience ran on.
pub const META_MODEL: &str = "model";

/// Measured performance of one model in one task category.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelScore {
    pub model: String,
    pub samples: usize,
    pub successes: usize,
    pub rate: f32,
    pub last_ms: u64,
}

/// One [`ModelScore`] per distinct model recorded in `category`, best first.
///
/// Ranking is [`ModelScore::rate`] descending, then `samples` descending, then
/// `last_ms` descending; `model` ascending only makes fully tied rows stable.
pub fn score_models(experiences: &[Experience], category: &str) -> Vec<ModelScore> {
    let mut by_model: HashMap<String, ModelScore> = HashMap::new();
    for experience in experiences.iter().filter(|e| e.task_category == category) {
        let Some(model) = model_name(experience) else {
            continue;
        };
        let score = by_model.entry(model.clone()).or_insert_with(|| ModelScore {
            model,
            samples: 0,
            successes: 0,
            rate: 0.0,
            last_ms: 0,
        });
        score.samples += 1;
        if experience.outcome == ExperienceOutcome::Success {
            score.successes += 1;
        }
        score.last_ms = score.last_ms.max(experience.timestamp_ms);
    }
    let mut scores: Vec<ModelScore> = by_model
        .into_values()
        .map(|score| ModelScore {
            rate: score.successes as f32 / score.samples as f32,
            ..score
        })
        .collect();
    scores.sort_by(rank);
    scores
}

/// The best model in `category` with at least `min_samples` recorded
/// experiences, or `None` when no model reaches that many.
pub fn best_model(
    experiences: &[Experience],
    category: &str,
    min_samples: usize,
) -> Option<ModelScore> {
    score_models(experiences, category)
        .into_iter()
        .find(|score| score.samples >= min_samples)
}

fn rank(a: &ModelScore, b: &ModelScore) -> Ordering {
    b.rate
        .total_cmp(&a.rate)
        .then_with(|| b.samples.cmp(&a.samples))
        .then_with(|| b.last_ms.cmp(&a.last_ms))
        .then_with(|| a.model.cmp(&b.model))
}

fn model_name(experience: &Experience) -> Option<String> {
    let name = experience.metadata.get(META_MODEL)?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Sensitivity;
    use serde_json::{Value, json};

    fn exp(
        id: &str,
        category: &str,
        outcome: ExperienceOutcome,
        timestamp_ms: u64,
        metadata: Value,
    ) -> Experience {
        Experience {
            id: id.to_string(),
            timestamp_ms,
            agent_id: "agent".to_string(),
            project_id: None,
            task_category: category.to_string(),
            user_request: "req".to_string(),
            outcome,
            tools_used: vec![],
            errors: vec![],
            corrections: vec![],
            feedback: None,
            reusable: false,
            sensitivity: Sensitivity::Public,
            metadata,
        }
    }

    fn ran(
        id: &str,
        category: &str,
        model: &str,
        outcome: ExperienceOutcome,
        timestamp_ms: u64,
    ) -> Experience {
        exp(
            id,
            category,
            outcome,
            timestamp_ms,
            json!({ META_MODEL: model }),
        )
    }

    #[test]
    fn the_model_with_the_best_success_rate_wins() {
        let experiences = vec![
            ran("e1", "coding", "alpha", ExperienceOutcome::Success, 10),
            ran("e2", "coding", "alpha", ExperienceOutcome::Failure, 20),
            ran("e3", "coding", "beta", ExperienceOutcome::Success, 30),
            ran("e4", "coding", "beta", ExperienceOutcome::Success, 40),
        ];

        let scores = score_models(&experiences, "coding");
        assert_eq!(scores.len(), 2);
        assert_eq!(scores[0].model, "beta");
        assert_eq!(scores[0].rate, 1.0);

        let best = best_model(&experiences, "coding", 2).unwrap();
        assert_eq!(best.model, "beta");
        assert_eq!(best.samples, 2);
        assert_eq!(best.successes, 2);
        assert_eq!(best.rate, 1.0);
        assert_eq!(best.last_ms, 40);
    }

    #[test]
    fn a_model_with_too_few_samples_is_not_chosen() {
        let experiences = vec![
            ran("e1", "coding", "alpha", ExperienceOutcome::Success, 10),
            ran("e2", "coding", "beta", ExperienceOutcome::Success, 20),
            ran("e3", "coding", "beta", ExperienceOutcome::Success, 30),
            ran("e4", "coding", "beta", ExperienceOutcome::Failure, 40),
        ];

        assert_eq!(
            score_models(&experiences, "coding")[0].model,
            "alpha",
            "alpha is ranked first but has a single sample"
        );
        let best = best_model(&experiences, "coding", 3).unwrap();
        assert_eq!(best.model, "beta");
        assert_eq!(best.samples, 3);
        assert_eq!(best.successes, 2);
    }

    #[test]
    fn ties_go_to_the_model_used_most_recently() {
        let experiences = vec![
            ran("e1", "coding", "alpha", ExperienceOutcome::Success, 10),
            ran("e2", "coding", "alpha", ExperienceOutcome::Success, 50),
            ran("e3", "coding", "beta", ExperienceOutcome::Success, 30),
            ran("e4", "coding", "beta", ExperienceOutcome::Success, 60),
        ];

        let scores = score_models(&experiences, "coding");
        assert_eq!(scores[0].rate, scores[1].rate);
        assert_eq!(scores[0].samples, scores[1].samples);
        assert_eq!(scores[0].model, "beta");
        assert_eq!(best_model(&experiences, "coding", 2).unwrap().model, "beta");
    }

    #[test]
    fn another_category_does_not_influence_the_choice() {
        let experiences = vec![
            ran("e1", "coding", "alpha", ExperienceOutcome::Failure, 10),
            ran("e2", "coding", "beta", ExperienceOutcome::Success, 20),
            ran("e3", "shell", "alpha", ExperienceOutcome::Success, 999),
            ran("e4", "shell", "alpha", ExperienceOutcome::Success, 998),
        ];

        let scores = score_models(&experiences, "coding");
        assert_eq!(scores.len(), 2);
        let alpha = scores.iter().find(|s| s.model == "alpha").unwrap();
        assert_eq!(alpha.samples, 1);
        assert_eq!(alpha.successes, 0);
        assert_eq!(alpha.rate, 0.0);
        assert_eq!(alpha.last_ms, 10);

        assert_eq!(best_model(&experiences, "coding", 1).unwrap().model, "beta");
    }

    #[test]
    fn experiences_without_a_model_name_are_skipped() {
        let experiences = vec![
            exp("e1", "coding", ExperienceOutcome::Success, 10, json!({})),
            exp(
                "e2",
                "coding",
                ExperienceOutcome::Success,
                20,
                json!({ META_MODEL: "" }),
            ),
            exp(
                "e3",
                "coding",
                ExperienceOutcome::Success,
                30,
                json!({ META_MODEL: "   " }),
            ),
            exp(
                "e4",
                "coding",
                ExperienceOutcome::Success,
                40,
                json!({ META_MODEL: 7 }),
            ),
            ran("e5", "coding", "alpha", ExperienceOutcome::Failure, 50),
        ];

        let scores = score_models(&experiences, "coding");
        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].model, "alpha");
        assert_eq!(scores[0].samples, 1);
        assert_eq!(
            best_model(&experiences, "coding", 1).unwrap().model,
            "alpha"
        );
    }
}
