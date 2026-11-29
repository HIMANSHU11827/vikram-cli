# Running VIKRAM on a VM

> Verified against `101895d` on 2026-11-27. **Status:** Implemented — this page tracks `install.sh`,
> `packaging/systemd/` and the sandbox detection code; the cloud-init block is a template you must
> adapt (it has no published URL to point at).

A VM is the simplest place to run VIKRAM continuously: it has a real kernel, a writable filesystem,
and systemd, so the service units work without changes.

## Requirements

| Resource | Minimum | Comfortable |
|----------|---------|-------------|
| vCPU | 1 | 2 |
| RAM | 1 GB | 4 GB |
| Disk | 5 GB | 20 GB (state + workspaces) |
| OS | Debian 12 / Ubuntu 22.04+ | same, or any systemd distro |

Disk note: 5 GB is enough to *run* the binary, not to *build* it. The release binary is 41 MB, but
a workspace build in this repo has produced a 156 GB `target/`. Build on a machine with room, or
build `-p vikram-cli` only.

The default release build links glibc; that is the right build on a VM. `rusqlite` is vendored
(`bundled`), and TLS is rustls + `ring`, so no OpenSSL headers are needed.

## Install

No prebuilt archives are published, so the binary has to come from a build. Two ways:

**A. Build on the VM, then run the installer from the checkout** (this is the path the script supports):

```sh
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release --locked -p vikram-cli
sudo sh ./install.sh
```

**B. Build elsewhere and install the binary** (upload it, then):

```sh
sudo sh ./install.sh --bin /root/vikram
```

`install.sh` **must sit next to `packaging/systemd/`** — it dies with `packaging/systemd not found
next to this script` otherwise. Copying only the script onto the box does not work; clone the repo,
or pass `--no-service` if you intend to write units yourself.

What it does, as root, in order:

1. installs the binary to `/usr/local/bin/vikram` and checks it runs (`--version`);
2. creates the `vikram` group and the `vikram` system user (`--no-create-home`, `nologin`);
3. installs `vikram.service`, `vikram-gateway.service` and `/etc/tmpfiles.d/vikram.conf`;
4. runs `systemd-tmpfiles --create`, which creates `/var/lib/vikram` (0700 vikram:vikram),
   `/etc/vikram` (0750 root:vikram) and the empty env files `/etc/vikram/vikram.env` and
   `/etc/vikram/gateway.env` (0640 root:vikram);
5. runs `systemctl daemon-reload` only if a unit file actually changed.

It **enables and starts nothing**, and it never calls `sudo` itself: run without root and it prints
the exact commands and exits 0 with the binary installed.

Then:

```sh
sudoedit /etc/vikram/vikram.env           # add OPENAI_API_KEY=... or every turn fails
sudo -u vikram VIKRAM_HOME=/var/lib/vikram vikram --version
sudo systemctl enable --now vikram.service
sudo systemctl status vikram.service
sudo journalctl -u vikram.service -f
```

State lives in `/var/lib/vikram` (`StateDirectory=vikram` in the unit). Back up that directory;
nothing else on the box holds state. Provider keys live in `/etc/vikram/vikram.env`, which
`systemd-tmpfiles` creates empty and never truncates.

## Do not use the TUI as the service command

`vikram` with no subcommand launches the TUI, which refuses a non-TTY
(`crates/vikram-cli/src/terminal.rs`) and exits immediately under systemd. The unit runs
`vikram daemon start --foreground` instead. Use `vikram chat "<prompt>"` for one-shot headless work
and `ssh -t` for an interactive session.

## cloud-init

Works on Debian 12, Ubuntu 22.04+ and any image that ships cloud-init. **There is no published
tarball URL** — the `runcmd` below builds from the public repo. That costs several minutes of CPU on
a small VM; if you prefer, replace the clone+build with a download from your own artifact store and
keep the `install.sh` call.

```yaml
#cloud-config
package_update: true
packages: [ca-certificates, curl, git, build-essential, pkg-config]

write_files:
  - path: /etc/vikram/vikram.env
    owner: root:vikram
    permissions: '0640'
    content: |
      # Provider key — every turn fails without one.
      OPENAI_API_KEY=REPLACE_ME
      # Only set this if you actually want an inbound port AND run the gateway:
      # GATEWAY_WEBHOOK_BIND=0.0.0.0:8080

runcmd:
  - su - vikram -s /bin/sh -c 'curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y'
  - su - vikram -s /bin/sh -c 'git clone https://github.com/HIMANSHU11827/vikram-cli.git /tmp/vikram-src'
  - su - vikram -s /bin/sh -c 'cd /tmp/vikram-src && . "$HOME/.cargo/env" && cargo build --release --locked -p vikram-cli'
  - sh /tmp/vikram-src/install.sh --bin /tmp/vikram-src/target/release/vikram
  - systemctl daemon-reload
  - systemctl enable --now vikram.service
```

Two things to change before you use it: the API key (put the real one in the VM's secret store —
`user-data` is readable from the instance metadata service), and the install path if you build
elsewhere. `write_files` above creates `/etc/vikram` itself; on a box where `install.sh` already ran,
`systemd-tmpfiles` has created the file 0640 root:vikram and you should edit it rather than overwrite
its ownership.

## Generic VM without cloud-init

1. Get a binary onto the box (`cargo build --release --locked -p vikram-cli`, or copy one).
2. Clone the repo (or copy `packaging/systemd/` beside the script) and run `sh ./install.sh --bin
   /path/to/vikram`, or do it by hand:
   `install -m 0755 vikram /usr/local/bin/vikram`,
   `useradd --system --home /var/lib/vikram --no-create-home --shell /usr/sbin/nologin vikram`,
   install the three files from `packaging/systemd/`, then `systemd-tmpfiles --create
   /etc/tmpfiles.d/vikram.conf`, `systemctl daemon-reload`, `systemctl enable --now vikram`.
3. Put a provider key in `/etc/vikram/vikram.env` before the first turn.

If your provider's image has no systemd (Alpine, distroless), run
`vikram daemon start --foreground` under whatever supervisor the image uses and give it
`VIKRAM_HOME` on a writable volume.

## Network posture

The daemon opens no listening socket. It makes outbound HTTPS calls to the model provider and to
any configured gateway platform. Nothing needs to be exposed on the VM's firewall unless you set
`GATEWAY_WEBHOOK_BIND` and run `vikram gateway`, in which case expose only that port and put a TLS
terminator in front of it.

## Sandbox on a VM

Inside a VM the kernel is real, so bubblewrap works — if it is installed:

```sh
sudo apt-get install -y bubblewrap
vikram doctor          # reports the active sandbox mechanism
```

`vikram-sandbox` prefers bubblewrap when it can run and otherwise falls back to pass-through,
recording the reason. Landlock is detected but **not enforced**: the crate says plainly that "no
enforcing wrapper is shipped", so a kernel with Landlock is not a sandbox by itself. `vikram doctor`
is the honest way to check: it names the mechanism in use rather than claiming enforcement.

Note on the shipped system unit: it sets `NoNewPrivileges=true`, which neuters a setuid `bwrap`.
`bwrap_available()` only checks that `bwrap --version` runs, so the agent still *elects* bubblewrap
and then the wrapped command fails with bwrap's own error — fail-closed, but a broken tool call
rather than a sandboxed one. For enforced sandboxing on a VM, run the daemon as a user service
(`vikram daemon install`) or deliberately drop that unit line; do not assume `vikram.service` gives
you isolation just because bubblewrap is installed.

## Snapshots and migration

Take the VM snapshot with the daemon stopped (`systemctl stop vikram`) so SQLite is not mid-write;
WAL recovery handles the rest. Restoring onto a new host works because state is a single directory,
and the daemon lock records the hostname — a lock copied from another machine is treated as stale
and taken over.
