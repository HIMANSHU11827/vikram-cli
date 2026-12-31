# OpenCode → Vikram parity worklist: what to build, redo, and fix

> **Status:** Gap analysis / worklist (read-only audit, 2026-12-30)  
> **Compared trees:** Vikram at `crates/` in this repo; OpenCode local source at
> `/home/himanshu/Work/opencode` (v2.4.6, commit `ec62c170`).  
> **Predecessor:** [`36_OPENCODE_PARITY_A_TO_Z.md`](36_OPENCODE_PARITY_A_TO_Z.md) records the
> parity increment already implemented. This document is the forward list of what remains.  
> **Method:** static inspection of both trees plus one read-only `vikram doctor` probe on a
> temporary workspace. No application code was changed for this document.  
> **Wave 0 update (2026-12-31):** P0-1 through P0-4 are implemented; see each item's
> **Status** line for the exact behavior and verification.

Priority legend:

| Priority | Meaning |
|---|---|
| **P0** | Correctness, security, or config/protocol compatibility break; fix before feature work. |
| **P1** | Major capability gap or workflow failure; should be in the next milestone. |
| **P2** | Meaningful parity gap; schedule after P0/P1 foundations. |
| **P3** | Polish, lower-impact divergence, or deliberate scope decision. |

Action tags: **Fix** (existing behavior is wrong), **Redo** (existing partial design needs
replacement), **Build** (feature absent), **Align** (compatibility/shape mismatch), **Harden**
(security/reliability).

Vikram invariants that stay intact in every item below: Wasm-only plugins (signed, `wasmi` +
JSON ABI); central tool permission gate, capability leases, sandbox confinement, env scrubbing,
stdio pipes after `wrap_command_enforced`; permission safety floor (hardline/destructive,
Plan/Unattended, taint downgrade); ordered rules last-match-wins with posture fallback; saved
approvals settle `ask` only; home-only atomic config writes and trust-gated project config;
legacy config/MCP compatibility.

---

## 1. Baseline: already at parity — do not rebuild

- Layered config discovery, JSONC parsing, `{env:}`/`{file:}` substitution, object deep merge,
  unknown-key preservation, trust-gated project layers, and explicit "known field" type errors
  (`crates/vikram-runtime/src/config_layers.rs`, `config_jsonc.rs`, `config_variable.rs`,
  `config_schema.rs`).
- Ordering/semantics of permission rules (`allow`/`deny`/`ask`, aliases, wildcard,
  last-match-wins) with the hardline safety floor and saved approvals bound to workspace trust
  (`crates/vikram-loop/src/permissions.rs`, `crates/vikram-os/src/app.rs`).
- MCP legacy `mcp.<name>`, native `mcp.servers`, top-level `mcpServers`, timeouts and overlays,
  `protocol` auto-probe (`server/discover`), explicit fail-closed modern protocol, per-server
  `codemode`/`pool` parsing, CLI legacy writes, workspace trust markers, and full sandbox/env/
  network-lease handling (`crates/vikram-os/src/mcp_client.rs`).
- Custom command and custom agent markdown/config discovery, OpenCode placeholder expansion,
  model/prompt application, conservative tool allowlist conversion, warnings for unsupported
  behavior (`crates/vikram-os/src/custom_commands.rs`, `custom_agents.rs`).
- Formatter/LSP config shapes and runtime hooks; configured instructions (local/glob/URL);
  local+remote skills; `websearch`; `snapshots`; `worktree.directory`; `watcher.ignore` on the
  skill watcher (`crates/vikram-os/src/formatter.rs`, `crates/vikram-runtime/src/instructions.rs`,
  `lsp.rs`, `web.rs`, `crates/vikram-os/src/skills_service.rs`).
- Signed Wasm plugin v2: manifest/signing bytes, capabilities, host calls (`host.info`, `fs.read`,
  `fs.list`, `fs.write`), fuel/memory limits, registrations for
  tools/skills/commands/agents/config/events, atomic host writes with checkpoints, live reload
  (`crates/vikram-tools/src/plugin_v2.rs`, `crates/vikram-os/src/extensions.rs`).
- Vikram is ahead in several areas: dedicated sandbox confinement, durable cron scheduler,
  headless CDP browser tools and desktop computer tools, code index/repository map, LSP
  definition/hover/references tools, memory graph/MemFS, skill trust/history, granular
  permission postures, and 27-hook observability surface.

---

## 2. P0 — fix before feature work

### P0-1 — `permissions` ruleset collides with Vikram's posture setting (**Fix / Align**, security)

- **Vikram:** Top-level rules are read only from singular `permission` (`Vec<PermissionRule>`);
  the plural `permissions` key is Vikram's permission posture string. An array under
  `permissions` either errors ("must be a string") or is ignored as rules.
  Evidence: `crates/vikram-runtime/src/config.rs:195-199`,
  `crates/vikram-os/src/settings.rs:43-44,349-369`,
  `crates/vikram-runtime/src/config_schema.rs:305-311,460`,
  `crates/vikram-os/src/app.rs:324-330`.
- **OpenCode:** Canonical v2 key is plural `permissions` (ordered ruleset); legacy singular
  `permission` is migrated during normalization.
  Evidence: `packages/schema/src/config.ts:62`,
  `packages/core/src/config/normalize.ts:192-201`.
- **Impact:** An OpenCode-format config with permission rules can fail startup or silently
  fail to apply operator denies/asks while Vikram still runs. This is the highest-priority
  compatibility and safety defect.
- **Next:** Accept the rules array under `permissions` and legacy `permission`; move Vikram's
  posture under a non-colliding key (for example `permission_posture`) with backwards-compatible
  reading/migration of the old string form; validate both shapes with clear errors; add
  cross-program config fixtures proving ordered rules remain last-match-wins under the safety
  floor.
- **Status (done):** `permissions` arrays merge after legacy `permission` rules (last-match-wins);
  legacy posture strings migrate to `permission_posture`, which is now the canonical CLI and
  gateway write key. Both shapes validate with field-path errors, `vikram config set/get/list`
  keep legacy aliases, and runtime/settings/app/gateway tests cover merge order, posture
  precedence, rule preservation, and malformed input rejection.

### P0-2 — ACP `session/prompt` returns an invalid terminal `stopReason` (**Fix**, protocol)

- **Vikram:** `session/prompt` submits the turn and immediately returns
  `{"stopReason":"accepted"}`, which is not an ACP terminal stop reason; the request does not
  stay open until completion. Evidence: `crates/vikram-gateway-v2/src/acp.rs:165-206`.
- **OpenCode:** Prompt executes through the ACP agent surface and returns standard completion
  semantics with cancellation/permission translation.
  Evidence: `packages/cli/src/acp/agent.ts:81-117`, `packages/cli/src/acp/turn.ts`.
- **Impact:** Standard ACP clients treat the turn as finished immediately or reject the result,
  causing duplicate prompts, premature cancellation, and corrupt client state.
- **Next:** Keep the JSON-RPC request pending until the turn finishes or is cancelled; map kernel
  outcomes to `end_turn`, `max_tokens`, `max_turn_requests`, `refusal`, `cancelled`; add a
  protocol-conformance test.
- **Status (done):** `session/prompt` stays pending until the matching `TurnFinished` and returns
  standard ACP stop reasons (failed turns return a JSON-RPC error); the stdio loop keeps serving
  `session/cancel` and updates concurrently, rejects concurrent prompts per session, and `vikram
  acp` wires the event bus. ACP unit and integration conformance tests pass.

### P0-3 — OpenCode `model` object and `providers` map are rejected (**Fix / Align**, config)

- **Vikram:** `model` is strictly a string and `providers` strictly an array; a structured
  OpenCode `model: {providerID, model, variant}` or `providers: {name: {...}}` map fails known-
  field validation. Evidence: `crates/vikram-runtime/src/config.rs:42-51,365-398`,
  `crates/vikram-runtime/src/config_schema.rs:263,305-311`.
- **OpenCode:** `model` accepts short or structured selection; `providers` is a record keyed by
  provider ID with settings/headers/body/models. Evidence: `packages/schema/src/config.ts:33,119`,
  `packages/schema/src/config/model.ts`, `packages/schema/src/config/provider.ts`.
- **Impact:** An OpenCode config either fails validation or is unusable for model selection and
  provider configuration.
- **Next:** Add normalization that accepts both shapes: object `model` → provider/model/variant;
  OpenCode `providers` map → Vikram configured endpoints (preserving unknown settings in
  overlays); keep native Vikram forms working; add round-trip config tests.
- **Status (done):** Config normalization accepts both shapes, maps `model` objects to the short
  selection form and `providers` maps to native entries while preserving overlay fields across
  load/save round-trips. Native string `model` and array `providers` are unchanged; validation
  errors name the offending subfield.

### P0-4 — TUI quit keys fire before dialogs and permission prompts (**Fix**, UX/safety)

- **Vikram:** Global Ctrl+C/Ctrl+D handling returns `KeyAction::Quit` before the dialog and
  permission branches, so Ctrl+C during approval exits the TUI instead of rejecting/cancelling.
  Evidence: `crates/vikram-tui-v2/src/keymap.rs:97-102` (before dialog branch at `:216` and
  permission branch at `:234`).
- **OpenCode:** `app.exit` is configurable and contextually overridden in the permission layer;
  the renderer disables exit-on-Ctrl-C. Evidence:
  `packages/tui/src/routes/session/permission.tsx:273-281`,
  `packages/tui/src/config/keybind.ts:48,126`, `packages/tui/src/app.tsx:261`.
- **Impact:** Pressing the conventional cancel chord can drop in-flight state and bypass the
  permission interaction; Ctrl+D cannot serve its contextual role.
- **Next:** Resolve contextual quit after permission/dialog handling; make Ctrl+C cancel/reject
  while a permission prompt is open; bind Ctrl+D contextually (delete/queue where appropriate);
  add keymap tests for dialog, permission, reject-input, and composer states.
- **Status (done):** Ctrl+C/Ctrl+D resolve after leader, dialog, permission, and autocomplete
  handling: dialogs close, permission pills reject, reject-reason input clears/returns, and the
  composer clears/deletes when non-empty while still quitting when empty. Keymap and state tests
  pass.

---

## 3. P1 — major gaps (build / redo / fix)

### 3.1 Config, loading, policy, watcher

**P1-1 — One config pipeline for runtime and settings (**Fix**).**  
Runtime config uses `Config::load_in_workspace`, which builds
`DiscoveryOptions::for_workspace` and deliberately excludes the system layer and
`VIKRAM_CONFIG`; settings/permissions use `read_document_in_workspace`, which includes system
and explicit layers in non-test builds.
Evidence: `crates/vikram-runtime/src/config.rs:1355-1375`,
`crates/vikram-os/src/settings.rs:223-239`; inconsistent callers include
`crates/vikram-os/src/app.rs:324` vs `:455,:1493`,
`crates/vikram-os/src/skills_service.rs:79,362`,
`crates/vikram-os/src/custom_commands.rs:36`,
`crates/vikram-os/src/formatter.rs:512`; OpenCode's pipeline is unified in
`packages/core/src/config.ts:340-409`.  
**Impact:** The same key (permissions, skills, commands, snapshots, websearch, agents) can
apply in one feature and not another.  
**Next:** Load one resolved config document per workspace/session and pass it to all
subsystems; test every layer against the same key set.

**P1-2 — Missing top-level OpenCode config keys are silently stored, not parsed or wired
(Build).**  
Present in OpenCode but absent from Vikram's `Config`/validation: `shell`, `default_agent`,
`update`, `share`, `enterprise`, `username`, `timezone`, `automations`, `policies`, `media`,
`tool_output`, `references`, `plugins`, `warming`, and most `experimental` flags.
Evidence: `packages/schema/src/config.ts:21-121` and
`packages/schema/src/config/{media,tool-output,warming,reference,policy,plugin,shell,flag,experimental}.ts`;
Vikram fields: `crates/vikram-runtime/src/config.rs:25-240`,
`crates/vikram-runtime/src/config_schema.rs:257-420`.  
**Next:** Triage each key: implement behavior or reject/ignore with an explicit compatibility
diagnostic. Prioritize `default_agent`, `shell`, `tool_output`, `media`, `warming`, `references`,
`plugins`, and `automations`. Do not silently accept security/config keys as inert `extra`.

**P1-3 — Compaction config is parsed but not wired (**Fix**).**  
`CompactionConfig` is parsed/validated (`config_schema.rs:166-250`) but runtime compaction
still uses native `context` settings; no runtime consumer of `config.compaction` exists.
OpenCode target: `packages/schema/src/config/compaction.ts`, `packages/core/src/session/compaction.ts`.  
**Next:** Map `auto`, `background`, `keep`, `buffer` onto the existing compaction engine and
add behavior tests for thresholds/keep windows.

**P1-4 — Managed policy layer missing (**Build / Harden**).**  
OpenCode defines action-scoped policies (`provider.use`, `tool.use`, `experimental.tool.auto`,
`experimental.permission.save`, `experimental.server.pair`, `integration.connect/use`,
`mcp.use`, `skill.use`, `plugin.use`, `websearch.use`) plus a managed-policy loader; Vikram has
no `policies` field or equivalent enforcement.
Evidence: `packages/schema/src/config.ts:65`, `packages/schema/src/config/policy.ts:9-51`,
`packages/core/src/managed-policy.ts:1-124`; Vikram has only `/etc/vikram` config layers.  
**Next:** Add a policy evaluator ahead of posture/rules (admin deny cannot be widened), wire
managed/system policy sources, expose policy evaluation in diagnostics, and test denial of
provider/tool/MCP/skill/plugin/approval-save/server-pair paths.

**P1-5 — Watcher is skills-only polling (**Build / Redo**).**  
Vikram's only watcher rescans skills roughly every 750 ms and applies `watcher.ignore` there
(`crates/vikram-os/src/skills_service.rs:450-476`); config, agents, commands, instructions,
MCP and plugins require restart/reload. OpenCode centralizes config/file watches with
debounce and publishes reload events (`packages/core/src/config.ts:431-483`,
`packages/core/src/config/watch.ts:14-54`, `packages/core/src/config/plugin/skill.ts:15-68`).  
**Next:** Add one debounced watcher honoring `watcher.ignore` that drives live reload of config,
agents, commands, instructions, skills, and MCP catalog; preserve trust gating and debounce
invalidation.

**P1-6 — Legacy agent-map `mode` collides with string `mode` (**Fix / Align**).**  
Vikram's validated config accepts `mode` only as a string permission mode and `agents`/`agent`
maps, while OpenCode also supports legacy top-level `mode` agent maps. Evidence:
`crates/vikram-runtime/src/config_schema.rs:263,305-311`,
`crates/vikram-os/src/custom_agents.rs:19-36`, and the known-gap note in doc 36.  
**Next:** Disambiguate object/array (agent map) from string (posture/mode), migrate legacy
shapes, and add fixtures.

### 3.2 Providers, auth, MCP, media

**P1-7 — Provider OAuth, account credentials, and GitHub Copilot are absent (**Build**).**  
Vikram explicitly excludes OAuth/credential pools and auth only writes an env key.
Evidence: `crates/vikram-runtime/src/providers.rs:58-59`,
`crates/vikram-os/src/commands.rs:6436-6452`.
OpenCode: OAuth loopback/PKCE/DPoP helpers (`packages/core/src/oauth/`), credential storage
(`packages/core/src/credential.ts:51-63`), GitHub Copilot device flow
(`packages/core/src/plugin/provider/github-copilot.ts:59-140`), ChatGPT login
(`packages/core/src/plugin/provider/chatgpt.ts:107-112`).  
**Next:** Add encrypted credential store (never in config files), interactive login/logout
and refresh, multi-account selection, Copilot device flow; add CLI `auth` commands and
redaction tests.

**P1-8 — MCP OAuth is silently ignored (**Fix / Build**).**  
Vikram accepts `oauth` in remote entries but ignores it (only a parser test exists).
Evidence: `crates/vikram-os/src/mcp_client.rs:531-581,2852-2861`.
OpenCode: discovery, PKCE, token storage and authenticated transport
(`packages/schema/src/mcp.ts:61`, `packages/core/src/mcp/oauth.ts:197-243`,
`packages/core/src/mcp/client.ts:593-601`).  
**Next:** Implement MCP OAuth discovery/redirect/PKCE/refresh with per-server token storage;
add `mcp auth`/`mcp logout`; fail clearly when OAuth is requested but unavailable; keep
static bearer/header fallback explicit.

**P1-9 — Provider protocol and adapter breadth is narrow (**Build**).**  
Vikram speaks only OpenAI Chat Completions and Anthropic Messages (plus OpenAI-compatible
presets): `crates/vikram-providers/src/lib.rs:1-2,227-237`. OpenCode ships native protocols
including OpenAI Responses, Gemini, Bedrock Converse, Azure/Vertex/provider modules
(`packages/ai/src/protocols/`, `packages/ai/src/providers/`).  
**Next:** Add native adapters in priority order (Responses API, Gemini, Bedrock/Vertex/Azure
auth/signing) with conformance fixtures; keep existing presets.

**P1-10 — Multimodal input and native document handling are partial (**Build**).**  
Vikram message input supports only images; provider serialization emits only `image_url`;
PDF handling is text extraction through `pdftotext` and returns empty text for scanned PDFs.
Evidence: `crates/vikram-loop/src/provider.rs:41-50`,
`crates/vikram-providers/src/openai.rs:278-295`, `crates/vikram-tools/src/doc.rs:83`.
OpenCode handles images, audio, video and PDF in requests; `read` can attach images/PDFs
(`packages/core/src/session/model-request.ts:144-149`,
`packages/core/src/tool/plugin/read.ts:34-40`).  
**Next:** Extend content blocks/provider adapters for image/PDF/audio/video; render PDFs
natively or via OCR fallback; add size limits and env-safe media handling.

**P1-11 — Image/video generation and `media` config are missing (**Build**).**  
Vikram explicitly reports no image/video-generation tools
(`crates/vikram-os/src/commands.rs:2177-2185`). OpenCode exposes `generate_image` and
`generate_video` with model selection and `experimental.image_generate/video_generate`,
plus `media.image` resize/base64 limits (`packages/core/src/tool/plugin/image-generate.ts:27`,
`video-generate.ts:25`, `packages/schema/src/config/media.ts`,
`packages/schema/src/config/experimental.ts`).  
**Next:** Add provider-capability discovery, generation tools with permission/sandbox rules
for output paths, config gating, and media size/format limits.

**P1-12 — MCP resources, prompts, and events have no tool surface (**Build**).**  
Vikram's MCP client handles `tools/list` plus method deadlines for
`prompts/list`, `resources/list`, `resources/templates/list`, but no resource/event tools are
registered (`crates/vikram-os/src/mcp_client.rs:58,2667-2669`). OpenCode exposes
`list_mcp_resources`, `read_mcp_resource`, `list_mcp_events`
(`packages/core/src/tool/plugin/mcp-resource.ts:20-58`,
`packages/core/src/tool/plugin/mcp-events.ts:33-39`), and MCP-served skills.  
**Next:** Add resource list/read and event subscription tools with server selection,
central permission/lease/network checks, output caps, and event-trigger wiring for automation.

### 3.3 Tools and Code Mode

**P1-13 — Code Mode is a batch DSL, not a programmable runtime (**Build / Redo**).**  
Vikram `code.execute` accepts only `parallel`/`steps` JSON with fixed transforms, forbids
recursion, and has no variables, loops, conditionals, persistent REPL, `agent()`, or `llm()`.
Evidence: `crates/vikram-tools/src/codemode.rs:97-137,280-283,374-452`.
OpenCode runs JavaScript with persistent REPL state, async composition, `agent()`/`llm()`
orchestration and schemas (`packages/core/src/codemode/tool.ts:223-235,1023-1027`,
`packages/core/src/codemode/agents.ts:240-246`;
flags `full_codemode`, `codemode_repl`, `codemode_agents` in
`packages/schema/src/config/flag.ts`).  
**Next:** Decide the execution substrate (sandboxed JS/Wasm interpreter or a richer
deterministic script VM); enforce fuel/time/memory/lease/permission at every tool/model call;
support batched fan-out, variable binding, `agent()`/`llm()` with budgets. Preserve the
existing DSL as a fast path if useful.

**P1-14 — `fs.patch` does not implement patch grammar (**Fix / Align**).**  
Vikram accepts only exact unique `target`/`replacement` edits; it cannot add, delete, move, or
apply unified/context hunks. Evidence: `crates/vikram-tools/src/fs.rs:552-575,623-657`.
OpenCode `patch` supports add/update/delete/move operations (`packages/core/src/tool/plugin/patch.ts:22-48`).  
**Next:** Implement an OpenCode/Codex-compatible patch parser mapping add/update/delete/move
onto existing atomic staging and read-stamp rules; preserve formatter hooks (currently wired
after `fs.patch`) and single-validation-before-write.

**P1-15 — Artifact system is missing as a first-class tool/model (**Build**).**  
Vikram has CAS spill artifacts (`output.read`) but no `artifact_create/read/update/delete`
tools, artifact IDs, provider abstraction, or visibility. OpenCode defines four artifact tools
(`packages/core/src/tool/plugin/artifact.ts:205-286`) and a provider-backed core service
(`packages/core/src/artifact.ts`, `packages/protocol/src/groups/artifact.ts:42-95`).  
**Next:** Introduce artifact model/store/provider registry; add CRUD tools with permission
class, size limits, content types, versioning and sharing policy; replace the current
workspace-file-as-artifact alias in the gateway.

**P1-16 — Subagent tool contract diverges (**Redo / Align**).**  
Vikram's `subagent.spawn` is one-shot (fresh context, no follow-up session handle) and uses
`name/objective/...` (`crates/vikram-hive/src/hive.rs:807-827`); OpenCode's `subagent` tool
takes an agent type plus optional `model` and `sessionID` to continue a running/finished
subagent (`packages/core/src/tool/plugin/subagent.ts:30-44`). Vikram also has `spawn_worker`
and hive delegation with different contracts.  
**Next:** Align the agent-facing subagent tool: resolve named agents, return a session/worker
URL, support follow-up continuation and status, keep lease narrowing and worktree isolation;
document/reconcile `spawn_worker` and hive tools as distinct primitives.

### 3.4 Agents, commands, skills, instructions, references

**P1-17 — Custom agent execution does not enforce most declared fields (**Redo**).**  
Discovery parses tools, permissions, model, temperature/top_p, steps, color, options, but:
inline turns ignore tool maps, permission rules, sampling, options and steps; subagent runs
enforce a tool allowlist within the parent lease but not per-agent permissions/sampling/options;
TUI custom-command subagent dispatch is unavailable; OpenCode agent `instructions` field is
not modeled. Evidence: doc 36 "Custom agent enforcement boundaries";
`crates/vikram-os/src/commands.rs:2661-2760`;
`packages/schema/src/agent.ts:35-44`,
`packages/core/src/config/plugin/agent.ts:59-102`.  
**Next:** Pass a resolved agent runtime profile (tools, permission rules, sampling, steps,
instructions) through inline and subagent loops; intersect permissions with the safety floor
and parent lease; add TUI subagent dispatch.

**P1-18 — Built-in agent catalog and `default_agent` selection are missing (**Build**).**  
OpenCode registers Build (default), General, Explore, plus hidden Compaction/Title/Summary
roles with scoped permissions/system prompts (`packages/core/src/plugin/agent.ts:60-128`), and
supports `default_agent`. Vikram exposes postures/modes and custom agents, plus a `spawn_worker`
preset set, but no equivalent built-in agent catalog or default-agent config.  
**Next:** Define Vikram built-in agents or explicitly map them onto worker presets; add
`default_agent`; ensure hidden role agents cannot be selected as primary; wire agent names into
the subagent tool and command `agent` resolution.

**P1-19 — Custom command discovery skips OpenCode roots and non-interactive `run` (**Fix / Align**).**  
Vikram scans only `$VIKRAM_HOME/{command,commands}` and `<workspace>/.vikram/{command,commands}`
plus config `commands` (`crates/vikram-os/src/custom_commands.rs:20-75`); OpenCode command
markdown also lives in its config source directories, including project `.opencode/command(s)`
and OpenCode user config (`packages/core/src/config/plugin/command.ts:30-33,119-125`). Custom
commands expand in interactive chat/TUI only; `vikram run` does not expand them (doc 36).  
**Next:** Add compatible discovery roots with the documented precedence and trust gating;
expand custom commands in `vikram run` as prompt templates; keep `!` shell interpolation literal.

**P1-20 — Skills miss compatibility roots and MCP-provided skills (**Fix / Build**).**  
Vikram roots are `<ws>/skills`, `<ws>/.vikram/skills`, configured local paths,
`$VIKRAM_HOME/skills`, remote caches (`crates/vikram-os/src/skills_service.rs:98-118`).
OpenCode also discovers `.claude/skills` and `.agents/skills` through its compatibility plugin
and supports MCP skills (`<server>:<skill>`) behind an experimental flag
(`packages/core/src/config/plugin/skill.ts:23,232-300`;
`packages/schema/src/config/flag.ts`, `mcp_skills`).  
**Next:** Add `.claude`/`.agents` compatibility roots with correct precedence and trust policy;
add MCP skill discovery with per-server policy and collision rules.

**P1-21 — Named references system is missing (**Build**).**  
OpenCode supports `references` entries (local path or Git repo with branch/description/hidden),
repository cache/refresh, and instruction injection (`packages/schema/src/config/reference.ts`,
`packages/core/src/reference.ts`, `packages/core/src/reference/instructions.ts`); Vikram has no
references config or module.  
**Next:** Add `references` config validation, local/Git source materialization under cache,
daily refresh with failure isolation, prompt/index injection with budget caps, permission/
policy enforcement, and CLI list/sync.

**P1-22 — Instruction discovery has compatibility gaps (**Align**).**  
Vikram walks ancestors reading `AGENTS.md`, `CLAUDE.md`, `.vikram/AGENTS.md`,
`.opencode/AGENTS.md` unconditionally (`crates/vikram-runtime/src/context.rs:467-474,1080-1115`).
OpenCode prefers `AGENTS.md` and falls back to `CLAUDE.md`, including global
`~/.claude/CLAUDE.md` when global `AGENTS.md` is absent, with compatibility plugin roots
(`packages/core/src/instruction-discovery.ts:22-38,154-160`;
`packages/core/src/config/plugin/instruction.ts:50-55`).  
**Next:** Match the fallback rules (do not double-load CLAUDE.md when AGENTS.md exists unless
documented), include `~/.claude/CLAUDE.md` and `~/.agents/AGENTS.md` where appropriate, and add
precedence/dedup tests.

### 3.5 Plugins

**P1-23 — Wasm ABI lacks OpenCode transform and live-session hooks (**Build**).**  
Vikram v2 supports registrations (tools/skills/commands/agents/config/events) and a 27-point
hook surface with host fs capabilities (`docs/plugins/plugin-api-v2.md`,
`crates/vikram-tools/src/plugins.rs:39-132`). OpenCode plugins can transform domains
(`agent`, `command`, `integration`, `mcp`, `model`, `provider`, `reference`, `skill`, `tool`,
`vcs`, `websearch`) with reload, and hook live session concerns (`context`, `retry`,
`experimental.idle`, `execute.before/after`, `prompt`, `compaction`, `generate`, `title`,
`fork`, `http.response`). Evidence: `packages/plugin/src/README.md`,
`packages/core/src/plugin/` implementation.  
**Next:** Extend the Wasm JSON ABI with signed capability-gated transform registrations and
safe session context/retry/tool-execute hooks; keep fuel/memory/host-call budgets and deny-by-
default. Do **not** introduce a JS/TS runtime.

**P1-24 — Gateway plugin install is unverified and disconnected from runtime reload (**Fix / Harden**).**  
The gateway install handler copies a local directory's files into `$VIKRAM_HOME/plugins/<id>`
without manifest/signature validation and without reloading the runtime catalog; runtime
`PluginRegistry` explicitly performs no cryptographic verification, while the signed Wasm
loader lives separately in `extensions.rs`.
Evidence: `crates/vikram-gateway-v2/src/server.rs:2092-2110`,
`crates/vikram-gateway-v2/src/web_api.rs:1115-1140`,
`crates/vikram-runtime/src/plugins/mod.rs:9-23`,
`crates/vikram-os/src/extensions.rs:84-190`.
OpenCode exposes plugin list/install/update/check/remove and reload lifecycle
(`packages/protocol/src/groups/plugin.ts:8-78`, `packages/plugin/src/README.md`).  
**Next:** Stage installs atomically, validate manifest/permissions/version and Ed25519 signature
before writing persistent state, trigger verified reload, return per-plugin loaded/refused
status/errors, and never leave unverified files in the active plugin directory.

**P1-25 — Plugin package management, TUI/GUI plugin surfaces missing (**Build / Redo**).**  
Vikram has CLI `plugins init/sign/reload/verify` and local install only; it has no `check`/
`update`/`remove` package lifecycle, digest-pinned updates, TUI plugin API, GUI bundle
contract, or browser plugin RPC/tunnel. OpenCode documents plugin features server/tui/rpc/gui
and ships package management and browser RPC (`packages/schema/src/plugin.ts:40-60`,
`packages/plugin/src/README.md`, `packages/plugin-browser/src/rpc.ts`,
`packages/cli/src/commands/commands.ts` plugin subcommands).  
**Next:** Define a signed Wasm package contract (name/version/digest/pinned key), update/check/
remove flows, and explicit product decisions for TUI/GUI/browser extension. Keep marketplace
out of scope unless signed and opt-in.

### 3.6 Sessions, server API, ACP

**P1-26 — ACP surface is incomplete and partly non-standard (**Redo**).**  
Beyond P0-2, Vikram advertises `loadSession: false`, supports only
`initialize`/`session/new`/`session/prompt`/`session/cancel`/custom answer/approve, rejects
per-session MCP servers, and emits custom update names; OpenCode wires standard
`session/load/list/resume/close/fork/set_mode/set_config_option`, request-permission, client
FS/terminal capabilities, and ACP-defined updates.
Evidence: `crates/vikram-gateway-v2/src/acp.rs:84-116,124-165,281-374,484-569`;
the `vikram-acp` crate already has substantial primitives;
`packages/cli/src/acp/agent.ts:81-117`, `packages/cli/src/acp/capabilities.ts:7-14`,
`packages/cli/src/acp/service.ts:145-215`, `packages/cli/src/acp/permission.ts`.  
**Next:** Rebuild gateway ACP on the `vikram-acp` primitives; advertise only implemented
capabilities; implement standard permission/FS/terminal flows and session lifecycle; keep
custom `vikram/*` extensions namespaced; add conformance tests.

**P1-27 — Session fork/revert/import/export are not exposed over HTTP (**Build**).**  
Vikram has CLI/session-store primitives (branch/export/rewind, `forked_from`) but gateway routes
cover only list/get/delete/meta/archived; OpenCode defines fork, staged revert, import/export
with redaction and conflict checks.
Evidence: `crates/vikram-os/src/commands.rs:7650-7725`,
`crates/vikram-kernel/src/store.rs:1141-1230`, `crates/vikram-gateway-v2/src/server.rs:488-633`;
`packages/protocol/src/groups/session.ts:230-330,545-570`,
`packages/core/src/session/revert.ts:36-57`, `packages/core/src/session/transfer.ts:67-211`.  
**Next:** Add explicit routes with schema validation, export redaction/sanitization, import
conflict handling, and fork provenance; implement staged revert (stage/clear/commit) with file
snapshot restore and explicit destruction approvals.

**P1-28 — Snapshots/checkpoints have no HTTP API and are not integrated with session undo
(Build / Redo).**  
Vikram has shadow-git workspace checkpoints and per-file checkpoint tools
(`crates/vikram-runtime/src/checkpoint.rs:172-254`,
`crates/vikram-tools/src/checkpoint.rs:159-225`) but no gateway snapshot endpoints; CLI
`rewind` and `sessions rewind` are different mechanisms (workspace Git tree vs event truncation).
OpenCode exposes snapshot capture/files/diff/restore and session-bound revert
(`packages/core/src/snapshot.ts:20,223-231`,
`packages/protocol/src/groups/session.ts:545-575`).  
**Next:** Define one snapshot/revert model, expose list/diff/restore over gateway, bind
session undo/redo to it, and preserve protected-path/approval rules.

**P1-29 — Session HTTP error semantics are wrong (**Fix**).**  
`GET /v2/sessions/:id` returns 200 with empty events for a missing session; DELETE maps all
store errors to 500 instead of 404. Evidence:
`crates/vikram-gateway-v2/src/server.rs:1242-1361`; OpenCode maps `Session.NotFoundError` to 404
(`packages/server/src/handlers/session.ts:201-225`).  
**Next:** Return 404 for missing sessions on read/delete/mutate, 400 for validation conflicts;
add API tests for missing/existing/already-deleted sessions.

**P1-30 — SSE silently drops events on subscriber lag and cannot resume (**Fix / Harden**).**  
Vikram logs and continues after `broadcast::error::Lagged`, and has no event IDs /
`Last-Event-ID` replay (`crates/vikram-gateway-v2/src/server.rs:4660-4810`, especially
`:4775-4800`). OpenCode terminates the subscriber on overflow instead of silently continuing
(`packages/server/src/event-feed.ts:66-70`), and neither has full durable replay.  
**Next:** Add monotonic event IDs, journal-backed cursor replay, bounded per-subscriber
queues, explicit overflow close/error (or resync marker), and session-scoped event auth.

**P1-31 — Auth and remote-access model is narrower than OpenCode (**Build / Harden**).**  
Vikram gateway accepts a static bearer token or unauthenticated loopback; no Basic auth,
signed session cookies, pairing links, scoped file/media/PTY tickets, or per-session event
authorization. Evidence: `crates/vikram-gateway-v2/src/server.rs:49-56,648-790,4660-4810`.
OpenCode has Basic/cookie auth, tickets, remote-access policy, and machine WebSocket auth
(`packages/server/src/auth.ts:38-104`, `remote-access.ts:14-52`,
`packages/server/src/middleware/authorization.ts`).  
**Next:** Add short-lived scoped tickets, pairing/remote-device authorization, browser session
cookies/Basic where appropriate, per-session event subscription checks, rate limiting, and
managed remote-access deny policy. Keep loopback default safe.

### 3.7 TUI

**P1-32 — Session picker cannot manage sessions (**Build**).**  
Vikram's picker only resumes or creates; `/sessions` has no fork/rename/delete/pin/search.
Evidence: `crates/vikram-tui-v2/src/state.rs:7978-8005,6266`;
OpenCode has search, pin, rename, delete-with-confirm, and fork full/message
(`packages/tui/src/component/dialog-session-list.tsx:42,172-215,281-317`,
`packages/tui/src/routes/session/index.tsx:1273-1288`,
`packages/tui/src/routes/session/dialog-fork.tsx:59-71`).  
**Next:** Add rename, delete (confirm), fork-full/fork-from-message, pin, search, using existing
kernel/CLI operations; keep destructive actions explicit.

**P1-33 — Undo/redo/rewind semantics are missing or mismatched (**Redo**).**  
Vikram `/undo` and `/rewind` both open the file-checkpoint picker; there is no `/redo` and no
message-level revert; CLI `rewind` is a separate Git-snapshot mechanism
(`crates/vikram-tui-v2/src/state.rs:6426-6429,1336`; `crates/vikram-os/src/main.rs:255-287`).
OpenCode `/undo` stages a message revert and restores the prompt; `/redo` clears it
(`packages/tui/src/routes/session/index.tsx:1314-1360`).  
**Next:** Implement staged message revert/redo and align naming with CLI (`/undo` vs
`/rewind`); show snapshot diff/scope before restore.

**P1-34 — Permission prompt has no real review surface (**Fix / Redo**, safety).**  
Vikram renders a single truncated preview line and pills; OpenCode shows full diff for edits,
full commands, and a preview of the "always allow" rules that would be saved
(`crates/vikram-tui-v2/src/render.rs:3442,3502,3524+`;
`packages/tui/src/routes/session/permission.tsx:26-115,232-262`).  
**Next:** Render diff review for edit/patch calls, full shell command/args, explicit scope of
saved rules, and reject-reason capture; reuse existing diff rendering and snapshot metadata.

**P1-35 — Plugin/MCP/skills/cron TUI panels are read-only notices (**Build / Redo**).**  
`/plugins`, `/mcp`, `/cron` open informational palettes; `/skills` inserts text; OpenCode has
actionable plugin/MCP dialogs with status, errors, toggle/update/check.
Evidence: `crates/vikram-tui-v2/src/state.rs:6273-6400`;
`packages/tui/src/feature-plugins/system/plugins.tsx:60-280`,
`packages/tui/src/component/dialog-mcp.tsx`.  
**Next:** Convert palettes into actionable dialogs backed by the same commands/API as CLI:
enable/disable, trust/untrust, cron toggle/run-now/delete with confirm, skill inspect.

### 3.8 CLI

**P1-36 — CLI workflow gaps: no minimal UI, no session import, no OAuth auth flow (**Build**).**  
Vikram has `sessions export` but no `sessions import`; no `mini`-style scrollback interface;
provider auth only stores env keys (P1-7). OpenCode has `mini`, `session import`, `auth
login/logout`, `stats`, `api`, `machine` (`packages/cli/src/commands/commands.ts:189-258,384-418,
472-521,568-633`).  
**Next:** Add `sessions import` with validation/conflict semantics; decide on `mini`/stream
mode; add `auth` after credential store; audit remaining command surfaces and document
intentional Vikram-only commands.

---

## 4. P2 — significant gaps

### 4.1 Config and instructions

- **P2-1 Tool output/media/warming/operational config behavior.** `tool_output.max_lines/
  max_bytes`, `media.image` resizing/limits, `warming` keep-alive prompt/interval/duration, and
  `share`/`update`/`enterprise` settings are absent from Vikram config/runtime
  (`packages/schema/src/config/tool-output.ts`, `media.ts`, `warming.ts`,
  `packages/schema/src/config.ts:23-31`; Vikram `config.rs:25-240`). Implement `tool_output`
  thresholds in the tool executor, media limits in attachment handling, warming as an opt-in
  session keep-alive, and explicit no-op/unsupported diagnostics for share/enterprise/update
  until product decisions exist.
- **P2-2 Formatter built-in gating differs (intentional security trade-off).** OpenCode enables
  prettier/oxfmt/biome/ruff/clang-format only when project dependencies/config exist and runs
  with `extendEnv: true`; Vikram enables any built-in binary on `PATH` and rebuilds the env
  from the sandbox allowlist plus declared env
  (`packages/core/src/formatter/builtins.ts:55-147`,
  `packages/core/src/formatter.ts:74`; `crates/vikram-os/src/formatter.rs:13-17,52-236`).
  Decide whether to add safe project-config detection; keep env scrubbing (do not copy
  OpenCode's `extendEnv`).
- **P2-3 Config `$schema` and schema export.** OpenCode publishes a JSON schema reference;
  Vikram could emit `$schema` support/schema file from the validated known-field list
  (`packages/schema/src/config.ts:21`).

### 4.2 Tools and execution

- **P2-4 Remaining OpenCode tool families.** Add or explicitly decide each:
  `cd` (per-session working directory with containment), `classify` (model-backed typed
  classification), `machine` (remote machine copy/forward/list), `cancel` (background work
  cancellation), `worktree_create/list/remove`, `opencode` meta-tool (session rename/move,
  worktree/models), `automation` (create/list/pause/resume/delete/run).
  Evidence: `packages/core/src/tool/plugin/{cd,classify,machine,cancel,opencode,automation}.ts`.
- **P2-5 Unified OpenCode/Vikram tool-name alias table.** The agent tool mapper handles common
  OpenCode names (`crates/vikram-os/src/commands.rs:2127-2200`) but separately maintains a
  registered-name list, skips some mapped names in tests (`:12098-12105`), and has two tool
  registries in the workspace. Centralize aliases (tool lookup, permission actions, custom
  agent `tools`, prompts, plugin schemas) and remove hard-coded skip lists. Evidence also:
  `crates/vikram-loop/src/permissions.rs`, `crates/vikram-runtime/src/tools/core.rs:533`,
  `crates/vikram-tools/src/lib.rs:139-280`.
- **P2-6 Retire legacy duplicate tool registry paths.** The live `VikramOsApp` uses
  `vikram_loop::ToolRegistry` + `vikram-tools` (`plan.update`, `ask.user`, `subagent.spawn`),
  while `vikram-runtime/src/tools/{core,process}.rs` still defines a separate registry with
  `update_plan` and a `task` task-list tool. This is not a live duplicate, but it causes schema
  drift, stale tests, and misleading mappings
  (`crates/vikram-runtime/src/tools/process.rs:235-315,509-540`;
  `crates/vikram-tools/src/output.rs:136-180`). Remove or isolate the legacy registry and
  ensure all agent-facing tools come from one registry.
- **P2-7 MCP modern protocol / pooling / Code Mode semantics.** Vikram fails closed on
  `2026-07-28`, treats `pool` as config-only, and uses `codemode` only as an HTTP query hint
  (doc 36). Either implement modern protocol/shared connections and real Code Mode exposure,
  or surface explicit validation warnings when `pool` is configured and document the modern-
  protocol boundary.

### 4.3 Frontend / TUI / CLI

- **P2-8 Diff viewer upgrade.** Add file tree, split/unified toggle, hunk/file navigation,
  reviewed marks, fullscreen/docked mode, image diffs
  (`packages/tui/src/feature-plugins/system/diff-viewer*.tsx`,
  `config/keybind.ts:64-90`); current viewer is a scrollable text dump truncated at 2000 lines
  (`crates/vikram-tui-v2/src/lib.rs:1439,1498-1500`,
  `render.rs:4728-4775`).
- **P2-9 Export dialog.** Export Markdown or JSON with thinking/tools toggles, clipboard or
  unique destination; current `/export` always overwrites
  `.vikram/exports/<session-id>.md` (`crates/vikram-tui-v2/src/state.rs:5054,6418`;
  OpenCode `routes/session/index.tsx:1469-1585`,
  `packages/tui/src/ui/dialog-export-options.tsx`).
- **P2-10 External editor integration.** Add `<leader>e`/`/editor` to compose prompts or open
  files in `$VISUAL`/`$EDITOR` (OpenCode `packages/tui/src/context/editor.ts`,
  `config/keybind.ts:92`).
- **P2-11 Custom themes and system light/dark mode.** Load theme files from config dirs with
  override priority, detect system dark/light, add mode/lock commands
  (`packages/tui/src/theme/discovery.ts`, `theme/index.ts:41-50`,
  `context/theme.tsx:143-211`; Vikram six hardcoded presets in
  `crates/vikram-tui-v2/src/theme.rs:7-60`).
- **P2-12 User-configurable keybindings.** Move compile-time keymap to validated config
  overrides with contextual commands and effective-binding help
  (`packages/tui/src/config/keybind.ts:8-146`; Vikram `keymap.rs`).
- **P2-13 Notifications and focus awareness.** Add OS/terminal notifications and optional
  sounds on done/input-needed/permission/failure, gated by focus and config; currently only
  in-TUI toasts (`packages/tui/src/feature-plugins/system/notifications.ts`,
  `attention.ts`).
- **P2-14 Embedded terminal pane, split panes, dockable panels.** Add persistent terminal/
  panel infrastructure and focus/resize bindings (OpenCode `terminal-pane.tsx`,
  `context/panel.tsx`, `config/keybind.ts:96-101`).
- **P2-15 Markdown source toggle and renderer extensibility.** Add rendered/source toggle,
  code-block renderer hooks, inline math, session-link/find highlighting
  (`routes/session/index.tsx:286`, `plugin/markdown.ts`, `ui/inline-math.ts`); current
  rendering is fixed (`crates/vikram-tui-v2/src/render.rs:1741-1903`).
- **P2-16 Model picker favorites/recent and variant selection.** Add favorites, recent
  cycling, free/priced grouping, variant/effort picker
  (`packages/tui/src/component/dialog-model.tsx:36-120`, `app.tsx:932-976`); current picker is
  searchable but basic (`crates/vikram-tui-v2/src/state.rs:6120-6290,7978-8050`).

### 4.4 Server / API / platform

- **P2-17 Gateway artifact API and store.** Replace `GET /v2/artifacts`/`/v2/artifact`
  workspace-file listing (`crates/vikram-gateway-v2/src/server.rs:552-554,3068-3125`) with
  first-class artifact CRUD/provider/view routes (OpenCode
  `packages/protocol/src/groups/artifact.ts:42-95`); pair with P1-15 tools.
- **P2-18 Inbox/steering controls.** Add cancel and delivery-update endpoints and shared
  queue/steer state; current API only lists and acks (`server.rs:519-520,3435`;
  `packages/protocol/src/groups/session.ts:664-705`).
- **P2-19 Unified jobs and automation triggers/actions.** Keep Vikram's strong cron, add a
  general job registry with status/cancel/log ownership and an automation model supporting
  trigger/action types beyond prompt cron (`packages/protocol/src/groups/job.ts:32-48`,
  `automation.ts:33-82`, `packages/core/src/automation.ts:102-132,1123-1129`;
  Vikram cron routes `server.rs:497,599-616`, `vikram-daemon/src/{cron,jobs,triggers}.rs`).
- **P2-20 OpenAPI and typed SDK/client generation.** Publish an OpenAPI/JSON-Schema contract
  from a typed protocol layer, generate at least one first-party client, and add contract
  tests; current gateway is hand-written match routing (`server.rs:440-640`) with hand-rolled
  web fetch/SSE (`web_ui.rs:1583-1616,3066-3071`); OpenCode
  `packages/server/src/routes.ts:256`, `packages/protocol/src/api.ts:204`,
  `packages/httpapi-codegen`, `packages/sdk`.
- **P2-21 FS write/watch and PTY APIs.** Add sandboxed workspace write/watch endpoints and an
  interactive PTY streaming API with authorization and lifecycle; current gateway exposes
  workspace listing/read/git/shell only (`server.rs:544-551`; OpenCode protocol `fs.ts`,
  `pty.ts`).
- **P2-22 Machine pairing/relay/tickets.** Extend existing Ed25519 node registration
  (`server.rs:4239-4320`) with pairing links, scoped connection/file/browser tickets,
  reachability/relay state, lifecycle and revocation (`packages/protocol/src/groups/machine.ts:61-169`).
- **P2-23 Authenticated WebSocket upgrade surface.** Gateway currently offers HTTP + SSE only;
  add ticket-authenticated upgrade for intended bidirectional streaming surfaces
  (`packages/protocol/src/groups/experimental/browser-tunnel.ts:30-38`,
  `packages/server/src/handlers/experimental/browser-tunnel.ts:120-123`). Explicitly document
  if SSE-only is the intended boundary.
- **P2-24 Browser extension/tunnel surface.** Vikram has capable headless CDP automation with
  SSRF/lease controls (`crates/vikram-tools/src/browser.rs`), not an authenticated user-browser
  extension tunnel (`packages/plugin-browser/src/rpc.ts:720-778`). Decide product scope; if
  built, add relay/proxy protocol with origin and capability controls.

### 4.5 Providers / cost / plugins

- **P2-25 Automatic model catalogue, pricing and usage surfaces.** Vikram already tracks
  manual `pricing`, per-turn `cost_usd`, cumulative session cost and a warning threshold
  (`crates/vikram-runtime/src/config.rs:162-191,445-474`,
  `crates/vikram-runtime/src/turn/mod.rs:5873-5885`,
  `crates/vikram-runtime/src/session.rs:291-421`); it lacks models.dev-driven model metadata/
  auto-pricing, model variants and richer usage/cost APIs/UI
  (`packages/ai/src/cost.ts:10-31`, `packages/core/src/models-dev.ts`,
  `packages/core/src/session/{usage,stats}.ts`). Add catalogue sync, capability/variant
  metadata, auto cost fallback and stats surfaces.
- **P2-26 Provider/model overlays and request customization.** Add OpenCode-compatible
  provider/model settings, headers, body overlays and `request` fields per agent/model
  (`packages/schema/src/config/provider.ts`, `packages/schema/src/config/agent.ts`);
  evaluate against Vikram's configured provider schema.
- **P2-27 Plugin package/update check and signed registry.** After P1-25, add digest-pinned
  update/check/remove flows for signed Wasm artifacts; no remote marketplace unless keys,
  hashes, permissions and rollback are designed.
- **P2-28 Plugin ABI schema validation breadth.** The host exposes JSON Schemas but the built-in
  validator intentionally ignores regex/`$ref`/`format`; either add a vetted full validator
  behind the plugin boundary or keep and document the subset with warning
  (`docs/plugins/plugin-api-v2.md`).

### 4.6 Snapshot/history and CLI polish

- **P2-29 Session import and richer CLI session commands.** Add import with validation and
  conflict behavior; audit OpenCode `session list/delete/export/import` flags and Vikram
  parity (P1-36 covers the core gap).
- **P2-30 `mini` scrollback interface or explicit decision.** Either implement a minimal
  non-TUI mode or document why Vikram stays full-screen/stream-JSON only.
- **P2-31 CLI command/flag parity audit.** Compare OpenCode `upgrade`, `uninstall`, `api`,
  `debug`, `paths`, `stats`, `service`, `machine` with Vikram's larger but different command
  set; document intentional differences and add missing user-facing equivalents where
  valuable.

---

## 5. P3 — polish and deliberate scope decisions

- **P3-1 TUI localization.** Vikram TUI is English-only; OpenCode has web locale
  infrastructure and shared locale metadata (`packages/locale/src/index.ts`,
  `packages/ui/src/i18n/*`). Extract TUI strings to catalogs if localization is a goal.
- **P3-2 Richer command palette.** Merge settings entries, session lookup, suggested actions
  and shortcut footers; current palette is a fixed enum (~36 actions)
  (`crates/vikram-tui-v2/src/state.rs:1435-1510,4650-4660`;
  `packages/tui/src/component/command-palette.tsx:32-175`).
- **P3-3 OpenCode-compatible plugin marketplace and TUI/GUI/browser plugins.** Treat as
  explicit product decisions, not accidental omissions; if adopted, define signed packaging
  and trust model first.
- **P3-4 `share`/enterprise/public link behavior.** Either implement session sharing service
  integration or reject/diagnose these config keys as unsupported (see P1-2).
- **P3-5 Full OpenCode hook-name coverage.** Map Vikram's 27 hooks to OpenCode's documented
  extension points where semantics align, and document the rest
  (`docs/plugins/plugin-api-v2.md`, `packages/plugin/src/README.md`).
- **P3-6 Agent color/UI metadata and rationale display.** Parse is present; render color/hidden
  states consistently in pickers and command results.
- **P3-7 Session search FTS/index parity.** Vikram has session search tools; consider SQLite
  FTS indexing and richer search across all projects if remote/web search is needed
  (`packages/schema/src/config/flag.ts` `sqlite_fts`,
  `packages/core/src/tool/plugin/session-search.ts`; Vikram
  `crates/vikram-tools/src/session_search.rs`).
- **P3-8 Config documentation and schema drift guard.** Generate a test that asserts every
  OpenCode top-level key is either parsed/wired, explicitly rejected, or listed in a known
  compatibility allowlist (prevents future silent gaps like P0-1/P0-3).

---

## 6. Recommended execution waves

1. **Wave 0 — stop configuration/protocol/UX breaks:** P0-1 permissions key, P0-2 ACP
   stopReason, P0-3 model/providers shapes, P0-4 TUI quit precedence. Add compatibility
   fixtures first.
2. **Wave 1 — config and safety foundations:** P1-1 single loader, P1-2 missing keys triage,
   P1-3 compaction wiring, P1-4 managed policies, P1-5 watcher, P1-24 gateway plugin
   verification, P1-29 error mapping, P1-30 SSE fail-visible.
3. **Wave 2 — server/session/ACP:** P1-26 full ACP, P1-27 session lifecycle APIs, P1-28
   snapshot-backed revert, P1-31 auth/tickets/remote policy, P2-20 OpenAPI/SDK.
4. **Wave 3 — agent behavior:** P1-17 agent enforcement, P1-18 built-in agents/default_agent,
   P1-19 command roots, P1-20 skill roots, P1-21 references, P1-22 instructions, P1-16 subagent
   contract.
5. **Wave 4 — model/tool capabilities:** P1-7/8 OAuth, P1-9 adapters, P1-10/11 multimodal and
   media, P1-12 MCP resources/events, P1-13 Code Mode, P1-14 patch grammar, P1-15 artifacts,
   P1-25 plugin lifecycle, P2-17..24 platform APIs.
6. **Wave 5 — TUI/CLI/product UX:** P1-32..36 TUI/CLI workflows, P2-8..16 TUI polish,
   P2-29..31 CLI parity, P3 items.

---

## 7. Verification notes and corrections to earlier audit assumptions

- **No application code was modified** for this worklist; findings are static source
  comparison plus one read-only `vikram doctor` run against a temporary workspace/home. No
  build or test suite was claimed as run for this document.
- **Pricing exists (correction).** Vikram has manual `pricing`, per-turn `cost_usd`, cumulative
  session cost and `session_cost_warn_usd`; the gap is automatic models.dev pricing/metadata
  and usage surfaces, not a total absence of cost accounting.
- **Plan-tool duplication is legacy-only (correction).** The live `VikramOsApp` (doctor probe)
  exposes 84 core tools including `plan.update`, not `update_plan`. `update_plan` remains in
  the legacy `vikram-runtime` tool registry with a different schema; this is a cleanup/drift
  risk (P2-6), not a live duplicate-tool bug.
- **P0-1/P0-3/P0-4 and the ACP P0 were re-read in source** after subagent reports; the file
  references above point at the verified code paths.
- **Concurrent workspace changes:** the Vikram tree is dirty with unrelated work; this audit
  did not modify or revert any of it. Re-verify line references before starting each wave
  because files may have moved.
