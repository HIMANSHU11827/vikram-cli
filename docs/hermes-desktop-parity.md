# Hermes Desktop → Vikram: remaining-surface parity inventory

Verified 2026-12-13 against the Hermes working tree at
`~/.hermes/hermes-agent/apps/desktop` and this repo. Read-only audit: every claim
below comes from the cited source, not from a screenshot. Nothing here replaces
`docs/hermes-desktop-port.md`, `docs/hermes-desktop-phase2.md`,
`docs/hermes-desktop-phase3.md` or `docs/companion.md`; where an earlier document
is now out of date the correction appears as a dated addendum, the same pattern
phase 3 already uses.

Line numbers are from the working tree at the time of the audit. That tree had
uncommitted edits in `crates/vikram-desktop/src/{app,bridge,main}.rs`,
`crates/vikram-cli/src/companion.rs`, `docs/companion.md` and
`docs/hermes-desktop-port.md`, so anchors may drift; the function and command
names are the stable identifiers.

Status key:

| Status | Meaning |
|---|---|
| PORTED | The behaviour exists in Vikram and is driven by real runtime data. |
| PARTIAL | Some of it exists; the named gap is real work, not polish. |
| GAP | Nothing in Vikram today. A backend may still exist. |
| EXCLUDE-WITH-REASON | Deliberately not porting; the reason is specific. |

---

## 1. App-shell surfaces

| Hermes surface | Source (files, lines) | What it does | Vikram backend / surface | Status | Port plan |
|---|---|---|---|---|---|
| Titlebar and window chrome | `app/shell/titlebar.ts` (109), `titlebar-controls.tsx`, `titlebar-icon.tsx`; `app/shell` is 29 TS files / 5,632 lines including tests | A custom 34 px titlebar (`titlebar.ts:3`) with platform-aware control offsets, a session-title dropdown, and left/right tool clusters. macOS traffic lights are nudged by OS version and fullscreen state (`titlebar.ts:16-50`). It also hosts the route-back control for full-page overlays. | `crates/vikram-desktop/src/main.rs:143-152`: one 1280×800 GPUI window, title text `"Vikram"`, transparent titlebar option. No session title, no tool clusters, no window-mode controls. | PARTIAL | Put the active session title plus a dropdown in the GPUI titlebar (`render_chat`, `app.rs:1980`); reuse `PaletteAction::OpenSession` / `RenamePrompt` (`app.rs:381-398`). Leave traffic-light geometry to GPUI — it is OS chrome, not a Vikram concept. |
| Statusbar controls | `app/shell/statusbar-controls.tsx` (361), `context-usage-panel.tsx` (99), `system-resources-statusbar.tsx` (171) | A live status strip: model/permission menus, a context-usage meter, and CPU/RAM readouts, each item a menu trigger. Right-click opens a visibility menu persisted in statusbar prefs (`statusbar-controls.tsx:23-31`). | A one-line footer shows the notice/status and `model · vX` (`app.rs:5550-5565`). Context numbers exist only in Settings ▸ Runtime (`app.rs:2810-2830`). Model switching is the composer pill (`app.rs:2194-2226`). No resource readout. | PARTIAL | Promote the footer to a real status row: mode menu (`SetMode`, `bridge.rs:44`), model pill, context meter from `Metrics.context_used`/`context_window` (`crates/vikram-runtime/src/types.rs:45-61`). Skip CPU/RAM: GPUI has no portable source; a new dependency would be the only way. |
| Sidebar session list | `app/chat/sidebar/` (inside `app/chat`: 271 files / 58,587 lines), `connection-switcher.tsx` | Grouped, searchable session tree with pins, profile/connection switcher, per-row menus (rename/archive/delete) and drag ordering. | `app.rs:1425-1545`: search field, PINNED/SESSIONS sections, shift-click pin (`:1451`), bots tab; rename/close via palette. No project/profile grouping, no archive, no connection switcher. | PARTIAL | Add archive (store status already exists, `crates/vikram-store/src/lib.rs:49,1040-1103`) behind a link route + `Client` method; add group-by-entity using `SessionBrief.kind`/`entity` (`crates/vikram-link/src/local.rs:317-329`). Connection switching belongs to Settings ▸ Connections. |
| Conversation transcript | `app/chat/index.tsx` (777), `components/chat/` (40 files / 4,891 lines) | Renders committed turns and streamed deltas, tool cards with collapsible output, reasoning rows, and a windowed transcript with backfill (`app/chat/transcript-window.ts`, `transcript-backfill.ts`). Per-message actions and tool status rows are part of this surface. | `render_chat` (`app.rs:1980`) draws markdown (`markdown.rs`), tool rows with `terminal_output.rs`, plan card, expandable reasoning (`app.rs:1871-1890`), streaming from `StreamDelta` (`app.rs:867-880`), tool lifecycle (`app.rs:896-920`). No message actions, no transcript search, no windowing. | PARTIAL | Add copy/retry on the last user turn (both are one runtime call: `submit`/`post_message`); add a transcript filter for find (§3). Windowing only once sessions get long — measure first. |
| Composer | `app/chat/composer/` (inside `app/chat`), slash completions, attachments, queue, voice | Input with slash commands, `@` file refs, image attachments, a send queue while a turn runs, and a voice button. Enter sends, Shift+Enter newlines. | `app.rs:2170-2260`: themed IME input, Enter/Shift+Enter (`main.rs:140-141`), Send/Stop, model pill. No slash commands, `@` refs, attachments, queue or voice control. | PARTIAL | Cheapest real gap: `@` file refs can call `ReadWorkspaceFile` (`bridge.rs:58`, read at `:508-520`). Attachments need a link message path, which exists (`local.rs:568-572`). Queueing is UI state plus repeated `submit`. Voice: open the companion's voice config rather than inventing a second audio stack. |
| Approval prompts | Inline approval cards; `app/shell/approval-mode-menu.tsx` | Shows a blocked tool call with Allow/Deny (and persist), plus a statusbar menu to change the approval posture. | Inline cards call `AnswerApproval` (`app.rs:2130`, `2377-2398`); posture in Settings ▸ Permission mode (`app.rs:2871-2890`); prompts come from `ApprovalPrompt` (`types.rs:441`). | PARTIAL | Move the posture menu into the status row (§1 row 2). No new backend. |
| Command palette | `app/command-palette/` (7 files / 2,135 lines) | Fuzzy palette over sessions, views, and actions; also the entry point for pet/HUD commands. | `app.rs:1020-1100` builds session rows plus view/action rows; `Ctrl/Cmd+K`; runs through `PaletteAction` (`app.rs:381-398`). No fuzzy scoring beyond the input's own matching. | PARTIAL | Add actions as their surfaces land; do not grow a second command list. |
| Notifications | `store/notifications`, toast host, `app/settings/notifications-settings.tsx:30-119` | In-app toasts plus native OS notifications with per-kind toggles, a completion sound picker and a test button. | None. `app.rs:3733` says so explicitly: "Notifications — no desktop notification backend wired yet." | GAP | Requires a decision: a desktop-notification crate is a new dependency for GPUI-on-Wayland. Until then keep the in-app `notice` (`app.rs:792`, `:806`) and do not add settings that do nothing. |
| Updates overlay | `app/updates-overlay.tsx` (580), `app/settings/about-settings.tsx:49-235` | Check/apply app updates, show version and channel, block apply when the checkout is unsupported. | About shows the compiled version, config path, home and counts (`app.rs:3659-3680`). No update check; `vikram dist` is state export/import, not a release channel (`crates/vikram-cli/src/dist.rs:1-15`). | EXCLUDE-WITH-REASON | There is no Vikram release/update endpoint to call. An update UI would either be dead or would invent a channel. Revisit when distribution exists. |
| Messaging route | `app/messaging/index.tsx` (962), 3 files / 1,297 lines | Per-platform cards: enable, credential fields with save/clear, live state, setup hints, and pairing approvals (approve/revoke users). | `render_messaging` (`app.rs:4444`) lists platforms with a configured dot, credential fields written to `~/.vikram/.env` (`bridge.rs:142`, `gateway_config.rs:352`), and an enable toggle (`gateway_config.rs:462`). Pairing is not exposed. | PARTIAL | Pairing backend already exists: `vikram_gateway::pairing::PairingStore` with `list_approved`/`revoke`/`list_pending`/`approve_request` (`crates/vikram-gateway/src/pairing.rs:194-466`), opened by the gateway at `crates/vikram-cli/src/gateway.rs:2189`. Add bridge commands that call it host-locally (same precedent as cron/artifacts), then a pairing panel per platform. Do **not** invent a "test connection" probe — `gateway_config.rs:1349` states some platforms have none. |
| Artifacts route | `app/artifacts/index.tsx` (720), 4 files / 1,649 lines | Table of artifacts the gateway reports, with All/Images/Files/Links filters, thumbnails, location/session columns, pagination and "open chat" (`onOpenChat`, `index.tsx:96,316`). | `render_artifacts` (`app.rs:4222`) lists recent workspace files (depth ≤ 3, newest first, cap 200) from a host-local walk (`bridge.rs:997-1058`); All/Images/Files tabs; Links is always empty (`app.rs:4239`). | PARTIAL | Remove or rename the permanently empty Links tab — it is a dead control. Add "open in chat" only if a file→session relation exists; `ArtifactRow` carries no session (`bridge.rs:988-994`). Do not bolt on a fake session column. |
| Cron route | `app/cron/index.tsx` (1,432), 9 files / 2,184 lines | List/create/pause/delete jobs per profile, with delivery target (`index.tsx:140`), model/provider (`:143-148`), prompt, and automation blueprints (`:405-411`). | `render_cron` (`app.rs:4673`) lists jobs and creates (name/schedule/prompt), enables/disables and deletes via `DesktopCommand::Cron*` (`bridge.rs:112-130`); rows come from `crate::cron`, backed by the daemon's durable store. | PARTIAL | Add edit only if the daemon exposes it; delivery/model fields need job fields the bridge does not read — verify `crate::cron` first. Blueprints are Hermes-specific. |
| Session import | `app/session-import/` (3 files / 471 lines) | Lists Claude Code / Codex sessions on the machine, previews messages, and continues one in a new session. | `import_sessions.rs` + `RefreshImports`/`PreviewExternal`/`ImportExternal` (`bridge.rs:197-214`); import creates the session then calls `Client::post_message` (`bridge.rs:555-563`), a real no-turn append (`local.rs:574-579`; route `POST /sessions/<id>/post`, `server.rs:363-397,670`). | PORTED | Addendum to phase 3 §9: its "true no-turn import" gap is **closed**. Two stale spots: the button still says "Start new session from transcript" (`app.rs:5192`) though the note says no turn runs (`app.rs:5212-5214`), and the doc comment (`bridge.rs:519-530`) still describes the old submit path. Fix both in a comment/label pass; no behaviour change. |

---

## 2. Floating companion surfaces

Hermes runs these as extra Electron windows. Vikram has one floating surface: the
Wayland layer-shell overlay in `crates/vikram-companion-overlay`, driven by
`vikram companion` (`crates/vikram-cli/src/companion.rs`) and now controllable
from the desktop at Settings ▸ Companion (`app.rs:3317-3480`: start/stop,
placement, form, small, voice readiness). The mapping below is "does the sphere
already express this behaviour", not "which window do we create".

| Hermes surface | Source (files, lines) | What it does | Vikram equivalent | Has / missing | Fits the sphere? |
|---|---|---|---|---|---|
| Floating pet | `components/pet/floating-pet.tsx` (513), `pet-sprite`, `pet-bubble.tsx` (165), `roam-behavior.ts` (97), `roam-geometry.ts` (130), `use-pet-zoom-gesture.ts` (58), `pet-star-shower.tsx` (241), `pet-egg-hatch.tsx` (64); 18 files / 3,177 lines | A pixel-art critter that roams ledges, reacts to turns, shows a speech bubble with typing/streaming, and celebrates an earned pet. Roam is a calm idle state machine (`roam-behavior.ts:1-23`); the bubble carries unread/streaming text. | Sphere + moods + bubble + readout (`crates/vikram-companion/src/{sphere,mood,bubble,readout}.rs`; composition `panel.rs:1-35`). Reactions are event-derived (`bridge.rs:240-260,437-470`), documented at `docs/companion.md:139-183`. | **Has:** presence, moods, bubble text, equalizer, readout, approval caption. **Missing:** sprite, locomotion, zoom gesture, hatch/shower celebration. | Bubble/moods covered, and better aligned with Vikram's identity. Sprite + roam: **EXCLUDE** — the sphere has no locomotion by design (`docs/companion.md:224-231`), and a pixel pet is a different product. |
| Pet overlay window | `app/pet-overlay/pet-overlay-app.tsx` (481), `electron/pet-overlay-ipc.ts` | A transparent, always-on-top mascot window. The window is a full rectangle with OS click-through toggled per hit test (`pet-overlay-app.tsx:28-49`), drag persists position, shift-click docks it back, double-click raises the app, wheel scales the sprite, and a mini composer handles one line. | Layer surface with click-through regions (`surface.rs:1002`; region built at `drag.rs:147-178`), drag/pin (`drag.rs`, `pin.rs`; `docs/companion.md:139-148`), single instance (`instance.rs`), composer and proximity menu (rows at `surface.rs:84-98`). | **Has:** transparency, click-through, drag, persisted position, one-line composer, single instance. **Missing:** pop-out/restore, wheel scale, unread badge, double-click-to-raise (double-click unpins, `drag.rs:352`). | Windowing is **already superseded** by layer-shell. Wheel scale maps to the existing `--unit` flag (`args.rs:81`), not a new gesture. Unread is mood/readout territory. Pop-out/restore is meaningless without a pet in the main window — **EXCLUDE**. |
| Pet generation | `app/pet-generate/pet-generate-content.tsx` (336), 11 files / 994 lines | Prompt/reference-image generation of pet drafts, a hatch sequence, adopt/discard, and a gallery. An image-generation product surface. | None. The sphere is procedurally drawn; the runtime's tool registry has no image generator (`crates/vikram-runtime/src/tools/`). | **Missing:** everything. | **EXCLUDE** — identity-incompatible *and* backend-impossible without adding an image model. The hatch/shower visuals (`pet-star-shower.tsx:1-11`) belong to that flow. |
| Wake indicator | `app/wake-indicator/wake-indicator-app.tsx` (42), `wake-indicator.css` | A tiny separate window with a light that reflects wake-word/listening state, so the main window can be hidden. | No indicator. The sphere ripples on the ears' RMS and playback RMS (`docs/companion.md:194-201`); the wake gate is `wake_match`/`wake_gate` (`crates/vikram-cli/src/companion.rs:400-483`). | **Has:** listening state on the presence. **Missing:** a separate always-visible light. | **EXCLUDE as a surface** — a second light would duplicate the sphere's own cue. A docked mini-indicator for a hidden overlay is a possible GAP later, not parity. |
| Quick entry | `app/quick-entry/quick-entry-app.tsx` (197), `electron/quick-entry.ts` | A global chord (`CommandOrControl+Shift+Space`) summons a one-input window with a session-target picker; submit hands text to the shell and hides, Escape/blur hides, the draft resets on re-show (`quick-entry-app.tsx:14-54`). | Overlay composer: "Type a message" opens it, Enter sends to the presence session, Esc closes (`docs/companion.md:106-117`). No global chord and no target picker (`docs/companion.md:190-193`). | **Has:** type-a-line-to-Vikram from the desktop. **Missing:** global summon, per-submission target. | **PARTIAL, fits.** Same behaviour; the summon is the gap. Plan: a control path into the single overlay process (a socket next to the pid file, or a documented Hyprland bind that focuses the surface) and a `--show-composer` mode. **Uncertainty:** the overlay has no command channel today (`instance.rs` only checks pids), so this is a design decision, not just a bind. |
| HUD | `app/hud/hud-shell.tsx` (360), `click-through.ts` (159), `transcript-band.ts` (117), `composer-drag.ts` (290), `glass.ts` (128), `handoff.ts` (126), `game-overlay.ts` (27); 16 files / 2,059 lines | A frameless, always-on-top bar (`electron/main.ts:14162-14215`: transparent, skip-taskbar, always-on-top) that mounts the **real** chat surface: transcript band, composer, model pill. It holds over a fullscreen game (`hud-shell.tsx:143-149`), measures the band for frost (`transcript-band.ts`), and hands the session id back on close (`main.ts:13860-13872`, `handoff.ts`). | Bubble with streamed text (`panel.rs`), one-line composer, approvals as menu rows (`surface.rs:84-98,1495`), click-to-focus-terminal handoff (`docs/companion.md:128-134`). No transcript band, no glass, no game overlay, no snap shortcut. | **Has:** always-visible presence, reply text, one-line input, handoff. **Missing:** scrollback band, window drag (the sphere drags itself), game-under behaviour, snap. | **PARTIAL, partly fits.** A 6-row bubble is not a transcript, and the sphere deliberately has no full chat surface (`docs/companion.md:226-227`). The one honest port is fullscreen awareness: `AmbientDesktopState.fullscreen` is collected (`hypr.rs:146-151,187-188`) but has **no consumer** outside `hypr.rs`. **Uncertainty:** Hermes shows over a game while Vikram's standalone `--auto-hide` hides — confirm the intended behaviour before wiring; they are inverses. |
| Overlay chrome kit | `app/overlays/overlay-view.tsx` (151), `panel.tsx` (430), `overlay-split-layout.tsx` (241), `overlay-chrome.tsx` (24); 6 files / 909 lines | The shared visual grammar for every full-page overlay: header with close, list/detail split, nav groups, empty states, row menus, meta rows, pills. | No kit. Each GPUI page builds its own divs (`render_settings` `app.rs:2727`, `render_capabilities` `app.rs:3950`, `render_cron` `app.rs:4673`). | **Missing:** a reusable panel/list/nav component set. | **EXCLUDE the code** (React components are not portable), **but the grammar is worth copying** as GPUI helpers while the Ops/Memory/Agents pages are built. Design reuse, not a port. |

Companion-doc follow-up: `docs/companion.md:183-193` says the input region
includes the bubble, menu rows and card close, and that clicks act on them. An
earlier paragraph (`:134-135`) still says "except the sphere and the menu rows".
The code states the region each frame at `surface.rs:1002-1030`, built by
`drag.rs:147-178`, and includes the bubble and card close — the `:183-193`
bullet is the accurate one.

---

## 3. Remaining routes, settings and overlays

Short verdicts; port plans live in the cited §1 rows or in phase 2/3.

### Routes

| Hermes surface | Source | Vikram today | Verdict |
|---|---|---|---|
| Command center | `app/command-center/index.tsx` (707), `maintenance.tsx` (417) | Sessions = sidebar + palette. System status = footer (`app.rs:5550-5565`). Usage = `vikram usage` only (`crates/vikram-cli/src/usage.rs:15,91-128`). Hermes maintenance is spawn-based `doctor`/`security audit`/`backup`/`debug share`/`curator` (`maintenance.tsx:49-51`); Vikram has `vikram doctor --fix` (`main.rs:240-249`) and `vikram dist` (`dist.rs:1-15`). | **GAP** for the page; pieces exist in CLI. Build an Ops route with Doctor, Usage, Consolidation (`MemoryConsolidationReport`, `crates/vikram-runtime/src/memory.rs:1139`) and Dist export. Debug-share has no Vikram equivalent — exclude. |
| Agents | `app/agents/index.tsx` (419) | Per-session worker/task rows (`app.rs:2404-2420`) from `snapshot.workers`/`tasks` (`types.rs:438-440`). No global view, no delegation tree, no per-subagent stream lines. | **GAP**, backend ready. `WorkerSnapshot` already carries `parent` and `status` (`types.rs:417-428`); a tree is pure grouping. Build the page; add no fields. |
| Profiles | `app/profiles/index.tsx` (365), `SoulEditor` at `:270-320`, create/rename/delete dialogs | `vikram profiles` manages **user accounts** (`main.rs:388-391,578-600`), not agent personas. Nearest concept is a bot with a soul (`Client::bot_set_soul`, `local.rs:857-861`), but the desktop Bots section has no soul editor (`app.rs:2892-3070`). | **GAP** (bot soul editing), **EXCLUDE** (profile-scoped config namespaces — Vikram's `Config` is one file, `config.rs:15-55`). Port: soul text area in Settings ▸ Bots + `BotSetSoul`. |
| Webhooks | `app/webhooks/index.tsx` (609), create/detail around `:80-130`, `:546-600` | Link has trigger **routes** with a host-supplied sink: `GET /triggers`, `POST /triggers/<name>` (`server.rs:784-792,2478-2510`), gated by `Action::FireTrigger`/`ListTriggers` (`policy.rs:120,229-230`). No `Client` methods, no subscription config; Hermes' route CRUD (events, deliver, prompt, skills, URL) has no Vikram model. | **GAP** for trigger list/fire (small: two `Client` methods + a read-only page). **EXCLUDE** Hermes-style subscription CRUD — no daemon config exists; fake routes would be dead. |
| Starmap | `app/starmap/index.tsx` (58), `star-map.tsx` (980), 16 files / 3,851 lines | Memories exist (`memory` table with `scope`, `created_ms`, `updated_ms`, `importance`, `superseded_by`; `memory.rs:1272-1296`) and skills exist, but `Client::memory_list_all` returns only `(key, value, scope)` (`local.rs:1135-1142`) and there is no memory↔skill edge anywhere. | **EXCLUDE-WITH-REASON**: a graph needs edges, and there is no truthful source. A "memory lineage" view is possible later because `superseded_by` is real; it must not be called a starmap and needs a richer link route. |
| Skills (full page) | `app/skills/index.tsx` (1,374), `mcp-tab.tsx` (1,866), `embedded-hub-picker.tsx` (249); 5 files / 4,020 lines | Capabilities Skills/Tools/MCP tabs exist (`app.rs:3950-4220`, bodies `3992-4197`) with list, detail, instructions, create, delete, enable/disable; tools and MCP visibility toggles. Missing: skill import, body editing, official catalog install, toolsets, bulk apply. | **PARTIAL.** `Client::skill_import` exists (`local.rs:1080-1083`); `skill_create`/detail cover the editor path. Add import + edit to the Skills tab. **EXCLUDE** the official catalog and toolsets: no remote catalog, no toolset concept. |

### Settings views

`SettingsView` is the union at `app/settings/types.ts:7-18`; nav at
`app/settings/index.tsx:174-306`; config sections at
`app/settings/constants.ts:631-779`. Vikram's settings are one scrolling page
(`app.rs:2727-3746`), not a routed nav. That structural difference is fine; the
verdicts are about behaviour.

| Hermes view | Source | Vikram today | Verdict |
|---|---|---|---|
| Model | `model-settings.tsx` (1,364) | Provider endpoint form (`app.rs:3554-3582`) + composer model picker. `context_window`, `fallback_model`, `fallback_endpoints` exist in config (`config.rs:22-33,53-54`) but have no UI. | **PARTIAL.** Surface context window and fallback model — plain config fields, no new backend. |
| Chat | `constants.ts:639-643` (`display.personality`, `timezone`, `show_reasoning`, image input mode) | No personality or timezone concept; reasoning rows are collapsible (`app.rs:1871-1890`); config has a `reasoning` flag (`config.rs:106,115`). | **GAP** only for a reasoning on/off toggle. **EXCLUDE** personality and timezone — no runtime equivalents. |
| Appearance | `appearance-settings.tsx` (972) | Theme presets and Light/Dark/System (`app.rs:2729-2790`). | **PARTIAL** (no density/font-size/typography). Low priority; themes come from `themes_gen.rs`. |
| Workspace | `constants.ts:651-663` | Workspace root is read from the runtime (`app.rs:2815-2820`); `vikram workspace` exists. Repo-scan roots, persistent shell, env passthrough have no Vikram config. | **PARTIAL / EXCLUDE.** Show the workspace root and acceptance check (already at `app.rs:3499`). Repo scanning is Hermes-specific. |
| Safety | `constants.ts:666-677` | Permission mode (`app.rs:2871-2890`), allow list (`app.rs:3584-3657`), always-on transcript redaction (`crates/vikram-runtime/src/redact.rs:1-3`), checkpoints exist (`crates/vikram-runtime/src/checkpoint.rs:165`; CLI `main.rs:214-217`) but no UI. | **PARTIAL.** Checkpoints management is the real gap; redaction is not a setting and must not be presented as one. |
| Browser | `browser-real-profile-panel.tsx`, `computer-use-panel.tsx` | Headless Chromium discovery/CDP (`crates/vikram-runtime/src/browser/mod.rs:1-30`); one-shot capture via `computer.look` (`computer.rs:778-839`). No persistent profile, no visible browser, no settings. | **GAP** (read-only browser status: found/missing binary, `VIKRAM_CHROMIUM`). **EXCLUDE** profile/extension management — nothing exists to manage. |
| Memory | `app/settings/memory/provider-config-panel.tsx` (164) | Runtime memory engine + CLI (`main.rs:689-718`); link CRUD `memory_list_all`/`memory_save`/`memory_delete` (`local.rs:1135-1160`). No desktop page. | **GAP**, cheap. Add a Memory tab to Capabilities (not Settings) with list/forget/save and the injected-snapshot view (`vikram memory snapshot`). |
| Voice | `voice-provider-fields.tsx`, TTS/STT keys in `constants.ts:704-779` | Settings ▸ Companion shows voice readiness and start/stop (`app.rs:3466-3480`); `voice.json` holds the tunables (`crates/vikram-cli/src/voice.rs:1-10`) with `vikram voice config show/set` (`voice.rs:174-190`). No field UI. | **PARTIAL.** Read/write `voice.json` on the bridge thread (precedent: gateway config). Do not add a second audio path. |
| Advanced | `constants.ts` advanced section | No debug/log/reset surface. `vikram doctor` covers repair; link has no log route. | **EXCLUDE** until a log source exists. A "reset" button without a defined scope is destructive-by-ambiguity. |
| Companion | `app/settings/pet-settings.tsx` (403), `quick-entry-settings.tsx` | Settings ▸ Companion starts/stops the overlay, picks placement (off/docked/cursor), form (sphere/cursor), small, shows pid/status and voice readiness (`app.rs:3317-3480`; commands in `bridge.rs`). No pet gallery, zoom or roam settings. | **PARTIAL** — the real controls exist; pet-specific settings are **EXCLUDE** with the pet surfaces. |
| Keys / vault | `keys-settings.tsx` (119), `env-credentials.tsx` (406), `credential-key-ui.tsx` (406) | Provider form accepts an env-var **name**, not a value (`app.rs:3554-3582`); platform credentials can be written to `~/.vikram/.env` (`gateway_config.rs:352`). | **PARTIAL.** Reuse the platform credential writer for provider keys. **EXCLUDE** a vault: the 0600 env file is the store; a second secret store is a new security surface. |
| Notifications | `notifications-settings.tsx` (119) | None (`app.rs:3733`). | **GAP**, blocked on the dependency decision in §1. |
| Sessions (archived) | `sessions-settings.tsx` (402) | Store supports `archived` and `set_session_status` (`vikram-store/src/lib.rs:49,1040-1103`); link exposes only `close_session` (`local.rs:682-687`). | **PARTIAL.** Add an archive route + a settings row; list/restore archived. Verify `set_session_status` semantics first. |
| Usage | Command-center `UsagePanel` (`index.tsx:539-667`) | CLI only (`usage.rs`); rows live in the store (`UsageRow` at `usage.rs:15`). | **GAP.** Add `GET /link/usage` returning totals/rows, then a Usage page. |
| About | `about-settings.tsx` (235) | Version/config/home/counts (`app.rs:3659-3680`). | **PARTIAL** (no update check). |
| Backup | Command-center maintenance (`maintenance.tsx:216-219`), not a settings view | Session markdown export (`app.rs:3708-3731`), `vikram dist export` (`dist.rs:1-15`). Settings says full backup is CLI-managed (`app.rs:3726-3728`). | **PARTIAL.** A `dist export` button is honest; full machine backup is out of scope. |
| Billing | `app/settings/billing/` (584 in `index.tsx`) | No billing/subscription backend; `vikram login` is account auth only. | **EXCLUDE.** Nothing to charge against, nothing to read. |
| Plugins | `plugins-settings.tsx` (413), `plugin-install-modal.tsx` (413) | Backend is **complete** — `Client::plugin_states/install/uninstall/set_enabled` (`local.rs:1092-1132`), routes `GET/POST /link/plugins*` (`server.rs:725-730`), runtime `plugin_states` (`runtime.rs:7047-7069`), gate `Action::ManagePlugins` (`server.rs:2287-2289`), CLI `vikram plugins list/install/enable/disable/uninstall` (`plugins.rs:15-50`). No desktop UI. | **GAP**, cheapest real port. Add a Plugins section and **update** `app.rs:3743` ("Plugins & web access — no Vikram desktop equivalents yet") — now false. |
| System | no `SettingsView` value; the system page is the command-center System tab | Footer status + Settings ▸ Runtime. | **GAP**, folded into the Ops route. |
| Web access | no `SettingsView` value in `types.ts:7-18` | Gateway webhook listener is a config/env switch (`gateway_config.rs:411-419`); browser discovery as above. | **N/A.** No such view exists in this Hermes tree. Treat the capability as gateway config + browser status; do not invent a page. |

### Overlays and panes

| Surface | Source | Vikram today | Verdict |
|---|---|---|---|
| Model picker overlay | `app/model-picker-overlay.tsx` (102) | Composer pill + popover (`app.rs:2194-2226`, picker at `2609`), palette action `OpenModelPicker` (`app.rs:1234-1240`). Models arrive as plain strings (`crates/vikram-link/src/wire.rs:313-316`), so no pricing/context chrome. | **PORTED** with the documented limit (phase 2 §2). |
| Session picker | `app/session-picker-overlay.tsx` (32) | Sidebar list + search (`app.rs:1425-1490`) and palette session rows (`app.rs:1022-1029`). | **PORTED** (different entry point; same resume path). |
| Session switcher | `app/session-switcher.tsx` (91) | No `Cmd/Ctrl+1..9` chord; palette + sidebar only. | **GAP**, small: bind digits to the N most recent sessions, reusing `OpenSession`. |
| Find bar | `components/find-bar.tsx` (354) | None. Hermes drives Electron's native `webContents.findInPage` (`find-bar.tsx:15-35`), which GPUI does not have. | **GAP**, not a straight port: transcript search over committed message text with next/previous and a highlight list. **Uncertainty:** highlighting inside GPUI text layout needs a spike; a filter/jump list is the honest fallback. |
| Right sidebar | `app/right-sidebar/index.tsx` (336), `files/tree.tsx` (384), `review/` (1,114), `terminal/` (1,312); 46 files / 8,642 lines | A path box that reads one workspace file (`app.rs:363-426`, `ReadWorkspaceFile` at `bridge.rs:58`, read at `:508-520`) plus tool-output boxes (`terminal_output.rs`). No tree, no git review, no terminal. | **PARTIAL.** A file tree is buildable from the workspace root with a host-local walk (artifacts walk is the precedent, `bridge.rs:997-1058`). Git review and the terminal pane remain as phase 2 described (`docs/hermes-desktop-phase2.md:378-645`, `:745-795`); do not re-plan them. |

---

## 4. Order and exclusions

Ordered by "real backend + closes a lie or a daily gap", cheapest first:

1. **Plugins settings.** Backend, routes, gate and CLI are done; only GPUI is
   missing (`local.rs:1092-1132`, `server.rs:725-730`). Also delete the false
   "no Vikram desktop equivalents" line at `app.rs:3743`.
2. **Agents / workers tree.** Pure grouping of `snapshot.workers` by `parent`
   (`types.rs:417-428`); today only the active session's rows show
   (`app.rs:2404-2420`).
3. **Memory tab (Capabilities) + settings entry.** Link CRUD already exists
   (`local.rs:1135-1160`); add list/forget/save and the injected snapshot.
4. **Status row: mode menu + context meter.** Data is already on the wire
   (`Metrics`, `types.rs:45-61`; `SetMode`, `bridge.rs:44`); no new routes.
5. **Skills import + body editing.** `skill_import` and `skill_create` exist
   (`local.rs:1065-1083`); the page already lists and opens skills.
6. **Usage + archived sessions.** Add `GET /link/usage` and an archive route;
   both map to existing store methods (`usage.rs:15,91-128`;
   `vikram-store/src/lib.rs:1049-1103`). Fold into an Ops page with Doctor and
   Dist export.
7. **Webhook trigger list/fire.** Two `Client` methods over existing routes
   (`server.rs:784-792`); read-only page.
8. **Bot soul editor.** `bot_set_soul` exists (`local.rs:857-861`); Settings ▸
   Bots has no text area (`app.rs:2892-3070`).
9. **Fullscreen-aware companion.** Wire the already-collected
   `AmbientDesktopState.fullscreen` (`hypr.rs:146-151`) to presence; settle the
   show-vs-hide semantics first.
10. **Messaging pairing panel.** `PairingStore` already has list/approve/revoke
    (`crates/vikram-gateway/src/pairing.rs:194-466`); expose it host-locally.
11. **Session switcher chord, transcript find.** UI-only, after the above.

Explicit exclusions, with the reason:

| Excluded | Reason |
|---|---|
| Starmap | No memory↔skill edges and no usage ledger; the only line is `superseded_by`. Drawing the Hermes map would invent data. `local.rs:1135-1142`, `memory.rs:1272-1296`. |
| Pet sprite, roam, zoom, hatch, star shower | The sphere is the product identity and has no locomotion (`docs/companion.md:224-231`). A different companion, not a port. |
| Pet generation / gallery | Needs an image-generation backend Vikram does not have, and the output is a pixel pet. |
| Pet pop-out/restore window | Layer-shell already gives one correct floating surface; a second always-on-top window is unnecessary. |
| Wake-indicator window | The sphere already shows listening (`docs/companion.md:194-201`); a second light duplicates it. |
| Hermes profile namespaces | Vikram has one `Config` (`config.rs:15-55`) and user accounts (`main.rs:388-391`), not per-profile agent config trees. Bots are the persona concept. |
| Billing | No subscription, pricing or payment backend exists. |
| Browser profile / computer-use panel | Vikram's browser is headless CDP (`browser/mod.rs:1-30`); there is no visible browser profile to configure. |
| Debug share / self-update | No share service and no release channel; `vikram dist` is state import/export (`dist.rs:1-15`). |
| System-resource statusbar | No portable CPU/RAM read in the current stack; adding one is a dependency decision, not a port. |
| Hermes overlays React kit | Framework-specific components; reuse the layout grammar in GPUI instead. |

### Uncertainties (verify before implementing)

- **Find in transcript.** GPUI has no `findInPage`; text-layout highlighting needs
  a spike. A jump/filter list is the fallback.
- **Quick-entry summon.** The overlay has no command channel (`instance.rs`
  tracks pids only), so "global chord opens the composer" needs IPC design.
- **Fullscreen semantics.** Hermes holds over a fullscreen app; Vikram's
  `--auto-hide` hides. Choose the intended behaviour before wiring `hypr.rs`.
- **Archived sessions.** The store can set `archived` (`lib.rs:1049-1103`) but the
  link/desktop path is untested; confirm restore and list semantics.
- **Artifact provenance.** Hermes' artifact records come from its gateway; Vikram
  scans the filesystem (`bridge.rs:997-1058`). There is no session relation to
  show, and the Links tab has no source (`app.rs:4239`).
- **Voice settings write path.** `voice.json` is host-local; the bridge can write
  it, but no code does so yet. Confirm it does not race the running voice worker.
- **Pet overlay double-click.** Hermes raises the app; Vikram unpins
  (`drag.rs:352`). A raise action would be a new overlay-to-host message.

### Addenda to earlier documents (verified 2026-12-13)

- **Phase 3 §9 "GAP (true no-turn import)" is closed.** `POST
  /sessions/<id>/post` (`server.rs:363-397,670`), `Client::post_message`
  (`local.rs:574-579`) and the bridge call (`bridge.rs:555-563`) exist. Only the
  stale doc comment (`bridge.rs:519-530`) and button label (`app.rs:5192`)
  remain.
- **Phase 3 §5 "Messaging / webhooks / artifacts GAP" is partly closed.**
  Messaging and artifacts have real GPUI pages now (`app.rs:4444`, `:4222`);
  what remains missing is pairing and provenance, as above.
- **Desktop text at `app.rs:3733-3746` is stale for plugins.** The plugin
  backend and CLI are complete; only the page is missing.
- **Settings ▸ Companion now exists** (`app.rs:3317-3480`), so any document that
  says the desktop cannot start/stop the overlay is out of date. It does not add
  a pet gallery, zoom, roam or a quick-entry chord.
