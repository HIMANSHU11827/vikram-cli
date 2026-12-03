# The terminal in a browser

`vikram web` serves the **same terminal interface** to a browser tab. There is no second UI and no
reimplementation: the TUI runs in a PTY child of the server, xterm.js draws the bytes it emits, and
keystrokes and resizes travel back over a WebSocket.

```
browser tab (xterm.js)  ⇄  WebSocket  ⇄  PTY  ⇄  vikram (the normal TUI)
```

## Quick start

```sh
vikram web
# vikram web: http://127.0.0.1:7777
# token: 4f2c… (stored in ~/.vikram/web.token)
```

Open the URL, paste the token, and the interface appears. The server binds loopback only by
default. `Ctrl+C` stops it and ends the PTY child.

Options:

| Flag | Meaning |
| --- | --- |
| `--port <PORT>` | Port to listen on (default `7777`; `0` picks a free one) |
| `--listen <ADDR>` | Bind address (default `127.0.0.1`; `localhost` is accepted) |
| `--token-env <VAR>` | Environment variable holding the token (default `VIKRAM_WEB_TOKEN`) |
| `--public` | Acknowledge a non-loopback bind; requires TLS or `--trust-proxy` |
| `--trust-proxy` | TLS is terminated by a reverse proxy in front of this process |
| `--tls-cert <PATH>` | PEM certificate chain for direct TLS (leaf first) |
| `--tls-key <PATH>` | PEM private key for direct TLS |
| `--allow-host <HOST>` | Extra host accepted in `Host`/`Origin` (proxy domain, LAN address) |
| `--command <CMD>` | Run this command in the PTY instead of the TUI |

## The token

Resolution order:

1. `--token-env` (default `VIKRAM_WEB_TOKEN`), if set and non-empty;
2. `--token` is not exposed on the CLI (a token in `ps` is a leaked token);
3. `~/.vikram/web.token`, created on first run with 32 random bytes and `0600` permissions.

The token is a password. The page exchanges it for an `HttpOnly`, `SameSite=Strict` cookie
(`POST /auth`); it is never placed in the URL. Non-browser clients may send
`Authorization: Bearer <token>` instead. The token grants the agent's full permissions for this
user, so treat it like an SSH key.

## Reaching it from another machine

Direct TLS:

```sh
vikram web --listen 0.0.0.0 --public \
  --tls-cert /etc/ssl/vikram/fullchain.pem \
  --tls-key  /etc/ssl/vikram/privkey.pem \
  --allow-host vikram.example.com
```

Behind a reverse proxy (Caddy, nginx) that already terminates TLS:

```sh
vikram web --trust-proxy --allow-host vikram.example.com
```

and proxy to `127.0.0.1:7777`. HTTP/WebSocket upgrade must be forwarded.

A non-loopback bind is refused unless `--public` is present **and** TLS is configured either way.
There is no flag that silently exposes plain HTTP beyond loopback.

`--allow-host` is required for names that are not loopback: the server checks `Host` and `Origin`
against an allow-list so a page on another site cannot reach a server that is listening on your
machine (DNS rebinding). The loopback names and the literal `--listen` IP are always allowed.

## Security model

- **Bind**: loopback by default; public only with TLS or a trusted proxy.
- **Authentication**: bearer token for `/ws` and `/`; constant-time comparison.
- **Page**: `HttpOnly`, `SameSite=Strict` cookie; `Secure` when TLS or `--trust-proxy`; strict CSP;
  no CDN, no inline script.
- **Cross-site**: `Origin` is required to match the allow-list for WebSocket upgrades (a missing
  `Origin` is allowed only for non-browser clients, which still need the token).
- **Assets**: xterm.js, its CSS and the fit addon are vendored into the binary (MIT, pinned
  version and checksums in `crates/vikram-cli/assets/README.md`).

## Honest limits

- **One PTY per tab.** A reload, a closed tab, or a lost connection ends that TUI process — and a
  turn it was running is in that process, so it ends with it. There is no detach/reattach yet.
- **Not multi-user.** There is one token, not accounts. Give it only to people who may act as you.
- **Not a cloud service.** The server runs on this machine (or your own VPS). It is not a hosted
  product and there is no discovery, billing, or account layer.
- **A browser terminal, not a native app.** Mobile keyboards work but are not as comfortable as a
  terminal; copy/paste follows xterm.js and browser permissions.
- **`--command` is a shell.** It runs through `/bin/sh -c` (or `cmd /C`), so it is only for people
  who already have the token — which is everyone who can connect.

## Troubleshooting

- `403 host not allowed` — add the exact name you typed to `--allow-host`.
- `401 unauthorized` — the cookie is missing or stale; reopen the URL and paste the token again.
- `401` on the WebSocket only — a non-browser client must send the cookie or a bearer token.
- `refusing to listen … without --public` — the address is not loopback; add `--public` and TLS, or
  keep the default.
- Blank page with a terminal cursor — check the browser console and the server's stderr; the child
  may have failed to start.
