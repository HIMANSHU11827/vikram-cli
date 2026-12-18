# Vikram Overview — Architecture & Capabilities

> **Superseded (2026-11-22, figures refreshed 2026-11-24):** this snapshot names
> `vikram-kernel`, which was deleted in `fd929d9`; the workspace is now **21
> crates (320 Rust files, 301,839 Rust lines)**. Teams are now hive rosters, MCP
> serve is real (not a stub), and the companion UI exists in `vikram-companion` +
> `vikram-companion-overlay` (`docs/design/companion.md`). The 17-crate / 246,781-LOC /
> 3,387-test figures in the 2026-11-22 header were true at `5a12d42` and are not
> true of this tree. Current architecture:
> [`../../HARNESS.md`](../../HARNESS.md); current capabilities:
> [`../../README.md`](../../README.md). Kept as a historical record.

## What Vikram is

A terminal AI runtime in Rust. Single binary (`vikram`) driving an interactive TUI,
headless chat, and operator commands. Multi-user, multi-entity (main agent, sub-agents,
bots, Hive teams) sharing one runtime, one permission model, one durable store.

## Workspace (10 crates)

vikram-contracts, vikram-kernel, vikram-policy, vikram-store, vikram-runtime,
vikram-skills, vikram-tui, vikram-cli, vikram-mcp, vikram-evolution.

## Core architecture

- **Contracts** (`vikram-contracts`): IDs, messages, policy vocabulary, journal, trust,
  versioning, tickets. Stable seam — components declare contracts; host refuses newer
  majors.
- **Kernel** (`vikram-kernel`): ordered operations over a shared RunContext, effects
  journalled before applied, idempotency via effect ids, grants, cancellation, token
  meter. The only thing that may act on effects.
- **Policy** (`vikram-policy`): permission-based evaluator + non-widenable MandatoryFloor +
  posture resolution + amendment parsing.
- **Store** (`vikram-store`): SQLite (WAL, FKs) durable state; ~20 tables.
- **Runtime** (`vikram-runtime`): host integration (sessions, agents, tasks, teams, hives,
  tickets, providers, tools, MCP, plugins, skills, memory, context, learning, workspace,
  sandbox).
- **Skills** (`vikram-skills`): discovery, loading, activation, bundles, install, history.
- **TUI** (`vikram-tui`): ratatui interface.
- **CLI** (`vikram-cli`): clap entry point.
- **MCP** (`vikram-mcp`): MCP server.
- **Evolution** (`vikram-evolution`): self-evolution (experiences, reflection, memory,
  skills, optimization, hive learning).

## Core entities

- User (human account, isolation boundary).
- Profile (working context of a user).
- Main Agent / Vikram (orchestrator).
- Agent (sub-agent worker).
- Bot (dedicated-purpose assistant).
- Hive (group chat, not an entity).
- Team (reusable group config).
- Ticket (persistent unit of work).
- Session (live conversation).

Each entity keeps name, title, role, specialization, description, status as separate
fields; titles are metadata, never permissions.

## Execution flow

User → Runtime::boot → SessionRuntime::begin_turn → Turn loop (inject skills/identity,
stream provider, run tools under policy gate, journal results, repeat) → Finish (usage,
events, dequeue) → Shutdown.

## Permission model

Permission-based + mandatory floor (workspace root, extra write roots, forbidden-from-untrusted
verbs, max delegation depth 3) + 7 postures + durable allow-list. Enforced in kernel
against originating trust.

## Unified Ticket System

One engine for Hive teams, independent bots, sub-agents: tickets, participants,
messages (shared/private/internal), assignments (linked to parent ticket), events.
Backend-enforced visibility. Strategies: single/parallel/sequential/specialized.
Persisted in SQLite; survives restarts. See docs/tickets.md.

## Memory

Isolated per user/profile/entity in SQLite. Learning (approval-gated proposals) + Evolution
(experiences, reflection, memory, skills, optimization, hive learning).

## Context loader

Permission-aware markdown loader with mtime invalidation, token budgeting, dedup,
entity scaffolding.

## Skills

Discovery (roots, precedence), loading, activation (selectors), trust policy, bundles,
installation (git), history/rollback.

## MCP

Client: discovery, connections, tools. Server: expose approved tools over STDIO (serve
is a real permission-based JSON-RPC server as of 2026-11-22; this line said "stub", which is
no longer true — `main.rs:2595`, `crates/vikram-mcp/src/server.rs`).

## Plugins

Manifests, lifecycle, dependencies, integrity.

## TUI

ratatui + crossterm. Sessions, transcript with foldable activity rows + live turn clock,
agent/Hive panels, approvals, questions, notices, ASCII fallback.

## CLI

TUI, chat (headless), sessions, project, workspace, files, agents, config, doctor,
allow, tools, mcp, skills, users, profiles, entities, hive, tickets.

## Cross-platform

Linux (primary, bubblewrap), macOS (Seatbelt), Windows (cmd/PowerShell, PATHEXT),
Termux (sh, HOME-based), Docker/Kubernetes scaffolding. Desktop automation Linux-only.

## Testing

~900 tests across crates. No integration/E2E/property/fuzz/concurrency/security tests
yet. See docs/development/testing-strategy.md.