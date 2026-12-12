//! Context compaction and pruning.
//!
//! The journal is append-only and holds every message ever exchanged, so compaction here is a
//! *projection*: it decides what the next request contains, and writes a marker describing what it
//! folded away. Nothing is destroyed. A compacted session can still be asked for the original tool
//! output, and a restart replays the same projection rather than reloading the whole transcript.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

use vikram_contracts::{Block, Message, RecordKind, Role, Trust};

use crate::context_engine::{ContextBudget, TokenEstimator};

/// When to fold, and how far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompactionPolicy {
    /// Fraction of the usable window at which a fold begins.
    pub trigger: f32,
    /// Fraction of the usable window the verbatim tail is folded down to (in estimated tokens).
    /// Below the trigger on purpose: folding exactly to the trigger makes the next step trigger
    /// again, which thrashes.
    pub target: f32,
    /// Maximum number of recent messages kept verbatim. The actual tail may be shorter when the
    /// target token budget is already reached; see [`plan_fold_with_target`].
    pub keep_recent: usize,
    /// Below this many foldable messages, compacting costs more than it saves.
    pub min_fold: usize,
    /// A single kept tool result larger than this is digested in place.
    pub tool_output_ceiling: usize,
    /// Absolute token ceiling for the trigger, when the operator set one. Clamped to the usable
    /// window, because a limit above the window can never fire.
    pub absolute_limit: Option<u64>,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            trigger: 0.72,
            target: 0.45,
            keep_recent: 12,
            min_fold: 6,
            tool_output_ceiling: 6_000,
            absolute_limit: None,
        }
    }
}

impl CompactionPolicy {
    /// The operator's numbers, in the shape the engine consumes. A percentage outside 1..=95 falls
    /// back to the default rather than silently meaning "compact on every step".
    pub fn from_config(config: &crate::config::ContextConfig) -> Self {
        let trigger = if config.trigger_percent == 0 || config.trigger_percent > 95 {
            Self::default().trigger
        } else {
            f32::from(config.trigger_percent) / 100.0
        };
        Self {
            trigger,
            // Fold well below the trigger, or the next step triggers again and the session thrashes.
            target: trigger * 0.6,
            keep_recent: config.keep_recent.max(2) as usize,
            absolute_limit: config.auto_compact_limit,
            tool_output_ceiling: config.tool_output_ceiling.max(200) as usize,
            ..Default::default()
        }
    }
}

/// What one fold did, in the terms the interface and the journal both need.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionReport {
    pub folded: usize,
    pub kept: usize,
    pub before_tokens: u64,
    pub after_tokens: u64,
    /// Journal sequence numbers covered by the summary, so the originals stay addressable.
    pub through_seq: u64,
    pub summary_tokens: u64,
    /// Most recent files touched by fs.read/write/edit in the folded span, chronological
    /// by last touch, bounded. The runtime re-attaches bounded slices of these after
    /// the fold instead of journaling file contents into the transcript.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_files: Vec<String>,
}

/// Ids of calls whose result in this span was successful. Only these count as
/// provenance: a denied `fs.read` never touched the file, so its path must not
/// make the host re-read it after a fold.
fn successful_call_ids(messages: &[Message]) -> HashSet<vikram_contracts::ToolCallId> {
    let mut ids = HashSet::new();
    for message in messages {
        for block in &message.blocks {
            if let Block::ToolResult { call, ok, .. } = block
                && *ok
            {
                ids.insert(call.clone());
            }
        }
    }
    ids
}

/// Files touched by successful `fs.read`/`fs.write`/`fs.edit` calls in `messages`,
/// most recent last-touch wins on duplicates, bounded to the last `limit` paths.
pub fn recent_fs_files(messages: &[Message], limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let ok_ids = successful_call_ids(messages);
    let mut ordered: Vec<String> = Vec::new();
    for message in messages {
        for block in &message.blocks {
            let Block::ToolCall { call } = block else {
                continue;
            };
            if !ok_ids.contains(&call.id)
                || !matches!(call.name.as_str(), "fs.read" | "fs.write" | "fs.edit")
            {
                continue;
            }
            let Some(path) = fs_file_arg(&call.arguments) else {
                continue;
            };
            if let Some(pos) = ordered.iter().position(|p| p == &path) {
                ordered.remove(pos);
            }
            ordered.push(path);
            if ordered.len() > 64 {
                ordered.remove(0);
            }
        }
    }
    let start = ordered.len().saturating_sub(limit);
    ordered[start..].to_vec()
}

fn fs_file_arg(arguments: &serde_json::Value) -> Option<String> {
    for key in ["path", "file", "file_path"] {
        if let Some(value) = arguments.get(key).and_then(|v| v.as_str())
            && !value.trim().is_empty()
            && value.chars().count() <= 400
        {
            return Some(value.to_owned());
        }
    }
    None
}

/// The marker record written to the journal. Payload shape is contractual: replay reads it back.
pub const COMPACTION_SUMMARY_KEY: &str = "summary";
pub const COMPACTION_THROUGH_KEY: &str = "through_seq";
pub const COMPACTION_FOLDED_KEY: &str = "folded_messages";

/// True when the front of a transcript is already a summary we wrote. Compacting a compacted
/// session must replace that summary, never stack a summary of a summary.
///
/// The fold writes exactly one host-trusted text block whose first line has a fixed shape
/// (`FoldNote::render_degraded`). A message that merely quotes the header — a report the postbox delivered,
/// a delegation brief, a pasted transcript — is content, not a marker, and must not be folded
/// away as one.
pub fn is_compaction_summary(message: &Message) -> bool {
    if message.role != Role::System {
        return false;
    }
    let [Block::Text { text, trust }] = message.blocks.as_slice() else {
        return false;
    };
    if *trust != Trust::Host {
        return false;
    }
    let Some(rest) = text.strip_prefix(SUMMARY_HEADER) else {
        return false;
    };
    is_fold_header(rest)
}

const SUMMARY_HEADER: &str = "[VIKRAM context summary]";

/// The counts a fold header carries: `(folded, kept, through_seq)`. `None` for anything that is
/// not exactly the sentence [`FoldNote::render_degraded`] writes, so a message that merely quotes
/// the header stays content.
///
/// Exposed because the interface draws the fold as a divider rather than dumping the summary into
/// the conversation: it needs the folded count without parsing the header a second time.
pub fn fold_counts(message: &Message) -> Option<(u64, u64, u64)> {
    if message.role != Role::System {
        return None;
    }
    let [Block::Text { text, trust }] = message.blocks.as_slice() else {
        return None;
    };
    if *trust != Trust::Host {
        return None;
    }
    parse_fold_header(text.strip_prefix(SUMMARY_HEADER)?)
}

/// `" N earlier messages folded; the M most recent are verbatim below. Originals are durable in
/// the journal through seq S and can be re-read."`
fn parse_fold_header(rest: &str) -> Option<(u64, u64, u64)> {
    fn uint(text: &str) -> Option<u64> {
        if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    }
    let rest = rest.strip_prefix(' ')?;
    let (folded, rest) = rest.split_once(' ')?;
    let rest = rest.strip_prefix("earlier messages folded; the ")?;
    let (kept, rest) = rest.split_once(' ')?;
    let rest = rest.strip_prefix(
        "most recent are verbatim below. Originals are durable in the journal through seq ",
    )?;
    let (seq, rest) = rest.split_once(' ')?;
    // The header is the first line; the summary body and the optional degraded note follow it.
    let _ = rest.strip_prefix("and can be re-read.")?;
    Some((uint(folded)?, uint(kept)?, uint(seq)?))
}

fn is_fold_header(rest: &str) -> bool {
    parse_fold_header(rest).is_some()
}

/// The fewest most-recent messages a fold always keeps verbatim, capped by `keep_recent`:
/// the live instruction and any in-flight exchange have to survive even when they are large,
/// so the tail is never shrunk below this merely to meet `target` (pruning oversized tool
/// results in the tail is the backstop for that case).
const MIN_TAIL_MESSAGES: usize = 4;

fn minimum_tail(policy: &CompactionPolicy) -> usize {
    MIN_TAIL_MESSAGES.min(policy.keep_recent)
}

/// Decide, from the current transcript, whether a fold is needed before the next request goes out.
pub fn should_compact(
    estimator: &TokenEstimator,
    messages: &[Message],
    budget: &ContextBudget,
    policy: &CompactionPolicy,
) -> bool {
    should_compact_impl(estimator, messages, None, budget, policy)
}

/// [`should_compact`] from per-message estimates the caller already computed
/// (`estimates[i]` is the estimate for `messages[i]`), so a caller that has priced the
/// transcript this round need not price it again here. A slice whose length does not
/// match `messages` is not trusted and falls back to estimating from `messages`.
pub fn should_compact_with_estimates(
    estimator: &TokenEstimator,
    messages: &[Message],
    estimates: &[u64],
    budget: &ContextBudget,
    policy: &CompactionPolicy,
) -> bool {
    should_compact_impl(estimator, messages, Some(estimates), budget, policy)
}

fn should_compact_impl(
    estimator: &TokenEstimator,
    messages: &[Message],
    estimates: Option<&[u64]>,
    budget: &ContextBudget,
    policy: &CompactionPolicy,
) -> bool {
    let usable = budget.usable_input();
    if messages.len() < minimum_tail(policy) + policy.min_fold {
        return false;
    }
    // Zero usable budget means the prompt and tool set alone fill the window: no transcript,
    // folded or not, can fit, so folding cannot help and would only thrash the journal.
    if usable == 0 {
        return false;
    }
    let used = match estimates {
        Some(estimates) => {
            active_context_tokens_with_estimates(estimator, messages, estimates, budget)
        }
        None => active_context_tokens(estimator, messages, budget),
    };
    match policy.absolute_limit {
        // An operator-set ceiling wins, clamped so a limit above the window cannot be unfireable.
        Some(limit) => used >= limit.min(usable),
        None => used as f32 > usable as f32 * policy.trigger,
    }
}

/// What the next request will actually cost.
///
/// Once a provider has reported usage, that figure is the anchor and only the messages appended
/// since it are estimated. Re-estimating a whole long transcript every step is both slower and
/// less accurate than trusting the number we were given.
pub fn active_context_tokens(
    estimator: &TokenEstimator,
    messages: &[Message],
    budget: &ContextBudget,
) -> u64 {
    active_context_tokens_impl(estimator, messages, None, budget)
}

/// [`active_context_tokens`] from per-message estimates the caller already computed
/// (`estimates[i]` is the estimate for `messages[i]`), so a caller that has priced the
/// transcript for its own breakdown need not price it again here. A slice whose length does
/// not match `messages` is not trusted and falls back to estimating from `messages`.
pub fn active_context_tokens_with_estimates(
    estimator: &TokenEstimator,
    messages: &[Message],
    estimates: &[u64],
    budget: &ContextBudget,
) -> u64 {
    active_context_tokens_impl(estimator, messages, Some(estimates), budget)
}

fn active_context_tokens_impl(
    estimator: &TokenEstimator,
    messages: &[Message],
    estimates: Option<&[u64]>,
    budget: &ContextBudget,
) -> u64 {
    if let Some(estimates) = estimates
        && estimates.len() == messages.len()
    {
        return match &budget.anchor {
            Some(anchor) if anchor.messages <= messages.len() => {
                anchor.input_total + estimates[anchor.messages..].iter().sum::<u64>()
            }
            _ => estimates.iter().sum::<u64>() + budget.overhead,
        };
    }
    match &budget.anchor {
        // The measured figure already contains the system prompt and tool schemas, so overhead is
        // only added when we are estimating the whole transcript from scratch.
        Some(anchor) if anchor.messages <= messages.len() => {
            anchor.input_total + estimator.estimate_messages(&messages[anchor.messages..])
        }
        _ => estimator.estimate_messages(messages) + budget.overhead,
    }
}

/// A fold must never split a tool call from its result. A provider rejects an assistant turn whose
/// calls have no matching results, and a result naming a call it never saw, so an unsnapped cut
/// turns a successful compaction into a hard API error on the next request.
fn has_tool_call(message: &Message) -> bool {
    message
        .blocks
        .iter()
        .any(|b| matches!(b, Block::ToolCall { .. }))
}

fn leads_with_tool_result(message: &Message) -> bool {
    matches!(message.blocks.first(), Some(Block::ToolResult { .. }))
}

/// Walk the proposed cut back to the nearest boundary where both halves stand on their own.
fn safe_split(body: &[Message], proposed: usize) -> usize {
    let mut split = proposed;
    while split > 0 && split < body.len() {
        let tail_orphans_a_result = leads_with_tool_result(&body[split]);
        let head_dangles_a_call = has_tool_call(&body[split - 1]);
        if !tail_orphans_a_result && !head_dangles_a_call {
            break;
        }
        split -= 1;
    }
    split
}

/// Drop the oldest messages that can be dropped without breaking call/result pairing.
///
/// This is the last resort when a provider rejects a request for size. It is deliberately blunter
/// than compaction, and it only ever runs after compaction has already been tried: the alternative
/// is a turn that cannot be sent at all.
pub fn drop_oldest_consistent(messages: &[Message]) -> Option<usize> {
    for offset in 1..messages.len() {
        let trimmed = &messages[offset..];
        if !leads_with_tool_result(&trimmed[0]) && pairing_is_consistent(trimmed) {
            return Some(offset);
        }
    }
    None
}

/// The smallest consistent drop that leaves the kept span under `token_ceiling`.
///
/// `drop_oldest_consistent` removes the *least* it can — often a single message — which is the
/// right answer for a nudge and the wrong one for a provider that just rejected the request for
/// size: dropping one message out of hundreds changes nothing and the retry fails identically.
/// This walks the same consistent offsets but keeps going until the estimate fits, so one drop
/// buys real headroom. When no offset fits, the offset leaving the smallest kept span wins: a
/// nearly-empty transcript that the provider accepts beats a full one it refuses.
pub fn drop_offset_for_ceiling(
    messages: &[Message],
    estimator: &TokenEstimator,
    token_ceiling: u64,
) -> Option<usize> {
    let mut best: Option<(u64, usize)> = None;
    for offset in 1..messages.len() {
        let trimmed = &messages[offset..];
        if leads_with_tool_result(&trimmed[0]) || !pairing_is_consistent(trimmed) {
            continue;
        }
        let remaining = estimator.estimate_messages(trimmed);
        if remaining <= token_ceiling {
            return Some(offset);
        }
        if best.is_none_or(|(tokens, _)| remaining < tokens) {
            best = Some((remaining, offset));
        }
    }
    best.map(|(_, offset)| offset)
}

/// Every tool result in the kept span has to be able to see the call it answers. A fold that
/// produces an inconsistent transcript is refused rather than sent to the provider.
pub fn pairing_is_consistent(messages: &[Message]) -> bool {
    let mut seen_calls: Vec<vikram_contracts::ToolCallId> = Vec::new();
    for message in messages {
        for block in &message.blocks {
            match block {
                Block::ToolCall { call } => seen_calls.push(call.id.clone()),
                Block::ToolResult { call, .. } if !seen_calls.iter().any(|id| id == call) => {
                    return false;
                }
                _ => {}
            }
        }
    }
    true
}

/// The smallest relief a fold has to buy to be worth doing at all.
fn made_progress(before: u64, after: u64) -> bool {
    before == 0 || after <= before.saturating_sub(before * 15 / 100)
}

/// The fixed opening sentence of a fold. `is_fold_header` parses it and replay identifies a
/// summary by it, so the deterministic fold and a model-written one both emit exactly this; only
/// the body below it differs.
fn fold_header(folded: usize, kept: usize, through_seq: u64) -> String {
    format!(
        "{SUMMARY_HEADER} {folded} earlier messages folded; the {kept} most recent are verbatim \
         below. Originals are durable in the journal through seq {through_seq} and can be re-read.\n"
    )
}

/// Where a fold cuts: the old span that becomes a summary, and the tail kept verbatim.
#[derive(Clone, Copy)]
struct FoldPlan<'a> {
    old: &'a [Message],
    recent: &'a [Message],
    before_tokens: u64,
    through_seq: u64,
}

/// Plan a fold with no usable-window knowledge: the target is unbounded, so the tail is the
/// full `keep_recent` count, exactly as folds behaved before the target was honoured. Callers
/// that have a budget use [`plan_fold_with_target`] instead; this wrapper keeps the original
/// signature for the callers (tests) that do not.
#[allow(dead_code)]
fn plan_fold<'a>(
    estimator: &TokenEstimator,
    messages: &'a [Message],
    policy: &CompactionPolicy,
    through_seq: u64,
) -> Option<FoldPlan<'a>> {
    plan_fold_with_target(estimator, messages, policy, through_seq, u64::MAX)
}

/// Choose the verbatim tail by token size: walk newest-first while the cumulative estimated
/// tokens of the tail stay within `target * usable_tokens`, keeping at most `keep_recent`
/// messages and at least [`minimum_tail`] of them even when that minimum already exceeds the
/// target — the most recent exchange is what the next request continues from, and folding it
/// away for size would lose the live instruction; `prune_transcript` digests oversized tail
/// results instead. The cut is still snapped by `safe_split`, which may grow the tail past
/// the target (never past a tool pairing): keeping a call with its result is a hard provider
/// requirement, the target a soft budget.
fn plan_fold_with_target<'a>(
    estimator: &TokenEstimator,
    messages: &'a [Message],
    policy: &CompactionPolicy,
    through_seq: u64,
    usable_tokens: u64,
) -> Option<FoldPlan<'a>> {
    if messages.is_empty() {
        return None;
    }
    let body = if is_compaction_summary(&messages[0]) {
        &messages[1..]
    } else {
        messages
    };
    let min_tail = minimum_tail(policy).min(body.len());
    if body.len() < min_tail + policy.min_fold {
        return None;
    }
    let target_fraction = if policy.target.is_finite() {
        policy.target.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let target_tokens = if usable_tokens == u64::MAX {
        u64::MAX
    } else {
        (usable_tokens as f64 * f64::from(target_fraction)) as u64
    };
    let mut keep = 0usize;
    let mut cumulative: u64 = 0;
    let mut cursor = body.len();
    while cursor > 0 && keep < policy.keep_recent {
        let message_tokens = estimator.estimate_message(&body[cursor - 1]);
        if keep >= min_tail && cumulative.saturating_add(message_tokens) > target_tokens {
            break;
        }
        cumulative = cumulative.saturating_add(message_tokens);
        keep += 1;
        cursor -= 1;
    }
    let proposed = body.len() - keep;
    let split = safe_split(body, proposed);
    if split < policy.min_fold {
        return None;
    }
    let (old, recent) = body.split_at(split);
    Some(FoldPlan {
        old,
        recent,
        before_tokens: estimator.estimate_messages(messages),
        through_seq,
    })
}

/// Put a summary in front of the kept tail and judge the result: the same guards for every path,
/// so a model-written fold cannot slip past a check the keyword fold has to pass.
fn finish_fold(
    estimator: &TokenEstimator,
    plan: &FoldPlan,
    summary: String,
) -> Option<(Vec<Message>, CompactionReport)> {
    let mut out = Vec::with_capacity(plan.recent.len() + 1);
    out.push(Message::text(Role::System, summary, Trust::Host));
    out.extend_from_slice(plan.recent);

    let after_tokens = estimator.estimate_messages(&out);
    if !made_progress(plan.before_tokens, after_tokens) {
        // A fold that frees less than a tenth of the context is not worth the information it
        // spends, and re-running it every step is how compaction thrashes.
        return None;
    }
    if !pairing_is_consistent(&out) {
        return None;
    }
    let report = CompactionReport {
        folded: plan.old.len(),
        kept: plan.recent.len(),
        before_tokens: plan.before_tokens,
        after_tokens,
        through_seq: plan.through_seq,
        summary_tokens: estimator.estimate_text(&out[0].text_body()),
        recent_files: recent_fs_files(plan.old, 5),
    };
    Some((out, report))
}

/// Fold the transcript to `policy.target` of the usable window, keeping the tail verbatim.
///
/// The fold walks the old prefix once and classifies each message into the things a resumed agent
/// needs: the live objective, decisions taken, work completed, work still pending, files touched,
/// and errors that were never resolved. Everything else is counted, not transcribed. This is the
/// deterministic path; `compact_with_summarizer` asks a model to write the same span instead and
/// falls back to this when it cannot.
pub fn compact(
    estimator: &TokenEstimator,
    messages: &[Message],
    budget: &ContextBudget,
    policy: &CompactionPolicy,
    through_seq: u64,
) -> Option<(Vec<Message>, CompactionReport)> {
    let plan = plan_fold_with_target(
        estimator,
        messages,
        policy,
        through_seq,
        budget.usable_input(),
    )?;
    let goal = summary_ceiling(budget);
    let mut note = FoldNote::default();
    note.collect(plan.old, estimator);
    let mut summary = note.render_degraded(plan.old.len(), plan.recent.len(), through_seq);

    // The summary has to fit too. If a long session produced more sections than the ceiling can
    // carry, drop the least load-bearing ones before the transcript does.
    while estimator.estimate_text(&summary) > goal && note.trim_least_important() {
        summary = note.render_degraded(plan.old.len(), plan.recent.len(), through_seq);
    }
    finish_fold(estimator, &plan, summary)
}

/// Which path wrote a fold's summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldSource {
    /// The caller's summarizer wrote the body; this module wrote only the fold header.
    Model,
    /// `FoldNote`'s keyword classification, because no summarizer was available or it failed.
    Deterministic,
}

impl FoldSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            FoldSource::Model => "model",
            FoldSource::Deterministic => "deterministic",
        }
    }
}

/// A fold, and how it was made.
///
/// `fallback_reason` is `Some` exactly when a summarizer was offered and the deterministic fold
/// wrote instead, so a caller can report which path ran and why without guessing.
#[derive(Clone, Debug)]
pub struct FoldOutcome {
    pub messages: Vec<Message>,
    pub report: CompactionReport,
    pub source: FoldSource,
    pub fallback_reason: Option<String>,
}

/// What a summarizer is asked to do: the instruction, the span being folded, and the ceiling the
/// answer has to fit.
///
/// `instruction` is owned because a fold that continues an earlier one carries that checkpoint's
/// text inside it. A caller that forwards only `instruction` and `transcript` — the runtime does
/// exactly that — must still send the checkpoint, so it has to travel in one of the two fields it
/// actually reads.
#[derive(Clone, Debug)]
pub struct SummaryRequest {
    pub instruction: String,
    pub transcript: String,
    pub max_tokens: u64,
}

impl SummaryRequest {
    /// The whole prompt, for a caller that only wants text to send to a provider.
    pub fn prompt(&self) -> String {
        format!(
            "{}\n\n--- transcript of the span being folded ---\n\n{}\n",
            self.instruction, self.transcript
        )
    }
}

/// What survives a fold and what does not, stated to the model instead of inferred from keywords.
pub const SUMMARY_INSTRUCTION: &str = "\
Summarise the conversation below so another agent can continue this work without re-reading it. \
Keep: the latest instruction from the operator, which overrides any earlier plan it corrects; \
decisions taken and the reason for them; every file path and symbol touched; problems that \
are still open; the next step. Drop: pleasantries, acknowledgements, restated plans that were \
superseded, and tool output that has already been acted on. Write terse markdown under these \
headings, omitting any heading with nothing under it: Latest instructions, Decisions, Work \
completed, Relevant files, Errors and blocked, Next steps. No preamble, no closing remark.";

/// The same instruction for a fold that has a predecessor: update it, do not re-derive it.
///
/// A second fold covers a span *after* the first one while the first one's summary is dropped from
/// the transcript, so a fresh summary silently discards everything the previous fold established.
/// Heading set is deliberately identical to [`SUMMARY_INSTRUCTION`]: replay and the keyword fold
/// both expect the same sections, and a merge that renamed them would produce a checkpoint nothing
/// downstream can read.
pub const SUMMARY_MERGE_INSTRUCTION: &str = "\
Update and extend the existing checkpoint below instead of writing a fresh summary. Keep every \
entry that is still true, add what the newly folded span establishes, and mark entries that span \
resolved as done rather than deleting them. Where the newly folded span corrects or replaces an \
earlier instruction, the newer instruction wins and the superseded plan is dropped rather than \
carried forward. Keep: the latest instruction from the operator, which overrides any earlier plan \
it corrects; decisions taken and the reason for them; every file path and symbol touched; problems \
that are still open; the next step. Drop: pleasantries, acknowledgements, restated plans that were \
superseded, and tool output that has already been acted on. Write terse markdown under these \
headings, omitting any heading with nothing under it: Latest instructions, Decisions, Work \
completed, Relevant files, Errors and blocked, Next steps. Return the whole updated checkpoint, \
not a diff. No preamble, no closing remark.";

/// Marks a summary the deterministic keyword fold wrote. The model reading the injected checkpoint
/// has no other way to know its sections were matched on keywords rather than understood.
const DEGRADED_NOTE: &str = "SUMMARY DEGRADED (model summarizer unavailable) — verify file contents before relying on this.\n";

/// The checkpoint a previous fold left at the front of the transcript, if any, as body text.
///
/// The fold header is dropped: it names the counts and seq of the fold that wrote it, and this fold
/// writes its own. The degraded marker is dropped too, so a keyword fold that is later extended by
/// a model does not inherit a warning that no longer applies.
fn previous_checkpoint(messages: &[Message]) -> Option<String> {
    let first = messages.first()?;
    if !is_compaction_summary(first) {
        return None;
    }
    let text = first.text_body();
    let (_, body) = text.split_once('\n')?;
    let body = body.trim_start();
    let body = body
        .strip_prefix(DEGRADED_NOTE)
        .unwrap_or(body)
        .trim_start();
    if body.trim().is_empty() {
        None
    } else {
        Some(body.to_owned())
    }
}

/// The merge instruction with the previous checkpoint quoted into it.
fn merge_instruction(checkpoint: &str) -> String {
    format!(
        "{SUMMARY_MERGE_INSTRUCTION}\n\n--- checkpoint written by the previous fold ---\n\n\
         {checkpoint}"
    )
}

/// The span being folded, as text a model can read. Each block is clipped so one enormous tool
/// result cannot crowd out the decisions that follow it.
fn render_span(old: &[Message]) -> String {
    const PER_BLOCK: usize = 1_500;
    let mut out = String::new();
    for message in old {
        let role = match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        for block in &message.blocks {
            let text = match block {
                Block::Text { text, .. } => text.clone(),
                Block::Reasoning { text, .. } => format!("(reasoning) {text}"),
                Block::ToolCall { call } => format!("(call {} {})", call.name, call.arguments),
                Block::ToolResult { content, ok, .. } => format!("(result ok={ok}) {content}"),
                Block::Image { .. } => "(image)".to_owned(),
            };
            out.push_str(&format!("[{role}] {}\n", condense(&text, PER_BLOCK)));
        }
    }
    out
}

/// Estimated-token cap for one summarizer request's transcript. A span is clipped per block
/// by `render_span`, but nothing bounded how many blocks it concatenated, so a long span's
/// summarizer prompt could exceed the window, fail, and silently degrade to the keyword fold.
const SUMMARIZER_CHUNK_TOKENS: u64 = 4_000;

/// Split rendered-span text into pieces of at most `cap_tokens` estimated tokens, packing
/// whole lines in order (so no block is torn across requests) and splitting only a single
/// line that is itself over the cap. Concatenating the pieces reproduces `text`.
fn chunk_span_text(estimator: &TokenEstimator, text: &str, cap_tokens: u64) -> Vec<String> {
    if text.is_empty() || estimator.estimate_text(text) <= cap_tokens {
        return vec![text.to_owned()];
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_tokens: u64 = 0;
    for line in text.split_inclusive('\n') {
        let line_tokens = estimator.estimate_text(line);
        if line_tokens > cap_tokens {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                current_tokens = 0;
            }
            let mut pieces = split_oversized_line(estimator, line, cap_tokens);
            if let Some(last) = pieces.pop() {
                chunks.extend(pieces);
                current_tokens = estimator.estimate_text(&last);
                current = last;
            }
            continue;
        }
        if !current.is_empty() && current_tokens.saturating_add(line_tokens) > cap_tokens {
            chunks.push(std::mem::take(&mut current));
            current_tokens = 0;
        }
        current.push_str(line);
        current_tokens = current_tokens.saturating_add(line_tokens);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

/// Slice one over-cap line into sequential pieces that each estimate within the cap,
/// sized from the line's own chars-per-token ratio and shrunk until the estimator agrees.
fn split_oversized_line(estimator: &TokenEstimator, line: &str, cap_tokens: u64) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    let total_tokens = estimator.estimate_text(line).max(1) as f64;
    let per_token = (chars.len() as f64 / total_tokens).max(1.0);
    let take = ((per_token * cap_tokens as f64) as usize).max(1);
    let mut pieces = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let mut end = (start + take).min(chars.len());
        while end > start + 1 {
            let piece: String = chars[start..end].iter().collect();
            if estimator.estimate_text(&piece) <= cap_tokens {
                break;
            }
            end = start + ((end - start) * 9 / 10).max(1);
        }
        pieces.push(chars[start..end].iter().collect());
        start = end;
    }
    pieces
}

/// Summarize a rendered span through `summarize`, map-reduce when the span is too large for
/// one request: each chunk (see [`chunk_span_text`]) is summarized first, then the
/// concatenation of those summaries is summarized by a second, final call. At most two
/// levels — if the chunk summaries still exceed the cap, they are head+tail truncated to
/// fit (`fit_to_tokens`) before the reduce call rather than recursing. A span that fits in
/// one chunk is a single call, exactly as before. Any summarizer error propagates so the
/// caller keeps its deterministic fallback.
async fn summarize_span<F, Fut>(
    estimator: &TokenEstimator,
    instruction: &str,
    span: &str,
    goal: u64,
    summarize: &mut F,
) -> Result<String, String>
where
    F: FnMut(SummaryRequest) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let chunks = chunk_span_text(estimator, span, SUMMARIZER_CHUNK_TOKENS);
    if chunks.len() <= 1 {
        let transcript = chunks.into_iter().next().unwrap_or_default();
        return summarize(SummaryRequest {
            instruction: instruction.to_owned(),
            transcript,
            max_tokens: goal,
        })
        .await;
    }
    let mut summaries: Vec<String> = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        let body = summarize(SummaryRequest {
            instruction: instruction.to_owned(),
            transcript: chunk.clone(),
            max_tokens: goal,
        })
        .await?;
        summaries.push(body.trim().to_owned());
    }
    let joined = summaries.join("\n\n");
    let reduce_transcript = if estimator.estimate_text(&joined) <= SUMMARIZER_CHUNK_TOKENS {
        joined
    } else {
        fit_to_tokens(estimator, &joined, SUMMARIZER_CHUNK_TOKENS)
    };
    summarize(SummaryRequest {
        instruction: instruction.to_owned(),
        transcript: reduce_transcript,
        max_tokens: goal,
    })
    .await
}

/// The deterministic fold, labelled. What a caller uses when it has no summarizer to offer.
#[cfg(test)]
pub fn compact_deterministic(
    estimator: &TokenEstimator,
    messages: &[Message],
    budget: &ContextBudget,
    policy: &CompactionPolicy,
    through_seq: u64,
) -> Option<FoldOutcome> {
    let (messages, report) = compact(estimator, messages, budget, policy, through_seq)?;
    Some(FoldOutcome {
        messages,
        report,
        source: FoldSource::Deterministic,
        fallback_reason: None,
    })
}

/// A model summary computed ahead of need, before the fold it will become is certain.
///
/// Speculation runs the expensive half — the provider round-trip — while the turn is still
/// finishing, so the next `prepare` can apply the result instead of blocking on it. The fold
/// itself is only decided at apply time: [`apply_warm_fold`] re-derives the plan against the
/// transcript as it stands then, which may have grown at the tail since the speculation ran.
#[derive(Clone, Debug)]
pub struct WarmFold {
    /// `1` when the transcript already starts with a fold summary (the body starts after it).
    pub body_offset: usize,
    /// How many body messages the summary covers: `body[..split]`.
    pub split: usize,
    /// Hash of [`render_span`] over that covered span, so a transcript rewritten underneath the
    /// speculation (a manual fold, a prune, a resumed session) is refused rather than spliced.
    pub span_hash: u64,
    /// The summarizer's raw answer, trimmed. The fold header is rendered at apply time, when the
    /// kept count and `through_seq` are finally known.
    pub summary: String,
}

fn span_hash(span: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    span.hash(&mut hasher);
    hasher.finish()
}

/// Run only the summarizer half of [`compact_with_summarizer`], early.
///
/// Returns the pieces [`apply_warm_fold`] needs, or `None` on any of the same disqualifiers the
/// inline path checks (no plan, summarizer error, empty or over-ceiling answer). There is no
/// deterministic fallback here: that path costs nothing, so it stays inline where it belongs.
pub async fn speculate_fold<F, Fut>(
    estimator: &TokenEstimator,
    messages: &[Message],
    budget: &ContextBudget,
    policy: &CompactionPolicy,
    summarize: F,
) -> Option<WarmFold>
where
    F: FnMut(SummaryRequest) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let plan = plan_fold_with_target(estimator, messages, policy, 0, budget.usable_input())?;
    let goal = summary_ceiling(budget);
    let span = render_span(plan.old);
    let instruction = match previous_checkpoint(messages) {
        Some(checkpoint) => merge_instruction(&checkpoint),
        None => SUMMARY_INSTRUCTION.to_owned(),
    };
    let mut summarize = summarize;
    let body = summarize_span(estimator, &instruction, &span, goal, &mut summarize)
        .await
        .ok()?
        .trim()
        .to_owned();
    if body.is_empty() || estimator.estimate_text(&body) > goal {
        return None;
    }
    Some(WarmFold {
        body_offset: usize::from(is_compaction_summary(&messages[0])),
        split: plan.old.len(),
        span_hash: span_hash(&span),
        summary: body,
    })
}

/// Turn a [`WarmFold`] into a [`FoldOutcome`] against the transcript as it stands *now*.
///
/// The covered span is a prefix, so messages appended since the speculation ran stay verbatim
/// behind the summary — the fold is just less aggressive than a fresh plan would be, never less
/// correct. Anything that would make the splice dishonest — a rewritten prefix, a shifted body
/// offset, a summary that no longer fits the ceiling — returns `None` and the caller falls back
/// to the inline fold.
pub fn apply_warm_fold(
    estimator: &TokenEstimator,
    messages: &[Message],
    budget: &ContextBudget,
    through_seq: u64,
    warm: &WarmFold,
) -> Option<FoldOutcome> {
    if messages.is_empty() {
        return None;
    }
    let offset = usize::from(is_compaction_summary(&messages[0]));
    if offset != warm.body_offset {
        return None;
    }
    let body = &messages[offset..];
    if warm.split == 0 || body.len() <= warm.split {
        return None;
    }
    let span = render_span(&body[..warm.split]);
    if span_hash(&span) != warm.span_hash {
        return None;
    }
    let summary_body = warm.summary.trim();
    if summary_body.is_empty() || estimator.estimate_text(summary_body) > summary_ceiling(budget) {
        return None;
    }
    let plan = FoldPlan {
        old: &body[..warm.split],
        recent: &body[warm.split..],
        before_tokens: estimator.estimate_messages(messages),
        through_seq,
    };
    let summary = format!(
        "{}{summary_body}\n",
        fold_header(plan.old.len(), plan.recent.len(), through_seq)
    );
    let (messages, report) = finish_fold(estimator, &plan, summary)?;
    Some(FoldOutcome {
        messages,
        report,
        source: FoldSource::Model,
        fallback_reason: None,
    })
}

/// Fold with a model in the loop, and fall back to the keyword fold when it cannot deliver.
///
/// `summarize` is handed the pre-fold transcript under an explicit retention instruction and must
/// return the summary body within `SummaryRequest::max_tokens`. When the transcript already starts
/// with a checkpoint, that checkpoint is quoted into the instruction and the model is asked to
/// update and extend it rather than summarise from scratch: the old span it covered is not in the
/// new span, so a rewrite would silently drop everything the previous fold established.
/// Anything that does not qualify — an error, an empty answer, an answer over the ceiling, or one
/// that frees too little context — is replaced by `compact`, and `FoldOutcome::source`/
/// `fallback_reason` say which path ran. The fold header stays this module's: replay identifies a
/// summary by its opening sentence.
///
/// Callers holding a [`WarmFold`] for this session should try [`apply_warm_fold`] first: the
/// speculation path in `speculate_fold` exists so this round-trip usually already happened.
///
/// A span whose rendered transcript exceeds [`SUMMARIZER_CHUNK_TOKENS`] estimated tokens is
/// summarized map-reduce (see `summarize_span`) instead of in one request that could exceed
/// the window; that is why `summarize` is `FnMut` rather than `FnOnce`.
pub async fn compact_with_summarizer<F, Fut>(
    estimator: &TokenEstimator,
    messages: &[Message],
    budget: &ContextBudget,
    policy: &CompactionPolicy,
    through_seq: u64,
    summarize: F,
) -> Option<FoldOutcome>
where
    F: FnMut(SummaryRequest) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let plan = plan_fold_with_target(
        estimator,
        messages,
        policy,
        through_seq,
        budget.usable_input(),
    )?;
    let goal = summary_ceiling(budget);
    let instruction = match previous_checkpoint(messages) {
        Some(checkpoint) => merge_instruction(&checkpoint),
        None => SUMMARY_INSTRUCTION.to_owned(),
    };
    let span = render_span(plan.old);
    let mut summarize = summarize;

    let fallback = match summarize_span(estimator, &instruction, &span, goal, &mut summarize).await
    {
        Err(error) => Some(format!("summarizer failed: {error}")),
        Ok(body) => {
            let body = body.trim();
            let tokens = estimator.estimate_text(body);
            if body.is_empty() {
                Some("summarizer returned an empty summary".to_owned())
            } else if tokens > goal {
                Some(format!(
                    "summarizer returned {tokens} tokens against a {goal}-token ceiling"
                ))
            } else {
                let summary = format!(
                    "{}{body}\n",
                    fold_header(plan.old.len(), plan.recent.len(), through_seq)
                );
                match finish_fold(estimator, &plan, summary) {
                    Some((messages, report)) => {
                        return Some(FoldOutcome {
                            messages,
                            report,
                            source: FoldSource::Model,
                            fallback_reason: None,
                        });
                    }
                    None => Some("the model summary freed too little context".to_owned()),
                }
            }
        }
    };

    let (messages, report) = compact(estimator, messages, budget, policy, through_seq)?;
    Some(FoldOutcome {
        messages,
        report,
        source: FoldSource::Deterministic,
        fallback_reason: fallback,
    })
}

/// How large a summary may be: one eighth of the usable window, bounded so it is never trivial on a
/// million-token model and never dominant on a small local one. A twelfth made every summary in a
/// long session too small to carry the decisions it was written to preserve.
fn summary_ceiling(budget: &ContextBudget) -> u64 {
    (budget.usable_input() / 8).clamp(800, 12_000)
}

/// Shrink a transcript without folding it, by digesting oversized tool results.
///
/// This is the backstop when folding alone still leaves the request over the limit: a fold protects
/// the tail, and the tail is exactly where a 20k-character build log lives. The largest result is
/// digested first, then the next, until the request fits or nothing oversized remains.
pub fn prune_transcript(
    estimator: &TokenEstimator,
    budget: &ContextBudget,
    messages: &[Message],
    ceiling: usize,
) -> Option<(Vec<Message>, usize)> {
    prune_transcript_impl(estimator, budget, messages, ceiling, None, None)
}

/// [`prune_transcript`] against a session's frozen preview decisions.
///
/// A result whose first digest was recorded is replaced with that exact preview instead of being
/// re-cut at this call's `ceiling`; a result digested here for the first time has its digest
/// recorded, so every later pass — in this process or after a restart — reuses it.
pub fn prune_transcript_with_spill(
    estimator: &TokenEstimator,
    budget: &ContextBudget,
    messages: &[Message],
    ceiling: usize,
    spill: &crate::spill::Spill,
) -> Option<(Vec<Message>, usize)> {
    prune_transcript_impl(estimator, budget, messages, ceiling, None, Some(spill))
}

/// [`prune_transcript`] from per-message estimates the caller already computed
/// (`estimates[i]` is the estimate for `messages[i]`), so the entry check — and the
/// running total after each digest — need not re-estimate the whole transcript. A
/// slice whose length does not match `messages` is not trusted and falls back to
/// estimating from `messages`.
pub fn prune_transcript_with_estimates(
    estimator: &TokenEstimator,
    budget: &ContextBudget,
    messages: &[Message],
    estimates: &[u64],
    ceiling: usize,
) -> Option<(Vec<Message>, usize)> {
    prune_transcript_impl(estimator, budget, messages, ceiling, Some(estimates), None)
}

/// [`prune_transcript_with_estimates`] with frozen preview decisions; see
/// [`prune_transcript_with_spill`].
pub fn prune_transcript_with_estimates_and_spill(
    estimator: &TokenEstimator,
    budget: &ContextBudget,
    messages: &[Message],
    estimates: &[u64],
    ceiling: usize,
    spill: &crate::spill::Spill,
) -> Option<(Vec<Message>, usize)> {
    prune_transcript_impl(
        estimator,
        budget,
        messages,
        ceiling,
        Some(estimates),
        Some(spill),
    )
}

fn prune_transcript_impl(
    estimator: &TokenEstimator,
    budget: &ContextBudget,
    messages: &[Message],
    ceiling: usize,
    estimates: Option<&[u64]>,
    spill: Option<&crate::spill::Spill>,
) -> Option<(Vec<Message>, usize)> {
    let usable = budget.usable_input();
    let mut current: Vec<Message> = messages.to_vec();
    // Per-message estimates aligned with `current`, maintained incrementally as
    // digests land (only the digested index changes), so the loop never re-prices
    // the whole transcript just to learn the new total.
    let mut per_message: Vec<u64> = match estimates {
        Some(estimates) if estimates.len() == messages.len() => estimates.to_vec(),
        _ => current
            .iter()
            .map(|message| estimator.estimate_message(message))
            .collect(),
    };
    let mut total = per_message.iter().sum::<u64>() + budget.overhead;
    if total <= usable {
        return None;
    }
    let mut replaced = 0usize;
    loop {
        // Find the biggest oversized tool result still present.
        let mut worst: Option<(usize, usize)> = None;
        for (index, message) in current.iter().enumerate() {
            for block in &message.blocks {
                if let Block::ToolResult { content, .. } = block {
                    let len = content.chars().count();
                    if len > ceiling && worst.is_none_or(|(_, prior)| len > prior) {
                        worst = Some((index, len));
                    }
                }
            }
        }
        let Some((index, len)) = worst else { break };
        let digested = digest_blocks_with_spill(estimator, &current[index], ceiling, spill);
        // A digest that does not shrink the largest result would be offered again on the next
        // pass, so the loop would pick it forever. Stop instead of spinning.
        if largest_result(&digested) >= len {
            break;
        }
        let digested_estimate = estimator.estimate_message(&digested);
        current[index] = digested;
        replaced += 1;
        total = total
            .saturating_sub(per_message[index])
            .saturating_add(digested_estimate);
        per_message[index] = digested_estimate;
        if total <= usable {
            break;
        }
    }
    if replaced == 0 || total > usable {
        // Pruning alone could not save it. Report that rather than pretending; the caller still
        // has a smaller request than before, and folding is the next move.
        if replaced == 0 {
            return None;
        }
    }
    Some((current, replaced))
}

/// The share of the usable window at which old tool results are cleared before a fold is spent.
///
/// Deliberately below the fold trigger: clearing a result costs nothing but the text, so most
/// sessions can be held under the trigger without a summarizer round-trip at all. A session below
/// this mark keeps every result it ever received.
pub const MICROCOMPACT_TRIGGER: f32 = 0.5;

/// How many of the newest tool results a microcompact never touches. The tail is what the model is
/// working from; clearing it would make the next call blind to the output it just asked for.
pub const MICROCOMPACT_KEEP_RESULTS: usize = 8;

/// Results shorter than this are not worth clearing: the marker would cost nearly as much as the
/// content it replaces, and the churn would break the prompt cache for no saving.
const MICROCOMPACT_MIN_CHARS: usize = 400;

/// What a cleared result says instead of its content. The result's `ok` flag and call id are kept,
/// so the transcript still pairs every call with an answer.
pub const MICROCOMPACT_MARKER: &str = "[old tool result cleared to hold context]";

/// Whether the window is full enough to clear old tool results before spending a summarizer.
///
/// Uses the same priced total as [`should_compact`], so the two decisions cannot disagree about
/// how full the window is. A zero usable budget is never a trigger: nothing can fit, clearing
/// text cannot change that, and it would only churn the transcript.
pub fn should_microcompact_with_estimates(
    estimator: &TokenEstimator,
    messages: &[Message],
    estimates: &[u64],
    budget: &ContextBudget,
    trigger: f32,
) -> bool {
    let usable = budget.usable_input();
    if usable == 0 {
        return false;
    }
    let used = active_context_tokens_with_estimates(estimator, messages, estimates, budget);
    used as f32 > usable as f32 * trigger
}

/// Replace the content of all but the newest `keep_results` tool results with
/// [`MICROCOMPACT_MARKER`], so the transcript shrinks without a model call and without losing the
/// call/result pairing.
///
/// Only results at least [`MICROCOMPACT_MIN_CHARS`] long are touched, and results already carrying
/// the marker are left alone, so a second run over the same transcript clears nothing new. Returns
/// `None` when there is nothing to clear, which keeps callers from rewriting a transcript that
/// would come back identical.
pub fn microcompact(messages: &[Message], keep_results: usize) -> Option<(Vec<Message>, usize)> {
    microcompact_impl(messages, keep_results, None)
}

/// [`microcompact`] against a session's frozen preview decisions.
///
/// Clearing is itself a digest, so it is frozen like one: a result whose recorded preview is a
/// real preview (a spool cut, a prune digest) is exempt — clearing it would swap text the model
/// already saw for the marker and break the cache for no decision anyone recorded — while a
/// result cleared here has the marker recorded under its call id. After a restart, replaying the
/// journal and re-running this pass therefore writes the marker to exactly the same results the
/// live pass cleared, instead of whichever span a different count happens to select.
pub fn microcompact_with_spill(
    messages: &[Message],
    keep_results: usize,
    spill: &crate::spill::Spill,
) -> Option<(Vec<Message>, usize)> {
    microcompact_impl(messages, keep_results, Some(spill))
}

fn microcompact_impl(
    messages: &[Message],
    keep_results: usize,
    spill: Option<&crate::spill::Spill>,
) -> Option<(Vec<Message>, usize)> {
    let frozen: std::collections::HashMap<String, String> = spill
        .map(|spill| {
            spill
                .decisions()
                .into_iter()
                .map(|decision| (decision.call_id, decision.preview))
                .collect()
        })
        .unwrap_or_default();
    let mut clearable: Vec<(usize, usize)> = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        for (block_index, block) in message.blocks.iter().enumerate() {
            if let Block::ToolResult { call, content, .. } = block
                && content.chars().count() >= MICROCOMPACT_MIN_CHARS
                && content != MICROCOMPACT_MARKER
                && frozen
                    .get(call.as_str())
                    .is_none_or(|preview| preview == MICROCOMPACT_MARKER)
            {
                clearable.push((message_index, block_index));
            }
        }
    }
    if clearable.len() <= keep_results {
        return None;
    }
    let clear = &clearable[..clearable.len() - keep_results];
    let mut out = messages.to_vec();
    for &(message_index, block_index) in clear {
        if let Block::ToolResult { call, content, .. } = &mut out[message_index].blocks[block_index]
        {
            // Record the marker as this call's frozen preview before overwriting, keeping the
            // spool handle the old text named so the original stays addressable from the record.
            if let Some(spill) = spill
                && !frozen.contains_key(call.as_str())
            {
                let spill_ref = spill_ref_of(content);
                let _ = spill.record_decision(
                    call.as_str(),
                    MICROCOMPACT_MARKER,
                    spill_ref.as_deref(),
                    None,
                );
            }
            content.clear();
            content.push_str(MICROCOMPACT_MARKER);
        }
    }
    Some((out, clear.len()))
}

/// The longest tool result in a message, in characters. Pruning is driven by this number, so the
/// loop can tell a digest that helped from one that changed nothing.
fn largest_result(message: &Message) -> usize {
    message
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::ToolResult { content, .. } => Some(content.chars().count()),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Apply the digest to every oversized tool result on one message.
#[allow(dead_code)]
fn digest_blocks(estimator: &TokenEstimator, message: &Message, ceiling: usize) -> Message {
    digest_blocks_with_spill(estimator, message, ceiling, None)
}

/// [`digest_blocks`] against frozen preview decisions when a spill store is given.
///
/// A result with a recorded decision is replaced with that preview verbatim — never re-cut at
/// `ceiling`, which is the whole point: the ceiling that produced the first digest (an evidence
/// floor in one load path, the policy ceiling in another) must not change the text on a later
/// pass. A result without one is digested as before and its digest is recorded, spool handle
/// included when the text being cut already named one.
fn digest_blocks_with_spill(
    estimator: &TokenEstimator,
    message: &Message,
    ceiling: usize,
    spill: Option<&crate::spill::Spill>,
) -> Message {
    let mut blocks = message.blocks.clone();
    for block in &mut blocks {
        if let Block::ToolResult { call, content, .. } = block {
            if let Some(spill) = spill
                && let Some(decision) = spill.decision_for(call.as_str())
            {
                if digest_is_smaller(estimator, content, &decision.preview) {
                    *content = decision.preview;
                }
                continue;
            }
            let digested = digest_tool_output(content, ceiling);
            if digest_is_smaller(estimator, content, &digested) {
                if let Some(spill) = spill {
                    let spill_ref = spill_ref_of(content);
                    let _ = spill.record_decision(
                        call.as_str(),
                        &digested,
                        spill_ref.as_deref(),
                        Some(ceiling),
                    );
                }
                *content = digested;
            }
        }
    }
    Message {
        role: message.role,
        blocks,
    }
}

/// The spool handle a preview already names, in the `output.read(id="…")` form every preview
/// writer uses. `None` when the text carries no handle worth recording.
fn spill_ref_of(text: &str) -> Option<String> {
    let start = text.find("output.read(id=\"")? + "output.read(id=\"".len();
    let rest = &text[start..];
    let id = &rest[..rest.find('"')?];
    (!id.is_empty()).then(|| id.to_owned())
}

/// Whether a digest is genuinely smaller than what it replaces, in the one unit this crate prices
/// context in. `digest_tool_output` bounds characters while `estimate_text` returns tokens, so the
/// old `digested.chars().count() < estimate_text(content) as usize * 4` compared two different
/// units and its verdict depended on how the two conversions happened to scale.
fn digest_is_smaller(estimator: &TokenEstimator, original: &str, digested: &str) -> bool {
    estimator.estimate_text(digested) < estimator.estimate_text(original)
}

/// The seam between the kept head and tail of a digest. Charged to the ceiling like the notice.
const DIGEST_SEAM: &str = "\n…\n";

/// The first line of a cut result. It leads, so a model reading the top of the result learns it
/// was cut before it reads a single character that survived. When the original is on the spool the
/// line names the exact `output.read` call, offset and limit that pages the omitted span back.
fn digest_notice(handle: Option<&str>, omitted: usize, total: usize, offset: usize) -> String {
    match handle {
        Some(id) => format!(
            "[output cut: {omitted} of {total} characters to hold context were elided; continue \
             with output.read(id=\"{id}\", offset={offset}, limit={})]",
            omitted.min(crate::spill::SPILL_READ_LIMIT)
        ),
        None => format!(
            "[output cut: {omitted} of {total} characters to hold context were elided; the middle \
             is not in this transcript]"
        ),
    }
}

/// In-place digest for a kept tool result that is too large to carry but too recent to fold.
pub fn digest_tool_output(content: &str, ceiling: usize) -> String {
    digest(content, ceiling, None)
}

/// The same digest for a result that was just written to the session's spool. The handle is only
/// known after [`crate::spill::Spill::write`], so the caller writes first and builds this second;
/// the leading cut line can then name the copy instead of pointing at nothing.
pub(crate) fn digest_spooled_output(content: &str, ceiling: usize, handle: &str) -> String {
    digest(content, ceiling, Some(handle))
}

fn digest(content: &str, ceiling: usize, handle: Option<&str>) -> String {
    let chars: Vec<char> = content.chars().collect();
    let total = chars.len();
    if total <= ceiling {
        return content.to_string();
    }
    // The notice and the seam are paid for out of the ceiling rather than added on top of it. A
    // digest that is still larger than the ceiling is not a digest: pruning would keep choosing
    // the same result and never finish. Two spare characters absorb a digit changing under the
    // fixed-point pass below when the retained span crosses a power of ten.
    let mut keep = ceiling;
    let mut notice = String::new();
    for _ in 0..8 {
        let head_len = keep / 2;
        let omitted = total - keep;
        notice = digest_notice(handle, omitted, total, head_len);
        let overhead = notice.chars().count() + 1 + DIGEST_SEAM.chars().count() + 2;
        let next = ceiling.saturating_sub(overhead);
        if next == keep {
            break;
        }
        keep = next;
    }
    if keep <= 2 {
        return chars[..ceiling].iter().collect();
    }
    let head_len = keep / 2;
    let tail_len = keep - head_len;
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    format!("{notice}\n{head}{DIGEST_SEAM}{tail}")
}

/// The bounded brief a delegated agent starts with: the parent's live instruction verbatim, plus
/// its decisions, files and unresolved errors, trimmed until it fits. A child is not given the
/// parent's whole transcript — the budget is the point, and so is the isolation.
pub fn delegation_brief(
    estimator: &TokenEstimator,
    messages: &[Message],
    max_tokens: u64,
) -> Option<String> {
    let instruction = messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map(|m| m.text_body())
        .filter(|text| !text.trim().is_empty())?;
    let mut note = FoldNote::default();
    note.collect(messages, estimator);
    // The head already carries the live instruction word for word, and that is exactly the newest
    // entry of the bucket, so listing it again would spend the budget twice on the same text.
    note.objectives.pop();
    let mut head = format!(
        "[VIKRAM delegation brief]\nInstruction for this delegated task (verbatim): {instruction}\n"
    );
    let mut body = note.sections();
    while estimator.estimate_text(&head) + estimator.estimate_text(&body) > max_tokens {
        if !note.trim_least_important() {
            break;
        }
        body = note.sections();
    }
    head.push_str(&body);
    Some(head)
}

/// The answer a delegated agent gives back, fitted to a token budget the same way: both ends kept,
/// the middle dropped only when the text is genuinely over budget.
pub fn delegation_answer(
    estimator: &TokenEstimator,
    messages: &[Message],
    max_tokens: u64,
) -> Option<String> {
    let text = messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant && !m.text_body().trim().is_empty())
        .map(|m| m.text_body())?;
    Some(fit_to_tokens(estimator, &text, max_tokens))
}

/// Never digest below a useful floor; a two-line summary of a paragraph is not a digest.
const MIN_DIGEST_CEILING: usize = 240;

/// Trim to a token budget by digesting, using the text's own measured chars-per-token ratio rather
/// than a fixed guess, and checking the result back against the estimator.
fn fit_to_tokens(estimator: &TokenEstimator, text: &str, max_tokens: u64) -> String {
    if estimator.estimate_text(text) <= max_tokens {
        return text.to_string();
    }
    let chars = text.chars().count().max(1) as f64;
    let tokens = estimator.estimate_text(text).max(1) as f64;
    let per_token = (chars / tokens).max(1.0);
    let mut ceiling = (per_token * max_tokens as f64) as usize;
    loop {
        let digested = digest_tool_output(text, ceiling);
        if estimator.estimate_text(&digested) <= max_tokens || ceiling <= MIN_DIGEST_CEILING {
            return digested;
        }
        ceiling = ceiling.saturating_mul(9) / 10;
    }
}

#[derive(Default)]
struct FoldNote {
    /// User turns as they arrived: index 0 is the oldest, so the last entry is the live
    /// instruction and the one a correction supersedes sits before it.
    objectives: Vec<String>,
    decisions: Vec<String>,
    completed: Vec<String>,
    pending: Vec<String>,
    files: Vec<String>,
    files_seen: HashSet<String>,
    /// Ordered by last touch from fs.read/write/edit only; bounded in `collect`.
    recent_files: Vec<String>,
    errors: Vec<String>,
    tool_count: usize,
    duplicate_tools: usize,
}

static DECISION_MARKERS: &[&str] = &[
    "we will",
    "i will",
    "decided",
    "decision:",
    "chose",
    "going with",
    "the fix is",
    "plan:",
    "approach:",
];
static PENDING_MARKERS: &[&str] = &[
    "todo",
    "still need",
    "next:",
    "remaining",
    "not yet",
    "pending",
    "later",
    "to do",
];
static ERROR_MARKERS: &[&str] = &[
    "error", "failed", "failure", "panic", "denied", "timeout", "cannot", "unable",
];

impl FoldNote {
    fn collect(&mut self, old: &[Message], estimator: &TokenEstimator) {
        // File provenance (summary list and post-fold re-attachment alike) counts
        // only calls whose result in this span succeeded: a denied read touched
        // nothing, and naming its path as "relevant/touched" would invite a
        // host-side re-read the policy already refused.
        let ok_ids = successful_call_ids(old);
        let mut seen_results: HashSet<String> = HashSet::new();
        for message in old {
            match message.role {
                Role::User => {
                    let text = condense(&message.text_body(), 300);
                    if !text.is_empty() {
                        self.objectives.push(text);
                    }
                }
                Role::Assistant => {
                    for block in &message.blocks {
                        match block {
                            Block::Text { text, .. } => {
                                let lower = text.to_lowercase();
                                let clip = condense(text, 300);
                                if clip.is_empty() {
                                    continue;
                                }
                                if DECISION_MARKERS.iter().any(|m| lower.contains(m)) {
                                    self.decisions.push(clip);
                                } else if PENDING_MARKERS.iter().any(|m| lower.contains(m)) {
                                    self.pending.push(clip);
                                }
                            }
                            Block::ToolCall { call } => {
                                self.tool_count += 1;
                                if ok_ids.contains(&call.id) {
                                    self.remember_files(&call.arguments.to_string());
                                }
                                if ok_ids.contains(&call.id)
                                    && matches!(
                                        call.name.as_str(),
                                        "fs.read" | "fs.write" | "fs.edit"
                                    )
                                    && let Some(path) = fs_file_arg(&call.arguments)
                                {
                                    if let Some(pos) =
                                        self.recent_files.iter().position(|p| p == &path)
                                    {
                                        self.recent_files.remove(pos);
                                    }
                                    self.recent_files.push(path);
                                    if self.recent_files.len() > 64 {
                                        self.recent_files.remove(0);
                                    }
                                }
                            }
                            Block::Reasoning { .. } => {}
                            Block::Image { .. } => {}
                            Block::ToolResult { .. } => {}
                        }
                    }
                }
                Role::Tool => {
                    self.tool_count += 1;
                    for block in &message.blocks {
                        if let Block::ToolResult { content, ok, .. } = block {
                            let key = condense(content, 400);
                            if !key.is_empty() && seen_results.contains(&key) {
                                self.duplicate_tools += 1;
                                continue;
                            }
                            seen_results.insert(key);
                            let lower = content.to_lowercase();
                            if !*ok || ERROR_MARKERS.iter().any(|m| lower.contains(m)) {
                                // Keep the failure whole: an unresolved error is the most
                                // load-bearing thing to survive a fold.
                                self.errors.push(condense(content, 600));
                            } else if estimator.estimate_text(content) > 8 {
                                self.completed.push(condense(content, 200));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Pull path-looking strings out of a tool call's JSON arguments.
    fn remember_files(&mut self, arguments: &str) {
        for token in arguments.split(['"', ',', '{', '}']) {
            let candidate = token.trim().trim_start_matches("=\"").trim();
            if candidate.len() < 3 || candidate.len() > 200 {
                continue;
            }
            let looks_like_path = candidate.starts_with('/')
                || candidate.contains("/src/")
                || candidate.contains("crates/")
                || candidate.contains('.')
                    && candidate
                        .rsplit('.')
                        .next()
                        .is_some_and(|ext| ext.len() <= 5 && !ext.contains(' '));
            if looks_like_path && self.files_seen.insert(candidate.to_string()) {
                self.files.push(candidate.to_string());
            }
        }
    }

    fn render_degraded(&self, folded: usize, kept: usize, through_seq: u64) -> String {
        let mut out = fold_header(folded, kept, through_seq);
        out.push_str(DEGRADED_NOTE);
        out.push_str(&self.sections());
        out
    }

    /// The classified body, without the fold header — shared by the fold and the delegation brief.
    fn sections(&self) -> String {
        let mut out = String::new();
        section_newest_first(&mut out, "Latest instructions", &self.objectives, 3);
        section(&mut out, "Decisions", &self.decisions, 8);
        section(&mut out, "Work completed", &self.completed, 8);
        section(&mut out, "Relevant files", &self.files, 12);
        section(&mut out, "Errors and blocked", &self.errors, 8);
        section(&mut out, "Next steps", &self.pending, 6);
        if self.tool_count > 0 {
            out.push_str(&format!(
                "\n[{} tool calls in the folded span{}]",
                self.tool_count,
                if self.duplicate_tools > 0 {
                    format!(", {0} duplicate results dropped", self.duplicate_tools)
                } else {
                    String::new()
                }
            ));
        }
        out
    }

    /// Drop the least load-bearing sections first, in reverse priority order.
    fn trim_least_important(&mut self) -> bool {
        for bucket in [
            &mut self.completed,
            &mut self.files,
            &mut self.pending,
            &mut self.decisions,
        ] {
            if bucket.len() > 2 {
                bucket.pop();
                return true;
            }
        }
        if self.errors.len() > 1 {
            self.errors.pop();
            return true;
        }
        // Index 0 is the oldest instruction, i.e. the one a later correction has superseded.
        if self.objectives.len() > 1 {
            self.objectives.remove(0);
            return true;
        }
        false
    }
}

/// A section printed newest first. Only the instruction bucket needs it: the newest instruction is
/// the live one, so it has to be the first line under the heading, not the fourth.
fn section_newest_first(out: &mut String, title: &str, items: &[String], cap: usize) {
    if items.is_empty() {
        return;
    }
    out.push_str(&format!("\n### {title}\n"));
    for item in items.iter().rev().take(cap) {
        out.push_str(&format!("- {item}\n"));
    }
    if items.len() > cap {
        out.push_str(&format!(
            "- ({} earlier in the journal)\n",
            items.len() - cap
        ));
    }
}

fn section(out: &mut String, title: &str, items: &[String], cap: usize) {
    if items.is_empty() {
        return;
    }
    out.push_str(&format!("\n### {title}\n"));
    for item in items.iter().take(cap) {
        out.push_str(&format!("- {item}\n"));
    }
    if items.len() > cap {
        out.push_str(&format!("- ({} more in the journal)\n", items.len() - cap));
    }
}

/// Clip on a character boundary and mark that we did.
fn condense(text: &str, limit: usize) -> String {
    let flattened = text
        .replace('\n', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flattened.is_empty() {
        return String::new();
    }
    if flattened.chars().count() <= limit {
        return flattened;
    }
    let mut clipped: String = flattened.chars().take(limit).collect();
    if let Some(space) = clipped.rfind(' ') {
        clipped.truncate(space);
    }
    clipped.push('…');
    clipped
}

/// Rebuild the transcript the runtime should hold from a session's journal records.
///
/// Message rows, tool-call rows and tool-result rows all become messages, and every `Compaction`
/// marker drops the `folded_messages` entries it folded and substitutes its summary. The count is
/// the forget range: replay reaches exactly the transcript the fold was computed from, so removing
/// that many from the front reproduces the agent's live context rather than the raw history.
///
/// Journal seqs are contiguous from 1 and `prune_journal` only ever deletes a prefix, so a
/// first surviving seq above 1 means the covered prefix is gone by design. A marker whose
/// `folded` count exceeds what replayed then applies its summary without draining; with the
/// rows still present it drains exactly as before, and a marker that lines up with neither is
/// still refused.
/// How long each finished turn took, keyed by the index the answer lands at once the journal is
/// projected. A receipt measures a turn, and a restart keeps no stopwatch, so the span the journal
/// recorded between the question and the answer is the only evidence left.
///
/// Compaction rewrites indices — a folded prefix collapses into one summary message — so a journal
/// that has been compacted yields no durations at all. A missing receipt is a smaller fault than a
/// receipt attached to the wrong turn.
///
/// The durations come out of the same pass as the messages, because an index is only as stable as
/// the projection that produced it: a second walk could name a turn it never measured.
pub fn replay_transcript(
    records: impl IntoIterator<Item = (u64, u64, RecordKind, serde_json::Value)>,
) -> (Vec<Message>, BTreeMap<usize, u64>) {
    let records: Vec<_> = records.into_iter().collect();
    let folded = records
        .iter()
        .any(|(_, _, kind, _)| *kind == RecordKind::Compaction);
    let mut messages: Vec<Message> = Vec::new();
    let mut durations: BTreeMap<usize, u64> = BTreeMap::new();
    // Calls the journal says were started. A process can die between the record and the result, and
    // a replay that loses the call loses the fact that anything happened at all.
    let mut unanswered: Vec<vikram_contracts::ToolCallId> = Vec::new();
    // Pruning removes a prefix, never a middle: only the first surviving seq tells the two
    // apart. A corrupt row dropped mid-journal leaves a gap too, but seq 1 still leads, so it
    // cannot masquerade as a prune.
    let mut first_seq: Option<u64> = None;
    let mut prefix_pruned = false;
    // When the question the next answer belongs to was asked.
    let mut opened: Option<u64> = None;
    for (seq, ts_ms, kind, payload) in records {
        if first_seq.is_none() {
            first_seq = Some(seq);
            prefix_pruned = seq > 1;
        }
        if kind == RecordKind::Compaction {
            let Some(raw) = payload.get(COMPACTION_SUMMARY_KEY) else {
                continue;
            };
            let Ok(summary) = serde_json::from_value::<Message>(raw.clone()) else {
                continue;
            };
            let folded = payload
                .get(COMPACTION_FOLDED_KEY)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            if folded == 0 {
                continue;
            }
            if folded > messages.len() {
                // The folded originals should be here. They are only absent when the journal's
                // covered prefix was pruned — the journal starting past seq 1 proves rows were
                // deleted, and only `prune_journal` deletes a prefix, only under a compaction
                // marker. Anything else (a hand-truncated journal, a foreign writer) keeps the
                // full transcript rather than silently trusting a summary.
                if !prefix_pruned {
                    continue;
                }
                if messages.first().is_some_and(is_compaction_summary) {
                    messages.remove(0);
                }
                messages.insert(0, summary);
                continue;
            }
            let _ = seq;
            // `folded` counts body messages only — a prior summary sitting at index 0 is
            // displaced too, so it must be drained with them or one stale message survives.
            let displaced = usize::from(messages.first().is_some_and(is_compaction_summary));
            let drain_to = (folded + displaced).min(messages.len());
            messages.drain(..drain_to);
            messages.insert(0, summary);
            continue;
        }
        let keeps = matches!(
            kind,
            RecordKind::Message | RecordKind::ToolResult | RecordKind::ToolCall
        );
        if !keeps {
            continue;
        }
        if let Some(raw) = payload.get("message")
            && let Ok(message) = serde_json::from_value::<Message>(raw.clone())
        {
            for block in &message.blocks {
                match block {
                    Block::ToolCall { call } => {
                        if !unanswered.contains(&call.id) {
                            unanswered.push(call.id.clone());
                        }
                    }
                    Block::ToolResult { call, .. } => {
                        unanswered.retain(|pending| pending != call);
                    }
                    _ => {}
                }
            }
            match message.role {
                Role::User => opened = Some(ts_ms),
                Role::Assistant => {
                    if let Some(started) = opened.take() {
                        durations.insert(messages.len(), ts_ms.saturating_sub(started));
                    }
                }
                Role::System | Role::Tool => {}
            }
            messages.push(message);
            continue;
        }
        // Operator-issued calls journal a bare ToolResult (no "message" payload) — its "call"
        // field still answers the pending ToolCall, or replay would append an orphan result.
        if kind == RecordKind::ToolResult
            && let Some(call) = payload
                .get("call")
                .and_then(|v| v.as_str())
                .map(vikram_contracts::ToolCallId::new)
        {
            unanswered.retain(|pending| pending != &call);
            continue;
        }
        if kind == RecordKind::ToolCall
            && let Some(call) = payload
                .get("call")
                .and_then(|v| v.as_str())
                .map(vikram_contracts::ToolCallId::new)
            && !unanswered.contains(&call)
        {
            unanswered.push(call);
        }
    }
    for call in unanswered {
        messages.push(Message::tool_result(
            call,
            "the run ended before this call finished",
            false,
        ));
    }
    if folded {
        durations.clear();
    }
    (messages, durations)
}

/// Substitute every recorded preview for the tool-result text its call id currently carries.
///
/// Prune and microcompact passes rewrite the live transcript in place; the journal keeps the
/// text as first journaled, and neither pass is journaled. Replaying after a restart therefore
/// resurrects the pre-digest text unless the frozen decision is applied over it — which is also
/// what makes a re-digest after restart unnecessary: the preview lands byte-identical whether or
/// not the pass that produced it runs again under today's ceiling. Only `content` changes, so
/// call/result pairing is untouched. A store with no decisions returns the messages unchanged.
pub fn apply_frozen_previews(messages: &[Message], spill: &crate::spill::Spill) -> Vec<Message> {
    let frozen: std::collections::HashMap<String, String> = spill
        .decisions()
        .into_iter()
        .map(|decision| (decision.call_id, decision.preview))
        .collect();
    let mut out = messages.to_vec();
    if frozen.is_empty() {
        return out;
    }
    for message in &mut out {
        for block in &mut message.blocks {
            if let Block::ToolResult { call, content, .. } = block
                && let Some(preview) = frozen.get(call.as_str())
            {
                *content = preview.clone();
            }
        }
    }
    out
}

/// [`replay_transcript`] with [`apply_frozen_previews`] over the result, for a resumed session:
/// the transcript a restart rebuilds shows each oversized result exactly as the live session
/// last showed it, even when no compaction pass re-runs on the replayed text.
pub fn replay_transcript_with_spill(
    records: impl IntoIterator<Item = (u64, u64, RecordKind, serde_json::Value)>,
    spill: &crate::spill::Spill,
) -> (Vec<Message>, BTreeMap<usize, u64>) {
    let (messages, durations) = replay_transcript(records);
    (apply_frozen_previews(&messages, spill), durations)
}

pub fn project_from_journal(
    records: impl IntoIterator<Item = (u64, RecordKind, serde_json::Value)>,
) -> Vec<Message> {
    replay_transcript(
        records
            .into_iter()
            .map(|(seq, kind, payload)| (seq, 0, kind, payload)),
    )
    .0
}

/// How long each finished turn in this journal took, keyed by the index of the assistant message
/// it ended with.
#[cfg(test)]
pub fn turn_durations(records: &[vikram_contracts::JournalRecord]) -> BTreeMap<usize, u64> {
    replay_transcript(records.iter().map(|record| {
        (
            record.seq,
            record.ts_ms,
            record.kind,
            record.payload.clone(),
        )
    }))
    .1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_engine::{ContextAnchor, LimitsSource, ModelLimits};
    use vikram_contracts::{JournalRecord, SessionId, ToolCall};

    fn policy() -> CompactionPolicy {
        CompactionPolicy {
            trigger: 0.5,
            target: 0.3,
            keep_recent: 3,
            min_fold: 2,
            ..Default::default()
        }
    }

    fn budget() -> ContextBudget {
        ContextBudget::new(
            ModelLimits {
                context_window: 2_000,
                max_output_tokens: 500,
                safety_margin: 512,
                source: LimitsSource::Assumed,
            },
            100,
            None,
        )
    }

    /// Summary text in exactly the shape `FoldNote::render_degraded` emits, so journalled-marker
    /// fixtures satisfy the tightened `is_compaction_summary` the way a real fold does.
    fn fold_summary(folded: u64, kept: u64, seq: u64, tag: &str) -> String {
        format!(
            "[VIKRAM context summary] {folded} earlier messages folded; the {kept} most recent \
             are verbatim below. Originals are durable in the journal through seq {seq} and can \
             be re-read.\n\n### Latest instructions\n- {tag}\n"
        )
    }

    /// A realistic exchange: an assistant turn that asks for a tool, then the result that answers it.
    fn exchange(content: impl Into<String>, ok: bool) -> Vec<Message> {
        let call = ToolCall::new(
            "file.write",
            serde_json::json!({"path": "crates/vikram-runtime/src/context_engine.rs", "content": "fn estimate() {}"}),
        );
        let id = call.id.clone();
        vec![
            Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call }],
            },
            Message::tool_result(id, content.into(), ok),
        ]
    }

    fn long_transcript() -> Vec<Message> {
        let mut m = vec![Message::user(
            "Build the complete context engine for Vikram: token budgeting, compaction, memory retrieval, checkpoints. Keep the existing CLI and TUI working end to end and add real tests.",
        )];
        m.extend(exchange(
            "error: failed to compile: no method named max_by_key on Option in context_engine.rs line 121".to_string(),
            false,
        ));
        for i in 0..14 {
            m.push(Message::text(
                Role::Assistant,
                format!(
                    "Step {i}: decided we will edit crates/vikram-runtime/src/turn.rs and wire the budget gate before the request goes out"
                ),
                Trust::Model,
            ));
            m.extend(exchange(
                format!("wrote 40 lines to crates/vikram-runtime/src/context_engine.rs, verification result {i} passed cleanly"),
                true,
            ));
        }
        m.push(Message::user("continue and finish the tests"));
        m
    }

    /// `count` completed exchanges whose results are each `chars` long and distinguishable by
    /// their first character (`a`, `b`, ...), so a test can tell which ones a pass cleared.
    fn distinct_results(count: usize, chars: usize) -> Vec<Message> {
        let mut out = Vec::new();
        for index in 0..count {
            let call = ToolCall::new("fs.read", serde_json::json!({ "path": "big.rs" }));
            let id = call.id.clone();
            let letter = char::from(b'a' + u8::try_from(index).expect("fixture fits"));
            out.push(Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call }],
            });
            out.push(Message::tool_result(
                id,
                letter.to_string().repeat(chars),
                true,
            ));
        }
        out
    }

    fn result_contents(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .flat_map(|message| message.blocks.iter())
            .filter_map(|block| match block {
                Block::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    fn tool_result_ids(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .flat_map(|message| message.blocks.iter())
            .filter_map(|block| match block {
                Block::ToolResult { call, .. } => Some(call.to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn trigger_fires_only_past_the_threshold() {
        let e = TokenEstimator::default();
        let b = budget();
        let p = policy();
        let small = vec![
            Message::user("hi"),
            Message::user("again"),
            Message::user("more"),
        ];
        assert!(!should_compact(&e, &small, &b, &p));
        assert!(should_compact(&e, &long_transcript(), &b, &p));
    }

    #[test]
    fn active_context_tokens_with_estimates_agrees_when_cold() {
        let mut e = TokenEstimator::default();
        e.observe(800, 1_200);
        let msgs = long_transcript();
        let estimates: Vec<u64> = msgs.iter().map(|m| e.estimate_message(m)).collect();
        let with = active_context_tokens_with_estimates(&e, &msgs, &estimates, &budget());
        assert_eq!(with, active_context_tokens(&e, &msgs, &budget()));
        assert_eq!(with, estimates.iter().sum::<u64>() + budget().overhead);
    }

    #[test]
    fn active_context_tokens_with_estimates_agrees_when_anchored() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let estimates: Vec<u64> = msgs.iter().map(|m| e.estimate_message(m)).collect();
        let anchored = budget().with_anchor(ContextAnchor {
            input_total: 9_876,
            messages: 5,
            model: "test-model".into(),
        });
        let with = active_context_tokens_with_estimates(&e, &msgs, &estimates, &anchored);
        assert_eq!(with, active_context_tokens(&e, &msgs, &anchored));
        assert_eq!(with, 9_876 + estimates[5..].iter().sum::<u64>());
        // An anchor past the end of the transcript is stale: both paths price it cold.
        let stale = budget().with_anchor(ContextAnchor {
            input_total: 9_876,
            messages: msgs.len() + 1,
            model: "test-model".into(),
        });
        assert_eq!(
            active_context_tokens_with_estimates(&e, &msgs, &estimates, &stale),
            active_context_tokens(&e, &msgs, &stale)
        );
    }

    #[test]
    fn active_context_tokens_with_estimates_falls_back_on_mismatched_estimates() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let estimates: Vec<u64> = msgs.iter().map(|m| e.estimate_message(m)).collect();
        let mut longer = estimates.clone();
        longer.push(9_999);
        let anchored = budget().with_anchor(ContextAnchor {
            input_total: 9_876,
            messages: 5,
            model: "test-model".into(),
        });
        for budget in [budget(), anchored.clone()] {
            let expected = active_context_tokens(&e, &msgs, &budget);
            for mismatched in [&estimates[..estimates.len() - 1], &longer[..], &[][..]] {
                assert_eq!(
                    active_context_tokens_with_estimates(&e, &msgs, mismatched, &budget),
                    expected
                );
            }
        }
    }

    #[test]
    fn should_compact_with_estimates_agrees_with_should_compact() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let estimates: Vec<u64> = msgs.iter().map(|m| e.estimate_message(m)).collect();
        let anchored = budget().with_anchor(ContextAnchor {
            input_total: 9_876,
            messages: 5,
            model: "test-model".into(),
        });
        for budget in [budget(), anchored] {
            assert_eq!(
                should_compact_with_estimates(&e, &msgs, &estimates, &budget, &policy()),
                should_compact(&e, &msgs, &budget, &policy())
            );
            // A slice that does not price this transcript is not trusted.
            assert_eq!(
                should_compact_with_estimates(&e, &msgs, &estimates[..3], &budget, &policy()),
                should_compact(&e, &msgs, &budget, &policy())
            );
        }
        let small = vec![Message::user("hi"), Message::user("again")];
        let small_estimates: Vec<u64> = small.iter().map(|m| e.estimate_message(m)).collect();
        assert!(!should_compact_with_estimates(
            &e,
            &small,
            &small_estimates,
            &budget(),
            &policy()
        ));
    }

    #[test]
    fn should_microcompact_fires_at_half_of_the_usable_window() {
        let e = TokenEstimator::default();
        let b = budget();
        let big = vec![Message::user("x".repeat(10_000))];
        assert!(should_microcompact_with_estimates(
            &e,
            &big,
            &[],
            &b,
            MICROCOMPACT_TRIGGER
        ));

        // Below the mark a session keeps every result it ever received.
        let small = vec![Message::user("hi"), Message::user("again")];
        assert!(!should_microcompact_with_estimates(
            &e,
            &small,
            &[],
            &b,
            MICROCOMPACT_TRIGGER
        ));

        // A window with no usable input is never a trigger: clearing text cannot make room that
        // does not exist, and the rewrite would only break the prompt cache.
        let zero = ContextBudget::new(
            ModelLimits {
                context_window: 100,
                max_output_tokens: 0,
                safety_margin: 100,
                source: LimitsSource::Assumed,
            },
            0,
            None,
        );
        assert_eq!(zero.usable_input(), 0);
        assert!(!should_microcompact_with_estimates(
            &e,
            &big,
            &[],
            &zero,
            MICROCOMPACT_TRIGGER
        ));
    }

    #[test]
    fn microcompact_clears_the_oldest_results_and_keeps_the_newest_verbatim() {
        let messages = distinct_results(12, 1_000);
        let original_contents = result_contents(&messages);
        let (compacted, cleared) = microcompact(&messages, 8).expect("four results to clear");

        assert_eq!(cleared, 4);
        assert_eq!(compacted.len(), messages.len(), "messages are not dropped");
        let contents = result_contents(&compacted);
        assert_eq!(
            &contents[..4],
            &[
                MICROCOMPACT_MARKER.to_owned(),
                MICROCOMPACT_MARKER.to_owned(),
                MICROCOMPACT_MARKER.to_owned(),
                MICROCOMPACT_MARKER.to_owned()
            ]
        );
        assert_eq!(
            &contents[4..],
            &original_contents[4..],
            "the tail the model is working from is untouched"
        );
        assert_eq!(
            tool_result_ids(&compacted),
            tool_result_ids(&messages),
            "every cleared result still pairs with its call"
        );
    }

    #[test]
    fn microcompact_keeps_short_results_and_small_transcripts_whole() {
        // Keeping eight means a ninth long result is the first one worth clearing.
        assert!(microcompact(&distinct_results(8, 1_000), 8).is_none());

        // A result shorter than the floor costs less than the marker would, so it stays.
        assert!(microcompact(&distinct_results(12, 100), 8).is_none());

        // Old short results are not clearing material even when newer long ones exist.
        let mut messages = distinct_results(10, 100);
        messages.extend(distinct_results(10, 1_000));
        let (compacted, cleared) = microcompact(&messages, 8).expect("long results to clear");
        assert_eq!(cleared, 2);
        let contents = result_contents(&compacted);
        assert_eq!(&contents[..10], &result_contents(&messages)[..10]);
        assert_eq!(
            &contents[10..12],
            &[MICROCOMPACT_MARKER, MICROCOMPACT_MARKER]
        );
    }

    #[test]
    fn microcompact_never_reapplies_the_marker() {
        let messages = distinct_results(12, 1_000);
        let (once, _) = microcompact(&messages, 8).expect("first pass clears");
        assert!(
            microcompact(&once, 8).is_none(),
            "a transcript already carrying the marker clears nothing new"
        );
    }

    #[test]
    fn prune_transcript_with_estimates_agrees_with_prune_transcript() {
        let estimator = TokenEstimator::default();
        let budget = budget();
        let ceiling = 120;
        let messages = exchange("y".repeat(30_000), true);
        let estimates: Vec<u64> = messages
            .iter()
            .map(|m| estimator.estimate_message(m))
            .collect();
        assert_eq!(
            prune_transcript_with_estimates(&estimator, &budget, &messages, &estimates, ceiling),
            prune_transcript(&estimator, &budget, &messages, ceiling)
        );
        // A mismatched slice falls back to pricing the messages themselves.
        assert_eq!(
            prune_transcript_with_estimates(&estimator, &budget, &messages, &[], ceiling),
            prune_transcript(&estimator, &budget, &messages, ceiling)
        );
        // Under budget, both decline to prune.
        let small = vec![Message::user("hi"), Message::user("again")];
        let small_estimates: Vec<u64> = small
            .iter()
            .map(|m| estimator.estimate_message(m))
            .collect();
        assert_eq!(
            prune_transcript_with_estimates(&estimator, &budget, &small, &small_estimates, ceiling),
            prune_transcript(&estimator, &budget, &small, ceiling)
        );
    }

    #[test]
    fn a_transcript_with_no_room_at_all_is_not_folded_endlessly() {
        let e = TokenEstimator::default();
        // The prompt and tool schemas alone fill the window, so the transcript has zero budget.
        // No fold can make that request fit, so compaction stays quiet instead of thrashing.
        let b = ContextBudget::new(
            ModelLimits {
                context_window: 2_000,
                max_output_tokens: 2_000,
                safety_margin: 0,
                source: LimitsSource::Config,
            },
            2_000,
            None,
        );
        assert_eq!(b.usable_input(), 0);
        let p = policy();
        let msgs = long_transcript();
        assert!(!should_compact(&e, &msgs, &b, &p));
        // compact() itself still works if a caller asks for it directly.
        let (out, report) = compact(&e, &msgs, &b, &p, 90).unwrap();
        assert!(report.after_tokens < report.before_tokens);
        assert!(pairing_is_consistent(&out));
    }

    #[test]
    fn fold_shrinks_and_keeps_the_tail_verbatim() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let (out, report) = compact(&e, &msgs, &budget(), &policy(), 90).unwrap();
        assert!(report.after_tokens < report.before_tokens);
        assert_eq!(report.kept, 3);
        assert_eq!(out.len(), 4);
        assert!(is_compaction_summary(&out[0]));
        // The live instruction must still be present word for word.
        assert_eq!(
            out.last().unwrap().text_body(),
            "continue and finish the tests"
        );
    }

    #[test]
    fn recent_fs_files_tracks_last_touch_from_successful_fs_calls_only() {
        fn paired(name: &str, path: &str, ok: bool) -> Vec<Message> {
            let call = ToolCall::new(name, serde_json::json!({"path": path}));
            let id = call.id.clone();
            vec![
                Message {
                    role: Role::Assistant,
                    blocks: vec![Block::ToolCall { call }],
                },
                Message::tool_result(id, "done", ok),
            ]
        }
        let mut msgs = Vec::new();
        msgs.extend(paired("fs.read", "a.rs", true));
        msgs.extend(paired("fs.write", "b.rs", true));
        msgs.extend(paired("shell.run", "ignored.sh", true));
        // A denied read never touched the file: its path is not provenance, even
        // though it is the most recent fs call in the span.
        msgs.extend(paired("fs.read", "/home/u/.ssh/id_rsa", false));
        msgs.extend(paired("fs.edit", "a.rs", true));
        msgs.extend(paired("fs.read", "c.rs", true));
        assert_eq!(recent_fs_files(&msgs, 5), vec!["b.rs", "a.rs", "c.rs"]);
        assert_eq!(recent_fs_files(&msgs, 2), vec!["a.rs", "c.rs"]);
        assert!(recent_fs_files(&msgs, 0).is_empty());
        // An unpaired call (no result at all) is not provenance either.
        let unpaired = vec![Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall {
                call: ToolCall::new("fs.read", serde_json::json!({"path": "ghost.rs"})),
            }],
        }];
        assert!(recent_fs_files(&unpaired, 5).is_empty());
    }

    #[test]
    fn a_fold_report_carries_recent_fs_files_from_the_folded_span() {
        let e = TokenEstimator::default();
        let mut msgs = vec![Message::user("build something substantial here now")];
        for name in ["one.rs", "two.rs"] {
            let call = ToolCall::new(
                "fs.read",
                serde_json::json!({"path": name, "content": "not a path arg read"}),
            );
            let id = call.id.clone();
            msgs.push(Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call }],
            });
            msgs.push(Message::tool_result(id, "read ok", true));
            msgs.extend(exchange(
                "done and verified, all checks passed cleanly",
                true,
            ));
        }
        for i in 0..14 {
            msgs.push(Message::text(
                Role::Assistant,
                format!("Step {i}: decided we will do more work on the fold implementation"),
                Trust::Model,
            ));
            msgs.extend(exchange(
                format!("wrote more lines, verification {i} passed"),
                true,
            ));
        }
        msgs.push(Message::user("continue"));
        let (_, report) = compact(&e, &msgs, &budget(), &policy(), 90).expect("fold runs");
        assert_eq!(report.recent_files, vec!["one.rs", "two.rs"], "{report:?}");
    }

    #[test]
    fn summary_preserves_objective_decisions_errors_and_files() {
        let e = TokenEstimator::default();
        let (out, _) = compact(&e, &long_transcript(), &budget(), &policy(), 90).unwrap();
        let text = out[0].text_body();
        assert!(text.contains("Latest instructions"), "{text}");
        assert!(text.contains("Decisions"), "{text}");
        assert!(
            text.contains("failed to compile"),
            "error text must survive: {text}"
        );
        assert!(
            text.contains("crates/vikram-runtime/src/turn.rs"),
            "paths survive: {text}"
        );
        assert!(
            text.contains("through seq 90"),
            "originals stay addressable: {text}"
        );
    }

    /// The folded note is what a resumed agent believes. A correction is by construction the
    /// *newest* user turn, so keeping the three oldest instructions and dropping it is how a fold
    /// ends up confidently continuing a plan the operator abandoned.
    #[test]
    fn a_fold_keeps_the_newest_instructions_and_drops_the_superseded_ones() {
        let e = TokenEstimator::default();
        let mut msgs = vec![Message::user(
            "Build the complete context engine for Vikram: token budgeting, compaction, memory \
             retrieval, checkpoints.",
        )];
        msgs.extend(exchange(
            "error: failed to compile: no method named max_by_key on Option in context_engine.rs"
                .to_string(),
            false,
        ));
        for i in 0..5 {
            msgs.push(Message::text(
                Role::Assistant,
                format!(
                    "Step {i}: decided we will edit crates/vikram-runtime/src/turn.rs and wire the \
                     budget gate before the request goes out"
                ),
                Trust::Model,
            ));
            msgs.extend(exchange(
                format!("wrote 40 lines to context_engine.rs, verification result {i} passed"),
                true,
            ));
        }
        msgs.push(Message::user(
            "next, wire the TUI viewer for the folded transcript",
        ));
        msgs.extend(exchange("wrote the viewer", true));
        msgs.push(Message::user("stop with the TUI viewer for now"));
        msgs.push(Message::user(
            "no: abandon the TUI viewer entirely and fix the compaction fold instead",
        ));
        msgs.extend(exchange("rewrote the fold", true));
        msgs.push(Message::text(
            Role::Assistant,
            "the fold is rewritten and the tests pass",
            Trust::Model,
        ));

        // The three most recent messages are kept verbatim, so every instruction above is folded.
        let (out, _) = compact(&e, &msgs, &budget(), &policy(), 90).expect("the fold runs");
        let text = out[0].text_body();

        assert!(text.contains("### Latest instructions"), "{text}");
        assert!(
            text.contains("abandon the TUI viewer"),
            "the newest correction must survive the fold: {text}"
        );
        assert!(
            text.find("abandon the TUI viewer") < text.find("stop with the TUI viewer"),
            "the most recent instruction is listed first: {text}"
        );
        assert!(
            !text.contains("Build the complete context engine"),
            "the superseded opening objective is what the journal is for: {text}"
        );
        assert!(text.contains("earlier in the journal"), "{text}");
    }

    /// Shrinking the note to the ceiling sheds the oldest instruction, so the live one is the last
    /// thing to go.
    #[test]
    fn trimming_the_note_sheds_the_oldest_instruction_first() {
        let mut note = FoldNote {
            objectives: vec![
                "old plan".to_owned(),
                "a correction".to_owned(),
                "the latest steer".to_owned(),
            ],
            ..Default::default()
        };

        assert!(note.trim_least_important());

        assert_eq!(note.objectives, vec!["a correction", "the latest steer"]);
        let text = note.sections();
        assert!(text.contains("### Latest instructions"), "{text}");
        assert!(
            text.find("the latest steer") < text.find("a correction"),
            "printed newest first: {text}"
        );
    }

    #[test]
    fn compaction_is_not_stacked_on_itself() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let (once, first) = compact(&e, &msgs, &budget(), &policy(), 50).unwrap();
        let mut twice_input = once.clone();
        for i in 0..6 {
            twice_input.push(Message::user(format!(
                "further instruction {i} with enough words to matter for the count"
            )));
        }
        let (twice, second) = compact(&e, &twice_input, &budget(), &policy(), 80).unwrap();
        assert_eq!(twice.iter().filter(|m| is_compaction_summary(m)).count(), 1);
        assert!(second.through_seq > first.through_seq);
        assert!(twice[0].text_body().contains("through seq 80"));
    }

    #[test]
    fn only_a_real_fold_summary_counts_as_a_marker() {
        // A system message that merely opens with the header is content, not a fold.
        let quoted = Message::text(
            Role::System,
            "[VIKRAM context summary] pasted into a report by the postbox",
            Trust::Host,
        );
        assert!(!is_compaction_summary(&quoted));
        // Even the canonical header sentence is a quote from the wrong role or trust.
        let canonical = fold_summary(3, 0, 3, "quoted transcript");
        assert!(!is_compaction_summary(&Message::user(canonical.clone())));
        let external = Message {
            role: Role::System,
            blocks: vec![Block::Text {
                text: canonical,
                trust: Trust::External,
            }],
        };
        assert!(!is_compaction_summary(&external));
        // The shape the fold actually writes still counts.
        assert!(is_compaction_summary(&Message::text(
            Role::System,
            fold_summary(3, 0, 3, "real"),
            Trust::Host
        )));
    }

    #[test]
    fn refuses_to_fold_a_transcript_too_short_to_bother_with() {
        let e = TokenEstimator::default();
        let msgs: Vec<Message> = (0..4).map(|i| Message::user(format!("m{i}"))).collect();
        assert!(compact(&e, &msgs, &budget(), &policy(), 10).is_none());
    }

    #[tokio::test]
    async fn a_supplied_summarizer_writes_the_fold() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let seen = std::sync::Mutex::new(None::<SummaryRequest>);
        let outcome = compact_with_summarizer(&e, &msgs, &budget(), &policy(), 90, |request| {
            *seen.lock().unwrap() = Some(request);
            std::future::ready(Ok::<String, String>(
                "### Decisions\n- keep the store as the source of truth so the TUI and the daemon agree"
                    .to_owned(),
            ))
        })
        .await
        .expect("the transcript folds");
        assert_eq!(outcome.source, FoldSource::Model);
        assert!(outcome.fallback_reason.is_none(), "{outcome:?}");
        let text = outcome.messages[0].text_body();
        assert!(
            text.contains("keep the store as the source of truth"),
            "the model's text is what lands: {text}"
        );
        assert!(
            !text.contains("### Latest instructions"),
            "the keyword fold did not run: {text}"
        );
        assert!(
            is_compaction_summary(&outcome.messages[0]),
            "the marker shape stays ours so replay recognises it: {text}"
        );
        assert!(text.contains("through seq 90"), "{text}");
        assert!(pairing_is_consistent(&outcome.messages));
        assert_eq!(
            outcome.messages.last().unwrap().text_body(),
            "continue and finish the tests",
            "the tail is still verbatim"
        );

        let request = seen
            .lock()
            .unwrap()
            .take()
            .expect("the summarizer was called");
        assert!(
            request
                .transcript
                .contains("Build the complete context engine"),
            "the summarizer reads the pre-fold span: {}",
            request.transcript
        );
        assert!(
            !request.transcript.contains("continue and finish the tests"),
            "the kept tail is not part of the span being folded"
        );
        assert_eq!(request.max_tokens, summary_ceiling(&budget()));
        assert!(
            request
                .prompt()
                .contains("Keep: the latest instruction from the operator"),
            "the retention instruction travels with the transcript"
        );
    }

    #[tokio::test]
    async fn an_empty_model_summary_falls_back_to_the_keyword_fold() {
        let e = TokenEstimator::default();
        let outcome =
            compact_with_summarizer(&e, &long_transcript(), &budget(), &policy(), 90, |_| {
                std::future::ready(Ok::<String, String>("   \n".to_owned()))
            })
            .await
            .expect("the fallback still folds");
        assert_eq!(outcome.source, FoldSource::Deterministic);
        assert!(
            outcome
                .fallback_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("empty")),
            "{outcome:?}"
        );
        let text = outcome.messages[0].text_body();
        assert!(text.contains("### Latest instructions"), "{text}");
        assert!(is_compaction_summary(&outcome.messages[0]), "{text}");
        assert!(pairing_is_consistent(&outcome.messages));
    }

    #[tokio::test]
    async fn a_failed_summarizer_falls_back_and_says_why() {
        let e = TokenEstimator::default();
        let outcome =
            compact_with_summarizer(&e, &long_transcript(), &budget(), &policy(), 90, |_| {
                std::future::ready(Err::<String, String>("provider returned 503".to_owned()))
            })
            .await
            .expect("a provider error still folds");
        assert_eq!(outcome.source, FoldSource::Deterministic);
        assert!(
            outcome
                .fallback_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("provider returned 503")),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn an_oversized_model_summary_is_refused_not_truncated() {
        let e = TokenEstimator::default();
        let ceiling = summary_ceiling(&budget());
        let outcome =
            compact_with_summarizer(&e, &long_transcript(), &budget(), &policy(), 90, |_| {
                std::future::ready(Ok::<String, String>("x".repeat(20_000)))
            })
            .await
            .expect("the fallback still folds");
        assert_eq!(outcome.source, FoldSource::Deterministic);
        assert!(
            outcome
                .fallback_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("ceiling")),
            "{outcome:?}"
        );
        assert!(
            outcome.report.summary_tokens <= ceiling,
            "the fold that ran respects the budget: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_model_summary_stays_inside_the_budget() {
        let e = TokenEstimator::default();
        let ceiling = summary_ceiling(&budget());
        let outcome =
            compact_with_summarizer(&e, &long_transcript(), &budget(), &policy(), 90, |_| {
                std::future::ready(Ok::<String, String>(
                    "### Next steps\n- run the narrowest check that proves the change".to_owned(),
                ))
            })
            .await
            .expect("the transcript folds");
        assert_eq!(outcome.source, FoldSource::Model);
        assert!(outcome.report.summary_tokens <= ceiling, "{outcome:?}");
        assert!(outcome.report.after_tokens < outcome.report.before_tokens);
        assert!(pairing_is_consistent(&outcome.messages));
        assert!(
            !outcome.messages[0].text_body().contains("SUMMARY DEGRADED"),
            "a model-written fold is not degraded: {:?}",
            outcome.messages[0].text_body()
        );
    }

    #[test]
    fn the_deterministic_path_is_labelled_too() {
        let e = TokenEstimator::default();
        let outcome = compact_deterministic(&e, &long_transcript(), &budget(), &policy(), 90)
            .expect("the transcript folds");
        assert_eq!(outcome.source, FoldSource::Deterministic);
        assert_eq!(outcome.source.as_str(), "deterministic");
        assert_eq!(FoldSource::Model.as_str(), "model");
        assert!(outcome.fallback_reason.is_none());
        assert!(outcome.messages[0].text_body().contains("### Decisions"));
    }

    #[test]
    fn digest_keeps_head_and_tail_and_says_what_was_dropped() {
        let big = format!("START {}\nMIDDLE\n{}", "x".repeat(4000), "END OF OUTPUT");
        let out = digest_tool_output(&big, 200);
        let first = out.lines().next().unwrap_or_default();
        assert!(
            first.starts_with("[output cut:") && first.contains("characters to hold context"),
            "the cut is the first line, before any surviving text: {out}"
        );
        assert!(first.contains("not in this transcript"));
        assert!(out.contains("START"));
        assert!(out.ends_with("END OF OUTPUT"));
        assert!(out.contains("elided"));
        assert!(out.chars().count() < big.chars().count());
        // Small output is returned untouched: no digest marker, no lost characters.
        assert_eq!(digest_tool_output("short", 200), "short");
    }

    #[test]
    fn a_spooled_digest_names_the_handle_on_its_first_line() {
        let big = format!("START {}\nMIDDLE\n{}", "x".repeat(4000), "END OF OUTPUT");
        let out = digest_spooled_output(&big, 400, "call-7");
        let first = out.lines().next().unwrap_or_default();
        assert!(
            first.starts_with("[output cut:") && first.contains("output.read(id=\"call-7\""),
            "the continuation is the first line and names the spool handle: {out}"
        );
        assert!(
            first.contains("offset=") && first.contains("limit="),
            "the continuation names how to page the omitted span: {out}"
        );
        assert!(
            out.chars().count() <= 400,
            "the notice stays inside the ceiling: {}",
            out.chars().count()
        );
    }

    #[test]
    fn duplicate_tool_results_are_counted_not_transcribed() {
        let e = TokenEstimator::default();
        let mut msgs = vec![Message::user("do the thing repeatedly")];
        for _ in 0..8 {
            msgs.extend(exchange("identical output every time".to_string(), true));
        }
        for i in 0..3 {
            msgs.push(Message::user(format!("tail {i}")));
        }
        let (out, _) = compact(&e, &msgs, &budget(), &policy(), 40).unwrap();
        assert!(out[0].text_body().contains("duplicate results dropped"));
    }

    #[test]
    fn a_journalled_call_that_never_got_a_result_comes_back_answered() {
        use serde_json::json;
        let call = vikram_contracts::ToolCallId::new("call-crashed");
        let out = project_from_journal(vec![
            (
                1,
                RecordKind::Message,
                json!({"message": Message::user("write the file")}),
            ),
            (
                2,
                RecordKind::ToolCall,
                json!({"call": call.as_str(), "name": "fs.write", "arguments": {}}),
            ),
        ]);
        let answered: Vec<String> = out
            .iter()
            .filter(|m| matches!(m.role, Role::Tool))
            .map(|m| m.text_body())
            .collect();
        assert_eq!(
            answered.len(),
            1,
            "a call the runtime started but never finished must not vanish: {out:?}"
        );
        assert!(
            answered[0].contains("run ended"),
            "and it says why: {}",
            answered[0]
        );
    }

    #[test]
    fn a_call_that_was_answered_is_not_answered_twice() {
        use serde_json::json;
        let call = vikram_contracts::ToolCallId::new("call-finished");
        let out = project_from_journal(vec![
            (
                1,
                RecordKind::ToolCall,
                json!({"call": call.as_str(), "name": "fs.write", "arguments": {}}),
            ),
            (
                2,
                RecordKind::ToolResult,
                json!({"message": Message::tool_result(call.clone(), "written".to_string(), true)}),
            ),
        ]);
        assert_eq!(
            out.len(),
            1,
            "the completed call keeps exactly its own result: {out:?}"
        );
        assert_eq!(out[0].text_body(), "written");
    }

    #[test]
    fn projection_restores_tool_history_and_honors_compaction_markers() {
        use serde_json::json;
        let summary = Message::text(
            Role::System,
            fold_summary(3, 0, 3, "tool history"),
            Trust::Host,
        );
        let records = vec![
            (
                1,
                RecordKind::Message,
                json!({"message": Message::user("first")}),
            ),
            (
                2,
                RecordKind::Message,
                json!({"message": Message::user("second")}),
            ),
            (
                3,
                RecordKind::ToolResult,
                json!({"message": Message::tool_result(
                vikram_contracts::ToolCallId::generate(), "tool said this".to_string(), true)}),
            ),
            (
                4,
                RecordKind::Compaction,
                json!({
                COMPACTION_SUMMARY_KEY: summary,
                COMPACTION_THROUGH_KEY: 3,
                COMPACTION_FOLDED_KEY: 3}),
            ),
            (
                5,
                RecordKind::Message,
                json!({"message": Message::user("after")}),
            ),
        ];
        let out = project_from_journal(records);
        // The three folded entries are replaced by the summary; the tail survives.
        assert_eq!(out.len(), 2);
        assert!(is_compaction_summary(&out[0]));
        assert_eq!(out[1].text_body(), "after");

        let no_compaction = project_from_journal(vec![
            (
                1,
                RecordKind::Message,
                json!({"message": Message::user("u")}),
            ),
            (
                2,
                RecordKind::ToolResult,
                json!({"message": Message::tool_result(
                vikram_contracts::ToolCallId::generate(), "r".to_string(), true)}),
            ),
        ]);
        assert_eq!(no_compaction.len(), 2);
    }

    #[test]
    fn projection_keeps_the_messages_a_second_fold_did_not_touch() {
        use serde_json::json;
        let first = Message::text(
            Role::System,
            fold_summary(2, 0, 3, "first fold"),
            Trust::Host,
        );
        let second = Message::text(
            Role::System,
            fold_summary(2, 0, 5, "second fold"),
            Trust::Host,
        );
        let records = vec![
            (
                1,
                RecordKind::Message,
                json!({"message": Message::user("a")}),
            ),
            (
                2,
                RecordKind::Message,
                json!({"message": Message::user("b")}),
            ),
            (
                3,
                RecordKind::Compaction,
                json!({
                COMPACTION_SUMMARY_KEY: first, COMPACTION_FOLDED_KEY: 2}),
            ),
            (
                4,
                RecordKind::Message,
                json!({"message": Message::user("c")}),
            ),
            // The second fold covered its own summary plus "c", and kept nothing.
            (
                5,
                RecordKind::Compaction,
                json!({
                COMPACTION_SUMMARY_KEY: second, COMPACTION_FOLDED_KEY: 2}),
            ),
            (
                6,
                RecordKind::Message,
                json!({"message": Message::user("d")}),
            ),
        ];
        let out = project_from_journal(records);
        assert_eq!(out.len(), 2);
        assert!(out[0].text_body().contains("second fold"));
        assert_eq!(out[1].text_body(), "d");
    }

    #[test]
    fn projection_refuses_a_marker_that_does_not_line_up() {
        use serde_json::json;
        let summary = Message::text(
            Role::System,
            "[VIKRAM context summary] bogus range",
            Trust::Host,
        );
        let records = vec![
            (
                1,
                RecordKind::Message,
                json!({"message": Message::user("a")}),
            ),
            // Claims to have folded five messages when only one was ever replayed.
            (
                2,
                RecordKind::Compaction,
                json!({
                COMPACTION_SUMMARY_KEY: summary, COMPACTION_FOLDED_KEY: 5}),
            ),
        ];
        let out = project_from_journal(records);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text_body(), "a");
    }

    #[test]
    fn projection_survives_a_garbage_payload_without_losing_the_rest() {
        use serde_json::json;
        let out = project_from_journal(vec![
            (
                1,
                RecordKind::Message,
                json!({"message": Message::user("good")}),
            ),
            (2, RecordKind::Message, json!({"nope": 1})),
            (3, RecordKind::Compaction, json!({"unrelated": true})),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text_body(), "good");
    }

    #[test]
    fn projection_applies_a_marker_whose_folded_prefix_was_pruned() {
        use serde_json::json;
        let summary = Message::text(
            Role::System,
            fold_summary(3, 0, 4, "pruned fold"),
            Trust::Host,
        );
        // The journal begins at the marker: seqs 1-4 were deleted under
        // `session_compaction.prunable_through_seq = 4`, so the folded originals
        // are gone by design and the summary is the whole prefix.
        let out = project_from_journal(vec![
            (
                5,
                RecordKind::Compaction,
                json!({
                COMPACTION_SUMMARY_KEY: summary,
                COMPACTION_THROUGH_KEY: 4,
                COMPACTION_FOLDED_KEY: 3}),
            ),
            (
                6,
                RecordKind::Message,
                json!({"message": Message::user("after")}),
            ),
        ]);
        assert_eq!(out.len(), 2);
        assert!(is_compaction_summary(&out[0]));
        assert!(out[0].text_body().contains("pruned fold"));
        assert_eq!(out[1].text_body(), "after");
    }

    #[test]
    fn a_mid_journal_gap_is_not_a_prune() {
        use serde_json::json;
        let summary = Message::text(
            Role::System,
            "[VIKRAM context summary] bogus range",
            Trust::Host,
        );
        // Seq 2 is missing but seq 1 leads: a dropped corrupt row, not a pruned
        // prefix. A marker that cannot line up must still be refused.
        let out = project_from_journal(vec![
            (
                1,
                RecordKind::Message,
                json!({"message": Message::user("a")}),
            ),
            (
                3,
                RecordKind::Message,
                json!({"message": Message::user("b")}),
            ),
            (
                4,
                RecordKind::Compaction,
                json!({
                COMPACTION_SUMMARY_KEY: summary, COMPACTION_FOLDED_KEY: 5}),
            ),
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].text_body(), "a");
        assert_eq!(out[1].text_body(), "b");
    }

    #[test]
    fn projection_after_a_prune_still_drains_a_later_marker_normally() {
        use serde_json::json;
        let first = Message::text(
            Role::System,
            fold_summary(3, 0, 4, "first fold"),
            Trust::Host,
        );
        let second = Message::text(
            Role::System,
            fold_summary(2, 0, 7, "second fold"),
            Trust::Host,
        );
        // Seqs 1-4 pruned under the first marker; the second fold's originals
        // (seqs 6-7) survived, so its marker drains them exactly as before.
        let out = project_from_journal(vec![
            (
                5,
                RecordKind::Compaction,
                json!({
                COMPACTION_SUMMARY_KEY: first,
                COMPACTION_THROUGH_KEY: 4,
                COMPACTION_FOLDED_KEY: 3}),
            ),
            (
                6,
                RecordKind::Message,
                json!({"message": Message::user("c")}),
            ),
            (
                7,
                RecordKind::Message,
                json!({"message": Message::user("d")}),
            ),
            (
                8,
                RecordKind::Compaction,
                json!({
                COMPACTION_SUMMARY_KEY: second,
                COMPACTION_THROUGH_KEY: 7,
                COMPACTION_FOLDED_KEY: 2}),
            ),
            (
                9,
                RecordKind::Message,
                json!({"message": Message::user("e")}),
            ),
        ]);
        assert_eq!(out.len(), 2);
        assert!(out[0].text_body().contains("second fold"));
        assert!(!out[0].text_body().contains("first fold"));
        assert_eq!(out[1].text_body(), "e");
    }

    #[test]
    fn a_pruned_journal_replays_to_the_same_folded_transcript() {
        use serde_json::json;
        use vikram_contracts::{JournalSink, NewRecord};
        use vikram_store::Store;

        let store = Store::open_in_memory().unwrap();
        let session = store
            .create_session("folded", std::path::Path::new("/work"), None, 1)
            .unwrap();
        let journal = store.journal();
        for (i, text) in ["a", "b", "c"].iter().enumerate() {
            journal
                .append(
                    &NewRecord::new(
                        session.id.clone(),
                        RecordKind::Message,
                        json!({"message": Message::user(*text)}),
                    )
                    .at(100 + i as u64),
                )
                .unwrap();
        }
        let summary = Message::text(Role::System, fold_summary(3, 0, 3, "e2e fold"), Trust::Host);
        journal
            .append(
                &NewRecord::new(
                    session.id.clone(),
                    RecordKind::Compaction,
                    json!({
                    COMPACTION_SUMMARY_KEY: summary,
                    COMPACTION_THROUGH_KEY: 3,
                    COMPACTION_FOLDED_KEY: 3}),
                )
                .at(200),
            )
            .unwrap();
        journal
            .append(
                &NewRecord::new(
                    session.id.clone(),
                    RecordKind::Message,
                    json!({"message": Message::user("after")}),
                )
                .at(300),
            )
            .unwrap();
        store.note_session_compaction(&session.id, 3).unwrap();

        let project = |records: Vec<vikram_contracts::JournalRecord>| {
            project_from_journal(
                records
                    .into_iter()
                    .map(|record| (record.seq, record.kind, record.payload)),
            )
        };
        let before = project(store.replay_messages(&session.id).unwrap());
        assert_eq!(before.len(), 2);

        store.prune_journal(1_000_000, 1).unwrap();
        let records = store.replay_messages(&session.id).unwrap();
        assert_eq!(
            records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![4, 5],
            "the covered prefix is gone; the marker and the tail remain"
        );
        let after = project(records);
        assert_eq!(after.len(), 2);
        assert!(is_compaction_summary(&after[0]));
        assert!(after[0].text_body().contains("e2e fold"));
        assert_eq!(after[1].text_body(), "after");
        assert_eq!(
            after[0].text_body(),
            before[0].text_body(),
            "pruning must not change what replay reconstructs"
        );
    }

    #[test]
    fn summary_shrinks_to_fit_a_tiny_budget() {
        let e = TokenEstimator::default();
        let mut msgs = long_transcript();
        for i in 0..30 {
            msgs.push(Message::text(
                Role::Assistant,
                format!("decided approach {i}: rewrite the whole planner module"),
                Trust::Model,
            ));
        }
        let (out, report) = compact(&e, &msgs, &budget(), &policy(), 200).unwrap();
        assert!(
            report.summary_tokens <= summary_ceiling(&budget()),
            "the fold trims its own sections to the ceiling: {}",
            report.summary_tokens
        );
        assert!(report.after_tokens < report.before_tokens);
        assert!(out[0].text_body().len() < 3_000);
    }

    #[test]
    fn tool_call_blocks_are_counted_toward_the_fold() {
        let call = ToolCall::new(
            "file.write",
            serde_json::json!({"path": "crates/x/src/y.rs", "content": "fn main() {}"}),
        );
        let m = Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call }],
        };
        let e = TokenEstimator::default();
        assert!(e.estimate_message(&m) > 10);
    }

    /// A transcript where the naive tail boundary lands between a tool call and its result.
    fn paired_transcript() -> Vec<Message> {
        let mut m = Vec::new();
        m.push(Message::user(
            "read the runtime and tell me what you find about sessions",
        ));
        for i in 0..10 {
            let call = ToolCall::new(
                "file.read",
                serde_json::json!({"path": format!("crates/vikram-runtime/src/session_{i}.rs")}),
            );
            let id = call.id.clone();
            m.push(Message {
                role: Role::Assistant,
                blocks: vec![Block::ToolCall { call }],
            });
            m.push(Message::tool_result(
                id,
                format!("contents of session_{i}.rs: a struct with {} fields and a mutex each, result body number {i}", i * 7),
                true,
            ));
        }
        // Two more messages so keep_recent=3 would cut exactly between a call and its result.
        let call = ToolCall::new(
            "bash.run",
            serde_json::json!({"command": "cargo test --workspace"}),
        );
        let id = call.id.clone();
        m.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call }],
        });
        m.push(Message::tool_result(
            id,
            "test result: ok. 407 passed".to_string(),
            true,
        ));
        m.push(Message::user("now summarise and continue"));
        m
    }

    #[test]
    fn fold_never_orphans_a_tool_result_from_its_call() {
        let e = TokenEstimator::default();
        let msgs = paired_transcript();
        let snap_policy = CompactionPolicy {
            keep_recent: 2,
            ..policy()
        };
        // Sanity: the naive cut really would land between a call and its result.
        let naive = msgs.len() - snap_policy.keep_recent;
        assert!(leads_with_tool_result(&msgs[naive]));
        let (out, _) = compact(&e, &msgs, &budget(), &snap_policy, 40).expect("fold");
        assert!(
            !leads_with_tool_result(&out[1]),
            "the tail must start at a safe boundary"
        );
        assert!(
            pairing_is_consistent(&out),
            "compacted transcript would be rejected by a provider"
        );
    }

    #[test]
    fn a_fold_that_frees_nothing_is_refused() {
        let e = TokenEstimator::default();
        // One huge message plus a short tail: folding the single message saves nothing meaningful
        // once the summary itself is written, so it must be refused rather than repeated forever.
        let msgs = vec![
            Message::user("x".repeat(50)),
            Message::user("y".repeat(50)),
            Message::user("z".repeat(5_000)),
            Message::user("tail one"),
            Message::user("tail two"),
            Message::user("tail three"),
        ];
        let result = compact(&e, &msgs, &budget(), &policy(), 10);
        assert!(result.is_none() || pairing_is_consistent(&result.as_ref().unwrap().0));
    }

    #[test]
    fn consistency_checker_catches_a_hand_broken_transcript() {
        use serde_json::json;
        let call = ToolCall::new("bash.run", json!({"command": "ls"}));
        let id = call.id.clone();
        let orphan = Message::tool_result(id, "output".to_string(), true);
        assert!(!pairing_is_consistent(&[orphan]));
        let with_call = Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall {
                call: ToolCall::new("bash.run", json!({"command": "ls"})),
            }],
        };
        let id2 = match &with_call.blocks[0] {
            Block::ToolCall { call } => call.id.clone(),
            _ => unreachable!(),
        };
        let answered = Message::tool_result(id2, "output".to_string(), true);
        assert!(pairing_is_consistent(&[with_call, answered]));
    }

    #[test]
    fn a_digest_never_grows_past_its_ceiling() {
        // The marker is charged to the ceiling. A digest that overshoots is still oversized, so
        // pruning would choose it again and never finish.
        let content = "x".repeat(40_000);
        for ceiling in [64usize, 200, 6_000] {
            let digested = digest_tool_output(&content, ceiling);
            assert!(
                digested.chars().count() <= ceiling,
                "ceiling {ceiling} produced {} chars",
                digested.chars().count()
            );
            assert!(digested.chars().count() < content.len());
        }
    }

    #[test]
    fn pruning_one_oversized_result_terminates() {
        // The regression this guards: a single huge tool result that the digest could not shrink
        // was chosen again on every pass, spinning a worker thread forever before the request
        // ever reached the provider.
        let estimator = TokenEstimator::default();
        let budget = budget();
        let ceiling = 120;
        let messages = exchange("y".repeat(30_000), true);

        let started = std::time::Instant::now();
        let (pruned, replaced) = prune_transcript(&estimator, &budget, &messages, ceiling)
            .expect("an oversized result is pruned");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(replaced, 1);
        assert_eq!(pruned.len(), messages.len());
        let content = match &pruned[1].blocks[0] {
            Block::ToolResult { content, .. } => content.clone(),
            other => panic!("unexpected block: {other:?}"),
        };
        assert!(content.chars().count() <= ceiling);
        assert!(content.contains("elided"));
    }

    #[test]
    fn a_frozen_preview_survives_re_digestion_at_a_different_ceiling() {
        let home = tempfile::tempdir().unwrap();
        let session_id = SessionId::generate();
        let spill = crate::spill::Spill::for_session(home.path(), &session_id);
        let estimator = TokenEstimator::default();
        let budget = budget();
        let original = format!(
            "HEAD{}\nMIDDLE-SECRET\n{}TAIL",
            "x".repeat(15_000),
            "y".repeat(15_000)
        );
        let messages = exchange(original.clone(), true);
        let call_id = match &messages[1].blocks[0] {
            Block::ToolResult { call, .. } => call.clone(),
            other => panic!("unexpected block: {other:?}"),
        };

        let (first, _) = prune_transcript_with_spill(&estimator, &budget, &messages, 6_000, &spill)
            .expect("the oversized result is pruned");
        let first_content = result_contents(&first)[0].clone();
        assert!(
            first_content.chars().count() <= 6_000,
            "{first_content:.80}…"
        );
        let decision = spill
            .decision_for(call_id.as_str())
            .expect("the first digest is frozen");
        assert_eq!(decision.preview, first_content);
        assert_eq!(decision.ceiling_applied, Some(6_000));

        // Re-digesting the original text at a tenth of the ceiling reuses the frozen preview
        // instead of cutting at the new ceiling.
        let (second, _) = prune_transcript_with_spill(&estimator, &budget, &messages, 600, &spill)
            .expect("the frozen preview stands in for the full text");
        assert_eq!(result_contents(&second)[0], first_content);
        assert!(pairing_is_consistent(&second));

        // Without the store the same pass really does cut smaller — the ceiling, not luck, is
        // what the frozen decision overrides.
        let (plain, _) = prune_transcript(&estimator, &budget, &messages, 600)
            .expect("the unfrozen pass digests at its own ceiling");
        assert_ne!(result_contents(&plain)[0], first_content);
        assert!(result_contents(&plain)[0].chars().count() <= 600);
    }

    #[test]
    fn replay_after_restart_reuses_the_frozen_preview() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let session_id = SessionId::generate();
        let spill = crate::spill::Spill::for_session(home.path(), &session_id);
        let estimator = TokenEstimator::default();
        let budget = budget();
        let original = format!(
            "HEAD{}\nMIDDLE-SECRET\n{}TAIL",
            "x".repeat(15_000),
            "y".repeat(15_000)
        );
        let messages = exchange(original.clone(), true);
        let (live, _) = prune_transcript_with_spill(&estimator, &budget, &messages, 6_000, &spill)
            .expect("the live pass digests and freezes");
        let live_content = result_contents(&live)[0].clone();

        // The journal holds the messages as first journaled: the full text, not the digest a
        // later prune pass substituted in the live transcript.
        let records: Vec<(u64, u64, RecordKind, serde_json::Value)> = messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                (
                    index as u64 + 1,
                    1_000,
                    RecordKind::Message,
                    json!({"message": message}),
                )
            })
            .collect();
        let (plain, _) = replay_transcript(records.clone());
        assert_eq!(
            result_contents(&plain)[0],
            original,
            "plain replay resurrects the pre-digest text"
        );

        // A fresh store over the same directory is the restart: replay through it lands on the
        // live preview byte for byte, with no prune pass re-run.
        let restarted = crate::spill::Spill::for_session(home.path(), &session_id);
        let (replayed, _) = replay_transcript_with_spill(records, &restarted);
        assert_eq!(result_contents(&replayed)[0], live_content);
        assert_eq!(result_contents(&replayed), result_contents(&live));
        assert!(pairing_is_consistent(&replayed));
    }

    #[test]
    fn microcompact_with_spill_freezes_the_marker_and_exempts_frozen_previews() {
        let home = tempfile::tempdir().unwrap();
        let session_id = SessionId::generate();
        let spill = crate::spill::Spill::for_session(home.path(), &session_id);
        let messages = distinct_results(12, 1_000);
        let ids = tool_result_ids(&messages);
        let originals = result_contents(&messages);

        let (compacted, cleared) =
            microcompact_with_spill(&messages, 8, &spill).expect("four results clear");
        assert_eq!(cleared, 4);
        let contents = result_contents(&compacted);
        assert_eq!(
            &contents[..4],
            vec![MICROCOMPACT_MARKER.to_owned(); 4].as_slice()
        );
        assert_eq!(&contents[4..], &originals[4..]);
        for id in &ids[..4] {
            let decision = spill
                .decision_for(id)
                .expect("each cleared result freezes its marker");
            assert_eq!(decision.preview, MICROCOMPACT_MARKER);
        }
        for id in &ids[4..] {
            assert!(
                spill.decision_for(id).is_none(),
                "kept results were never digested, so nothing froze for {id}"
            );
        }

        // After a restart the same pass over the journaled originals writes the marker to the
        // same four results, from the frozen decisions rather than a fresh count.
        let restarted = crate::spill::Spill::for_session(home.path(), &session_id);
        let (again, cleared) = microcompact_with_spill(&messages, 8, &restarted)
            .expect("the frozen markers clear again");
        assert_eq!(cleared, 4);
        assert_eq!(result_contents(&again), contents);
        assert!(pairing_is_consistent(&again));

        // A result already frozen to a real preview is exempt: the pass that would have cleared
        // it leaves the text the model saw standing.
        let other_home = tempfile::tempdir().unwrap();
        let other_spill =
            crate::spill::Spill::for_session(other_home.path(), &SessionId::generate());
        other_spill
            .record_decision(&ids[0], "frozen preview text", None, Some(6_000))
            .expect("the preview freezes");
        let (exempt, cleared) = microcompact_with_spill(&messages, 8, &other_spill)
            .expect("the remaining old results still clear");
        assert_eq!(cleared, 3);
        let contents = result_contents(&exempt);
        assert_eq!(contents[0], originals[0], "the frozen result is untouched");
        assert_eq!(
            &contents[1..4],
            vec![MICROCOMPACT_MARKER.to_owned(); 3].as_slice()
        );
        assert_eq!(&contents[4..], &originals[4..]);
    }

    /// One journal row, the way the store hands it back: a kind, a clock and the message payload.
    fn record(seq: u64, ts_ms: u64, kind: RecordKind, role: Role, text: &str) -> JournalRecord {
        JournalRecord {
            seq,
            session: SessionId::generate(),
            ts_ms,
            kind,
            effect: None,
            // The store wraps a message in the row's payload; replay reads it from `message`.
            payload: serde_json::json!({
                "message": serde_json::to_value(Message::text(role, text, Trust::Host))
                    .expect("a message serialises"),
            }),
        }
    }

    /// A bare call, the shape an operator-issued tool call journals: no message, just a call id.
    fn tool_record(seq: u64, ts_ms: u64) -> JournalRecord {
        JournalRecord {
            seq,
            session: SessionId::generate(),
            ts_ms,
            kind: RecordKind::ToolCall,
            effect: None,
            payload: serde_json::json!({"call": "call-1"}),
        }
    }

    #[test]
    fn a_replayed_turn_keeps_the_duration_it_was_measured_with() {
        let records = vec![
            record(1, 1_000, RecordKind::Message, Role::User, "how are you"),
            tool_record(2, 1_400),
            record(3, 2_500, RecordKind::Message, Role::Assistant, "doing well"),
        ];
        let durations = turn_durations(&records);
        assert_eq!(durations.get(&1), Some(&1_500));
        assert_eq!(durations.len(), 1);
    }

    #[test]
    fn a_second_turn_is_timed_from_its_own_question() {
        let records = vec![
            record(1, 1_000, RecordKind::Message, Role::User, "first"),
            record(2, 1_200, RecordKind::Message, Role::Assistant, "one"),
            record(3, 9_000, RecordKind::Message, Role::User, "second"),
            record(4, 9_750, RecordKind::Message, Role::Assistant, "two"),
        ];
        let durations = turn_durations(&records);
        assert_eq!(durations.get(&1), Some(&200));
        assert_eq!(durations.get(&3), Some(&750));
    }

    #[test]
    fn a_compacted_journal_claims_no_durations() {
        // A fold rewrites which message sits at which index, so a receipt derived from the raw
        // record would name the wrong turn. No receipt beats a wrong one.
        let records = vec![
            record(1, 1_000, RecordKind::Message, Role::User, "first"),
            record(2, 1_200, RecordKind::Message, Role::Assistant, "one"),
            record(3, 1_300, RecordKind::Compaction, Role::System, "folded"),
        ];
        assert!(turn_durations(&records).is_empty());
    }

    /// A window wide enough that the fold ceiling is driven by the ratio rather than the floor:
    /// usable input is 60,000 - 8,000 - 4,000 = 48,000 tokens.
    fn wide_budget() -> ContextBudget {
        ContextBudget::new(
            ModelLimits {
                context_window: 60_000,
                max_output_tokens: 8_000,
                safety_margin: 4_000,
                source: LimitsSource::Config,
            },
            0,
            None,
        )
    }

    #[test]
    fn the_ceiling_is_an_eighth_of_the_window_so_a_long_session_keeps_what_it_learned() {
        let b = wide_budget();
        assert_eq!(b.usable_input(), 48_000);
        // The old twelfth-of-the-window ceiling was 4,000 tokens for this window.
        assert!((b.usable_input() / 12).clamp(400, 6_000) < 5_000);
        assert_eq!(summary_ceiling(&b), 6_000);
    }

    #[tokio::test]
    async fn a_summary_the_old_ceiling_refused_is_accepted_now() {
        let e = TokenEstimator::default();
        let b = wide_budget();
        let mut msgs = vec![Message::user(
            "Build the context engine end to end: budgeting, compaction, checkpoints.",
        )];
        for i in 0..240 {
            msgs.push(Message::text(
                Role::Assistant,
                format!(
                    "Step {i}: we will edit crates/vikram-runtime/src/turn.rs and wire the budget \
                     gate before the request goes out, then run the narrowest check that proves \
                     the change and record what it printed in the journal."
                ),
                Trust::Model,
            ));
        }
        for i in 0..4 {
            msgs.push(Message::user(format!("tail instruction {i}")));
        }
        let body = "x".repeat(25_000);
        assert_eq!(e.estimate_text(&body), 5_000, "the fixture is 5,000 tokens");
        let outcome = compact_with_summarizer(&e, &msgs, &b, &policy(), 90, |_| {
            std::future::ready(Ok::<String, String>(body.clone()))
        })
        .await
        .expect("the transcript folds");
        assert_eq!(
            outcome.source,
            FoldSource::Model,
            "a 5,000-token summary fits the new ceiling: {:?}",
            outcome.fallback_reason
        );
    }

    #[test]
    fn a_fold_has_to_free_fifteen_percent_to_be_accepted() {
        assert!(made_progress(1_000, 850), "15% freed is enough");
        assert!(
            !made_progress(1_000, 880),
            "12% freed is not enough any more"
        );
        assert!(
            !made_progress(1_000, 900),
            "the old 10% bar no longer passes"
        );
    }

    #[tokio::test]
    async fn a_model_summary_that_frees_too_little_is_replaced_by_the_fold() {
        let e = TokenEstimator::default();
        // A window whose ceiling is the 12,000-token cap, so the only thing that can reject a big
        // summary here is the relief it buys, not its size.
        let b = ContextBudget::new(
            ModelLimits {
                context_window: 110_000,
                max_output_tokens: 8_000,
                safety_margin: 6_000,
                source: LimitsSource::Config,
            },
            0,
            None,
        );
        assert_eq!(summary_ceiling(&b), 12_000);
        let p = policy();
        let mut msgs = Vec::new();
        let mut step = 0;
        while e.estimate_messages(&msgs) < 12_000 {
            msgs.push(Message::text(
                Role::Assistant,
                format!(
                    "Step {step}: decided we will edit crates/vikram-runtime/src/turn.rs and run \
                     the narrowest check that proves the change"
                ),
                Trust::Model,
            ));
            step += 1;
        }
        let plan = plan_fold(&e, &msgs, &p, 90).expect("a fold is planned");
        let before = plan.before_tokens;
        let tail = e.estimate_messages(plan.recent);
        let header = fold_header(plan.old.len(), plan.recent.len(), 90);
        let header_tokens = e.estimate_text(&format!("{header}\n"));
        // "alpha" is one token per repetition, so the body's token count is its word count: the
        // summary can be sized exactly instead of searched for.
        let highest_accepted = before.saturating_sub(before * 15 / 100);
        let words = (highest_accepted + 1).saturating_sub(tail + 4 + header_tokens);
        let body = "alpha ".repeat(words as usize);
        let after = tail + 4 + e.estimate_text(&format!("{header}{body}\n"));
        assert!(
            !made_progress(before, after),
            "fixture guard: the 15% rule must refuse this fold ({before} -> {after})"
        );
        assert!(
            after <= before.saturating_sub(before / 10),
            "fixture guard: the old 10% rule accepted this fold ({before} -> {after})"
        );
        let outcome = compact_with_summarizer(&e, &msgs, &b, &p, 90, move |_| {
            std::future::ready(Ok::<String, String>(body.clone()))
        })
        .await
        .expect("the fallback still folds");
        assert_eq!(outcome.source, FoldSource::Deterministic);
        assert!(
            outcome
                .fallback_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("freed too little")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_keyword_fold_says_it_is_degraded() {
        let e = TokenEstimator::default();
        let outcome = compact_deterministic(&e, &long_transcript(), &budget(), &policy(), 90)
            .expect("the transcript folds");
        let text = outcome.messages[0].text_body();
        assert!(text.contains("SUMMARY DEGRADED"), "{text}");
        assert!(
            is_compaction_summary(&outcome.messages[0]),
            "the marker line must not break the fold header: {text}"
        );
        assert!(text.contains("### Latest instructions"), "{text}");
        // The header line still comes first, so replay parses it exactly as before.
        assert!(text.starts_with(SUMMARY_HEADER), "{text}");

        // The interface draws the fold from these numbers instead of dumping the summary.
        let (folded, kept, through_seq) =
            fold_counts(&outcome.messages[0]).expect("the marker carries its counts");
        assert!(folded > 0 && kept > 0 && through_seq > 0);
        let not_a_fold = Message::system(format!(
            "{SUMMARY_HEADER} 6 earlier messages folded; a pasted report that looks similar"
        ));
        assert!(
            fold_counts(&not_a_fold).is_none(),
            "only our exact header is a fold marker"
        );
    }

    #[tokio::test]
    async fn a_second_fold_updates_the_previous_summary_instead_of_replacing_it() {
        let e = TokenEstimator::default();
        let mut msgs = vec![Message::text(
            Role::System,
            format!(
                "{}### Latest instructions\n- prior checkpoint body\n### Decisions\n- keep the store \
                 as the source of truth\n",
                fold_header(20, 4, 40)
            ),
            Trust::Host,
        )];
        for i in 0..8 {
            msgs.push(Message::text(
                Role::Assistant,
                format!("Step {i}: decided we will edit crates/vikram-runtime/src/turn.rs again"),
                Trust::Model,
            ));
        }
        msgs.push(Message::user("carry on"));
        let seen = std::sync::Mutex::new(None::<String>);
        let outcome = compact_with_summarizer(&e, &msgs, &budget(), &policy(), 90, |request| {
            *seen.lock().unwrap() = Some(request.prompt());
            std::future::ready(Ok::<String, String>(
                "### Decisions\n- prior decision still holds\n### Next steps\n- carry on"
                    .to_owned(),
            ))
        })
        .await
        .expect("the transcript folds");
        assert_eq!(outcome.source, FoldSource::Model, "{outcome:?}");
        let prompt = seen.lock().unwrap().take().expect("the summarizer ran");
        assert!(
            prompt.contains("prior checkpoint body")
                && prompt.contains("keep the store as the source of truth"),
            "the previous summary is handed back for merging: {prompt}"
        );
        assert!(
            prompt.contains("Update and extend"),
            "and the model is told to update rather than rewrite: {prompt}"
        );
        assert_eq!(
            prompt.matches("prior checkpoint body").count(),
            1,
            "the checkpoint is carried once, not spliced in twice: {prompt}"
        );
        assert!(
            prompt.contains("Step 0: decided we will edit"),
            "the newly folded span travels too: {prompt}"
        );
        assert_eq!(
            outcome
                .messages
                .iter()
                .filter(|m| is_compaction_summary(m))
                .count(),
            1,
            "one checkpoint, updated: {:?}",
            outcome.messages
        );
    }

    #[test]
    fn the_merge_instruction_asks_for_the_same_headings() {
        // Replay and the keyword fold both key off this section set; a merge that renamed a
        // heading would produce a checkpoint nothing downstream can read.
        for heading in [
            "Latest instructions",
            "Decisions",
            "Work completed",
            "Relevant files",
            "Errors and blocked",
            "Next steps",
        ] {
            assert!(
                SUMMARY_INSTRUCTION.contains(heading),
                "{heading} missing from the fresh instruction"
            );
            assert!(
                SUMMARY_MERGE_INSTRUCTION.contains(heading),
                "{heading} missing from the merge instruction"
            );
        }
    }

    #[test]
    fn both_summary_instructions_rank_the_latest_correction_first() {
        for instruction in [SUMMARY_INSTRUCTION, SUMMARY_MERGE_INSTRUCTION] {
            assert!(
                instruction
                    .contains("the latest instruction from the operator, which overrides any"),
                "a summariser that keeps the opening request and drops the steer is how a folded \
                 agent continues abandoned work: {instruction}"
            );
        }
        assert!(
            SUMMARY_MERGE_INSTRUCTION.contains("the newer instruction wins"),
            "a merge has to say it, because the checkpoint it extends may hold the superseded plan"
        );
    }

    #[test]
    fn the_digest_guard_compares_tokens_with_tokens() {
        let e = TokenEstimator::default();
        // 1,002 characters of prose: 167 five-letter words, so about 167 tokens. The digest below
        // is shorter but a *character* comparison against tokens-times-four would refuse it.
        let content = "abcde ".repeat(167);
        let digested = digest_tool_output(&content, 850);
        assert!(
            digested.chars().count() >= e.estimate_text(&content) as usize * 4,
            "fixture guard: the old chars-vs-tokens comparison refused this digest"
        );
        let message = exchange(content, true).remove(1);
        let out = digest_blocks(&e, &message, 850);
        assert!(
            out.text_body().contains("elided"),
            "a smaller digest in tokens is applied: {}",
            out.text_body()
        );
        assert!(e.estimate_text(&out.text_body()) < e.estimate_text(&message.text_body()));
    }

    #[test]
    fn a_signed_thought_survives_the_journal_replay() {
        let signed = Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: "weighing the options".into(),
                    trust: Trust::Model,
                    signature: Some("sig-abc".into()),
                },
                Block::Text {
                    text: "the answer".into(),
                    trust: Trust::Model,
                },
            ],
        };
        let records = vec![(
            1u64,
            0u64,
            RecordKind::Message,
            serde_json::json!({"message": signed}),
        )];

        let (messages, _) = replay_transcript(records);

        assert_eq!(messages.len(), 1);
        match messages[0].blocks.first() {
            Some(Block::Reasoning {
                text, signature, ..
            }) => {
                assert_eq!(text, "weighing the options");
                assert_eq!(
                    signature.as_deref(),
                    Some("sig-abc"),
                    "a reload that drops the signature makes the thought un-replayable"
                );
            }
            other => panic!("expected the signed thought first, got {other:?}"),
        }
    }

    #[test]
    fn compaction_keeps_the_signature_of_a_thought_in_the_retained_tail() {
        let e = TokenEstimator::default();
        let mut msgs = long_transcript();
        msgs.push(Message {
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning {
                    text: "the last thing I thought".into(),
                    trust: Trust::Model,
                    signature: Some("sig-tail".into()),
                },
                Block::Text {
                    text: "continue and finish the tests".into(),
                    trust: Trust::Model,
                },
            ],
        });

        let (out, _) = compact(&e, &msgs, &budget(), &policy(), 90).expect("the fold runs");

        let kept = out
            .iter()
            .flat_map(|message| message.blocks.iter())
            .find_map(|block| match block {
                Block::Reasoning { signature, .. } => Some(signature.clone()),
                _ => None,
            })
            .expect("the retained tail still carries its reasoning");
        assert_eq!(
            kept.as_deref(),
            Some("sig-tail"),
            "the fold keeps the tail verbatim, signature included"
        );
    }

    #[tokio::test]
    async fn a_warm_fold_applies_to_the_same_and_a_grown_transcript() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let warm = speculate_fold(&e, &msgs, &budget(), &policy(), |_| {
            std::future::ready(Ok::<String, String>(
                "### Decisions\n- keep the store as the source of truth".to_owned(),
            ))
        })
        .await
        .expect("speculation produces a warm fold");

        let same = apply_warm_fold(&e, &msgs, &budget(), 90, &warm)
            .expect("the unchanged transcript accepts the warm fold");
        assert_eq!(same.source, FoldSource::Model);
        assert!(same.messages[0].text_body().contains("source of truth"));
        assert!(pairing_is_consistent(&same.messages));

        // The turn kept talking after the speculation ran: the tail grew, the folded prefix did
        // not, so the same summary still applies — just over a longer verbatim tail.
        let mut grown = msgs.clone();
        grown.push(Message::user("and one more thing"));
        let grown_outcome = apply_warm_fold(&e, &grown, &budget(), 91, &warm)
            .expect("a tail that only grew still accepts the warm fold");
        assert_eq!(
            grown_outcome.messages.last().unwrap().text_body(),
            "and one more thing",
            "everything after the folded prefix stays verbatim"
        );
        assert!(pairing_is_consistent(&grown_outcome.messages));
    }

    #[tokio::test]
    async fn a_warm_fold_refuses_a_rewritten_prefix() {
        let e = TokenEstimator::default();
        let mut msgs = long_transcript();
        let warm = speculate_fold(&e, &msgs, &budget(), &policy(), |_| {
            std::future::ready(Ok::<String, String>("a summary".to_owned()))
        })
        .await
        .expect("speculation produces a warm fold");

        // Something inside the covered span changed — a manual edit, a replay repair — so the
        // summary no longer describes what it would replace.
        msgs[1] = Message::user("a different opening entirely");
        assert!(apply_warm_fold(&e, &msgs, &budget(), 90, &warm).is_none());
    }

    #[tokio::test]
    async fn a_warm_fold_refuses_a_transcript_that_already_folded() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let warm = speculate_fold(&e, &msgs, &budget(), &policy(), |_| {
            std::future::ready(Ok::<String, String>("a summary".to_owned()))
        })
        .await
        .expect("speculation produces a warm fold");

        // A fold landed between speculation and application: the body now starts one message
        // later, so the recorded offset no longer lines up.
        let mut folded = vec![Message::text(
            Role::System,
            fold_summary(40, 3, 90, "earlier fold"),
            Trust::Host,
        )];
        folded.extend(msgs.iter().cloned());
        assert!(apply_warm_fold(&e, &folded, &budget(), 91, &warm).is_none());
    }

    #[tokio::test]
    async fn speculation_yields_nothing_the_inline_path_would_reject() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        for answer in [
            Err("provider down".to_owned()),
            Ok("   \n".to_owned()),
            Ok("x".repeat(50_000)),
        ] {
            let warm = speculate_fold(&e, &msgs, &budget(), &policy(), |_| {
                std::future::ready(answer.clone())
            })
            .await;
            assert!(warm.is_none(), "{answer:?} must not produce a warm fold");
        }
    }

    #[test]
    fn a_limit_drop_removes_enough_to_fit_not_the_minimum() {
        let e = TokenEstimator::default();
        let msgs = long_transcript();
        let whole = e.estimate_messages(&msgs);
        // A ceiling that only a real drop can reach: the point is that the offset is chosen by
        // the estimate, not by "the first consistent boundary".
        let ceiling = whole / 3;
        let offset = drop_offset_for_ceiling(&msgs, &e, ceiling).expect("a drop exists");
        assert!(
            offset > 1,
            "dropping one message cannot halve a transcript this size"
        );
        let kept = e.estimate_messages(&msgs[offset..]);
        assert!(
            kept <= ceiling || kept < whole,
            "the kept span fits the ceiling, or is the smallest consistent span available"
        );
    }

    #[test]
    fn a_limit_drop_respects_tool_pairing() {
        let e = TokenEstimator::default();
        let mut msgs = vec![Message::user("start")];
        msgs.extend(exchange("a result".to_owned(), true));
        for i in 0..10 {
            msgs.push(Message::text(
                Role::Assistant,
                format!("filler step {i} with enough words to matter for the estimate"),
                Trust::Model,
            ));
        }
        let ceiling = e.estimate_messages(&msgs) / 2;
        let offset = drop_offset_for_ceiling(&msgs, &e, ceiling).expect("a drop exists");
        assert!(pairing_is_consistent(&msgs[offset..]));
        assert!(!leads_with_tool_result(&msgs[offset]));
    }

    #[test]
    fn orphan_tool_call_in_assistant_message_gets_synthetic_result_on_replay() {
        let call = ToolCall::new("fs.read", serde_json::json!({"path": "a.rs"}));
        let assistant = Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call: call.clone() }],
        };
        let out = project_from_journal(vec![
            (
                1,
                RecordKind::Message,
                serde_json::json!({"message": Message::user("read a.rs")}),
            ),
            (
                2,
                RecordKind::Message,
                serde_json::json!({"message": assistant}),
            ),
        ]);
        assert!(
            pairing_is_consistent(&out),
            "replayed orphan tool call must be paired: {out:?}"
        );
        assert_eq!(out.len(), 3);
        assert!(matches!(
            out[2].blocks.first(),
            Some(Block::ToolResult { call: id, ok: false, .. }) if id == &call.id
        ));
    }

    #[test]
    fn assistant_message_and_tool_call_record_do_not_duplicate_synthetic_result() {
        let call = ToolCall::new("fs.read", serde_json::json!({"path": "a.rs"}));
        let assistant = Message {
            role: Role::Assistant,
            blocks: vec![Block::ToolCall { call: call.clone() }],
        };
        let out = project_from_journal(vec![
            (
                1,
                RecordKind::Message,
                serde_json::json!({"message": Message::user("read a.rs")}),
            ),
            (
                2,
                RecordKind::Message,
                serde_json::json!({"message": assistant}),
            ),
            (
                3,
                RecordKind::ToolCall,
                serde_json::json!({"call": call.id.as_str(), "name": "fs.read"}),
            ),
        ]);
        assert!(pairing_is_consistent(&out));
        let results = out.iter().filter(|m| m.role == Role::Tool).count();
        assert_eq!(
            results, 1,
            "must emit exactly one synthetic result: {out:?}"
        );
    }

    /// Usable input is 10,000 - 1,000 (reserve) - 1,000 (margin) = 8,000 tokens, so at the
    /// default target the verbatim tail may cost 3,600 estimated tokens.
    fn target_budget() -> ContextBudget {
        ContextBudget::new(
            ModelLimits {
                context_window: 10_000,
                max_output_tokens: 1_000,
                safety_margin: 1_000,
                source: LimitsSource::Config,
            },
            0,
            None,
        )
    }

    fn target_policy() -> CompactionPolicy {
        CompactionPolicy {
            trigger: 0.72,
            target: 0.45,
            keep_recent: 12,
            min_fold: 6,
            ..Default::default()
        }
    }

    #[test]
    fn huge_tail_messages_keep_less_than_keep_recent_under_the_target() {
        let e = TokenEstimator::default();
        let b = target_budget();
        assert_eq!(b.usable_input(), 8_000);
        let p = target_policy();
        // New semantics: `keep_recent` (12) is a maximum, not a promise — a tail of 400-token
        // messages reaches the 3,600-token target after 8 of them, so 8 are kept, not 12.
        let mut msgs: Vec<Message> = (0..10)
            .map(|i| Message::user(format!("old step {i} deciding the next span of work")))
            .collect();
        for i in 0..12 {
            msgs.push(Message::user(format!("tail {i} {}", "word ".repeat(400))));
        }
        let (out, report) = compact(&e, &msgs, &b, &p, 90).expect("the fold runs");
        assert!(
            report.kept < p.keep_recent,
            "huge tail messages must shrink the kept count: kept {}",
            report.kept
        );
        assert!(
            report.kept >= 4,
            "the minimum tail is kept: {}",
            report.kept
        );
        let target = (b.usable_input() as f64 * f64::from(p.target)) as u64;
        let tail_tokens = e.estimate_messages(&out[1..]);
        assert!(
            tail_tokens <= target,
            "kept tail {tail_tokens} tokens is over the {target}-token target"
        );
        assert!(out.last().unwrap().text_body().contains("tail 11"));
        assert!(pairing_is_consistent(&out));
    }

    #[test]
    fn the_minimum_tail_is_kept_even_when_it_exceeds_the_target() {
        let e = TokenEstimator::default();
        let b = target_budget();
        let p = target_policy();
        // Each tail message alone is over half the target, so even the 4-message minimum
        // exceeds it. Keeping those 4 (rather than 0, 1, or 2) is deliberate: they are what
        // the next request continues from.
        let mut msgs: Vec<Message> = (0..10)
            .map(|i| Message::user(format!("old step {i} deciding the next span of work")))
            .collect();
        for i in 0..12 {
            msgs.push(Message::user(format!("tail {i} {}", "word ".repeat(2_000))));
        }
        let (out, report) = compact(&e, &msgs, &b, &p, 90).expect("the fold runs");
        assert_eq!(
            report.kept, 4,
            "the minimum tail survives an over-target tail"
        );
        let target = (b.usable_input() as f64 * f64::from(p.target)) as u64;
        assert!(
            e.estimate_messages(&out[1..]) > target,
            "fixture guard: the 4 kept messages really do exceed the target"
        );
    }

    #[test]
    fn tiny_tail_messages_keep_the_full_keep_recent_as_before() {
        let e = TokenEstimator::default();
        let b = target_budget();
        let p = target_policy();
        // Back-compat: messages small enough that 12 of them fit the target keep exactly the
        // old count.
        let mut msgs: Vec<Message> = (0..20)
            .map(|i| Message::user(format!("old tiny step {i}")))
            .collect();
        for i in 0..12 {
            msgs.push(Message::user(format!("tiny {i}")));
        }
        let (out, report) = compact(&e, &msgs, &b, &p, 90).expect("the fold runs");
        assert_eq!(report.kept, 12);
        assert_eq!(out.len(), 13);
        assert_eq!(out.last().unwrap().text_body(), "tiny 11");
    }

    #[test]
    fn chunking_bounds_each_piece_to_the_cap() {
        let e = TokenEstimator::default();
        let line = format!("[assistant] {}\n", "word ".repeat(600));
        let text = line.repeat(20);
        assert!(
            e.estimate_text(&text) > SUMMARIZER_CHUNK_TOKENS,
            "fixture guard: the span really is over one chunk"
        );
        let chunks = chunk_span_text(&e, &text, SUMMARIZER_CHUNK_TOKENS);
        assert!(
            chunks.len() > 1,
            "an over-cap span chunks: {}",
            chunks.len()
        );
        for chunk in &chunks {
            assert!(!chunk.is_empty());
            assert!(
                e.estimate_text(chunk) <= SUMMARIZER_CHUNK_TOKENS,
                "piece estimates at {} tokens",
                e.estimate_text(chunk)
            );
        }
        assert_eq!(chunks.concat(), text, "line packing loses nothing");

        // A single line over the cap is sliced sequentially, also within the cap.
        let huge = "word ".repeat(10_000);
        let pieces = chunk_span_text(&e, &huge, SUMMARIZER_CHUNK_TOKENS);
        assert!(pieces.len() > 1);
        for piece in &pieces {
            assert!(
                e.estimate_text(piece) <= SUMMARIZER_CHUNK_TOKENS,
                "piece estimates at {} tokens",
                e.estimate_text(piece)
            );
        }
        assert_eq!(pieces.concat(), huge);

        assert_eq!(
            chunk_span_text(&e, "hello world", SUMMARIZER_CHUNK_TOKENS),
            vec!["hello world".to_owned()],
            "a span that fits stays a single piece, so it stays a single call"
        );
    }

    #[tokio::test]
    async fn a_large_span_is_summarized_map_reduce_with_bounded_requests() {
        let e = TokenEstimator::default();
        let b = target_budget();
        let p = policy();
        let mut msgs: Vec<Message> = (0..200)
            .map(|i| {
                Message::text(
                    Role::Assistant,
                    format!("step {i} {}", "word ".repeat(50)),
                    Trust::Model,
                )
            })
            .collect();
        for i in 0..3 {
            msgs.push(Message::user(format!("tail {i}")));
        }
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let recorded = seen.clone();
        let est = e.clone();
        // Map calls (span chunks, no "alpha" yet) answer with an oversized 6,000-token body
        // each; only the reduce call over their concatenation may merge them, and it must be
        // handed a head+tail-truncated transcript that fits the cap.
        let outcome = compact_with_summarizer(&e, &msgs, &b, &p, 90, move |request| {
            let tokens = est.estimate_text(&request.transcript);
            recorded.lock().unwrap().push(tokens);
            let body = if request.transcript.contains("alpha") {
                "### Decisions\n- merged chunk summaries".to_owned()
            } else {
                "alpha ".repeat(6_000)
            };
            std::future::ready(Ok::<String, String>(body))
        })
        .await
        .expect("the transcript folds through the model");
        assert_eq!(outcome.source, FoldSource::Model, "{outcome:?}");
        assert!(
            outcome.messages[0]
                .text_body()
                .contains("merged chunk summaries"),
            "the reduce call's summary is the fold body: {}",
            outcome.messages[0].text_body()
        );
        let calls = seen.lock().unwrap();
        assert!(
            calls.len() >= 3,
            "map chunks plus one reduce call, got {} calls: {calls:?}",
            calls.len()
        );
        assert!(
            calls
                .iter()
                .all(|tokens| *tokens <= SUMMARIZER_CHUNK_TOKENS),
            "every summarizer request transcript is bounded: {calls:?}"
        );
    }
}
