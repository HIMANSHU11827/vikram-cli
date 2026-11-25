# VIKRAM MCP Ecosystem

## Overview

VIKRAM includes a complete Model Context Protocol (MCP) ecosystem:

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
- Unit tests in `client.rs` and `server.rs`, plus `crates/vikram-mcp/tests/integration.rs`
  (server initialize/list/reject paths, visibility, discovery).
