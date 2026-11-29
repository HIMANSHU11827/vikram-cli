# `vikram skills` CLI reference

> Verified against `101895d` on 2026-11-27.

Every subcommand delegates to `vikram-skills`; none of the crate logic is reimplemented.
Handlers return `Result<(), String>`, and `crates/vikram-cli/src/main.rs` turns an `Err`
into `exit(...)` so the process exits 1. Source: `crates/vikram-cli/src/skills.rs`.

`vikram skills` with no subcommand is `vikram skills list`.

## Subcommands

| Command | Arguments / flags | Behaviour |
| - | - | - |
| `list` | `--json`, `--all`, `--scope <S>`, `--search <Q>` | resolved catalog as a table. `--all` shows every candidate, not just the winner. `--scope` is one of `persona`,`builtin`,`user`,`project`,`imported`,`external`. `--search` filters to `Catalog::search` hits |
| `search <query>` | — | same table, substring match on name, description, tags, categories; every whitespace-separated term must match |
| `show <name>` | `--lines <N>` (default 40, `0` prints all) | full metadata, resources, instructions |
| `validate [<path>]` | — | one directory via `Manager::validate` (frontmatter, lint budget issues, `vikram.tests` paths), or the whole catalog's discovery diagnostics when no path. Exit 1 if any diagnostic is `Error` |
| `create <name>` | `--description <D>` (required), `--from <dir>` | creates `<user skills>/<name>/SKILL.md`; `--from` copies an existing directory and rewrites its `name` |
| `edit <name>` | `--body <file>` | replaces the instruction body. Without `--body`, opens `$EDITOR`; refuses if `$EDITOR` is unset and refuses if the loaded body was truncated by the budget |
| `delete <name>` | `--yes` | moves the skill to `<state>/trash/<name>-<ts>`. Prompts; refuses when stdin is not a terminal and `--yes` is absent |
| `enable <name>` | — | removes the name from `disabled.json`. **The skill must exist in the catalog** |
| `disable <name>` | — | adds the name to `disabled.json`. **The skill must exist in the catalog** |
| `duplicate <name> <as>` | — | copies the directory, rewrites `name`, refuses an existing target |
| `export <name> <dest>` | — | writes a directory archive plus `EXPORT.json`; if `dest` is an existing directory the skill lands at `dest/<name>` |
| `import <path>` | — | copies a directory into the user skills root, name from frontmatter or directory. Strips `EXPORT.json` |
| `install <source>` | `--git`, `--rev <R>`, `--subdir <S>`, `--yes` | directory, `.tar.gz`, or git URL. See below |
| `bundles` | — | list bundles with member counts and a truncated description |
| `bundle show <name>` | — | members, `MISSING` markers, optional members with `installed`/`not installed`, and a resolve summary. Exit 1 if a required member is missing |
| `history <name>` | — | latest manifest plus `local changes: yes/no` |
| `rollback <name>` | `--yes` | restores the previous snapshot; warns first when local edits exist |
| `doctor` | — | home, state dir, user skills dir writability, existing project dirs, catalog stats, diagnostics, bundle count, trust policy |
| `reload` | — | rescans and prints `reloaded N skills`. There is no cache to invalidate |

## `install` in detail

- A source that looks like an archive (`.tar.gz`) is extracted to a temp dir and then
  treated as a directory install. If the extraction holds several skills, every one is
  installed.
- `--git` clones into `<state>/staging`, with `git clone --depth 1 --branch <rev>`, and
  `GIT_TERMINAL_PROMPT=0`. Network is refused unless the CLI has printed the source and
  the operator confirmed (or `--yes` was given).
- `--rev` is passed to `--branch`, so branches and tags work and a raw commit SHA does not.
  There is no `--branch` flag; it is `--rev`.
- An existing skill of the same name is **replaced**: the old directory is moved to
  `<state>/trash` first and the outcome prints `replaced: yes`. Install does not refuse to
  overwrite, and `Manager::create`/`import`/`duplicate`/`export` do (`AlreadyExists`).
- The directory name comes from frontmatter `name` (or the source directory name), and the
  copied `SKILL.md` is rewritten so its `name` matches. Install can never create a
  name/directory mismatch.

## Conventions

- `--json` emits `SkillRow` (`name`, `scope`, `trust`, `compat`, `version`, `enabled`,
  `valid`, `description`, `dir`), never crate internals.
- The table truncates name to 26, scope to 9, trust to 15, version to 9, enabled to 7 and
  description to 40 characters, counted in characters rather than bytes.
- `create`, `delete`, `duplicate`, `export`, `import`, `edit`, `enable`, `disable` all
  operate on the **user** skills root (`$VIKRAM_HOME/skills`), resolved through `Manager::new()`.
- `list`, `search`, `show`, `validate`, `doctor` and `reload` honour the full discovery set:
  persona (when one is active in the store), project roots for the workspace, user roots,
  and builtins.
- Every error reaches `exit()` in `main.rs`, which prints `vikram: <message>` on stderr and
  returns `ExitCode::FAILURE`.

## Environment

| Variable | Purpose |
| - | - |
| `VIKRAM_HOME` | Root for user state. Default `~/.vikram` |
| `EDITOR` | Used by `edit` when `--body` is absent |
| `GIT_TERMINAL_PROMPT` | Set to `0` internally for git installs |

## Examples

```sh
vikram skills list --scope user --search review
vikram skills show code-review --lines 0
vikram skills create release-notes --description "Draft release notes from a git range."
vikram skills validate ~/.vikram/skills/release-notes
vikram skills install ./release-notes --yes
vikram skills install https://host/repo --git --rev v1.2.0 --subdir skills/release-notes --yes
vikram skills doctor
```
