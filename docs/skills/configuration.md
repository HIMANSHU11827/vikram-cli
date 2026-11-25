# Configuration — VIKRAM_HOME and config paths

## `VIKRAM_HOME`

Every path in the skills system resolves relative to `VIKRAM_HOME`. The resolution logic is in
`crates/vikram-skills/src/paths.rs` (`paths::home()`), which mirrors `vikram-runtime::config::vikram_home()`:

1. If the `VIKRAM_HOME` environment variable is set and non-empty, use it.
2. Otherwise `$HOME/.vikram`.
3. On Windows without `HOME`, `$USERPROFILE/.vikram`.
4. Failing all three, `.vikram` under the current directory.

`config::vikram_home()` returns a `PathBuf`. All skill roots, state directories, and bundle paths derive from it.

## Directory layout under `VIKRAM_HOME`

```
$VIKRAM_HOME/
├── skills/              # User skills root (Scope::User)
│   ├── <name>/          # Native format
│   ├── agents/          # Agent Skills standard format (Compat::AgentsSkills)
│   ├── claude/          # Claude Code format
│   ├── opencode/        # OpenCode format
│   ├── hermes/          # Hermes format
│   └── .vikram/         # state dir for the user root
│       ├── disabled.json
│       ├── trust-policy.json
│       ├── provenance.json
│       └── history/<name>/history.json + snapshots/
├── bundles/             # Bundle definitions
├── main-agents/<slug>/skills   # persona roots (Scope::Persona)
├── agents/<slug>/skills
└── bots/<slug>/skills
```

There is no default `skills/imported` root: `Scope::Imported` is reachable only when a caller registers
such a root explicitly.

## Project roots

`paths::project_skill_dirs(workspace)` probes, in order:

- `<workspace>/.vikram/skills`
- `<workspace>/skills`
- `<workspace>/.agents/skills`
- `<workspace>/.claude/skills`
- `<workspace>/.opencode/skills`
- `<workspace>/.hermes/skills`

## State directory

State lives in `<user skills root>/.vikram/` — i.e. `$VIKRAM_HOME/skills/.vikram/`
(`paths::state_dir()`). It holds:

- `disabled.json` — set of disabled skill names
- `trust-policy.json` — deny rules and trusted sources
- `provenance.json` — recorded install provenance
- `history/<name>/history.json` and `history/<name>/snapshots/` — per-skill change history

## Environment variables

| Variable | Purpose |
| - | - |
| `VIKRAM_HOME` | Override the home directory (default: `~/.vikram`) |
| `EDITOR` | Editor for `vikram skills edit` (no default) |
| `GIT_TERMINAL_PROMPT` | Set to `0` by the installer to prevent interactive git prompts |

## Test isolation

Tests that touch `VIKRAM_HOME` must serialize on a `static Mutex<()>` because the variable is process-global.
The crate provides `DiscoveryOptions::with_state_dir(dir)` and `Manager::at(root)` for isolation without env vars.
