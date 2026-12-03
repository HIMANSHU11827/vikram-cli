# The terminal in a browser

`vikram web` serves the **same terminal interface** to a browser tab. There is no second UI and no
reimplementation: the TUI runs in a PTY child of the server, xterm.js draws the bytes it emits, and
keystrokes and resizes travel back over a WebSocket.

```
browser tab (xterm.js)  ⇄  WebSocket  ⇄  PTY  ⇄  vikram (the normal TUI)
```

Sign-in uses the accounts in Vikram's store — the same users, passwords and roles the CLI uses.
There is no token and no second account list.

## Quick start

Create an account once, locally (accounts are never created from the browser):

```sh
vikram users new alice --role owner
# Password: ••••••••
# Repeat password: ••••••••
# user-… (owner) can sign in as `alice`
```

Start the server:

```sh
vikram web
# vikram web: http://127.0.0.1:7777
# sign in with a user created here: `vikram users list`
# Opening the page in your browser (--no-open disables this).
```

The page opens automatically for a local run. Sign in with `alice` and the password you just set.
The server binds loopback only by default; `Ctrl+C` stops it and ends the PTY child.

More accounts:

```sh
vikram users new bob --role user          # a normal user
vikram users passwd bob                   # set or reset bob's password
vikram users role bob owner               # change a role without touching the password
vikram users list                         # id, role, whether a password is set, name
vikram users rm <id>                      # delete the account and its data
```

`vikram users new` prompts for the password when stdin is a terminal. `--password-stdin` reads one
line for automation; `--no-password` creates the row without sign-in.

## Roles

| Role | What it changes |
| --- | --- |
| `owner` | The TUI starts with the server's configured permission method. |
| `user` | The TUI starts at `--user-permission` (default `ask`). |

This is a starting posture, **not an OS sandbox**: every account's TUI runs as the same host user,
with the same files and the same provider keys. Use it to keep everyday accounts from starting in
`bypass`, not to contain someone who already has the password.

## CLI sign-in

The same account works on the CLI:

```sh
vikram login --user alice     # prompts for the password; no echo
vikram whoami                 # alice (owner)
vikram logout                 # forget the local sign-in; data stays
```

Signing in sets the store's active identity, which is what stamps new sessions, memory and entities
to a user. It is optional: without a sign-in the CLI behaves exactly as before.

## Options

| Flag | Meaning |
| --- | --- |
| `--port <PORT>` | Port to listen on (default `7777`; `0` picks a free one) |
| `--listen <ADDR>` | Bind address (default `127.0.0.1`; `localhost` is accepted) |
| `--user-permission <METHOD>` | Posture for `user` accounts (default `ask`) |
| `--no-open` | Do not open the page in this machine's browser |
| `--public` | Acknowledge a non-loopback bind; requires TLS or `--trust-proxy` |
| `--trust-proxy` | TLS is terminated by a reverse proxy in front of this process |
| `--tls-cert <PATH>` | PEM certificate chain for direct TLS (leaf first) |
| `--tls-key <PATH>` | PEM private key for direct TLS |
| `--allow-host <HOST>` | Extra host accepted in `Host`/`Origin` (proxy domain, LAN address) |
| `--command <CMD>` | Run this command in the PTY instead of the TUI |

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
against an allow-list so a page on another site cannot reach a server listening on your machine
(DNS rebinding). The loopback names and the literal `--listen` IP are always allowed.

## Security model

- **Accounts**: passwords are stored as PBKDF2-HMAC-SHA256 verifiers (210,000 iterations, random
  16-byte salt, `0600` database). The password itself is never written.
- **Sessions**: a successful login mints a random 32-byte session id, kept in memory, sent as an
  `HttpOnly`, `SameSite=Strict` cookie (`Secure` under TLS or `--trust-proxy`) with a 7-day expiry.
  The password is never placed in a cookie or a URL.
- **Guessing**: a failed login waits 250 ms, and an unknown username still pays the same PBKDF2
  cost, so the form does not reveal which half was wrong.
- **Transport**: loopback by default; public only with TLS or a trusted proxy.
- **Cross-site**: `Origin` must match the allow-list for WebSocket upgrades.
- **Assets**: xterm.js, its CSS and the fit addon are vendored into the binary (MIT, pinned version
  and checksums in `crates/vikram-cli/assets/README.md`).

## Honest limits

- **One PTY per tab.** A reload, a closed tab, or a lost connection ends that TUI process — and a
  turn it was running is in that process, so it ends with it. There is no detach/reattach yet.
- **Account management is local only.** There is no web admin page; that is deliberate.
- **No per-user isolation.** Accounts decide what posture the TUI starts in and which user sessions
  are stamped with when you sign in on the CLI. They do not sandbox the OS user, the filesystem or
  the provider key. Anyone with an account has the host user's rights.
- **Not a cloud service.** The server runs on this machine (or your own VPS). It is not a hosted
  product and there is no discovery, billing, or account layer.
- **A browser terminal, not a native app.** Mobile keyboards work but are not as comfortable as a
  terminal; copy/paste follows xterm.js and browser permissions.
- **`--command` is a shell.** It runs through `/bin/sh -c` (or `cmd /C`), so it is only for people
  who already have an account — which is everyone who can connect.

## Troubleshooting

- `no account can sign in yet` — create one locally: `vikram users new alice --role owner`.
- `403 host not allowed` — add the exact name you typed to `--allow-host`.
- `401` on the WebSocket only — the session cookie is missing or expired; sign in again.
- `refusing to listen … without --public` — the address is not loopback; add `--public` and TLS, or
  keep the default.
- Blank page with a terminal cursor — check the browser console and the server's stderr; the child
  may have failed to start.
