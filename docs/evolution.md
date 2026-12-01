# VIKRAM Self-Evolution Engine

> **Partial** — the crate is real (21,173 lines, 193 tests green) and the learning loop is wired into the turn path, but only the learning loop and the hourly self-check run on their own; every other engine needs `vikram evolution` or a config opt-in, and three have no caller at all.
> Verified against `101895d` on 2026-11-27.

A native subsystem (`crates/vikram-evolution`) providing autonomous self-management and evolution capabilities.

## Does it learn from real sessions today?

Yes, and this is the part worth knowing precisely:

- Every turn that **used tools, failed, produced errors, or contained a detected correction** is
  recorded as an `Experience` row in `~/.vikram/evolution.db` (`vikram-runtime/src/learning.rs`
  `on_turn_end`, called from `turn::finish`).
- A **heuristic** reflector (no model in the loop) turns that into proposals: a user correction →
  an `AddMemory` proposal; a failure → `RecordIssue`; a reusable clean success → `CreateSkill`.
- **What it changes depends on the policy, and the default is `approval`.** Under the default,
  nothing changes: proposals queue in `~/.vikram/learning.json` and wait for
  `vikram learning approve <id>`. Set `runtime:learning_memory_policy` to `auto` and correction-derived
  memory facts are written and then recalled into future turns. Skills are never auto-created.
- Three repeated failed verifications with the same signature raise a proposal rather than silently
  retrying.
- A model-driven background review of the transcript runs only when `learning_review_every > 0`
  (default `0`, i.e. off) — the paid half is opt-in.

So: it records every qualifying turn and it can improve remembered facts. It does not rewrite its own
code, pick a different model, or promote a skill without a human. `self_config` can write exactly
three keys — `context:memory_budget_tokens`, `runtime:learning_memory_policy`,
`runtime:learning_skill_policy` — and refuses everything else.

## Learning Lifecycle

Experience -> Observation -> Reflection -> Evaluation -> Knowledge Extraction -> Storage -> Retrieval -> Improvement -> Verification.

## Autonomous Self-Evolution Subsystems

### Core learning (live on the turn path)
- `ExperienceCollector`: structured experience records with redaction and privacy gating.
- `LayeredMemory`: multi-layer memory (working/episodic/semantic/procedural/user/project/agent/shared) with dedup, conflict handling, provenance, consolidation.
- `ReflectionEngine`: heuristic (and pluggable) reflector producing structured `LearningProposal`s; async job queue with recovery.
- `SkillEvolution`: create/improve/rollback/version skills on disk with injection scanning.
- `HiveLearning`: collaboration lesson recording — wired: `hive_run` records a lesson per run and injects the hive's 3 most recent lessons into each participant's context.
- `OptimizationEngine`: GEPA-inspired candidate generation, evaluation, Pareto selection, promotion/rollback.
- `Dashboard`: aggregate learning metrics.

### Self-* engines — durable, partially real, mostly dormant

All ten exist as code and persist their state to `evolution.db`. What separates them is whether
anything calls them. `docs/evolution-surface.md` carries the per-engine table; the summary:

| Engine | Live today? | What it actually does |
|---|---|---|
| `SelfAwarenessEngine` | Scheduled cycle refreshes the model | persists a self-model built from store tallies + compiled-surface declarations; provider status is `Unknown`, never probed; nothing acts on the model yet |
| `SelfConfigurationEngine` | Reachable via MAPE-K / CLI | durable change history; `applied` is true only when a host `ConfigSurface` accepts the key (runtime accepts 3) |
| `SelfAdaptationEngine` | Scheduled cycle (`auto_cycle`) | detection reads real metrics; one action is real (`ConsolidateMemory`), the rest become `record_issue` proposals |
| `SelfImprovementEngine` | Hourly self-check (every 24th tick) | executes the top `AnalysisReport` opportunity for real; other kinds record intent |
| `SelfDevelopmentEngine` | CLI `develop*` (operator-driven) | 14-stage lifecycle over recorded store evidence; **runs no build tooling** and cannot modify source; test stages fail honestly without recorded evidence |
| `SelfEvaluationEngine` | CLI + optional `auto_benchmark` | benchmarks over recorded experiences; nothing creates new benchmarks |
| `SelfRecoveryEngine` | CLI `recover` + boot drain | snapshots (state fingerprints + live memory rows + captured config values + git HEAD), drift detection, `rollback_skill_version` (new head `SkillVersion`, `Completed`) and `restore_memory_state` (rewrites the snapshot's live memory set in one transaction, `Completed`) are real; with a `ConfigSurface` attached (runtime + CLI), `rollback_change` delegates to the config engine's rollback and `restore_configuration` writes captured values back (`Completed`/`Failed` honestly); `SKILL.md` materialization stays with `skill-rollback`; `restore_source` is real but non-destructive — it runs `git worktree add --detach` at the snapshot's recorded commit (and repo toplevel) into a temp dir, recording `Completed` with the worktree path; the live tree is never touched and checkout/revert stays the operator's call |
| `MapekLoop` | CLI `cycle` + optional `auto_cycle` (default off) | bounded monitor→analyze→plan→execute; remediation limited to what the engine owns |
| `AutonomyManager` | Live (producer + CLI) | the learning pipeline raises durable approval requests; `approve`/`reject` decide them; nothing auto-approves |
| `ConversationalControl` | CLI `vikram evolution ask` | store-backed answers, keyword/phrase matching — not a general question-answerer |

## MAPE-K Architecture

The autonomous system follows the MAPE-K feedback loop:

**Monitor**: Observe runtime health, resources, model/provider status, execution outcomes, failures, and performance.

**Analyze**: Understand what is happening, identify weaknesses, detect anomalies, compare expected vs actual behavior, and determine possible improvements.

**Plan**: Generate possible solutions, compare benefits and costs, estimate risks, choose the most suitable action, and define success criteria.

**Execute**: Change configurations through the host's `ConfigSurface`, adapt workflows, improve
skills, and re-queue reflection that failed. What it may change is deliberately narrow: the
runtime accepts three keys (`context:memory_budget_tokens`, `runtime:learning_memory_policy`,
`runtime:learning_skill_policy`) and refuses everything else, and source modification reached
through the choke point every edit already passes — the sandbox and the policy floor — not
through the evolution engine itself.

**Knowledge**: Store decisions, outcomes, maintain the self-model, maintain learning history, and preserve useful operational knowledge.

## Autonomy Levels

These are the engine's declared levels (`autonomy.rs` classifies actions into them). Only the parts
marked *live* actually reach anything.

**Level 1 - Automatic**: Allow appropriate reversible operations without asking the user (low-risk runtime settings, context optimization, internal workflows, verified learning records, diagnostics, skill drafts). *Model routing is listed here as a goal, not a shipped behaviour: `select_model_for_task` (`crates/vikram-evolution/src/self_config.rs`) has no production caller and picks by substring over a caller-supplied list, so it is not wired.*

**Level 2 - Controlled Development**: Allow autonomous development in an isolated environment (create tools, modify skills, develop integrations, change workflows, modify source code, run tests, review changes, prepare validated updates). Require approval before merging consequential changes. *Not built: `SelfDevelopmentEngine` records the 14 stages and reviews store evidence, but runs no build tooling and its `modify_source_code` only creates a project record. No branch, no workspace, no test run.*

**Level 3 - Approval Required**: Require explicit authorization for sensitive operations (security policies, permissions, secrets, disabling protections, destructive data operations, major architecture migrations, production deployment, irreversible operations, changes exposing user data). *Live as a producer: the learning pipeline raises durable approval requests for skill proposals, and `vikram evolution approve|reject` decide them.*

## Integration

`RuntimeInner.evolution` holds a `Mutex<EvolutionEngine>` opened at `~/.vikram/evolution.db` with skills root `~/.vikram/skills`. Access via `RuntimeHandle::evolution()`.

The evolution engine integrates with:
- Main Vikram runtime (sessions, agents, tools, MCP, skills, context, memory) — live on the turn path
- Planning and task execution systems — no integration point exists
- Provider and model management — no caller; model selection is not wired
- Agent/bot/hive collaboration — hive lessons are live; per-bot self-configuration is not
- Permission system (respects mandatory floor) — the engine has no permission surface at all: it cannot grant, widen or re-interpret a permission, which is why it is safe and also why it cannot develop code

## Security

- Secret redaction in `redact` module.
- Prompt-injection scanning for stored/learned content.
- Agent scope isolation enforced by scope strings.
- No automatic global promotion; proposals require approval where flagged.
- Security policies cannot be weakened through autonomous changes — structurally, not by check:
  the `ConfigSurface` allowlist is three keys and a literal list, so there is no code path from the
  engine to a permission, provider, model or tool setting.
- Mandatory floor cannot be widened by evolution.
- The scheduler that can mutate state (`auto_cycle`) is **off by default**, and every proposal it
  produces still passes the ordinary approval gate.
- Audit trail: every proposal outcome is written to `learning.json`'s audit log; every staged
  change to `engine_records`.

## Tests

Verified at `101895d`: **193 tests, 0 failed** (`cargo test -p vikram-evolution`).

- `crates/vikram-evolution/src/**` — 137 inline unit tests.
- `tests/lifecycle.rs` — 15 tests covering the original learning system (experience→reflection,
  skill create/improve/rollback, memory dedup/conflict, agent isolation, hive lessons, Pareto
  selection, redaction/injection, job recovery, regression rollback).
- `tests/autonomous_evolution.rs` — 20 tests over the self-* engines, autonomy management,
  conversational control and the MAPE-K loop.
- `tests/self_trial.rs` — 7; `tests/store_backed_metrics.rs` — 14.