//! Prompt-cache prefix guard, lossless context management (LCM), and context assembly.

use crate::LoopError;
use crate::provider::{
    ChatMessage, CompletionRequest, ImageAttachment, ProviderError, Role, ToolSpec,
};
use crate::streaming_executor::sha256_hex;
use async_trait::async_trait;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;
use vikram_kernel::{EventBus, EventMsg, KernelStore, LcmNodeRecord, now_ms};

/// Recorded unexpected drift in the immutable L0 prefix + core tool schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheBreak {
    pub step: u32,
    pub previous_hash: String,
    pub current_hash: String,
}

/// Guards prompt-cache prefix invariance across steps of a turn/session by
/// SHA-256 hashing `(prefix, core_tools)`.
#[derive(Debug, Default, Clone)]
pub struct PromptCacheGuard {
    last_prefix_hash: Option<String>,
}

impl PromptCacheGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_hash(&self) -> Option<&str> {
        self.last_prefix_hash.as_deref()
    }

    /// Checks whether `(prefix, core_tools)` matches the previously observed hash.
    pub fn check(
        &mut self,
        step: u32,
        prefix: &[ChatMessage],
        core_tools: &[ToolSpec],
    ) -> Option<CacheBreak> {
        let current_hash = Self::compute_hash(prefix, core_tools);
        match &self.last_prefix_hash {
            None => {
                self.last_prefix_hash = Some(current_hash);
                None
            }
            Some(prev) if prev == &current_hash => None,
            Some(prev) => {
                let brk = CacheBreak {
                    step,
                    previous_hash: prev.clone(),
                    current_hash: current_hash.clone(),
                };
                self.last_prefix_hash = Some(current_hash);
                Some(brk)
            }
        }
    }

    /// Checks prefix invariance and emits `EventMsg::CacheBreakDetected` on drift.
    pub async fn check_and_emit(
        &mut self,
        step: u32,
        prefix: &[ChatMessage],
        core_tools: &[ToolSpec],
        session_id: &str,
        epoch: u64,
        bus: &EventBus,
    ) -> Result<Option<CacheBreak>, LoopError> {
        let maybe_break = self.check(step, prefix, core_tools);
        if let Some(ref brk) = maybe_break {
            bus.publish(
                session_id,
                epoch,
                EventMsg::CacheBreakDetected {
                    step: brk.step,
                    previous_hash: brk.previous_hash.clone(),
                    current_hash: brk.current_hash.clone(),
                },
            )
            .await?;
        }
        Ok(maybe_break)
    }

    pub fn compute_hash(prefix: &[ChatMessage], core_tools: &[ToolSpec]) -> String {
        #[derive(Serialize)]
        struct PrefixKey<'a> {
            prefix: &'a [ChatMessage],
            core_tools: &'a [ToolSpec],
        }
        let bytes = serde_json::to_vec(&PrefixKey { prefix, core_tools }).unwrap_or_default();
        sha256_hex(&bytes)
    }
}

#[async_trait]
pub trait Summarizer: Send + Sync {
    async fn summarize(&self, messages: &[ChatMessage]) -> Result<String, LoopError>;
}

/// Zero-network deterministic summarizer used as default/fallback for LCM folding.
#[derive(Debug, Default, Clone, Copy)]
pub struct DeterministicSummarizer;

#[async_trait]
impl Summarizer for DeterministicSummarizer {
    async fn summarize(&self, messages: &[ChatMessage]) -> Result<String, LoopError> {
        let mut user_count = 0usize;
        let mut assistant_count = 0usize;
        let mut tool_count = 0usize;
        let mut system_count = 0usize;
        let mut excerpts = Vec::new();

        for msg in messages {
            match msg.role {
                Role::User => user_count += 1,
                Role::Assistant => assistant_count += 1,
                Role::Tool => tool_count += 1,
                Role::System => system_count += 1,
            }
            if excerpts.len() < 4 && !msg.content.trim().is_empty() {
                let snippet: String = msg.content.trim().chars().take(120).collect();
                excerpts.push(format!("{:?}: {}", msg.role, snippet));
            }
        }

        Ok(format!(
            "Compacted {} messages (user={}, assistant={}, tool={}, system={}). Highlights: [{}]",
            messages.len(),
            user_count,
            assistant_count,
            tool_count,
            system_count,
            excerpts.join(" | ")
        ))
    }
}

/// Base token charge for a single image attachment (vision models bill a fixed floor
/// per image regardless of size).
pub const IMAGE_BASE_TOKENS: u64 = 85;
/// Additional estimated tokens per KiB of base64 image payload. Derived from the
/// common rule of thumb that a ~1.5 MiB PNG (a 1024x1024 screenshot) costs roughly
/// 1.5k tokens on frontier vision models, which keeps media from counting as zero
/// in compaction budgets.
pub const IMAGE_TOKENS_PER_KIB: u64 = 1;

/// Estimated token cost of one image attachment for context budgeting.
pub fn estimate_image_tokens(image: &ImageAttachment) -> u64 {
    let kib = (image.data_base64.len() as u64).div_ceil(1024);
    IMAGE_BASE_TOKENS.saturating_add(kib.saturating_mul(IMAGE_TOKENS_PER_KIB))
}

/// Errors from a model summarizer that will keep failing on this session: policy
/// refusals and auth/quota/billing failures. On these the LCM falls back to the
/// deterministic summarizer and stops calling the model summarizer.
pub fn is_summarizer_fallback_error(err: &LoopError) -> bool {
    match err {
        LoopError::Provider(ProviderError::Refused(_)) => true,
        LoopError::Provider(ProviderError::Stream(msg)) => {
            let lower = msg.to_ascii_lowercase();
            [
                "quota",
                "insufficient_quota",
                "billing",
                "payment",
                "credit",
                "unauthorized",
                "forbidden",
                "401",
                "403",
                "policy",
                "refus",
                "safety",
            ]
            .iter()
            .any(|needle| lower.contains(needle))
        }
        _ => false,
    }
}

/// Lossless Context Management (LCM) folding manager backed by `KernelStore` CAS + DAG nodes.
#[derive(Clone)]
pub struct LcmManager {
    summarizer: Arc<dyn Summarizer>,
    summarizer_fallback_latched: Arc<AtomicBool>,
}

impl Default for LcmManager {
    fn default() -> Self {
        Self::new(Arc::new(DeterministicSummarizer))
    }
}

impl std::fmt::Debug for LcmManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LcmManager").finish()
    }
}

impl LcmManager {
    pub fn new(summarizer: Arc<dyn Summarizer>) -> Self {
        Self {
            summarizer,
            summarizer_fallback_latched: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn estimate_tokens(messages: &[ChatMessage]) -> u64 {
        messages
            .iter()
            .map(|m| {
                let tool_chars: usize = m
                    .tool_calls
                    .iter()
                    .map(|tc| tc.name.len() + tc.arguments.to_string().len())
                    .sum();
                let image_chars: usize = m.images.iter().map(|img| img.data_base64.len()).sum();
                let image_tokens: u64 = m.images.iter().map(estimate_image_tokens).sum();
                ((m.content.len() + tool_chars + image_chars) as u64)
                    .div_ceil(4)
                    .saturating_add(8)
                    .saturating_add(image_tokens)
            })
            .sum()
    }

    /// Folds the oldest messages into a durable `cas://` artifact + `LcmNodeRecord`,
    /// replacing them in `transcript` with a compact summary message referencing `lcm.expand`.
    /// Never splits an `(Assistant(tool_calls), Role::Tool...)` group across the boundary.
    pub async fn fold_oldest(
        &self,
        session_id: &str,
        epoch: u64,
        transcript: &mut Vec<ChatMessage>,
        keep_recent: usize,
        store: &KernelStore,
        bus: &EventBus,
    ) -> Result<Option<LcmNodeRecord>, LoopError> {
        let fold_count = safe_fold_split_index(transcript, keep_recent);
        if fold_count == 0 {
            return Ok(None);
        }

        let span = &transcript[..fold_count];
        let saved_chars: usize = span.iter().map(|m| m.content.len()).sum();
        let raw_bytes = serde_json::to_vec(span)?;
        let raw_artifact_uri = store.put_artifact(&raw_bytes).await?;

        let mut child_ids = Vec::new();
        let mut max_child_depth: Option<u32> = None;
        for msg in span {
            if let Some((cid, depth)) = extract_lcm_reference(&msg.content) {
                child_ids.push(cid);
                max_child_depth = Some(max_child_depth.map_or(depth, |d| d.max(depth)));
            }
        }
        let depth = max_child_depth.map_or(0, |d| d.saturating_add(1));

        let summary = if self.summarizer_fallback_latched.load(Ordering::SeqCst) {
            DeterministicSummarizer.summarize(span).await?
        } else {
            match self.summarizer.summarize(span).await {
                Ok(summary) => summary,
                Err(err) if is_summarizer_fallback_error(&err) => {
                    self.summarizer_fallback_latched
                        .store(true, Ordering::SeqCst);
                    tracing::warn!(
                        error = %err,
                        "summarizer refused/failed with quota or auth error; falling back to deterministic summarizer"
                    );
                    DeterministicSummarizer.summarize(span).await?
                }
                Err(err) => return Err(err),
            }
        };
        let token_estimate = Self::estimate_tokens(span);
        let node_id = format!("lcm-{}", Uuid::new_v4());

        let node = LcmNodeRecord {
            node_id: node_id.clone(),
            session_id: session_id.to_owned(),
            depth,
            summary: summary.clone(),
            child_ids,
            raw_artifact_uri,
            token_estimate,
            created_ms: now_ms(),
        };

        store.put_lcm_node(node.clone()).await?;

        let replacement = ChatMessage::system(format!(
            "[LCM node {} depth={} msgs={}]: {} Call lcm.expand with {{\"node_id\": \"{}\"}} for raw details.",
            node.node_id, node.depth, fold_count, node.summary, node.node_id
        ));
        transcript.splice(..fold_count, std::iter::once(replacement));

        bus.publish(
            session_id,
            epoch,
            EventMsg::ContextCompacted {
                node_id: node.node_id.clone(),
                folded_messages: fold_count,
                saved_chars,
            },
        )
        .await?;

        Ok(Some(node))
    }

    /// Micro-compaction (Tier 1): replaces stale `Role::Tool` outputs outside the
    /// `keep_recent` boundary (respecting `(Assistant(tool_calls), Role::Tool...)` pairs)
    /// with a compact reference pointing to their durable `cas://` artifact.
    pub async fn prune_stale_tool_outputs(
        &self,
        transcript: &mut [ChatMessage],
        keep_recent: usize,
        min_chars: usize,
        store: &KernelStore,
    ) -> Result<(usize, usize), LoopError> {
        let split = safe_fold_split_index(transcript, keep_recent);
        let mut pruned = 0usize;
        let mut saved = 0usize;

        for msg in &mut transcript[..split] {
            if msg.role == Role::Tool
                && msg.content.len() >= min_chars
                && !msg.content.starts_with("[auto-pruned tool output")
            {
                let orig_len = msg.content.len();
                let uri = store.put_artifact(msg.content.as_bytes()).await?;
                saved += orig_len;
                pruned += 1;
                msg.content = format!("[auto-pruned tool output ({orig_len} chars) -> {uri}]");
            }
        }

        Ok((pruned, saved))
    }
}

fn safe_fold_split_index(transcript: &[ChatMessage], keep_recent: usize) -> usize {
    let raw = transcript.len().saturating_sub(keep_recent);
    if raw == 0 || raw >= transcript.len() {
        return raw;
    }
    if transcript[raw].role != Role::Tool {
        return raw;
    }

    // Prefer keeping the entire `(Assistant(tool_calls), Role::Tool...)` group in the
    // un-folded suffix when possible without reducing the fold count to zero.
    let mut back = raw;
    while back > 0 && transcript[back].role == Role::Tool {
        back -= 1;
    }
    if back > 0 {
        return back;
    }

    // If backing up reaches index 0, advance past all contiguous `Role::Tool` responses
    // so the entire `(Assistant(tool_calls), Role::Tool...)` group is folded together.
    let mut fwd = raw;
    while fwd < transcript.len() && transcript[fwd].role == Role::Tool {
        fwd += 1;
    }
    fwd
}

fn extract_lcm_reference(content: &str) -> Option<(String, u32)> {
    let rest = content.strip_prefix("[LCM node ")?;
    let mut parts = rest.split_whitespace();
    let node_id = parts.next()?.to_owned();
    let depth = parts
        .find_map(|tok| tok.strip_prefix("depth="))
        .and_then(|d| d.trim_end_matches("]:").parse::<u32>().ok())
        .unwrap_or(0);
    Some((node_id, depth))
}

/// Strictly volatile per-step guidance placed AFTER the transcript so the L0
/// prompt prefix stays byte-identical across turns and rounds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VolatileContext {
    pub unverified_edits: Vec<PathBuf>,
    pub recently_edited_files: Vec<PathBuf>,
    pub task_class: Option<String>,
    pub suggested_capabilities: Vec<String>,
    pub plan_requirement: bool,
    pub goal_expected: bool,
    pub active_plan: Option<String>,
    pub plan_document: Option<String>,
    pub active_goal: Option<String>,
    pub veto_nudges: Vec<String>,
    pub stuck_guidance: Vec<String>,
    pub extra_notes: Vec<String>,
    pub resume_note: Option<String>,
}

const INSTRUCTION_LADDER_FILES: &[&str] = &["SOUL.md", "AGENTS.md", "USER.md", "MEMORY.md"];
const MAX_INSTRUCTION_FILE_CHARS: usize = 16_384;
const MAX_INSTRUCTION_TOTAL_CHARS: usize = 49_152;

/// Loads `SOUL.md`, `AGENTS.md`, `USER.md`, `MEMORY.md` from `workspace_root` in
/// deterministic order with bounded per-file and total size for immutable `L0` prefix assembly.
pub fn load_instruction_ladder(workspace_root: &Path) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    let mut remaining_budget = MAX_INSTRUCTION_TOTAL_CHARS;

    for filename in INSTRUCTION_LADDER_FILES {
        if remaining_budget == 0 {
            break;
        }
        let path = workspace_root.join(filename);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cap = MAX_INSTRUCTION_FILE_CHARS.min(remaining_budget);
        let bounded = truncate_chars_owned(trimmed, cap);
        remaining_budget = remaining_budget.saturating_sub(bounded.chars().count());
        messages.push(ChatMessage::system(format!("[{filename}]\n{bounded}")));
    }

    messages
}

fn truncate_chars_owned(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}\n... [truncated]", &s[..idx]),
        None => s.to_owned(),
    }
}

const CONTEXT_RESERVE_TOKENS: u64 = 16_384;
const CONTEXT_SAFETY_MARGIN_TOKENS: u64 = 2_048;
const CONTEXT_INPUT_LIMIT_PERCENT: u64 = 95;

pub fn resolve_context_budget(
    context_window: Option<u64>,
    fallback: Option<usize>,
    max_output_tokens: u32,
) -> Option<usize> {
    let fallback = fallback?;
    let Some(window) = context_window.filter(|window| *window > 0) else {
        return Some(fallback);
    };

    let configured_output = u64::from(max_output_tokens);
    let effective_output = configured_output.min(CONTEXT_RESERVE_TOKENS);
    let provider_input_limit = [
        percent_of(window, CONTEXT_INPUT_LIMIT_PERCENT),
        window.saturating_sub(CONTEXT_RESERVE_TOKENS),
        window
            .saturating_sub(effective_output)
            .saturating_sub(CONTEXT_SAFETY_MARGIN_TOKENS),
    ]
    .into_iter()
    .min()
    .unwrap_or(0)
    .max(1);
    let output_reserve = configured_output.min(window / 4);
    let output_reserved_trigger = percent_of(
        window.saturating_sub(output_reserve),
        CONTEXT_INPUT_LIMIT_PERCENT,
    );
    let budget = provider_input_limit.min(output_reserved_trigger.max(1));

    Some(usize::try_from(budget).unwrap_or(usize::MAX))
}

/// Adaptive compaction thresholds: compacts earlier when the context is growing
/// quickly (so one large step does not push it past the limit) and tightens the
/// triggers after an overflow recovery until a compaction brings usage well down.
#[derive(Debug, Clone, PartialEq)]
pub struct AdaptiveCompaction {
    limit: usize,
    prev_tokens: Option<u64>,
    growth_ema: u64,
    tightened: bool,
}

impl AdaptiveCompaction {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            prev_tokens: None,
            growth_ema: 0,
            tightened: false,
        }
    }

    /// Records the current context size and updates the smoothed per-step growth.
    pub fn observe(&mut self, tokens: u64) -> u64 {
        let growth = self
            .prev_tokens
            .map(|prev| tokens.saturating_sub(prev))
            .unwrap_or(0);
        self.growth_ema = (self.growth_ema.saturating_mul(3).saturating_add(growth)) / 4;
        self.prev_tokens = Some(tokens);
        growth
    }

    /// Tighten thresholds after an overflow recovery.
    pub fn tighten(&mut self) {
        self.tightened = true;
    }

    /// Reset the growth baseline after a compaction and relax the thresholds once
    /// usage has dropped to half the budget or less.
    pub fn note_compacted(&mut self, tokens_after: u64) {
        self.prev_tokens = Some(tokens_after);
        if tokens_after.saturating_mul(2) <= self.limit as u64 {
            self.tightened = false;
        }
    }

    pub fn is_tightened(&self) -> bool {
        self.tightened
    }

    /// Tier-1 (micro-compaction) trigger in estimated tokens.
    pub fn micro_trigger(&self) -> u64 {
        let limit = self.limit as u64;
        let base = limit * if self.tightened { 55 } else { 70 } / 100;
        let lookahead = self.growth_ema.saturating_mul(2).min(limit * 15 / 100);
        base.saturating_sub(lookahead).max(limit * 40 / 100)
    }

    /// Tier-2 (full compaction) trigger in estimated tokens.
    pub fn full_trigger(&self) -> u64 {
        let limit = self.limit as u64;
        if self.tightened {
            limit * 90 / 100
        } else {
            limit
        }
    }
}

fn percent_of(value: u64, percent: u64) -> u64 {
    ((u128::from(value) * u128::from(percent)) / 100) as u64
}

/// Assembles `CompletionRequest` while strictly isolating `L0` `prefix` from volatile data.
#[derive(Debug, Clone)]
pub struct ContextAssembler {
    stable_prefix: Vec<ChatMessage>,
    model_context_window: Option<u64>,
}

impl ContextAssembler {
    pub fn new(stable_prefix: Vec<ChatMessage>) -> Self {
        Self {
            stable_prefix,
            model_context_window: None,
        }
    }

    pub fn with_model_context_window(mut self, window_tokens: u64) -> Self {
        self.model_context_window = (window_tokens > 0).then_some(window_tokens);
        self
    }

    pub fn model_context_window(&self) -> Option<u64> {
        self.model_context_window
    }

    pub fn stable_prefix(&self) -> &[ChatMessage] {
        &self.stable_prefix
    }

    pub fn assemble(
        &self,
        session_id: impl Into<String>,
        transcript: &[ChatMessage],
        volatile: &VolatileContext,
        tools: Vec<ToolSpec>,
        max_output_tokens: u32,
    ) -> CompletionRequest {
        let mut volatile_suffix = Vec::new();

        if let Some(resume) = &volatile.resume_note {
            volatile_suffix.push(ChatMessage::user(resume.clone()));
        }

        if !volatile.unverified_edits.is_empty() {
            let paths: Vec<String> = volatile
                .unverified_edits
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            volatile_suffix.push(ChatMessage::user(format!(
                "[Volatile Reminder] Unverified edited paths: {}. Run a verifying check before concluding.",
                paths.join(", ")
            )));
        }

        if !volatile.recently_edited_files.is_empty() {
            let paths: Vec<String> = volatile
                .recently_edited_files
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            volatile_suffix.push(ChatMessage::user(format!(
                "[recently_edited_files] {}",
                paths.join(", ")
            )));
        }

        if let Some(task_class) = &volatile.task_class {
            volatile_suffix.push(ChatMessage::user(format!("[Task Class] {task_class}")));
        }

        if volatile.plan_requirement
            || volatile.goal_expected
            || !volatile.suggested_capabilities.is_empty()
        {
            let mut parts = Vec::new();
            if volatile.plan_requirement {
                parts.push("plan_required".to_owned());
            }
            if volatile.goal_expected {
                parts.push("goal_expected".to_owned());
            }
            if !volatile.suggested_capabilities.is_empty() {
                parts.push(format!(
                    "suggested_capabilities: {}",
                    volatile.suggested_capabilities.join(", ")
                ));
            }
            volatile_suffix.push(ChatMessage::user(format!("[Intent] {}", parts.join("; "))));
        }

        if let Some(plan) = &volatile.active_plan {
            volatile_suffix.push(ChatMessage::user(format!("[Active Plan]\n{plan}")));
        }

        if let Some(document) = &volatile.plan_document {
            volatile_suffix.push(ChatMessage::user(format!("[Plan Document]\n{document}")));
        }

        if let Some(goal) = &volatile.active_goal {
            volatile_suffix.push(ChatMessage::user(format!("[Active Goal]\n{goal}")));
        }

        for nudge in &volatile.veto_nudges {
            volatile_suffix.push(ChatMessage::user(format!("[Completion Veto] {nudge}")));
        }

        for guidance in &volatile.stuck_guidance {
            volatile_suffix.push(ChatMessage::user(format!("[Loop Guidance] {guidance}")));
        }

        for note in &volatile.extra_notes {
            volatile_suffix.push(ChatMessage::user(note.clone()));
        }

        CompletionRequest {
            session_id: session_id.into(),
            prefix: self.stable_prefix.clone(),
            transcript: transcript.to_vec(),
            volatile_suffix,
            tools,
            max_output_tokens,
            reasoning: crate::provider::ReasoningMode::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;
    use tempfile::TempDir;

    #[test]
    fn safe_fold_split_index_never_splits_tool_pairs() {
        let tc = ToolCall {
            id: "call-1".into(),
            name: "fs.read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        };
        let transcript = vec![
            ChatMessage::user("u1"),
            ChatMessage::assistant_tool_calls("calling", vec![tc.clone()]),
            ChatMessage::tool_result("call-1", "r1"),
            ChatMessage::tool_result("call-2", "r2"),
            ChatMessage::user("u2"),
        ];

        // keep_recent = 2 -> raw = 3 (Tool r2); backs up to 1 (Assistant(tool_calls)).
        assert_eq!(safe_fold_split_index(&transcript, 2), 1);
        // keep_recent = 3 -> raw = 2 (Tool r1); backs up to 1 (Assistant(tool_calls)).
        assert_eq!(safe_fold_split_index(&transcript, 3), 1);
        // keep_recent = 1 -> raw = 4 (User u2); does not split tool pair.
        assert_eq!(safe_fold_split_index(&transcript, 1), 4);

        // When tool group starts at index 0, advances past all Tool responses.
        let head_tools = vec![
            ChatMessage::assistant_tool_calls("calling", vec![tc]),
            ChatMessage::tool_result("call-1", "r1"),
            ChatMessage::tool_result("call-2", "r2"),
        ];
        assert_eq!(safe_fold_split_index(&head_tools, 1), 3);
    }

    #[test]
    fn load_instruction_ladder_is_ordered_and_bounded() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("MEMORY.md"), "memory notes").unwrap();
        std::fs::write(dir.path().join("SOUL.md"), "soul rules").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "a".repeat(25_000)).unwrap();

        let ladder = load_instruction_ladder(dir.path());
        assert_eq!(ladder.len(), 3);
        assert!(ladder[0].content.starts_with("[SOUL.md]\n"));
        assert!(ladder[1].content.starts_with("[AGENTS.md]\n"));
        assert!(ladder[1].content.contains("... [truncated]"));
        assert!(ladder[2].content.starts_with("[MEMORY.md]\n"));
    }

    #[test]
    fn a_known_model_context_window_scales_the_compaction_budget() {
        let small_assembler = ContextAssembler::new(Vec::new()).with_model_context_window(200_000);
        let large_assembler =
            ContextAssembler::new(Vec::new()).with_model_context_window(1_000_000);
        let small =
            resolve_context_budget(small_assembler.model_context_window(), Some(64_000), 4_096)
                .expect("known context window");
        let large =
            resolve_context_budget(large_assembler.model_context_window(), Some(64_000), 4_096)
                .expect("known context window");

        assert_eq!(small, 183_616);
        assert_eq!(large, 946_108);
        assert!(small <= 200_000 * 95 / 100);
        assert!(large <= 1_000_000 * 95 / 100);
    }

    #[test]
    fn a_known_model_context_window_reserves_room_for_configured_output() {
        let budget = resolve_context_budget(Some(1_000_000), Some(64_000), 128_000)
            .expect("known context window");

        assert_eq!(budget, 828_400);
    }

    #[test]
    fn an_unknown_model_context_window_preserves_the_static_threshold() {
        let assembler = ContextAssembler::new(Vec::new());
        assert_eq!(
            resolve_context_budget(assembler.model_context_window(), Some(64_000), 4_096),
            Some(64_000)
        );
        assert_eq!(resolve_context_budget(None, None, 4_096), None);
    }
    #[test]
    fn adaptive_compaction_keeps_nominal_thresholds_without_growth() {
        let mut adaptive = AdaptiveCompaction::new(1_000);
        assert_eq!(adaptive.observe(900), 0);
        assert_eq!(adaptive.micro_trigger(), 700);
        assert_eq!(adaptive.full_trigger(), 1_000);
        assert_eq!(adaptive.observe(900), 0);
    }

    #[test]
    fn adaptive_compaction_compacts_earlier_when_context_grows_fast() {
        let mut adaptive = AdaptiveCompaction::new(1_000);
        adaptive.observe(100);
        assert_eq!(adaptive.observe(400), 300);
        // growth EMA = 75 -> lookahead = 150 (capped at 15% of limit)
        assert_eq!(adaptive.micro_trigger(), 550);
        // A very large step cannot push the trigger below the 40% floor.
        assert_eq!(adaptive.observe(50_000), 49_600);
        assert_eq!(adaptive.micro_trigger(), 550);
    }

    #[test]
    fn adaptive_compaction_tightens_after_overflow_and_relaxes_after_shrinking() {
        let mut adaptive = AdaptiveCompaction::new(1_000);
        adaptive.observe(100);
        adaptive.observe(50_000);
        adaptive.tighten();
        assert!(adaptive.is_tightened());
        assert_eq!(adaptive.full_trigger(), 900);
        assert_eq!(adaptive.micro_trigger(), 400);

        adaptive.note_compacted(600);
        assert!(adaptive.is_tightened());
        adaptive.note_compacted(500);
        assert!(!adaptive.is_tightened());
        assert_eq!(adaptive.full_trigger(), 1_000);
    }
    #[test]
    fn image_token_estimate_scales_with_payload_and_keeps_vision_floor() {
        let tiny = ImageAttachment {
            media_type: "image/png".into(),
            label: None,
            data_base64: String::new(),
        };
        assert_eq!(estimate_image_tokens(&tiny), IMAGE_BASE_TOKENS);
        let one_kib = ImageAttachment {
            media_type: "image/png".into(),
            label: None,
            data_base64: "a".repeat(1024),
        };
        assert_eq!(estimate_image_tokens(&one_kib), IMAGE_BASE_TOKENS + 1);
        let mb = ImageAttachment {
            media_type: "image/png".into(),
            label: None,
            data_base64: "a".repeat(1024 * 1536),
        };
        assert_eq!(estimate_image_tokens(&mb), IMAGE_BASE_TOKENS + 1536);
    }

    #[test]
    fn summarizer_fallback_classifies_refusal_and_quota_errors_only() {
        assert!(is_summarizer_fallback_error(&LoopError::Provider(
            ProviderError::Refused("content policy".into())
        )));
        assert!(is_summarizer_fallback_error(&LoopError::Provider(
            ProviderError::Stream("HTTP 429: insufficient_quota".into())
        )));
        assert!(is_summarizer_fallback_error(&LoopError::Provider(
            ProviderError::Stream("HTTP 401: unauthorized".into())
        )));
        assert!(!is_summarizer_fallback_error(&LoopError::Provider(
            ProviderError::Stream("connection reset".into())
        )));
        assert!(!is_summarizer_fallback_error(&LoopError::Provider(
            ProviderError::Cancelled
        )));
    }
}
