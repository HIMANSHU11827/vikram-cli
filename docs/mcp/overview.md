# VIKRAM MCP Ecosystem

> **Implemented (client + STDIO server); Partial (ecosystem)** — client, JSON-RPC server, discovery and per-server visibility are real and tested (14 unit + 12 integration tests green); managed process lifecycle, HTTP transport, OAuth and per-server tool scopes do not exist.
> Verified against `101895d` on 2026-11-27.

## Overview

VIKRAM includes a Model Context Protocol (MCP) ecosystem:

1. **MCP Client** — connects to external MCP servers via STDIO, discovers and executes their tools.
2. **MCP Server** — exposes approved VIKRAM tools to external MCP clients via JSON-RPC 2.0 over STDIO.
3. **Discovery** — catalog of available MCP servers (filesystem, git, memory).
4. **Visibility** — per-server Private/Public toggle (Public by default), persisted.

A managed Private MCP Runtime (start/stop/restart of third-party servers) is **planned, not built**;
see [`architecture.md`](architecture.md).

## Components

- **Crate:** `vikram-mcp` (client, server, discovery, visibility)
- **Client also lives here:** `vikram-mcp/src/client.rs` (`McpRegistry`, STDIO transport); the
  runtime supplies its configuration
- **Config:** `~/.vikram/mcp.json` (`servers`, `approved_tools`, `auth_required`, `auth_token`)
- **TUI:** `InspectorKind::Mcp` (`F3`, `/mcp`) shows connected/configured and flips visibility
- **CLI:** `vikram mcp [list|status|serve|add|rename|remove|enable|disable]`

## Usage

### Connect to external MCP server
Add to `~/.vikram/mcp.json`:
```json
{"servers": [{"name": "fs", "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"], "env": {}}]}
```

### Expose VIKRAM tools via MCP Server
```bash
vikram mcp serve
```
It refuses to start with an empty `approved_tools` list — the allowlist is the exposure decision.

### Manage visibility
Visibility is per-server and defaults to Public. Toggle via `VisibilityManager` API, or `/mcp` in
the TUI.

## Tests
- 14 unit tests in `client.rs` / `server.rs` / `visibility.rs`, plus
  `crates/vikram-mcp/tests/integration.rs` (12 tests: server initialize/list/reject paths,
  visibility, discovery). Verified: `cargo test -p vikram-mcp` — 26 passed, 0 failed.

## Failure behaviour, precisely

- One server failing to connect does not stop the others: `connect_all` records the error on that
  `ServerState.error` and reports how many failed ("N of M configured MCP servers failed to
  connect"). With nothing configured it is a clean success.
- A `tools/list` failure **does** fail that connection — a server you cannot enumerate is not
  usable. Optional `resources/list` and `prompts/list` failures do not kill it; the connection
  stays up with zero resources/prompts.
- `initialize` rejection kills the child process and surfaces the JSON-RPC error.
- Tool `input_schema` is kept verbatim (`ToolInfo.input_schema: Value`), not modelled — the wire
  shape is the server's, and rewriting it would lose keywords VIKRAM does not know.
- There is no reconnect loop: a dead server stays dead until the next `connect_all`.
