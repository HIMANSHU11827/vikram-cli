# Vikram companion — UI port

The desktop companion overlay is now a direct port of [Roamies](https://github.com/KenKaiii/Roamies)
into `crates/vikram-overlay` (GTK + WebKit2GTK). The copied UI files live under
`crates/vikram-overlay/ui` and are **AGPL-3.0** (see `ui/NOTICE.md`, `ui/LICENSE-AGPL-3.0`,
and the repo-level `NOTICE-ROAMIES.md` / `LICENSE-AGPL-3.0`).

## Boundary rules (updated by the user's direct-copy decision)

- The user chose **direct copy** of Roamies UI code and assets over the former clean-room rule.
  Roamies JS/CSS/HTML/fonts are copied verbatim (only `ui/index.html` gets local bridge script
  tags). Attribution and AGPL-3.0 notices ship with them.
- **The brain stays Vikram's**: the agent loop, tools, memory, voice loop and gateway v2 are
  Vikram's; the copied UI talks to them through `ui/vikram-shim.js` + `ui/vikram-bridge.js`.
  We do not run Roamies' Node sidecar / gg-framework.
- **Render host**: `crates/vikram-overlay` (WebKit2GTK + wlr-layer-shell + click-through hit
  rects + Hyprland cursor polling + area capture). `vikram companion` launches it by default.
  `vikram-companion-v2` / `vikram-companion-v2-overlay` (pure-Rust tiny-skia path behind
  `VIKRAM_COMPANION_V2=1`) are legacy and no longer the target.

## What is wired

- All Roamies looks (classic, jarvis, glayos, ultren, anime, sarah, adrian, rita), sizes,
  notch/capsule, intro/wave, idle/sleepy, voice energy (from `voice_level`), tool animations,
  thinking/text streaming, tool labels, research/list cards, trail cards (`plan_steps`), draw
  ink (`draw`), guide overlays (`computer.guide`), approvals/ask-user bubbles, reminders,
  streaming and error presentation.
- **Companion mode prompt layer** (`companion_prompt.rs` + `CompanionContextHook`): a
  `LoopHook` injects `<companion-mode>` + `<live-state>` as a transient volatile suffix on every
  companion model request (not stored in transcript history). Includes the active look persona,
  text/voice reply style, emote-tag contract (`[hype] [upset] [remind] [motivate] [wave]`),
  companion tool rules, security/untrusted-data rules, active window, focus block, open kernel
  commitments, scheduled cron jobs, detected job kinds, look and voice state.
- **Look persona sync**: the overlay persists look/size/notch/sound/reply settings to
  `~/.vikram/config.json` (`companion.*`); the prompt layer reads the current look so JARVIS,
  GlayOS, etc. change the model's name/style live (right-click cycles looks, Shift+right-click
  cycles size).
- **Real reminders**: `remember_commitment`/`update_commitment`/`snooze_reminder`/
  `list_commitments`/`show_list` now use the kernel `CommitmentStore` (scheduled awakeables,
  local-time due parsing for `in 10 minutes`, `3 PM`, `tomorrow 9 AM`, weekdays/`every Friday`,
  `every N hours`, repeats). `ReminderScheduler` delivers due reminders; the overlay shows a
  Roamies reminder list card (`list` message) instead of a checklist.
- **Real jobs**: `schedule_job` creates real `CronRegistry` jobs (5-field cron, `@daily`/`@hourly`/
  `@weekly`, `@every`, `daily HH:MM`, `weekdays at HH:MM`, `every Friday at HH:MM`); `list_jobs`
  lists them.
- **Real background agents**: `send_agent` spawns a real `SubagentSpawnTool` run, tracks it,
  emits `EntityActivity` (launch/working/done/fail/cancelled), and the bridge maps those to
  Roamies Agent Home; `stop_agent` cancels the run; `agent_report` lists tracked agents.
- **Focus watcher**: `vikram companion` runs a 20s loop that checks the front window while a
  focus block is active and publishes a `companion_say` nudge on sustained distractions (5 min
  rate limit).
- **Memory notes**: `memory.note` now exists (was named in the prompt but missing) and writes
  redacted, deduplicated notes into `memories/USER.md`/`MEMORY.md` (injected into every prefix).
- **Capabilities**: `about_roamies` is now `about_vikram` with accurate current capabilities.
- **Bridge contract additions**: emote-tag parsing/stripping on streamed text, reminder list
  cards, `pin_avatar` → `avatar_pin`, Good/Wrong rating shown for tool turns and posted as
  `{feedback:"good"|"wrong"}` to `/v2/feedback`, `entity_activity` → Agent Home, look/size setting
  persistence.
- Inputs: double-click or Ctrl/Cmd/Alt+Space opens the ask bar; right-click cycles looks;
  Shift+right-click cycles size; clicks on hit rects drive buttons/cards.
- Bridge to Vikram gateway v2: SSE `/v2/events?session_id=companion`, `/v2/submit`,
  `/v2/approvals/resolve`, permissions/voice endpoints, message submission for local asks,
  ephemeral approval/ask resolution events dismiss asks answered elsewhere.
- Voice UI events: the companion voice loop publishes ephemeral `voice` listening/final
  events and `voice_level`; the adapter drives the Roamies listening bubble and lip-sync.

## Still pending / known gaps

- `ui/panel/*` and `ui/onboarding/*` are copied but not hosted yet (no panel window, no
  Vikram-backed panel state adapter or onboarding flow).
- Automatic learning loops from Roamies are not ported yet: post-turn fact extraction, automatic
  skill learning after successful multi-tool turns, and correction-lesson learning. Feedback is
  stored via `/v2/feedback` but not fed back into memory/skills.
- `sync_memory` still uses the plain `DeviceSyncFile` state without encryption and does not sync
  real commitments/facts yet; `export_diagnostics` only writes the system section; `see_photo`
  only reports file metadata (does not attach the image to the model).
- Hybrid model routing/backups/Lite mode in `roamies_route.rs` are only partially wired (job-kind
  detection is used for live-state hints).
- `wait_for_click` draw flows and global pointer clicks depend on the overlay-only click bridge;
  full global click polling (outside overlay hit regions) is not implemented.
- Roamies-only provider/voice settings (Fish Audio, Gemini voice, per-look voices) are not
  adapted; Vikram's local voice pipeline is used.
- Notch/global shortcuts on Wayland still need compositor bindings; overlay focus/keyboard
  handling covers ask-bar typing only.

## Related docs

- [`docs/companion.md`](../companion.md) — companion operating guide (partially historical).
- [`docs/design/companion.md`](../design/companion.md) — implementation map (legacy v2 notes).
- [`docs/design/ui-language.md`](../design/ui-language.md) — palette, dither and motion rules
  (legacy notes; the live UI now uses Roamies' own visuals).
