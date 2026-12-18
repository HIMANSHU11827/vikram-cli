# VIKRAM CLI — Complete Architecture, A to Z

> **Historical document (v1 baseline, `master` @ `86b19ce`, 2026-11-29).** It is kept as
> the pre-v2 baseline and research brief; the workspace and turn loop it describes are
> being retired. For the v2 architecture as built on `v2/agent-loop-redesign`, read
> [`docs/v2/00_ARCHITECTURE_A_TO_Z.md`](../v2/00_ARCHITECTURE_A_TO_Z.md); the index of all
> v2 documents is [`docs/v2/README.md`](../v2/README.md).

Snapshot: 2026-11-29 · repo `VIKRAM-CLI` · branch `master` · HEAD `86b19ce`

This document describes the coding agent harness "Vikram" exactly as it exists in the
repository: every crate, every subsystem, the measured numbers, and the known gaps.
It ends with an explicit research brief.

---

## 0. How to use this document

If you are an AI assistant receiving this, the task is:

1. Build a mental model of the architecture below.
2. Do deep research on the comparison targets named in section 15.
3. Produce a target architecture that is measurably better, with concrete mechanisms,
   not slogans.
4. Answer the questions in section 16 explicitly.

Constraints that must not be violated are in section 17.

---

## 1. What Vikram is

Vikram is a local-first, terminal-based autonomous coding agent written in Rust.
It is one binary plus a supervisor daemon. It talks to LLM providers over
OpenAI-compatible and Anthropic HTTP APIs, runs tools (filesystem, shell, search,
git, LSP, browser, desktop control), and keeps durable state in SQLite.

Product claim: an agent that keeps working, verifies its own work, and does not
depend on one model provider.

Scale: 23 crates, 330,012 lines of Rust, Rust edition 2024, rust-version 1.89.

---

## 2. Repository topology

| Crate | Lines | Role | Status |
|---|---|---|---|
| `vikram-contracts` | 2,282 | Shared types: Message, Block, ToolSpec, errors, journal records | solid |
| `vikram-policy` | 2,770 | Permission engine: rule scanning, mode matrix, command hazard denylist | solid |
| `vikram-sandbox` | 2,095 | bubblewrap wrapper, profiles, network/unshare flags | solid |
| `vikram-store` | 9,210 | SQLite: journal, sessions, FTS5 memory, checkpoints, kanban cards | solid |
| `vikram-runtime` | 96,082 | The product: turn loop, context assembly, tools, providers, compaction, orchestrator | the core |
| `vikram-skills` | 9,766 | Skill discovery, frontmatter parsing, catalogue rendering | solid |
| `vikram-mcp` | 2,235 | MCP client (stdio only) and server | partial |
| `vikram-codeindex` | 915 | tree-sitter code index | partial |
| `vikram-acp` | 2,077 | Agent Client Protocol server crate | partial |
| `vikram-link` | 4,728 | Remote link: tiers, one-time secrets, WS stream | solid |
| `vikram-terminals` | 500 | Terminal abstraction, one consumer | thin |
| `vikram-cli` | 31,286 | Argument parsing, subcommands, headless chat, doctor, kanban, ACP | solid |
| `vikram-tui` | 20,278 | ratatui interface: conversation, tabs, approvals, plan strip | solid |
| `vikram-daemon` | 12,648 | Supervisor, cron, heartbeat, kanban dispatcher, service install | solid |
| `vikram-gateway` | 81,949 | 27 platform adapters ported from another project | **0 configured** |
| `vikram-evolution` | 21,173 | Learning loop + `self_*` engines | half live, half dead |
| `vikram-voice` | 10,892 | Speech in/out, local ASR models | real but optional |
| `vikram-companion` | 4,788 | Desktop companion logic | optional |
| `vikram-companion-overlay` | 7,997 | Wayland overlay surface | optional |
| `vikram-cactus` | 1,693 | Local inference wrapper | optional |
| `vikram-cactus-sys` | 936 | FFI bindings | optional |
| `vikram-gpu` | 1,107 | GPU acceleration | **zero references** |
| `vikram-bench` | 2,605 | Benchmark harness | thin |

Dependency direction: everything depends on `contracts`; `runtime` depends on
`contracts`, `policy`, `sandbox`, `store`, `skills`, `mcp`, `codeindex`;
interfaces (`cli`, `tui`, `daemon`, `link`, `acp`) depend on `runtime`.

---

## 3. The turn loop

### 3.1 Shape

A turn is a deterministic pipeline, not a free-form loop. Stages live in
`crates/vikram-runtime/src/pipeline.rs`, driven by `turn.rs`.

Per iteration:

1. **UserInput** — once, at the start.
2. **MemoryRecall** — SQLite hybrid retrieval, re-run every step.
3. **ContextBuild** — the full system prefix is assembled every step.
4. **Prepare** — model-specific context preparation and budget calculation.
5. **ProviderRequest** — one HTTP request per iteration.
6. **Stream** — SSE parsing into `ProviderEvent`.
7. **ToolDispatch** — tool calls are partitioned into conflict-free lanes and
   run in parallel with `join_all`.
8. **ResultCommit** — results appended as tool messages, journaled.

Exactly one model call per iteration. No speculative parallel model calls.

### 3.2 Termination

The loop exits when a round produces no tool calls, unless the verification gate
vetoes that exit (section 10).

Terminal outcomes are a typed enum, `TurnOutcome`:

`Completed | Cancelled | Truncated | Refused | BudgetExhausted | PromptTimeout | Failed`

Each turn journals one durable record containing turn id, outcome, state, step
count, output tokens, duration, and any hook error.

### 3.3 Limits

- `max_steps` default 24. **Advisory** for interactive sessions: exceeding it
  prints "still working" and continues. Hard wall only for worker sessions.
- `shell.run` default timeout 600,000 ms; hard ceiling 3,600,000 ms; per-call
  override; optional `stdin`; optional `background` returning pid + log path.
- Stream silence watchdog: 60 s with no token aborts the stream.
- Approval prompt and `ask_user` waits are bounded by
  `DEFAULT_PROMPT_TIMEOUT_MS = 300,000`; on expiry the turn ends
  `PromptTimeout` with a visible notice.
- Worker concurrency: 4 per parent (`context.max_live_workers`).
- Worker token budget: 500,000 per worker (`context.worker_budget_tokens`),
  enforced mid-turn by a per-round accumulator.

### 3.4 Durability

The journal is written before a tool executes (durable-before-execute), so a
crash leaves the intended call on disk. Boot replays bounded: 20 most recent
sessions, 4,000 journal records each.

**Known gap:** a crashed turn cannot resume. `sessions recover` synthesises
placeholder tool results and stops; the model loop is not restarted. Only worker
sessions resume.

---

## 4. Context engineering

### 4.1 Prefix blocks

The system prefix is composed of ordered blocks. Order is chosen so that the
cheap-to-recompute, stable content sits at the front for caching:

1. voice preamble (if enabled)
2. `WORK_CONTRACT` — 9 behavioural rules
3. `CAPABILITY_NOTE` — counters "I have no tool for that"
4. `[environment]` — cwd, platform, shell, git branch + dirty counts,
   top-level listing (max 40 entries, skips `.git target node_modules .venv`
   and dotdirs except `.vikram`), hard cap 2,400 bytes / 600 tokens
5. unverified-edits note
6. memory snapshot (max 1,200 tokens)
7. code index excerpt
8. plugin context
9. `[clock]` — date/time, deliberately **last**, so a moving line never
   invalidates the cached prefix

Anthropic caching gets 3 of the 4 allowed breakpoints: last tool definition,
last host system block, and the newest block of the newest message. Thinking
blocks are skipped. No `prompt_cache_key` is sent to OpenAI-compatible
providers, so they do not cache.

### 4.2 Instruction files

A filesystem ancestor walk collecting `AGENTS.md`, `CLAUDE.md`,
`.vikram/AGENTS.md`, `.opencode/AGENTS.md`, filesystem root downward, nearest
wins. Budget 4,000 tokens / 24,000 bytes. An over-cap file now keeps a
line-aligned head plus a marker naming the file, its bytes, and the limit,
instead of being dropped whole.

### 4.3 Compaction

Trigger: 72 % of the usable window. Usable = window − 8 % margin − output
reserve − overhead.

Procedure:

1. **Fold via model.** The previous checkpoint is passed in and the summarizer
   is instructed to *update and extend* it, keeping what is still true —
   summaries merge rather than replace. Ceiling `usable/8` clamped
   [800, 12,000]. Progress requires ≥ 15 % freed.
2. **Deterministic fold** as fallback: keyword-classified note with the newest
   three user instructions preserved under "Latest instructions".
3. **Prune** the largest tail tool results.
4. **Drop oldest** on provider 400.

Cut points snap to message boundaries; tool-call/tool-result pairing is never
split; originals stay durable in the journal. A degraded deterministic summary
is prefixed `SUMMARY DEGRADED (model summarizer unavailable) — verify file
contents before relying on this.`

**Known gap:** the fold is a synchronous provider call that blocks the turn.
No background precompute, no circuit breaker on repeated failures.

### 4.4 Token accounting

One calibrated estimator is used everywhere (`TokenMeter`). Tool schema cost is
measured with the same estimator, so budget decisions and context decisions
agree.

---

## 5. Tool layer

### 5.1 Inventory and budget

- **133 tools registered.**
- **18 requested by default** in an ordinary session, ≈3,703 schema tokens.
- Hard caps: `MAX_TOOLS = 40`, `MAX_SCHEMA_TOKENS = 5,000`.

Default surface: `fs.read`, `fs.write`, `fs.edit`, `fs.list`, `fs.glob`,
`search.text`, `shell.run`, `update_plan`, `ask_user`, `verify`, `git`,
`tools.search`, `output.read`, `skill.load`, `web.search`, `memory.save`,
`memory.search`, `spawn_worker`.

The remainder are admitted by three mechanisms:

1. **Sticky activation** — any tool the model calls stays admitted for the
   session.
2. **Family inference** — 13 families (`tools/families.rs`); a family is admitted
   whole when a fact proves it (a build manifest enables code-intelligence, a
   Wayland session enables desktop, a loaded plugin enables plugins, an enabled
   gateway platform enables messaging + remote, `mpv` on PATH enables media).
3. **`tools.search`** — a meta-tool that searches the full registry, including
   capabilities not currently admitted, and promotes a match to sticky.

### 5.2 Tool families

`Core`, `Filesystem`, `Search`, `Shell`, `CodeIntelligence`, `Memory`, `Agents`,
`Messaging`, `Plugins`, `Media`, `Remote`, `Desktop`, `Meta`.

`MAX_SCHEMA_TOKENS = 5,000` exists because the core set alone measured 3,703,
so a 4,000 ceiling made every inferred family decorative.

### 5.3 File primitives

`fs.read`: `offset` (1-based) + `limit` (default 2,000 lines), output
`{n:>5}| {text}`, single trailing hint
`… showing lines 1-2000 of 2500; call read with offset=2001`, 20,000-byte cap
with per-line clipping at a char boundary.

`fs.edit`: exact unique match first; on zero matches a whitespace/CRLF-tolerant
line-block match; ambiguity lists candidate line numbers; not-found names the
closest region by token overlap with an offset to read.

`fs.glob`: gitignore semantics, `sort` by mtime or path, 200 default / 1,000 cap,
symlinks never followed.

`fs.delete`: requires `recursive: true` for a directory and reports the entry
count. `fs.move`, `fs.copy`, `fs.append` exist.

### 5.4 Search

`search.text` is ripgrep-equivalent via the `ignore` + `regex` crates, in
process (no `rg` subprocess): `is_regex`, `case_sensitive`, `glob`,
`context_lines`, `max_results` (100 default, 500 cap), `path`.
Respects `.gitignore`, skips binaries by NUL probe, 1 MB file cap, depth 64,
output `relative/path:line:col: text`.

### 5.5 Output handling

Two-layer: a per-tool truncation window, and a spill path. When the spill store
is enabled, the **original untruncated** output is persisted and the model
receives a head+tail preview plus a handle and the statement that the middle is
on disk and readable with `output.read`. Truncation that happened before
spilling says so explicitly (`… [N bytes elided — reduced to head and tail
before it reached any spool; the span named here is gone, not recoverable]`).

**Known gap:** 78 call sites still truncate before reaching the spill layer
(`git.diff`, `verify`, `search.text`, `doc.read` among them).

### 5.6 Typed tool failures

Tool failures are structured results, not prose.

- OpenAI wire: failed result content is prefixed `ERROR: `.
- Anthropic wire: `"is_error": true` only when `ok == false`.
- Malformed tool-call JSON: the call is not executed and is answered as a failed
  result for its own `tool_call_id`, with text naming the tool and telling the
  model to re-issue with valid JSON. It never leaks into assistant prose.
- Missing/wrong-typed argument: `VikramError::ToolInput`, rendered
  `invalid tool arguments: …`, e.g.
  "the call to `fs.read` was refused: missing required argument `path`
  (expected a string)".
- Permission refusal: `PolicyDenied` with the rule name and what would be
  allowed.

Typed argument helpers `arg_str`, `arg_u64`, `arg_i64`, `arg_array` produce all
of the above consistently.

---

## 6. Permissions, hooks, sandbox

### 6.1 Evaluation order

`scope → floor veto → override-deny → any-tier deny → command denylist →
override allow → operator rules → conventions → defaults → implicit deny`.

Specificity is irrelevant; a broad deny cannot be carved by a narrow allow.
Deny is final in every mode.

### 6.2 Modes

`ask`, `accept edit`, `allow list`, `auto`, `unattended`, `bypass`, `plan`.

Default `accept edit` posture after the fix: ordinary in-workspace `Execute` runs
without a prompt; read-only network runs; a denylisted command asks and is
denied headless; writes outside the workspace are denied; plan mode denies
everything.

Escape hatches: `security.ask_for_every_command` restores prompt-everything;
`security.allow_push` gates `git push`.

### 6.3 Command denylist

Always asks; denied in headless modes:
destructive-delete, privilege-escalation, filesystem-format, raw-device-write,
power-state, permission-widen, fork-bomb, remote-code-execution
(`curl|sh`), out-of-workspace-write, network-write.

The matcher reads **through** wrappers and inline payloads to depth 3:
`bash -c`, `sh -c`, `eval`, `xargs`, `env`, `nice`, `time`, `exec`,
`python -c`, `node -e`, `perl -e`, `ruby -e`, `php -r`. An interpreter payload
it cannot analyse becomes the hazard `opaque-inline-code`, which asks and is
never auto-allowed.

### 6.4 Sandbox

bubblewrap-based with profiles (`strict`, `build`, `off`). `build` widens
`$CARGO_HOME` to writable. `--unshare-pid` is set so `/proc/<pid>/environ`
cannot defeat `--clearenv`.

MCP servers are launched with `.env_clear()` plus an allowlist.

`git` runs with `-c core.hooksPath=/dev/null` and a cleared environment for a
read-only verb set, so a cloned repository cannot execute hooks on the host.

### 6.5 Hooks

14 lifecycle points. They fail open and cannot veto a stop.

**Known gap:** Claude Code has 27, including pre-compact, permission-request,
and a Stop hook that can refuse "done".

---

## 7. Providers

### 7.1 Request shape

`CompletionRequest` carries `model`, `messages`, `tools`, `max_output_tokens`.
That is all.

**Known gap:** no temperature, top_p, stop, tool_choice, parallel_tool_calls,
response_format, service_tier, or beta headers anywhere in the codebase.
Model-specific behaviour is decided by provider adapters, not by caller.

### 7.2 Thinking

`thinking_budget_tokens` and `thinking_effort` in config.

- Anthropic: 3.7 / 4.0–4.5 families get
  `{"type":"enabled","budget_tokens":N}` clamped to `[1024, max_tokens-1]`;
  4.6+ get `{"type":"adaptive"}` plus `output_config.effort`; 4.7+ are excluded
  because a budget body returns 400.
- OpenAI-compatible: `reasoning_effort` only for `o1/o3/o4/gpt-5` families;
  `medium` when enabled without a level; absent for `gpt-4o`.
- Signed reasoning replay: Anthropic thinking blocks carry `signature` on
  `Block::Reasoning`, accumulated from `signature_delta` and replayed before the
  assistant turn's text/tool blocks. Without it, any follow-up after a tool call
  is refused HTTP 400. Signatures are stripped on failover.

### 7.3 Retries and failover

3 attempts, backoff 0.5 / 1 / 2 s, ±20 % jitter, both `Retry-After` forms
honoured, waits above 10 s not tolerated, and nothing retries after the first
body byte (so text and tool calls are never duplicated).

Failover: `FallbackProvider` and `EndpointChainProvider` exist; both
`fallback_model` and `fallback_endpoints` default to empty, so failover never
fires out of the box. Failover only before any output.

**Known gaps:** in-stream provider error events lose their type —
`anthropic.rs:526-535` keeps only `error.message`, so `overloaded_error` and
`rate_limit_error` become permanent `ProviderRejected` and are never retried or
failed over. Context-limit detection is 11-substring sniffing over the error
text (`runtime.rs:1348-1364`), so a quota message containing one of those
substrings triggers destructive transcript trimming. A truncated stream
synthesises `Finished` and commits as a complete answer (`openai.rs:735-752`).
Tool calls arriving without an `index` merge into one corrupt call
(`openai.rs:1129-1135`).

### 7.4 Capability tables

Thinking and reasoning-effort decisions fail closed for unknown models.
Vision, caching, context window size, and `max_tokens` vs
`max_completion_tokens` selection fail open.

No USD price table and no budget cap exist anywhere in the codebase; token
counts are measured and persisted, cost is not computed.

---

## 8. Multi-agent

Three parallel systems:

1. **`spawn_worker`** — typed brief, fresh session, narrowed `file_scope`,
   depth limit 3, artifact handback, one retry then reassign or degrade.
   Newly added: `worker.list`, `worker.status`, `worker.stop`, `worker.cancel`,
   heartbeat timestamps, derived note authors (a caller can no longer forge
   `from`), concurrency cap 4, per-worker token budget.
2. **Daemon kanban dispatcher** — SQLite `kanban_cards`, compare-and-swap claim,
   stale reclaim up to `KANBAN_MAX_ATTEMPTS = 3`, requeue of bounded failures,
   single-writer tick lock.
3. **Hive** — group chat between named agents with a roster.

Isolation: `exec_scope.rs` reads every `Execute` request a scoped session makes,
extracts named paths (redirects, `--out=`, `-I/path`, globs reduced to directory,
`~` expansion), resolves them against the workspace, canonicalises the deepest
existing ancestor so symlinks are judged by real target, and refuses anything
outside scope. It **fails closed**: a command naming no path is refused, except
build/test verbs (`cargo`, `rustc`, `go`, `pytest`, `tsc`, `eslint`, `prettier`,
`dotnet`, `mvn`, `gradle`, `mix`, `npm`, `pnpm`, `yarn`, `bun`, `npx`) which are
allowed because running a project's tests executes that project's code by
definition. `make` is deliberately excluded.

**Known gaps:** the parent never sees child tool calls — a result is one
paragraph plus an artifact path, nothing merges into the parent context. Children
share the parent workspace detached via `tokio::spawn`; there is no worktree and
no file lock. `vikram workers list` does not show kanban work.

---

## 9. Persistence, memory, skills

**Store** (SQLite): journal records, sessions, messages, FTS5 index, memory
entries, checkpoints, kanban cards, kanban status. 19+6 tests.

**Memory**: hybrid retrieval — FTS5/BM25 plus token overlap plus recency and
importance, MMR reranked, top 8, scoped global + session, within 1,200 tokens,
zero model tokens. Human-editable `MEMORY.md` / `USER.md`.
**Known gap:** "embeddings" are 256-dim FNV-1a feature hashing, not semantic.

**Skills**: frontmatter `name` (optional), `description` (required),
`license`, `compatibility`, `allowed-tools`, `metadata`, `vikram:` block.
Resolution ranks Persona 60 > Builtin 50 > User 40 > Project 30 > Imported 20 >
External 10. Activation is one system message listing `- name: description
[scope]` under a 3,000-token catalogue budget with two-step degradation
(full → purpose → name-only). `allowed-tools` now admits declared tools into the
sticky set on `skill.load`, without touching policy.

---

## 10. Verification

`verify` detects the stack from marker files, in order:

`Cargo.toml` → cargo · `package.json` → node (pnpm / yarn / bun / npm by
lockfile, only scripts the manifest declares) · `pyproject.toml` /
`setup.py` / `requirements.txt` → python (pytest if configured, else
`compileall`) · `go.mod` → `go build ./...` + `go test ./...` · `Makefile` with
a column-0 `test:` target → `make test`.

Commands are **scoped** to changed crates/packages/paths from the verification
ledger, not the whole tree. Paths are rejected if absolute, containing `..`,
empty components, control bytes, or a leading `-`; otherwise single-quoted with
`'\''` escaping. No stack detected produces an explicit
"no verification command detected…" message naming what was checked.

**The gate:** a text-only round that would end the turn is held back when the
turn edited the tree and no passing verification ran *after* the last edit.
A system nudge is appended, max 3 times
(`config.verification_nudge_limit`). If the budget dies, the held answer is
committed with an explicit "the turn ended with unverified edits" notice. A
model that cannot verify is instructed to name the blocker, and saying
"no verification command detected" counts as naming it.

Not in scope of the veto: turns with no edits, silent rounds, and claim-only
turns (which keep an older one-shot nudge).

---

## 11. Interfaces

**TUI** (ratatui): conversation with cached Markdown rendering (FNV fingerprint
+ length + width + theme, 512-entry cache, streaming re-parse throttled to 60
ms), collapsed reasoning rows, expandable tool payloads keyed by `ToolCallId`,
session tabs with capacity-aware overflow, plan strip, approval panel defaulting
to **Deny**, bracketed paste, keyboard-enhancement flags for Shift+Enter,
`Ctrl+E` transcript focus, `Alt+B` bot focus.

**CLI**: `tui`, `chat` (with `--json` NDJSON line mode, typed `result.outcome`,
exit 0 / 1 / 130), `steer`, `sessions`, `project`, `workspace`, `files`, `bots`,
`config`, `presets`, `doctor`, `voice`, `init`, `allow`, `tools`, `mcp`,
`skills`, `plugins`, `transforms`, `modules`, `registry`, `module`, `users`,
`profiles`, `entities`, `hive`, `tickets`, `learning`, `evolution`, `memory`,
`workers`, `daemon`, `heartbeat`, `cron`, `jobs`, `gateway`, `link`,
`companion`, `bench`, `dist`, `kanban`, `acp`.

**JSON line mode** emits `started`, `delta`, `tool` (started/finished), `notice`,
`plan`, `approval`, `error`, `result`. `result.outcome` ∈
`completed | cancelled | truncated | refused | budget_exhausted |
prompt_timeout | failed | incomplete`, where `incomplete` means the stream ended
with no terminal event.

**ACP**: `vikram acp serve` implements `initialize`, `session/new`,
`session/prompt`, `session/cancel` (as a spec notification via a concurrent tap,
so it interrupts a blocked prompt), `authenticate`. `vikram acp connect <cmd>`
is the client half: it spawns an agent process, streams `session/update` text,
and sends `session/cancel` as a bare notification. `session/request_permission`
is bidirectional: approvals reach the host as real permission prompts via a
`ClientLink` (agent→client requests with string `vkrm-N` ids, responses routed
by the reader thread); an unanswered or rejected prompt is a denial. `fs/*` and
`terminal/*` agent→client requests are never sent.

**Daemon**: supervisor, cron, heartbeat, kanban dispatcher, systemd unit install.

**Gateway**: 27 platform adapters, 81,949 lines. Zero configured by default.
The deferred adapter registry (`registry.rs`) is live: `platform.json` manifests
under `$VIKRAM_HOME/platforms/` and `./.vikram/platforms/` load webhook-bridge
adapters at `connect` time (`gateway enable <name>` opts in).

**Link**: remote access with tiers, one-time secrets hashed SHA-256, per-action
audit log, WebSocket stream.

**Voice / companion / GPU**: voice is real (10,892 lines, 214 tests). Companion
is real but optional. GPU crate has zero references.

---

## 12. Measured numbers (HEAD 86b19ce)

- Workspace tests: `cargo test --workspace --exclude wavo -j 1 --no-fail-fast`
  → exit 0, 64 test binaries, zero failures.
- Clippy: `cargo clippy --workspace --all-targets --exclude wavo --no-deps -j 1
  -- -D warnings` → exit 0.
- Runtime lib tests alone ≈ 1,508.
- Tool schema cost: 124 declarations / 14,461 tokens → **18 / 3,703** (−81 %).
  With every family forced on: 28 tools / 4,946 tokens.
- Binary: 43,403,504 bytes, version 0.2.0.
- Vendored `wavo` fails its own tests (54 model-download tests, 2 serve tests
  needing a missing sample WAV) — third-party, excluded from the gate.

---

## 13. Known gaps and dead weight

Ranked by felt impact:

1. Crashed turn cannot resume; `sessions recover` fakes tool results and stops.
2. No message-boundary rewind; checkpoints are per-file, most-recent-only,
   5 MB capped, expire at 30 days, and blobs leak.
3. Transcripts are SQLite rows, not files: no grep, jq, diff, or sidechains.
4. `CompletionRequest` has four fields; most sampling and control parameters
   cannot be expressed.
5. 78 truncation sites cut before spilling; the middle of large output is lost.
6. In-stream provider errors lose their type; no retry or failover.
7. A truncated stream commits as a complete answer.
8. No tool-level image input; images reach the model only through an `IMAGE:`
   marker for 4 tools.
9. MCP is stdio-only with no schema deferral.
10. Memory embeddings are feature hashing, not semantic.

Dead weight: `vikram-gateway` 81,949 lines serving 0 of 27 adapters ·
`vikram-gpu` 1,107 lines with zero references · `vikram-evolution` `self_*`
engines (≈3,581 lines) with zero external callers · ~860 MB of vendored trees at
repo root. Total ~123,000 lines that earn nothing on the current hot path.

---

## 14. What Vikram already does that is rare

Worth stating plainly, because most agents do not have these:

- Typed tool failures end to end, including malformed-argument JSON.
- A verification gate that can veto a "done" answer and still deliver the held
  answer honestly when the budget dies.
- Worker scope that fails closed on `Execute`, with a documented build/test
  exemption.
- A command denylist that reads through wrappers and inline interpreter payloads
  to depth 3.
- Merge-aware compaction that preserves the newest instructions.
- Signed reasoning replay for Anthropic.
- A measured 81 % reduction in tool-schema cost with sticky activation and a
  discovery meta-tool.
- Structured JSON line mode with typed outcomes and honest exit codes.

---

## 15. Comparison targets (research these)

Already studied from source in this project:

**Claude Code v2.1.88** — leaked `cli.js.map`, ~1,900 files. Single
async-generator loop, 10 terminal states, unlimited turns by default. Only
~1.6 % of the codebase is model-decision logic; the rest is harness. Prompt is
500+ composed strings split at a dynamic boundary with a *global* cache scope
shared across customers. Five-stage context pipeline. `StreamingToolExecutor`
starts a tool as soon as its JSON finishes parsing, while the model is still
streaming. `ToolSearch` exists to keep MCP schemas out of the cache prefix.
Stop hooks can refuse completion. Subagents background by default, depth 5,
exactly one handback call. 27 hook events, 7 permission modes.

**OpenCode V2** — every tool call forked into its own fiber immediately, so a
step's tools run concurrently. Compaction precomputed 60,000 tokens before the
ceiling, 15,000 tokens kept verbatim, re-injected as a checkpoint block.
`SHRINK_STEPS [0.85, 0.7, 0.5, 0.35]` overflow recovery. Snapshot and revert via
a shadow git content-addressed tree. Permissions last-match-wins with free-text
correction. ~278 provider adapters.

**Hermes Agent v0.23.4** — 20+ named phase modules behind a signature-reflected
state contract. Verify-on-stop with the held answer retained across budget death.
Tiered prompt `stable → context → volatile` for caching. Per-model guidance gated
by measurement (Nemotron excluded after an A/B, p = 0.14). Progressive tool
disclosure plus window-scaled tool budgets plus disk spillover with a
1,500-char preview. Deterministic prune then LLM iterative-merge summary plus a
post-compaction handoff marker. 12-remedy typed recovery ladder with a visible
5-cycle countdown. Failures become instructions: an unknown tool returns the
valid catalogue; escalation at 2 and 5 identical failures.

**Not yet studied — required for this research:** Aider (tree-sitter repo map
with PageRank context selection), Codex CLI (Rust), Gemini CLI, Crush,
Cursor Composer, Amp, Cline, Roo Code, Continue, Windsurf, OpenHands, Goose,
Devin. Also: sandboxing state of the art (Landlock, gVisor, microVM, Seatbelt),
and coding-agent evaluation (terminal-bench, SWE-bench Verified), including how
each agent measures itself.

---

## 16. Research questions to answer

1. **Context economics.** What is the optimal prompt-compilation strategy when
   the prefix is rebuilt every step? Compare immutable-segment compilation with
   explicit cache scopes against Vikram's per-step assembly. Quantify the cost
   difference on a 30-step, 120k-token session.

2. **Durability.** What is the minimum design that gives crash-resume and
   message-boundary rewind in one mechanism? Evaluate content-addressed
   transcripts plus shadow-git snapshots against an append-only event log.

3. **Tool economics.** At what number of tools does schema cost dominate, and
   what is the best discovery interface — search meta-tool, per-family
   activation, or embedding-based routing? Give measured numbers where possible.

4. **Autonomy.** Which harness mechanisms actually produce "keeps going"
   behaviour, ranked by evidence: verification veto, failure-as-instruction,
   recovery ladders, step budgets, stop hooks? What is missing from a system
   that already has the first four?

5. **Concurrency.** Per-fiber tool execution (OpenCode) versus
   conflict-lane batching (Vikram, Claude Code) — which produces better
   wall-clock latency without corrupting state, and what is the right
   safety predicate?

6. **Multi-agent.** Is worktree isolation required, or is a read-only
   coordinator plus serialized writes sufficient? What does result merging need
   to look like so a parent actually benefits from a child?

7. **Verification quality.** How do you verify without a build manifest, and how
   do you avoid the verification gate becoming ritual? Compare evidence ledgers,
   diff-versus-claim analysis, and test-selection heuristics.

8. **Sorry — 8.** Provider abstraction. What must a request struct carry for
   a single code path to serve Anthropic, OpenAI, Gemini, and local models
   without per-provider hacks, and what should fail closed versus open?

9. **Dead weight.** What is the decision rule for cutting 123,000 lines that are
   real code but unreachable from any hot path?

---

## 17. Hard constraints

- **Language:** Rust, edition 2024, minimum rust-version 1.89. Single binary
  plus a supervisor daemon.
- **Local-first.** No mandatory cloud service. SQLite is the store.
- **Terminal-first.** TUI is the primary interface; CLI and JSON line mode are
  first-class for scripting.
- **Provider-agnostic.** Must work with OpenAI-compatible endpoints, Anthropic,
  and local models. Quality must not depend on one model.
- **Build machine:** 15 GB RAM. Workspace-wide builds must run with `-j 1`;
  parallel linking is OOM-killed. Test and clippy gates exclude the vendored
  `wavo` crate and use `--no-deps`.
- **Legal:** no copying leaked source. Mechanisms may be reimplemented from
  observed behaviour and public documentation only.

---

## 18. Deliverable expected from this research

A target architecture document that:

1. States the smallest set of structural changes that would make Vikram
   measurably better on the questions in section 16.
2. For each change: the requirement it satisfies, the mechanism, the failure
   mode it introduces, and how it would be measured.
3. Explicitly ranks changes by impact per unit of work.
4. Names what to delete.
5. Refuses to recommend anything the constraints in section 17 forbid.
