//! Tool routing as a value: what Needle 3 decided, in the shape the caller needs.
//!
//! Needle 3 is a **router, not a chat model**. It gives up general conversation on purpose: every
//! answer is a routing decision — which function to call, with which arguments, or none — and the
//! model degrades visibly the moment it is asked to hold a conversation instead. The tool schema
//! comes from `cactus_init`, so the answer is only as good as the schema it was given.
//!
//! An empty [`Route::calls`] is a **correct answer**, not a failure: it means no tool in the schema
//! covers the request, and the honest move for the caller is to say so rather than pick the
//! nearest-looking function.
//!
//! `validation.ungrounded` is the engine's grounding report on the *arguments*: a non-empty list
//! means the router was told something the tools did not provide — it invented a value rather than
//! reading one out of the request. It is advisory detail rather than a routing decision, so it is
//! not modelled on [`Route`], which reports what the router decided (the calls, the suppressed
//! calls, the reasoning and the confidence).

use serde_json::Value;

use crate::CactusError;

/// One function the router chose, with the arguments it filled in.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct FunctionCall {
    /// The function name exactly as the tool schema spelled it.
    pub name: String,
    /// The arguments as the router wrote them. A call with no `arguments` key is [`Value::Null`],
    /// not an error: some functions take none.
    #[serde(default)]
    pub arguments: Value,
}

/// The confidence below which a routing answer should be treated as a question, not an
/// instruction.
///
/// This is the default gate between *act* and *ask*: at or above it, the call is good enough to
/// run; below it, the caller confirms with the person instead. The engine's `confidence` is a
/// calibrated head — trained against whether a call was right — not a softmax over tokens, so a
/// number near 1.0 is a real claim of correctness. A clean routing measured on this machine
/// ("what is the weather in Berlin" against a two-tool schema) scored **0.9525**; a call the
/// model was unsure of sits far below this floor.
pub const CONFIDENCE_FLOOR: f32 = 0.75;

/// One routing answer, as `cactus_complete` reports it for Needle 3.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    /// The engine's own `type`: `"call"` for a decision, `"none"` when no tool applies.
    pub kind: String,
    /// Whether the engine considers the answer usable. A `false` here comes with [`Self::error`].
    pub success: bool,
    /// The functions to run, in the order the router chose them.
    pub calls: Vec<FunctionCall>,
    /// Calls the engine considered and dropped, kept so a caller can see what was nearly chosen.
    pub suppressed: Vec<FunctionCall>,
    /// Why the router decided what it did, in its own words.
    pub reasoning: String,
    /// The calibrated confidence in the decision, `0.0` when the engine reported none.
    pub confidence: f32,
    /// The engine's message when [`Self::success`] is `false`.
    pub error: Option<String>,
    /// Decode throughput, in tokens per second.
    pub decode_tps: Option<f32>,
    /// Peak resident memory the engine reported, in megabytes.
    pub peak_ram_mb: Option<f32>,
}

impl Route {
    /// Parse the document the engine returns for one routing turn.
    ///
    /// Optional fields fall back to their defaults, both when the key is missing and when it is
    /// `null` — the engine writes `null` for absent values (`"error":null`), so the two cases mean
    /// the same thing and are folded together here rather than in the public type.
    pub fn from_json(json: &str) -> Result<Self, CactusError> {
        let raw: RawRoute =
            serde_json::from_str(json).map_err(|source| CactusError::Json { source })?;

        Ok(Self {
            kind: raw.kind.unwrap_or_default(),
            success: raw.success.unwrap_or_default(),
            calls: raw.calls.unwrap_or_default(),
            suppressed: raw.suppressed_calls.unwrap_or_default(),
            reasoning: raw.reasoning.unwrap_or_default(),
            confidence: raw.confidence.unwrap_or_default(),
            error: raw.error,
            decode_tps: raw.decode_tps,
            peak_ram_mb: raw.peak_ram_mb,
        })
    }

    /// Whether this answer is good enough to act on without asking: it succeeded, it chose
    /// something, and its confidence clears `floor`.
    ///
    /// An empty answer is never confident in that sense — `"none"` at 0.99 is a confident *refusal*
    /// and there is nothing to run.
    pub fn is_confident(&self, floor: f32) -> bool {
        self.success && !self.is_empty() && self.confidence >= floor
    }

    /// Whether the router chose no function at all. That is a correct answer, not a failure.
    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }
}

/// The engine's record before defaults are applied. Private because the public type must not
/// inherit the engine's spelling (`type`, `function_calls`) or its `null`-for-absent habit.
#[derive(serde::Deserialize)]
struct RawRoute {
    #[serde(rename = "type")]
    kind: Option<String>,
    success: Option<bool>,
    #[serde(rename = "function_calls")]
    calls: Option<Vec<FunctionCall>>,
    suppressed_calls: Option<Vec<FunctionCall>>,
    reasoning: Option<String>,
    confidence: Option<f32>,
    error: Option<String>,
    decode_tps: Option<f32>,
    peak_ram_mb: Option<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real answer from `cactus_complete` on needle3, quoted verbatim.
    const MEASURED: &str = r#"{
        "type": "call",
        "success": true,
        "error": null,
        "error_code": null,
        "reason": null,
        "function_calls": [{"name": "get_weather", "arguments": {"city": "Berlin"}}],
        "suppressed_calls": [],
        "reasoning": "Query asks for weather in Berlin. get_weather tool with city 'Berlin'.",
        "confidence": 0.9525,
        "prefill_tps": 157.9,
        "decode_tps": 208.5,
        "peak_ram_mb": 94.9,
        "validation": {"ungrounded": [], "negation": false}
    }"#;

    #[test]
    fn the_measured_answer_is_read_field_for_field() {
        let route = Route::from_json(MEASURED).expect("the measured record parses");

        assert_eq!(route.kind, "call");
        assert!(route.success);
        assert_eq!(route.calls.len(), 1);
        assert_eq!(route.calls[0].name, "get_weather");
        assert_eq!(route.calls[0].arguments["city"], "Berlin");
        assert_eq!(route.confidence, 0.9525);
        assert!(route.is_confident(CONFIDENCE_FLOOR));
        assert!(!route.is_empty());
        assert!(!route.reasoning.is_empty(), "the router explained itself");
        assert_eq!(route.decode_tps, Some(208.5));
        assert_eq!(route.peak_ram_mb, Some(94.9));
        assert_eq!(route.error, None);
    }

    #[test]
    fn no_calls_is_a_correct_answer_not_an_error() {
        let route = Route::from_json(
            r#"{"type":"none","success":true,"function_calls":[],"confidence":0.9}"#,
        )
        .expect("an empty decision parses");

        assert_eq!(route.kind, "none");
        assert!(route.is_empty());
        assert!(
            !route.is_confident(CONFIDENCE_FLOOR),
            "there is nothing to act on, however sure the refusal is"
        );
        assert!(route.error.is_none());
    }

    #[test]
    fn a_call_without_arguments_is_null_not_an_error() {
        let route = Route::from_json(r#"{"type":"call","function_calls":[{"name":"ping"}]}"#)
            .expect("a missing arguments key parses");

        assert_eq!(route.calls[0].name, "ping");
        assert_eq!(route.calls[0].arguments, Value::Null);
    }

    #[test]
    fn a_low_confidence_answer_does_not_clear_the_floor() {
        let route = Route::from_json(
            r#"{"type":"call","success":true,"function_calls":[{"name":"get_weather","arguments":{"city":"Berlin"}}],"confidence":0.31}"#,
        )
        .expect("parses");

        assert_eq!(route.confidence, 0.31);
        assert!(!route.is_confident(CONFIDENCE_FLOOR));
    }

    #[test]
    fn malformed_json_is_an_error_not_a_panic() {
        let err =
            Route::from_json(r#"{"type":"call","function_calls":["#).expect_err("truncated JSON");

        assert!(matches!(err, CactusError::Json { .. }), "got {err:?}");
    }

    #[test]
    fn a_failed_answer_keeps_the_engine_message() {
        let route =
            Route::from_json(r#"{"type":"call","success":false,"error":"boom"}"#).expect("parses");

        assert!(!route.success);
        assert_eq!(route.error.as_deref(), Some("boom"));
        assert!(route.is_empty());
    }

    /// `validation` is deliberately not modelled on [`Route`] (see the module doc), so all this
    /// record has to do is survive: an ungrounded argument list must not turn a routing answer
    /// into a parse failure.
    #[test]
    fn an_ungrounded_validation_block_does_not_break_parsing() {
        let route = Route::from_json(
            r#"{"type":"call","success":true,"function_calls":[{"name":"get_weather","arguments":{"city":"Berlin"}}],"confidence":0.8,"validation":{"ungrounded":["city"],"negation":true}}"#,
        )
        .expect("validation is tolerated, not rejected");

        assert_eq!(route.calls.len(), 1);
        assert!(route.is_confident(CONFIDENCE_FLOOR));
    }

    #[test]
    fn every_optional_field_may_be_absent() {
        let route = Route::from_json("{}").expect("an empty object parses");

        assert_eq!(route.kind, "");
        assert!(!route.success);
        assert!(route.is_empty());
        assert!(route.suppressed.is_empty());
        assert_eq!(route.reasoning, "");
        assert_eq!(route.confidence, 0.0);
        assert_eq!(route.error, None);
        assert_eq!(route.decode_tps, None);
        assert_eq!(route.peak_ram_mb, None);
    }
}
