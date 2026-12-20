# VIKRAM

<p align="center">
  <b>A durable, local-first AI engineering &amp; computer-use runtime in Rust.</b><br/>
  One binary (`vikram`) — interactive TUI, full Web App (`vikram web`), headless CLI, Gateway v2, and multi-agent Hives.
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust&style=flat-square"></a>
  <a href="#"><img alt="Edition" src="https://img.shields.io/badge/edition-2024-blue?style=flat-square"></a>
  <a href="docs/v3/README.md"><img alt="Docs" src="https://img.shields.io/badge/docs-v3-7aa2f7?style=flat-square"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue?style=flat-square"></a>
</p>

---

## Install

Requires **Rust 1.89+**. SQLite is bundled (`rusqlite/bundled`).

```sh
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release -p vikram-os
ln -sf "$(pwd)/target/release/vikram" ~/.local/bin/vikram
```

---

## Quick Start

```sh
vikram                               # Interactive terminal UI (TUI)
vikram web                           # Default V3 Web App in your browser
vikram serve                         # Headless Gateway v2 server
vikram --attach http://127.0.0.1:4096  # Attach CLI to a running Gateway v2
vikram run "explain this repo"       # Single non-interactive turn
vikram rewind --list                 # Inspect / restore workspace Git snapshots
vikram doctor                        # Check runtime, sandbox, providers & tools
vikram desktop --build               # Optional: compile & launch native desktop app
```

First run walks through interactive **Confinement** (`sandbox` / `docker` / `none`) and **Permission Posture** (`ask`, `accept edit`, `plan`, `auto`, `unattended`, `bypass`, `allow list`) setup, storing config in `~/.vikram/`.

---

## Future Roadmap

- **Full Legacy v1 Retirement** — Remove remaining v1 compatibility crates (`vikram-runtime`, `vikram-daemon`, `vikram-store`, `vikram-tui`, `vikram-cli`) once all callers migrate to `vikram-kernel` and `vikram-gateway-v2`.
- **Cross-Device Sync & Mobile Companion** — Encrypted peer-to-peer session, memory, and approval handoff across workstations and mobile nodes.
- **Skill & Plugin Registry** — Signed remote catalog for discovering, verifying, and installing `SKILL.md` bundles and `wasmi` plugins.
- **Always-On Voice & Multimodal Audio** — Low-latency wake-word trigger and continuous voice conversation loop over local ASR/TTS.
- **Session Replay & Visual Audit** — Timeline playback for multi-turn tool traces, Git snapshots, and live desktop/browser perception streams.

---

## Documentation

Full A-to-Z architecture, loop diagrams, tool/skill/MCP specs, and reference guides live in [`docs/v3/README.md`](docs/v3/README.md) and [`docs/`](docs/):

- **V3 Architecture:** [`docs/v3/README.md`](docs/v3/README.md)
- **CLI & Providers:** [`docs/cli.md`](docs/cli.md) · [`docs/providers.md`](docs/providers.md)
- **Security & Permissions:** [`docs/security.md`](docs/security.md) · [`docs/permissions.md`](docs/permissions.md)
- **TUI & Web App:** [`docs/tui.md`](docs/tui.md) · [`docs/web.md`](docs/web.md)

---

## License

MIT OR Apache-2.0
