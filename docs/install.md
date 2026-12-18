# Installing VIKRAM

> Verified against `101895d` on 2026-11-27, installer revised 2026-12-03. **Status:** Partial — the
> source-build path and `install.sh` are real and were read line by line; the Windows, macOS and
> Termux sections describe the code's `cfg` gates and were not built on those hosts in this pass.
> Prebuilt archives are produced by `.github/workflows/release.yml` on a `v*` tag; if a release is
> not published yet, `install.sh` falls back to a local build or `--bin`.

## One-line install (Linux/macOS)

```sh
curl -fsSL https://raw.githubusercontent.com/HIMANSHU11827/vikram-cli/master/install.sh | sh
```

The installer:

- detects Linux/macOS and x86_64/aarch64;
- downloads the latest GitHub release for that target, verifies `SHA256SUMS` when available;
- installs to `~/.local/bin/vikram` for a user (no sudo), or `/usr/local/bin/vikram` as root;
- prints the PATH line and, with `--add-to-path`, writes one idempotent block to your shell rc;
- never installs a system service unless you ask with `--system` from a checkout.

Useful forms:

```sh
sh install.sh --version v0.2.0          # pin a release
sh install.sh --system                  # /usr/local + systemd units (as root)
sh install.sh --bin ./target/release/vikram --no-service
sh install.sh --add-to-path             # write the PATH block
sh install.sh --uninstall               # remove the binary and PATH block
```

After installing: `vikram setup` (endpoint, model, key variable), then `vikram doctor`, then
`vikram`. `setup` never reads a secret into `config.json`; it points at `$VIKRAM_HOME/.env`
(mode 0600). Non-interactive:
`vikram setup --base-url … --model … --api-key-env …`.

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/HIMANSHU11827/vikram-cli/master/install.ps1 | iex
```

Installs `vikram.exe` under `%LOCALAPPDATA%\Vikram\bin` and adds it to the user PATH.
Options: `-Version v0.2.0`, `-Bin <path>`, `-NoPath`, `-Uninstall`.

### Termux (Android)

```sh
curl -fsSL https://raw.githubusercontent.com/HIMANSHU11827/vikram-cli/master/install.sh | sh
```

The installer detects Termux (via `$TERMUX_VERSION`/`$PREFIX`) and installs the
`aarch64-linux-android` release into Termux's `$PREFIX/bin`. No systemd service is installed.
See [`docs/termux.md`](termux.md) for the audio/OCR packages.

## Requirements (all platforms)

- **Rust 1.89+** — the workspace sets `rust-version = "1.89"`; `rustup` is the easiest way
- **git** — to clone the repository
- **SQLite** — bundled (`rusqlite/bundled`); nothing to install
- **TLS** — rustls + `ring` + Mozilla `webpki-roots`; no OpenSSL, no system certificate store
- **Disk** — the release binary is **41 MB** (measured). The *build* is the expensive part: a full
  workspace build in a working tree of this repo had left a **156 GB** `target/` (147 GB debug +
  9 GB release). A clean `-p vikram-cli` release build is far smaller — order of a few GB by
  estimate, not measured from a clean tree — but budget 10 GB and do not run
  `cargo build --workspace` on a small disk.
- **`vendor/wavo`** — committed in this repo (166 files) and required: `crates/vikram-voice`
  depends on it by path (`wavo = { path = "../../vendor/wavo" }`). Do not delete it; a build
  without it fails at manifest load.

Optional, for full features:

- **Chromium** — browser automation tools (`browser.*`)
- **tesseract** — OCR in computer-use tools
- **xdotool / scrot / grim** — desktop automation (Linux only)
- **bubblewrap** — OS-level sandbox (Linux; absent → pass-through with a notice)
- **piper** — better TTS; without it local speech falls back to `espeak-ng`
- **Voice models are not in the repo** (`models/` is gitignored). The default local ASR model
  (`whisper-base.en`, Q8_0, ~80 MB) is downloaded into `<VIKRAM_HOME>/models` on the first
  utterance. A first `vikram voice listen` therefore needs network once.

---

## Install with `install.sh` (Linux server, macOS)

```sh
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release --locked -p vikram-cli   # install.sh never builds
sudo sh ./install.sh                           # omit sudo to have it print the root steps
```

Run it **from the repo root**. It reads `packaging/systemd/` from the directory the script lives in
and exits with `packaging/systemd not found next to this script` if you copy `install.sh`
somewhere else.

| Flag | Effect |
|---|---|
| `--prefix DIR` | install the binary into `DIR/bin` (default `/usr/local`; env `VIKRAM_PREFIX`). Must be absolute; a pipe, `&` or a backslash is refused because unit paths are rewritten with `sed` |
| `--bin PATH` | install this binary instead of searching |
| `--from URL` | download a `.tar.gz`/`.tgz`, substitute `{os}`/`{arch}`, install the `vikram` inside it (env `VIKRAM_TARBALL_URL`) |
| `--no-service` | install the binary only; touch no systemd units |
| `--dry-run` | print every action, change nothing |
| `-h`, `--help` | usage |

With no flag it looks for `./target/release/vikram`, then `./vikram`, then `./bin/vikram`.

What it actually does on Linux (verified in `install.sh`):

1. detects OS/arch and refuses Windows and unknown systems;
2. installs the binary to `<prefix>/bin/vikram`, skipping the copy when the bytes are identical;
3. runs `<prefix>/bin/vikram --version` and fails if the binary does not execute;
4. as root: creates the `vikram` group and user (`--no-create-home`, `nologin` shell), installs
   `vikram.service`, `vikram-gateway.service` and `vikram.tmpfiles`, runs
   `systemd-tmpfiles --create`, and runs `systemctl daemon-reload` **only if a unit changed**;
5. **enables and starts nothing.** You do that.

`systemd-tmpfiles` creates `/var/lib/vikram` (0700 vikram:vikram), `/etc/vikram` (0750 root:vikram)
and the two empty env files `/etc/vikram/vikram.env` and `/etc/vikram/gateway.env` (0640
root:vikram, created only if missing).

It **never calls sudo**. Run it as a normal user on a non-default prefix and it prints
`sudo sh <script> --prefix <dir>` for you to run, then exits 0 with the binary already installed.
On macOS it installs no service and points you at `vikram daemon install`, which writes
`~/Library/LaunchAgents/dev.vikram.daemon.plist`.

### Upgrading an existing install

| Aspect | Behaviour |
|---|---|
| Binary | replaced only when the bytes differ (`cmp`); there is **no version comparison** |
| Old binary | **not backed up** — no `.bak`, no rollback path |
| systemd units | compared before rewrite; `daemon-reload` only when something changed |
| Service user/group | created only if absent; never modified |
| `<VIKRAM_HOME>` data (`/var/lib/vikram`) | **untouched** — no migration, no schema step beyond what the binary does at open |
| Running service | **not restarted**; you must `sudo systemctl restart vikram` to run the new binary |

So an upgrade is "copy the new binary over the old one", and a downgrade is equally silent. Read
`CHANGELOG.md` before replacing a binary that has state you care about.

### After installing on Linux

```sh
sudo sh -c 'printf "OPENAI_API_KEY=%s\n" "sk-..." >> /etc/vikram/vikram.env'
sudo systemctl enable --now vikram.service
sudo systemctl status vikram.service
sudo journalctl -u vikram.service -f
```

Add a provider key first: the daemon starts without one, but every turn then fails. The TUI is not
a service — run `vikram` on a real terminal.

---

## Build from source (any platform)

```sh
# Debian/Ubuntu
sudo apt install build-essential pkg-config git curl
# Fedora
sudo dnf install gcc make pkgconf-pkg-config git curl
# Arch
sudo pacman -S base-devel git curl

# Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo install --path crates/vikram-cli --locked   # -> ~/.cargo/bin/vikram
vikram doctor
vikram
```

Or build without installing:

```sh
cargo build --release --locked -p vikram-cli
./target/release/vikram
```

Build `-p vikram-cli`, not the whole workspace. `cargo build --workspace` compiles all 34 crates,
including the Linux-only companion overlay and the vendored `wavo` with its GPU stack, and is what
produces the 100 GB+ `target/` described above.

## macOS

```sh
xcode-select --install
brew install git rustup
rustup default stable

git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo install --path crates/vikram-cli --locked
vikram doctor
vikram
```

Desktop automation uses `sandbox-exec` (Seatbelt) where available; bubblewrap does not exist on
macOS and is never required — the sandbox degrades gracefully and says so. The companion overlay is
Linux-only (`cfg(target_os = "linux")`), so `vikram companion` is absent from a macOS build.

## Windows

VIKRAM is written to build on Windows with MSVC (the default `x86_64-pc-windows-msvc` target).
This section is **verified by reading the `cfg` gates, not by building on Windows** at `101895d`.

1. Install **Visual Studio Build Tools** with the "Desktop development with C++" workload
   (provides `link.exe` and the Windows SDK).
2. Install **Rust** — <https://rustup.rs> — accepting the MSVC toolchain.
3. Install **Git for Windows**.

```powershell
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo install --path crates/vikram-cli --locked
vikram doctor
vikram
```

Notes:

- The TUI needs an ANSI-capable terminal — Windows Terminal, `wezterm`, `alacritty`, or the new
  console. Legacy `cmd.exe` conhost works but is cramped.
- Shell tools run through `cmd.exe /C`; POSIX shell commands need Git Bash or WSL.
- PTY sessions go through `portable_pty`, which uses ConPTY on Windows (`vikram-runtime/src/pty.rs`).
- Desktop automation (`computer.*`) is not supported on Windows; `vikram doctor` reports it as
  unavailable rather than failing.
- OS isolation on Windows is a **documented stub** (`SandboxMechanism::JobObjects` in
  `vikram-sandbox`): the policy engine still gates every tool, but there is no jail.
- The daemon has a `ScheduledTask` service backend; `vikram cron` works without it.

### PowerShell and cmd

The same binary runs from either shell; only the syntax for setting variables differs.

```powershell
# PowerShell — session-scoped env vars (not persisted)
$env:OPENAI_API_KEY = "sk-..."
$env:VIKRAM_HOME = "$env:USERPROFILE\.vikram"   # optional; this is already the default
.\target\release\vikram doctor
.\target\release\vikram
```

```bat
:: cmd.exe
set OPENAI_API_KEY=sk-...
set VIKRAM_HOME=%USERPROFILE%\.vikram
vikram doctor
vikram
```

What the code does on Windows (`crates/vikram-runtime/src/config.rs`, `tools/shell.rs`,
`pty.rs`, `crates/vikram-skills/src/paths.rs`):

- **State home** is `%VIKRAM_HOME%`, else `%USERPROFILE%\.vikram` — `%HOME%` is usually unset on
  Windows, so `USERPROFILE` is the real fallback. Skills resolve the same way.
- **`shell.run`** executes through `%COMSPEC% /C <command>` (falls back to `cmd` when
  `COMSPEC` is unset). **Interactive PTY sessions** use `%COMSPEC%`, falling back to
  `powershell.exe`. Write commands in cmd or PowerShell syntax — POSIX forms like `ls -la`,
  `$VAR` and `export FOO=bar` will not work; use Git Bash or WSL for those.
- **Executable lookup** (`which()`) honours `%PATHEXT%` (`.EXE;.CMD;.BAT;.COM` by default), so
  `tesseract` resolves to `tesseract.exe`.
- **No OS sandbox**: the Job Objects backend is a stub and degrades to pass-through — commands
  run with your user privileges. The permission-based policy engine still gates every tool call; the
  missing piece is kernel isolation, not authorization.
- `install.sh` refuses Windows; build with `cargo` as above. The companion overlay is
  Linux-only, and `computer.*` desktop automation is unsupported — `vikram doctor` reports both
  rather than failing.

## Android (Termux)

See `docs/termux.md`; the short version:

```sh
pkg update && pkg install rust git clang
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release --locked -p vikram-cli   # or: cargo install --path crates/vikram-cli
./target/release/vikram doctor
```

Termux has no systemd, no bubblewrap and no desktop helpers; `install.sh` is not useful there.

---

## After install

```sh
vikram doctor        # checks tools, config, paths — fix what it reports
vikram config init   # writes the config file (defaults, or what is already on disk)
vikram              # TUI
vikram chat "hello"  # one-shot headless turn
```

State lives in `~/.vikram/` (override with `VIKRAM_HOME`). SQLite is WAL-mode; keep it on local
storage, not a network mount. `vikram config init` writes the config file but does **not** prompt
for an API key — set the env var named by `api_key_env`, or put it in `~/.vikram/.env`.

## Troubleshooting

| Symptom | Likely cause / fix |
|---|---|
| `failed to read .../vendor/wavo/Cargo.toml` | `vendor/` was removed or not copied into a build context (Docker: see `docs/docker.md`). It is committed; restore it |
| `install.sh` says `packaging/systemd not found next to this script` | Run it from the repo root, or use `--no-service` / `--bin` |
| Build dies with "No space left on device" | You built the whole workspace. Use `-p vikram-cli` and `cargo clean` the stale `target/` |
| `cargo build` fails on `aws-lc-sys`/`ring` | Old checkout — TLS moved to `rustls-no-provider` + `ring`; `git pull` and rebuild |
| `vikram voice` produces no transcript | First run needs the ~80 MB model download; check `stt_enabled` and `vikram voice status` |
| TUI renders garbled | Terminal too small or not UTF-8 — try `--ascii`, widen the window |
| `openpty:` errors on Android | Rare on modern Android; ensure Termux is updated (`pkg upgrade`) |
| `vikram doctor` reports missing tools | Install the named package; hints are per-OS (`apt`/`brew`/`pkg`/`choco`) |
| Network calls fail | Check `HTTPS_PROXY`/`HTTP_PROXY`; rustls needs no OS certificate configuration |
| Daemon starts but every turn fails | No provider key in `/etc/vikram/vikram.env` (system unit) or `~/.vikram/.env` |

## Platform matrix

| Platform | Method | Status |
|---|---|---|
| Linux x86_64/aarch64 | `install.sh` (musl static binary) | supported |
| Linux ARMv7 | source build | supported (no prebuilt asset) |
| macOS Intel/Apple Silicon | `install.sh` | supported |
| Windows x86_64/ARM64 (emulation) | `install.ps1` | supported |
| Termux / Android aarch64 | `install.sh` (android asset) | supported |
| Docker / containers | `Dockerfile`, `docker-compose.yml` | image build is the deployment path; install.sh works inside a container |
| iOS / iPadOS | — | **not supported**: iOS cannot run an unsigned CLI binary; use a remote terminal/SSH to a supported host |
| FreeBSD/OpenBSD | source build | untested |

## Updating and removing

```sh
# update: re-run the installer; it replaces the binary only when the bytes differ
curl -fsSL https://raw.githubusercontent.com/HIMANSHU11827/vikram-cli/master/install.sh | sh
sh install.sh --uninstall   # binary + PATH block; $VIKRAM_HOME stays
```

Windows: re-run `install.ps1`; remove with `install.ps1 -Uninstall`.
