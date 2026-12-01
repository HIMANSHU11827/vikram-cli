use crate::error::Result;
use crate::redact::sanitize_for_storage;
use crate::store::EvolutionStore;
use crate::types::{Experience, gen_id, now_ms};

pub struct ExperienceCollector {
    store: EvolutionStore,
}

impl ExperienceCollector {
    pub fn new(store: EvolutionStore) -> Self {
        Self { store }
    }
    pub fn store(&self) -> &EvolutionStore {
        &self.store
    }

    /// Record an experience with secret redaction + injection scanning.
    ///
    /// Sanitizing every field is fail-closed: if any field fails the
    /// injection scan, the whole record is rejected rather than silently
    /// dropping the offending item (previously `filter_map(|e| ..ok())`
    /// dropped errors/corrections and cleared feedback without a trace).
    pub fn record(&self, mut exp: Experience) -> Result<Experience> {
        if exp.id.is_empty() {
            exp.id = gen_id("exp");
        }
        if exp.timestamp_ms == 0 {
            exp.timestamp_ms = now_ms();
        }
        // Redact (fail-closed: an injection hit anywhere rejects the record)
        exp.user_request = sanitize_for_storage(&exp.user_request)?;
        for e in exp.errors.iter_mut() {
            *e = sanitize_for_storage(e)?;
        }
        for c in exp.corrections.iter_mut() {
            *c = sanitize_for_storage(c)?;
        }
        if let Some(f) = &exp.feedback {
            exp.feedback = Some(sanitize_for_storage(f)?);
        }
        // metadata and tools_used are stored fields too — a producer that puts text there must
        // not bypass the same scan the named fields get.
        for tool in exp.tools_used.iter_mut() {
            *tool = sanitize_for_storage(tool)?;
        }
        if let serde_json::Value::Object(map) = &mut exp.metadata {
            for value in map.values_mut() {
                if let serde_json::Value::String(text) = value {
                    *text = sanitize_for_storage(text)?;
                }
            }
        }
        // Sensitivity gating: secret -> drop value
        if exp.sensitivity == crate::types::Sensitivity::Secret {
            exp.user_request = "[REDACTED SECRET EXPERIENCE]".to_string();
            exp.errors.clear();
            exp.corrections.clear();
            exp.feedback = None;
            exp.tools_used.clear();
            exp.metadata = serde_json::json!({});
        }
        self.store.save_experience(&exp)?;
        Ok(exp)
    }

    pub fn get(&self, id: &str) -> Result<Option<Experience>> {
        self.store.get_experience(id)
    }

    /// Attach operator feedback to a recorded experience. The text goes through the same
    /// fail-closed storage scan every other field gets, and a secret-classified experience
    /// keeps no feedback — the same rule `record` applies when it builds the row.
    pub fn set_feedback(&self, id: &str, feedback: Option<&str>) -> Result<bool> {
        let Some(exp) = self.get(id)? else {
            return Ok(false);
        };
        if exp.sensitivity == crate::types::Sensitivity::Secret {
            return Ok(false);
        }
        let clean = feedback
            .map(sanitize_for_storage)
            .transpose()?
            .filter(|text| !text.trim().is_empty());
        self.store.set_experience_feedback(id, clean.as_deref())
    }
    pub fn list(&self, agent_id: Option<&str>, limit: usize) -> Result<Vec<Experience>> {
        self.store.list_experiences(agent_id, limit)
    }
    pub fn count(&self) -> Result<usize> {
        self.store.count_experiences()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::EvolutionStore;
    use crate::types::{ExperienceOutcome, Sensitivity};

    fn exp(id: &str, sensitivity: Sensitivity) -> Experience {
        Experience {
            id: id.to_owned(),
            timestamp_ms: 1,
            agent_id: "a".to_owned(),
            project_id: None,
            task_category: "t".to_owned(),
            user_request: "u".to_owned(),
            outcome: ExperienceOutcome::Success,
            tools_used: vec![],
            errors: vec![],
            corrections: vec![],
            feedback: None,
            reusable: false,
            sensitivity,
            metadata: serde_json::json!({}),
        }
    }

    #[test]
    fn set_feedback_sanitizes_and_respects_secret_classification() {
        let collector = ExperienceCollector::new(EvolutionStore::open_in_memory().unwrap());
        collector
            .record(exp("exp-pub", Sensitivity::Public))
            .unwrap();
        collector
            .record(exp("exp-sec", Sensitivity::Secret))
            .unwrap();

        assert!(
            collector
                .set_feedback("exp-pub", Some("too terse"))
                .unwrap()
        );
        assert_eq!(
            collector
                .get("exp-pub")
                .unwrap()
                .unwrap()
                .feedback
                .as_deref(),
            Some("too terse")
        );

        // A secret-classified experience keeps no feedback, matching `record`.
        assert!(!collector.set_feedback("exp-sec", Some("x")).unwrap());
        assert!(
            collector
                .get("exp-sec")
                .unwrap()
                .unwrap()
                .feedback
                .is_none()
        );

        // Whitespace-only clears rather than storing an empty string.
        assert!(collector.set_feedback("exp-pub", Some("   ")).unwrap());
        assert!(
            collector
                .get("exp-pub")
                .unwrap()
                .unwrap()
                .feedback
                .is_none()
        );

        assert!(!collector.set_feedback("exp-missing", Some("x")).unwrap());
    }
}
