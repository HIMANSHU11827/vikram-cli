# Writing a VIKRAM skill

> Verified against `101895d` on 2026-11-27.

Audience: someone writing their first skill, from an empty directory to a skill the catalog
accepts and the agent can load.

Field-by-field detail is in `frontmatter-reference.md`. This is the path through it.

## What a skill is

A **directory containing `SKILL.md`**. No manifest, no registry entry, no build step. A
lowercase `skill.md` is accepted too. The directory name is the identity.
Source: `crates/vikram-skills/src/discovery.rs`, `metadata.rs`.

`SKILL.md` is two parts:

1. YAML frontmatter between two lines whose trimmed content is `---`.
2. A Markdown body, which becomes the instructions.

A skill adds **no capability**. `vikram-skills` "parses, validates, copies and describes" and
executes nothing. Tools are separate, registered at compile time and gated by policy.

`vikram.permissions` is a request, never a grant: entries become `PermissionRequest`s with
`Trust::External`, and only host content can grant. In the current build nothing even
converts them automatically.

## Directory layout

```text
changelog-entry/
├── SKILL.md              # required
├── scripts/
│   └── collect.sh        # ResourceKind::Script
├── references/
│   └── format.md         # ResourceKind::Reference
└── assets/
    └── logo.png          # ResourceKind::Asset
```

The three subdirectory names are convention, not requirement. Every file is classified by
extension (`skill.rs`, `ResourceKind::of`):

| Extension | Kind |
| - | - |
| `sh`, `bash`, `zsh`, `fish`, `py`, `js`, `mjs`, `cjs`, `ts`, `rb`, `pl`, `ps1`, `lua` | `Script` |
| `md`, `markdown`, `txt`, `rst`, `adoc` | `Reference` |
| `png`, `jpg`, `jpeg`, `gif`, `svg`, `webp`, `ico`, `pdf` | `Asset` |
| `tmpl`, `template`, `tpl`, `hbs`, `mustache`, `j2` | `Template` |
| `.agent`, or `agent.yaml`/`.json`/`.toml`, `agents.yaml`/`.json` | `AgentConfig` |
| anything else | `Other` |

`SKILL.md` itself is excluded from the inventory. Directory exclusions apply: `.git`,
`node_modules`, `target`, `.vikram`, `trash`, `staging`, `__pycache__`, `.venv`, `venv`,
`.hg`, `.svn`.

## A minimal skill that validates

`changelog-entry/SKILL.md`:

```markdown
---
name: changelog-entry
description: Writes a Keep-a-Changelog entry from a git range. Use when asked to update CHANGELOG.md after a release, or to turn commit subjects into release notes.
---

# Changelog entry

Read `git log <from>..<to> --oneline` and group the commits under Added, Changed,
Fixed, Removed.

1. One bullet per user-visible change. Skip internal refactors.
2. Keep the imperative mood: "Add", not "Added".
3. Append the pull request number when the subject carries one.

Ask for the version number before writing the heading. Never rewrite entries that
already sit above the new section.
```

Why it loads cleanly:

- `name` is lowercase, hyphenated, 15 bytes, and matches the directory.
- `description` is non-empty, under 1024 bytes, and under the 400-byte warning threshold.
- The body is far inside the 24 000-byte instruction budget.
- No unknown keys.

With extension metadata:

```yaml
vikram:
  version: "0.1.0"
  tags: [changelog, release]
  permissions: [fs.read:workspace, fs.write:workspace]
  tests: [references/format.md]
  activation: suggested
```

`permissions` is a declaration the policy engine may evaluate; `tests` is a list of
**relative paths** that `vikram skills validate` checks for existence. `requires` is stored
and displayed, and nothing resolves it — do not rely on it to pull in another skill.

## Naming rules

| Rule | Value |
| - | - |
| Maximum length | 64 **bytes** (`NAME_MAX`) |
| Allowed characters | lowercase `a-z`, digits `0-9`, `-` |
| First character | letter or digit |
| Trailing `-` | rejected |
| `--` | rejected |
| Empty | rejected |
| Match the directory name | mismatch is a `Warning`, not an error |

Equivalent regex: `^[a-z0-9]([a-z0-9-]*[a-z0-9])?$`, no `--`, at most 64 bytes.

| Rejected | Why |
| - | - |
| `PDF-Processing` | uppercase |
| `-pdf` | leading hyphen |
| `pdf--processing` | consecutive hyphens |
| `pdf_processing` | underscore |
| `café` | non-ASCII |
| a 65-byte name | over `NAME_MAX` |

An invalid **directory** name is fatal: the skill is not added to the catalog at all. An
invalid `name` field is also fatal. A missing `name` falls back to the directory name with a
warning.

## Writing the description

`description` is the routing surface: it is the only text the model sees before deciding to
call `skill.load`. It is also what `skill.search` and `Selector` match against.

Bad: `Helps with changelogs.`

Good: `Writes a Keep-a-Changelog entry from a git range. Use when asked to update CHANGELOG.md after a release, or to turn commit subjects into release notes.`

The good one names the artifact, the input, the verb and two triggers. Limits: non-empty,
1024 bytes hard, 400 bytes warning. Write to the 400 mark and stop.

## Progressive disclosure and budgets

| Stage | Loads | When | Budget |
| - | - | - | - |
| A. Catalogue | name, description, scope | every turn | `catalog_bytes` 16 000 total |
| B. Instructions | the `SKILL.md` body | on `skill.load` | `instruction_bytes` 24 000 |
| C. Resource | one file | on `skill.read` | `resource_bytes` 12 000 |

`total_skill_bytes` (48 000) covers a body plus its listed resources; `max_resources` is 32.

What that means for an author:

- The body is charged to every load. Keep it to what the task needs.
- Detail goes in `references/`, read only when the body tells the model to read it.
- A body that hits the truncation marker is doing too much. The marker is
  `… (truncated at 24000 bytes; read <first reference> for the rest)`.
- A resource over 12 000 bytes cannot be read at all.
- `vikram skills validate` runs the same budget checks as the loader and reports errors
  before the model ever sees the skill.

## Where skills live

| Root | Scope | Compat |
| - | - | - |
| `<home>/skills` | User | Native |
| `<home>/skills/agents` | User | AgentsSkills |
| `<home>/skills/claude` | User | Claude |
| `<home>/skills/opencode` | User | OpenCode |
| `<home>/skills/hermes` | User | Hermes |
| `<ws>/.vikram/skills` | Project | Native |
| `<ws>/skills` | Project | Native |
| `<ws>/.agents/skills` | Project | AgentsSkills |
| `<ws>/.claude/skills` | Project | Claude |
| `<ws>/.opencode/skills` | Project | OpenCode |
| `<ws>/.hermes/skills` | Project | Hermes |
| `<home>/{main-agents,agents,bots}/<slug>/skills` | Persona | Native |
| compiled into the binary | Builtin | Native |

`<home>` is `$VIKRAM_HOME` when set, otherwise `~/.vikram`.

Discovery stops at `max_depth` 3 below a root, skips symlinks unless `follow_symlinks` is
set, and skips `default_excludes` by name.

Precedence, highest first:

| Scope | Rank |
| - | - |
| Persona | 60 |
| Builtin | 50 |
| User | 40 |
| Project | 30 |
| Imported | 20 |
| External | 10 |

Two consequences that decide where you put a file:

- **A user skill beats a project skill of the same name.** `~/.vikram/skills/x` shadows
  `<ws>/.vikram/skills/x`. `vikram skills list --all` shows both.
- **A builtin beats a user skill, and a persona skill beats a builtin.** A user skill named
  `skill-author` is invisible while the builtin exists.

Disabled skills stay in the catalog with `enabled: false`, read from
`<home>/skills/.vikram/disabled.json`. Delete moves a skill to
`<home>/skills/.vikram/trash/<name>-<ts>`.

## Trust

`TrustPolicy::level_for(scope, compat, dir)`:

| Case | Level |
| - | - |
| deny match | `Untrusted` |
| builtin | `Builtin` |
| persona, native | `UserTrusted` |
| persona, non-native | `Community` |
| user, native (only `<home>/skills` itself) | `UserTrusted` |
| user, a compat subdirectory | `Community` |
| project, native, `project_trusted` | `ProjectTrusted` |
| project, anything else | `Community` |
| imported under `trusted_sources` | `Verified` |
| imported otherwise, or external | `Community` |

| Level | `allows_scripts()` | `allows_activation()` |
| - | - | - |
| `Builtin` | yes | yes |
| `Verified` | yes | yes |
| `UserTrusted` | yes | yes |
| `ProjectTrusted` | no | yes |
| `Community` | no | yes |
| `Untrusted` | no | no |

What a skill can never do:

1. Grant a permission. Requests originate at `Trust::External`.
2. Have its scripts read at `ProjectTrusted`, `Community` or `Untrusted`.
3. Widen the tool list. `allowed-tools` is stored and ignored.
4. Escape its directory. Resource reads go through `resolve_within` and refuse symlinks.
5. Raise its own level. The level comes from the root.

Note the second row of the trust table carefully: putting a skill in
`<home>/skills/claude` to "keep it tidy" drops it from `UserTrusted` to `Community`, which
means its scripts can no longer be read.

## Authoring checklist

- [ ] Directory name and `name` match, lowercase, hyphens, at most 64 bytes.
- [ ] `SKILL.md` opens with `---` on line 1 and closes with another `---`.
- [ ] `description` is non-empty, under 400 bytes, names the artifact and the trigger.
- [ ] The body states the steps and fits 24 000 bytes without truncation.
- [ ] Long material sits in `references/` and is referenced by relative path.
- [ ] `vikram.permissions` lists only verbs the body actually needs, spelled
      `action:resource`.
- [ ] `vikram.tests`, if used, lists relative paths that exist.
- [ ] `vikram.activation: manual` if you never want the selector to pick it — and remember
      the runtime does not run the selector, so that is documentation, not a switch.
- [ ] `vikram skills validate <dir>` reports no `Error`, and `vikram skills show <name>`
      prints what you meant.

## Known drift

1. **`description` limits are bytes, not characters.** A non-ASCII description hits 1024
   sooner than it looks.
2. **`requires` is inert.** No dependency resolution, no `MissingDependency` from a skill.
3. **`allowed-tools` is inert.** Do not treat it as a safety boundary.
4. **`Scope::Imported` has no root.** `import` writes to the user root, so an imported skill
   is `Scope::User` on the next scan.
5. **Compat never raises trust, only lowers it.** The native user root is the only
   `UserTrusted` user location.
6. **Builtins are invisible to the runtime.** `vikram skills list` shows them; `skill.load`
   inside a session cannot find them, because the runtime registry excludes builtins.
