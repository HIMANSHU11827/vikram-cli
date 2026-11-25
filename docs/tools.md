# Tools

Tools are the action surface. Each implements the `Tool` trait: name, description,
permission request, run. Built-ins plus MCP-provided tools are registered in
`ToolRegistry`.

## Built-ins

- Filesystem: `fs.read`, `fs.write`, `fs.edit`, `fs.delete`, `fs.list`, `search.text`
- Shell and process: `shell.run`, `process`, `terminal.exec`, `output.read`
- Build and check: `build.run`, `test.run`, `verify`, `code.review`, `diagnostics.collect`
- Web and browser: `web.search`, `browser.fetch`, `browser.open`, `browser.dom`, `browser.text`,
  `browser.links`, `browser.click`, `browser.type`, `browser.scroll`, `browser.screenshot`,
  `browser.eval`, `browser.sessions`, `browser.close`
- Documents and data: `doc.read`, `db.backup`, `deploy.run`
- Git: `git`, `git.status`/`git_status`, `git.diff`/`git_diff`, `git.log`/`git_log`,
  `git_commit`, `git_branch`, `git_stash`
- Code intelligence: `codeindex` (build/refresh the structural index), `code_search`,
  `lsp.hover`, `lsp.definition`, `lsp.references`, `lsp.symbols`, `lsp.diagnostics`
- System: `system.status`, `system.threats`
- Media playback: `media.play` (query or http(s) URL), `media.stop`, `media.status`
- Research: `research`, `cross_check`
- Memory and relations: `memory.save`, `memory.search`, `memory.list`, `memory.delete`,
  `memory.note`, `memory.consolidate`, `relation`
- Sessions: `session.search`
- Interactivity: `ask_user`, `permission.check`, `update_plan`, `send`,
  `message.poll`, `message.card`, `message.draft`, `message.react`
- Delegation and Hive: `spawn_worker`, `worker.collect`, `worker.note`, `worker.notes`,
  `worker.resume`, `hive.create`, `hive.list`, `hive.show`, `hive.delegate`, `hive.delete`,
  `agent.list`, `agent.show`, `bot.list`, `bot.show`, `bot.create`
- Skills: `skill.list`, `skill.load`, `skill.search`, `skill.read`
- Plugins: `plugin.list`, `plugin.install`, `plugin.uninstall`, `plugin.enable`,
  `plugin.disable`, `plugin.validate`, `plugin.inspect`, `plugin.deps`, `plugin.execute`
- MCP: `mcp.call` reaches a discovered remote tool; each discovered tool is also registered as
  `mcp.{server}.{tool}` and judged from the server's own hints where it gives them.

The authoritative list is `vikram tools` (and `/tools` in the TUI); a name that is not in the
registry is not a capability.

## Execution

Tool calls are gated by policy + posture. Results are journalled (ToolCall/ToolResult).
`ToolContext` carries workspace_root + sandbox. Tool output is capped at
`MAX_TOOL_OUTPUT = 20_000` bytes (`crates/vikram-runtime/src/tools/core.rs`); per-turn context
budgeting may digest a large result in place (`context.tool_output_ceiling`).

## Files

- `crates/vikram-runtime/src/tools/` (one module per tool family; `core.rs` registers them)

## Notes

Spawned commands are sandboxed (bubblewrap/sandbox-exec/landlock by profile) when enabled.
`media.play` deliberately runs outside the sandbox: its network and audio socket are the point,
and a player that cannot reach either would report success and play nothing. Timeouts are set per
tool, not globally.
