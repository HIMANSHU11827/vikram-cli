# 04 — Gateway v2, Desktop, Continuous Perception & Safety

VIKRAM v3 consolidates every user-facing surface and external integration behind a single **Gateway v2 Control Plane**, pairs it with **subsumptive continuous computer/browser perception**, and enforces a **4-layer defense-in-depth safety lattice** backed by **whole-turn Git snapshots**.

---

## 1. Unified Gateway v2 Control Plane

Every surface—terminal, desktop, browser, headless cron, chat bridge, or editor ACP client—is a thin protocol client of Gateway v2 (`vikram-gateway-v2`). No surface embeds its own agent loop, tool runner, or memory store.

### Core Protocol Surface
- **`POST /v2/submit`**: Enqueues turns, approval decisions, `/undo` / `/rewind` commands, and human "Take Control" signals into the kernel's `SessionInbox` with idempotency keys.
- **`GET /v2/events` (SSE)**: Streams typed, ordered kernel events (token deltas, tool lane transitions, Blackboard updates, safety prompts, perception frames, receipts) with `Last-Event-ID` resume support.
- **JSON-RPC 2.0**: Bidirectional transport for ACP (`vikram-acp`), local IPC sockets, and `vikram-desktop` Tauri commands.

```mermaid
flowchart LR
    TUI["vikram TUI (vikram-tui-v2)"] <--> GW["Gateway v2 (/v2/submit + /v2/events SSE + JSON-RPC)"]
    DESK["vikram-desktop (Tauri 2)"] <--> GW
    WEB["Web UI (/web)"] <--> GW
    CRON["Cron / Heartbeats / Webhooks"] --> GW
    CHAT["Chat Channels (Telegram, Slack, Discord)"] <--> GW
    ACP["IDE / Editor (ACP)"] <--> GW

    GW <--> KERNEL["Single Rust Kernel (vikram-kernel / vikram-runtime)"]
    GW <--> MCP["Pooled MCP Registry (stdio + Streamable HTTP)"]
```

### Tauri 2 `vikram-desktop` Migration Roadmap (Legacy v1 Crates -> Gateway v2)

Legacy v1 surfaces (`vikram-gateway`, `vikram-tui`, `vikram-companion`, and direct in-process `vikram-desktop` bindings) are migrated onto Gateway v2 in four clean phases:

| Phase | Scope | Target Crates | Outcome |
| :--- | :--- | :--- | :--- |
| **Phase 1: Protocol Parity** | Expose `/v2/submit`, `/v2/events` SSE, and typed approval/rewind events. | `vikram-gateway-v2`, `vikram-contracts` | Single canonical event schema across all clients. |
| **Phase 2: Thin Client Cutover** | Switch `vikram` TUI and `/web` to Gateway v2; deprecate `vikram-tui` / `vikram-gateway` v1 paths. | `vikram-tui-v2`, `vikram-cli` | `vikram` and `vikram web` share identical live session state. |
| **Phase 3: Tauri 2 `vikram-desktop`** | Replace embedded v1 runtime calls in `vikram-desktop` and `vikram-companion` with a managed Gateway v2 sidecar/attach client. | `vikram-desktop`, `vikram-companion`, `vikram-companion-overlay` | Desktop UI renders SSE streams, Blackboard Inspector, and "Take Control" overlay without owning kernel state. |
| **Phase 4: Legacy Crate Retirement** | Remove duplicate v1 loop/state glue once all surfaces run on Gateway v2. | `vikram-gateway` (v1), `vikram-tui` (v1) | Zero duplicated runtime or tool-dispatch codepaths. |

---

## 2. Continuous Computer & Browser Use

VIKRAM v3 replaces slow "screenshot -> think -> click -> screenshot" polling with **Loop 4 (Continuous Perception & Subsumptive Safety)**:

- **Live 4 FPS / Change-Gated Frames**:
  - **Desktop (Wayland)**: Captures via `grim -c -l 0` at up to 4 FPS; forwards frames only when perceptual damage/diff exceeds threshold.
  - **Browser**: Streams viewport + compact accessibility/DOM deltas over Chrome DevTools Protocol (CDP).
- **`<15ms` Layer-0 Reflex Safety Probe**:
  - Runs deterministically before every synthetic pointer/keyboard event.
  - Checks active window class, URL origin, sensitive field heuristics (password/auth/sudo/banking), and screen-bounds confinement in `<15ms`.
  - Vetoes unsafe synthetic actions immediately without waiting for LLM reasoning.
- **Hardware Preemption & "Take Control" Handoff**:
  - Physical `Esc` key or mouse movement triggers an immediate hardware preempt, pausing synthetic input and handing control cleanly to the human operator.
  - When the human finishes, `/v2/submit` resumes the session with the updated live frame delta.

```mermaid
sequenceDiagram
    participant C as Capture (grim / CDP)
    participant L0 as Layer-0 Reflex Probe (<15ms)
    participant K as Cognitive Loop
    participant H as Human (Esc / Mouse)

    C->>K: Change-gated frame delta (<= 4 FPS)
    K->>L0: Propose click/type action
    alt Safe target
        L0-->>C: Execute synthetic input
    else Protected window / URL / sudo prompt
        L0-->>K: Veto (<15ms) + Safety Event
    end
    H->>L0: Physical Esc or Mouse Move
    L0-->>K: Immediate Preempt -> "Take Control" State
```

---

## 3. 4-Layer Safety Lattice & Git Time-Travel

Every potentially side-effecting action passes through a strict **4-Layer Safety Lattice** before execution:

```mermaid
flowchart LR
    ACT["Proposed Action"] --> L1["1. Permission Lattice (deny > ask > allow)"]
    L1 -->|deny| BLK["Block Immediately"]
    L1 -->|ask| USR["Approval Broker + Fingerprint"]
    L1 -->|allow| L2["2. Bash AST Analyzer"]
    USR -->|Approved| L2
    L2 -->|Obfuscated / Unsafe AST| BLK
    L2 -->|Parsed Safe| L3["3. bwrap OS Sandbox (NS, FS, Net)"]
    L3 --> L4["4. Fast Speculative Classifier (Output / Anomaly)"]
    L4 --> EXEC["Commit & Record Receipt"]
```

| Layer | Mechanism | What It Stops |
| :--- | :--- | :--- |
| **1. Permission Lattice** | Precedence `deny > ask > allow` over canonical paths, tool names, and Blackboard `Approval Rules`. | Unauthorized writes to protected paths (`.env`, SSH keys, system dirs) or disallowed tools. |
| **2. Bash AST** | Tree-sitter/AST inspection of shell commands before execution (no raw regex-only filtering). | Command injection, hidden subshells, destructive `rm -rf`, unparsed pipe-to-shell patterns. |
| **3. `bwrap` OS Sandbox** | Bubblewrap (`bwrap`) Linux namespace isolation (read-only root, scoped writable workspace/worktree, optional network namespace). | Path traversal, unintended host mutation, and unleased filesystem access. |
| **4. Fast Speculative Classifier** | Lightweight low-latency classifier scoring high-risk commands/outputs and anomalous trajectories. | Subtle exfiltration, prompt-injected tool arguments, and policy drift. |

### Whole-Turn Git Snapshots (`/undo`, `/rewind`)
Before any mutating turn begins, the kernel captures an atomic Git snapshot reference (`HEAD` + index/untracked tree object) without polluting the user's visible commit history:
- **`/undo`**: Reverts the most recent turn's filesystem changes and records a compensation marker in Episodic memory.
- **`/rewind [turn_id]`**: Restores the workspace to any prior turn's snapshot and re-syncs the Blackboard `Plan` and `Path Leases`.
