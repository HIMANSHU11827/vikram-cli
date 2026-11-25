# State and Configuration

How VIKRAM resolves its home directory, where state lives, and how to isolate state for testing.

## Home directory resolution

`paths::home()` resolves in this order:

1. `VIKRAM_HOME` environment variable (if set and non-empty).
2. `$HOME/.vikram`.
3. `$USERPROFILE/.vikram` (Windows without `HOME`).
4. `.vikram` under the current directory.

All skill directories, state, and configuration are rooted under this path.

## Directory layout

```
$VIKRAM_HOME/
├── skills/              # user skills root (native format, Scope::User)
│   ├── agents/          # AgentsSkills compat (Scope::User)
│   ├── claude/          # Claude compat (Scope::User)
│   ├── opencode/        # OpenCode compat (Scope::User)
│   ├── hermes/          # Hermes compat (Scope::User)
│   └── .vikram/         # state dir for the user root
│       ├── disabled.json    # disabled skill names
│       ├── trust-policy.json
│       ├── provenance.json
│       └── history/<name>/history.json + snapshots/
├── bundles/             # bundle definitions
├── main-agents/<slug>/skills   # persona roots (Scope::Persona)
├── agents/<slug>/skills
└── bots/<slug>/skills
```

## Project skill directories

`paths::project_skill_dirs(&Path)` returns directories under a workspace:

- `<workspace>/.vikram/skills/` (native)
- `<workspace>/skills/` (native)
- `<workspace>/.agents/skills/` (compat)
- `<workspace>/.claude/skills/` (compat)
- `<workspace>/.opencode/skills/` (compat)
- `<workspace>/.hermes/skills/` (compat)

Each is scanned with `Scope::Project`.

## State directory

`paths::state_dir()` returns `<user skills root>/.vikram/` — `$VIKRAM_HOME/skills/.vikram/`. State includes:

- `disabled.json` — set of disabled skill names
- `trust-policy.json` — trust configuration
- `provenance.json` — recorded install provenance
- `history/<skill-name>/history.json` and `history/<skill-name>/snapshots/` — per-skill history

## Environment variables

| Variable | Purpose |
| - | - |
| `VIKRAM_HOME` | Override home directory (used by tests and CI) |
| `EDITOR` | Editor for `vikram skills edit` |
| `GIT_TERMINAL_PROMPT` | Set to `0` to prevent git credential prompts during install |

## Test isolation

Tests that touch `VIKRAM_HOME` must serialize on a `static Mutex<()>` (see `runtime.rs:820-837` pattern). The `DiscoveryOptions::with_state_dir(dir)` and `Manager::at(root)` APIs allow full isolation without env vars.

## Process-global caveat

`VIKRAM_HOME` is process-global. Concurrent tests that set it will interfere. Always use `with_state_dir` or `Manager::at` when possible.
