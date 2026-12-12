# Extension surfaces — which one when

Vikram has five ways to add capability, plus three ways to delegate work. They are not
interchangeable; picking the wrong one produces either a tool that should have been text, or a
skill that needed to be code.

## The five extension surfaces

| Surface | What it is | Use when |
|---|---|---|
| Context files (`AGENTS.md`, `SOUL.md`, `INSTRUCTIONS.md`, `MEMORY.md`) | Static prose the agent always sees | The guidance is *text* — persona, house rules, facts. Cheapest option; no versioning, no logic. |
| Skills (`SKILL.md`, `vikram skills`) | Versioned procedures/know-how the model loads on demand | You want to teach a *way of working* — a checklist, a domain procedure — without adding a capability. A skill cannot do anything a tool cannot; it makes the agent better at using what exists. |
| Tools (built-in `~130`, `tools/*.rs`) | Functions the model calls mid-turn | The capability should be **invoked by the agent automatically** while solving a task. Only ~40 ride the default request; `tools.search` discovers the rest and sticky-activates what gets used. |
| Plugins (`vikram plugin`, wasm/process tiers) | Out-of-process or sandboxed code on the runtime's 10 stage points and 18 hook events | You need **code that runs around** the agent — logging, gating, transforming payloads, custom stages — especially something untrusted (wasm, permission-scoped) or that must survive runtime upgrades. Plugin = lifecycle hooks; tool = model-callable function. |
| MCP (`vikram mcp`) | External tool servers (GitHub, databases, browsers…) | The capability **already exists as an MCP server** — don't reimplement it as a Vikram tool, just connect it. Tools appear as `mcp.{server}.{tool}` and are reachable via `tools.search`. |

Decision rule: **text → context file; procedure → skill; capability the model picks → tool;
code around the runtime → plugin; someone else's server → MCP.**

## Delegating work — bot vs hive vs worker vs ticket vs kanban

| Surface | What it is | Use when |
|---|---|---|
| `spawn_worker` | Detached background job in this session's tree | One-off background work you collect later (`worker.collect`). |
| `bot.run` | One saved bot persona (`bot.create` first) in its own session | A **recurring specialist** — the bot's soul/role apply every turn and it keeps its own memory across sessions. |
| `hive.create` + `hive.add_member` + `hive.delegate` | A named roster of bots fanned out on one task | **Several bots at once**, or a standing group. `hive.delegate agent=<bot>` hits one member; the brief must stand alone. Cap: 8 targets per call. |
| `ticket.*` | Shared multi-agent work record — messages, participants, assignments | **Teamwork**: several agents/bots coordinate on one job and need a shared room + audit trail. Staffing verbs (`add_participant`, `assign`) are admin-gated. |
| `kanban.*` | Claimable queue card (`todo→ready→claimed→done`, `depends_on`, `assignee`) | **Queue**: work waits for whoever's free; a running daemon dispatches unassigned/`daemon`-assigned ready cards as agent turns. |

Simple rule: **teamwork → ticket, queue → kanban, one specialist → `bot.run`, a group → hive,
detached background → `spawn_worker`.**

## Planning and parallelism

- **Plan posture** (`/permissions plan`) is read-only: the agent investigates and emits its
  plan via `update_plan` (which *is* allowed in plan mode — session state, not a world mutation).
  Plan when the cost of a wrong path is high (multi-file, ambiguous, irreversible) or the work
  outlives the conversation; skip it for single obvious actions, exploratory questions, and
  fully-specified tasks.
- **Parallel batching**: independent calls belong in one round — the runtime fans them across
  conflict lanes (reads and path-free commands parallel, same-path calls serialize, builds/tests
  share one lane per tree, VCS commands share one, ceiling 8 in flight). Dependent calls wait for
  the last result.

## Self-improvement

Vikram's evolution surfaces (`vikram evolution`, skills versioning, benchmarks) are
**operator-gated**: the agent proposes, it does not self-modify. Evolution cycles never run
unprompted.
