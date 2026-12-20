# VIKRAM — Your AI Engineering Assistant

VIKRAM is an autonomous AI assistant designed to help you think, build, code, debug, research, and automate work.

VIKRAM is more than a chatbot. It is an AI-powered assistant that can understand your instructions, explore your project, create and modify files, execute commands, debug problems, run tests, and work toward completing complex tasks.

## What can VIKRAM do?

- **AI Chat:** Understand instructions and have natural conversations.
- **Coding:** Write, understand, refactor, and debug code.
- **Research:** Explore documentation, files, and technical information.
- **Problem Solving:** Analyze problems, plan solutions, and execute tasks.
- **Computer & Tool Use:** Interact with supported tools and environments.
- **Memory:** Retain useful project context and execution history.
- **Agents & Subagents:** Delegate work to specialized workers.
- **Automation:** Execute multi-step workflows.
- **Project Management:** Track tasks, plans, progress, and results.
- **Safety:** Apply permissions, approvals, and execution safeguards.

## One assistant. Multiple interfaces.

VIKRAM is powered by a unified Rust runtime and can be accessed through its terminal interface, web application, CLI, and desktop interface.

---

## Install

Requires **Rust 1.89+**.

```sh
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release -p vikram-os
ln -sf "$(pwd)/target/release/vikram" ~/.local/bin/vikram
```

## Quick Start

```sh
vikram                               # Interactive terminal UI (TUI)
vikram web                           # Web application in your browser
vikram serve                         # Headless Gateway server
vikram --attach http://127.0.0.1:4096  # Attach CLI to a running Gateway
vikram run "explain this repo"       # Single non-interactive turn
vikram rewind --list                 # Inspect or restore workspace snapshots
vikram doctor                        # Check runtime, sandbox, providers & tools
vikram desktop --build               # Optional: compile & launch native desktop app
```

## Future Roadmap

- **Cross-Device Sync & Mobile Companion** — Encrypted session, memory, and approval handoff across devices.
- **Skill & Plugin Registry** — Signed catalog for discovering, verifying, and installing skills and plugins.
- **Always-On Voice & Multimodal Audio** — Low-latency wake-word trigger and continuous voice conversation loop.
- **Session Replay & Visual Audit** — Timeline playback for multi-turn tool traces, snapshots, and live computer-use streams.

## Documentation

Full guides, CLI reference, and architecture documentation live in [`docs/`](docs/) and [`docs/v3/README.md`](docs/v3/README.md).

## License

MIT OR Apache-2.0
