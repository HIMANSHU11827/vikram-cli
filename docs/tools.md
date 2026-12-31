# Tools

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Tools are the action surface. Each implements the `Tool` trait: spec (name, description, schema),
permission request, run. Built-ins plus MCP-provided tools are registered in `ToolRegistry`.

## Two numbers, both true

- **180 built-in tools are registered** (`every_builtin_tool_is_classified_and_the_count_is_pinned`
  in `crates/vikram-runtime/src/tools/core.rs` asserts the number).
- **A request carries 23 by default.** `ToolFamily::Core` is the only family always sent:
  `fs.glob`, `fs.list`, `fs.read`, `fs.stat`, `git`, `memory.search`, `output.read`,
  `output.list`, `search.text`, `skill.load`, `tools.search`, `update_plan`, `worker.collect`,
  `worker.status`, `fs.edit`, `fs.patch`, `fs.write`, `memory.save`, `shell.run`, `verify`,
  `web.search`, `spawn_worker`, `ask_user`.

Everything else is admitted by a fact the host can observe cheaply (`tools/families.rs`). A fact
buys only the family's **entry point** — the one tool that makes the capability worth advertising —
not the family: the rest is found through `tools.search` and rides sticky. Eagerly sending whole
families is what turned a machine with a display, a browser and an index into forty schemas of
noise. The family names are `Core`, `Fs`, `Search`, `Shell`, `CodeIntelligence`, `Memory`, `Agents`,
`Messaging`, `Plugins`, `Media`, `Browser`, `Remote`, `Desktop` and `Meta`:

| Family | Opened by | Entry point |
|---|---|---|
| `Core` | always | `fs.read`, `shell.run`, `update_plan`, `tools.search` |
| `CodeIntelligence` | `.vikram/codeindex.db` or a build manifest in the workspace | `code_search` (rest: `codeindex`, `lsp.*`) |
| `Desktop` | a Wayland/X display | none — `computer.*` is discovery-only |
| `Plugins` | at least one installed plugin declares a tool | none — `plugin.*` is discovery-only |
| `Messaging` + `Remote` | `gateway.json` enables a platform | none — `message.*`, `deploy.run` are discovery-only |
| `Media` | `mpv` on `PATH` | none — `media.*` is discovery-only |
| `Browser` | a Chromium-family browser binary is present | none — `browser.*` is discovery-only |
| `Fs`, `Search`, `Shell`, `Memory`, `Agents`, `Meta` | on demand only — never in the default request | `fs.delete`, `web.search`, `process`, `memory.*`, `hive.*`, `verify.status` |

The result is capped at `MAX_TOOLS = 40` and `MAX_SCHEMA_TOKENS = 14_800`. The cap is a backstop
rather than the everyday limit: no fact adds a family, so only a run of sticky discoveries or a
flood of unclassified MCP names can reach it. Core tools are pinned and never dropped; sticky and
unclassified tools compete for the room that is left. Every registered tool remains registered and
callable — `specs_for_mode` only decides what the model is told exists.

**`tools.search` is the way in.** It searches the deferred catalogue and returns a matching
schema; the tool it returns becomes sticky. A tool that is called without being advertised also
becomes sticky instead of failing, so a model that remembers a tool name does not lose the
capability — it loses only the token it did not spend up front.

The per-mode schema counts are pinned by tests in `tools/core.rs`: interactive modes carry the
full admitted surface, `unattended` hides interactive and destructive tools, and `plan` is a
bounded read-only set.

## Built-ins

- Filesystem: `fs.read`, `fs.write`, `fs.edit`, `fs.delete`, `fs.list`, `search.text`
- Shell and process: `shell.run`, `process`, `task`, `terminal`, `terminal.exec`, `output.read`
- Build and check: `build.run`, `test.run`, `verify`, `verify.status`, `code.review`,
  `diagnostics.collect`
- Web and browser: `web.search`, `browser.fetch`, `browser.open`, `browser.dom`, `browser.text`,
  `browser.links`, `browser.click`, `browser.type`, `browser.scroll`, `browser.screenshot`,
  `browser.eval`, `browser.sessions`, `browser.close`, plus tab and page tools —
  `browser.navigate`, `browser.tabs`, `browser.tab.open/close/switch`, `browser.find`,
  `browser.a11y`, `browser.select`, `browser.submit`, `browser.upload`
- Documents and data: `doc.read`, `db.backup`, `deploy.run`
- Git: `git`, plus both spellings of each verb — `git.status`/`git_status`,
  `git.diff`/`git_diff`, `git.log`/`git_log`, and `git.commit`/`git_commit`,
  `git.branch`/`git_branch`, `git.stash`/`git_stash`
- Code intelligence: `codeindex`, `code_search`, `lsp.hover`, `lsp.definition`,
  `lsp.references`, `lsp.symbols`, `lsp.diagnostics`
- System: `system.status`, `system.threats`
- Desktop (`computer.*`): `computer.status`, `computer.windows`, `computer.look`,
  `computer.screenshot`, `computer.ocr`, `computer.read_screen`, `computer.clipboard_read`,
  `computer.clipboard_write`, `computer.click`, `computer.type`, `computer.key`,
  `computer.scroll`, `computer.notify`
- Media playback: `media.play` (query or http(s) URL), `media.stop`, `media.status`
- Research: `research`, `cross_check`
- Memory and relations: `memory.save`, `memory.search`, `memory.list`, `memory.delete`,
  `memory.note`, `memory.consolidate`, `relation`
- Sessions: `session.search`, `session.read`
- Work board: `kanban.create`, `kanban.list`, `kanban.claim`, `kanban.update`, `kanban.show`
- Tickets: `ticket.create`, `ticket.list`, `ticket.show`, `ticket.message`,
  `ticket.add_participant`, `ticket.remove_participant`, `ticket.assign`, `ticket.assignments` —
  the shared multi-agent work record; staffing verbs are admin-gated
- Interactivity: `ask_user`, `permission.check`, `update_plan`,
  `message.poll`, `message.card`, `message.draft`, `message.react`
- Delegation and Hive: `spawn_worker`, `worker.collect`, `worker.note`, `worker.notes`,
  `worker.resume`, `hive.create`, `hive.list`, `hive.show`, `hive.delegate`, `hive.add_member`,
  `hive.remove_member`, `hive.delete`, `bot.list`, `bot.show`, `bot.create`, `bot.run`
- Skills: `skill.list`, `skill.load`, `skill.search`, `skill.read`
- Plugins: `plugin.list`, `plugin.install`, `plugin.uninstall`, `plugin.enable`,
  `plugin.disable`, `plugin.validate`, `plugin.inspect`, `plugin.deps`, `plugin.execute`, plus one
  callable per tool a plugin declares
- Discovery: `tools.search`
- MCP: each discovered remote tool is registered as `mcp.{server}.{tool}`, judged from the
  server's own annotations where it gives them, and gated under the policy verb `mcp.call`.
  `mcp.access` reaches the rest of the wire protocol — `servers`, `resources`/`resource`,
  `prompts`/`prompt` — under the `mcp.access` verb, with the same private-server gate.

The authoritative list is what `vikram tools` prints and `/tools` in the TUI shows; a name that is
not in the registry is not a capability.

## Execution

Tool calls are gated by policy + posture. Results are journalled (`ToolCall`/`ToolResult`).
`ToolContext` carries workspace_root + sandbox.

- **`fs.read`** returns one numbered line per line, pages with `offset` (1-based) and `limit` (line
  count), and defaults to `2000` lines.
- **`fs.edit`** replaces an exact string; when the exact match is not found it retries ignoring
  leading/trailing whitespace and CRLF, says so (naming the line) in its result, and refuses an
  ambiguous match by listing every candidate line.
- **`search.text`** is ripgrep-backed (`ignore` for walking, `regex` for matching) with `is_regex`,
  `glob` and `context_lines` arguments.
- **`verify`** detects the project stack from marker files (`Cargo.toml`, `package.json`, Python
  markers such as `pyproject.toml`, `go.mod`, a `Makefile` with a `test` target) and runs that
  stack's check — it is not cargo-only. When no marker identifies a stack it reports that nothing
  can honestly be run.
- **`output.read`** reads a slice of a spooled oversized result, addressable only within the calling
  session's spool.

Tool output is capped at `MAX_TOOL_OUTPUT = 20_000` bytes
(`crates/vikram-runtime/src/tools/core.rs`); per-turn context budgeting may digest a large result
in place (`context.tool_output_ceiling`, 6000 by default) and spool the full text for
`output.read`.

## Files

- `crates/vikram-runtime/src/tools/` (one module per tool family; `core.rs` registers them,
  `families.rs` admits them, `catalogue.rs` refines descriptions)

## Notes

Spawned commands are sandboxed when the sandbox is enabled. The runtime's default sandbox profile is
`build`; `strict`, `off` and `allow_network` are configuration choices. The wrap covers `shell.run`,
verification runs, `deploy.run`, `doc`/`threat` checks, the `git.*` tools, `code.review`'s diff
probes, and the hive diagnostics `cargo check`. `media.play` deliberately runs outside the
sandbox: its network and audio socket are the point, and a player that cannot reach either would
report success and play nothing. `terminal.exec` targets remote/docker/ssh backends, where the
backend itself is the isolation boundary. Timeouts are set per tool, not globally.

Sandboxed `git` calls get the same repository-code containment `shell.run` has always had —
hooks, diff drivers and fsmonitor hooks run inside the sandbox — plus a `-c` commit identity
(`GIT_AUTHOR_*`/`GIT_COMMITTER_*` or the `vikram` defaults) because `$HOME` and its gitconfig are
hidden under `build`/`strict` and command environment cannot cross `--clearenv`.

When the sandbox refuses a command it names the grant that would clear it, and `shell.run` accepts
`escalate` (`network`, `read:<path>`, `write:<path>`) to retry once with exactly that capability.
An escalated call always prompts — a saved allow rule covers the command, never the grant — and
the grant applies to that one command only.


## Tool registry parity (v2)

- `vikram_loop::ToolSource` tags every tool as `Builtin`, `Plugin`, `Mcp` or
  `Skill`. `ToolRegistry::transform(ToolRegistryEdit)` adds/removes/renames/
  namespaces/updates tools and bumps the registry revision; `remove_source`
  and `remove_prefix` support live reloads. Registration order remains
  deterministic.
- `ToolSnapshotPolicy::for_posture(posture)` + `ToolRegistry::snapshot`
  produce a per-request snapshot: hidden and permission-denied tools are
  filtered, and direct tools are separated from deferred tools reachable only
  via `tools.search` / `code.execute`. The loop sends only direct tools.
- `Tool` keeps default methods for `output_schema`, `idempotent_hint`,
  `validate_input` and `validate_output` (backward compatible for builtins).
  `StreamingToolExecutor` validates tool input after pre-tool hooks and output
  after execution against JSON Schema (`vikram_loop::validate_json_schema`).
  Validation failures become tool errors.
- MCP bridged tools (`mcp.<server>.<tool>`) derive effect class and
  idempotency from MCP tool annotations (`readOnlyHint`, `destroyHint` —
  `destructiveHint`, `idempotentHint`), fall back to `Mutating`, normalize
  results (`structuredContent` with optional `outputSchema` check, then text
  parts, then JSON), and reload live on `notifications/tools/list_changed`.
