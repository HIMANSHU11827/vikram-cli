# Skill discovery and precedence

Discovery is a single pass over a list of roots. There is no database and no cache beyond the in-memory `Catalog`.

## Roots

Roots come from two functions, both returning `(Scope, Compat, PathBuf)`:

- `paths::user_skill_dirs()` — user-level roots, in order:
  1. `<home>/skills` (Native, `Scope::User`)
  2. `<home>/skills/agents` (AgentsSkills compat)
  3. `<home>/skills/claude`
  4. `<home>/skills/opencode`
  5. `<home>/skills/hermes`
- `paths::persona_skill_dirs(home, slug, kind)` — `<home>/{main-agents,agents,bots}/<slug>/skills`
  (`Scope::Persona`), the highest-precedence root.
- `paths::project_skill_dirs(workspace)` — `.vikram/skills`, `skills`, `.agents/skills`,
  `.claude/skills`, `.opencode/skills`, `.hermes/skills` under the workspace.

`DiscoveryOptions::roots_only()` starts empty; `.with_root(scope, compat, root)` adds a root. `.with_state_dir(dir)`
sets where disabled lists and trust policy live. `.with_trust(policy)` injects the policy (default is all-false).

## Walk rules

- `DiscoveryOptions::max_depth` defaults to 3; `0` means unlimited. A root that does not exist is
  skipped silently (no diagnostic).
- Hidden/excluded directories (`default_excludes`: `.git`, `node_modules`, `target`, `.vikram`, …)
  are pruned by name.
- Symlinks are skipped with an `Info` diagnostic unless `follow_symlinks` is set; a followed symlink
  that resolves outside its source root is refused, and a `SKILL.md` that is itself a symlink is
  refused. Canonical directories are walked once, so a symlink loop cannot recurse forever.
- A directory counts as a skill when it contains `SKILL.md` (`find_skill_file`); otherwise it is
  descended into, up to `max_depth`.
- Discovery is sequential and single-threaded; stats report `dirs_scanned` and the skill count.

## Identity and precedence

A skill's identity is its **directory name**, not its frontmatter `name`. The frontmatter `name` must equal the
directory name; a mismatch is a warning (R4) and the skill still loads under the directory name.

When two skills share a directory name across roots, both are kept in `Catalog::entries[name]` as a `Vec`. They are
**not merged**. `resolve(name)` returns the first entry, which is the precedence winner. `list()` returns one per
name (the winner). `conflicts()` returns every name with more than one candidate.

Precedence order (higher sorts first):

| Rank | Scope |
| - | - |
| 60 | `Persona` |
| 50 | `Builtin` |
| 40 | `User` |
| 30 | `Project` |
| 20 | `Imported` |
| 10 | `External` |

So a persona skill beats a builtin beats a user skill beats a project skill. Sorting is not
overwriting: nothing is dropped by rank, only by `disabled` filtering.

## Disabled filtering

`disabled.json` (at the state dir) is a list of skill names. A disabled skill still appears in the catalog with
`enabled = false` and is excluded from activation. `enable`/`disable` are idempotent and do not require the skill to
exist (D8).

## Diagnostics

Every skill that cannot be parsed produces a `Diagnostic` with a level (`Error`, `Warning`, `Info`) and the path.
`Catalog::diagnostics_at(level)` filters. `Catalog::diagnostics` (the full list) is the audit trail; nothing is
silently dropped.
