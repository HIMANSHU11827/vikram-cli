# Scopes — where a skill lives and what that means

A skill's **scope** is the category it was discovered in. Scope determines trust level, precedence in listings,
and which CLI operations are allowed. Scope is not a field in `SKILL.md`; it is derived from the directory the
skill was found in.

## The six scopes

| Scope | Where it lives | Trust level (default) | Precedence (higher wins) |
| - | - | - | - |
| `Persona` | `<VIKRAM_HOME>/{main-agents,agents,bots}/<slug>/skills` | `UserTrusted` if native, else `Community` | 60 |
| `Builtin` | Embedded in the binary (`builtin::catalog()`) | `Builtin` | 50 |
| `User` | `<VIKRAM_HOME>/skills` and its `agents`/`claude`/`opencode`/`hermes` subdirs | `UserTrusted` if native, else `Community` | 40 |
| `Project` | `.vikram/skills`, `skills`, `.agents/skills`, `.claude/skills`, `.opencode/skills`, `.hermes/skills` under the workspace | `ProjectTrusted` if native and project trusted, else `Community` | 30 |
| `Imported` | A root a caller adds explicitly; no default user root produces it | `Verified` if under a trusted source, else `Community` | 20 |
| `External` | Any path passed explicitly (`Manager::at`) | `Community` | 10 |

## Discovery roots

`paths::user_skill_dirs()` returns `(Scope, Compat, PathBuf)` triples in this order:

1. `<home>/skills` — `Scope::User`, `Compat::Native`
2. `<home>/skills/agents` — `Scope::User`, `Compat::AgentsSkills`
3. `<home>/skills/claude` — `Scope::User`, `Compat::Claude`
4. `<home>/skills/opencode` — `Scope::User`, `Compat::OpenCode`
5. `<home>/skills/hermes` — `Scope::User`, `Compat::Hermes`

`paths::persona_skill_dirs(home, slug, kind)` adds the persona root, which outranks all of the above.

`paths::project_skill_dirs(workspace)` probes, in this order: `.vikram/skills`, `skills`,
`.agents/skills`, `.claude/skills`, `.opencode/skills`, `.hermes/skills`.

## Scope vs compat

- **Scope** = trust category (where it lives). Six values.
- **Compat** = format dialect. `Native`, `AgentsSkills`, `Claude`, `OpenCode`, `Hermes`, `Codex`. Determines which
  frontmatter fields are expected and how the body is parsed.

A skill in `<home>/skills/claude` has scope `User` and compat `Claude`. A skill in `<project>/.agents/skills` has
scope `Project` and compat `AgentsSkills`.

## Scope and precedence

When two skills share a name, the candidates are kept in `Catalog::entries[name]` as a `Vec`, sorted by scope
precedence descending. `resolve(name)` returns the precedence winner; `conflicts()` returns every name with more
than one candidate. Nothing is dropped by rank — only `disabled` filtering removes a skill from activation.

Higher precedence wins: **Persona (60) > Builtin (50) > User (40) > Project (30) > Imported (20) > External (10)** —
so a user skill shadows a project skill of the same name, and a persona skill shadows both.

## Scope and the CLI

- `vikram skills list --scope <persona|builtin|user|project|imported|external>` filters by scope.
- `vikram skills create` creates in the user root (scope `User`).
- `vikram skills import` copies into the user root too; it does not create an `Imported` scope on the next scan
  (that scope exists only when a caller registers such a root).
- `vikram skills install` (git) creates in the user root (scope `User`).

## Scope and the trust model

Trust level is derived from scope + compat + policy. See `docs/skills/permissions.md` for the full `level_for`
mapping. The key invariant: scope determines the *starting* trust, policy can only downgrade (deny), never upgrade.
