# VIKRAM gateway port plan — hermes-agent → Rust

> **Partial** — the platform layer is a real port (27 platforms, 1,246 tests) and `vikram gateway` runs them against the runtime, but five foundation modules the plan below lists do not exist. `registry.rs` now answers activation for every built-in platform; lazy loading (deferred loaders, `connect`) is still unwired — built-ins are constructed eagerly.
> Verified against `101895d` on 2026-11-27.

Status: **adapters implemented; foundation partial** (see
[`gateway-platforms.md`](gateway-platforms.md) for the measured inventory). This file is kept as the
port plan: the module map, the invariants and the decisions that shaped the code. Sections that
describe work in progress are historical.

Progress: foundation modules landed — `event.rs`, `routing.rs`, `platform.rs`, `access.rs`,
`pairing.rs`, `delivery.rs`, `media_fetch.rs`, `registry.rs`, `host.rs`, `ingress.rs`, `socket.rs`,
`transport.rs`, `jwt.rs`, `helpers.rs`, then one adapter per platform under `platforms/`.
`cargo test -p vikram-gateway` is the check: 1,246 tests, 0 failed, verified at this commit.
The crate compiles without `vikram-runtime` on purpose; the CLI crate supplies the runtime.

## Goal

Port the hermes-agent **messaging gateway** (what talks to Telegram/Discord/Slack/29 platform
adapters) into VIKRAM, in Rust, as a complete port — not a stripped-down basic version.

## Source

`/home/himanshu/.hermes/hermes-agent` (git, v0.22.6 / 2026.9.24 stable, HEAD f0d94882e89a)

Measured scale (on disk):

| Area | Files | LOC |
|---|---|---|
| `gateway/` core | 343 py | ~128,360 |
| `plugins/platforms/` (29 adapters) | 155 py | ~68,685 |
| **Total to port** | ~500 py | **~197K** |

Reference implementation to mirror: `gateway/platforms/ADDING_A_PLATFORM.md`.

## VIKRAM target

Workspace `/home/himanshu/Desktop/VIKRAM-CLI`, 34 crates, resolver 3, edition 2024,
rust-version 1.89, license `MIT OR Apache-2.0`.

Gateway plugs into: `vikram_runtime::{Runtime, RuntimeHandle, EventBus}`
(same pattern as `vikram-daemon::runner::turn`).

- `Runtime::start(config)` → `handle()`
- `handle.create_session(title: Option<String>)` → session id
- `handle.submit(&session, message)`
- `handle.events()` → `broadcast::Receiver<RuntimeEvent>`
- headless reference: `crates/vikram-cli/src/chat.rs` (StreamDelta / TurnFinished loop)

Existing building blocks to reuse (do not duplicate):

- `vikram-contracts` — ids (UserId/SessionId/…), permission model, journal, Message/Block/ToolCall
- `vikram-policy` — permission-based permission floor
- `vikram-store` — SQLite persistence (sessions)
- `vikram-daemon` — cron/notify/postbox pattern, closest sibling, analogue of gateway "proactive delivery"
- `reqwest` (workspace dep, rustls + json + stream + http2), `tokio`, `rusqlite` bundled

VIKRAM had **zero** messaging/egress code when this plan was written; it was greenfield in-crate
territory. The crate now exists and the port is done.

## Port order

Historical: all five batches landed. Kept because the machinery-first ordering is what the code
still follows.

1. **Foundation** (this doc gets filled in once agent briefs land)
   - crate skeleton, platform trait + event model
   - gateway config + plugin registry (config keys, env vars, `AUTHZ`)
   - access policy + pairing persistence
   - session routing (platform chat/thread → vikram session)
   - outbound delivery pipeline (chunking, ledger, media cache, send targets)
2. **Telegram** end-to-end with real tests (plugin.yaml, adapter ~7.4K LOC py — largest single file)
3. **Discord**, 4. **Slack**, 5. **WhatsApp**, then remaining 25 one at a time.

Each platform port = one PR-sized unit: contract impl + real tests + doc update.

## Locked decisions (user approved @65)

1. **Placement** — NEW `vikram-gateway` crate. Daemon stays hive/scheduling; gateway is ingress→turn→egress.
2. **Fidelity** — FULL PORT with Rust-idiomatic internals. Every hermes module accounted for in this doc with
   `ported | merged-into-<x> | dropped because <why>`. Not a stripped basic version.
3. **Autonomy** — do not stop to ask the user; use own judgment, keep going.
4. Port one platform at a time; foundation first, then Telegram → Discord → Slack → WhatsApp → remaining 25.

## Findings to integrate (all 4 hermes research briefs — DONE)

- [x] platform adapter contract (base.py / event.py / shared_ingress / ADDING_A_PLATFORM.md)
- [x] boot / config / plugin registry
- [x] access policy / pairing / authz
- [x] delivery / media pipeline
- [ ] telegram specifics (8,726 LOC, 15 files, adapter.py 7,380 LOC, plugin.yaml captured) — after foundation

### Adapter contract (port skeleton)

- `trait PlatformAdapter` with exactly 4 required methods: `connect(is_reconnect) -> bool`,
  `disconnect()`, `send(chat_id, content, reply_to, metadata) -> SendResult`, `get_chat_info(chat_id) -> ChatInfo`.
- Documented required: `send_typing` (no-op default), `send_image`, `MAX_MESSAGE_LENGTH` (default 4096),
  `message_len_fn` (Telegram uses utf16_len), capability flags (splits_long_messages, supports_draft_streaming,
  send_path_degraded, supports_code_blocks, typed_command_prefix). The reference's
  `enforces_own_access_policy` / `authorization_is_upstream` flags were deliberately not ported —
  `access::authorize_source` is the single admission layer; adapters only mark adapter-verified
  facts on the event (today: Discord `member.roles` → `role_authorized` via `DISCORD_ALLOWED_ROLES`).
- Default surface (port as provided helpers, not required overrides): send_voice/video/document/image_file/animation,
  edit_message/delete_message, truncate_message (fence-aware), send_draft, approval API
  (`send_clarify`, `send_slash_confirm`, `send_exec_approval` — callback ids `cl:<id>:<idx>`, `appr:<id>:<choice>`, `sc:<choice>:<id>`).
- `MessageEvent`/`SessionSource`/`MessageType`/`ProcessingOutcome` models; `MessageHandler = Fn(MessageEvent) -> TurnReply`;
  `handle_message` = identity-first admission → dedup → burst-gate → busy-session queue else background turn;
  turn ends via `handler(event)` returning text, then `_extract_response_content` splits text vs `MEDIA:<path>` directives.
- Approvals bypass the agent turn: tap `/approve|deny` route directly to resolvers (vikram: prompt → EventBus → resolve, same shape as `vikram-daemon::runner` auto-refusing approvals).

### Invariants that MUST hold

Held and tested today: 1 (passive check vs active install split exists in `registry.rs`, though that
module is unused), 2 (`routing.rs`, byte-compatible key), 5 (`delivery.rs` `flood_not_before`),
6 (`partial_overflow` + `delivered_chunks`/`total_chunks`), 9 (`access.rs`, default-deny with
`authorize_source` on every inbound event).

Not held: 3 (config precedence is env + `.env` + `gateway.json` toggles; no yaml, no
`_enabled_explicit` marker), 4 (no multiplex), 7 (streamed finals do create ledger rows through the
same `send` path), 8 (no silent-narration suppression).

1. Two-phase plugin registration: bundled platforms register lazily via deferred loaders (no `plugins.enabled` required);
   user/project platforms require explicit `plugins.enabled` opt-in. passive `check_fn` never installs deps; active
   `ensure_deps_fn` may install at connect-time only. Conflation caused boot loops (#79812/#64674).
2. Session routing keys byte-compatible: `<ns>:<platform>:<chat_type>[:<scope_id if slack>][:<chat_id>][:<thread_id>][:<user>]`,
   ns = `agent:main` (default) / `agent:main~` (main profile) / `agent:<name>`. DMs isolate per chat_id; groups per user only if
   `group_sessions_per_user` and not shared thread.
3. Config precedence: env > config.yaml (top-level presence wins; `gateway.<key>` nested only if absent) > legacy `gateway.json` > defaults.
   `_enabled_explicit` marker is load-bearing.
4. Multiplex (`multiplex_profiles`) unset = never multiplex.
5. Flood control: adapters return `flood_control:<seconds>` instead of sleeping; the ledger owns the wait (`flood_not_before`).
6. `partial_overflow` contract: `SendResult` must carry `partial_overflow` + `delivered_chunks`/`total_chunks` — never re-send the whole message.
7. Streamed finals do NOT create ledger obligations (last streamed frame is the ACK).
8. Silent narration suppression (`*(silent)*`, 🔇, bare `.`) unless metadata job_id — anti bot-loop guard.
9. Default-deny access; a DM policy of `open` at boot is refused unless explicit allow-all.

### Module → Rust mapping (foundation pass)

| hermes module | Rust (vikram-gateway) |
|---|---|
| `event.py` (MessageEvent/MessageType/SessionSource models) | `event.rs` |
| `platforms/base.py` contract + capability flags + defaulted helpers | `platform.rs` (trait + defaults) + `helpers.rs` (fence-aware chunker, split_markdown_atoms) |
| `platforms/delivery.py` (DeliveryRouter/DeliveryTarget) + `delivery_ledger.py` | `delivery.rs` (router + ledger over its own `gateway_state.db`) |
| `delivery_ledger.py` states pending→attempting→delivered/failed→abandoned, MAX_ATTEMPTS=3, 24h stale, flood_not_before | ledger states + `MAX_ATTEMPTS`, `STALE_RECLAIM_AFTER_SECS`, `flood_not_before` in `delivery.rs` |
| `media_cache.py` / `media_fetch/policy/repair.py` / docker path translation | `media_fetch.rs` (http(s)-only fetch, magic-byte sniff, 4×10 MiB, SSRF guard). The 128 MiB on-disk media cache and `MEDIA:` directive parser were **not** ported |
| `platform_registry.py` / `platform_activation.py` / plugins_discovery | `registry.rs` (PlatformEntry, deferred register, activation predicate, check_fn/ensure_deps_fn split) — activation is wired: `gateway_config::platform_registry()` + `platform_gate` in `gateway.rs` consult `is_activated` for every built-in; deferred `load`/`connect` is not (built-ins construct eagerly) |
| `config.py` / `config_loader.py` precedence + `bridge_toplevel_keys` + validation | `crates/vikram-cli/src/gateway_config.rs` (env > `.env` > `gateway.json` toggles). The yaml > json > defaults chain was not ported — this port is env-only |
| `access_policy_mixin.py` / `authz_mixin.py` (two-layer: adapter own-policy + central union) | `access.rs` (default-deny, truthy set {true,1,yes}, ENV_ALLOWLIST parse w/ `*` wildcard) |
| `pairing.py` (JSON store, salted hash, 0600, lock, per-platform pending/approved) | `pairing.rs` |
| `session.py` build_session_key | `routing.rs` (byte-compatible key builder + `gateway_routing`-style persistence model) |
| `bot_loop_guard.py` | **not implemented** — no module, no caller, no test |
| `dead_targets.py` | **not implemented** — no module. Permanent error kinds (`forbidden`, `not_found`) exist in the ledger, but there is no whole-chat skip list |
| approvals → resolve path | reuse vikram `EventBus` approval flow; the gateway is headless and auto-refuses anything needing a human |
| stream_consumer.py / rich_sent_store.py / message_timestamps.py | **not implemented** as modules. Draft streaming exists per adapter (`send_draft`), with no separate stream consumer or sent-message store |

Deferred/dropped (decide at integration time): multiplex profile routing, shared ingress (/p/<profile>),
rich_sent_store, api_server + webhook + msgraph builtins, tui_gateway/cron coupling, voice/TTS — all
still accounted for, not yet built. The silent-narration suppression invariant (`*(silent)*`, 🔇,
bare `.`) was also never ported; the gateway does not filter those replies.

Deferred/dropped (decide at integration time): multiplex profile routing, shared ingress (/p/<profile>), rich_sent_store,
api_server + webhook + msgraph builtins, tui_gateway/cron coupling, voice/TTS — all still accounted for, not yet built.

### Plugin manifest format (captured from telegram)

`.hermes-plugin/plugin.yaml` → `kind: platform`, `name`, `label`, `version`, `requires_env`/`optional_env`
(name/description/prompt/password), stored under `~/.hermes/plugins/<name>/`; bundled ones live in `plugins/platforms/<name>/`.

## Checks that decide done (vikram standard)

```bash
cd /home/himanshu/Desktop/VIKRAM-CLI
cargo check --workspace --all-targets   # zero warnings
cargo test  --workspace                 # zero failed
cargo install --path crates/vikram-cli --force
```
