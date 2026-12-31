# docs/v2 — Document Index and Status Map

Every v2 design record on `v2/agent-loop-redesign`, with what it is and whether it matches
the current tree. Read [`00_ARCHITECTURE_A_TO_Z.md`](00_ARCHITECTURE_A_TO_Z.md) first for the
as-built architecture; read [`02_EXECUTION_ROADMAP.md`](02_EXECUTION_ROADMAP.md) for the
current state and what remains.

Status legend:

* **As-built** — describes code that exists and is wired today.
* **Increment record** — point-in-time record of one implemented change; implementation
  details are accurate, but later increments may have superseded its "remaining work"
  sections (noted per row).
* **Historical target** — design target from before implementation; kept for rationale.
  Code differs; the as-built doc wins.

| Doc | Title | Status | Notes |
|---|---|---|---|
| [00](00_ARCHITECTURE_A_TO_Z.md) | Architecture A-to-Z | **As-built** | Rewritten 2026-12-18 against the real 10-crate tree. |
| [01](01_AGENT_LOOP_SPEC.md) | Agent loop & kernel spec | **Historical target** | Pseudocode names predate code; see the as-built mapping banner at the top. |
| [02](02_EXECUTION_ROADMAP.md) | Execution roadmap & cutover | **As-built plan** | Current verified state + Phase 4 remaining work. |
| [03](03_TOOLS_MCP_SKILLS_GATEWAY_SPEC.md) | Tools/MCP/Skills/Gateway/Plugins spec | **Historical target** | Target design (rmcp, monty, WASI, 13 tools); as-built differs — see banner. |
| [04](04_CONFINEMENT_MODES.md) | Confinement modes design | **Increment record + design** | Approved design; `docker` fails closed (not implemented). Gated-spawner list updated. |
| [05](05_MINIMAX_CODE_COMPARISON.md) | MiniMax Code comparison (gap map) | **Increment record** | Gap statuses updated for A11/A15/A28; points here for the doc map. |
| [06](06_TOOL_ERROR_TAXONOMY.md) | Tool error taxonomy | **Increment record** | As-built. |
| [07](07_TUI_RENDER_BUDGET.md) | TUI render budget | **Increment record** | As-built (50 ms streaming budget). |
| [08](08_RELEASE_PROVENANCE.md) | Release provenance & compatibility | **Increment record** | As-built for legacy release scripts; still applies until Phase 4 packaging wave. |
| [09](09_CLI_STREAM_JSON.md) | CLI stream-JSON output | **Increment record** | As-built. |
| [10](10_SHELL_DEADLINE_AND_OUTPUT_CAP.md) | Foreground shell deadline & output cap | **Increment record** | As-built. |
| [11](11_ACP_PARITY_AND_EXTENSIONS.md) | ACP parity & namespaced extensions | **Increment record** | As-built in `vikram-acp`; gateway-v2 ACP builds on it. |
| [12](12_TUI_QUEUE_AND_RUNTIME_INSPECTOR.md) | TUI queue panel & inspector assessment | **Increment record** | A11 "skipped" note is superseded — see 29. |
| [13](13_APPROVAL_FINGERPRINT_BROKER.md) | Approval fingerprint broker | **Increment record** | As-built. |
| [14](14_CANONICAL_PROTECTED_PATHS.md) | Canonical protected-path service | **Increment record** | As-built. |
| [15](15_STUCK_DETECTION_SIGNALS.md) | Wider stuck detection signals | **Increment record** | As-built (8 shapes). |
| [16](16_SAFETY_TELEMETRY_AND_VERIFICATION_PROVENANCE.md) | Safety telemetry & provenance | **Increment record** | Loop side as-built; CLI report wiring landed in 22. |
| [17](17_POST_APPROVAL_REVALIDATION.md) | Post-approval revalidation (TOCTOU) | **Increment record** | Tool-layer binding as-built; loop handoff still open. |
| [18](18_ATOMIC_EFFECT_JOURNAL.md) | Atomic effect journal | **Increment record** | As-built. |
| [19](19_DURABLE_GOAL_CONTRACT.md) | Durable goal contract | **Increment record** | Contract + full loop wiring as-built (see "As-built wiring"). |
| [20](20_PROVIDER_STREAM_OWNERSHIP.md) | Provider stream ownership | **Increment record** | As-built. |
| [21](21_MODEL_AWARE_CONTEXT_BUDGET.md) | Model-aware context budget | **Increment record** | Resolver as-built; live wiring landed in 23. |
| [22](22_CLI_SAFETY_REPORT_WIRING.md) | CLI safety report wiring | **Increment record** | As-built. |
| [23](23_MODEL_CONTEXT_WINDOW_WIRING.md) | Model context window wiring | **Increment record** | As-built. |
| 24 | *(unused number)* | — | Numbering gap; no document exists. |
| [25](25_TUI_DOCTOR_PANEL.md) | TUI doctor panel | **Increment record** | As-built; `vikram-os` adapter wired. |
| [26](26_ACP_NAMESPACED_SAFETY_EXTENSION.md) | ACP namespaced safety/goal/queue | **Increment record** | As-built; gateway-v2 goal status wired for `vikram-os acp`. |
| [27](27_APPEND_ONLY_TRANSCRIPT.md) | Append-only session transcript | **Increment record** | Kernel-only; loop/CLI still use `session_state` snapshots. |
| 28 | *(unused number)* | — | Numbering gap; no document exists. |
| [29](29_TUI_RUNTIME_INSPECTOR.md) | TUI unified runtime inspector | **Increment record** | Now 7 surfaces incl. Goals (updated). |
| [30](30_LOCAL_PROFILES.md) | Local profiles (`--profile`) | **Increment record** | As-built. |
| [31](31_SESSION_REPORTS.md) | Per-session reports | **Increment record** | As-built. |
| [32](32_SESSION_EXPORT.md) | Session export bundle | **Increment record** | As-built. |
| [33](33_INTENT_LAYER_AND_CRITIC.md) | Task-intent layer & completion critic | **As-built** | New 2026-12-18. |
| [34](34_SESSION_RESUME_RETRIEVAL.md) | Session-resume retrieval hook | **As-built** | New 2026-12-18. |
| [35](35_AUTO_TRIGGER_LIFECYCLE_REDESIGN.md) | Auto-trigger capability lifecycle redesign | **Design proposal** | New 2026-12-18; not implemented yet. |
| [36](36_OPENCODE_PARITY_A_TO_Z.md) | OpenCode parity pass: config, MCP, agents, commands, permissions, formatter, LSP, skills, plugins | **Increment record** | Updated 2026-12-30; implemented surfaces plus documented remaining gaps. |
| [37](37_OPENCODE_PARITY_WORKLIST.md) | OpenCode → Vikram parity worklist | **Gap analysis / worklist** | 2026-12-30; prioritized P0–P3 build/redo/fix list from source comparison. |

## Related A-to-Z documents outside `docs/v2/`

* [`docs/architecture/VIKRAM-ARCHITECTURE-A2Z.md`](../architecture/VIKRAM-ARCHITECTURE-A2Z.md)
  — v1 (`master` @ `86b19ce`) baseline architecture and research brief. Historical; v2 is
  described in `docs/v2/00_ARCHITECTURE_A_TO_Z.md`.
* [`docs/redesign/00_MASTER_ARCHITECTURE_A2Z.md`](../redesign/00_MASTER_ARCHITECTURE_A2Z.md)
  — v1-to-v2 target redesign proposal derived from that baseline. Several of its proposals
  are implemented on this branch; see the banner at the top of that file.
* `AGENTS.md` — standing instructions, verified state, security and quality gates.
* `HARNESS.md` — v1 workspace overview (pre-v2).
