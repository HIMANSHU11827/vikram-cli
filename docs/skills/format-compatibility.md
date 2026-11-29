# Format compatibility — Native, Agents, Claude, OpenCode, Hermes, Codex

> Verified against `101895d` on 2026-11-27.

`Compat` records **which directory convention a skill was found in**. It does not select a
parser: `SkillMetadata::from_frontmatter` reads every skill the same way, and the frontmatter
subset is identical for all six values. Source: `crates/vikram-skills/src/skill.rs`,
`crates/vikram-skills/src/paths.rs`, `crates/vikram-skills/src/trust.rs`.

## Compat values

| Compat | `label()` | Produced by |
| - | - | - |
| `Native` | `native` | `<home>/skills`, `<ws>/.vikram/skills`, `<ws>/skills`, a persona's `skills/` |
| `AgentsSkills` | `agents` | `<home>/skills/agents`, `<ws>/.agents/skills` |
| `Claude` | `claude` | `<home>/skills/claude`, `<ws>/.claude/skills` |
| `OpenCode` | `opencode` | `<home>/skills/opencode`, `<ws>/.opencode/skills` |
| `Hermes` | `hermes` | `<home>/skills/hermes`, `<ws>/.hermes/skills` |
| `Codex` | `codex` | **no root** — no function in `paths.rs` returns it |

`Compat::Codex` exists in the enum so the type can express it. Nothing produces it, and no
code branches on it. A Codex-style skill directory is read as whatever layout it sits in.

## What compat actually changes

Exactly one thing: the trust level, through `TrustPolicy::level_for`, and only in the
native/non-native direction.

| Scope | Compat | Level |
| - | - | - |
| Builtin | any | `Builtin` |
| Persona | Native | `UserTrusted` |
| Persona | non-native | `Community` |
| User | Native | `UserTrusted` |
| User | non-native | `Community` |
| Project | Native and `project_trusted` | `ProjectTrusted` |
| Project | Native, not trusted | `Community` |
| Project | non-native | `Community` (even when trusted) |
| Imported | under `trusted_sources` | `Verified` |
| Imported | otherwise | `Community` |
| External | any | `Community` |
| any | matches `deny` | `Untrusted` |

Two consequences:

- `<home>/skills/agents` is `Compat::AgentsSkills`, so its skills are **`Community`**, not
  `UserTrusted`. The compat subdirectories under the user root are not as trusted as the
  native root.
- A `.claude/skills` skill and a `.agents/skills` skill in the same workspace get the same
  level (`Community`). Format is not a signal; location and layout are.

## What compat does not change

- **Parsing.** There is no per-format frontmatter dialect. `allowed-tools` vs
  `allowed_tools` is an alias for everyone. A comma-separated string is one tool name —
  `Yaml::strings()` does not split on commas, so write a YAML list. There is no
  Claude-specific normalisation, no OpenCode V1/V2 handling, and no `agents/openai.yaml`
  sidecar read.
- **Resources.** `ResourceKind::AgentConfig` is claimed for extensions `.agent` and for
  the bare filenames `agent.yaml`, `agent.json`, `agent.toml`, `agents.yaml`,
  `agents.json`. That is a filename classification only; nothing parses those files.
- **Scripts.** `allows_scripts()` is a property of the trust level, so a native user skill
  can have its scripts read while a Claude-layout one cannot.

## Conversion

There is no converter. `vikram skills duplicate <name> <as>` copies within the user root and
keeps the source's files, so the copy is discovered with the compat of wherever you put it,
not of where it came from. To change formats, copy the directory into a root with the
target convention and fix the frontmatter by hand.

`vikram skills export <name> <dest>` writes the skill's files plus `EXPORT.json`
(`name`, `version`, `content_hash`, `exported_ms`, `source`); `import` ignores
`EXPORT.json` when reading.
