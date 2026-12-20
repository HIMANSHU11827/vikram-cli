# VIKRAM v3 Architecture & Design Specification

**One Rust Kernel, Five Interacting Loops, Unified Surfaces.**

VIKRAM v3 is a durable, local-first autonomous engineering and computer-use runtime built around a single Rust kernel (`vikram-kernel` / `vikram-runtime`) and a unified Gateway v2 control plane. Rather than bolting separate agent loops, desktop UIs, chat bots, and sandbox runners onto ad-hoc scripts, v3 unifies execution, memory consolidation, multi-agent coordination, continuous perception, and safety enforcement into **six architectural layers** driven by **five interacting loops**.

---

## Core Design Thesis

| Pillar | v3 Architecture |
| :--- | :--- |
| **Single Kernel** | One Rust runtime (`vikram`) owns state, leases, write-ahead claims, tool execution, and safety enforcement. |
| **Five Interacting Loops** | Outer Durable Runtime, Dual-Horizon Cognitive, Streaming Concurrent Execution, Continuous Perception & Subsumptive Safety, and Sleep-Time Consolidation & Evolution. |
| **Unified Control Plane** | Gateway v2 (`/v2/submit`, `/v2/events` SSE, JSON-RPC) serves the TUI, Tauri 2 desktop (`vikram-desktop`), Web UI (`/web`), Cron/Webhooks, Chat channels, and ACP without duplicating business logic. |
| **Cache-Safe & Evidence-Gated** | Immutable KV-cache prefixes with trailing-delta injection, empirical sandbox eval gates for compiled skills, and whole-turn Git snapshots (`/undo`, `/rewind`). |
| **Zero-Collision Coordination** | SQLite WAL Blackboard (`Board`), path leases, KV-cache prefix forking for read-only explorers, and isolated Git worktrees for writers. |

---

## Architecture at a Glance

```mermaid
flowchart TB
    S["Layer 6: Unified Surfaces (vikram TUI, vikram-desktop, /web, Chat, ACP)"]
    G["Gateway v2 Control Plane (/v2/submit + /v2/events SSE + JSON-RPC)"]
    P["Layer 5: Continuous Perception & Subsumptive Computer Use (4 FPS + <15ms Probe)"]
    H["Layer 4: Zero-Collision Hive & Board (SQLite WAL, Path Leases, Worktrees)"]
    C["Layer 3: Dual-Horizon Cognitive Loop (Fast Inner + Stall Monitor + H=2 Lookahead)"]
    M["Layer 2: Sleep-Time Memory & Evidence-Gated Skills (4-Store Fabric + Dreamer)"]
    K["Layer 1: Durable Kernel & Safety (4-Layer Lattice, bwrap, Git Snapshots, WAL)"]

    S --> G
    G --> P
    G --> H
    H --> C
    C --> M
    M --> K
    P --> K
```

---

## Document Index

| Document | Scope |
| :--- | :--- |
| **[01-architecture-and-5-loops.md](./01-architecture-and-5-loops.md)** | The 6-Layer Unified Architecture and detailed Mermaid flowcharts for all 5 Interacting Loops. |
| **[02-tools-skills-plugins-mcp.md](./02-tools-skills-plugins-mcp.md)** | Windowed ACI tools, CAS spill (`output.read`), 3-lane dispatch, `code.execute`, `tools.search`, `SKILL.md` vs. `skill.compile`, 27-point hooks, `wasmi` plugins, and Gateway-pooled MCP. |
| **[03-board-agents-bots-hives-memory.md](./03-board-agents-bots-hives-memory.md)** | SQLite WAL Blackboard, Ephemeral Agents vs. Permanent Bots vs. Collaborative Hives, KV-cache prefix forking, Git worktrees, and the 4-Store Memory Fabric (`Dreamer`). |
| **[04-gateway-desktop-perception-safety.md](./04-gateway-desktop-perception-safety.md)** | Gateway v2 protocol, Tauri 2 `vikram-desktop` migration roadmap, 4 FPS continuous perception, `<15ms` Layer-0 reflex probe, 4-layer safety lattice, and Git time-travel. |
| **[05-lifecycle-playbook.md](./05-lifecycle-playbook.md)** | Complete 20-item Decision & Lifecycle Playbook and exact Use / Create / Reuse / Delete / Update / Upgrade matrices for every VIKRAM primitive. |

---

## CLI Quickstart

All user-facing and daemon entrypoints are invoked through the `vikram` binary:

```bash
# Launch the interactive terminal UI (connects to or auto-starts Gateway v2)
vikram

# Run kernel, sandbox (bwrap), SQLite WAL, provider, and MCP health diagnostics
vikram doctor

# Start Gateway v2 with the browser-based Web UI served at /web
vikram web

# Run the headless Gateway v2 control plane (SSE, JSON-RPC, Cron, Webhooks, ACP)
vikram serve
```

### Common Operational Flags

```bash
# Attach TUI to an already-running Gateway v2 instance
vikram --attach http://127.0.0.1:4096

# Run a single non-interactive turn with JSON event streaming
vikram run --json "Audit crates/vikram-kernel for lease leaks"

# Inspect or roll back whole-turn Git snapshots
vikram rewind --list
```
