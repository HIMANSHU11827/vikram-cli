# CLI — Operator Commands

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

`vikram` with no subcommand launches the TUI. Subcommands work on the same durable store
(no second source of truth). Every command accepts the global flags `--ascii`, `--model`,
`--base-url`, `--workspace` and `--permission` (`--mode` remains as a hidden alias; all declared
`global = true` in `crates/vikram-cli/src/main.rs`). `--permission` takes a posture name —
`ask`, `accept edit`, `plan`, `auto`, `auto safe`, `unattended`, `bypass`, `allow list`; earlier spellings
(`edit-ok`, `smart`, `yolo`, `allow-list`) still parse.

## Command groups

| Group | Commands |
|---|---|
| surfaces | `tui`, `web`, `mode`, `chat`, `steer`, `companion` |
| conversation | `sessions`, `usage`, `project`, `workspace`, `checkpoints`, `files` |
| identity | `users`, `login`, `logout`, `whoami`, `profiles`, `entities`, `bots`, `hive`, `tickets` |
| runtime | `config`, `presets`, `doctor`, `allow`, `tools`, `init` |
| extensibility | `mcp`, `skills`, `plugins`, `transforms`, `modules`, `registry`, `module` |
| learning | `learning`, `evolution`, `memory` |
| background work | `workers`, `kanban`, `daemon`, `heartbeat`, `cron`, `jobs` |
| reach | `gateway`, `link` |
| I/O and data | `voice`, `bench`, `dist` |

## Key commands

- `vikram chat "..."` — headless single message. It takes the unattended posture unless `--permission`
  names another one, so nothing waits on a prompt that cannot be answered. `--interactive`
  keeps a prompt on the same session (`/new`, `/session`, `/permissions`, `/exit`); `--fresh` always
  starts a new one; `--image PATH` attaches a local image (repeatable).
- `vikram steer <id> "..."` — steer a session that is already running.
- `vikram users new <name> --role owner|user` — create an account (prompts for the web/CLI
  password); `users passwd` resets it, `users role` changes the role, `users list` shows both.
- `vikram login --user <name>` / `whoami` / `logout` — sign the CLI in as the same account the
  browser uses. Sign-in sets the active identity, so new sessions are stamped with that user.
- `vikram web [--port N] [--listen ADDR]` — serve the same TUI to a browser tab: a PTY child, a
  WebSocket, and xterm.js. Account sign-in, loopback by default; a non-loopback bind needs
  `--public` plus direct TLS or `--trust-proxy`. The owner console lives at `/admin`. See
  [`web.md`](web.md).
- `vikram voice setup [--asr auto|cactus|whisper-base.en] [--tts <voice>|none] [--yes]` —
  provisions the local voice stack. With the Cactus engine installed it runs
  `cactus download whistle` and keeps Cactus; otherwise it downloads a wavo Whisper model and
  switches to it. It also downloads a Piper voice and, when `piper` is not on `PATH`, the prebuilt
  Piper runtime under `$VIKRAM_HOME/tools/piper` with a wrapper that sets its library/data paths.
  `--tts none` leaves speech alone; a system Piper is preferred over a second copy.
- `vikram doctor [--fix] [--dry-run]` — local checks (home, store, model, endpoint, key, policy,
  sandbox, MCP, source tree). `--fix` applies safe, reversible repairs: create the home, `.env` and
  workspace, tighten permissions, move an unparseable config or unreadable store aside and rebuild,
  drop a stale daemon lock, reset an unknown provider kind, remove the obsolete `web.token`, then
  re-check. `--dry-run` prints the repairs without writing.
- `vikram mode [owner|team|users]` — who may sign in through the browser: owner accounts only,
  owners and users, or users only. Stored in `config.json`; enforced at sign-in.
- `vikram presets providers|use|provider-add|provider-remove` — the endpoint catalogue: built-ins
  with free/free-tier/paid/local labels, apply one, or add your own OpenAI/Anthropic-compatible
  endpoint. See [`providers.md`](providers.md).
- `vikram sessions ...` — `list`, `new`, `show`, `rename`, `archive`, `duplicate`, `fork`,
  `export`, `recover`, `interrupted`, `rm`.
- `vikram checkpoints list|snapshot|restore <id> [--yes]` — whole-workspace shadow snapshots
  (`$VIKRAM_HOME/checkpoints/<project>/`), taken once per turn before the first mutating tool
  call. `restore` rolls the entire worktree back to a point in time and asks for confirmation.
- `vikram usage [--session <id>] [--limit N]` — token totals from the durable ledger:
  grand totals plus a per-session breakdown, or one session's recent rows.
- `vikram tickets ...` — unified ticket management (Hive, bots, sub-agents).
- `vikram graph [show]` — the delegation graph as a read-only projection: who delegated to
  whom, ticket/assignment dependencies, and hive membership, derived from workers, session
  lineage, tickets, assignments and hive participants.
- `vikram hive run <id> <message> [--parallel]` — run a Hive conversation.
- `vikram workers list|show` — delegated workers, including the ones a crash left behind;
  `worker.resume` (tool) continues a partial one.
- `vikram kanban ...` — the durable work board: `list`, `new`, `show`, `claim`, `done`, `fail`,
  `reclaim`, `dispatch-status`.
- `vikram config set <key> <value>` — configure `$VIKRAM_HOME/config.json`. Keys are the
  top-level fields plus the `context.*`, `search.*` and settable `security.*` groups
  (`security.ask_for_every_command`, `security.allow_push`) and `companion`; the rest of
  `security.*` stays file-only. An empty value or `null` clears an optional field.
- `vikram daemon start|stop|restart|status|health|install|uninstall|enable|disable|reload|quiet|presence|sleep|wake|doze`
  — the background daemon and its liveness state (`doze` keeps working but holds back
  non-urgent reports).
- `vikram cron list|add|show|edit|pause|resume|run|remove|history|signal` — scheduled jobs.
- `vikram mcp list|status|serve|add|rename|remove|enable|disable` — MCP client and server.
- `vikram link serve|token` — the link API for remote devices (`--bind`, optional TLS; tokens are
  minted, listed and revoked under `link token`).
- `vikram gateway` — run the chat platforms the environment configures (see
  [`gateway-platforms.md`](gateway-platforms.md)).
- `vikram bench learning|personality` — deterministic, offline benchmark suites.
- `vikram dist export|import` — bundles of user-modifiable state, optionally HMAC- or
  Ed25519-signed.
- `vikram companion --mode docked|cursor [--connect <URL>] [--with-tui]` — the desktop overlay.

## Voice

Local by default: capture (`cpal`), ASR (wavo, `whisper-base.en`) and TTS (piper, else espeak-ng)
run on this machine and need no key. The Cactus engine is opt-in (`cactus_enabled`, off by
default) and, when off with `asr_engine = cactus`, the voice path refuses rather than silently
answering with wavo. Cloud STT/TTS backends are opt-in — `--backend` on one run, or
`voice config set stt_provider|tts_provider` to keep it — and a cloud failure falls back to the
local engine with one note. Voice I/O is opt-in per invocation: without `--enable` no device is
opened.

```sh
# What is available, with a reason for every stage that is not ready.
vikram voice status

# One utterance, printed. Nothing is sent to a model.
vikram voice listen --enable

# Transcribe a WAV file; no microphone and no turn.
vikram voice transcribe clip.wav [--backend local|webspeech|google|openai|custom]

# Speak a string through the local player.
vikram voice say --enable "build finished"

# One utterance → a normal turn → the reply spoken.
vikram voice chat --enable

# Download or list models.
vikram voice model pull whisper-base.en --quant q4_k_m
vikram voice model list

# Persist a setting (validated before it is written).
vikram voice config set asr_language en   # or: voice listen --language en
vikram voice config set input_device "alsa_input.pci-0000_00_1f.3.analog-stereo"  # name from: pactl list short sources
vikram voice config set output_device "alsa_output.pci-0000_00_1f.3.analog-stereo"
vikram voice config set floor_ratio 3.0
vikram voice config show      # path + JSON
vikram voice config path      # path only, for scripts
```

In the TUI: `/voice` toggles hands-free mode (one worker owns the mic until you turn it off),
`Ctrl+G` dictates one utterance into the prompt without sending it.

Flags on `listen`/`chat` (`--language`, `--input-device`, `--output-device`,
`--threshold`, `--min-speech`, `--floor-ratio`) override the saved config for one
run and are written back afterwards, so the next run needs no flags.
`--asr-model`, `--max-record-ms`, `--backend` and `--voice` apply to that run only.

Config file: `$VIKRAM_HOME/voice.json`, else `~/.vikram/voice.json`.
Full engine and flag reference: [`voice-plan.md`](voice-plan.md) §3.

## Files

- `crates/vikram-cli/src/main.rs`
- `crates/vikram-cli/src/` — `chat`, `doctor`, `skills`, `terminal`, `tools`, `workers`, `voice`,
  `kanban`, `companion`, `link`, `gateway`, `evolution`, `presets`, `settings`, `modules`,
  `registry`, `transforms`, `dist`, `bench`.

## Notes

`runtime()` builds a multi-thread tokio runtime with `.expect("tokio runtime")` (panic on failure).
MCP serve is real (`vikram mcp serve` starts a JSON-RPC stdio server). Its `approved_tools` list is
an explicit allowlist with no implicit allow-all, so an empty list starts the server but exposes
nothing; an empty `auth_token` with `auth_required` is what fails validation.


## `vikram plugins` (signed Wasm plugins)

| Command | Behaviour |
| - | - |
| `plugins list [--json]` | Lists verified plugins; text shows `name v<version> api=v<N> hooks=[...] hooks_27=[...] fuel=...` and v2 registration counts. JSON adds `api_version`, `hooks_27`, `capabilities`, `memory_limit_bytes`. |
| `plugins init <name> [--hooks ...] [--global] [--api-version 1\|2]` | v1: scaffolds and signs a hook plugin (default). v2: scaffolds and signs the sample registration/event plugin (`describe`/`invoke`). |
| `plugins verify <name>` | Verifies a plugin from disk and executes its first hook/event (v1 hook or v2 first declared event). |
| `plugins reload` | Rescans workspace and home plugin directories, swaps the live catalog without restart, refreshes plugin tools in the registry, and keeps the previous verified version if a reload fails. |
| `plugins sign <name> --wasm <path> [--key <hex>] [--api-version 2] [--capabilities ...] [--host-capabilities ...] [--global]` | Computes SHA-256, signs the canonical manifest, writes `plugin.wasm` + `manifest.json`, pins keys (`$VIKRAM_HOME/plugin-keys/<name>.hex` for workspace; `public_key.hex` for `--global`) and self-verifies. |

MCP tools update live when a stdio server sends
`notifications/tools/list_changed`; HTTP servers refresh on reconnect/CLI reload.
