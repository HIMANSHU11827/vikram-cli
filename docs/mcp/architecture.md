# VIKRAM MCP Architecture

> **Implemented** — one STDIO client, one STDIO server, a static discovery catalogue and a persisted visibility toggle; every claim below was read out of `crates/vikram-mcp` at this commit.
> Verified against `101895d` on 2026-11-27.

## Components

### MCP Client (`vikram-mcp` crate, `client.rs`)
- `McpRegistry` — manages STDIO connections to external MCP servers
- `McpTool` — adapts external MCP tools into VIKRAM's Tool trait
- Connects on startup, discovers tools, registers them in ToolRegistry as `mcp.{server}.{tool}`
- The runtime owns configuration; this crate owns the wire
- Config: `~/.vikram/mcp.json`
- Transport: **STDIO only**. No Streamable HTTP, no SSE.

### MCP Server (`vikram-mcp` crate, `server.rs`)
- `McpServer` — JSON-RPC 2.0 server over STDIO
- Exposes approved VIKRAM tools to external MCP clients
- `handle_request()` processes initialize, tools/list, tools/call, resources/list, prompts/list
- `approved_tools` is an explicit allowlist with no implicit default: an empty list approves
  nothing, `tools/list` filters to it, and an unapproved call is rejected
- `auth_required` + `auth_token` gate every request, including `initialize`; a config with
  `auth_required` and no token is refused at startup

### Private MCP Runtime — planned (not built)
A managed process lifecycle (start/stop/restart) for third-party servers does not exist yet. Today
each client server is spawned by `McpRegistry` from its `mcp.json` entry, and the CLI can add,
rename, enable and disable entries.

### Discovery (`discovery.rs`)
- `DiscoveryCatalog` — catalog of available MCP servers
- Built-in catalog with well-known servers (`filesystem`, `git`, `memory`)
- Search by name/description

### Visibility (`visibility.rs`)
- `VisibilityManager` — per-server Private/Public toggle, persisted next to `mcp.json`
- Default is **Public**; `Private` is an explicit operator choice to withhold a server's tools
  (`McpTool::run` enforces it). An unregistered server name stays closed.
- `Visibility::Private` — only internal VIKRAM access
- `Visibility::Public` — approved tools exposed via MCP Server
- In the TUI, `/mcp` or `F3` flips a server's visibility

## Data Flow

```
External MCP Client (Claude Code, Codex, etc.)
    ↓ MCP protocol (JSON-RPC 2.0 over STDIO)
VIKRAM MCP Server (vikram-mcp)
    ↓ Tool dispatch
VIKRAM ToolRegistry
    ↓ Permission check
VIKRAM Runtime (execute tool)
```

```
VIKRAM Runtime
    ↓ McpTool (Tool trait)
External MCP Server (third-party, spawned by McpRegistry)
    ↓ JSON-RPC (STDIO)
Third-party process
```

## Integration with RuntimeInner

- `mcp: Arc<Mutex<McpRegistry>>` — client connections
- `mcp_visibility: Arc<Mutex<VisibilityManager>>` — visibility state, persisted
- `RuntimeHandle::toggle_mcp_visibility(server)` — the operator control

## CLI

`vikram mcp list|status|serve|add|rename|remove|enable|disable`. `serve` refuses to start when
`approved_tools` is empty.
