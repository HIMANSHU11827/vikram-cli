# The terminal in a browser

`vikram web` serves the **same terminal interface** to a browser tab. There is no second UI and no
reimplementation: the TUI runs in a PTY child of the server, xterm.js draws the bytes it emits, and
keystrokes and resizes travel back over a WebSocket.

```
browser tab (xterm.js)  ⇄  WebSocket  ⇄  PTY  ⇄  vikram (the normal TUI)
```

Sign-in uses the accounts in Vikram's store — the same users, passwords and roles the CLI uses.
There is no token.

## Quick start

```sh
vikram mode owner                     # owner | team | users (see below)
vikram users new alice --role owner   # prompts twice, no echo
vikram web                            # opens the browser on a local run
```

Sign in as `alice`. Accounts are created locally (CLI) or by an owner in the console; never by an
anonymous visitor.

## Usage modes

One switch decides who the browser is for. `vikram mode` with no argument shows the current mode and
the web settings; `vikram mode team` saves a new one.

| Mode | Who may sign in | What it means |
| --- | --- | --- |
| `owner` | `owner` accounts only | One operator. User accounts are refused at sign-in. |
| `team` | owners and users | Owners keep the configured posture; users start at `web.user_permission` (default `ask`). |
| `users` | `user` accounts only | Hand the box to a team. Owners administer locally and cannot sign in through the browser. |

The server refuses to start when the chosen mode has no account with a password, and says which
`--role` to create.

## The owner console

`http://127.0.0.1:7777/admin` — owner accounts only. It has three panels:

- **Usage mode**: the same three options, stored in `config.json`.
- **Web server**: listen address, port, public/trust-proxy switches, TLS paths, allowed hosts, the
  user posture, and whether to open the browser on launch.
- **Accounts**: create, reset a password, change a role, remove. The last owner and the account you
  are signed in with cannot be removed.

Mode and server changes are written to `config.json` and take effect on the next `vikram web` start
(the panel says so). Account changes apply immediately. Locally, the same operations are
`vikram users …`.

## Reconnecting

A browser connection detaches; it does not kill the TUI. Each account owns one PTY, kept while it is
idle for up to 30 minutes, with the last 8 MB of output replayed on reconnect. Closing a tab, a
laptop sleeping, or a dropped Wi-Fi link therefore does not end a turn. Two tabs signed in as the
same account attach to the same PTY; signing in as another account is another terminal.

On server shutdown every child is killed.

## Accounts and isolation

Each account gets its own home under `$VIKRAM_HOME/accounts/<user-id>/`, its own `workspace/`, and a
copy of the provider settings (`config.json`, `.env`) on first use. Sessions, memory, kanban and
workspace files written by one account are not visible to another through Vikram. The home and
workspace are `0700` and the copied settings `0600`, the same rule a runtime home follows, so other
OS users cannot read them. An account's terminal also does not inherit the operator's
`VIKRAM_LINK_TOKEN` or `VIKRAM_HUB` switch: it may not reach the operator's hub credential, and a
stray switch in the server's environment cannot turn the account's own hub off.

The machine's permission floor is forwarded to every account terminal: `VIKRAM_DISABLE_BYPASS`,
`VIKRAM_DISABLE_AUTO_APPROVE`, `VIKRAM_DISABLE_ALWAYS_ALLOW`, `VIKRAM_ALLOWED_MODES` and
`VIKRAM_REQUIREMENTS`, so a host that banned a posture keeps it banned for browser users too.

The copied config is pinned to the account's own `workspace/` on every spawn. Without that, an
absolute `workspace_root` in the operator's config (or a `.git` above `accounts/`, which project
root detection would climb to) would put every account in one shared tree regardless of its working
directory. If the account home or workspace is a symlink, or cannot be created or restricted, the
terminal is refused rather than started in the operator's home.

This is separation of Vikram's state, **not an OS sandbox**: every account's TUI still runs as the
same host user, so a shell command can read anything that user can read. Real containment needs a
separate OS user, container, or VM per account.

## CLI

```sh
vikram users new <name> --role owner|user   # create; prompts for the password
vikram users passwd <name>                  # reset a forgotten password
vikram users role <name> owner|user         # change role only
vikram users list                           # id, role, password?, name
vikram login --user <name>                  # same account for the CLI
vikram whoami
vikram logout
vikram mode [owner|team|users]
```

## Options

| Flag | Meaning |
| --- | --- |
| `--port <PORT>` | Port (default: `config.web.port`, initially `7777`; `0` picks a free one) |
| `--listen <ADDR>` | Bind address (default: `config.web.listen`, initially `127.0.0.1`) |
| `--user-permission <METHOD>` | Posture for `user` accounts |
| `--no-open` | Do not open the page in this machine's browser |
| `--public` | Acknowledge a non-loopback bind; requires TLS or `--trust-proxy` |
| `--trust-proxy` | TLS is terminated by a reverse proxy in front of this process |
| `--tls-cert <PATH>` | PEM certificate chain for direct TLS (leaf first) |
| `--tls-key <PATH>` | PEM private key for direct TLS |
| `--allow-host <HOST>` | Extra host accepted in `Host`/`Origin` (proxy domain, LAN address) |
| `--command <CMD>` | Run this command in the PTY instead of the TUI |

Flags override the saved web settings for one run; the owner console edits the saved values.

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
There is no flag that silently exposes plain HTTP beyond loopback. `--allow-host` is required for
names that are not loopback: the server checks `Host` and `Origin` so a page on another site cannot
reach a server listening on your machine.

## Security model

- **Accounts**: passwords are stored as PBKDF2-HMAC-SHA256 verifiers (210,000 iterations, random
  16-byte salt, `0600`). The password itself is never written.
- **Sessions**: a successful login mints a random 32-byte session id, kept in memory, sent as an
  `HttpOnly`, `SameSite=Strict` cookie (`Secure` under TLS or `--trust-proxy`) with a 7-day expiry.
  Every request re-reads the account from the store, so a password reset, a role change or a
  removal (from the console or the local CLI) ends the old session at its next request. The
  console drops that account's sessions immediately, kills its terminal on a role change or
  removal, and an open terminal re-checks its account every five seconds.
- **Guessing**: a failed login waits 250 ms, and an unknown username still pays the same PBKDF2
  cost, so the form does not reveal which half was wrong.
- **Console**: owner-only, behind the same session; POSTs also pass the `Origin` allow-list, as
  does `/auth`, so a foreign page cannot sign a browser in as itself. The last owner cannot be
  removed or demoted, and you cannot remove or demote the account you are signed in with.
- **Transport**: loopback by default; public only with TLS or a trusted proxy.
- **Assets**: xterm.js, its CSS and the fit addon are vendored into the binary (MIT, pinned version
  and checksums in `crates/vikram-cli/assets/README.md`).

## Honest limits

- **Not an OS sandbox.** See "Accounts and isolation": Vikram data is separated per account; host
  files and the provider credentials copied at first use are not.
- **Mode and server edits need a restart.** The panel cannot rebind a listening socket safely, so
  it saves and says "next start".
- **No per-account provider quotas.** Each account gets a copy of the provider settings; the bill is
  still the host's.
- **Not a cloud service.** The server runs on this machine (or your own VPS). There is no account
  discovery, billing, or hosted control plane.
- **A browser terminal, not a native app.** Mobile keyboards work but are not as comfortable as a
  terminal; copy/paste follows xterm.js and browser permissions.

## Troubleshooting

- `no account can sign in in owner mode` — create one: `vikram users new alice --role owner`.
- `This account cannot sign in in owner mode` — choose `team`/`users`, or make the account an owner.
- `403 host not allowed` — add the exact name you typed to `--allow-host` (or the console field).
- `401` on the WebSocket only — the session cookie is missing or expired; sign in again.
- `refusing to listen … without --public` — the address is not loopback; add `--public` and TLS.
- Blank page with a terminal cursor — check the browser console and the server's stderr.
