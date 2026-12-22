# Vikram Web App (`vikram web`)

`vikram web` serves the **same unified UI** as `vikram-desktop` directly in a browser, backed by `vikram-gateway-v2`'s HTTP + SSE server (`GET /`, `GET /web`, `/v2/*`).

```
Browser (vikram-desktop/ui + web_shim.js)  ⇄  HTTP/SSE (/v2/*)  ⇄  vikram-gateway-v2  ⇄  VikramOsApp
```

There is no separate web frontend: both `vikram-desktop` (Tauri) and `vikram web` load [crates/vikram-desktop/ui](file:///home/himanshu/Work/vikram-cli/crates/vikram-desktop/ui) and share the unified **Neumorphism + Minimalism + Structural Geometry** theme (with Dark and Light modes).

## Quick start

```sh
vikram web                # starts the gateway server and prints URL + bearer token
vikram web --open         # also opens the URL in the default browser
vikram desktop --web      # alias that launches the Web App
```

On startup, `vikram web` prints the listening URL (default `127.0.0.1`) and a generated bearer token (unless `--token` or `VIKRAM_GATEWAY_TOKEN` is supplied). Paste the token into the UI or pass `?token=<TOKEN>` in the URL.

## Options

| Flag | Meaning |
| --- | --- |
| `--bind <ADDR>` | Bind address and port (e.g. `127.0.0.1:7777` or `127.0.0.1:0`) |
| `--token <TOKEN>` | Explicit bearer token instead of an auto-generated one |
| `--open` | Open the Web UI URL in the default browser on launch |

## UI resolution & fallback

`vikram-gateway-v2` resolves the UI directory in this order:
1. `VIKRAM_WEB_UI_DIR` environment variable (if it points to a directory)
2. `./crates/vikram-desktop/ui`
3. `<vikram-gateway-v2>/../vikram-desktop/ui`

If none of those directories exist on disk, `vikram-gateway-v2` falls back to its embedded `web_ui::INDEX_HTML`.

## How `web_shim.js` bridges Desktop → Web

When running in a browser (`window.__TAURI__.core` is absent), [web_shim.js](file:///home/himanshu/Work/vikram-cli/crates/vikram-desktop/ui/web_shim.js) maps `VK.invoke(...)` and `event.listen(...)` to `vikram-gateway-v2`:

- **Real-time streaming**: `EventSource` on `/v2/events` (`vikram-event`, `v3-activity`)
- **Chat & turns**: `POST /v2/submit` (`user_prompt`, `steer`, `interrupt`, `compact_now`) and `POST /v2/approvals/resolve`
- **Sessions & transcripts**: `GET /v2/sessions`, `GET /v2/sessions/<id>`, `DELETE /v2/sessions/<id>`
- **Workspace panel**: `GET /v2/workspace/files`, `GET /v2/workspace/file`, `GET /v2/workspace/git`, `GET /v2/artifacts`, `GET /v2/artifact`
- **Runtime & tuple-space CRUD**: `/v2/status`, `/v2/agents`, `/v2/bots`, `/v2/hives`, `/v2/cron`, `/v2/memory`, `/v2/tasks`, `/v2/skills`, `/v2/tools`, `/v2/mcp/pool`, `/v2/inbox`, `/v2/approvals`
