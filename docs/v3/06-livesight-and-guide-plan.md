# VIKRAM v3.1 — LiveSight & Guide: A-to-Z Feature, Source & Implementation Map

Combines **Freefall** (`walidboulanouar/freefall`) continuous change-gated perception + fast typed decider + safe takeover modes with **Roamies** (`KenKaiii/Roamies`) non-mutating visual screen guidance (`computer.guide`) + background agent inbox (`AgentInbox`), implemented in pure Rust inside VIKRAM v3's existing crates.

---

## 1. A-to-Z Source & Feature Map: Freefall vs. Roamies vs. VIKRAM v3

| Domain | Freefall Source (`src/freefall/`) | Roamies Source (`showcase/`) | VIKRAM v3 Target Crate / Module | Status / Action |
| :--- | :--- | :--- | :--- | :--- |
| **Screen Capture & Change Gating** | `capture/gate.py` (`ChangeGate`, `96x60` luma diff, `2.0s` heartbeat), `capture/capturer.py`, `capture/ring.py` | `tauri/src-tauri/src/snapshot.rs`, `sidecar/looknote.mjs` | `vikram-tools/src/computer.rs`, `viewport.rs` | **Port `ChangeGate`** (`96x60` luma diff + 2s heartbeat) into 4 FPS desktop stream |
| **Fast Typed Decider** | `decide/base.py` (`Decider`, `Question`, `Answer`), `decide/local.py`, `decide/structured.py` | `sidecar/route.mjs`, `sidecar/effort.mjs` | `vikram-loop/src/decider.rs` | **Add `FastDecider`** + `LocalHeuristicDecider` (`StepDone`, `NeedsReplan`, `RiskCheck`, `AddressedToAgent`) |
| **Planner & Streaming Execution** | `brain/loop.py`, `brain/prompt.py`, `brain/stream_guard.py` | `sidecar/sidekick.mjs`, `sidecar/reply.mjs` | `vikram-loop/src/{turn.rs, step.rs, streaming_executor.rs}` | **Already native** in V3 (`StreamingToolExecutor` + `StallMonitor` + `H=2` lookahead); wire `FastDecider` |
| **Operating Modes & Preemption** | `safety/killswitch.py`, `act/interrupt.py`, `Dry-run` / `Guide` / `Background` / `Drive` | `tauri/src-tauri/src/tap.rs`, `sidecar/safety.mjs` (`HANDS_OFF`) | `vikram-tools/src/computer.rs` (`TakeControlGuard`, `Layer-0 Reflex`) | **Add `ComputerControlMode`** (`DryRun`, `Guide`, `Background`, `Drive`) |
| **Visual Screen Guidance / Draw** | `draw.py`, `point/gestures.py`, `point/dexter.py` | `sidecar/draw.mjs`, `sidecar/pointing.mjs`, `roamies/{ink.js, ink3d.js, jarvis.js}` | `vikram-tools/src/computer.rs` (`computer.guide`) + `vikram-gateway-v2` | **Add `computer.guide`** (`Ring`, `Rect`, `Callout`, `Clear`) + `/v2/guide` overlay state |
| **Background Agents & Inbox** | `tasks/routines.py`, `server/routines.py` | `sidecar/agents.mjs` (`agentNews`, `newsText`, `canNudge`), `sidecar/agentrun.mjs` | `vikram-hive/src/inbox.rs`, `subagent.rs`, `hive.rs` | **Add `AgentInbox`** (`told` tracking, `collect_untold_news`, `format_news_prompt`) |
| **Memory & Skill Extraction** | `app_notes.py`, `catalog.py` | `sidecar/brain.mjs` (`foldPrompt`, `FACT_RULES`), `sidecar/skills.mjs` | `vikram-memory/src/{dreamer.rs, graph.rs, skill_compiler.rs}` | **Already superior** in V3 (`Dreamer` 4-phase + ACT-R + `SandboxedSkillEvaluator`) |
| **Safety & Sandboxing** | `safety/gate.py`, `safety/egress.py`, `safety/acting.py` | `sidecar/safety.mjs`, `hands-linux/roamies-hands` | `vikram-sandbox`, `vikram-policy`, `vikram-tools/src/bash_ast.rs` | **Already native** in V3 (`bwrap`, `Layer-0..4`, `HookPoint27`) |
| **Voice & Audio** | `audio/{early.py, vad.py, stt.py, voice.py}` | `tauri/src-tauri/src/{voice.rs, voice-win}`, `sidecar/{speech.mjs, speaker.mjs, fish.mjs}` | `vikram-voice` (future post-V3 wake-word milestone) | Tracked in Roadmap |
| **MCP & Tools** | `mcp/__init__.py` | `sidecar/mcp.mjs`, `sidecar/tools.mjs` | `vikram-tools`, `vikram-gateway-v2` (`McpPool`) | **Already native** in V3 |

---

## 2. Implementation Plan (Parallel Subagent Execution)

1. **Step 1 — `LiveSight ChangeGate` + `ComputerControlMode` + `computer.guide` (`vikram-tools`)**
   - `ChangeGate` with `96x60` RGBA-to-luma downsampler, `diff_score_luma`, `threshold`, and `heartbeat_ms`.
   - `ComputerControlMode` (`DryRun`, `Guide`, `Background`, `Drive`) on `ComputerController`.
   - `ComputerGuideTool` (`computer.guide`) with `Ring`, `Rect`, `Callout`, `Clear` + `GuideOverlayStore` on `ComputerController`.
2. **Step 2 — `FastDecider` (`vikram-loop/src/decider.rs`)**
   - Bounded typed judgment contract (`AddressedToAgent`, `StepDone`, `NeedsReplan`, `RiskCheck`, `TargetChoice`), `FastDecider` trait, and `LocalHeuristicDecider`.
   - Wired into `TurnResult` (`needs_replan` / `decider_summary`) in `vikram-loop/src/turn.rs`.
3. **Step 3 — `AgentInbox` (`vikram-hive/src/inbox.rs`)**
   - `AgentNewsItem`, `AgentNewsKind` (`WaitingApproval`, `Done`, `Failed`), `told: bool` tracking, `collect_untold_news`, `mark_told`, and `format_news_prompt`.
4. **Step 4 — Gateway v2 & Web App Integration (`vikram-gateway-v2`, `vikram-os`)**
   - Expose `/v2/guide` (current screen guide overlays) and `/v2/inbox` (untold background agent news) in `vikram-gateway-v2`, with UI badges in `/web`.
5. **Step 5 — Full Verification, Release Build & GitHub Push**
   - `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` across affected crates, rebuild `/home/himanshu/.local/bin/vikram`, and push `origin/master`.
