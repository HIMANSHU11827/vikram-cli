# Skill discovery and precedence

> Verified against `101895d` on 2026-11-27.

Discovery is one sequential pass over a list of roots, in memory, per call. There is no
database and no on-disk index. Source: `crates/vikram-skills/src/discovery.rs`,
`crates/vikram-skills/src/paths.rs`.

## Roots

Three functions produce `(Scope, Compat, PathBuf)` triples.

`paths::user_skill_dirs()` — `<home>/skills` in this order:

| Path | Scope | Compat |
| - | - | - |
| `<home>/skills` | User | Native |
| `<home>/skills/agents` | User | AgentsSkills |
| `<home>/skills/claude` | User | Claude |
| `<home>/skills/opencode` | User | OpenCode |
| `<home>/skills/hermes` | User | Hermes |

`paths::project_skill_dirs(workspace)`:

| Path | Scope | Compat |
| - | - | - |
| `<ws>/.vikram/skills` | Project | Native |
| `<ws>/skills` | Project | Native |
| `<ws>/.agents/skills` | Project | AgentsSkills |
| `<ws>/.claude/skills` | Project | Claude |
| `<ws>/.opencode/skills` | Project | OpenCode |
| `<ws>/.hermes/skills` | Project | Hermes |

`paths::persona_skill_dirs(home, slug, kind)` — one root:
`<home>/{main-agents,agents,bots}/<slug>/skills`, `Scope::Persona`, `Compat::Native`.

There is no `imported` root. `<home>/skills/.vikram` is the state directory, excluded by
name so it is never read back as skills.

## Scan order

`collect_sources` assembles the roots in this order:

1. the persona root, when `DiscoveryOptions::persona` is set;
2. project roots, when `workspace` is set;
3. user roots, when `include_user` is true (default);
4. `opts.extra`, in the order added by `with_root`.

Then, if `include_compat` is false, every non-`Native` root is dropped.

Builtins are added **before** all of them, as a separate block, when
`include_builtin` is true (default). Their `dir` is the virtual `<builtin>/<name>`.

Note the distinction: scan **order** is persona → project → user. Precedence **order**
is persona → builtin → user → project. They disagree on purpose — the final `Vec` per
name is sorted by `Scope::precedence()`, so scan order only breaks ties between equal
scopes.

## Walk rules

- `DiscoveryOptions::max_depth` defaults to 3 (`0` means unlimited). Depth counts from
  each root; a skill directory is collected when a directory contains `SKILL.md`.
- `find_skill_file` accepts `SKILL.md` and `skill.md`.
- A root that does not exist is skipped silently, contributes no source, and produces no
  diagnostic.
- `default_excludes` is: `.git`, `.hg`, `.svn`, `node_modules`, `target`, `__pycache__`,
  `.venv`, `venv`, `.vikram`, `trash`, `staging`. Matching is by exact name, not glob.
- When the user skills root itself is scanned, the four compat subdirectories
  (`agents`, `claude`, `opencode`, `hermes`) are added to the exclusion set so the parent
  scan does not claim their children twice.
- Symlinks are skipped with an `Info` diagnostic unless `follow_symlinks` is true. A
  followed symlink that resolves outside its source root is refused with a `Warning`, and
  a `SKILL.md` that is itself a symlink is refused. Canonical directories are walked once,
  so a symlink loop cannot recurse forever.
- Discovery is single-threaded. `CatalogStats` reports `sources`, `dirs_scanned`,
  `skills`, `duplicates`, `invalid`, `disabled`.

## Identity and precedence

A skill's identity is its **directory name**. `SkillId::new(dir_name)` runs the same
validation as frontmatter `name`; a directory whose name fails validation produces an
`Error` diagnostic and is not added at all. Frontmatter `name` must equal the directory
name to avoid a warning; the skill still resolves under the directory name.

When two skills share a directory name, both are kept in `Catalog::entries[name]` as a
`Vec`. Nothing is merged and nothing is dropped. The list is sorted with a stable sort by
`Scope::precedence()` descending, so equal scopes keep scan order.

| Rank | Scope | `precedence()` |
| - | - | - |
| 60 | `Persona` | 60 |
| 50 | `Builtin` | 50 |
| 40 | `User` | 40 |
| 30 | `Project` | 30 |
| 20 | `Imported` | 20 |
| 10 | `External` | 10 |

Consequences that surprise people:

- A **user** skill shadows a **project** skill of the same name (40 beats 30). A skill in
  `.vikram/skills` loses to `~/.vikram/skills`.
- A **persona** skill shadows a builtin (60 beats 50). A builtin shadows user and project.
  A skill named `skill-author` in your user root never appears while the builtin exists.

`resolve(name)` returns the first entry. `list()` returns one per name (the winners).
`conflicts()` returns every name with more than one candidate, and discovery adds one
`Info` diagnostic per duplicate naming all sources.

## Disabled filtering

`disabled.json` in the state directory is a JSON array of skill names. A disabled skill
stays in the catalog with `enabled: false`, and `Catalog::disabled()` unions the file's
names with any resolved candidate that is not enabled.

A corrupt or unreadable `disabled.json` fails closed: an `Error` diagnostic is recorded and
**every** skill reports as disabled for that scan. It is never treated as an empty list.

`Manager::enable` / `Manager::disable` are idempotent and do not require the skill to
exist. The CLI wrappers do: `vikram skills enable|disable` resolves the name against the
catalog first, so a typo cannot write a junk entry that disables a future skill.

## Diagnostics

Every skill that cannot be parsed stays in the catalog with `valid: false` and an `Error`
diagnostic carrying the path. `Catalog::diagnostics_at(level)` filters; `diagnostics` is
the full audit trail. Levels are `Info`, `Warning`, `Error`, and `diagnostics_at(Warning)`
includes `Error` because the levels are ordered.

Nothing in discovery is silently dropped except entries excluded by name, symlinks when
`follow_symlinks` is false, and directories deeper than `max_depth`.
