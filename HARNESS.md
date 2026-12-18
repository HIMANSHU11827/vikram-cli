# HARNESS.md — Vikram CLI Architecture

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

## Overview

Vikram CLI is a terminal AI runtime built as a Rust workspace of 34 crates. It is a multi-user,
multi-entity harness supporting a Main Agent (Vikram), delegated Agents (sub-agents), dedicated
Bots, Hives, and a durable work board.

## Crates

- `vikram-contracts`: stable typed contracts (IDs, messages, policy, journal, trust, versioning, tickets).
- `vikram-policy`: permission-based permission evaluation with a non-widenable mandatory floor.
- `vikram-store`: SQLite durable state (sessions, bots, hive rosters, journal, users, profiles, entities, active identity, hive sessions/participants/messages, projects, session workspaces, artifacts, file changes, tickets and their participants/messages/assignments/events, relations, workers, kanban cards, usage, compaction markers).
- `vikram-runtime`: central process state, sessions, sub-agents, bots, hive rosters, providers, tools, memory, skills, MCP, plugins, hook registry (`hooks.rs`, 18 hook points), context loader, hive manager, ticket manager, sandbox integration, orchestrator/worker store, verification and cross-check.
- `vikram-gateway`: 28 platform modules + access control + ingress + delivery ledger.
- `vikram-daemon`: scheduled jobs — cron + event triggers, retries, delivery targets, heartbeats, quiet hours.
- `vikram-sandbox`: OS-level isolation (bubblewrap on Linux, Seatbelt on macOS; honest pass-through where neither is available — Windows has a Job-Objects stub only, and Landlock is detected but not applied).
- `vikram-terminals`: remote terminal backends (local/docker/ssh).
- `vikram-codeindex`: tree-sitter symbol index + repo map.
- `vikram-acp`: Agent Client Protocol client + server (JSON-RPC 2.0 over stdio).
- `vikram-bench`: in-process performance + personality-consistency harness.
- `vikram-skills`: skill discovery, loading, activation, installation.
- `vikram-tui`: Ratatui terminal interface.
- `vikram-cli`: Clap CLI entry point.
- `vikram-mcp`: MCP server.
- `vikram-evolution`: self-evolution engine (experiences, reflection, memory, skills, optimization).
- `vikram-voice`: local voice I/O — capture and playback through `cpal`, ASR through vendored
  `wavo` (or the opt-in Cactus engine), TTS through piper/espeak-ng, plus opt-in cloud STT/TTS
  with fallback to the local engine.
- `vikram-cactus` / `vikram-cactus-sys`: safe handle and raw bindings for the optional Cactus
  Compute engine (speech, vision, tool routing). Off by default.
- `vikram-gpu`: GPU preprocessing (wgpu/Vulkan) for the pixel and audio work around Cactus.
- `vikram-link`: HTTP + WebSocket link API for remote devices.
- `vikram-companion`: CPU RGBA renderer for the companion sphere (`#![forbid(unsafe_code)]`).
- `vikram-companion-overlay`: Wayland layer-shell presence, click-through input region.

## Core Entities

- **User**: human using the CLI. Multiple users, isolated data.
- **Profile**: working context of a user. Multiple per user.
- **Main Agent (Vikram)**: primary orchestrator and personal AI assistant. Owns
  SOUL/INSTRUCTIONS/MEMORY/TOOLS.md.
- **Agent**: delegated sub-agent worker. Owns its own context files, runs under a narrowed
  capability scope.
- **Bot**: dedicated-purpose AI assistant. Owns its own context files and tickets.
- **Hive**: group chat of agents/bots/mixed. Not an entity. Supports sequential and parallel
  execution.
- **Hive roster**: reusable group configuration for hives (JSON at `~/.vikram/hive-roster.json`,
  managed by `HiveRosterManager`).
- **Ticket**: one persistent unit of work shared by Hive teams, independent bots and sub-agents.
  Carries owner, participants, permissions, conversation, assignments, progress, history, reports.

Every entity keeps identity, type, title, role, specialization, description and status as separate
fields. `name` is the individual identity; `title` is a customizable responsibility ("Lead Coder",
"Security Reviewer"); `role` is the type baseline; `specialization` lists expertise (comma-separated);
`status` is active/inactive/unavailable. A title change never changes identity or type. Titles are
descriptive metadata, never permissions — permissions are enforced independently by the runtime.

## Context Loading

Centralized `ContextLoader` (`vikram-runtime/src/context.rs`) resolves and loads only relevant,
authorized Markdown files per request with caching, mtime-based invalidation, token budgeting, and
duplicate prevention. The instruction ladder (`AGENTS.md`, `CLAUDE.md`, `.vikram/AGENTS.md`,
`.opencode/AGENTS.md`) is capped at `MAX_INSTRUCTION_BYTES = 24_000`.

## Memory

Isolated per user/profile/entity in the owned tables. SQLite-backed (`MemoryStore`). Per-turn
recall is hybrid (BM25 over FTS5, token overlap, recency, importance, embedding cosine when one is
available) and confined to host-controlled scopes (`global` plus the current session id).

## Storage

SQLite for runtime state; Markdown for identity/instructions/preferences. Transactions for
concurrent multi-table writes; append-only journal per session.

## Permissions

Permission-based policy + mandatory floor + posture modes, all runtime-enforced. In the default `accept edit`
posture reads run, in-workspace writes run, ordinary in-workspace commands run (a denylist always
stops for a prompt: privilege escalation, disk formatting, out-of-workspace recursive deletes and
redirects, download-piped-to-shell, `git push`), and read-only network fetches run while network
writes ask. `security.ask_for_every_command` restores ask-before-any-command;
`security.allow_push` gates `git push`.

## Tools

180 tools are registered; a request carries 23 by default (`ToolFamily::Core`). Families are
admitted by cheap session facts and capped at 40 tools / 14,800 schema tokens; everything else is
reachable through `tools.search`, and a tool that gets called becomes sticky.

## Verification

A turn that edited files and has no passing evidence since the last edit is sent back to check
itself, up to `verification_nudge_limit` nudges (default 3); the held answer is delivered when the
budget runs out. Evidence must post-date the last edit.

## Execution Flow

User -> Vikram -> (direct | agent delegation | bot invocation | hive | worker) -> result -> user.

## Local hub

One live runtime serves every surface on the machine. A long-lived surface (the TUI, a
standalone companion, `link serve`) hosts it on loopback and publishes
`$VIKRAM_HOME/hub.json` (0600, per-run secret); other surfaces — `chat`, the companion, the
gateway, `acp serve`, and a second TUI only via explicit `tui --attach` — discover it, prove
it with an authenticated ping, and run their turns on that runtime over the `vikram-link`
routes instead of booting their own, so a turn is one turn on one journal wherever it started.
`VIKRAM_HUB=0` opts out of hosting and attaching. See `docs/always-on.md`.

## CLI Commands

`tui` (default), `chat`, `steer`, `sessions`, `project`, `workspace`, `files`, `bots`, `config`,
`presets`, `doctor`, `voice`, `init`, `allow`, `tools`, `mcp`, `skills`, `plugins`, `transforms`,
`modules`, `registry`, `module`, `users`, `profiles`, `entities`, `hive`, `tickets`, `learning`,
`evolution`, `memory`, `workers`, `kanban`, `daemon`, `heartbeat`, `cron`, `jobs`, `gateway`,
`link`, `companion`, `bench`, `dist`.
