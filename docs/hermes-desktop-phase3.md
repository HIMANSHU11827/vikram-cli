# Hermes Desktop → Vikram GPUI: Phase 3 backend audit

> Parent docs: `docs/hermes-desktop-port.md`, `docs/hermes-desktop-phase2.md`.
> Scope: the remaining Hermes surfaces — cron, bots/agents management, skills,
> tasks/workers, messaging/webhooks/inbox/artifacts, provider settings, allow
> list. For each: what the Hermes UI does, what Vikram backend actually exists
> (exact signatures, `file:line`, verified in source 2026-12-12), and an honest
> mapping or an explicit **GAP**. No Rust code was changed for this audit.
>
> Desktop state today (verified): `vikram-desktop` already wires
> `SetProvider`, `RefreshAllowList`/`AllowAmendment`/`Unallow`, and read-only
> `RefreshBots` (`crates/vikram-desktop/src/bridge.rs:58-80`, handlers
> `:298-322`). Its dependencies are `vikram-link`, `vikram-runtime`,
> `vikram-policy`, `vikram-contracts` — **not** `vikram-daemon`
> (`crates/vikram-desktop/Cargo.toml:15-31`). It boots or discovers a hub via
> `Hub::start`/`Client::discover` (`src/main.rs:34,52`).

## Summary

| Surface | Vikram backend (surface-reachable?) | Verdict |
|---|---|---|
| Cron / scheduled jobs | Full engine in `vikram-daemon`, **no link route, no `Client` method, no `EventKind`** | Buildable host-locally (add `vikram-daemon` dep, TUI precedent); remote-hub case is a GAP |
| Bots management | Complete `Client` API (`bot_create`…`control_bot`) | Buildable now via new bridge commands; `icon`/`description` edit are GAPs |
| Skills | Complete `Client` API (`skill_list`…`skill_disable`) | Buildable now; editing an existing skill's body is a GAP |
| Tasks | Read via `Client::tasks()`; `complete_task` only relabels state | Display ✅; a "cancel/stop task" button would be a lie — GAP |
| Workers | Read-only in snapshot; **no control method anywhere** | Display ✅; any control is a GAP |
| Messaging platforms | `vikram-gateway` engine + CLI config; **no link route/`Client`/`EventKind`** | GAP (no surface-reachable API) |
| Webhooks | Link trigger routes exist server-side; **no `Client` method**; sink wired only in `vikram link serve` | Fire/list buildable after adding `Client` methods + hub wiring; Hermes-style route CRUD is a GAP |
| Inbox | Daemon notify log file, host-local `cli::inbox_tail` only; **no link route** | Host-local only, same caveat as cron; no read/unread state |
| Artifacts | **Nothing** — no registry, route, `Client` method, or event | GAP |
| Provider settings | `Client::set_provider` exists and is already wired in desktop | Write ✅ wired; prefill read and secret entry over link are GAPs |
| Allow list | `Client::allow_list/allow/unallow` exist and are already wired in desktop | ✅ wired; structured rule builder is UI-only work over a fixed grammar |

## 1. Cron / scheduled jobs

### Hermes source

| File | Lines | Role |
|---|---|---|
| `src/app/cron/index.tsx` | 1,738 | The cron page: job list, editor, run history |
| `src/app/cron/cron-job-model.ts` | 165 | Job model/projection |
| `src/app/cron/open-cron-run.ts` | 163 | Open a run's session from the page |
| `src/app/cron/use-cron-run-stop.ts` | 178 | Stop a running cron run |
| `src/app/cron/cron-actions.ts` | 114 | Mutations + refresh (`mutateAndRefreshCronJobs`, `triggerAndRefreshCronJobs`) |
| `src/app/cron/job-state.ts` | 96 | Job state derivation |
| `src/app/cron/run-control.ts` | 93 | Run controls |
| `src/app/cron/blueprints.tsx` | 91 | Job blueprints/templates |

Route: `CRON_ROUTE = '/cron'` (`src/app/routes.ts:29`).

### Vikram backend — the engine is complete, the surface door is not

**No `Client` method, no link route, no `EventKind`.** Verified: `cron` does
not occur in `crates/vikram-link/src/local.rs` or `server.rs`, and the route
table (`server.rs:585-797`) has no cron/job route. `vikram-link` deliberately
does not depend on the daemon (the `TriggerSink` trait at `server.rs:108-121`
exists precisely to keep it that way).

The real backend is `crates/vikram-daemon`, a complete scheduler:

- **Typed manager** (`src/jobs.rs`): `JobManager::create(&self, draft: NewJob, now: Millis) -> Result<Job, ManagerError>` (`:225`),
  `list(&self) -> Result<Vec<Job>, ManagerError>` (`:320`),
  `find(&self, needle: &str)` (`:325`, id / exact name / prefix),
  `enable(&self, needle: &str, on: bool, now: Millis)` (`:352`),
  `run_now(&self, needle: &str, now: Millis)` (`:371`),
  `remove(&self, needle: &str)` (`:382`),
  `history(&self, job_id: &str, limit: usize) -> Result<Vec<Run>, ManagerError>` (`:510`).
  `NewJob` fields (`:23-48`): `name, description, schedule, timezone, mode,
  payload, target, agent, bot, timeout_ms, retries, priority, order, enabled,
  auto_approve, env, output_file, verify_command`.
- **Job record** (`src/store.rs:141-174`): `id, name, description, schedule`
  (as typed), `timezone, mode: JobMode` (`Agent|Script|Workflow|Delegate|
  Maintenance`, `:23-35`), `payload, target, agent, bot, timeout_ms, retries,
  priority, order, enabled, created_ms, updated_ms, last_run_ms, next_run_ms,
  last_status, auto_approve, verify_command`. Run record `Run` (`:215-229`):
  `id, job_id, slot_ms, attempt, started_ms, finished_ms, status
  (Running|Ok|Failed|Unknown|Cancelled|Skipped), session, output, error,
  delivery, delivery_note`.
- **Schedules** (`src/cron.rs`): `Schedule::parse(spec, zone, now) -> Result<Schedule, ScheduleError>`
  (`:111`) accepts `every 10m`, `in 30m`, `at 2026-11-03T09:00`, five-field cron,
  `@daily`-style aliases, and `on <trigger>` event subscriptions.
- **Text API** (`src/cli.rs`, returns formatted `String`, not structured data):
  `store() -> Result<ScheduleStore, String>` (`:37`, opens the shared
  `$VIKRAM_HOME/vikram.db` — `config.rs:1223` `database_path()`),
  `cron_list()` (`:387`), `cron_add(name, schedule, draft)` (`:513`),
  `cron_add_script(...)` (`:520`), `cron_show(needle)` (`:629`),
  `cron_edit(needle, draft)` (`:728`), `cron_pause/resume/run/remove/history`
  (`:835/:846/:865/:879/:888`), `jobs_list(limit)` (`:1142`),
  `jobs_cancel(needle)` (`:1249`, writes a `cancel.<runid>` state key the
  running daemon polls), `jobs_cancel_member(needle, agent)` (`:1263`).
- **Execution**: a separate supervisor process (`vikram daemon start`, `cli.rs:145-211`)
  claims due jobs on its tick. `run_now`/`cron_run` only arm the slot — the
  daemon must be running for anything to fire.

### UI mapping

The TUI already does exactly this host-locally: `crates/vikram-cli/src/terminal.rs`
opens `vikram_daemon::cli::store()` (`:3583`), builds `JobManager` (`:3611`),
and calls `cron_pause`/`cron_resume` (`:4442-4444`). The store is built for
multi-process use (WAL + busy timeout, `store.rs:263-266`).

- **✅ Buildable, host-local only:** add `vikram-daemon` to `vikram-desktop`,
  call the **typed** `JobManager` API on the bridge thread (the
  `ReadWorkspaceFile` precedent: host operations stay host operations, never
  routed through `Client`). List/editor/pause/resume/run-now/remove/history
  all map. The `cli.rs` `String` functions are the wrong shape for GPUI —
  use `JobManager`/`ScheduleStore` directly.
- **⚠️ Honest caveats for that path:** (a) it reads/writes the **desktop
  machine's** `$VIKRAM_HOME/vikram.db` — correct when the desktop is attached
  to a local hub or its own embedded runtime, wrong when attached to a remote
  hub; the UI must say which machine's jobs it is showing. (b) No live
  updates: there is no `EventKind` for job changes, so refresh on entry +
  manual refresh only. (c) "Run now" arms a slot; if no daemon runs, nothing
  fires — say so (the CLI does, `cli.rs:593`).
- **GAP (remote-hub case):** no link routes/`Client` methods exist. Proposed,
  does not exist: `GET/POST /link/cron`, pause/resume/run/remove verbs, and a
  `CronChanged` wire event.
- Hermes' "stop a running cron run" maps to daemon `jobs_cancel`
  (`cli.rs:1249`) — a real stop, but again host-local only, and it targets
  **daemon runs**, not the runtime `BackgroundTask`s of §4. Do not conflate.

## 2. Bots / agents

### Hermes source

`src/app/agents/index.tsx` (433 lines); route `AGENTS_ROUTE = '/agents'`
(`routes.ts:32`).

### Vikram backend — complete

`Client` (`crates/vikram-link/src/local.rs`):

| Method | Line | Route |
|---|---|---|
| `bots(&self) -> Result<Vec<BotSnapshot>, String>` | 423 | `GET /link/bots` |
| `bot_create(&self, name: &str, role: &str, description: &str) -> Result<BotId, String>` | 748 | `POST /link/bots` |
| `bot_rename(&self, bot: &BotId, name: &str) -> Result<(), String>` | 774 | `POST /link/bots/{id}/rename` |
| `bot_set_role(&self, bot: &BotId, role: &str) -> Result<(), String>` | 779 | `.../role` |
| `bot_set_soul(&self, bot: &BotId, soul: &str) -> Result<(), String>` | 784 | `.../soul` |
| `bot_delete(&self, bot: &BotId) -> Result<(), String>` | 789 | `.../delete` |
| `bot_chat(&self, bot: &BotId) -> Result<SessionId, String>` | 806 | `.../chat` |
| `bot_new_chat(&self, bot: &BotId) -> Result<SessionId, String>` | 811 | `.../new-chat` |
| `control_bot(&self, bot: &BotId, control: &str) -> Result<(), String>` | 816 | `.../control` |

Create needs exactly three fields: `name` and `role` are required strings,
`description` defaults to `""` server-side (`server.rs:1723-1729`); the
runtime persists the row and returns the new `BotId`
(`runtime.rs:6434-6449`, `icon: None`, `soul: ""` at create).
`control` must be `"pause"`, `"resume"`, or `"stop"` (server parses at
`server.rs:1804-1816`; runtime enum `BotControl::{Pause,Resume,Stop}`,
`runtime.rs:56-60`, applied at `:6285`). Rename trims and rejects empty
(`runtime.rs:6454-6458`). `BotSnapshot`/`BotProfile`
(`types.rs:165-186`): `id, name, role, description, icon: Option<String>,
created_ms, soul` + `state, current_task, progress, session, unread`.
Live echo: `EventKind::BotChanged(BotRow)` / `AgentRemoved`
(`wire.rs:248-251`, `BotRow` at `:93-102`).

Desktop today: `RefreshBots` → `BridgeEvent::Bots` exists and renders
read-only (`bridge.rs:58,96`).

### UI mapping

- **✅ Buildable now** (new `DesktopCommand` variants): create form
  (name + role + description), rename, set-role, soul editor (textarea —
  `soul` is the bot's standing instructions, `types.rs:172-174`), delete
  (confirm dialog; no undo exists), chat / new-chat, pause/resume/stop.
- **GAP:** `icon` — the profile field exists but **no setter exists anywhere**
  (create hardcodes `None`, no Client/runtime op). No avatar picker.
  `description` is create-only (no edit op). An "edit bot" form may only
  offer name/role/soul.

## 3. Skills

### Hermes source

`src/app/capabilities/skills/skills-tab.tsx` (555 lines),
`src/app/capabilities/catalog/skill-catalog.tsx` (388 lines).

### Vikram backend — complete CRUD

`Client` (`local.rs`): `skill_list(&self) -> Result<Vec<Skill>, String>`
(`:956`, `GET /link/skills`), `skill_get(&self, name: &str) ->
Result<Option<Skill>, String>` (`:966`, 404 → `None`),
`skill_create(&self, name: &str, description: &str, body: &str) ->
Result<(), String>` (`:992`, `POST /link/skills`),
`skill_rename(&self, name: &str, new_name: &str)` (`:999`),
`skill_delete(&self, name: &str)` (`:1003`),
`skill_import(&self, path: &str)` (`:1007`),
`skill_enable(&self, name: &str)` (`:1011`),
`skill_disable(&self, name: &str)` (`:1015`).
Runtime mirrors at `runtime.rs:7394-7513`. `Skill` fields
(`crates/vikram-runtime/src/skills.rs:14-36`): `name, description,
instructions` (populated only on `skill_get`), `allowed_tools, path,
loaded, enabled, scope, trust`. Live echo: `EventKind::SkillsChanged`
(`wire.rs:292-295`); `snapshot.skills` carries **names only**
(`types.rs:443`); `Metrics.skills_discovered/skills_loaded`
(`types.rs:75-78`).

Verified semantics that shape the UI: `skill_create` **refuses an existing
name** (`vikram-skills/src/manager.rs:63-65` `reject_existing`) and requires
a non-empty `description` (`:68-73`). Writes are owner-admin-gated server
side (`Action::ManageSkills`, `server.rs:2171`).

### UI mapping

- **✅ Buildable now:** list (name/description/scope/enabled/trust badge),
  detail-on-select via `skill_get` (instructions + allowed-tools + path),
  enable/disable toggle, rename, delete (confirm), create form
  (name + description + body), import by path.
- **⚠️** `skill_import(path)` is a path **on the runtime host**. A desktop
  file picker is only honest same-machine; against a remote hub the typed
  path is interpreted on the other machine — label it as such.
- **GAP:** editing an existing skill's instructions/description. There is no
  update method, and `skill_create` refuses existing names. Delete + recreate
  is *not* equivalent (a skill directory may ship resource files that create
  does not restore; rename copies the whole directory, `runtime.rs:7479-7510`).
  The detail view is read-only for body text until a backend update lands.
  Surface the server's refusal text verbatim when a create collides.

**Implemented (desktop, 2026-12-12):** Settings ▸ Skills section
(`crates/vikram-desktop/src/bridge.rs`, `app.rs`):
`RefreshSkills`/`SkillCreate { name, description, body }`/
`SkillDelete { name }`/`SkillEnable { name }`/`SkillDisable { name }` →
`Client::skill_list/skill_create/skill_delete/skill_enable/skill_disable`, each
mutation re-reading via `BridgeEvent::Skills(Vec<Skill>)`. The UI lists
name/description/enabled/scope/trust with Refresh, Enable/Disable and Delete,
plus a name+description create form (the `body` field is sent empty, matching
the TUI create precedent at `terminal.rs:2416`); create collisions surface the
server's refusal via the bridge `Failed` notice. Sidebar Capabilities now
routes to Settings (the Skills section). Remaining GAPs unchanged: editing an
existing skill's body/description (no update method exists, above), and
rename/import/detail (`skill_get`) are not wired in the desktop UI.

## 4. Tasks / workers

### Hermes source

No dedicated Hermes route; the analogues are the inspector's background
activity and cron runs (§1). This section audits Vikram's own registries,
which the Phase-2 inspector already displays.

### Vikram backend

- **Tasks (runtime background tasks):** `Client::tasks(&self) ->
  Result<Vec<BackgroundTask>, String>` (`local.rs:433`, `GET /link/tasks`);
  also in every snapshot (`types.rs:437`). `BackgroundTask`
  (`types.rs:210-216`): `id, name, session, state, started_ms`. `TaskState`
  (`:202-207`): `Running | Completed | Failed | Cancelled`. Live echo:
  `EventKind::TaskChanged` (`wire.rs:260-262`).
- **The only task write:** `Client::complete_task(&self, id: &str, state:
  &TaskState) -> Result<(), String>` (`local.rs:942-953`,
  `POST /link/tasks/complete`; handler `server.rs:2120-2134`). Runtime:
  `complete_task` → `tasks.finish(id, state)` (`runtime.rs:6740-6744`,
  `bots.rs:260-281`) merely **sets the recorded state**. It does not cancel
  the underlying turn or worker — nothing is signalled.
- **Workers (delegated subagents):** `WorkerSnapshot` (`types.rs:417-428`):
  `id, session, parent, status: String` (`running|partial|done|degraded`),
  `attempts, objective, artifact: Option<String>, notes_waiting`; carried in
  `snapshot.workers` (`types.rs:440`). Runtime exposes only
  `worker_snapshots()` (`runtime.rs:6411`). **No `Client` method, no link
  route, no control of any kind** (verified: the only `worker` fns on the
  handle are the two `worker_snapshots` reads).
- The one real stop in this area is per-session:
  `Client::cancel(session)` (`local.rs:508`) — it cancels a session's turn,
  and a bot's `control_bot("stop")` cancels its session's turn
  (`runtime.rs:6310-6325`).

### UI mapping

- **✅ Display:** tasks list + workers list from snapshot/`tasks()`, live via
  `TaskChanged`. Already the Phase-2 inspector's job.
- **⚠️ Honest labelling:** `complete_task` may be offered only as
  "mark completed / mark failed". A button labelled **Cancel task** wired to
  `complete_task(id, Cancelled)` would claim an effect the backend does not
  have — the work keeps running. **GAP:** a real task/worker stop.
- **GAP:** any worker control (stop, retry, steer). None exists; rows are
  read-only. (Daemon cron-run cancel, §1, is a different registry and must
  not be presented as task/worker control.)

## 5. Messaging platforms / webhooks / inbox / artifacts

### Hermes source

| Surface | File | Lines |
|---|---|---|
| Messaging | `src/app/messaging/index.tsx` (+ `sheets.tsx`, `telegram-qr-setup.tsx`, `portal-list.tsx`, `relay-link.tsx`, `catalog-platforms.tsx`) | 1,573 (+3,029) |
| Webhooks | `src/app/webhooks/index.tsx` | 716 |
| Inbox | `src/app/inbox/index.tsx` (store: `$inboxItems`, `markInboxItemRead`) | 227 |
| Artifacts | `src/app/artifacts/index.tsx`, `artifact-utils.ts`, `item-index-snapshot.ts` | 690 / 728 / 277 |

### 5a. Messaging platforms — GAP (no surface-reachable API)

Vikram *has* the engine: `crates/vikram-gateway` (28 platform adapters under
`src/platforms/`, `GatewayPlatform` hosts in `src/host.rs`) running as its
own process via `vikram gateway` (`crates/vikram-cli/src/gateway.rs`).
Configuration lives in the CLI binary crate, not a library surface:
`PLATFORM_SPECS` — 28 platforms with required/optional env vars
(`crates/vikram-cli/src/gateway_config.rs:91-262`), persisted toggles in
`$VIKRAM_HOME/gateway.json` (`GatewayConfig`, `:429-441`), credentials
resolved env-first then `$VIKRAM_HOME/.env` (`env()`, `:395-407`).

Verified absence: `gateway`/`platform` do not occur in
`crates/vikram-link/src` — **no route, no `Client` method, no `EventKind`**.
Desktop neither depends on `vikram-gateway` nor on the CLI crate that owns
the config. **GAP:** neither a live messaging page nor a platforms settings
list can be built honestly today. Proposed (does not exist): link routes
for platform status/toggles fed from `gateway_config`, or a library move of
`PLATFORM_SPECS`/`GatewayConfig` out of the CLI crate.

**Implemented (desktop, host-local, 2026-12-12):**
`crates/vikram-desktop/src/gateway_config.rs` mirrors the CLI storage path
for a Messaging settings page: `PlatformInfo { name, configured, fields }`
(field *names* only, never values), `list_platforms()`, and
`set_credential(platform, field, value)`. Presence resolves exactly like
the CLI's `env()` — process environment first (trimmed, non-empty), then
`$VIKRAM_HOME/.env` via `vikram_runtime::config::parse_dotenv`; `configured`
mirrors `vikram gateway list` (`PlatformSpec::missing()`: all required
variables, plus `GATEWAY_WEBHOOK_BIND` on the 12 webhook platforms, which
is also an accepted field there). Writes rewrite the one `KEY` line in
`$VIKRAM_HOME/.env` in place (comments/unrelated lines preserved, a
commented `# KEY=` placeholder from `gateway add --yes` replaced), 0600 via
same-directory temp + rename — the `write_secret` mechanism
(`config.rs:1298`) parameterized by path for tests; empty/multiline values
and unknown platform/field are refused without touching the file. The
28-row spec table is mirrored from `PLATFORM_SPECS`
(`crates/vikram-cli/src/gateway_config.rs:91-262`; that crate is a binary
with no library surface, so the mirror must be kept in step). Not handled:
on/off toggles in `$VIKRAM_HOME/gateway.json`, discovered manifest
platforms under `$VIKRAM_HOME/platforms/`, live gateway status/control
(still no link route/`Client`/`EventKind`), and credential *verification*
(`vikram gateway check` stays CLI-only). Same-machine caveat as §1: this
reads/writes the desktop machine's `$VIKRAM_HOME`, not a remote hub's.

**Update (desktop, host-local, 2026-12-13):** the on/off toggles above are
now handled in the same module: `PlatformInfo.enabled` and
`set_enabled(platform, enabled)` mirror the CLI's `GatewayConfig`
(`crates/vikram-cli/src/gateway_config.rs:429-491`, shape
`{"platforms": {"<name>": {"enabled": bool}}}` in
`$VIKRAM_HOME/gateway.json`). Only an explicit `enabled: false` disables a
platform — `enabled: true` and absence (auto) both report `enabled: true`,
mirroring `toggle`/`is_disabled` (`:470-478`); `configured` is unchanged.
Toggle writes preserve other platforms/keys, go through the same atomic
0600 temp+rename as credential writes, and refuse unknown platforms and a
corrupt `gateway.json` without touching/overwriting the file.

### 5b. Webhooks — trigger hooks exist; Hermes-style route CRUD is a GAP

Two different things share the name:

- **Vikram trigger hooks (real, narrow):** link routes `POST
  /triggers/<name>` and `GET /triggers` (`server.rs:754-766`) behind the
  `TriggerSink` trait (`server.rs:114-121`: `fire(name, detail)`,
  `hooks() -> Vec<String>`). Firing writes a `webhook` event into the
  daemon's event store; jobs subscribed `on webhook:<name>` wake on the
  daemon's next tick. Daemon side: `webhook_fire(name, detail)`
  (`crates/vikram-daemon/src/cli.rs:950`), `webhook_hooks()` (`:977`).
  **But:** there is **no `Client` method** (`trigger` does not occur in
  `local.rs`), and the sink is wired in exactly one embedder —
  `vikram link serve` (`crates/vikram-cli/src/link.rs:19-29,135`). The
  embedded hub (`Hub::start`, `local.rs:117-141`) never calls
  `with_triggers`, so against a desktop-hosted hub both routes answer 503
  (by design, `server.rs:224-225`).
- **Hermes webhook routes (CRUD):** create/delete/enable webhook endpoints
  with signing secrets (`createWebhook`, `deleteWebhook`,
  `setWebhookEnabled` in `app/webhooks/index.tsx`). **No Vikram equivalent
  exists** — no route registry to CRUD. GAP.

**Mapping:** a "fire test hook / list hooks" panel is buildable only after
(a) `Client` methods for the two routes land and (b) the hub the desktop
talks to has a sink wired — otherwise the panel must render the 503 honestly.
Hook *names* are never secrets; the fired `detail` is the request body.

### 5c. Inbox — host-local log only

Hermes' inbox is a per-item store with read/unread state
(`markInboxItemRead`). Vikram's nearest analogue is the daemon's local
delivery sink: `inbox_tail(limit)` / `inbox_clear()`
(`crates/vikram-daemon/src/cli.rs:1889-1926`) read/delete the notify log at
`notify::log_path(&home())` (`crates/vikram-daemon/src/notify.rs:139`).
**No link route, no `Client` method, no event.** It returns text lines —
no per-item read state, no structured items.

**Mapping:** same host-local caveat as cron (§1): buildable only with a
`vikram-daemon` dep, showing this machine's log lines, with Clear deleting
the whole file. Against a remote hub it is a GAP. Do not draw read/unread
badges — there is no such state to read.

### 5d. Artifacts — GAP (verified none)

No artifact registry, route, `Client` method, or `EventKind` exists
(`artifact` does not occur in `crates/vikram-link/src`; the only hit in
runtime types is `WorkerSnapshot.artifact: Option<String>` — a filesystem
path string, `types.rs:426`). Tool-result code/HTML stays in the transcript
and inspector (§4a output box, Phase 2). The Hermes artifacts page
(versioned registry, rendered/source toggle, download) has nothing to bind
to. GAP.

## 6. Provider settings

### Hermes source

`src/app/settings/model-settings.tsx` (1,903), `providers-settings.tsx`
(1,174), `keys-settings.tsx` (304); `SettingsView` includes `'providers' |
'keys' | 'gateway'` (`src/app/settings/types.ts:7-22`).

### Vikram backend

**Write — exists, already wired in desktop.**
`Client::set_provider(&self, base_url: &str, api_key_env: &str, provider:
&str) -> Result<(), String>` (`local.rs:1151-1167`, `POST /link/provider`;
owner-admin only, `server.rs:2396-2416`). Runtime
`set_provider(base_url: String, api_key_env: String, provider: String)`
(`runtime.rs:5246-5297`): trims; rejects empty `base_url`/`api_key_env`;
empty `provider` → `"openai"`; writes `$VIKRAM_HOME/config.json`
(`Config::save`, `config.rs:1116`; path `:1219`), reloads live, and emits a
`Notice` naming whether `${api_key_env}` resolves. Desktop:
`DesktopCommand::SetProvider` (`bridge.rs:65-69`, handler `:298-302`) driven
by the three-field form in `app.rs:2085-2112` (starts blank — see below).

**Read current values — GAP over link.** No `Client` method returns the
current `base_url`/`api_key_env`/`provider`. The only provider fact on the
wire is `Metrics.provider: Option<String>` (and `model`) (`types.rs:48-49`)
via `Client::metrics()` (`local.rs:413`) / `EventKind::Metrics`
(`wire.rs:176-178`). `StateSnapshot` has no provider fields
(`types.rs:431-448`). The TUI's hub path reads the config file directly for
exactly this reason (`crates/vikram-cli/src/terminal.rs:682-688`,
"Same config file on this machine").

**Credentials — env var *names* only; the secret never crosses the link.**
`set_provider` takes the variable's name, never the key. Resolution:
process environment first, then `$VIKRAM_HOME/.env`
(`config.rs:1146-1168` `api_key`/`key_present`; `:1193-1202`
`key_with_source`). Writing a key has **no link route and no `Client`
method**: it is the host-local `config::write_secret(name, value) ->
Result<PathBuf>` (`config.rs:1298`, 0600, rename-swapped). How surfaces do
it today:

- **TUI/CLI:** provider picker rows are presets `(kind, base_url,
  api_key_env)` from `provider_registry::effective()`
  (`crates/vikram-cli/src/provider_registry.rs:76` — builtins
  `PROVIDER_PRESETS`, `crates/vikram-runtime/src/providers.rs:60`, plus
  `$VIKRAM_HOME/providers.json`); choosing one calls `set_provider`, then
  either prompts for the key (`write_secret` + `reload_config` +
  `refresh_models`, `terminal.rs:2360-2372`) or refreshes models
  (`terminal.rs:4250-4311`). A custom endpoint keeps the current key var and
  kind (`terminal.rs:2346-2359`). CLI equivalent: `vikram presets use <id>`.
- **Desktop:** form sends the triple only; there is no key-entry field and
  correctly so over a remote hub — but same-machine, key entry *could* call
  host-local `write_secret` + `Client::reload_config()` (`local.rs:1186`).

**What a settings form needs:** `base_url` (required), `api_key_env`
(required, non-empty — note `config.rs:1181-1189`: an *empty* env name is
how keyless local endpoints are represented in a hand-written config, but
`set_provider` refuses empty, so keyless endpoints cannot be saved through
the link call — a real, if narrow, backend restriction to surface in the
form), `provider` kind (`"openai"` | `"anthropic"`, `providers.rs:21`;
empty → `"openai"`), then optionally `Client::set_model(session, model)`
(`local.rs:1170`) for a preset's suggested model and
`Client::refresh_models()` (`local.rs:1180`). Preset rows can be built
host-locally from `PROVIDER_PRESETS` (in `vikram-runtime`, already a desktop
dependency) — but user customs in `providers.json` live in the CLI crate,
currently unreachable from desktop. Config fields with **no** link write
path at all (`fallback_endpoints`, `config.rs:33`; search/context/etc.) are
GAPs for any "advanced" section.

### UI mapping

- **✅ Built:** triple-entry form → `set_provider` → runtime `Notice` echoes
  the outcome (including "key empty — add it to `$VIKRAM_HOME/.env`").
- **GAP:** prefill of current values (no read), secret entry over link
  (host-local `write_secret` only, same-machine caveat), preset list
  including user customs, keyless-endpoint save via link.

## 7. Allow list

### Hermes source

No direct Hermes analogue page; the Vikram surface is Settings ▸
Permissions (already shipped read/write in desktop). Listed here because the
brief asks for the exact types.

### Vikram backend

`vikram_policy::Rule` (`crates/vikram-policy/src/lib.rs:180-186`, derives
`Debug, Clone, PartialEq, Eq, Serialize, Deserialize`):

```rust
pub struct Rule {
    pub actions: Vec<ActionKind>,
    pub verb_prefix: Option<String>,
    pub resource: ResourcePattern,
    pub outcome: RuleOutcome,
}
```

There is **no `Display` impl**. The display string is
`Rule::describe(&self) -> String` (`lib.rs:241-258`):
`"<allow|deny|ask> <action,…|*> <verb_prefix|*> resource=<pattern>"` — the
exact inverse of the amendment grammar `parse_amendment` accepts
(`lib.rs:1639-1694`). Supporting types: `ActionKind`
(`crates/vikram-contracts/src/policy.rs:10-18`: `read, write, execute,
network, delegate, spend, admin` — snake_case serde; `Debug` prints e.g.
`Execute`), `RuleOutcome` (`policy.rs:79-83`: `Allow | Deny { reason } |
Ask { reason }`), `ResourcePattern` (`lib.rs:25-32`: `Any` `"*"`, `Exact`,
`Subtree` `"<p>/**"`, `Prefix` `"<p> *"`; `to_wire()` `:77-83`).

`Client` (`local.rs`): `allow_list(&self) -> Result<Vec<Rule>, String>`
(`:720-727`, `GET /link/allowlist`),
`allow(&self, session: &SessionId, amendment: &str) -> Result<(), String>`
(`:730-734`, `POST /sessions/{id}/allow` — the amendment is the
`describe()`-grammar string; runtime `allow` at `runtime.rs:4981-5009`
refuses when a layer forbids saved permissions, journals the save, notices
"already on the allow-list" on duplicates),
`unallow(&self, index: usize) -> Result<Rule, String>` (`:737-745`,
`POST /link/allowlist/remove`, returns the removed rule).

Desktop today: fully wired (`bridge.rs:71-80,308-322`; UI `app.rs:2114-2184`).
One cleanup, not a gap: `format_rule` (`app.rs:71-84`) re-derives a
Debug-based string instead of calling `Rule::describe()` — switching to
`describe()` makes the list show exactly what `allow` accepts.

### UI mapping

- **✅ Built:** list with remove-by-index, refresh, add-amendment for the
  active session.
- **Buildable UI-only:** a structured rule builder (action dropdown from
  `ActionKind`, verb-prefix text, resource text) that *composes* the
  `describe()`-grammar string client-side and sends it to `allow`. The
  runtime's `parse_amendment` lints hard (`lib.rs:1671-1687`: canonical
  spelling only, single-segment command prefixes, `resource=*` only for
  reads) — the builder must surface its refusal text, not pre-validate
  silently differently.
- **GAP:** editing a rule in place (remove + re-add only); creating a rule
  with no session context (`allow` requires a session for journaling).

## 8. Cross-cutting: what to add first

Bridge additions that are pure wiring over verified backend (no new routes):

| `DesktopCommand` (proposed) | Backend | Used by |
|---|---|---|
| `BotCreate { name, role, description }`, `BotRename`, `BotSetRole`, `BotSetSoul`, `BotDelete`, `BotChat`, `BotNewChat`, `BotControl { bot, control }` | `local.rs:748-819` | §2 |
| `RefreshSkills`, `SkillGet(name)`, `SkillCreate`, `SkillRename`, `SkillDelete`, `SkillImport`, `SkillEnable/Disable` | `local.rs:956-1017` | §3 |
| `RefreshTasks` + `CompleteTask { id, state }` (labelled "mark", never "cancel") | `local.rs:433,942` | §4 |
| `FireTrigger { name, detail }`, `ListTriggers` — **after** Client methods exist | routes exist (`server.rs:754-766`); Client methods do not | §5b |

Backend gaps to close before any UI is drawn against them (do not fake):
1. Link routes + `Client` methods for cron (or an explicit decision to ship
   host-local `vikram-daemon` access with the same-machine caveat in the UI).
2. `TriggerSink` wiring in the embedded hub (`Hub::start`) + `Client`
   trigger methods.
3. A provider-config **read** (current `base_url`/`api_key_env`/`provider`)
   and, if remote key entry is ever wanted, a secret-write route —
   `write_secret` is host-local today.
4. A real task/worker stop (`complete_task` is bookkeeping only).
5. Any gateway platform status/control surface.
6. An artifact registry (nothing exists to wire).
7. A `post_message` link route + `Client` method (§9) for true no-turn
   session import; until then import starts a turn from a transcript.

## 9. Import session ("Continue from another app")

### Hermes source

The import dialog lists sessions from other tools on the connected computer
(Claude Code / Codex), previews one, and continues it in Hermes. Desktop
route inventory: `docs/hermes-desktop-port.md` (sidebar "Import session").

### Vikram backend — the no-turn primitive exists, the hub door does not

Verified 2026-12-12:

- **In-process no-turn append EXISTS:**
  `RuntimeHandle::post_message(&self, session: &SessionId, text: String)`
  (`crates/vikram-runtime/src/runtime.rs:5221`) pushes a `Role::System` /
  `Trust::Host` message onto the live session, journals it as
  `RecordKind::Message` via `RuntimeInner::journal` (`runtime.rs:1731`), and
  emits `MessageCommitted` — its doc states "no model turn starts". This is
  exactly the history-append primitive an import needs per message.
- **It is unreachable from the desktop:** the bridge holds only a
  `vikram-link` `Client` (`src/main.rs:83`, `src/bridge.rs:spawn_bridge`).
  `post_message` has **no `Client` method and no link route** (route table
  `crates/vikram-link/src/server.rs:585-797` has no post/import route; the
  only import route is `POST /link/skills/import`). Even when the desktop
  boots its own embedded runtime, the `Runtime` handle stays private in
  `main.rs` (`BootHold._runtime`) and is never plumbed to the bridge — and
  against an already-live/remote hub there is no in-process handle at all.
- **Store side:** `vikram-store` has no `append_message` and no
  create-with-messages — `create_session_with_title` (`lib.rs:796`) inserts
  only the session row. Journal appends exist (`SqliteJournal::append` via
  `Store::journal()`, `lib.rs:777`) but are not exposed as a session-history
  API, and writing them behind a live runtime's back would desync the
  in-memory transcript anyway.
- **The only hub-reachable write paths start a turn:**
  `Client::create_session` (`local.rs:482`), `Client::submit` (`:494`) and
  `Client::submit_message` (`:502`) → `RuntimeHandle::submit_message`
  (`runtime.rs:5281`) → `spawn_turn` (`turn/mod.rs:2113`). Submitting an
  imported transcript therefore produces an agent reply to it.
- **Machine check:** this host has **no** `~/.claude/projects/` corpus and
  **no** `~/.codex/sessions/` corpus (only `skills/`, `settings.json`,
  `hooks/`, themes under `~/.claude`, and a `skills/` dir under
  `~/.codex`) — so discovery/preview against real files could not be
  exercised here; it is covered by fixture unit tests using the documented
  layouts (Claude Code `projects/<cwd>/<session>.jsonl` lines with
  `type: user|assistant|custom-title|ai-title`; Codex
  `sessions/YYYY/MM/DD/rollout-*.jsonl` lines with `response_item` /
  `event_msg` payloads).

### Implemented (desktop, 2026-12-12)

`crates/vikram-desktop/src/import_sessions.rs` +
`DesktopCommand::RefreshImports` / `PreviewExternal` / `ImportExternal` in
`bridge.rs` + the "Continue from another app" page in `app.rs`
(replacing the `Placeholder(ImportSession)` screen):

- Discovery is host-local on the bridge command thread (same precedent as
  cron/artifacts): newest 50 sessions per source by mtime, files over
  8 MiB skipped and counted in the UI note, title/preview/message-count
  derived by a bounded line parse; missing dirs yield an honest empty
  state. Note this reads the **desktop machine's** home dirs — Hermes'
  "connected computer" is, for a remote hub, a different machine's files
  (the page says "on this computer").
- Preview pane shows up to 200 messages (4,000 chars each) with muted role
  labels; tool calls/results appear as tool rows; Claude harness noise
  (`<system-reminder>` etc.) and Codex developer injections are skipped;
  Codex `event_msg` duplicates of `response_item` messages are not doubled.
- **Import button is labelled "Start new session from transcript"** because
  that is what the backend does: `create_session` + `submit` of a headed,
  capped (120k chars) transcript as the new session's first user message.
  The pane states plainly that the agent will reply. If the submit fails
  after creation, an empty titled session row remains (no transaction
  exists) and the bridge error surfaces in the status line.

**GAP (true no-turn import):** add a link route +
`Client::post_message` (new `POST /sessions/<id>/post` behind an existing
write `Action`, audited like `submit`) so a future import can append each
history message with `post_message` and no turn fires. Role fidelity note:
`post_message` stamps every appended message `System`/`Host`, so imported
user/assistant turns would need a role prefix in the text (or a
`Message`-taking variant) to stay honest in the transcript.

Excluded as before (parent doc): Hermes-specific surfaces with no Vikram
backend concept (starmap, pets, routines-as-Hermes-abstraction, library) —
not faked, not drawn.

## §8 Cactus local models

`crates/vikram-desktop/src/cactus_models.rs` exposes the Cactus engine's
own three-model catalog (`ModelKind::ALL`, `crates/vikram-cactus/src/
model.rs:19`: `whistle`, `mirage`, `needle3` — `.cact` archives, no GGUF,
no HuggingFace catalog in `vikram-cactus`) as `LocalModelInfo { id, name,
size_bytes, downloaded, path }` via `list_models()`, plus
`download_model(id)`, `models_dir()`, and `is_downloaded(id)`. Download
runs the engine's own downloader — the external `cactus download <slug>`
binary (located via `CACTUS_BIN`/`Engine::locate`), mirroring the CLI
voice setup (`crates/vikram-cli/src/voice.rs:956-962`) — blocking, for
the bridge thread to call. Weights land in `CACTUS_MODELS_DIR` or
`~/.cache/cactus/models` (`models_root`, `model.rs:94-98`), *not*
`$VIKRAM_HOME/models` (that root is the wavo GGUF hub; Cactus consumers
do not search it for `.cact`), with per-model `CACTUS_*_WEIGHTS` file
overrides honored exactly as `resolve_model` applies them. `size_bytes`
is `None` until downloaded (the crate publishes only approximate sizes
and truncated-file floors, `model.rs:10,51-56`), then the on-disk length;
truncated files report not-downloaded.

**How a downloaded model is used (verified; no chat-provider config
exists):** there is no `provider = "cactus"` / model-id config — runtime
`provider` is `"openai"`/`"anthropic"` (`crates/vikram-runtime/src/
config.rs:18-21`) and local chat presets are external servers
(`providers.rs:132-145`). Whistle is used when `$VIKRAM_HOME/voice.json`
has `"cactus_enabled": true` and `"asr_engine": "cactus"`
(`crates/vikram-voice/src/lib.rs:279-291`; CLI writes both,
`voice.rs:963-964`). Mirage is used by the runtime's `computer.look`
under the same switch (`crates/vikram-runtime/src/computer.rs:780-839`).
Needle3 has no runtime/voice consumer today — programmatic only via
`Cactus::open_router` (`crates/vikram-cactus/src/cactus.rs:153`).
**GAP:** a Hermes-style "download a local chat model and select it"
flow cannot be built on Cactus; that remains the external-server
provider presets. No UI is wired yet.
