# Hermes Desktop → Vikram GPUI: Phase 2 spec

> Parent doc: `docs/hermes-desktop-port.md` (Phase 2 = command palette, model
> picker, right-rail inspector/preview, terminal pane).
> Hermes source: `/tmp/opencode/hermes-agent/apps/desktop` (Electron + React).
> Vikram destination: `crates/vikram-desktop` (GPUI 0.3, modules today:
> `app.rs`, `bridge.rs`, `input.rs`, `theme.rs`, `main.rs`).
> Backend contract: `vikram-link` `Client` (`crates/vikram-link/src/local.rs`),
> `WireEvent`/`EventKind` stream (`crates/vikram-link/src/wire.rs`),
> `StateSnapshot` and friends (`crates/vikram-runtime/src/types.rs`).
>
> Every Vikram name below was verified in source on 2026-12-12. **GAP** means
> no Vikram backend equivalent exists today — the control must not be faked,
> stubbed with invented data, or hidden behind a dead button. Where a future
> backend shape is suggested it is labelled *proposed, does not exist*.

## Where the bridge stands today (the constraint for all four areas)

`crates/vikram-desktop/src/bridge.rs` owns the blocking `Client` on a thread.
`DesktopCommand` has exactly six variants, wired to exactly six Client calls:

| `DesktopCommand` | Client call | `local.rs` line |
|---|---|---|
| `RefreshSessions` | `sessions()` → `Vec<SessionBrief>` | 473 |
| `OpenSession(id)` | `snapshot()` → `StateSnapshot` | 406 |
| `CreateSession(title)` | `create_session(title)` then `sessions()` | 482 |
| `Submit { session, text }` | `submit(session, text)` | 494 |
| `Cancel(session)` | `cancel(session)` | 508 |
| `AnswerApproval { id, allow, persist }` | `answer_approval(id, allow, persist)` | 522 |

Everything else in the (large, verified) `Client` API — `set_model`,
`refresh_models`, `set_mode`, `compact_now`, `export_session`,
`rename_session`, `close_session`, `steer`, `pending_*`, `run_user_command`,
`bot_*`, `skill_*`, `tool_specs`, `mcp_servers`, `memory_*`, `plugin_*`,
`hive_*`, … — exists server-side (`crates/vikram-link/src/server.rs` route
table, lines 585–798) but has **no bridge variant yet**. Phase 2 work items
below therefore split into (a) pure GPUI over data already flowing
(`BridgeEvent::Wire` already forwards every `WireEvent`), (b) new
`DesktopCommand` variants calling verified Client methods, and (c) GAPs.

Also verified today: `app.rs::handle_wire` handles only `StreamStarted`,
`StreamDelta`, `StreamReset`, `MessageCommitted`, `ToolStarted`,
`ToolFinished`, `TurnFinished`, `SessionCreated/Updated`, `Status`,
`Metrics`; everything else hits `_ => {}`. The `ToolStarted`/`ToolFinished`
arms discard `resource`, `arguments`, `cwd`, `content`, `duration_ms`
(`app.rs` lines 148–176) and `bridge.rs::Row::Tool` carries only
`{ name, summary, ok }` (truncated to 200 chars in `row_for_message`).
The inspector (§3) needs those fields kept, not re-fetched.

## 1. Command palette

### Hermes source

| File | Lines | Role |
|---|---|---|
| `src/app/command-palette/index.tsx` | 1,841 | The whole palette: shell, ranking, groups, sub-pages |
| `src/app/command-palette/contrib.ts` | 79 | `palette` contribution rows + `paletteToggle` helper |
| `src/app/command-palette/settings-destinations.ts` | 181 | Settings destination rows (billing, providers, keys, gateway, usage, system, about, archived chats, …) |
| `src/app/command-palette/agent-settings-items.ts` | 47 | Per-agent settings pages as rows (portal shell only) |
| `src/app/command-palette/interface-mode-rows.ts` | 63 | "Switch to Advanced/Simple mode" row |
| `src/app/command-palette/old-name-rows.ts` | 78 | Rows for renamed destinations, found by their old name |
| `src/app/command-palette/marketplace-theme-page.tsx` | 148 | Server-driven VS Code theme marketplace page |
| `src/app/command-palette/pet-palette-page.tsx` | 200 | Server-driven pet gallery page + inline toggle |
| `src/app/command-palette/status-row.tsx` | 18 | Status row primitive |
| `src/app/command-palette/use-update-row-label.ts` | 53 | "Update Hermes" row label/version |
| `src/app/command-palette/highlight-watcher.tsx` | 31 | Reports cmdk highlight → live theme preview |
| `src/store/command-palette.ts` | — | `$commandPaletteOpen`, `$commandPalettePage`, `$commandPaletteSeed`, open/close |
| `src/app/settings/use-settings-search.ts`, `settings-search.ts` | — | Deep settings catalog (`SettingsSearchEntry`) feeding typed rows |
| `src/components/ui/command.tsx` | — | cmdk `Command` primitives (`shouldFilter={false}`, `loop`) |

### What the UI does

- **Modal overlay, instant open.** ⌘K opens a centered dialog (Radix Dialog,
  transparent overlay, no dim). The always-mounted shell keeps only the open
  store subscription; the expensive body (a dozen store subscriptions, three
  server queries, several-hundred-row builders) mounts only while open and
  remounts per open (`openCount` key), so search/sub-page state resets cleanly.
  Rows render via `useDeferredValue` so the frame + input paint before the list.
- **Own ranking, cmdk as pure keyboard machinery.** `scoreItem` implements AND
  semantics (every typed word must hit label or keywords) graded
  exact (1.0) > prefix (0.9) > whole word (0.85) > word prefix (0.8) >
  substring (0.7) > all-terms-in-label (0.6) > keyword-only (0.4).
  `rankGroups` sorts items within each group and orders groups by their best
  item; ties keep curated source order (stable sort), and group order is
  itself the priority ("where you're going, then what you can do, then what
  you can configure").
- **Rows** (`PaletteItem`): icon, label (+ optional `description` second line),
  trailing `detail` note (live state, e.g. a version or on/off), keybind combo
  hint, `active` checkmark, `keepOpen` (toggle/theme rows stay open and
  re-read their `detail()` via a `selectTick` counter), `onHighlight` (live
  preview callback), `modLabel` (label swaps while ⌘/⌃ is held to preview the
  modifier variant), `runWithEvent` (modifier-aware select), `to` (drill into
  a nested page), `action` (keybind id for the combo hint), `keywords`.
- **Base groups (empty query), in order:** *Go to* (New chat, New window,
  Settings, Connections/Capabilities, Messaging, Artifacts/Library, Cron,
  Profiles, Agents, Starmap) → *Projects* (Open folder… pinned first, then the
  project tree; plain select = scope switch, ⌘↵ = new session in project) →
  *Commands* (interface-mode row, then every `palette` contribution) →
  *Command Center* (session import, restart gateway, update Hermes, reload
  window, toggle browser) → *Appearance* (Change theme…, Change color mode…,
  Pets…, Generate pet) → *Settings* (destination rows + backup entries).
  Old-name rows lead when they match (the name the app no longer shows).
- **Typed-only groups** (only once the user types, so they don't bury nav):
  raw session-id jump (`^\d{8}_\d{6}_[a-f0-9]{6}$` pasted id) and pasted
  folder path (`/^(\/|[A-Za-z]:[/\\]).+/`); Capabilities sub-tabs (Skills /
  Toolsets / Connectors / Plugins deep links); **theme rows applied directly
  from root search** with live preview on highlight (`keepOpen`, mode flip if
  the theme can't render current light/dark); color-mode rows (Light/Dark/
  System, also previewed); *Pinned* sessions; *Sessions* (recent 200 from
  `listAllProfileSessions(200, 1, 'exclude')`, keywords = title + preview +
  git branch; live sidebar stores overlay renames/pins/removals);
  *Settings fields* (the deep catalog: subpage + setting + config entries
  from `useSettingsSearchCatalog`); agent-settings rows (portal); plugin
  entries; API-key entries; *MCP servers* (names from the Hermes config
  record via `getServers`); *Archived chats*. A worktree/branch group
  ("Start in ‹branch›") ranks below everything.
- **Nested pages** (`PalettePage`, VS Code style): `theme` (pinned
  "Install theme…", color-mode radios with preview, full theme list with
  preview-on-highlight and checkmark on active), `color-mode`, `pets`
  (server-driven), `install-theme` (marketplace, server-driven), `settings`
  (settings-scoped ⌘K: destinations always, granular fields on type).
  Back = button, Esc, or Backspace on empty input (`PAGE_PARENTS` steps up
  one level; `install-theme` → `theme`).
- **Live preview discipline:** highlighting a theme/mode row paints it
  (`previewTheme`); any other highlight, a page change, or close-start clears
  it (`clearThemePreview`). Close animates out via CSS; the body retires on
  the content's `animationend` (1s fallback timer).
- **⌘/⌃-held preview:** `useModHeld` tracks modifier state; session rows
  preview "open in new tab" (`modLabel`), ⇧⌘ opens a new window. Plain select
  of a session opens *beside* what's loaded (`openSessionFromPicker` +
  `openSessionIntentFromModifiers(…, 'stack')`); ⌘-select forces a new tab.
- **Seeded open:** opening ⌘K from Settings' search pill prefills the filter
  (`$commandPaletteSeed`); deep links can open straight onto a page
  (`$commandPalettePage`).
- **Server inputs (lazy, only while open):** `getHermesConfigRecord()` (MCP
  server names), `listAllProfileSessions` (sessions + archived, `staleTime: 0`
  so every open revalidates), settings catalog queries, `$repoWorktrees`,
  `$projectTree`, keybind `$bindings`, theme context, update state.

### Vikram GPUI destination

New `crates/vikram-desktop/src/palette.rs`: a `Palette` entity (overlay
rendered by `DesktopApp` above the chat route), own search state + highlight
index, porting `scoreItem`/`rankGroups` verbatim as pure functions (unit-tested
in-crate, mirroring `bridge.rs` tests). Keyboard via the existing
`on_key_down` pattern (`input.rs:112`): Down/Up move highlight (wrap),
Enter runs, Esc closes / steps back a page, Backspace on empty steps back.
Open with a GPUI key binding (harness `on_key_down` at window level — GPUI
0.3 has no global keymap in this codebase yet; `input.rs` is the precedent).
No cmdk, no Radix, no deferred rendering needed (GPUI rebuilds are cheap;
keep the "build rows only while open" discipline anyway).

### Row-by-row backend mapping

| Palette row (Hermes) | Vikram backend — exact call | Status |
|---|---|---|
| New chat | `DesktopCommand::CreateSession(None)` → `Client::create_session(None)` (already wired) | ✅ |
| Open session (Sessions / Pinned) | `DesktopCommand::OpenSession(id)` → `Client::snapshot()` filtered to that session (already wired); list data from `Client::sessions()` → `SessionBrief { id, title, model, kind, entity, status, messages, queued, updated_ms }` (already wired) or `Client::session_catalogue()` → `SessionSummary { id, title, model, messages, open, updated_ms }` (`local.rs:464`, needs bridge variant if catalogue wanted) | ✅ (pin/archive sections: GAP, below) |
| Go to Settings / Appearance rows | UI-only: set `DesktopApp.route = Route::Settings`. Theme/mode rows mutate `DesktopApp.theme_name` / `color_mode` exactly as `render_settings` chips do today (`app.rs` 588–715); live preview-on-highlight = render with candidate theme without committing — pure GPUI | ✅ (no backend) |
| Stop turn | `DesktopCommand::Cancel(session)` → `Client::cancel(session)` (already wired) | ✅ |
| Compact context | **new** `DesktopCommand::Compact(session)` → `Client::compact_now(session)` → `CompactionReport` (`local.rs:693`) | ✅ backend, needs bridge variant |
| Export session (json/markdown) | **new** → `Client::export_session(session, format)` (`local.rs:706`) | ✅ backend, needs bridge variant; file writing is host-local (save dialog) |
| Rename session | **new** → `Client::rename_session(session, title)` (`local.rs:615`) | ✅ backend, needs bridge variant |
| Close session | **new** → `Client::close_session(session)` (`local.rs:609`) | ✅ backend, needs bridge variant |
| Steer / pending-queue edits | **new** → `Client::steer`, `pending_update`, `pending_remove`, `pending_move`, `pending_flip` (`local.rs:602–674`) | ✅ backend, needs bridge variants (palette rows only if composer queue UI lands; otherwise skip) |
| Run user (slash) command | **new** → `Client::run_user_command(session, command)` (`local.rs:682`) | ✅ backend, needs bridge variant. **Listing** custom commands is GAP: `RuntimeHandle::custom_commands()` exists (`runtime.rs:5074`) but has no link route / Client method |
| Set permission mode | **new** → `Client::mode()` (`local.rs:535`, returns `(String, Vec<String>)`) + `Client::set_mode(session, mode)` (`local.rs:556`); live echo via `EventKind::ModeChanged` | ✅ backend, needs bridge variants |
| Set model… (jump to picker) | §2 | ✅ via §2 |
| Bots / hives rows (chat, new chat, pause/resume/stop) | **new** → `Client::bot_chat`, `bot_new_chat`, `control_bot` (`local.rs:806–819`); list from `Client::bots()` (`local.rs:423`) or `snapshot.bots` | ✅ backend, needs bridge variants (Phase 3 surfaces; palette rows can trail) |
| Skills / tools / MCP / plugins / memory rows | **new** → `skill_list` (956), `tool_specs` (1117) + `tool_enable`/`tool_disable` (1140/1145), `mcp_servers` (1093) + `toggle_mcp_visibility` (1103), `plugin_states` (1020), `memory_list_all` (1062) | ✅ backend, needs bridge variants |
| Reload config | **new** → `Client::reload_config()` (`local.rs:1186`) | ✅ backend, needs bridge variant |
| Answer approval (jump to pending) | list from `snapshot.approvals` (already loaded in `Opened`) or `Client::approvals()` (`local.rs:513`); answer via existing `AnswerApproval` | ✅ |

### GAPs in the palette (do not fake)

- **Projects / worktrees / branches / open-folder-as-project** — no project
  tree, worktree, or cwd-per-session picker in the link API. (`SessionSnapshot.cwd`
  and `snapshot.workspace_root` exist as *data*, types.rs:322/445; there is no
  project model to list or switch.)
- **Pinned sessions, archived chats** — no pin/archive fields on
  `SessionBrief`/`SessionSummary`; `close_session` sets a session aside but
  there is no archive flag or unarchive call.
- **New window / pop-out window** — single GPUI window today (`main.rs` opens
  exactly one window); no window-management backend.
- **Restart gateway, update Vikram, reload window** — no Client restart/update
  method (`reload_config` is config-only, above). Hermes' self-update and
  Electron reload have no equivalent.
- **Toggle browser** (`view.showBrowser`) — no in-app browser in GPUI (§3 GAP).
- **Command Center / session import / Starmap / Cron / Messaging / Profiles /
  Agents / Artifacts routes** — destinations in Hermes' Go-to group; Vikram
  routes for these are Phase 3/4 (per parent doc). Palette rows for them stay
  out until the routes exist — no dead rows.
- **Pet pages, theme marketplace** — Hermes-specific, no backend (parent doc
  already classifies pet/starmap as excluded-for-now).
- **Deep settings-field catalog** (`SettingsSearchEntry` subpage/setting/
  config/credential/plugin entries) — Vikram settings are Phase 3; until then
  the palette's Settings group is destinations-only (Appearance today).
- **Interface-mode (simple/advanced) row** — Hermes layout concept; Vikram has
  one shell. Skip rather than invent.
- **Keybind combo hints** — Vikram desktop has no keybind registry
  (`bindingsFor` equivalent). Palette rows show no combo hints in Phase 2;
  the few global keys (palette open, Esc) can be hard-coded labels only where
  literally true.
- **Contribution/plugin rows** (`contrib.ts` `PALETTE_AREA`, `paletteToggle`)
  — no desktop plugin ABI (parent doc: phased). The GPUI palette keeps the
  same internal `PaletteItem` shape so a future contribution seam is a
  one-function change, but no plugin rows ship in Phase 2.

## 2. Model picker

### Hermes source

| File | Lines | Role |
|---|---|---|
| `src/app/shell/model-menu-panel.tsx` | 113 | Composer model pill menu: catalog + controller + footer/header |
| `src/app/shell/model-catalog-menu.tsx` | 1,598 | The shared catalog renderer (search, provider groups, families, keyboard model) |
| `src/app/shell/use-model-menu-controller.ts` | 354 | Selection semantics: write-through to session, per-model presets, rollback |
| `src/app/shell/model-edit-submenu.tsx` | 319 | Per-row hover submenu: reasoning effort, fast/ultrafast, daybreak, context |
| `src/app/shell/model-menu-row-decorations.tsx` | 99 | Row icons/decorations by provider/model |
| `src/app/shell/model-picker/filter-controls.tsx` | 540 | Portal filter header (provider filter, favourites-only, sort) |
| `src/app/shell/model-picker/filter-state.ts` | 275 | Filter state machine |
| `src/app/shell/model-picker/use-model-picker-filters.ts` | 316 | Provider/group derivation, custom-slug providers, family select |
| `src/app/shell/model-picker/model-catalog-footer.tsx` | 49 | Add-custom-model / Edit-models footer |
| `src/app/shell/model-picker/copy.ts`, `telemetry.ts`, `portal-layer.tsx` | 389/527/182 | Copy, search telemetry, portal chrome |
| `src/components/model-picker.tsx` | 932 | Full-dialog variant (onboarding/settings surfaces) + shared chips (`UsageMultiplierChip`, `UsageBasisLine`, `PlanLimitLine`, `PlanUsageSummary`) |
| `src/lib/model-options.ts` | — | `requestModelOptions`, `modelOptionsQueryKey`, `catalogProviderMatches` |
| `@hermes/shared` `ModelOptionsResult` / `ModelOptionProvider` | — | Catalog payload: providers × `{slug,name,models,pricing,capabilities,plan_usage,unavailable_models,free_tier,total_models,warning,…}`, current model/provider |

### What the UI does

- **Data:** one gateway query (`model-options`, keyed by profile+session+
  owner) returning every provider's models with pricing, capabilities
  (reasoning levels, `fast` param support, `-fast`/`-900k` siblings,
  daybreak), plan-usage gauges, unavailable/locked models, and the current
  pick. "Refresh Models" re-requests with `refresh: true`, busting the
  backend's 1-hour provider disk cache (footer row in `model-menu-panel.tsx`,
  spinning while in flight; a subtle point in the code: the refreshed catalog
  is a *hint list* and never moves the current pick).
- **Catalog menu** (composer): search box on top (typing never loses focus;
  arrows/Enter are claimed by the menu, focus stays in the input), then
  *Favorites* section (starred models, global store, ignored by search),
  then collapsible **provider groups** (heading click toggles; provider
  status chip or persistent-usage heading; plan-limit line and usage-basis
  line under window-plan headings), then *MoA presets* (virtual `moa`
  provider, composer menu only), then *Custom model* rows (a typed slug no
  provider lists, offered per configured provider, current first, remembered
  via `addCustomModel`), then footer (*Edit Models…* visibility shortlist,
  *Add custom model…*, *Refresh Models*, and — on a draft with a manual pick
  — *Follow default model* to drop the sticky pick).
- **Rows are families:** `-fast` (and `-900k` context) siblings collapse to
  one row (`collapseModelFamilies`); the active check matches any sibling id
  (`familyModelIds` + `catalogProviderMatches`). Row content: favourite star
  (shift-click or Shift+Enter stars; star click never selects), model name
  (+ variant tag), right-hand facts (price `$in/$out` (+cached) + discount,
  free label, plan multiplier chip `3×/0.4×/<0.1×`/`Free`, reset badge,
  local-model load %, downloading rows for in-flight local downloads),
  settings chips (fast/ultrafast/daybreak/context-budget/effort) beside the
  submenu caret, check on current. Click commits + closes; hover (or
  ArrowRight at end of search text) opens the **edit submenu** without
  committing: reasoning-effort radio (only the model's declared levels;
  `none` = thinking off, owned by its toggle), Fast toggle (speed `param`
  vs `-fast` variant sibling, plus ultrafast tier), Daybreak profile switch,
  900k-context toggle. Editing a non-active row only writes its remembered
  **preset** (`provider::model` → `{effort, fast, serviceTier}`); editing the
  active row (or selecting, which restores the preset) writes through to the
  session via gateway calls with epoch-stamped rollback on failure, and a
  `deferred` answer (mid-stream pick) raises a "applies next turn" notice.
- **Keyboard model:** one flat `kbRows` list mirroring exactly what's
  rendered (favourites, un-collapsed groups respecting visibility shortlist,
  MoA, custom); highlight auto-lands on current (or first match when
  searching, or top for window-plan accounts); ↑/↓ wrap; Enter commits;
  Shift+Enter stars; the highlight *follows the row by key* when starring
  moves it between sections; list scrolls to keep the highlight visible.
- **Visibility curation:** *Edit Models* shortlist (`$visibleModels`,
  seeded from the catalog so an empty catalog never reads as "hide
  everything"), provider collapse state, favourites — all global stores, so
  composer pill, dialog picker, and kanban override agree.
- **Dialog variant** (`components/model-picker.tsx`): same catalog in a modal
  for surfaces with no session behind them. Empty query preserves the
  backend's curated order verbatim; a query ranks with the shared `fuzzyRank`
  over `modelSearchText`. Provider headings show `name`, `slug · count`, tier
  badge (plan/free-tier/pro), status chip; window plans get allowance gauges
  (`[||||      ] NN% used`), Recommended/Other split, locked models rendered
  disabled with a PRO tag, reset badges. Footer: *Add custom model…* (slug
  entry mode — typed id offered even while catalog rows match), *Add
  provider* (opens the full onboarding flow — OAuth/API-key/device-code —
  not a picker-local form), *Cancel*.

### Vikram backend reality (verified)

Vikram has **one configured endpoint**, not a provider catalog:

- **List models:** there is **no synchronous Client method returning models**.
  `Client::refresh_models()` (`local.rs:1180`, `POST /link/models/refresh`,
  202) asks the runtime to fetch the endpoint's own `/models` listing
  (`RuntimeHandle::refresh_models`, `runtime.rs:5301`, via
  `openai::list_models`); the answer arrives **asynchronously** as
  `RuntimeEvent::ModelsListed { models: Vec<String>, error: Option<String> }`
  (types.rs:678) → wire `EventKind::ModelsListed { models, error }`
  (wire.rs:313). The list is a flat `Vec<String>` of model ids from the single
  configured endpoint — no provider grouping, pricing, capabilities,
  reasoning levels, fast variants, quotas, or lock states.
- **Current model:** `SessionSnapshot.model: Option<String>` (types.rs:323,
  via `Client::snapshot()`), `SessionBrief.model` (local.rs:313),
  `SessionSummary.model` (types.rs:365), and `Metrics.model`/`Metrics.provider`
  (types.rs:48–49, via `Client::metrics()` or `EventKind::Metrics`).
- **Select model:** `Client::set_model(session, model)` (`local.rs:1170`,
  `POST /sessions/{id}/model`) → `RuntimeHandle::set_model` (`runtime.rs:5162`).
  Verified behaviour: trims, rejects empty, then moves **the runtime-wide
  model, the session row, `$VIKRAM_HOME/config.json`, and the journal
  together** — i.e. a pick is persisted as the configured default, not a
  per-session-only override with a separate draft pin. There is no provider
  parameter: the provider is whatever the endpoint config says
  (`Client::set_provider(base_url, api_key_env, provider)`, `local.rs:1151`,
  is a Phase-3 settings call, not a picker call).
- **Thinking/effort:** no Client method and no runtime field for reasoning
  effort. The only related facts are `Metrics.thinking: bool` (types.rs:80)
  and `Metrics.context_window/context_used` for a context readout.
- **Refresh failure** arrives as `ModelsListed { models: [], error: Some(..) }`
  — the error string is the runtime's own sentence (e.g. "no endpoint is
  configured", "no key found: `$…` is empty"), never an empty list pretending
  to be an answer.

### Vikram GPUI destination

New `crates/vikram-desktop/src/model_menu.rs`, rendered as a popover anchored
to a model pill/button in the chat header (Phase 1 chat header today shows
session title + Settings button, `app.rs:440–470`; the pill joins it):

- **Open:** send refresh (below), show current model immediately from the
  latest `Opened` snapshot (`SessionSnapshot.model`, with `Metrics.model`
  fallback), show skeleton/empty rows until `ModelsListed` lands.
  `DesktopApp` must learn `EventKind::ModelsListed` — currently `_ => {}`.
- **Refresh button** (footer, Hermes parity): `DesktopCommand::RefreshModels`
  → `Client::refresh_models()`; spinner until the next `ModelsListed`
  (success replaces the list; `error: Some` shows the runtime's error text
  and keeps the previous list). This is the exact analogue of Hermes'
  refresh-with-cache-bust, minus the cache: Vikram re-fetches live every time.
- **List:** flat searchable (`fuzzyRank`-equivalent local filter; empty query
  = endpoint order verbatim), checkmark on `SessionSnapshot.model`, click or
  Enter → `DesktopCommand::SetModel { session, model }` →
  `Client::set_model(session, model)`; on success the bridge re-reads
  `snapshot()` (`Opened`) so the pill repaints from the runtime's own row —
  never from optimistic local state alone. Requires an active session;
  with none, the menu shows the current `Metrics.model` read-only and says a
  chat must be open to switch (Vikram has no draft sessions to pin a pick on).
- **Custom slug:** a typed id with no match gets one row, "Use ‹slug›", which
  calls the same `set_model` (runtime accepts any non-empty string). No
  remembered-custom-models store in Phase 2 (Hermes' `addCustomModel` list is
  a nicety; the slug simply retypes).
- **Bridge additions:** `SetModel`, `RefreshModels` variants; a
  `BridgeEvent::ModelsListed { models, error }` (or handle inside
  `BridgeEvent::Wire` in `app.rs` — either way the state lands in
  `DesktopApp`, e.g. `models: Vec<String>`, `models_error: Option<String>`,
  `models_loading: bool`).

### GAPs in the model picker (do not fake)

- **Provider grouping / multi-provider catalog / provider switching per row**
  — one endpoint; `set_provider` is settings-screen material (Phase 3).
- **Pricing, discounts, free labels, plan gauges/multipliers, reset badges,
  usage-basis lines, Recommended split, locked/pro models** — no such fields
  exist anywhere in Vikram types. `Metrics` carries token/context numbers
  only; quota/plan concepts are absent.
- **Reasoning-effort submenu, thinking toggle, fast/ultrafast, daybreak,
  900k-context** — no backend fields or Client calls. (`Metrics.thinking` is
  a read-only derived bool; it cannot be set from the picker.)
- **Per-model presets** (`presetFor`/`applyPreset` machinery) — nothing to
  preset. Selection has exactly one dimension: the model string.
- **Favourites, Edit-Models visibility shortlist, provider collapse,
  MoA presets, local-model downloads/loading rows** — all Hermes catalog
  concepts with no Vikram data. A star button would have nothing to write to.
- **Draft follow-default** ("drop the sticky pick so new chats follow
  Settings") — Vikram has no draft/manual-source distinction; `set_model`
  writes the persisted config directly. The footer row does not exist.
- **Add provider / onboarding handoff** — Phase 3 settings work.

## 3. Right-rail inspector / preview

### Hermes source

| File | Lines | Role |
|---|---|---|
| `src/app/chat/right-rail/index.ts` | 1 | Exports `PreviewTilePane` |
| `src/app/chat/right-rail/preview.tsx` | 62 | Pane adapter: tab → `PreviewPane` (+ reload counter, restart handler) |
| `src/app/chat/right-rail/preview-pane.tsx` | 1,647 | The host: webview/iframe/file/artifact bodies, browser bar, console split, annotate, devtools, load errors, pop-out |
| `src/app/chat/right-rail/preview-file.tsx` | 1,440 | `LocalFilePreview`: text/markdown/source/diff/image/PDF + inline edit |
| `src/app/chat/right-rail/preview-artifact.tsx` | 271 | Artifact registry preview (versions, rendered/source) |
| `src/app/chat/right-rail/preview-browser-bar.tsx` | 618 | Back/forward/reload/address/pop-out/console/devtools/annotate controls |
| `src/app/chat/right-rail/preview-console.tsx` | 320 | Preview page console panel (select/copy/send-to-composer/clear) |
| `src/app/chat/right-rail/preview-console-state.ts` / `preview-console-store.ts` | 153 / 33 | Per-tab console log store |
| `src/app/chat/right-rail/preview-act.ts` | 891 | Agent actuation of the preview (click/type/navigate via guest JS) |
| `src/app/chat/right-rail/preview-drive.ts`, `preview-drive-channels.ts` | 187 / 204 | Drive channel plumbing (guest ↔ renderer) |
| `src/app/chat/right-rail/preview-reader.ts` | 199 | `read_preview` tool: rendered page title + visible text |
| `src/app/chat/right-rail/preview-nav.ts`, `preview-input.ts`, `preview-tour.ts`, `preview-nudge.ts`, `preview-mind.ts` | 60/69/69/40/31 | Nav registration, synthetic input, guided tour, workspace nudge, reasoning pulse |
| `src/app/chat/right-rail/preview-vault.ts`, `preview-vault-picker.tsx` | 203 / 428 | Saved-login vault per profile partition |
| `src/app/chat/right-rail/preview-annotate-host.ts`, `preview-annotate-card.tsx` | 217 / 119 | Annotate overlay host in guest + draft card |
| `src/app/chat/right-rail/preview-popout-bridge.ts` | 386 | Pop-out browser window handoff |
| `src/app/chat/right-rail/preview-file-watch.ts` | 310 | File watch → auto-reload / data-URL resolution |
| `src/app/chat/right-rail/preview-active-tab.ts` | 76 | Active-tab derivation |
| `src/app/chat/right-rail/real-profile-consent-dialog.tsx` | 210 | Consent before using a real signed-in profile |
| `src/store/preview.ts` | ~1,700 | `$previewTabs`, `PreviewTarget`/`PreviewTab`, `openPreview` (single entry point), persistence, `toggleBrowserTab` |
| `src/store/layout.ts:85` | — | `RightRailTabId = artifact:${string} \| file:${string} \| url:${string}` |
| `src/app/chat/preview-tile.tsx` | — | Mirrors `$previewTabs` into the pane-shell layout tree (zone strip owns tabs/drag/split/⌘W) |

Naming honesty: Hermes' right rail has **preview tabs** (file / url /
artifact), a files tree, a review pane, and the terminal (§4) — there is no
file literally named an inspector in `right-rail/`. The parent doc's
"right-rail tool inspector fed by `ToolStarted/Finished` events" (Phase 1
row notes) is the Vikram-side name for the Phase 2 destination: a **tool /
activity inspector tab** in the rail, fed by Vikram's own event types. In
Hermes, tool detail lives in transcript tool cards, and preview tabs open
from tool results/files via the one `openPreview` door — the spec below
keeps that door (one tab model) and splits the body by what Vikram can
actually feed.

### What the UI does

- **One tab list, one way in.** Everything in the rail is a `PreviewTarget`
  in `$previewTabs`: `{ kind: 'artifact'|'file'|'url', label, source, url,
  path?, previewKind?: 'binary'|'html'|'image'|'pdf'|'text'|…, language?,
  mimeType?, byteSize?, binary?, large?, dataUrl?, transient?, renderMode? }`.
  `openPreview` is the only entry point — tool result, file-tree click, and
  artifact card all travel the same road. Tabs belong to the opening session
  (session switch swaps the visible set; pinned tabs render in every
  session), persist across restarts (artifacts and transient targets never
  persist), and cap at 10. The zone strip (in `preview-tile.tsx`) owns label,
  close, pin, drag/split, ⌘W; the pane body is only the content.
- **URL body** (`preview-pane.tsx`): Electron `<webview>` (`contextIsolation`
  on, node off, sandbox on, per-profile cookie partition) or iframe fallback
  when web-hosted. Browser bar on top; resizable console split at the bottom;
  DevTools toggle; back/forward history synced from the guest; load-error
  screen with the failing URL, code, Retry, and "Ask Hermes to restart the
  server" (45s lifecycle, progress into the console); remote-gateway
  loopback detection ("that address is on another computer"); module-MIME
  error detection; print stubbed out (native print panel crash guard);
  guest context menu (spellcheck, edit verbs, inspect element); Esc =
  history-back when the pane holds focus and isn't editing; mouse buttons
  3/4 = back/forward. The tab label follows the live page title without
  retargeting the tab.
- **Annotate mode:** floating pill over the page ("Commenting · Stop ·
  Add comments (n)"); pick element/area → draft card with note + cropped
  screenshot → pinned stack; Add flushes pins as text + images into the
  composer (or hands off across windows). Pins clear on navigation/session
  switch.
- **Agent drive:** the agent can actuate the preview (`preview-act.ts`:
  navigate/click/type/read) and read the rendered page (`preview-reader.ts`
  registers a `read_preview` reader: `document.body.innerText` + title/url).
  This is a tool-facing contract, not just UI.
- **Console panel** (`preview-console.tsx`): page `console-message` entries
  (level 0–3 log/info/warn/error, source + line) appended during load and
  after; drag-resize (double-click resets), stick-to-bottom unless scrolled
  up, per-entry select, copy entry/all/selected as `[level] message (source:line)`,
  send selected (or all) into the composer as a fenced block, clear.
  Rendering is frame-batched so a chatty page can't re-render per message.
- **File body** (`preview-file.tsx`, `LocalFilePreview`): reads via the
  desktop fs bridge (512KB text cap; binary/large files block behind
  "Preview anyway"); modes — *rendered* markdown (Streamdown + KaTeX math,
  heading-anchor links, file links that retarget the preview), *source*
  (Shiki-highlighted, windowed in 200-line chunks), *diff*
  (working-tree-vs-HEAD unified diff fetched best-effort; clean file = no
  diff mode), image (data URL), PDF (blob-URL iframe); auto/manual mode
  defaults to diff → rendered-md → source. **Inline edit:** bare `e` or the
  Edit button opens a code editor over the same layout; dirty state publishes
  a modified dot to the tab strip; save is coordinated (rename-aware,
  conflict banner if the file changed on disk mid-edit, overwrite/discard
  actions); the watcher pauses while editing and surfaces conflicts instead
  of clobbering. Missing file = explicit tombstone state + tab pruned from
  future restores.
- **Artifact body** (`preview-artifact.tsx`): content lives in a memory-only
  registry keyed by id; versions append as the model iterates; rendered mode
  = sandboxed iframe (`allow-scripts`, opaque origin) for HTML, DOMPurify
  SVG for images; source mode reuses the file source view; header actions =
  version stepper (‹ n/N ›, Latest), copy content, download (kind-derived
  filename/MIME), open HTML in OS browser (via temp file through the bridge).
- **Browser bar** (`preview-browser-bar.tsx`): back/forward/reload, address
  field (`normalizePreviewAddress`: bare host → `http` for loopback, `https`
  otherwise; `data:`/`javascript:` refused in the address bar), pop-out/
  pop-in, open-external fallback, console + DevTools + annotate toggles
  beside the address (they act on *this* page), vault (saved-login) button,
  close for the full-width browser body.
- **Vault + consent:** per-profile cookie partitions so sign-ins never leak
  across profiles; using a real (non-sandboxed) profile requires an explicit
  consent dialog.

### Vikram backend reality (verified)

The inspector half is richly fed; the preview half mostly is not.

**Inspector data — all present today:**

- `Client::snapshot()` → `StateSnapshot` (types.rs:431): `status`, `metrics`,
  `sessions`, `bots`, `rosters`, `tasks`, `workers`, `approvals`, `skills`,
  `workspace_root`, `mode`. (`Client::bots/tasks/metrics/status/workspace_root`
  slim reads also exist, local.rs:413–460.)
- Wire events (`EventKind`, wire.rs:172) already carry the inspector's raw
  material, including fields Phase 1 discards: `ToolStarted { call, name,
  summary, resource, arguments, cwd }`, `ToolFinished { …, ok, content,
  duration_ms }`, `Activity { activity }` (`ActivityEvent`: id, kind
  (11 `ActivityKind`s), bot, parent_agent, session, turn, call, summary,
  resource, content, detail, exit_code, ok, duration_ms, metadata, seq —
  types.rs:486), `PlanUpdated { session, plan: PlanView { steps[{title,
  status}] } }` (types.rs:508), `ContextMetered { session, meter:
  ContextMeter { window, usable, used, measured, limits_assumed,
  output_reserve, overhead, parts[{label,tokens}] } }` (types.rs:112),
  `ContextCompacted`, `ContextPruned`, `Metrics` (model/provider,
  context_used/window, compactions, tokens_per_sec, background_tasks,
  mcp_connected/configured, plugins_loaded/installed, bots_active,
  skills_discovered/loaded, thinking), `ModeChanged`, `ApprovalRequested`
  (`ApprovalRow` incl. `preview: Option<ApprovalPreview>` =
  `Diff{path,before,after}` | `Command{program,args,cwd}` | `Body{title,
  text}` — types.rs:376), `TaskChanged`, `BotChanged`, `McpChanged`,
  `PluginsChanged`, `SkillsChanged`, `Notice`, `Error`.
- `SessionSnapshot` (types.rs:319) per session: `cwd`, `model`, `turn`
  (`TurnState`), `outcome` (`TurnOutcome`), `tokens`, `queued`, `queue`,
  `steer_text`, `turn_times` — the per-session header facts.
- Actions: approval answer already wired (`answer_approval`); every other
  action the inspector might offer (tool enable/disable, bot control) maps
  to verified Client methods listed in §1.

**Preview data — mostly absent from the link API:**

- There is **no Client file-read/file-write/git method** (verified against
  the full `pub fn` inventory of `local.rs` and the server route table).
  Hermes reads files through Electron main / gateway REST; Vikram's desktop
  process is local-first (it discovers a hub or boots its own runtime,
  `main.rs:22–44`), so reading workspace files **host-locally** is the honest
  Phase 2 equivalent of Hermes' main-process fs — resolve paths under
  `snapshot.workspace_root` / `SessionSnapshot.cwd` (containment check is
  the host's job; `vikram_runtime::config::resolve_within` is the runtime's
  own precedent, `pty.rs:116`). Writes/edits host-locally would bypass the
  runtime's policy/sandbox/approval machinery entirely — that is **not**
  equivalent, hence edit mode is a GAP below, not a host `std::fs::write`.
- There is **no webview in GPUI 0.3** and no Vikram URL-preview/reader/drive
  backend: no `read_preview` reader, no guest console stream, no cookie
  partitions, no annotate overlay host. `vikram_runtime` has a `browser`
  tool module (CDP-driven agent browser, `tools/browser.rs`) but it is an
  agent tool with results in the transcript — it is not an embeddable
  preview surface and exposes no link route.
- There is **no artifact registry** in runtime types or the link API
  (nearest neighbours: `WorkerSnapshot.artifact: Option<String>` path,
  types.rs:426, and `ActivityEvent.content`). Hermes' versioned, registry-
  backed artifacts have no counterpart to read from.

### Vikram GPUI destination

New `crates/vikram-desktop/src/right_rail.rs`. Layout: a right column beside
the chat route (`app.rs::render_chat` becomes sidebar | chat | rail), with a
tab strip mirroring Hermes' one-list model but Vikram-filled:

Tabs in Phase 2: **Inspector** (default), **Preview** (file body), plus the
§4 terminal tab(s) sharing the strip's toggling. `DesktopApp` gains
`rail_open: bool`, `rail_tab: RailTab`, `preview_target: Option<PreviewTarget>`
(an owned local enum: `File { path, label }` only in Phase 2 — the `url` and
`artifact` variants exist in Hermes but have no body to render, §GAP).
Toggle via a header button + palette row (§1) + `toggleBrowserTab`-equivalent
key once a keybind layer exists. Phase 1's transcript tool rows gain a click
that opens the Inspector on that tool call (the Hermes tool-result →
`openPreview` reflex, Vikram-filled).

**Inspector tab sections** (all pure display over verified data; state kept
in `DesktopApp` from `Opened` snapshots + `BridgeEvent::Wire`, refreshed by
the existing `OpenSession` → `snapshot()` round-trip on `TurnFinished`):

1. **Turn header:** session `model`, `turn` state, last `outcome`
   (`TurnOutcome::note()` explains non-completed verdicts — use it verbatim),
   `tokens`, turn time from `turn_times`.
2. **Plan:** latest `PlanUpdated` steps with `pending/in_progress/done`
   status; `PlanView::current()` headline.
3. **Tools (this session):** every `ToolStarted`/`ToolFinished` pair by
   `call` id — name, summary, `resource`, `arguments` (pretty-printed JSON),
   `cwd`, `duration_ms`, ok/fail, and `content` rendered through the §4a
   read-only output box. Live `Activity` events append as rows (kind label
   via `ActivityKind::label()`).
4. **Context meter:** latest `ContextMetered` — used/window/usable, parts
   list with per-part tokens, `measured`/`limits_assumed` honesty flags;
   `Metrics.context_ratio()` bar. Compaction/prune notices as a small log.
5. **Approvals:** pending `ApprovalPrompt`s for the session (already loaded);
   `preview` rendered by variant (Diff = before/after blocks, Command =
  program+args+cwd, Body = title+text); Allow/Deny via the existing
   `AnswerApproval` command (persist=true variant available for
   "allow always" → `Client::allow` follow-up is a bridge addition).
6. **Background:** `snapshot.tasks` (name, state, started), `snapshot.workers`
   (status, objective, attempts, notes_waiting), `snapshot.bots` filtered to
   the session's bot, `snapshot.skills` count. Updates arrive via
   `TaskChanged`/`BotChanged`/`Activity` wire events; the strip also
   re-reads on each `Opened`.

**Preview tab (file body, read-only):**

- Opened from: a tool row/inspector resource path (fs tools' `resource`
  field), a palette "Open file…" row taking a workspace-relative path, or a
  future file tree (out of Phase 2 scope). Path resolves strictly inside
  `workspace_root` (host-side `resolve_within` equivalent); outside → the
  Hermes-style unavailable empty state with the reason, no read attempted.
- Read on a **bridge-side host thread** (never GPUI thread): `std::fs::read`
  with the same-shape guards as Hermes — 512KB text cap, binary sniffing,
  "Preview anyway" state, missing-file tombstone state. New bridge command
  `ReadWorkspaceFile { token, path }` → `BridgeEvent::FileRead { token, … }`
  (token = monotonic u64 so a slow read of a superseded tab can't repaint).
  This is a *host* operation in the Hermes-main-process sense; it must be
  labelled as such in code, not routed through `Client` (there is no call).
- Body: monospace source (line-numbered, no syntax highlighting in Phase 2 —
  GPUI has no Shiki equivalent in-tree; plain themed text is honest), scroll;
  markdown files render as **plain text source** in Phase 2 too (rendered
  markdown is a later item; showing source is not a fake render).
  Image files: GPUI can decode common image formats — defer unless trivial;
  PDF: no renderer → the unavailable state with size, exactly like Hermes'
  no-inline-preview state.

### GAPs in the right rail (do not fake)

- **URL preview body** (webview/iframe, browser bar navigation, history,
  pop-out, print guard, guest context menu, external-link admission) — no
  GPUI webview, no backend. The address bar must not be drawn as decoration.
  A legitimate Phase 2 substitute is *no substitute*: files opened from tools
  that are URLs show the inspector's resource line only.
- **Agent drive / page reader** (`preview-act.ts`, `preview-drive*`,
  `preview-reader.ts`) — no guest to drive or read; the agent browser tool
  already surfaces in the transcript, which is where it stays.
- **Annotate mode** (pins, crops, composer flush) — needs a guest page;
  nothing to annotate host-side in Phase 2.
- **Preview console panel** — its log source is the guest page's
  `console-message` stream, which doesn't exist. (The inspector's notice/
  activity log in §3 is the Vikram-native analogue and is *not* labelled a
  page console.)
- **Artifact preview** (registry, versions, sandboxed render, download,
  open-in-browser) — no registry. Tool-result code/HTML stays in the
  transcript/inspector as text + §4a output box.
- **File diff mode** — no Client/host git-diff call wired; host-shelling
  `git diff` from the desktop would duplicate `tools/git.rs` policy. Deferred
  until a backend call exists.
- **File inline edit/save/conflict flow** (`preview-file.tsx` editor half) —
  host-local writes would bypass Vikram policy/approvals; no Client fs-write
  method exists. Read-only preview only in Phase 2.
- **File auto-reload watch** — no watch backend; a manual reload button
  re-reads (host thread) instead. (Hermes reloads only loopback-URL previews
  on file edit; the Vikram analogue is a plain re-read.)
- **Server restart lifecycle, vault/password partitions, real-profile
  consent, pop-out window bridge** — all presuppose the embedded browser;
  out with it.
- **Multi-tab strip w/ drag-split/pin/persistence** — Phase 2 ships one
  preview target + inspector/terminal tabs with simple switching; Hermes'
  pane-tree strip is a later layout project (parent doc already phases
  layout-tree work implicitly via contrib panes).

## 4. Terminal

Split this the way Hermes' own code splits it: a **65-line read-only output
box** (`terminal-output.tsx`, the file named in the brief) and the **real
interactive pane** (`src/app/right-sidebar/terminal/`, ~35 files). They have
opposite backend stories in Vikram.

### 4a. Read-only output box — `src/components/chat/terminal-output.tsx`

**Hermes source:** `src/components/chat/terminal-output.tsx`, 65 lines, the
only file. (Verified: it has **no callers in current `src/`** — grep finds
only its own definition. It is the shared primitive spec'd for "any surface
(status rows, tool calls, inspectors) can drop in a stdout/stderr box";
Phase 2 implements the primitive Vikram-side and wires its real consumers.)

**What it does:** props `{ text: string, className? }`. Monospace,
non-wrapping (`white-space: pre`, `w-max` — long lines scroll horizontally),
`max-h-16` with vertical scroll, muted small type (0.5625rem/0.85rem),
selectable (`data-selectable-text`). Jump-to-bottom on mount only (first
`ResizeObserver` delivery, layout-clean, avoiding a per-instance reflow),
then tail-on-growth **only when already within 24px of the bottom**
(`NEAR_BOTTOM_PX`) so scrolling up to read isn't interrupted.

**Vikram backend — exact text sources (verified):**

| Consumer | Source of `text` |
|---|---|
| Tool row / inspector tool detail | `EventKind::ToolFinished.content` (full tool output, wire.rs:232) — Phase 1 bridge truncates/discards it; Phase 2 keeps it whole in the inspector row (transcript row keeps the truncated summary) |
| Committed tool result in transcript | `Message` `Block::ToolResult { content, ok }` via `EventKind::MessageCommitted` (bridge `row_for_message`, keep untruncated copy for expanded state) |
| Shell/activity rows | `ActivityEvent.content` / `.detail` (types.rs:496–497) via `EventKind::Activity` |
| Approval command preview | `ApprovalPreview::Command` already structured (§3) — no box needed |

**GPUI destination:** `crates/vikram-desktop/src/terminal_output.rs` —
`TerminalOutput` entity/view: monospace (theme foreground at muted opacity),
no wrap, horizontal+vertical scroll (GPUI `overflow_x_scroll`/`overflow_y_scroll`
divs), height cap matching Hermes' `max-h-16` at GPUI scale, mount-jump and
24px-stick tail logic ported as scroll-offset state. Used by: transcript tool
rows (expand toggle), inspector tool detail (§3), approval command preview.
No backend beyond the events already flowing. **Buildable now, no GAP.**

### 4b. Interactive terminal pane — `src/app/right-sidebar/terminal/`

**Hermes source (the real pane):**

| File | Lines | Role |
|---|---|---|
| `src/app/right-sidebar/terminal/chrome.tsx` | 29 | `TerminalPaneChrome`: body slot + tab rail (portal = horizontal top rail, classic = vertical side rail) |
| `src/app/right-sidebar/terminal/persistent.tsx` | 376 | Persistent overlay host; every tab stays mounted, slot is chased by layout |
| `src/app/right-sidebar/terminal/instance.tsx` | 140 | `TerminalInstance` (interactive PTY) + `AgentTerminalInstance` (read-only agent-process mirror) |
| `src/app/right-sidebar/terminal/use-terminal-session.ts` | 870 | xterm setup (Fit/Serialize/Unicode11/WebGL addons), PTY session lifecycle, selection→chat, clipboard, links, drop, cwd tracking, revive replay, font/theme |
| `src/app/right-sidebar/terminal/terminals.ts` | 676 | `$terminals` store, `TerminalEntry`, persistence (localStorage v1, 48K revive cap), WebGL atlas fan-out |
| `src/app/right-sidebar/terminal/rail.tsx` | 211 | Tab rail: numbered tabs, agent/terminal glyph, host badge, close/others/all context menu, hide |
| `src/app/right-sidebar/terminal/rail-new-terminal.tsx` | 120 | "+ New terminal" button |
| `src/app/right-sidebar/terminal/use-agent-terminal.ts` / `agent-terminal-stream.ts` | 299 / 235 | Read-only mirror of an agent background process (`terminal(background=true)`), keyed by `procId` |
| `src/app/right-sidebar/terminal/buffer.ts` | 80 | Terminal reader registry (`read_terminal` tool reads the xterm buffer) |
| `src/app/right-sidebar/terminal/terminal-gateway.ts` / `remote-terminal-api.ts` / `terminal-api-stage.ts` | 104 / 136 / 54 | Local (Electron IPC) vs remote-gateway PTY routing |
| `src/app/right-sidebar/terminal/reveal-focus.ts` | 89 | `toggleTerminalPane` (keybind `view.showTerminal`, statusbar item) |
| `src/app/right-sidebar/terminal/run-in-terminal.ts`, `workspace.tsx`, `cwd-tracking.ts`, `clipboard.ts`, `links.ts`, `selection.ts`, `terminal-font.ts`, `terminal-input-bindings.ts`, `terminal-drop.ts`, `snapshot-persister.ts`, `revive-buffer`/`revive-history`/`revive-snapshot`, `pty-output.ts`, `active-resize.ts` | ~1,800 combined | Command injection, cwd resolution (project root → session cwd), OSC-7 cwd probe, copy/paste paths, web-link handling, selection labelling (⌘L add-to-chat), font scaling, key bindings, drag-drop paths, scrollback snapshot persistence/replay, PTY line options, height-fit |
| `electron/terminal-ipc.ts`, `electron/terminal-output-gate.ts` | — | Main-process `node-pty` spawn (`TERM=xterm-256color`, shell env), output gating/flush |
| `src/app/contrib/terminal-host.tsx`, `src/app/contrib/workspace-frame.tsx` | — | Persistent host as a shell *surface* inside the workspace frame (z-4 layer) |
| `package.json` | — | `@xterm/xterm 6.0.0`, addons fit/serialize/unicode11/web-links/webgl |

**What it does:**

- **Tabs of two kinds.** `TerminalEntry { id, title, auto, cwd, restoreCwd?,
  reviveBuffer?, persistent?, kind: 'user'|'agent', procId?, connectionId?,
  profile?, gatewayRemoved? }`. *User* tabs are interactive PTYs, each its
  own shell; *agent* tabs are **read-only mirrors** of an agent background
  process's output stream, with an "Open interactive terminal" button.
  Every open tab stays mounted (hidden tabs keep size via visibility, not
  `display:none`); switching sessions never moves/recreates a terminal — at
  most it re-selects the tab already at that session's cwd.
- **Session lifecycle:** spawn at creation-time cwd (project root if opened
  in one, else backend default; or its `restoreCwd` from last session),
  starter spinner until first output, shell name reported back to label
  auto-titled tabs, cwd tracked live via OSC-7/PTY probe so reopen lands
  where you `cd`'d. Scrollback serialized (cap 48,000 chars) and replayed on
  relaunch — processes are *not* revived, a fresh shell starts under the
  restored buffer. On a remote gateway the PTY runs on that host (per-tab
  `connectionId` + host badge; a removed gateway's tab never reconnects).
- **Rendering:** xterm.js with WebGL renderer (shared glyph atlas across
  tabs — theme/font changes fan out a two-phase clear+refresh),
  Unicode-11 width handling, fit-to-host on activation/resize, skin-derived
  ANSI palette + surface colour, power-resume atlas rebuild.
- **Interaction:** full keyboard to the PTY (the pane owns chords like ⌘W
  via `[data-terminal]`/`[data-interactive-terminal]` focus markers),
  selection → floating "Add to chat ⌘L" (labelled by shell command context,
  or by previewed-file name when the selection is in the file pane),
  clipboard mirror, clickable web links, drag-and-drop paths inserted as
  text, font-size control, drop/current-directory tracking. `run-in-terminal`
  injects a command (used by "run in terminal" actions elsewhere).
- **Rail:** numbered tabs (`1. title`), agent-vs-terminal glyph, host badge
  (corner dot on the vertical rail, `· host` text on portal pills), click
  selects, ⌘-click / middle-click closes, context menu
  (Close / Close others / Close all / Hide pane), `+` new terminal, hide
  button; always shown when ≥1 terminal exists; closing the last hides the
  pane (reopen re-creates). Toggle: `view.showTerminal` keybind + statusbar.

### Vikram backend reality (verified) — the pane is BLOCKED, the engine exists

- **A PTY engine exists, agent-facing only.** `vikram_runtime::pty`
  (`crates/vikram-runtime/src/pty.rs`) keeps persistent PTY sessions in a
  process-global registry: `open` / `open_named` / `open_sandboxed`
  (lines 101–230), `write(id, input, owner)` (365), `read(id, drain, owner)`
  (383, 256KB rolling buffer), `resize` (399), `close` (419, kills the
  process group), `list(owner)` (446), `count`, `is_open_for`. Hard rules:
  max **8** live sessions, **owner-scoped** (a terminal opened by session A
  is *unknown* — not forbidden — to session B and to ownerless callers),
  cwd contained to the workspace, sandbox-wrapped where enforced. These are
  **tool-call functions for the agent**; output reaches a human only as tool
  results in the transcript.
- **No link exposure whatsoever.** Verified against the full server route
  table (`server.rs:585–798`) and the full `Client` inventory
  (`local.rs`): there is **no terminal route, no Client method, and no
  `WireEvent` variant** for PTY/list/write/read/resize/close/open. Nothing
  streams PTY bytes to a surface today.
- **`tools/terminal.rs` is a different thing** — docker/ssh *exec* tool
  (`vikram-terminals` `TerminalBackend`), one-shot commands on remote
  targets. It is not a pane backend and must not be cited as one.
- **Owner semantics clash:** a *user* pane terminal would be ownerless (or
  desktop-owned), which the current registry treats as invisible to every
  session-owned caller and vice-versa. Wiring a user pane therefore needs a
  deliberate ownership decision in the backend (e.g. a dedicated
  desktop owner key), not just routes.

**Proposed backend contract (does not exist — do not build UI against it
until it lands):** link routes mirroring the registry, e.g.
`POST /link/terminals` (open → id), `GET /link/terminals` (list for owner),
`POST /link/terminals/{id}/write`, `GET /link/terminals/{id}/read?drain=…`,
`POST /link/terminals/{id}/resize`, `DELETE`-equivalent close, plus a wire
variant or a WS side-channel for live output chunks (polling `read` is the
wrong shape for an interactive pane). GPUI-side, a real xterm equivalent
(cell grid + ANSI parser + scrollback) is itself a substantial component —
GPUI 0.3 ships no terminal widget in this tree (`input.rs` is a line editor,
not a VT emulator).

### Vikram GPUI destination (Phase 2 scope)

- **§4a output box: build now** (above) — this is also the correct Phase 2
  body for the agent-mirror idea: agent shell output *already* arrives as
  `ToolFinished.content` / `Activity.content`, rendered read-only. No PTY
  needed, no fake mirror claim: label it as tool output, which is what it is.
- **Interactive pane: GAP in Phase 2.** No pane chrome, no fake shell, no
  echo-box pretending to be a PTY. The rail/tabs design above is recorded so
  the backend contract (§4b proposed) and a future VT widget have a target;
  the statusbar/palette must not offer "Open terminal" until both exist.
  If a toggle affordance is wanted for layout parity, it is a documented
  disabled state with the reason ("no terminal backend yet") — Hermes'
  own rule, and ours: no dead buttons.

## 5. Cross-cutting bridge changes Phase 2 needs

All small, all on the existing two threads (`bridge.rs` command thread +
event forwarder). No new threads except the host file-read (can ride the
command thread).

| Addition | Backing call (verified) | Used by |
|---|---|---|
| `DesktopCommand::SetModel { session, model }` | `Client::set_model` (local.rs:1170) | §2 |
| `DesktopCommand::RefreshModels` | `Client::refresh_models` (1180) | §2 |
| `DesktopCommand::SetMode { session, mode }` + `Mode` read | `Client::set_mode` (556) / `Client::mode` (535) | §1 |
| `DesktopCommand::Compact(session)` → report event | `Client::compact_now` (693) | §1 |
| `DesktopCommand::Export { session, format }` → text event | `Client::export_session` (706) | §1 (host saves file) |
| `DesktopCommand::RenameSession { session, title }`, `CloseSession(session)` | `rename_session` (615), `close_session` (609) | §1 |
| `DesktopCommand::ReadWorkspaceFile { token, path }` (host-local, **not** Client) | `std::fs::read` under `snapshot.workspace_root`, bridge thread | §3 preview |
| Inspector state retention (no new command) | keep `ToolStarted/Finished` fields, `Activity`, `PlanUpdated`, `ContextMetered`, `Metrics` in `DesktopApp`; widen `Row::Tool` or add `InspectorTool { call, name, summary, resource, arguments, cwd, content, ok, duration_ms }` in `bridge.rs` | §3, §4a |
| `ModelsListed` handling in `app.rs::handle_wire` | wire.rs:313 | §2 |

Not required but already available when wanted: `steer`, `pending_*`,
`run_user_command`, `bot_*`, `control_bot`, `skill_*`, `tool_enable/disable`,
`tool_specs`, `mcp_servers`, `toggle_mcp_visibility`, `memory_*`,
`plugin_*`, `hive_*`, `allow`/`allow_list`/`unallow`, `answer_question`/
`dismiss_question`, `bots()`, `tasks()`, `metrics()`, `session_catalogue()`.

## 6. Build order for the slice (rough sizes, GPUI-side unless noted)

Sizes are implementation lines in `vikram-desktop` (tests included), based
on the Hermes files cited per section. Backend-contract items are flagged;
nothing below requires new `vikram-link` routes except the last item.

1. **Bridge plumbing + inspector state retention** (§5 table, minus file
   read). Widen tool rows, retain `Activity`/`PlanUpdated`/`ContextMetered`/
   `ModelsListed` in `DesktopApp`, add the six small command variants.
   *~250 lines. Unlocks everything below; do first.*
2. **§4a `TerminalOutput` read-only box** + adopt in transcript tool rows and
   approval command preview. Mount-jump/stick-to-bottom scroll logic.
   *~200 lines. Smallest visible win; no backend risk.*
3. **§2 model picker (flat).** Pill in chat header, popover list, local
   search filter, refresh-with-spinner, custom-slug row, select →
   `set_model` → snapshot repaint. No provider/preset/favourite chrome.
   *~450 lines.*
4. **§3 Inspector tab.** Turn header, plan, tool list w/ §4a boxes, context
   meter, approvals w/ previews, background tasks/workers/bots sections.
   Pure display over item 1's retained state + existing approval wiring.
   *~600 lines.*
5. **§1 command palette.** Overlay entity, ported `scoreItem`/`rankGroups`
   (+tests), groups built only from rows whose actions exist (§1 table):
   sessions, Go-to (Chat/Settings only), theme/mode sub-pages with
   preview-on-highlight, session actions (compact/export/rename/close/mode/
   model), bots/skills/tools rows as their bridge variants land. ⌘K/Ctrl-K,
   Esc/back paging. *~700 lines.*
6. **§3 Preview tab (host-local read-only file).** Rail layout + tab strip
   (Inspector/Preview), bridge file-read with token guard, containment,
   512KB/binary/missing states, source body. Theme-mode preview reuse from
   item 5's palette sub-pages is GPUI-only. *~500 lines.*
7. **§4b interactive terminal pane — BLOCKED.** Needs (backend) terminal
   routes + a live-output wire channel + an owner-key decision in
   `vikram-link`/`vikram-runtime`, and (frontend) a VT cell-grid widget
   (ANSI parse, scrollback, selection, resize). Recorded here so the shape
   is agreed before either side is built; *not* part of the Phase 2
   deliverable gate. Rough line count intentionally not estimated —
   the VT widget alone is a multi-thousand-line component.
