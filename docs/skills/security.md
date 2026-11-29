# Security — threat model and mitigations

> Verified against `101895d` on 2026-11-27.

## Core principle

A skill is **instructions, not code**. `vikram-skills` parses, validates, copies and
describes. Nothing in it executes skill content. Execution happens only when the model
follows the instructions and invokes a tool, under that tool's own permission check.

## Trust levels

| Level | Meaning |
| - | - |
| `Builtin` | embedded via `include_str!` |
| `Verified` | `Imported` scope under a `trusted_sources` prefix |
| `UserTrusted` | native layout in a user or persona root |
| `ProjectTrusted` | native project skill with `project_trusted = true` |
| `Community` | non-native layout, untrusted project, untrusted import, external path |
| `Untrusted` | matched by a `deny` entry |

Full mapping in `trust-model.md`.

## What a skill can and cannot do

**Can:**
- Put its name and description in the prompt: the catalogue is a `System` message marked
  `Trust::External`.
- Return its body as `skill.load` output, also external.
- Reference resources and scripts (the model must ask for each one).
- Declare permissions — a request string that nothing evaluates automatically today.

**Cannot:**
- Override the system preamble or the host contract; skill text is never `Trust::Host`.
- Grant itself permissions.
- Execute automatically.
- Read outside its own directory through `skill.read` (`resolve_checked`).
- Change its own trust level (derived from the root).

## Threat: prompt injection via a skill body

Two surfaces:

1. The catalogue line. It is `- {name}: {description} [{scope}]` — attacker-controlled
   description text goes into a system message at external trust. A description can contain
   imperative text.
2. `skill.load` output — the full body, also external.

Mitigations that exist:

- The catalogue is metadata only; bodies are opt-in per name.
- Everything is `Trust::External`, so a policy engine that only lets host content change
  rules is not bypassed by text alone. Skill text cannot claim to be host instructions.
- `deny` can block a name or path before it is listed (it becomes `Untrusted`).
- The catalogue is capped at 16 000 bytes, bounding how much text one turn carries.

Mitigations that do **not** exist: no scanning of description text, no provenance check
before listing, no allowlist by default.

## Threat: path traversal

- `resolve_within` rejects empty paths, absolute paths, `..`, `\` and NUL, and re-checks
  that the result is still under the root.
- `resolve_checked` additionally refuses a symlink anywhere on the path unless the caller
  explicitly allows following.
- `skill.read` calls `read_resource`, which uses `resolve_checked(..., false)`.
- Directory identity is validated by `SkillId::new` before it is joined onto a root.

## Threat: untrusted scripts

- Scripts are classified by extension (`sh`, `bash`, `zsh`, `fish`, `py`, `js`, `mjs`,
  `cjs`, `ts`, `rb`, `pl`, `ps1`, `lua`).
- `Loader::read_resource` refuses a script outright (`UntrustedScript`); `read_script` only
  works at `Builtin`, `Verified` or `UserTrusted`.
- Nothing executes them. Shell execution goes through the shell tool and the normal
  approval path; there is no sandbox.
- `allowed-tools` is not enforcement — do not rely on it for safety.

## Operator controls

| Control | Effect |
| - | - |
| `vikram skills delete <name>` | moves the directory to trash (recoverable) |
| `vikram skills disable <name>` | sets `enabled: false`; **does not** remove it from the prompt catalogue or block `skill.load` |
| `deny` in `trust.json` | `Untrusted` level; excludes it from `Selector` output |
| `project_trusted` | controls `ProjectTrusted` vs `Community` for native project skills |

## What is not defended

- No code signing, no integrity verification, no publisher identity.
- No sandbox for scripts.
- No `allowed-tools` enforcement.
- A malicious description is still injected into the prompt; only a deny rule or deletion
  stops it.
- `install` replaces an existing skill of the same name without asking when `--yes` is
  given; the old copy goes to trash, so the change is recoverable but not prevented.
