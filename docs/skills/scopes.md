# Scopes — where a skill lives and what that means

> Verified against `101895d` on 2026-11-27.

Scope is derived from the root a skill was found in. It is not a frontmatter field, and a
skill cannot choose its own scope. Source: `crates/vikram-skills/src/skill.rs`,
`paths.rs`, `trust.rs`.

## The six scopes

| Scope | `label()` | Where | Precedence | Trust |
| - | - | - | - | - |
| `Persona` | `persona` | `<home>/{main-agents,agents,bots}/<slug>/skills` | 60 | native → `UserTrusted`, else `Community` |
| `Builtin` | `builtin` | embedded in the binary | 50 | `Builtin` |
| `User` | `user` | `<home>/skills` plus its 4 compat subdirs | 40 | native → `UserTrusted`, else `Community` |
| `Project` | `project` | the 6 workspace roots | 30 | native + trusted → `ProjectTrusted`, else `Community` |
| `Imported` | `imported` | only a caller-added root | 20 | under `trusted_sources` → `Verified`, else `Community` |
| `External` | `external` | an explicitly added path | 10 | `Community` |

`Imported` has no default root. `Manager::import` copies into the **user** root, so an
imported skill is `Scope::User` on the next scan. The only way to get `Scope::Imported`
is `DiscoveryOptions::with_root(Scope::Imported, compat, path)`.

## Scope vs compat

- **Scope** answers "whose skill is this?" — six values.
- **Compat** answers "which directory convention held it?" — six values, one of which
  (`Codex`) no root produces.

A skill in `<home>/skills/claude` is `Scope::User`, `Compat::Claude` — and therefore
`Community`, not `UserTrusted`. Compat never raises trust.

## Precedence

When two skills share a directory name, both stay in `Catalog::entries[name]`, sorted
descending by precedence. `resolve(name)` returns the first; `conflicts()` returns all
multi-candidate names.

**Persona 60 > Builtin 50 > User 40 > Project 30 > Imported 20 > External 10.**

- A user skill shadows a project skill of the same name.
- A persona skill shadows a builtin of the same name.
- A builtin shadows a user skill of the same name.

## Scope and the CLI

| Command | Where it writes |
| - | - |
| `create`, `duplicate`, `import`, `edit`, `delete`, `enable`, `disable` | user root (`Manager::new()`) |
| `install` (directory, archive, git) | user root |
| `export` | the destination you give it, outside any root |

`vikram skills list --scope <persona\|builtin\|user\|project\|imported\|external>` filters
the table. `--scope imported` will be empty in a default installation because nothing
produces that scope.

## Scope and the runtime

`SkillRegistry::for_workspace(workspace)` scans user roots and project roots only
(`DiscoveryOptions::roots_only()` plus those roots), so **builtins are absent from the
prompt catalogue**. The CLI, which uses `DiscoveryOptions::default()`, does include them.
This is a real inconsistency: `vikram skills list` shows `skill-author` and `skill-audit`,
but `skill.load` in a session will not find them.

`for_workspace_and_persona` additionally scans one persona root, which is what the turn loop
uses.
