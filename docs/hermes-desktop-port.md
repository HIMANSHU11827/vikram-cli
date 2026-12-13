# Hermes Desktop → Vikram GPUI port

> Source: https://github.com/NousResearch/hermes-agent (`apps/desktop`), MIT
> License, Copyright (c) 2025 Nous Research. See `crates/vikram-desktop/NOTICE`.
> Destination: `crates/vikram-desktop` (Rust + GPUI 0.3).
> Backend: Vikram's own runtime via `vikram-link` (hub client + event stream).
> No Hermes agent logic is imported; the Hermes *desktop UI* is the design and
> interaction source, reimplemented natively in GPUI.

## Source identification (verified 2026-12-12)

| Aspect | Hermes Desktop |
|---|---|
| Directory | `apps/desktop/` in hermes-agent |
| Framework | Electron shell (`electron/`, 873 TS files) + React renderer (`src/`, 5,318 ts/tsx/css files incl. tests/i18n) |
| Entry points | `electron/main` (process), `index.html` → `src/app/index.tsx` (renderer) |
| Backend contract | Renderer ↔ agent gateway over typed JSON-RPC (`src/api/canonical-protocol.ts`, `apps/shared/src/gateway-canonical.ts`) |
| NOT the source | `web/` (Web Dashboard), `apps/docs` (website), `ui-tui/` (terminal UI) — excluded by brief |
| License | MIT (repo `LICENSE`); Google OAuth client IDs explicitly NOT reusable |

Scale note: the renderer is ~1.23M lines including tests, i18n catalogues and
the plugin SDK. A faithful port is therefore phased; every phase below ships
working surfaces only — no dead buttons, no fake data.

## Architecture mapping

Hermes three-party split maps onto Vikram as:

| Hermes | Vikram |
|---|---|
| Electron main (machine facts, fs/git/windows) | GPUI platform + `vikram-desktop` host thread (tokio runtime boot, hub hosting) |
| Renderer (experience, ephemeral state) | GPUI entities in `vikram-desktop` |
| Agent gateway (sessions/tools/model) | `vikram-runtime` via `vikram-link` Client + `WireEvent` stream |
| `canonical-protocol` JSON-RPC | `vikram-link` wire types (`EventKind`, `SessionBrief`, snapshot) |

## Screen/component inventory → destination

Routes are from `apps/desktop/src/app/routes.ts` (`APP_ROUTES`, 15 routes).
Settings views from `app/settings/types.ts` (`SettingsView`).

| Hermes Desktop source | Vikram destination | Status |
|---|---|---|
| App shell + titlebar (`app/index.tsx`, `app/shell/titlebar*`) | GPUI window + custom titlebar strip in `app.rs` | Done (Phase 1) |
| Navigation / route overlays (`app/routes.ts`, `page-views.tsx`) | `Route` enum in GPUI app state | Done: Chat, Settings; rest phased |
| Sidebar — sessions (`app/chat/sidebar/`) | Session list pane (Vikram sessions via link client) | Done (Phase 1) |
| Conversation (`app/chat/index.tsx`, `components/chat/`) | Transcript view (messages, tool rows, streaming deltas) | Done (Phase 1) |
| Composer (`app/chat/composer/`) | GPUI text input + send/stop controls | Done (Phase 1; IME composition is phase-2 work) |
| Tool execution (`components/chat/status-row`, tool cards) | Right-rail tool inspector fed by `ToolStarted/Finished` events | Rows + §4a output box done; dedicated rail phased |
| Agent activity / subagents (`app/agents/`, statusbar) | Workers/bots panel from snapshot `workers`/`bots` | Phased |
| Terminal pane (`terminal-output.tsx`, right-rail preview) | xterm-equivalent GPUI pane over Vikram terminals | Phased |
| Settings shell + nav (`app/settings/index.tsx`) | Settings route with grouped nav | Done: Appearance (theme/mode) |
| Settings: Appearance (`appearance-settings.tsx`, theme gallery) | Theme presets ported from `apps/shared/src/theme-presets.ts` + light/dark | Done (10 presets × light/dark, generated) |
| Model picker (`app/shell/model-menu-panel.tsx`) | Header pill + flat popover (`set_model`/`refresh_models`) | Done (Phase 2 §2; no provider/pricing chrome — no backend data) |
| Settings: Model/providers (`model-settings*`, `providers-settings.tsx`) | Vikram model/provider config (`Config`) | Phased |
| Settings: Gateway/connections (`gateway-settings.tsx`, `connection-editor.tsx`) | Hub connection status (link client ping/snapshot) | Phase 1 (status readout) |
| Settings: Keys/vault (`keys-settings.tsx`, `vault*`) | Vikram credential store UI | Phased |
| Settings: Notifications, keybinds, sessions, usage, about, backup, billing, plugins, system, web-access | Corresponding Vikram settings sections where a backend exists; others documented as no-backend gaps | Phased / gap-documented |
| Command palette (`app/command-palette/`) | GPUI palette overlay (same actions as buttons) | Phase 2 |
| Command center (`app/command-center/`) | Vikram command center view | Phased |
| Cron (`app/cron/`) | `vikram-daemon` cron jobs view | Phase 2 done (list/toggle/delete/create + blueprints) |
| Agents / profiles (`app/agents/`, `app/profiles/`) | Vikram bot/entity views | Phased |
| Artifacts (`app/artifacts/`) | Session artifacts/files pane | Phase 2 done (host-local scan; Links tab gap) |
| Messaging / webhooks (`app/messaging/`, `app/webhooks/`) | `vikram-gateway` platform surfaces | Phase 2 done (28 platforms: credentials + enable toggles; live status gap) |
| Inbox (`app/inbox/`) | Notifications/inbox from runtime events | Phased |
| Starmap / design-system / discovery / hud / pet / learning / library / routines / quick-entry / wake-indicator | Hermes-specific surfaces with no Vikram backend equivalent yet — port only with a real backend or document as excluded | Excluded for now (documented, not faked) |
| Dialogs/popovers/menus (`components/ui/dialog.tsx`, `dropdown-menu.tsx`, …) | GPUI overlay primitives (`ui.rs`) | Phase 1 as needed |
| Reusable components (`components/ui/` ~90 files: button, card, badge, input, …) | GPUI primitives in `ui.rs` | Growing per screen |
| Themes & design tokens (`themes/`, `DESIGN.md`) | `theme.rs` + generated `themes_gen.rs` (10 presets × light/dark) | Phase 1 |
| Icons/assets (`public/`, `assets/`) | SVG assets loaded via GPUI `AssetSource` | Phased (glyphs first) |
| Keyboard shortcuts (`keybind-settings`, DESIGN §Keyboard) | GPUI key bindings (`on_key_down`, actions) | Phase 1 basic (Enter send, Esc stop) |
| Animations (`DESIGN.md` §Motion) | GPUI `Animation` | Phased |
| i18n (`src/i18n/`, 395 files) | Rust string catalogues | Phased (English first) |
| State stores (`src/store/`, nanostores) | GPUI entity state + bridge snapshots | Phase 1 |
| Plugins (`src/plugins/`, `contrib/`) | No Vikram desktop plugin ABI yet | Phased (seam kept narrow, per Hermes AGENTS.md) |

## Phases

1. **Chat shell — DONE (2026-12-12, screenshot-verified):** window, sidebar
   session list, transcript with streaming + tool rows, composer, statusbar,
   Appearance settings (real theme switching), hub boot via embedded
   `vikram-runtime` + `vikram-link` hub (handles held for process lifetime;
   `Hub`'s `Drop` stops its server).
2. **Phase 2 slice in progress** (spec: `hermes-desktop-phase2.md`):
   - [x] Bridge plumbing: `RefreshModels`/`SetModel` commands, `ModelsListed`
     handling, tool rows retain full output.
   - [x] §4a read-only terminal-output box (`terminal_output.rs`), expandable
     from transcript tool rows.
   - [x] §2 model picker (flat): header pill, filterable list, refresh with
     loading/error states, click-to-set via `set_model` + snapshot repaint.
   - [x] §3 inspector rail (session/context from `Metrics`, approvals with
     Diff/Command/Body previews + Allow/Deny, workers/tasks from snapshot).
   - [x] §1 command palette (Ctrl/Cmd+K, fuzzy-ranked rows: sessions, views,
     session actions incl. compact/export-to-workspace/close/set-mode, theme
     & color mode, inspector, model picker; rename deferred — needs an
     input sub-flow). Screenshot-verified open with live mode data.
   - [x] §3 preview tab (host-local read-only file: canonical containment
     under workspace root, 512 KiB cap, binary refusal).
   - [x] Messaging page: 28 gateway platforms (host-local `.env` presence +
     credential write via `gateway_config.rs`, secrets never read back).
   - [x] Import session: Claude Code/Codex discovery + preview, TRUE
     no-turn import via new `POST /sessions/<id>/post` link route.
   - [x] Local models (Cactus) settings: download Whistle/Mirage/Needle3
     via the `cactus` CLI, enable speech/vision in host-local voice.json.
   - [x] Desktop Companion section (`companion_proc.rs`): placement
     Off/Docked/Cursor, form Sphere/Cursor, Small toggle, Start/Stop, and
     honest voice readiness from `voice.json`; the app spawns
     `vikram companion` as an owned child (saved mode auto-starts at launch
     when no sphere is live) and a sphere started elsewhere is reported,
     never killed (single-sphere honesty).
   - [x] Palette rename sub-flow; Settings Runtime/Permission-mode/Bots
     sections (live `mode()`/`bots()`/`Metrics` data, refresh on entry).
   - [x] Settings editors: Acceptance check (`set_verify_command`), Provider
     endpoint (`set_provider` — base URL / key env var / provider name),
     Allow list (`allow_list`/`allow`/`unallow` with per-rule remove).
   - [x] Hermes-look restyle (operator screenshot 2026-12-12): midnight
     plum default theme, slim top bar (Sidebar/Palette/Inspector/Settings),
     SESSIONS|BOTS sidebar tabs, session search + relative ages, bordered
     user box, collapsible “Thought”, composer bar with model pill + Send,
     statusbar with model · version.
   - [x] Lucide SVG icons (vendored `assets/icons/`, embedded via
     `svg().data()`): top bar, sidebar nav/search/settings, send, tabs,
     refresh/remove, section headers, folder, chevrons, check.
   - [x] Sidebar nav parity: Capabilities is a real page (Skills with a
     detail pane, Tools, MCP); Messaging, Artifacts and Scheduled jobs are
     real pages over the backends that exist — never dead buttons, and the
     gaps inside them are labelled (`hermes-desktop-phase3.md`).
   - [x] PINNED section: shift-click a chat to pin (persisted to
     `$VIKRAM_HOME/desktop-pins.json`), pinned chats move above SESSIONS.
   - [x] Bots management: create (name/role/description), per-bot Chat /
     New chat / Pause / Resume / Stop / Delete / Rename / Set role —
     all via `Client::bot_*`/`control_bot` (phase-3 audit).
   - [x] Skills management (Settings ▸ Skills): list (name/description/
     enabled/scope/trust), refresh, create (name+description, empty body),
     enable/disable, delete — via `Client::skill_list`/`skill_create`/
     `skill_delete`/`skill_enable`/`skill_disable`. Editing an existing
     skill's body remains a backend GAP (phase-3 audit §3); the Capabilities
     Skills tab has the read-only detail pane.
   - [x] §4b cron: Scheduled-jobs screen over host-local `JobManager`
     (`src/cron.rs`, same store path as the TUI) — list/toggle/delete/create
     (+ blueprint presets). Interactive PTY pane remains BLOCKED (no link
     PTY routes/wire events, no GPUI VT widget; contract in the phase-2 spec).
   - [x] Capabilities page: Skills / Tools (enable-disable) / MCP
     (visibility toggle) tabs over `Client::tool_specs`/`mcp_servers`.
     Skills rows are clickable: the selected skill's path, description,
     allowed tools and full instructions (via `Client::skill_get`) show in
     a detail block below the list.
   - [x] Artifacts page: bounded host-local workspace scan (All/Images/
     Files tabs; Links honestly empty — no link registry backend).
     Interactive PTY pane remains BLOCKED (no link PTY routes/wire events,
     no GPUI VT widget; contract proposed in the phase-2 spec).
   - [x] Import session ("Continue from another app"): host-local discovery
     of Claude Code (`~/.claude/projects`) and Codex (`~/.codex/sessions`)
     sessions on this computer — newest 50 per source, files over 8 MiB
     skipped with a note — with source tabs, a message preview pane, and
     Start. Start is a TRUE no-turn import: the new link route
     `POST /sessions/<id>/post` (owner-gated like Submit) appends the
     headed transcript as a host message through `Client::post_message`,
     so the agent does not reply to it (phase-3 audit §9). This machine has
     no Claude/Codex corpora, so the parsers are fixture-tested only.
   - [x] Polish: centered 860px transcript column, stick-to-bottom scroll,
     inline streaming cursor, empty-chat state, derived session titles
     (first-message fallback), window title, IME composer (real IME +
     selection/clipboard; Enter submits, Shift+Enter newlines).
3. Settings completion (model/providers/keys/gateway), agents/bots, cron.
4. Messaging/webhooks/inbox/artifacts views over `vikram-gateway`/`vikram-daemon`.
5. i18n, animations, plugin contributions, Windows build verification.
   (Linux verified; Windows pending a toolchain.)

## Verification

- `cargo build -p vikram-desktop`, `cargo test -p vikram-desktop`,
  `cargo clippy -p vikram-desktop --all-targets` must pass.
- GPUI platform linkage proven on Linux x86_64 (Wayland/X11) before UI work.
- Windows: `cargo check -p vikram-desktop --target x86_64-pc-windows-msvc`
  where the toolchain is available; otherwise recorded as pending.
- Windows check (2026-12-12): target installed via
  `rustup target add x86_64-pc-windows-msvc`. Plain
  `TMPDIR=/tmp/opencode cargo check -p vikram-desktop --target x86_64-pc-windows-msvc`
  on this Linux host fails in dependency `ring`'s build script
  (`failed to find tool "lib.exe"`; with `clang-cl`+`llvm-lib` shims,
  `'assert.h' file not found` — no MSVC CRT/SDK on host). Retried with
  `TMPDIR=/tmp/opencode cargo xwin check --keep-going -p vikram-desktop --target x86_64-pc-windows-msvc --xwin-arch x86_64`
  (supplies MSVC headers/libs): GPUI's Windows backend
  (`gpui_platform_windows`) checks OK, but the check stops outside this
  crate at `vikram-cactus` (`crates/vikram-cactus/src/engine.rs:156`
  unconditional `std::os::unix::fs::PermissionsExt`, E0433/E0599).
  `vikram-desktop` itself was not reached; no Windows-specific errors in
  its own code were found. Fixing `vikram-cactus` is required before this
  can pass.
