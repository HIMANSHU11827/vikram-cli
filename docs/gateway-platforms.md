# Gateway platform port — A-to-Z inventory

> **Implemented** — 27 real `PlatformAdapter` impls plus A2A's own JSON-RPC engine in `crates/vikram-gateway/src/platforms/`; all 28 platforms are constructed by `vikram gateway` from environment credentials, with the host wiring in `crates/vikram-gateway-host/src/gateway.rs` and the operator/spec surface in `crates/vikram-gateway-host/src/gateway_config.rs`. The adapter crate itself has no runtime dependency.
> Verified against `101895d` on 2026-11-27.

Source of truth: `~/.hermes/hermes-agent/plugins/platforms/` (27 adapters). This file records what
each platform actually is, measured from that source, and the port state in
`crates/vikram-gateway/src/platforms/`.

**`registry.rs`** — the lazy registration / deferred-loader / activation-predicate machinery ported
from `platform_registry.py` — answers activation *and* loading: `gateway_config::platform_registry()`
registers one bundled `PlatformEntry` per `PlatformSpec` (required env vars included) plus one entry
per discovered `platform.json` manifest, and every platform gate in `gateway::run` consults
`is_activated` through an `ActivationContext` built from the `gateway.json` toggles. Built-in
entries keep honest failing loaders — their adapters are constructed eagerly (async connects and
concrete webhook types a `dyn PlatformAdapter` loader cannot express). Manifest platforms are the
real deferred-loader case: `registry.connect` builds a [`WebhookBridgeAdapter`](../crates/vikram-gateway/src/platforms/bridge.rs)
from the manifest at connect time, gated by the user/project opt-in predicate, and `gateway::run`
registers its ingress route from the same config.

At startup `gateway_config::load_process_env()` seeds `$VIKRAM_HOME/.env` into the process
environment (non-empty process values win) so adapters reading `std::env` directly — Matrix E2EE/media
settings, DingTalk's OpenAPI endpoint, Weixin's account store — see the same values as
`gateway_config::env`, which resolves process env first and then the dotenv file. `PlatformSpec`
supports `any_of` alternative-credential groups: Slack (`SLACK_APP_TOKEN` or `SLACK_SIGNING_SECRET`),
Weixin (`WEIXIN_TOKEN` or a saved QR-login account), A2A (`A2A_TOKEN` or `A2A_PEER_TOKENS`) and Raft
(`RAFT_PROFILE` or `RAFT_BRIDGE_TOKEN`). `missing()` separates missing credentials from
`GATEWAY_WEBHOOK_BIND`, and Slack Socket Mode (`SLACK_APP_TOKEN` set) does not require the webhook
bind.

Remaining gateway work is tracked in [`docs/roadmap.md`](roadmap.md). Of what this line originally
listed, cards, reactions and polls have since landed; voice notes, message batches and A2A streaming
have not.

Measurement: file counts and Python LOC from the source tree; inbound transport classified by the
libraries and loop shapes the adapter uses; limits from the adapter's own
`MAX_MESSAGE_LENGTH`/`max_message_length`; auth keys from each `plugin.yaml`.

## Shared contract

Every adapter implements `PlatformAdapter` (`crates/vikram-gateway/src/platform.rs`) against the
frozen `Transport` seam (`src/transport.rs`): build an `HttpRequest`, receive an `HttpResponse`.
That is what makes every adapter testable offline with a mock transport. Chunking is
`helpers::truncate_message` (fence-aware); retries belong to `delivery::DeliveryLedger`; access
decisions belong to `access::authorize_source`; chat/thread → session keys belong to `routing`.
Every inbound platform event passes `authorize_source` before it can reach the runtime —
default-deny. Allow remote senders with `GATEWAY_ALLOW_ALL_USERS=true`, `GATEWAY_ALLOWED_USERS`,
per-platform `<PLATFORM>_ALLOWED_USERS` / `<PLATFORM>_ALLOW_ALL_USERS` / `<PLATFORM>_GROUP_ALLOWED_CHATS`
/ `<PLATFORM>_ALLOW_BOTS`, Discord guild role ids via `DISCORD_ALLOWED_ROLES` (comma-separated;
a `member.roles` hit marks the event adapter-verified and skips the allowlists), or pairing
approvals stored under `$VIKRAM_HOME/pairing`.

## Inventory

| # | Platform | Hermes LOC | Inbound | Auth env (prefix) | Outbound base | Limit | Port state |
|---|---|---|---|---|---|---|---|
| 1 | telegram | 8,726 | long poll / webhook | `TELEGRAM_BOT_TOKEN` | `api.telegram.org` | 4096 | **ported** (61 tests) |
| 2 | discord | 9,206 | gateway WS / REST | `DISCORD_BOT_TOKEN` | `discord.com/api/v10` | 2000 | **ported** (59 tests) |
| 3 | slack | 7,847 | socket mode / webhook | `SLACK_BOT_TOKEN`, `SLACK_APP_TOKEN` | `slack.com/api` | 4000 per chunk | **ported** (69 tests) |
| 4 | feishu | 5,721 | WS / webhook | `FEISHU_APP_ID/SECRET` | `open.feishu.cn`, `accounts.larksuite.com` | 8000 | **ported** (56 tests) |
| 5 | yuanbao | 4,043 | WS / webhook | `YUANBAO_APP_ID`, `YUANBAO_APP_SECRET`, `YUANBAO_BOT_ID` | `bot.yuanbao.tencent.com` | — | **ported + wired** (50 tests, hand-written protobuf) |
| 6 | matrix | 3,537 | client sync loop | `MATRIX_HOMESERVER`, `MATRIX_ACCESS_TOKEN` | homeserver `/_matrix/client/v3` | 8000 | **ported** (43 tests) |
| 7 | photon | 3,059 | webhook / sidecar | `PHOTON_SIDECAR_URL`, `PHOTON_SIDECAR_TOKEN` | sidecar (`/inbound` NDJSON) | 8000 | **ported + wired** (28 tests) |
| 8 | qqbot | 2,838 | WS / webhook | `QQ_BOT_APP_ID`, `QQ_BOT_SECRET` | `api.sgroup.qq.com` | 4000 | **ported + wired** (76 tests, gateway WS + Ed25519 webhook) |
| 9 | google_chat | 2,585 | webhook | `GOOGLE_CHAT_SERVICE_ACCOUNT_JSON` | `chat.googleapis.com/v1` | 4000 | **ported** (22 tests, webhook mode) |
| 10 | buzz | 2,244 | relay WS / HTTP | `BUZZ_RELAY_URL`, `BUZZ_PRIVATE_KEY` | relay | — | **ported + wired** (46 tests, BIP-340 via k256) |
| 11 | wecom | 2,171 | WS / callback | `WECOM_BOT_ID`, `WECOM_SECRET` | `wss://openws.work.weixin.qq.com` | 4000 | **ported** (38 tests) |
| 12 | a2a | 2,115 | HTTP server / webhook | `A2A_TOKEN` | own host/port | — | **ported** (20 tests, engine + `/a2a`) |
| 13 | signal | 1,658 | `signal-cli` REST | `SIGNAL_HTTP_URL`, `SIGNAL_ACCOUNT` | local signal-cli HTTP | 8000 | **ported** (34 tests) |
| 14 | whatsapp | 1,545 | Baileys bridge (HTTP) | `WHATSAPP_ENABLED` | `127.0.0.1:3000` bridge | 4096 | **ported** (37 tests) |
| 15 | whatsapp_cloud | 1,538 | webhook | `WHATSAPP_CLOUD_*` | `graph.facebook.com` | 4096 | **ported** (30 tests) |
| 16 | weixin | 1,465 | poll / callback | `WEIXIN_ACCOUNT_ID`, `WEIXIN_TOKEN` | `ilinkai.weixin.qq.com` | 2000 | **ported** (70 tests; QR login API, persistent context tokens, `.silk` voice item) |
| 17 | dingtalk | 1,061 | stream WS / webhook / OpenAPI | `DINGTALK_CLIENT_ID/SECRET` | `api.dingtalk.com`, `oapi.dingtalk.com` | 20000 | **ported + wired** (stream mode; AI Cards / emotions / OpenAPI helper; `dingtalk.rs` robot webhook wired as `dingtalk_robot`) |
| 18 | email | 1,055 | IMAP poll + SMTP | `EMAIL_ADDRESS`, `EMAIL_SMTP_HOST` | SMTP/IMAP | 50 (subject preview) | **ported + wired** (25 tests; TLS + CLI) |
| 19 | teams | 1,033 | Bot Framework webhook | `TEAMS_CLIENT_ID/SECRET` | `login.microsoftonline.com`, `api.botframework.com` | 28000 | **ported** (50 tests) |
| 20 | line | 1,001 | webhook | `LINE_CHANNEL_ACCESS_TOKEN/SECRET` | `api.line.me/v2/bot` | 5000/bubble | **ported** (40 tests) |
| 21 | mattermost | 776 | WS / REST | `MATTERMOST_URL`, `MATTERMOST_TOKEN` | `MATTERMOST_URL/api/v4` | 4000 | **ported** (40 tests) |
| 22 | bluebubbles | 758 | webhook | `BLUEBUBBLES_SERVER_URL`, `BLUEBUBBLES_PASSWORD` | iMessage bridge | — | **ported** (34 tests) |
| 23 | simplex | 722 | WS | `SIMPLEX_WS_URL` | local simplex-chat WS | 8000 | **ported** (19 tests) |
| 24 | irc | 622 | IRC socket | `IRC_SERVER`, `IRC_CHANNEL`, `IRC_NICKNAME` | IRC server | 450 | **ported** (8 tests, plain TCP) |
| 25 | raft | 590 | local process | `RAFT_BRIDGE_TOKEN`, `RAFT_PROFILE` | local HTTP wake bridge | — | **ported + wired** (36 tests, wake-only) |
| 26 | ntfy | 384 | HTTP publish/poll | `NTFY_TOPIC`, `NTFY_SERVER_URL` | `ntfy.sh` | 4096 | **ported** (21 tests) |
| 27 | sms | 385 | Twilio webhook | `TWILIO_ACCOUNT_SID/AUTH_TOKEN` | `api.twilio.com/2010-04-01` | 1600 (~10 segments) | **ported** (22 tests) |

## Port order (by value and by shared machinery)

1. **Batch 1 (running):** telegram, discord, slack. These three cover the three common shapes —
   long-poll JSON, REST-with-bot-token, and Web-API-with-`ok:false` bodies.
2. **Batch 2:** whatsapp_cloud (Graph API), matrix (client sync), mattermost (REST + WS).
3. **Batch 3:** signal (signal-cli REST), bluebubbles (REST webhook), ntfy (trivial HTTP).
4. **Batch 4:** feishu, dingtalk, wecom, weixin (China-region suites, shared token refresh).
5. **Batch 5:** google_chat, teams, line, qqbot, yuanbao, a2a, buzz, simplex, irc, email, sms, raft,
   photon.

## Functionality every port must carry

For each platform, the Rust adapter must provide, or explicitly report as unsupported with the
platform's reason:

- connect / disconnect lifecycle, including reconnect semantics;
- text send with the platform's own length budget and chunking;
- reply/thread anchoring where the platform has it;
- typing indicator where available;
- media send (image/document) where available;
- edit / delete where available;
- chat metadata (`get_chat_info`) with a real `chat_type` for routing;
- error taxonomy mapped onto `SendResult::error_kind` (`too_long`, `bad_format`, `forbidden`,
  `not_found`, `rate_limited`, `transient`, `unknown`) and `retryable`/`retry_after`;
- inbound parsing into `MessageEvent` (text, captions, media, reply context, update ids);
- the platform's auth/signature verification for webhook-shaped platforms.

## User-defined webhook platforms (`platform.json`)

Any chat surface that can POST JSON and run a send command or endpoint can become a gateway
platform without a Rust adapter. Drop a directory containing `platform.json` in either discovery
root:

- `$VIKRAM_HOME/platforms/<name>/` — user install
- `./.vikram/platforms/<name>/` — project-local (shadows a user manifest of the same name)

Both sources are **opt-in**: the platform stays inactive until `vikram gateway enable <name>`
puts it in the toggle set (the registry's `plugins.enabled`-style predicate). `vikram gateway
list` shows discovered platforms with their source and missing variables.

```json
{
  "name": "mychat",
  "label": "My Chat",
  "required_env": ["MYCHAT_TOKEN"],
  "webhook": {
    "path": "/hooks/mychat",
    "token_env": "MYCHAT_HOOK_TOKEN"
  },
  "events": {
    "chat_id": "conversation.id",
    "text": "message.text",
    "user_id": "user.id",
    "user_name": "user.display",
    "message_id": "message.id",
    "chat_name": "conversation.name",
    "chat_type": "conversation.kind",
    "media_urls": "attachments.urls"
  },
  "send": {
    "command": ["mycli", "send", "--to", "{chat_id}", "--text", "{text}"]
  }
}
```

- `webhook.path` — the ingress route (must start with `/`; registered on the webhook listener,
  so `GATEWAY_WEBHOOK_BIND` must be set for events to arrive).
- `webhook.token_env` — optional env var holding the shared secret. Callers present it as
  `?token=`, an `x-webhook-token` header, or `Authorization: Bearer <token>`; comparison is
  constant-time and an unset/empty env var fails closed. Omit for an open route.
- `events` — dotted-path mappings into the POSTed JSON (single object or array). `chat_id` and
  `text` are required; scalars stringify, objects/arrays are rejected. Unmapped optional
  fields stay `None`.
- `send` — exactly one of:
  - `url` — POSTs `{"chat_id","text"}` JSON; optional literal `headers` map.
  - `command` — argv template run unsandboxed (it is the operator's own bridge); `{chat_id}`
    and `{text}` substitute per element. Non-zero exit fails the send with stderr.
- A manifest with no `send` still receives events; sends refuse honestly.

Inbound media is limited to URL strings listed by `events.media_urls`; there is no upload path
beyond what `send.command`/`send.url` implement yourself.

## Deliberate differences from hermes

- No Python plugin loader: bundled adapters are Rust modules registered in `platforms/mod.rs`.
  Third-party platforms arrive as `platform.json` webhook bridges (above) — HTTP in, HTTP or
  command out — not as compiled `PlatformAdapter`s; a native-code plugin ABI remains future work.
- No hidden global state: tokens are constructor arguments, so one process can run two accounts of
  the same platform without environment collisions.
- No inline sleeps for rate limits: adapters return `retryable` + `retry_after` and the delivery
  ledger owns the wait.

## Transport verbs (fixed after the first ports)

The first adapter pass exposed only `GET`/`POST`, which forced Matrix to send writes as
`POST + X-HTTP-Method-Override: PUT` and forced Discord/Mattermost to refuse edits. `transport.rs`
now exposes `Get`, `Post`, `Put`, `Patch`, `Delete` plus `put_json`/`patch_json`, and all three
adapters use the real verb. Any future adapter must use the real verb rather than a workaround.

## Platform status

All 28 platforms in the inventory are implemented and reachable from `vikram gateway` (27 implement
`PlatformAdapter`; A2A is its own JSON-RPC engine on `/a2a`). "Wired" is precise here:
`crates/vikram-gateway` has no `vikram-runtime` dependency (its `Cargo.toml` says so and explains
why), so the crate owns wire protocols and `vikram-gateway-host` owns the turn loop. The three that once waited
on a transport capability now have one:

| Platform | Needed | What landed |
|---|---|---|
| yuanbao | `wss://` + protobuf | binary frames on the `Socket` seam and a hand-written protobuf codec |
| buzz | `wss://` + secp256k1 | `k256`/BIP-340 signing over the WebSocket relay |
| raft | inbound server adapter | the same webhook-ingress shape a2a uses (`/wake`, `/activity`, `/activity/drain`, `/health`) |

Email is ported and wired: `TlsLineSocket` (rustls + webpki roots) supplies the encrypted stream, and
`vikram gateway` configures SMTP/IMAP from the environment.

The `Socket` seam supports both `ws://` and `wss://` (rustls) and plain TCP.

## Host loop and the `vikram gateway` command

`host.rs` turns an adapter into a running pipeline:

```
next_events() -> handler(event) -> send(chat_id, reply_text)
```

`host::serve(platform, handler, stop)` owns the loop; a read error is counted and retried after a
short pause, and empty polls pause briefly so a non-blocking transport cannot spin. Wrappers own
each adapter's cursor: `TelegramPlatform` (update offset), `NtfyPlatform` / `WeixinPlatform` (sync
cursor), `SignalPlatform`, `SimplexPlatform`, `IrcPlatform`. `QqBotPlatform` instead drives a
long-lived `QqBotGateway` WebSocket, reconnecting with backoff/resume itself and handing normalized
dispatches to the host loop; clean shutdown drops the socket via a close handshake. `SlackPlatform`
(Socket Mode) drives the Slack websocket adapter and closes its socket on shutdown;
`DingTalkStreamPlatform` exposes the stream's card/emotion/OpenAPI surface, replies through the
card-first/webhook-fallback path, and disconnects (finalizing open cards) on shutdown.
`GatewayPlatform::shutdown()` defaults to a no-op, `ReconnectablePlatform` delegates it to its current
inner platform, and `gateway::run` calls it for every configured platform at exit. Typing indicators
go through `supports_typing`/`send_typing`/`stop_typing`, which also delegate across reconnects.

Slack runs in Socket Mode when `SLACK_APP_TOKEN` is set (`SLACK_BOT_TOKEN` + `SLACK_APP_TOKEN`;
optional `SLACK_SIGNING_SECRET`, `SLACK_API_BASE`): the adapter authenticates and opens the websocket,
no `GATEWAY_WEBHOOK_BIND` is needed, and the `/slack` webhook route is not registered. Without an app
token, signed Events API webhook mode uses `SLACK_SIGNING_SECRET` and the webhook listener. Both paths
use the same adapter for sends.

`vikram gateway` builds whatever the environment configures, starts one turn per event (session
per chat, headless/unattended posture), and sends the turn's final text back. It also has an
operator surface the table below does not describe: `vikram gateway list|enable|disable|add|check`
(`gateway_config.rs`) — `list` shows each platform's toggle state and the variables it still needs,
`add` scaffolds a platform's variables into `$VIKRAM_HOME/.env` with the secret prompts masked, and
`check` verifies credentials with the cheapest live call each API offers.

| Variable | Platform |
|---|---|
| `TELEGRAM_BOT_TOKEN` (+ optional `TELEGRAM_API_BASE` for a mirror/local Bot API) | Telegram |
| `DISCORD_BOT_TOKEN` (+ `DISCORD_API_BASE`, `DISCORD_GATEWAY_URL`, `DISCORD_ALLOWED_ROLES`) | Discord (REST send + gateway socket) |
| `SLACK_BOT_TOKEN` + (`SLACK_APP_TOKEN` for Socket Mode, or `SLACK_SIGNING_SECRET` for signed webhook mode) (+ `SLACK_API_BASE`) | Slack |
| `SIGNAL_HTTP_URL` + `SIGNAL_ACCOUNT` | Signal (`signal-cli-rest-api`) |
| `NTFY_TOPIC` (+ `NTFY_SERVER_URL`, `NTFY_TOKEN`) | ntfy |
| `WEIXIN_ACCOUNT_ID` + (`WEIXIN_TOKEN` or a saved QR-login account) (+ `WEIXIN_BASE_URL`) | Weixin |
| `SIMPLEX_WS_URL` | SimpleX (`ws://` or `wss://`) |
| `IRC_SERVER` + `IRC_NICKNAME` (+ `IRC_PORT`, `IRC_CHANNEL`) | IRC |
| `MATRIX_HOMESERVER` + `MATRIX_ACCESS_TOKEN` (+ optional `MATRIX_E2EE_MODE`, `MATRIX_ENCRYPTION`, `MATRIX_MAX_MEDIA_BYTES`, applied by the host to the initial adapter and reconnect rebuilds) | Matrix |
| `WHATSAPP_BRIDGE_URL` | WhatsApp (local Baileys bridge) |
| `WECOM_BOT_ID` + `WECOM_SECRET` (+ `WECOM_WEBSOCKET_URL`, `WECOM_DEVICE_ID`) | WeCom |
| `MATTERMOST_URL` + `MATTERMOST_TOKEN` + `MATTERMOST_CHANNEL_ID` | Mattermost |
| `EMAIL_FROM`, `EMAIL_SMTP_HOST`, `EMAIL_IMAP_HOST` (+ `EMAIL_SMTP_PORT`, `EMAIL_IMAP_PORT`, `EMAIL_TLS`, `EMAIL_USERNAME`, `EMAIL_PASSWORD`, `EMAIL_MAILBOX`) | Email |
| `PHOTON_SIDECAR_URL`, `PHOTON_SIDECAR_TOKEN` | Photon (NDJSON `/inbound`) |
| `RAFT_BRIDGE_TOKEN` (+ `RAFT_RUNTIME_SESSION`, `RAFT_PATH`, `RAFT_HOST`, `RAFT_PORT`) | Raft (wake-only bridge) |
| `YUANBAO_APP_ID`, `YUANBAO_APP_SECRET` (+ `YUANBAO_BOT_ID`, `YUANBAO_WS_URL`, `YUANBAO_API_DOMAIN`) | Yuanbao (protobuf over WS) |
| `BUZZ_RELAY_URL`, `BUZZ_PRIVATE_KEY` (hex or `nsec1…`) | Buzz (Nostr relay) |
| `DINGTALK_CLIENT_ID`, `DINGTALK_CLIENT_SECRET` (+ optional `DINGTALK_OPENAPI_ENDPOINT`, `DINGTALK_CARD_TEMPLATE_ID`, `DINGTALK_ROBOT_CODE`, `DINGTALK_AUTO_REACTIONS`) | DingTalk Stream Mode (AI Cards, card callbacks, reactions, OpenAPI; see the DingTalk section) |
| `DINGTALK_ACCESS_TOKEN` (+ `DINGTALK_ROBOT_SECRET`, `DINGTALK_API_BASE`, `DINGTALK_CALLBACK_TOKEN`) | DingTalk custom robot (webhook send + enterprise callback) |
| `QQ_BOT_APP_ID`, `QQ_BOT_SECRET` | QQ Bot (gateway WebSocket; optional `/qqbot` webhook when `GATEWAY_WEBHOOK_BIND` is set and the secret is the 32-byte signing seed) |
| `BLUEBUBBLES_SERVER_URL`, `BLUEBUBBLES_PASSWORD` | BlueBubbles (iMessage server) |
| `WHATSAPP_CLOUD_ACCESS_TOKEN`, `WHATSAPP_CLOUD_PHONE_NUMBER_ID`, `WHATSAPP_CLOUD_APP_SECRET`, `WHATSAPP_CLOUD_VERIFY_TOKEN` | WhatsApp Cloud API |
| `TWILIO_ACCOUNT_SID`, `TWILIO_AUTH_TOKEN`, `TWILIO_FROM_NUMBER`, `TWILIO_WEBHOOK_URL` | Twilio SMS |

Verified end-to-end against a local Bot API double: `getUpdates` → runtime turn → `sendMessage`
with the model's reply (MarkdownV2-escaped). Platforms without credentials are reported by name and
skipped; when none are configured the command says exactly which variables are missing.

## Webhook ingress

`ingress.rs` is a small HTTP/1.1 listener for platforms that push instead of poll: exact-path
routing, `Content-Length` bodies, 405 for non-POST, 413 for oversized bodies. A route handler does
its own verification before parsing. `WebhookPlatform` turns the routed events into the same
`GatewayPlatform` stream the polled adapters use, so the host loop and session mapping are shared.

Run it with `GATEWAY_WEBHOOK_BIND=host:port`:

| Route | Variables | Verification |
|---|---|---|
| `/feishu` | `FEISHU_APP_ID`, `FEISHU_APP_SECRET`, `FEISHU_VERIFICATION_TOKEN` or `FEISHU_ENCRYPT_KEY` (+ `FEISHU_API_BASE`) | `verify_and_decode_webhook`: 1 MiB raw-body cap (413); plaintext `header.token` or encrypted `{"encrypt":…}` envelope (AES-256-CBC with `FEISHU_ENCRYPT_KEY`); signature headers (`X-Lark-Request-Timestamp`/`Nonce`/`Signature`) checked when a key is configured; `url_verification` challenge answered only after authentication; auth failures 403, malformed/decryption failures 400; dedup on the decoded event JSON |
| `/line` | `LINE_CHANNEL_ACCESS_TOKEN`, `LINE_CHANNEL_SECRET` | `X-Line-Signature` HMAC-SHA256 over the raw body |
| `/slack` (only without `SLACK_APP_TOKEN`) | `SLACK_BOT_TOKEN`, `SLACK_SIGNING_SECRET` (+ `SLACK_API_BASE`) | `X-Slack-Signature` `v0=` HMAC-SHA256 over `v0:{timestamp}:{body}`; `url_verification` challenge answered |
| `/a2a` | `A2A_TOKEN` or `A2A_PEER_TOKENS` | JSON-RPC 2.0; `message/send` returns a submitted task, the reply is visible via `tasks/get`; bearer token required (403 when unset) |
| `/.well-known/agent.json` (GET) | none | serves the A2A agent card |
| `/google_chat` | `GOOGLE_CHAT_WEBHOOK_URL`, `GOOGLE_CHAT_PROJECT_NUMBER` | Google-signed JWT (`Authorization`), aud = project number |
| `/teams` | `TEAMS_TENANT_ID`, `TEAMS_CLIENT_ID`, `TEAMS_CLIENT_SECRET` | Bot Framework JWT (`Authorization`), aud = client id; after auth, a bounded 1 MiB JSON parse reads the activity's `serviceUrl` and `verify_request_for_service_url` binds the token's `serviceurl` claim (when present) and checks the connector host allowlist; missing/unsafe `serviceUrl` fails closed |
| `/qqbot` (optional) | `QQ_BOT_APP_ID`, `QQ_BOT_SECRET` | Ed25519 (`X-Signature-Ed25519` over `X-Signature-Timestamp` + body); the secret must be the 32-byte signing seed |
| `/wake`, `/activity`, `/activity/drain`, `/health` | `RAFT_BRIDGE_TOKEN` | Raft bridge token (`x-raft-bridge-token`); `/health` unauthenticated |
| `/bluebubbles` | `BLUEBUBBLES_PASSWORD` | server password via `?password=` or `x-password` |
| `/whatsapp_cloud` (GET/POST) | `WHATSAPP_CLOUD_APP_SECRET`, `WHATSAPP_CLOUD_VERIFY_TOKEN` | Meta hub challenge + `X-Hub-Signature-256` |
| `/sms` (POST) | `TWILIO_AUTH_TOKEN`, `TWILIO_WEBHOOK_URL` | `X-Twilio-Signature` over the public URL + form params |
| `/dingtalk_robot` (POST) | `DINGTALK_CALLBACK_TOKEN` | shared secret via `?token=` or `x-dingtalk-token` (callback signing needs enterprise app credentials a robot token lacks; the route refuses when unset) |

Verified end-to-end for Feishu, Slack and A2A: webhook POST (signed for Slack) → runtime turn → the
platform send API containing the model's reply; for A2A, `message/send` → `tasks/get` shows the
completed task with the reply as an artifact. (Manual verification at the time; no end-to-end
harness for it is checked in, so this is not reproducible from the repo — the checked-in tests are
adapter-level against the `Transport` seam.)

JWT-signed webhook routes are implemented, not withheld: `jwt.rs` verifies RS256/ES256 over the
compact JWS against the platform's JWKS with `aud`/`iss`/`exp` rules, and `/google_chat` (aud =
project number) and `/teams` (Bot Framework JWT) both call `verify_request` and answer 403 on a bad
token. `/teams` additionally parses the body after authentication and calls
`verify_request_for_service_url`, so an activity cannot route a reply through a connector URL the
verified token does not authorize. `/qqbot` verifies the Ed25519 webhook signature from the 32-byte
secret seed.

Slack Socket Mode is the alternate inbound path: setting `SLACK_APP_TOKEN` makes the host connect the
Slack adapter's websocket (`SlackPlatform`), skips `/slack` registration, and does not require
`GATEWAY_WEBHOOK_BIND`; without the app token, signed webhook mode still uses the listener.

QQ Bot does not need the webhook listener for inbound events: `QqBotPlatform` drives the official
gateway WebSocket (access-token + `/gateway` discovery, Hello → Identify/Resume, 80 % heartbeat
cadence with ACK watchdog, reconnect/backoff, 4004 token refresh, 4006/4007/49xx session reset and
fatal close-code stop), normalizing dispatch frames through the same adapter. When
`GATEWAY_WEBHOOK_BIND` is also set and `QQ_BOT_SECRET` is the 32-byte signing seed, `/qqbot`
stays registered as a second inbound path sharing the adapter's message-id dedup, so configs that
need both modes keep both.


## Outbound media (18th pass)

`PlatformAdapter::send_media(chat_id, &OutboundMedia, reply_to)` carries images, video, audio and
documents. Implemented end-to-end for:

- **Telegram** — `sendPhoto`/`sendVideo`/`sendAudio`/`sendDocument`, multipart bytes or URL passthrough, caption cap 1024.
- **Discord** — multipart `payload_json` + `files[0]`, reply reference, 25 MiB cap.
- **Matrix** — `POST /_matrix/media/v3/upload` then `PUT …/send/m.room.message/{txn}`, reply relation, 100 MiB cap.
- **Slack** — `files.getUploadURLExternal` → upload → `files.completeUploadExternal`, comment/thread, 20 MiB cap.
- **Feishu** — `im/v1/images` or `im/v1/files` upload, then `im/v1/messages` with the returned key.
- **WhatsApp Cloud** — `/{phone}/media` upload → `messages` with `id` or `link`, per-kind captions and Meta size caps.
- **Mattermost** — `/api/v4/files` upload → `/api/v4/posts` with `file_ids`, `root_id`.
- **Email** — MIME `multipart/mixed` with base64 attachments and 76-char wrapping.
- **Signal** — inline `base64_attachments` (or staged file paths), caption, quote, 100 MB cap.
- **BlueBubbles** — `/api/v1/message/attachment` multipart, voice flag, caption follow-up.
- **Photon** — `/send-attachment` with a staged temp path, `voice`/`attachment` kind.
- **WhatsApp bridge** — `/send-media` with a staged temp path, per-kind caps.
- **LINE** — URL-only image/video/audio messages, preview URL, caption follow-up, HTTPS/length checks.
- **WeCom** — `aibot_upload_media_init` → 512 KiB chunks → `finish`, then the media message; 2/10/20 MB caps and file downgrades.
- **DingTalk** — URL images as markdown; local uploads refused (webhook has no media API). The OpenAPI helper can resolve `downloadCode` to a URL (`POST /v1.0/robot/messageFiles/download`), but the host does not yet wire inbound media resolution or local caching.
- **QQ Bot** — `POST .../files` with `url`, then a media message (`msg_type 7`); bytes need the chunked uploader and are refused.
- **Weixin** — `ilink/bot/getuploadurl` → AES-128-ECB CDN upload → media item with `encrypt_query_param` and base64 AES key. An existing `.silk` document uses the native `voice_item` (`media_type` 4, `encode_type` 6, `sample_rate` 24000, `bits_per_sample` 16, `playtime` 0) with no encoding step; audio stays a file attachment.
- **Teams** — message activity with `attachments[{contentType, contentUrl}]`; bytes become `data:` URIs, 28 MB cap.
- **Yuanbao** — `genUploadInfo` credentials → q-sign HMAC-SHA1 PUT to COS → `TIMImageElem`/`TIMFileElem` message body. URL media uses the response `Content-Type` (parameters stripped and validated before the PUT), falling back to the filename extension when absent, invalid or `application/octet-stream`.

The remaining adapters inherit the trait default, which returns a typed `bad_format` failure — it never
pretends media was delivered. `GatewayPlatform::send_media` delegates for the three host wrappers above.
URL-backed media is downloaded through the SSRF/scheme/redirect/size-guarded byte transport and then
sent through the adapter's native upload path. On download failure, adapters follow their reference
behavior: a text-link fallback for Discord, Slack, BlueBubbles, Photon, Mattermost, WhatsApp bridge,
WeCom, Feishu and Weixin; a typed failure for Signal, SimpleX and Yuanbao; and a redacted notice for
Matrix image failures. The remaining adapters still inherit the typed refusal default.


## DingTalk Stream AI Cards, callbacks, and emotions (parity pass)

Ported from the Hermes DingTalk reference (`NousResearch/hermes-labs-plugins@49f0c0f`, `dingtalk/adapter.py`,
SDK `dingtalk-stream==0.24.3` / `alibabacloud_dingtalk` wire contracts) into
`crates/vikram-gateway/src/platforms/dingtalk_stream.rs` and the new
`crates/vikram-gateway/src/platforms/dingtalk_openapi.rs` helper (loaded via `#[path]` from the stream
module, re-exported publicly). The host wiring now reads the stream's optional settings and exposes
the stream surface (see “Host wiring” below).

- **Access token:** `DingTalkOpenApi` fetches `POST {base}/v1.0/oauth2/accessToken` with
  `{"appKey": client_id, "appSecret": client_secret}`, caches `accessToken` for
  `expireIn - 300 s` (`stream.py:201-230`), sends `x-acs-dingtalk-access-token` on OpenAPI calls, and
  drops the cache on a 401 / token-code failure before the next call retries the fetch. Base defaults to
  `https://api.dingtalk.com` and honours `DINGTALK_OPENAPI_ENDPOINT`; `robot_code` defaults to
  `client_id`. Errors carry `error_kind` (`bad_format`, `forbidden`, `not_found`, `rate_limited`,
  `transient`, `unknown`) with retryability/`retry_after`, a 15 s per-request deadline, and redacted
  `access_token=`/JSON token/secret text.
- **AI Cards:** create (`POST /v1.0/card/instances`), deliver (`POST /v1.0/card/instances/deliver`:
  group `dtv1.card//IM_GROUP.{conversationId}` + `robotCode`, DM `dtv1.card//IM_ROBOT.{senderStaffId}` +
  `spaceType: IM_ROBOT`), and stream/finalize (`PUT /v1.0/card/streaming`, fresh UUID `guid`,
  `key: "content"`, capped at 20,000 chars). Lifecycle matches `adapter.py:454-660`: cards require a
  configured `card_template_id` (otherwise `edit_message` refuses before any token request); `send_message`
  creates an open tracked card when `reply_to` is `None`, a finalized card when `reply_to` is `Some`;
  every send finalizes open sibling cards for that chat; non-final edits re-track, final edits untrack
  and fire the Done reaction; `disconnect` closes the socket then finalizes all open cards.
- **Card callbacks:** `subscribe_card_callbacks()` adds `/v1.0/card/instances/callback` to the
  open-connection subscriptions. Only then are card callback frames parsed (`extension`/`content`
  JSON-string fields decoded, `type` default `actionCallback`), ACKed `200/OK` (malformed bodies
  `500/error`), and surfaced via `next_item()` or `take_card_callback()`; without the subscription they
  remain ignored and unacked like the SDK. `parse_card_callback_body` exposes the same parse/ACK pair.
- **Emotions:** reply/recall `POST /v1.0/robot/emotion/{reply,recall}` with `emotionType: 2`,
  `textEmotion` id `2659900` / background `im_bg_1`, Thinking `🤔Thinking` and Done `🥳Done`
  (`adapter.py:135-136,672-685,_i18n.py:19-20`). Done is idempotent per chat and reset by the next
  inbound event; Thinking→Done uses recall Thinking then reply Done. `with_auto_reactions(true)` sends
  Thinking automatically on inbound callbacks; it is off by default so existing relay-only hosts do not
  incur an extra OpenAPI call. `DingTalkAdapter` exposes reactions and AI Card editing when built with
  `.with_openapi_credentials(...)`/`.with_openapi_client(...)` plus `.with_card_template_id(...)`;
  unconfigured adapters keep their prior refusals.
- **Host wiring:** `DingTalkStreamSettings` in `crates/vikram-gateway-host/src/gateway.rs` reads
  `DINGTALK_CARD_TEMPLATE_ID`, `DINGTALK_ROBOT_CODE`, `DINGTALK_OPENAPI_ENDPOINT` and
  `DINGTALK_AUTO_REACTIONS` (`1`/`true`/`yes`/`on`, case-insensitive) once at startup and applies
  them to the initial stream and every reconnect rebuild; a configured card template also subscribes
  card callbacks (`subscribe_card_callbacks()`). `DingTalkStreamPlatform` exposes `cards()`,
  `openapi()`, `take_card_callback()`, `send_message`, `edit_message`, `add_reaction`,
  `remove_reaction`, `finalize_open_cards` and `disconnect`. Text replies go through
  `stream.send_message` with the cached session webhook and final-reply flag (AI Card first when
  configured, markdown webhook fallback), and `shutdown()` disconnects the stream and logs any
  open-card finalization failures.
- **Unsupported / remaining host hookup:** AI Card stream state is in memory only; arbitrary rich-card
  payloads (`send_card` trait verb) and message recall/deletion are not implemented; incoming card /
  interactive-card content extraction, `delegate` topic, inbound media resolution/caching, card
  callback dispatch into the turn loop, and streaming `edit_message` updates are still not wired;
  session-webhook expiry caching stays in the host. `dingtalk_robot` must call
  `.with_openapi_credentials(...)` if it wants adapter reactions/edit streaming.

## Weixin account linking, persistence, and voice (24th pass)

- **Account + context-token store:** `WeixinAccountStore` (and `WeixinAdapter::with_account_store`) persists
  QR credentials to `$VIKRAM_HOME/weixin/accounts/<account_id>.json` and per-peer `context_token`s to
  `<account_id>.context-tokens.json`, matching the reference layout. Every write is atomic (same-directory
  temp file, `fsync`, rename) with mode `0600` on Unix and a `0700` accounts directory; failed replaces
  keep the previous file intact and clean up the temp file. Restore ignores invalid JSON and non-object
  payloads. Tokenless `WeixinAdapter::new`/`connect` restores saved credentials and context tokens;
  stale-token discard removes only a matching peer token on disk, so a fresher token is never clobbered.
  `WeixinAccountStore::memory()` keeps tests and in-memory callers off the real home directory.
- **QR login API:** `weixin_fetch_qr`, the stateful `WeixinQrLogin` (`begin`/`poll_once`), and the
  high-level `weixin_qr_login` implement the reference's unauthenticated `GET` flow
  (`ilink/bot/get_bot_qrcode?bot_type=3` with the iLink app headers, then
  `ilink/bot/get_qrcode_status?qrcode=…`): `wait`, `scaned`, `scaned_but_redirect` (polls move to
  `https://<redirect_host>`), `expired` (up to three QR refreshes), and `confirmed` (requires
  `ilink_bot_id` + `bot_token`, defaults `baseurl` to `https://ilinkai.weixin.qq.com`, saves the account
  file). `weixin_qr_login` emits UI events and returns `Confirmed`/`TimedOut`/`Expired`; failed refreshes
  stop the login. The host now accepts tokenless activation: `WEIXIN_ACCOUNT_ID` plus either
  `WEIXIN_TOKEN` or a saved QR-login account under `$VIKRAM_HOME/weixin/accounts/<id>.json`;
  `gateway_config` activation and `gateway::run` use the same saved-account check, and
  `WeixinAdapter` restores the saved token/base. If neither a token nor a saved account exists, the
  host skips the platform with an explicit missing-credentials line. The host/CLI setup wizard still
  needs to call `weixin_qr_login` and write `WEIXIN_ACCOUNT_ID` (and optionally `WEIXIN_BASE_URL`)
  after a QR login; it does not yet run the login flow itself.
- **Voice parity:** an existing `.silk` sent as a document uploads as `media_type` 4 and sends item type 3
  with `voice_item` (`encode_type: 6`, `sample_rate: 24000`, `bits_per_sample: 16`, `playtime: 0`).
  `MediaKind::Audio` always stays a file attachment, matching `send_voice`'s `force_file_attachment=True`
  behavior even for `.silk` paths. No SILK encoder/decoder is present in the crate/toolchain (no new
  dependency was added), so bytes are uploaded as-is and inbound SILK is kept raw as `audio/silk` for
  central STT transcription, matching the reference's fallback when `pilk` is absent.
- **Remaining limitations:** typing tickets (`getconfig`/`sendtyping`) are still not ported, and the
  host's Weixin sync cursor/seen-ID state remains in memory as before.


## Browser & TUI (19th pass)

- `crates/vikram-runtime/tests/browser_live.rs` drives the installed Chromium over CDP: local-page
  load + evaluate, trusted click mutating the DOM, typing producing real input events, a screenshot
  validated as PNG/IHDR, and a closed-port failure bounded in time. Chromium is discovered with the
  production discovery path; the tests skip cleanly only when no browser exists.
- TUI activity rows use one shared indent computation (`widgets/indent.rs`), so activity, tool-call
  and message rows align, wrapped lines keep their indent, and nesting steps by one width.


## Reactions, polls, drafts (20th pass)

- Reactions: Telegram (`setMessageReaction`), Discord (`PUT …/reactions/{emoji}/@me`), Slack
  (`reactions.add/remove`), Matrix (`m.annotation`; removal redacts the bot's own event).
- Polls: WhatsApp bridge (`send-poll`, 2–12 options, 255/100-char caps), default refusal elsewhere.
- Native draft streaming: Telegram (`sendMessageDraft`, UTF-16 cap, parse-retry) and Slack
  (`chat.startStream` / `chat.appendStream` deltas, cursor stripping, unsupported-marker latch).


## Rich cards and SimpleX media (21st pass)

- `send_card(chat_id, &Value)`: Slack Block Kit `blocks` + derived text fallback, Feishu
  `interactive` with `content {"card": …}`, Teams Adaptive Card attachment, Google Chat `cardsV2`.
  Invalid payloads refuse locally; `ok:false`/`code != 0`/missing ids are typed failures.
- SimpleX `send_media`: bytes are staged to a temp file (RAII cleanup) and sent as the reference's
  `filePath` item — `image` for PNG/JPEG (thumbnail empty, as the reference does without Pillow),
  `file` for documents/video and non-PNG images, `voice` for audio. Image URLs are downloaded under
  the guarded byte transport and must sniff as a supported image; download failures stay typed.


## Reactions 2, Discord embeds, computer tests (22nd pass)

- Feishu reactions: `POST …/messages/{id}/reactions` with `emoji_type`, reaction id cached per
  (message, emoji); delete targets the cached id, unknown id refuses without a request.
- Discord `send_card`: `embeds[]` plus a plain-content mirror (title/description) so the card is
  visible on clients that hide embeds; ≤10 embeds, invalid payloads refused locally.
- `crates/vikram-runtime/tests/computer_live.rs`: real screenshot (PNG IHDR, `grim` on Wayland),
  real OCR through tesseract (reads `VIKRAM OCR 12345` from an ImageMagick-rendered fixture),
  install-hint paths, and the absent-input-helper refusal.


## Inbound media pipeline (23rd pass)

`MediaEvent.media_urls` were parsed but unused. Now `crates/vikram-gateway/src/media_fetch.rs`
fetches them and the CLI submits the turn with images:

- http(s) only; `localhost`, `*.local`, `*.internal`, loopback/private/link-local/ULA literals and
  numeric IP spellings refused (lexical guard; DNS rebinding documented as out of scope);
- magic-byte sniffing (PNG/JPEG/GIF/WebP), declared content-type ignored, 4 items × 10 MiB caps,
  per-URL skips that never drop the text turn;
- `Transport::execute_bytes` (default refuses) with a real reqwest implementation;
- images become `ImageSource::Data` blocks with `Trust::External` — pixels inform, never authorize.

## Per-adapter fidelity (trait verb coverage)

Which `PlatformAdapter` verbs each adapter overrides. Anything not listed inherits the trait
default in `crates/vikram-gateway/src/platform.rs`, which returns a typed refusal — a platform
without the API never reports a delivery it did not make. A2A is not a `PlatformAdapter` impl (it
is its own JSON-RPC engine on `/a2a`), and `dingtalk_stream.rs` is the stream transport half of
DingTalk, so neither appears below.

Regenerate with `scripts/gateway-fidelity.sh` — it greps the adapter files for the trait method
signatures, so the table cannot drift from the code. Module headers are prose and carry no
machine-readable capability block; this table is generated from the overrides themselves.

DingTalk's reaction overrides require an OpenAPI client (`with_openapi_credentials`/`with_openapi_client`); without one the adapter still reports reactions unsupported and refuses. AI Card editing is also opt-in via `with_card_template_id`.

| Adapter | `send_media` | `send_card` | reactions | `send_poll` | `send_draft` |
|---|---|---|---|---|---|
| bluebubbles | ✓ | — | — | — | — |
| buzz | — | — | — (client-only `send_reaction`) | — | — |
| dingtalk | ✓ | — | ✓ | — | — |
| discord | ✓ | ✓ | ✓ | — | — |
| email | ✓ | — | — | — | — |
| feishu | ✓ | ✓ | ✓ | — | — |
| google_chat | — | ✓ | — | — | — |
| irc | — | — | — | — | — |
| line | ✓ | — | — | — | — |
| matrix | ✓ | — | ✓ | — | — |
| mattermost | ✓ | — | — | — | — |
| ntfy | — | — | — | — | — |
| photon | ✓ | — | — | — | — |
| qqbot | ✓ | — | — | — | — |
| raft | — | — | — | — | — |
| signal | ✓ | — | — | — | — |
| simplex | ✓ | — | — | — | — |
| slack | ✓ | ✓ | ✓ | — | ✓ |
| sms | — | — | — | — | — |
| teams | ✓ | ✓ | — | — | — |
| telegram | ✓ | — | ✓ | — | ✓ |
| wecom | ✓ | — | — | — | — |
| weixin | ✓ | — | — | — | — |
| whatsapp_cloud | ✓ | — | — | — | — |
| whatsapp | ✓ | — | — | ✓ | — |
| yuanbao | ✓ | — | — | — | — |

Counts: `send_media` 20, `send_card` 5 (Slack, Feishu, Teams, Google Chat, Discord), reactions 5
trait impls (Telegram, Discord, Slack, Matrix, Feishu) plus Buzz's client-internal
`send_reaction` (NIP-25 kind-7 publish — the `PlatformAdapter` trait does not expose it, so
host-driven reactions still refuse), `send_poll` 1 (WhatsApp bridge), `send_draft` 2 (Telegram,
Slack). Per-verb semantics are in the "Outbound media", "Reactions, polls, drafts" and "Rich
cards" sections above.
