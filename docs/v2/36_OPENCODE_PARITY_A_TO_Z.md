# OpenCode parity pass: config, MCP, agents, commands, permissions, formatter, LSP, skills, plugins

## Scope

Increment record for the 2026-12-30 OpenCode capability parity pass. It covers
layered config, MCP, permissions, custom agents/commands, formatter, configured
instructions, LSP config, configured/remote skills, `websearch`, `snapshots`,
`worktree.directory`, `watcher.ignore`, and Wasm plugin v2 hardening. It is
**not** a claim that every OpenCode feature is now one-for-one; the remaining
gaps are listed at the end.

Reference implementation: local OpenCode source at `/home/himanshu/Work/opencode`
(v2.4.6, commit `ec62c170`).

Vikram invariants kept intact:

- Wasm plugins only (wasmi + JSON ABI; no JS/TS runtime).
- Central tool permission gate, capability leases, sandbox confinement, env
  scrubbing, and stdio pipe setup after `wrap_command_enforced`.
- Permission safety floor (hardline/destructive, Plan/Unattended, taint
  downgrade) is never widened by rules.
- Config writes are home-only and atomic; project config layers are trust-gated.
- Legacy Vikram config and MCP shapes remain readable.

## Source anchors

OpenCode source:

- MCP schema (`local`/`remote`, `timeout`, `protocol`, `codemode`, `pool`):
  `packages/schema/src/mcp.ts`; dial rule in
  `packages/core/src/mcp/target.ts`.
- Config discovery/layering, JSONC, `{env:...}`/`{file:...}` substitution.
- Permissions rules (`action`/`resource`/`effect`).
- Agent definitions (`agent`/`agents`/`mode`), custom commands, formatter,
  configured instructions, LSP, skills, `websearch`, `snapshots`, `watcher`,
  `worktree`, `compaction`.

Vikram implementation anchors:

- Config layered loading/schema: `crates/vikram-runtime/src/config_layers.rs`,
  `config_jsonc.rs`, `config_variable.rs`, `config_schema.rs`, `config.rs`.
  CLI settings: `crates/vikram-os/src/settings.rs`,
  `crates/vikram-os/src/commands.rs` (`config get|set|list`).
- MCP: `crates/vikram-os/src/mcp_client.rs`,
  `crates/vikram-os/src/commands.rs` (`McpAddOptions`, `mcp_*`),
  `crates/vikram-os/src/main.rs` (`McpCommand`).
- Permissions: `crates/vikram-loop/src/permissions.rs`,
  `crates/vikram-os/src/app.rs` (`compose_permission_policy`,
  `load_permission_config`, `record_saved_permission_for_workspace`).
- Custom agents: `crates/vikram-os/src/custom_agents.rs`;
  custom commands: `crates/vikram-os/src/custom_commands.rs`;
  wiring: `crates/vikram-os/src/commands.rs`, `crates/vikram-tui-v2/src/state.rs`.
- Formatter: `crates/vikram-os/src/formatter.rs`; configured instructions:
  `crates/vikram-runtime/src/instructions.rs`; LSP:
  `crates/vikram-runtime/src/lsp.rs`, `crates/vikram-tools/src/lsp.rs`.
- Skills: `crates/vikram-os/src/skills_service.rs`.
- Web search: `crates/vikram-tools/src/web.rs`,
  `crates/vikram-runtime/src/tools/web.rs`.
- Worktree: `crates/vikram-hive/src/subagent.rs`.
- Plugins: `crates/vikram-tools/src/plugins.rs`, `plugin_v2.rs`,
  `docs/plugins/plugin-api-v2.md`.

## Config loading and schema

Discovery precedence (lowest to highest):

1. System native config (`/etc/vikram`, macOS Application Support, Windows
   ProgramData): `config.json` then `config.jsonc`.
2. Global native config: `$VIKRAM_HOME/config.json` then `config.jsonc`.
3. Explicit `VIKRAM_CONFIG` file.
4. Project native config: ancestor `.vikram/config.json` then `.vikram/config.jsonc`
   from filesystem root down to the workspace, closer layers win.
5. OpenCode files (`opencode.json`/`opencode.jsonc` global/project/.opencode)
   are **opt-in** via `DiscoveryOptions::include_opencode` and sit below the
   native `.vikram` files of the same directory; default discovery does not
   load them.

Behavior:

- Each source is `{env:VAR}` / `{file:path}` substituted on its raw text before
  parsing; relative `{file:...}` resolves against that source's directory.
- JSONC comments and trailing commas parse with preserved line/column errors.
- Objects deep-merge; arrays, scalars, and `null` replace lower layers.
- Known top-level fields are type-checked with messages naming field + actual
  type; unknown keys are preserved in `Config.extra`.
- Project layers load only when the workspace is trusted
  (`$VIKRAM_HOME/config-trusted-workspaces/<hash>` or an existing MCP trust
  marker).
- `vikram config set/get/list` accepts the added keys (`permission`, `agents`,
  `commands`, `instructions`, `skills`, `formatter`, `lsp`, `snapshots`,
  `watcher`, `worktree`, `websearch`, `compaction`, `pricing`,
  `context_window`); JSON keys validate before writing; writes are home-only and
  atomic.

### Native keys

| Key | Shape | Behavior |
|---|---|---|
| `permission` | Array of `{action, resource, effect}` (`allow`/`deny`/`ask`; aliases like `bash`/`edit`/`read` accepted) | Ordered rules; validated; wired into permission policy. |
| `agents` | Map of name -> agent config (`model`, `request`, `system`, `description`, `mode`, `hidden`, `color`, `steps`, `disabled`, `permissions`) | Parsed; custom agent registry overlay. |
| `commands` | Map of name -> `{template, description, agent, model, subagent, subtask}` | Custom slash command source; `template` required; booleans validated. |
| `instructions` | Array of strings | Local paths/globs/dirs, `~/`, or HTTP(S) URLs; injected into stable prompt prefix. |
| `skills` | Array of strings | Local paths/globs, `~/`, or HTTP(S) remote skill source URLs. |
| `formatter` | `false`, `true`, `null`, or entries map (`disabled`, `command`, `environment`, `extensions`) | Post-write formatting hook. |
| `lsp` | `false`, `true`, `null`, or servers map (`command`, `extensions`, `disabled`, `env`/`environment`, `initialization`) | LSP server resolution. |
| `snapshots` | Boolean or null | Gates automatic turn snapshots (default `true`). |
| `watcher` | `{ignore: [...]}` | Ignores matching workspace paths in skill watcher fingerprints. |
| `worktree` | `{directory: "..."}` | Base directory for subagent git worktrees. |
| `websearch` | `false` or `{provider: "..."}` (non-empty string required) | Disables `web.search` or pins a provider. |
| `compaction` | `{auto, background, keep, buffer}` (`buffer` accepts `1%..99%` or tokens) | Parsed/validated only; native `context` drives compaction (gap). |

## MCP parity

| Surface | Vikram behavior | Status |
|---|---|---|
| Legacy `mcp.<name>` v1 entries | Parsed from home then workspace `mcp.json`; supports local/remote `command` (string or array) and `url`, `args`, `env`, headers, `cwd`, `timeout` (number or patch), `protocol`, `enabled`/`disabled`, `codemode`, `pool`; invalid entries skipped. | Implemented |
| Native `mcp.servers` entries | `type: "local" | "remote"`, array command for local, `url` for remote; optional `environment`, `headers`, `cwd`, `disabled`/`enabled`, timeout, protocol, `codemode`, `pool`. Requires `type`; string local command rejected. | Implemented |
| Top-level legacy `mcpServers` | Supports `command` string + `args`, array command, url/remote, env, headers, cwd, timeout, protocol, `enabled`/`disabled`, `codemode`, `pool`; rejects ambiguous or mixed transport fields. | Implemented |
| Per-doc precedence | Legacy `mcp.<name>` -> native `mcp.servers` overwrite by name -> top-level `mcpServers` wins on collision; workspace overrides home. | Implemented |
| Timeout defaults | `startup = 30_000`, `catalog = 30_000`, `execution = 43_200_000` ms. | Implemented |
| Timeout overlays | `experimental.mcp_timeout` sets catalog + execution; `mcp.timeout` numeric or object patch; per-server patch last. | Implemented |
| Timeout phase mapping | Initialize -> startup; `tools/list`, `prompts/list`, `resources/list`, `resources/templates/list` -> catalog; other calls -> execution. | Implemented |
| Protocol parsing | `auto`, `legacy`, `2026-07-28`; default `auto`. Unsupported values reject the entry. | Implemented |
| Auto protocol probe | Sends a bounded-timeout `server/discover` probe. If the server reports only `2026-07-28`, fails explicitly with `MCP protocol 2026-07-28 is not supported by this runtime`; otherwise falls back to legacy `initialize` (stdio reuses a silent connection, respawns fresh on probe rejection/exit; HTTP retries a fresh connection). | Implemented |
| Explicit `2026-07-28` | Rejected before spawn (stdio) or before initialize (HTTP). | Fail-closed |
| `codemode` | Parsed per server, default `true`. HTTP dial appends `?codemode=false` unless the URL already has `codemode` or the host rejects unknown query params; retries the configured URL on 400/404. | Implemented |
| `pool` | Parsed/validated and shown in CLI; accepted as a no-op because shared connections require the modern protocol, which this runtime does not support. | Config-only |
| Initialize version | Sends `2025-11-25`; accepts any returned protocol version. | Implemented |
| CWD resolution | `resolve_mcp_cwd` expands `~`/`~/` from `HOME`, joins relative paths to workspace root, keeps absolute paths; applied before and after sandbox wrapping. | Implemented |
| Workspace trust | Marker at `$VIKRAM_HOME/mcp-trusted-workspaces/<hex-canonical-workspace>`; workspace MCP config loads only when trusted; home config loads by default. | Implemented |
| `mcp list` | JSON/text include additive `workspace_trusted`; empty config handled. | Implemented |
| `mcp add` | Flags include `--command`, `--arg`, `--url`, `--global`, `--env`, `--header`, `--cwd`, `--timeout`, `--startup-timeout`, `--catalog-timeout`, `--execution-timeout`, `--protocol`, `--no-codemode`, `--pool`, `--type local|remote|stdio|http`. Writes legacy `mcpServers` entry without `type`; writes `codemode: false` / `pool: true` when requested. | Implemented |
| `mcp trust` / `mcp untrust` | Optional path (default `.`), canonicalized; creates/removes marker idempotently. | Implemented |
| Gateway MCP config | List/save/toggle/remove validate transport combinations, preserve legacy fields plus additive `url`, `env`, `headers`, `cwd`, `timeout`, `protocol`; enabling clears stale `disabled`. | Implemented |

Runtime/security details remain as before: HTTP clients use startup connect
timeout and per-phase request timeout; stdio reads use method-phase deadlines;
stdio pipes are configured after `wrap_command_enforced`; env is
declared-env-only; network-capable MCP calls require a network lease; the
central permission gate still governs tool calls. Auto-probe failure does not
count as success; a modern-only server is rejected explicitly rather than
silently downgraded.

## Permissions

- `permission` config is an ordered array of `{action, resource, effect}` rules
  (`allow`/`deny`/`ask`) with action aliases and wildcard support.
- Evaluation is last-match-wins; no match returns `None` so the caller falls
  back to the selected posture.
- Layers are ordered (defaults < agent < session < saved); project-scoped saved
  approvals are only read/written when the workspace is trusted.
- Malformed rules (`effect` invalid, missing fields, empty action/resource,
  non-array shape) fail loudly with the offending index/field.
- The hardline floor is applied before rules so no operator rule can enable a
  forbidden action; destructive actions still require exact-action approval;
  saved approvals settle `ask` only and never bypass destructive or hardline
  decisions.
- `AllowAlways` approvals persist as project-scoped saved rules via
  `record_saved_permission_for_workspace` and refresh the live policy.
- Runtime wiring: `VikramOsApp` loads configured rules + saved rules at
  construction and composes a `PermissionPolicy` passed to coordinators;
  posture changes still flow through the existing TUI/CLI paths.

## Custom agents

- Markdown discovery roots for `agent`, `agents`, `mode`, `modes` subdirectories
  under: OpenCode user config, Vikram home, project `.opencode`, project
  `.vikram` (project `.vikram` wins over `.opencode`; Vikram home wins over
  OpenCode home).
- Frontmatter fields: `description`, `mode` (`primary`/`subagent`/`all`),
  `model` (short `provider/model[#variant]` or explicit
  `{providerID, model, variant}`), `temperature`, `top_p`, `prompt`/`system` and
  markdown body, `tools` toggles, `permission`/`permissions`, `hidden`,
  `disabled`, `steps`/`maxSteps`, `color`, `options`; unknown fields preserved.
- Names support `segment[/segment...]` with ASCII alphanumerics, `-`, `_`, `:`.
  Invalid/duplicate sources are reported as non-fatal discovery issues;
  higher-precedence definitions shadow lower ones.
- Config overlay: `agents` (plus legacy `agent` maps) from the layered config
  are overlaid last and can disable same-named markdown agents. Project config
  layers remain trust-gated.
- CLI chat: `/custom-agents` lists discovered agents. Custom commands can
  resolve an agent via the command's `agent` field, apply its model and prompt,
  and dispatch a subagent when `subagent: true` or the agent mode is `subagent`. Tool toggles are converted to a subagent allowlist conservatively
  (deny wins; `'*': false` maps explicit enabled tools; unsupported/unknown
  entries warn) and intersected with the parent capability lease.
- Limitations are reported as explicit warnings instead of being silently
  ignored: inline chat turns do not enforce per-agent tool maps, permission
  rules, sampling parameters, options, or a per-turn `steps` budget; subagent
  dispatch does not enforce per-agent permission rules, sampling/options (parent
  lease still applies); the TUI executes custom-agent commands inline and warns
  that subagent dispatch is unavailable there.

## Custom commands

- Sources: markdown files under `<workspace>/.vikram/{command,commands}/**/*.md`
  and `$VIKRAM_HOME/{command,commands}/**/*.md`, plus top-level `commands` map
  entries in the layered config.
- Precedence (lowest to highest): user markdown < config `commands` < project
  markdown.
- Command fields: `template`, `description` (falls back to a description derived
  from the template), `agent`, `model`, `subagent`, deprecated `subtask`.
- Template expansion follows OpenCode quote/`[Image N]` semantics, multi-digit
  positional placeholders, and appends raw arguments when no placeholder is
  present. `!` shell interpolation blocks stay literal by design (no shell
  execution).
- Wired into the interactive `chat` REPL (`/name args`) and the TUI slash
  command path; CLI chat supports custom-command subagent dispatch with the
  parent lease and tool allowlist preservation. TUI runs custom commands inline
  with the documented warning.

## Formatter

- Config shapes: `None`/omitted = no-op; `false` = disabled; `true` = built-ins
  enabled; entries map layers per-formatter overrides (`disabled`, `command`,
  `environment`, `extensions`) on top of built-ins; `disabled: true` removes a
  formatter by name.
- Built-ins cover the OpenCode language set (gofmt, mix, oxfmt, prettier, biome,
  zig, clang-format, ktlint, ruff, air, uv, rubocop, standardrb, htmlbeautifier,
  dart, ocamlformat, terraform, latexindent, gleam, shfmt, nixfmt, rustfmt,
  ormolu, cljfmt, dfmt) and are enabled when the binary exists on `PATH`
  (deliberately simpler than OpenCode's project-gated dependency checks).
- Matching uses the file extension; formatters run in order and the first zero
  exit wins. `$FILE` in arguments is replaced with the absolute file path; no
  filename is appended implicitly.
- Hooked after `fs.write`/`fs.edit`/`fs.patch` in both coordinator chains;
  inspects tool-call argument paths (not model-reported `edited_paths`) and
  rejects traversal/protected paths.
- Every spawn is sandbox-wrapped (`wrap_command_enforced`) with the sandbox env
  allowlist plus only the entry's declared `environment`; failures, missing
  binaries, and timeouts are logged and never alter the tool result (`Continue`).
  Per-formatter timeout defaults to 10 s; patches format each updated file once.

## Configured instructions

- `instructions` entries load from local files, directories, globs, `~/`, or
  HTTP(S) URLs; local paths resolve relative to workspace root.
- Failures are non-fatal (missing/unreadable sources skipped; unreachable URL
  falls back to last good cache under `$VIKRAM_HOME/cache/instructions`; 5 s
  fetch timeout).
- Caps: 512 KiB per local file, 2 MiB per URL, 2 MiB total, 2,048 files per
  glob/dir, plus a 16 KiB prompt-prefix budget in the stable system prefix;
  blocks are labeled with their source and truncated on character boundaries.

## LSP config

- `lsp: false` disables all LSP tools without spawning; `lsp: true`/null keeps
  built-ins. In a servers map, an enabled entry claiming an extension via
  `extensions` wins (built-in-named entries preferred, then lexicographic
  name); otherwise a disabled built-in entry suppresses its language; a
  built-in-named enabled entry overrides that language's default command; a
  disabled entry claiming an otherwise unsupported extension disables it too.
  Explicit enabled entries can add new extensions.
- Server fields: `command` (argument vector), `extensions`, `disabled`,
  `env`/`environment` (declared env only; never ambient values), `initialization`
  (deep-merged into the `initialize` request).
- Config load errors fail closed with a tool error; disabled servers fail
  without spawning. LSP tools (`lsp.diagnostics`, `lsp.definition`,
  `lsp.hover`, `lsp.references`) resolve servers through the workspace config.

## Skills

- Discovery roots, first name wins: workspace `skills/`, workspace
  `.vikram/skills/`, configured local sources in config order, home
  `$VIKRAM_HOME/skills/`, configured remote cache roots; plugin-registered and
  MCP-served skills remain in `SkillService::discover` for the runtime prompt.
- `skills` config entries accept relative/tilde/absolute paths or globs and
  HTTP(S) remote base URLs. Remote sources fetch `<base>/index.json`, cache
  skill files under `$VIKRAM_HOME/cache/skills/<stable-hash>/`, skip unsafe
  names/paths, prune stale cached skills, and refresh on a 60 s cadence with
  failures leaving the last good cache intact.
- Trust policy filtering applies to local and remote skills; configured remote
  cache directories resolve as external skills, so untrusted remote sources are
  skipped unless the trust policy allows them.
- The watcher now filters detected changes through `watcher.ignore` using
  workspace-relative path prefixes (leading `./` ignored; absolute paths match
  exactly; paths outside the workspace are not ignored by workspace-relative
  patterns).

## Web search, snapshots, worktrees

- `websearch`: `false` removes `web.search` from the registry; a provider object
  installs `WebSearchTool::with_selection`. Supported pinned providers in
  `vikram-tools`: `brave`, `tavily`, `searxng`, and `random` (auto chain
  retained when unpinned). Missing required env (`BRAVE_API_KEY`,
  `TAVILY_API_KEY`, `SEARXNG_URL`) or an unsupported provider fails clearly
  (`ExecutionFailed`/`InvalidArguments`). The runtime `WebSearch` tool also
  honors `websearch: false` and pins `brave`/`bing`/`random`/`auto` over its
  native `search` backend; unsupported providers fail explicitly.
- `snapshots`: `VikramOsApp` loads the workspace config once and gates automatic
  turn snapshots on `snapshots != false` (default enabled). Snapshots are still
  only captured for turns with tool calls.
- `worktree.directory`: subagent worktrees resolve the configured base relative
  to the repository root, keep absolute paths as-is, expand `~/`, and fall back
  to `<temp>/vikram-worktrees` when unset/blank. Per-run worktrees still append
  the run UUID.

## Wasm plugin v2

Documented in detail in [`docs/plugins/plugin-api-v2.md`](../plugins/plugin-api-v2.md).
Summary of this pass:

- Legacy v1 hook ABI remains loadable; `api_version: 2` adds capabilities
  (`tools`, `skills`, `commands`, `agents`, `config`, `events`, plus host caps
  `host.info`, `fs.read`, `fs.list`, `fs.write`), memory cap (64 MiB default),
  and fuel cap.
- Signing covers the v2 fields; Ed25519 verification stays mandatory (workspace
  plugins require pinned keys in `$VIKRAM_HOME/plugin-keys/`).
- Registration envelopes validate names/capabilities/duplicates; schema objects
  are validated at the central tool boundary; guest-reported `edited_paths` are
  ignored in favor of host-recorded writes.
- Host calls are deny-by-default, non-reentrant, budgeted at 32 per invocation,
  and enforce lease, workspace containment, protected paths, file stamps, and
  atomic writes with queued checkpoints.
- CLI: `plugins init --api-version 1|2`, `plugins sign`, `plugins reload`
  (reloads verified plugins into the live catalog and app registry), and
  `plugins verify`.

## Prompt and list wiring

- The stable system prefix composes bounded instruction, skill, MCP, memory-file,
  and configured-instruction blocks; configured instructions share the prefix
  budget.
- `skills.list`/`skills.read` and the prompt skill index use the unified
  discovery path (`discover_skill_summaries` / `SkillService`), so configured
  local and cached remote skills appear consistently. The previous
  `cli_e2e` prompt-list assertion drift was fixed (`skills` token).
- Tool hint/prompt lists were checked against the registered tool inventory.

## Verification

Commands run in `/home/himanshu/Work/vikram-cli`. Targeted test commands above
were run in the focused suites; the workspace run below also executed them as
part of `--all-targets`.

| Command | Result |
|---|---|
| `cargo check --workspace --all-targets` | PASS |
| `cargo check -p vikram-os --all-targets` | PASS |
| `cargo test -p vikram-runtime --lib config_schema` | 5 passed |
| `cargo test -p vikram-runtime --lib config_layers` | 13 passed |
| `cargo test -p vikram-runtime --lib config_jsonc` | 7 passed |
| `cargo test -p vikram-runtime --lib config_variable` | 11 passed |
| `cargo test -p vikram-runtime --lib config::tests` | 51 passed |
| `cargo test -p vikram-runtime --lib instructions` | 14 passed |
| `cargo test -p vikram-runtime --lib lsp` | 43 passed |
| `cargo test -p vikram-tools --lib web` | 8 passed |
| `cargo test -p vikram-tools --lib lsp` | 11 passed |
| `cargo test -p vikram-hive --lib subagent` | 1 passed |
| `cargo test -p vikram-loop --lib permissions` | 44 passed |
| `cargo test -p vikram-os --lib custom_` | 24 passed |
| `cargo test -p vikram-os --lib mcp_client` | 30 passed |
| `cargo test -p vikram-os --lib commands::tests::mcp` | 3 passed |
| `cargo test -p vikram-os --lib formatter` | 13 passed |
| `cargo test -p vikram-os --lib skills_service` | 8 passed |
| `cargo test -p vikram-os --lib apply_websearch_config` | 1 passed |
| `cargo test -p vikram-os --lib snapshot` | 4 passed |
| `cargo test -p vikram-os --lib load_permission_config` | 2 passed |
| `cargo test -p vikram-tui-v2 --lib custom_` | 6 passed |
| `cargo test -p vikram-runtime --lib runtime::tests::an_endpoint_switch...` (after fix) | 1 passed |
| `cargo test -p vikram-runtime --lib` endpoint/model/posture/reload subset | 6 passed |
| `cargo test -p vikram-os --bin vikram tests::companion_subcommand_parses` (after fix) | 1 passed |
| `cargo test -p vikram-os --test cli_e2e doctor_registers` (after fix) | 1 passed |
| `cargo test -p vikram-os --test spawn_gate_coverage` (after fix) | 3 passed |
| `cargo test --workspace --exclude vikram-overlay --exclude vikram-desktop --exclude wavo --all-targets --no-fail-fast` | rerun in progress; see note |

Note: `vikram-overlay` and `vikram-desktop` cannot be link-tested on this
machine because the system libraries `webkit2gtk-4.1` and
`javascriptcoregtk-4.1` are unavailable (linker failure, not a code failure).
The `wavo` vendor ASR tests need downloaded model fixtures and fail without
them. `vikram-runtime` `browser_live` screenshot test times out because Chrome
does not finish within 30 s in this headless environment.

The earlier full workspace run caught a real regression from the patch-only
config persistence work: `runtime::tests::an_endpoint_switch_is_saved_and_keeps_the_model_that_was_chosen`
failed with an empty model after reload. `set_provider`, `add_provider`, and
`remove_provider` now re-persist the model in force on provider-config updates;
the test and adjacent model/posture/reload tests pass (6 passed). Three tests
broken by concurrent companion/computer-tool work were also repaired: `--v1`
and `--v2` now conflict, the `cli_e2e` tool-count assertion reflects 84 core
tools, and `probe_active_window` carries the `host_ui` declaration required by
the spawn-gate invariant.

The parity-owned surfaces passed in the workspace run: `config_layers_cli`
(3), custom agents (12), custom commands (24 in lib plus integration), MCP
client/commands, plugin/skill/signed-Wasm and MCP stdio/http E2E (8), and the
focused suites in the table above.

## Known gaps

- **References system:** named `references` config/directive support is not
  implemented.
- **Compaction config mapping:** OpenCode `compaction` fields parse and
  validate, but Vikram's native `context` settings (`auto_compact`,
  `trigger_percent`, `keep_recent`, etc.) still drive runtime compaction; the
  OpenCode fields do not change behavior yet.
- **General filesystem/config watcher:** only the skill watcher exists and
  honors `watcher.ignore`; there is no general config/plugin/file watcher.
- **Web search provider breadth:** pinned providers are `brave`, `tavily`,
  `searxng`, and `random` in `vikram-tools`; runtime `WebSearch` supports
  `brave`/`bing`/`random`/`auto`. OpenCode providers `exa`, `firecrawl`,
  `parallel`, and `tinyfish` are unsupported and fail explicitly.
- **Custom command shell interpolation:** `!` shell blocks remain literal by
  design; commands are prompt templates, not shell execution.
- **Custom agent enforcement boundaries:** inline CLI/TUI turns ignore
  per-agent tool toggles, permission rules, sampling parameters, options, and
  step budgets (warnings shown); subagent dispatch enforces tool allowlists
  within the parent lease but not per-agent permissions/sampling/options; TUI
  custom-command subagent dispatch is unavailable (runs inline with a warning).
- **Custom agent config layering:** config-defined `agents` overlay is layered
  and trust-gated, but legacy top-level `mode` agent maps collide with Vikram's
  string `mode` setting in schema validation; only the `agents`/`agent` forms
  are accepted through the validated layered config.
- **Custom commands in non-interactive `run`:** expansion is wired in the
  interactive CLI chat REPL and TUI slash-command path; `vikram run` does not
  expand custom slash commands.
- **OpenCode config files:** opt-in only (`DiscoveryOptions::include_opencode`);
  default `Config::load`/`load_in_workspace` reads Vikram config files.
- **MCP modern protocol and pooling:** `2026-07-28` fails closed and `pool` is
  accepted as config-only; auto mode probes but still falls back to legacy
  initialize.

The full prioritized follow-up list (P0–P3, with evidence from both trees) is in
[`37_OPENCODE_PARITY_WORKLIST.md`](37_OPENCODE_PARITY_WORKLIST.md).
- **MCP `codemode` scope:** `codemode` controls the HTTP dial query only; Vikram
  does not hide MCP tools from its own code-execution surface based on this
  field.
- **Formatter built-in detection:** simplified to "binary exists on PATH"
  instead of OpenCode's project-local dependency/config probes (e.g. package
  prettier, biome config, ruff config); composer-local `pint` is not a built-in.
- **LSP server coverage:** config resolution covers built-ins plus configured
  command vectors; auto-install/project dependency probing is out of scope.
- **Skill remote index format:** remote skill sources use Vikram's
  `<base>/index.json` schema and cache layout; arbitrary OpenCode registry
  formats are not implemented.
- **Snapshot history UI:** config gating is wired; snapshot labeling/storage
  reuse the existing run-snapshot mechanism.
