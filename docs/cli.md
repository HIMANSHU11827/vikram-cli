# CLI — Operator Commands

`vikram` with no subcommand launches the TUI. Subcommands work on the same durable store
(no second source of truth). Every command accepts the global flags `--ascii`, `--model`,
`--base-url`, `--workspace` and `--mode`.

## Command groups

| Group | Commands |
|---|---|
| conversation | `chat`, `steer`, `sessions`, `project`, `workspace`, `files` |
| identity | `users`, `profiles`, `entities`, `bots`, `hive`, `tickets` |
| runtime | `config`, `presets`, `doctor`, `allow`, `tools`, `init` |
| extensibility | `mcp`, `skills`, `plugins`, `transforms`, `modules`, `registry`, `module` |
| learning | `learning`, `evolution`, `memory` |
| background work | `workers`, `daemon`, `heartbeat`, `cron`, `jobs` |
| reach | `gateway`, `link` |
| I/O and data | `voice`, `bench`, `dist` |

## Key commands

- `vikram chat "..."` — headless single message (forces unattended posture). `--interactive`
  keeps a prompt on the same session; `--fresh` always starts a new one; `--image PATH`
  attaches a local image.
- `vikram steer <id> "..."` — steer a session that is already running.
- `vikram sessions ...` — list, show, rename, archive and delete sessions.
- `vikram tickets ...` — unified ticket management (Hive, bots, sub-agents).
- `vikram hive run <id> <message> [--parallel]` — run a Hive conversation.
- `vikram workers list|show` — delegated workers, including the ones a crash left behind;
  `worker.resume` (tool) continues a partial one.
- `vikram config set <key> <value>` — configure `$VIKRAM_HOME/config.json`.
- `vikram daemon start|stop|status|presence|sleep|doze|wake` — the background daemon and its
  liveness state.
- `vikram mcp list|status|serve|add|rename|remove|enable|disable` — MCP client and server.
- `vikram link serve|token` — the link API for remote devices.
- `vikram gateway` — run the chat platforms the environment configures (see
  [`gateway-platforms.md`](gateway-platforms.md)).
- `vikram bench learning|personality` — deterministic, offline benchmark suites.
- `vikram dist export|import` — bundles of user-modifiable state.

## Voice

Local by default: capture (`cpal`, helper fallback), ASR (wavo, `whisper-base.en`) and TTS
(piper, else espeak-ng) run on this machine and need no key. Cloud backends are opt-in — `--backend`
on one run, or `voice config set stt_provider|tts_provider` to keep it — and every cloud failure
falls back to the local engine with one note. Voice I/O is opt-in per invocation: without `--enable`
no device is opened.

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
- `crates/vikram-cli/src/{chat,doctor,skills,terminal,tools,workers,voice}.rs`

## Notes

`runtime()` uses `.expect()` (panic on failure). MCP serve is real (`vikram mcp serve`
starts a JSON-RPC stdio server that refuses to start with an empty `approved_tools` list —
see `crates/vikram-mcp/src/server.rs`). Doctor terminal size reads env.
