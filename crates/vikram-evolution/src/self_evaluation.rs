//! Self-Evaluation Engine: Measure whether Vikram is actually improving.
//!
//! This engine tracks performance metrics, creates benchmarks, runs evaluations,
//! and detects regressions.
//!
//! A benchmark run does not execute a synthetic task: it evaluates the
//! *recorded experiences* for the benchmark's `task_type` over the recency
//! window (see [`crate::metrics`]). Each [`EvaluationResult`] therefore carries
//! the number of experiences it was computed from (`data_points`) and whether
//! that is enough to draw a conclusion (`sufficient_data`). Metrics the store
//! cannot answer — per-model/per-agent performance, resource consumption,
//! recovery/regression rates, skill effectiveness — are reported as `0.0` and
//! named in `notes` as *not measured*, never estimated.
//!
//! Persistence: benchmarks, evaluation results and the tracked-metric
//! history are written to the store's `engine_records` table and reloaded by
//! [`SelfEvaluationEngine::new`], so `aggregate_results`,
//! `detect_regression` and `compare_performance` see history from before a
//! restart. Persisted on mutation boundaries only (`create_benchmark`,
//! `track_metric`, `run_benchmark`).

use crate::error::{EvolutionError, Result};
use crate::metrics;
use crate::store::{EvolutionStore, from_json_value, to_json_value};
use crate::types::{gen_id, now_ms};
use serde::{Deserialize, Serialize};

/// `engine_records` namespaces for the three persisted lists.
const BENCHMARK_NAMESPACE: &str = "self_evaluation.benchmark";
const RESULT_NAMESPACE: &str = "self_evaluation.result";
const METRIC_NAMESPACE: &str = "self_evaluation.metric";

/// Performance metrics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerformanceMetrics {
    pub task_completion_rate: f32,
    pub task_correctness: f32,
    pub tool_success_rate: f32,
    pub model_performance: f32,
    pub agent_performance: f32,
    pub execution_time_ms: u64,
    pub token_consumption: u64,
    pub resource_consumption: f32,
    pub failure_rate: f32,
    pub recovery_rate: f32,
    pub regression_rate: f32,
    pub user_corrections: u32,
    pub skill_effectiveness: f32,
}

/// Evaluation benchmark.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvaluationBenchmark {
    pub id: String,
    pub name: String,
    pub description: String,
    pub task_type: String,
    pub expected_metrics: PerformanceMetrics,
    pub created_ms: u64,
}

/// Evaluation result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvaluationResult {
    pub id: String,
    pub benchmark_id: String,
    pub actual_metrics: PerformanceMetrics,
    pub passed: bool,
    pub score: f64,
    pub notes: String,
    pub timestamp_ms: u64,
    /// How many recorded experiences the metrics were computed from.
    #[serde(default)]
    pub data_points: usize,
    /// `false` when [`Self::data_points`] is below [`metrics::MIN_SAMPLE`]:
    /// the store does not hold enough evidence for this benchmark, so
    /// `actual_metrics` is zero-filled rather than estimated and `notes`
    /// starts with `insufficient data`.
    #[serde(default)]
    pub sufficient_data: bool,
}

/// Regression detection result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegressionDetection {
    pub id: String,
    pub regression_detected: bool,
    pub regressed_metrics: Vec<String>,
    pub severity: RegressionSeverity,
    pub timestamp_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegressionSeverity {
    None,
    Minor,
    Moderate,
    Severe,
}

pub struct SelfEvaluationEngine {
    store: EvolutionStore,
    metrics_history: Vec<(u64, PerformanceMetrics)>,
    benchmarks: Vec<EvaluationBenchmark>,
    evaluation_results: Vec<EvaluationResult>,
}

impl SelfEvaluationEngine {
    pub fn new(store: EvolutionStore) -> Result<Self> {
        let benchmarks = load_records(&store, BENCHMARK_NAMESPACE)?;
        let evaluation_results = load_records(&store, RESULT_NAMESPACE)?;
        let mut metrics_history: Vec<(u64, PerformanceMetrics)> =
            load_records(&store, METRIC_NAMESPACE)?;
        // `list_engine_records` orders by write time; the metric timestamp
        // inside each payload is the ordering `detect_regression` and
        // `compare_performance` actually reason about.
        metrics_history.sort_by_key(|(ts, _)| *ts);
        Ok(Self {
            store,
            metrics_history,
            benchmarks,
            evaluation_results,
        })
    }

    /// The shared store every subsystem reads and writes through.
    pub fn store(&self) -> &EvolutionStore {
        &self.store
    }

    /// Persist one record under `namespace`; on failure the caller rolls its
    /// in-memory append back so memory and store never disagree.
    fn persist<T: serde::Serialize>(&self, namespace: &str, id: &str, record: &T) -> Result<()> {
        self.store
            .save_engine_record(namespace, id, &to_json_value(record)?)
    }

    /// Track a performance metric.
    pub fn track_metric(&mut self, metrics: PerformanceMetrics) -> Result<()> {
        let timestamp_ms = now_ms();
        let id = gen_id("metric");
        self.metrics_history.push((timestamp_ms, metrics.clone()));
        if let Err(e) = self.persist(METRIC_NAMESPACE, &id, &(timestamp_ms, metrics)) {
            self.metrics_history.pop();
            return Err(e);
        }
        Ok(())
    }

    /// Create an evaluation benchmark.
    pub fn create_benchmark(
        &mut self,
        name: &str,
        description: &str,
        task_type: &str,
        expected: PerformanceMetrics,
    ) -> Result<EvaluationBenchmark> {
        let benchmark = EvaluationBenchmark {
            id: gen_id("bench"),
            name: name.to_string(),
            description: description.to_string(),
            task_type: task_type.to_string(),
            expected_metrics: expected,
            created_ms: now_ms(),
        };

        self.benchmarks.push(benchmark.clone());
        if let Err(e) = self.persist(BENCHMARK_NAMESPACE, &benchmark.id, &benchmark) {
            self.benchmarks.pop();
            return Err(e);
        }
        Ok(benchmark)
    }

    /// Run a benchmark.
    ///
    /// The benchmark is evaluated against the experiences recorded for its
    /// `task_type`; nothing is executed to produce the numbers.
    pub fn run_benchmark(&mut self, benchmark_id: &str) -> Result<EvaluationResult> {
        let benchmark = self
            .benchmarks
            .iter()
            .find(|b| b.id == benchmark_id)
            .ok_or_else(|| EvolutionError::NotFound("Benchmark not found".to_string()))?;

        let sample = self.execute_benchmark_task(benchmark)?;
        let (passed, score, comparison_notes) =
            self.compare_metrics(&benchmark.expected_metrics, &sample.metrics);

        let notes = if sample.sufficient_data {
            let mut parts = sample.notes.clone();
            if !comparison_notes.is_empty() {
                parts.push(comparison_notes);
            }
            parts.join("; ")
        } else {
            let mut parts = vec![format!(
                "insufficient data: {} of {} required recorded experience(s) for task_type '{}'",
                sample.data_points,
                metrics::MIN_SAMPLE,
                benchmark.task_type
            )];
            parts.extend(sample.notes.clone());
            parts.push(
                "no metrics were estimated; zero values above mean 'not measured'".to_string(),
            );
            parts.join("; ")
        };

        let result = EvaluationResult {
            id: gen_id("eval"),
            benchmark_id: benchmark_id.to_string(),
            actual_metrics: sample.metrics,
            passed: sample.sufficient_data && passed,
            score,
            notes,
            timestamp_ms: now_ms(),
            data_points: sample.data_points,
            sufficient_data: sample.sufficient_data,
        };

        if result.sufficient_data {
            self.track_metric(result.actual_metrics.clone())?;
        }
        self.evaluation_results.push(result.clone());
        if let Err(e) = self.persist(RESULT_NAMESPACE, &result.id, &result) {
            self.evaluation_results.pop();
            return Err(e);
        }
        Ok(result)
    }

    /// Compare performance before and after a change.
    pub fn compare_performance(
        &self,
        before_ms: u64,
        after_ms: u64,
    ) -> Result<PerformanceComparison> {
        let before = self
            .metrics_history
            .iter()
            .find(|(ts, _)| *ts == before_ms)
            .map(|(_, m)| m.clone());
        let after = self
            .metrics_history
            .iter()
            .find(|(ts, _)| *ts == after_ms)
            .map(|(_, m)| m.clone());

        let improvement_detected = self.detect_improvement(before.as_ref(), after.as_ref());

        Ok(PerformanceComparison {
            before,
            after,
            improvement_detected,
        })
    }

    /// Detect regressions in metrics.
    pub fn detect_regression(&self) -> Result<RegressionDetection> {
        if self.metrics_history.len() < 2 {
            return Ok(RegressionDetection {
                id: gen_id("regression"),
                regression_detected: false,
                regressed_metrics: vec![],
                severity: RegressionSeverity::None,
                timestamp_ms: now_ms(),
            });
        }

        let latest = &self.metrics_history.last().unwrap().1;
        let previous = &self.metrics_history[self.metrics_history.len() - 2].1;

        let mut regressed = Vec::new();

        if latest.task_completion_rate < previous.task_completion_rate - 0.1 {
            regressed.push("task_completion_rate".to_string());
        }
        if latest.task_correctness < previous.task_correctness - 0.1 {
            regressed.push("task_correctness".to_string());
        }
        if latest.tool_success_rate < previous.tool_success_rate - 0.1 {
            regressed.push("tool_success_rate".to_string());
        }

        let severity = if regressed.is_empty() {
            RegressionSeverity::None
        } else if regressed.len() == 1 {
            RegressionSeverity::Minor
        } else if regressed.len() <= 3 {
            RegressionSeverity::Moderate
        } else {
            RegressionSeverity::Severe
        };

        Ok(RegressionDetection {
            id: gen_id("regression"),
            regression_detected: !regressed.is_empty(),
            regressed_metrics: regressed,
            severity,
            timestamp_ms: now_ms(),
        })
    }

    /// Aggregate evaluation results.
    pub fn aggregate_results(&self) -> Result<EvaluationSummary> {
        let total = self.evaluation_results.len();
        let passed = self.evaluation_results.iter().filter(|r| r.passed).count();
        let avg_score = if total > 0 {
            self.evaluation_results.iter().map(|r| r.score).sum::<f64>() / total as f64
        } else {
            0.0
        };

        Ok(EvaluationSummary {
            total_evaluations: total,
            passed_evaluations: passed,
            failed_evaluations: total - passed,
            average_score: avg_score,
        })
    }

    /// Derive this benchmark's metrics from the experiences recorded for its
    /// `task_type` in the store.
    ///
    /// Mapping (each value is a real aggregate, none is a constant):
    /// - `task_completion_rate` — share of sampled experiences that did not
    ///   fail outright (`total - failure`);
    /// - `task_correctness` — share that succeeded outright (an experience
    ///   stores an outcome, not a graded answer);
    /// - `tool_success_rate` — share that recorded no error;
    /// - `failure_rate` — share that failed;
    /// - `user_corrections` — experiences that carried a user correction;
    /// - `execution_time_ms` / `token_consumption` — means of the
    ///   `metadata.duration_ms` / `metadata.tokens_used` keys producers may
    ///   record (`0` when nothing recorded them).
    ///
    /// - `skill_effectiveness` — share of experiences that had an injected
    ///   skill (`metadata.context.injected` entries prefixed `skill:`) and
    ///   succeeded (`0.0` when no experience recorded an injected skill).
    ///
    /// Everything else is *not measured*: it is reported as `0.0` and named in
    /// the `not measured from store data` note by
    /// [`NOT_MEASURED_FIELDS`].
    fn execute_benchmark_task(&self, benchmark: &EvaluationBenchmark) -> Result<BenchmarkSample> {
        let stats = self.store.experience_stats_for(
            Some(benchmark.task_type.as_str()),
            metrics::DEFAULT_WINDOW_MS,
        )?;
        // Counts and averages always come from the *same* window: the recent
        // one when it holds enough samples, else the whole recorded history.
        let all_time = stats.recent.total < metrics::MIN_SAMPLE;
        let (counts, avg_duration_ms, avg_tokens, window_label) = if !all_time {
            (
                stats.recent,
                stats.recent_avg_duration_ms,
                stats.recent_avg_tokens,
                format!("the last {}h", metrics::DEFAULT_WINDOW_MS / 3_600_000),
            )
        } else {
            (
                stats.all_time,
                stats.all_time_avg_duration_ms,
                stats.all_time_avg_tokens,
                "all recorded history".to_string(),
            )
        };
        let data_points = counts.total;
        let sufficient_data = data_points >= metrics::MIN_SAMPLE;

        let mut notes = Vec::new();
        if data_points > 0 {
            notes.push(format!(
                "{data_points} recorded experience(s) for task_type '{}' from {window_label}",
                benchmark.task_type
            ));
        }
        if avg_duration_ms.is_none() {
            notes.push(
                "execution_time_ms not measured: no experience recorded metadata.duration_ms"
                    .to_string(),
            );
        }
        if avg_tokens.is_none() {
            notes.push(
                "token_consumption not measured: no experience recorded metadata.tokens_used"
                    .to_string(),
            );
        }
        notes.push(format!(
            "not measured from store data (reported as 0.0): {}",
            NOT_MEASURED_FIELDS.join(", ")
        ));

        // `skill_effectiveness` is the one field the injected-artifact attribution
        // (`metadata.context.injected`) can now answer: the share of this task type's
        // experiences that carried at least one injected skill and still succeeded.
        // No injected-skill experiences means "not measured", reported as 0.0.
        let scanned = self
            .store
            .list_experiences(None, SKILL_EFFECTIVENESS_SCAN)
            .unwrap_or_default();
        let skill_experiences: Vec<&crate::types::Experience> = scanned
            .iter()
            .filter(|e| {
                e.task_category == benchmark.task_type
                    && (all_time || e.timestamp_ms + metrics::DEFAULT_WINDOW_MS >= now_ms())
            })
            .filter(|e| {
                e.metadata
                    .get("context")
                    .and_then(|c| c.get("injected"))
                    .and_then(|i| i.as_array())
                    .is_some_and(|items| {
                        items
                            .iter()
                            .any(|i| i.as_str().is_some_and(|s| s.starts_with("skill:")))
                    })
            })
            .collect();
        let skill_effectiveness = if skill_experiences.is_empty() {
            notes.push(
                "skill_effectiveness not measured: no experience recorded an injected skill"
                    .to_string(),
            );
            0.0
        } else {
            let successes = skill_experiences
                .iter()
                .filter(|e| e.outcome == crate::types::ExperienceOutcome::Success)
                .count();
            notes.push(format!(
                "skill_effectiveness from {} experience(s) with an injected skill",
                skill_experiences.len()
            ));
            rate(successes, skill_experiences.len())
        };

        let metrics = PerformanceMetrics {
            task_completion_rate: rate(counts.non_failure(), counts.total),
            task_correctness: rate(counts.success, counts.total),
            tool_success_rate: rate(
                counts.total.saturating_sub(counts.with_errors),
                counts.total,
            ),
            model_performance: 0.0,
            agent_performance: 0.0,
            execution_time_ms: avg_duration_ms.unwrap_or(0),
            token_consumption: avg_tokens.unwrap_or(0),
            resource_consumption: 0.0,
            failure_rate: rate(counts.failure, counts.total),
            recovery_rate: 0.0,
            regression_rate: 0.0,
            user_corrections: counts.with_corrections as u32,
            skill_effectiveness,
        };

        Ok(BenchmarkSample {
            metrics,
            data_points,
            sufficient_data,
            notes,
        })
    }

    fn compare_metrics(
        &self,
        expected: &PerformanceMetrics,
        actual: &PerformanceMetrics,
    ) -> (bool, f64, String) {
        let mut score = 0.0;
        let mut notes = Vec::new();

        if actual.task_completion_rate >= expected.task_completion_rate {
            score += 0.2;
        } else {
            notes.push(format!(
                "Task completion rate below expected: {} < {}",
                actual.task_completion_rate, expected.task_completion_rate
            ));
        }

        if actual.task_correctness >= expected.task_correctness {
            score += 0.2;
        } else {
            notes.push(format!(
                "Task correctness below expected: {} < {}",
                actual.task_correctness, expected.task_correctness
            ));
        }

        if actual.tool_success_rate >= expected.tool_success_rate {
            score += 0.2;
        } else {
            notes.push(format!(
                "Tool success rate below expected: {} < {}",
                actual.tool_success_rate, expected.tool_success_rate
            ));
        }

        if actual.execution_time_ms <= expected.execution_time_ms {
            score += 0.2;
        } else {
            notes.push(format!(
                "Execution time exceeded: {}ms > {}ms",
                actual.execution_time_ms, expected.execution_time_ms
            ));
        }

        if actual.token_consumption <= expected.token_consumption {
            score += 0.2;
        } else {
            notes.push(format!(
                "Token consumption exceeded: {} > {}",
                actual.token_consumption, expected.token_consumption
            ));
        }

        // An all-zero expectation is not a benchmark — every leg passes trivially and the
        // evaluation would claim success against criteria nobody set.
        let expected_is_empty = expected.task_completion_rate == 0.0
            && expected.task_correctness == 0.0
            && expected.tool_success_rate == 0.0
            && expected.execution_time_ms == 0
            && expected.token_consumption == 0;
        let passed = !expected_is_empty && score >= 0.6;
        (passed, score, notes.join("; "))
    }

    fn detect_improvement(
        &self,
        before: Option<&PerformanceMetrics>,
        after: Option<&PerformanceMetrics>,
    ) -> bool {
        match (before, after) {
            (Some(b), Some(a)) => {
                a.task_completion_rate > b.task_completion_rate
                    || a.task_correctness > b.task_correctness
                    || a.execution_time_ms < b.execution_time_ms
            }
            _ => false,
        }
    }
}

/// Load every record in `namespace` as `T`. A payload that does not decode
/// is an error, not a skipped row — dropping it would silently shrink the
/// history the engine reasons over.
fn load_records<T>(store: &EvolutionStore, namespace: &str) -> Result<Vec<T>>
where
    T: for<'de> Deserialize<'de>,
{
    store
        .list_engine_records(namespace)?
        .into_iter()
        .map(|(_, payload)| from_json_value::<T>(payload))
        .collect()
}

#[derive(Clone, Debug)]
pub struct PerformanceComparison {
    pub before: Option<PerformanceMetrics>,
    pub after: Option<PerformanceMetrics>,
    pub improvement_detected: bool,
}

/// `PerformanceMetrics` fields with no store signal behind them.
///
/// Listing them is the point: a benchmark run reports these as `0.0` and names
/// them in `notes`, instead of filling them with a plausible number.
const NOT_MEASURED_FIELDS: &[&str] = &[
    "model_performance",
    "agent_performance",
    "resource_consumption",
    "recovery_rate",
    "regression_rate",
];

/// Upper bound on experiences scanned for `skill_effectiveness` attribution.
const SKILL_EFFECTIVENESS_SCAN: usize = 500;

/// Outcome of evaluating one benchmark against recorded experiences.
#[derive(Clone, Debug)]
struct BenchmarkSample {
    metrics: PerformanceMetrics,
    /// Number of recorded experiences the metrics were computed from.
    data_points: usize,
    /// Whether `data_points` reaches [`metrics::MIN_SAMPLE`].
    sufficient_data: bool,
    /// What was measured, what was not, and from which rows.
    notes: Vec<String>,
}

/// `n / total`, or `0.0` when there is no sample at all (the caller says so
/// via [`BenchmarkSample::sufficient_data`]).
fn rate(n: usize, total: usize) -> f32 {
    if total == 0 {
        0.0
    } else {
        n as f32 / total as f32
    }
}

#[derive(Clone, Debug)]
pub struct EvaluationSummary {
    pub total_evaluations: usize,
    pub passed_evaluations: usize,
    pub failed_evaluations: usize,
    pub average_score: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(score: f32) -> PerformanceMetrics {
        PerformanceMetrics {
            task_completion_rate: score,
            task_correctness: score,
            tool_success_rate: score,
            model_performance: 0.0,
            agent_performance: 0.0,
            execution_time_ms: 100,
            token_consumption: 10,
            resource_consumption: 0.0,
            failure_rate: 1.0 - score,
            recovery_rate: 0.0,
            regression_rate: 0.0,
            user_corrections: 0,
            skill_effectiveness: 0.0,
        }
    }

    #[test]
    fn evaluation_state_survives_a_store_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("evolution.db");

        let benchmark_id;
        {
            let store = EvolutionStore::open(&path).unwrap();
            let mut engine = SelfEvaluationEngine::new(store).unwrap();
            let benchmark = engine
                .create_benchmark("bench", "desc", "coding", metrics(0.9))
                .unwrap();
            benchmark_id = benchmark.id.clone();
            engine.track_metric(metrics(0.5)).unwrap();
            engine.track_metric(metrics(0.3)).unwrap();
            engine.run_benchmark(&benchmark.id).unwrap();
        }

        let store = EvolutionStore::open(&path).unwrap();
        let engine = SelfEvaluationEngine::new(store).unwrap();
        assert_eq!(engine.benchmarks.len(), 1);
        assert_eq!(engine.benchmarks[0].id, benchmark_id);
        assert_eq!(engine.evaluation_results.len(), 1);
        assert_eq!(engine.evaluation_results[0].benchmark_id, benchmark_id);
        assert_eq!(engine.metrics_history.len(), 2);

        // Restored history still drives the read paths.
        let summary = engine.aggregate_results().unwrap();
        assert_eq!(summary.total_evaluations, 1);
        let regression = engine.detect_regression().unwrap();
        assert!(regression.regression_detected);
    }

    #[test]
    fn a_fresh_store_starts_empty() {
        let engine = SelfEvaluationEngine::new(EvolutionStore::open_in_memory().unwrap()).unwrap();
        assert!(engine.benchmarks.is_empty());
        assert!(engine.evaluation_results.is_empty());
        assert!(engine.metrics_history.is_empty());
    }
}
