//! Prompt-cache prefix guard, lossless context management (LCM), and context assembly.

use crate::LoopError;
use crate::provider::{ChatMessage, CompletionRequest, Role, ToolSpec};
use crate::streaming_executor::sha256_hex;
use async_trait::async_trait;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

/// Lossless Context Management (LCM) folding manager backed by `KernelStore` CAS + DAG nodes.
#[derive(Clone)]
pub struct LcmManager {
    summarizer: Arc<dyn Summarizer>,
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
        Self { summarizer }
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
                ((m.content.len() + tool_chars) as u64).div_ceil(4) + 8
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

        let summary = self.summarizer.summarize(span).await?;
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
    pub active_plan: Option<String>,
    pub veto_nudges: Vec<String>,
    pub stuck_guidance: Vec<String>,
    pub extra_notes: Vec<String>,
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

/// Assembles `CompletionRequest` while strictly isolating `L0` `prefix` from volatile data.
#[derive(Debug, Clone)]
pub struct ContextAssembler {
    stable_prefix: Vec<ChatMessage>,
}

impl ContextAssembler {
    pub fn new(stable_prefix: Vec<ChatMessage>) -> Self {
        Self { stable_prefix }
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

        if let Some(plan) = &volatile.active_plan {
            volatile_suffix.push(ChatMessage::user(format!("[Active Plan]\n{plan}")));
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
}
