# Configuration — VIKRAM_HOME and config paths

> Verified against `101895d` on 2026-11-27.

## `VIKRAM_HOME`

Everything resolves through `paths::home()` in `crates/vikram-skills/src/paths.rs`:

1. `VIKRAM_HOME`, when set and non-empty.
2. `$HOME/.vikram`.
3. `$USERPROFILE/.vikram` (Windows without `HOME`).
4. `.vikram` under the current directory.

## Directory layout

```text
$VIKRAM_HOME/
├── skills/                    # user root, Scope::User, Compat::Native
│   ├── <name>/SKILL.md
│   ├── agents/                # Compat::AgentsSkills (Community trust)
│   ├── claude/                # Compat::Claude       (Community trust)
│   ├── opencode/              # Compat::OpenCode     (Community trust)
│   ├── hermes/                # Compat::Hermes       (Community trust)
│   ├── trash/<name>-<ts>/     # deleted skills, recoverable
│   └── .vikram/               # state directory
│       ├── disabled.json
│       ├── trust.json
│       └── history/<name>/history.json + snapshots/
├── bundles/                   # bundle definitions
├── main-agents/<slug>/skills  # persona root, Scope::Persona
├── agents/<slug>/skills
└── bots/<slug>/skills
```

`paths::state_dir()` is `<home>/skills/.vikram`. `paths::bundles_dir()` is
`<home>/bundles`.

There is no `skills/imported` root. `Scope::Imported` exists in the type system and has a
precedence, but no default path produces it; a caller must add one with
`DiscoveryOptions::with_root(Scope::Imported, compat, path)`.

## State files

| File | Written by | Read by |
| - | - | - |
| `disabled.json` | `Manager::enable/disable` | `Catalog::discover` |
| `trust.json` | nothing in the CLI (`TrustPolicy::save` exists) | `TrustPolicy::load` |
| `history/<name>/history.json` | `Installer::record` | `History::load`, `vikram skills history/rollback` |
| `history/<name>/snapshots/<ts>/` | `History::snapshot` during install | `History::rollback` |
| `trash/` | `Manager::delete`, `Installer::place` (replaced skills) | nobody |
| `staging/` | `Installer`, `Manager` (transient) | nobody |

`paths::provenance_path()` exists and returns `<state_dir>/provenance.json`, but **no code
writes that file**. Install provenance lives in the history manifest instead
(`source`, `rev`, `content_hash`). Treat `provenance.json` as a reserved name, not a
feature. The builtin `skill-audit` skill still tells you to read it; that step is stale.

## Project roots

`paths::project_skill_dirs(workspace)`, in order:

- `<ws>/.vikram/skills` (Native)
- `<ws>/skills` (Native)
- `<ws>/.agents/skills` (AgentsSkills)
- `<ws>/.claude/skills` (Claude)
- `<ws>/.opencode/skills` (OpenCode)
- `<ws>/.hermes/skills` (Hermes)

## Environment variables

| Variable | Purpose |
| - | - |
| `VIKRAM_HOME` | override the home directory |
| `EDITOR` | editor for `vikram skills edit`; no default |
| `GIT_TERMINAL_PROMPT` | set to `0` by the installer for git clones |

## Test isolation

`VIKRAM_HOME` is process-global. Prefer the explicit constructors, which never read the
environment:

- `DiscoveryOptions::with_home(dir)` and `with_state_dir(dir)`
- `DiscoveryOptions::with_trust(policy)`
- `Manager::at(root)`
- `History::load_in(state_dir, name)`, `TrustPolicy::load_in(state_dir)`,
  `BundleIndex::load_in(dir)`

Tests that must set `VIKRAM_HOME` have to serialize on a mutex, since env mutation races
across test threads.
