# Plugin API v2

Vikram plugins are signed Wasm modules (`wasmi`, raw host functions, JSON
envelopes — no WIT/wasmtime, no JS/TS runtime). Manifest field `api_version`
selects the ABI: absent or `1` is the legacy hook ABI; `2` is described here.
v1 plugins keep loading and passing their existing tests unchanged.

Source of truth: `crates/vikram-tools/src/plugins.rs`,
`crates/vikram-tools/src/plugin_v2.rs`, `crates/vikram-plugin-sdk/src/lib.rs`.

## Manifest v2

```json
{
  "name": "sample",
  "version": "0.1.0",
  "hooks": [],
  "hooks_27": [],
  "fuel_limit": 500000,
  "sha256": "<hex>",
  "signature_hex": "<hex>",
  "api_version": 2,
  "capabilities": {
    "tools": true,
    "skills": true,
    "commands": true,
    "agents": false,
    "config": true,
    "events": true,
    "host": ["fs.read"]
  },
  "memory_limit_bytes": 16777216
}
```

- Manifest `name` must match `[A-Za-z0-9_-]{1,64}` (dots are rejected so a
  plugin cannot collide with another plugin's qualified tool name). Registration
  sub-resource names (tools/skills/commands/agents) allow
  `[a-zA-Z0-9._-]{1,64}`.
- `capabilities.{tools,skills,commands,agents,config,events}` gate which
  registration kinds the plugin may announce. A plugin cannot register a kind it
  did not declare.
- `capabilities.host` declares host-mediated calls (`host.info`, `fs.read`,
  `fs.list`, `fs.write`). Host lookup is deny-by-default; unknown host
  capabilities are rejected at handshake. `fs.write` is refused for
  non-`mutating` tools, requires a write lease, a fresh file stamp for existing
  files, and passes protected-path checks.
- `memory_limit_bytes` is optional; when absent the store uses a 64 MiB default
  (`DEFAULT_MEMORY_LIMIT_BYTES`). Every invocation gets a fresh store bounded by
  this cap.
- `fuel_limit` is required, must be positive, and must not exceed
  `1_000_000_000`. It is consumed by every invocation (fresh store per call).
- v1 manifests (`api_version` absent or `1`) carrying v2-only `capabilities` or
  `memory_limit_bytes` are rejected: those fields are not covered by the v1
  signature.

### Signing bytes

v1 signing bytes are unchanged. For `api_version >= 2`, the canonical JSON
object adds `api_version`, the `capabilities` object (with `host` sorted and
deduped) and, when set, `memory_limit_bytes`:

```json
{"api_version":2,"capabilities":{"agents":false,"commands":true,"config":true,"events":true,"host":["fs.read"],"skills":true,"tools":true},"fuel_limit":500000,"hooks":[],"memory_limit_bytes":16777216,"name":"sample","sha256":"<hex>","version":"0.1.0"}
```

`hooks_27` is included when non-empty. Signing covers the SHA-256 of the Wasm
bytes plus these fields; the artifact bytes are checked separately against
`sha256`. Ed25519 verification stays mandatory: workspace plugins require the
public key pinned at `$VIKRAM_HOME/plugin-keys/<name>.hex`; home plugins read
`public_key.hex` beside the manifest. `api_version` 0 or >2 is rejected.

## ABI

Imports (`vikram` module):

| Import | Signature | Purpose |
| - | - | - |
| `vikram.log` | `(ptr: i32, len: i32)` | Log line (bounded, max 4096 bytes, 32 per call) |
| `vikram.emit` | `(ptr: i32, len: i32)` | Annotation string |
| `vikram.call` | `(ptr: i32, len: i32) -> i64` | Capability call; packed JSON response |

Exports:

| Export | Signature | Purpose |
| - | - | - |
| `memory` | linear memory | Guest memory |
| `alloc` | `(len: i32) -> i32` | Allocate guest memory for host-written JSON |
| `describe` | `() -> i64` | Packed pointer/len of registration JSON |
| `invoke` | `(kind: i32, ptr: i32, len: i32) -> i64` | `kind` 0 = event, 1 = tool; packed response JSON |

Packed value: `((ptr as u32 as u64) << 32) | (len as u32 as u64)` as `i64`.
A packed value of 0 means empty/error. Host writes the request JSON into guest
memory via `alloc`; bounds are enforced (describe <= 256 KiB, tool text <=
128 KiB, host read <= 256 KiB, host list <= 512 entries, 32 host calls per
invocation, 64 MiB default memory cap, max 1,000,000,000 fuel per invocation).
The v2 handshake requires all four exports (`memory`, `alloc`, `describe`,
`invoke`); a missing export fails loading. A host call made reentrantly while
another host call is in progress fails closed with packed `0`; once the 32-call
budget is spent further host calls also return `0`.

### Registration envelope (`describe`)

```json
{
  "tools": [{"name": "echo", "description": "...", "input_schema": {"type": "object"},
             "output_schema": {"type": "string"}, "effect": "pure_read", "idempotent": true}],
  "skills": [{"name": "sample-skill", "description": "...", "path": null}],
  "commands": [{"name": "sample", "description": "..."}],
  "agents": [{"name": "...", "description": "...", "model": null}],
  "config": [{"key": "greeting", "description": "...", "default": "hello"}],
  "events": ["pre_tool"]
}
```

Registration names allow `[a-zA-Z0-9._-]`, 1..64 chars. `effect` is one of
`pure_read`, `idempotent_dry_run`, `mutating` (default `mutating`). Unparseable
envelopes, invalid names, invalid effects, duplicate tool/skill/command/agent/
config/event registrations, or undeclared capabilities fail loading.
`input_schema` (and optional `output_schema`) must be JSON objects. The v2
plugin host/ABI itself does not run schema validation; the registered `PluginTool`
exposes the schemas and inherits the loop's built-in schema validator at the
central tool boundary (`validate_input`/`validate_output`). That validator
covers a dependency-free subset of JSON Schema: boolean schemas, `type`, `enum`,
`const`, `required`, `properties`, `additionalProperties`, `minProperties`,
`maxProperties`, `propertyNames`, `dependentRequired`, `dependentSchemas`,
draft-07 `dependencies`, `items`, `prefixItems`, `additionalItems`,
`minItems`/`maxItems`, `uniqueItems`, `contains`/`minContains`/`maxContains`,
numeric bounds (including draft-04 boolean `exclusiveMinimum`/`exclusiveMaximum`),
`multipleOf`, `minLength`/`maxLength`, `allOf`/`anyOf`/`oneOf`/`not`, and
`if`/`then`/`else`. Keywords that need regex or reference resolution
(`pattern`, `patternProperties`, `format`, `$ref`/`$defs`, `unevaluated*`) are
intentionally unsupported and ignored.

### Tool invocation

Request (`kind = 1`):

```json
{"tool": "echo", "input": {"text": "hi"}}
```

Response:

```json
{"text": "echo: hi", "is_error": false, "edited_paths": []}
```

Registered tools are exposed as `plugin.<plugin>.<tool>` in the shared
`ToolRegistry` with source tag `Plugin`, deferred until looked up through
`tools.search`/code.execute. A plugin tool never shadows an already-registered
non-plugin tool. Effect class, conflict key (`plugin.<plugin>.<tool>`) and
idempotent hint come from the registration and are honored conservatively by
the central `StreamingToolExecutor` gate: lease, permission judge/approvals,
lane scheduling, effect log, taint, receipts and hooks all apply.

`input_schema`/`output_schema` are validated to be JSON objects at registration
and exposed on the registered tool. The v2 host/ABI does not itself validate
arguments or results; the loop's central `StreamingToolExecutor` validates
arguments before execution and validates output (when it parses as JSON and an
output schema is set) using its built-in JSON Schema subset. That subset is not
a full JSON Schema implementation. Guest-supplied `edited_paths` in the response
are ignored. The host records actual writes made through `fs.write` and reports
only those paths in the tool's `edited_paths`; if a non-`mutating` tool writes
through the host the call fails with a capability error.

### Event invocation

Request (`kind = 0`):

```json
{"event": "pre_tool", "payload": {...}}
```

Response:

```json
{"decision": "allow", "reason": "", "logs": []}
```

`decision` maps to `HookDecision`: `allow|continue|ok` -> Allow,
`deny|block` -> Deny, `annotate|modify` -> Annotate; unknown -> Deny.

For v2 plugins, the `events` list announced in `describe` is authoritative for
hook dispatch: a v2 plugin runs on a 27-point hook only if it subscribed to that
event name (`post_turn` covers the legacy Stop path; `on_stop`/`on_stop_with_active`
dispatch as `PostTurn`). Declaring `hooks_27` without a matching `events`
subscription does not schedule a v2 plugin. v1 plugins continue to use manifest
`hooks`/`hooks_27`. When a legacy `HookPoint6` pass runs after the 27-point pass,
plugins already handled in the 27-point pass are skipped so a plugin is never
invoked twice for one hook dispatch.

### Host capability calls

Request JSON to `vikram.call`: `{"capability": "fs.read", "path": "..."}`.
Responses are JSON objects with `ok` or an `error` string.

| Capability | Requirement | Response |
| - | - | - |
| `host.info` | declared in `host` | `{ok, plugin, workspace_root, session_id}` |
| `fs.read` | declared; lease allows `fs.read`; path inside workspace; regular file; not protected; <= 256 KiB | `{ok, path, text}` |
| `fs.list` | declared; lease allows `fs.list`; path inside workspace (default `.`) | `{ok, path, entries}` sorted, protected entries filtered, <= 512 entries |
| `fs.write` | declared; `mutating` tool; lease allows `fs.write`; path inside workspace; not protected; existing files must have a fresh read stamp and be <= 64 MiB | `{ok, path, bytes}` |

`fs.read` records a file stamp for the session so a subsequent `fs.write` to an
existing file is accepted only while the stamp is fresh. `fs.write` writes to a
sibling temp file, fsyncs, preserves existing permissions, atomically renames
into place, rejects paths that change containment across parent creation, and
queues a checkpoint snapshot (prior bytes when overwriting, creation marker for
new files) that is persisted after tool invocation, even if the guest traps.
If persisting a queued checkpoint fails, the tool call fails with
`file mutation applied but checkpoint persistence failed for N pending
snapshot(s): ...` (the filesystem mutation is already applied and is not rolled
back). `fs.write` responses omit the host-resolved absolute path.

No ambient filesystem, network, env or process access exists. Every denial
returns `{ok: false, error}` and the tool's `edited_paths` report host-recorded
writes only. Guest-declared `edited_paths` are ignored. Host calls are limited
to 32 per plugin invocation and are non-reentrant (a reentrant host call returns
packed `0` and fails closed).

### Error behaviour

- Fuel exhausted -> tool error `plugin fuel exhausted`; registration handshake
  fails with a fuel error.
- `is_error: true` -> `ToolOutput::error(text)`.
- Oversized response/describe -> error (never truncated silently).
- Host capability denial (undeclared, lease denied, non-mutating `fs.write`,
  protected path, stale stamp, oversized read, budget exhausted) -> JSON error
  from the host call; the plugin decides how to surface it.
- Input validation failure -> `invalid tool arguments: ...` error result before
  tool execution (central loop gate, built-in schema subset); output validation
  failure -> `tool output failed schema validation: ...`. The plugin host/ABI
  does not run schema validation itself.
- Checkpoint persistence failure after a host `fs.write` -> error naming the
  pending snapshot(s) and the underlying failure; the write itself stays
  applied. If the guest also failed, both errors are combined in the result.

## Lifecycle and reload

1. Scan workspace `.vikram/plugins/*` (key pinned under `$VIKRAM_HOME/plugin-keys`)
   and `$VIKRAM_HOME/plugins/*` (key co-located).
2. Read manifest, compute canonical signing bytes, verify SHA-256 + Ed25519.
3. Compile Wasm; for v2 call `describe`, validate names/schemas/capabilities.
4. Register v2 tools into `ToolRegistry` (`plugin.<name>.<tool>`, source
   `Plugin`), skills/commands/agents/config into `PluginServices`.
5. `vikram plugins reload` (or `VikramOsApp::reload_plugins`) rescans and swaps
   the catalog via `ArcSwap` without restart; old plugin tools are removed by
   source and re-registered, and the app refreshes its `plugin_services` and
   `plugin_warnings` snapshots. A changed plugin that fails verification is
   rejected and the previous verified version stays live. Warnings are returned
   to the caller.

### Known limitations

- `fs.write` runs synchronously inside the Wasm host call and therefore does not
  take the async `PathLockTable` path locks; it relies on lease, effect, path
  containment/protected checks, fresh-read stamps and atomic rename.
- Writes through `fs.write` happen inside the already-authorized plugin tool
  invocation; v2 does not raise a separate per-write approval prompt.
- Schema enforcement uses the loop's built-in JSON Schema subset at the central
  tool boundary; schemas using keywords outside that subset (`pattern`,
  `patternProperties`, `format`, `$ref`/`$defs`, `unevaluated*`) are not
  enforced because those keywords are ignored.
- Memory, fuel, host-call and payload limits bound each invocation. Checkpoint
  snapshots are queued in host state and persisted after invocation; a
  persistence failure is surfaced as a tool error, but the already-applied file
  mutation is not rolled back.

## Security argument

- Trust stays rooted in Ed25519 over the canonical manifest including the Wasm
  digest; workspace plugins cannot self-trust.
- Wasm runs under wasmi with per-call fuel (capped at 1,000,000,000), a fresh
  store and bounded memory (default 64 MiB, or `memory_limit_bytes` when set);
  no WASI imports are required or provided.
- Capabilities are declared, signed and enforced host-side; registration kinds
  and host calls fail closed when undeclared, when the tool lease denies them,
  when the effect class is too low (`fs.write` needs `mutating`), when a
  protected path or stale file stamp is encountered, or when the per-invocation
  host-call budget/reentrancy guard is hit.
- v2 hook dispatch is driven by the signed `describe` event subscriptions; a v2
  plugin cannot be scheduled by an unsigned path, and already-handled plugins
  are not invoked twice through the legacy pass.
- Plugin tools are ordinary registry `Tool`s, so the single central gate
  remains the execution path for permissions, leases and receipts, and plugin
  tools cannot shadow non-plugin tools.
- `edited_paths` reported to the loop come from host-observed `fs.write` calls,
  not from guest-controlled response fields.

## SDK and sample

`crates/vikram-plugin-sdk` (no dependencies) provides `Plugin`,
`export_plugin!`, `Registrations` builders, JSON helpers and response builders.
`plugins/vikram-plugin-sample` registers one read-only tool, one skill, one
command, one config key and one `pre_tool` hook; its README lists exact build,
sign and install commands.

## v1 compatibility

v1 manifests (no `api_version` or `api_version: 1`) keep the existing
`on_hook` / `on_hook_27` exports, 6/27 hook points and decision codes 0/1/2.
v2 plugins are dispatched through `dispatch_event` / `dispatch_hook_27` and
`collect_plugin_tools`.
