# Troubleshooting

> Verified against `101895d` on 2026-11-27.

## "no skills available" from `skill.list`

- The runtime registry scans the **workspace's project roots plus the user roots**, and
  nothing else. If you are running in a directory that is not the project root, the project
  roots are under the wrong tree.
- `<VIKRAM_HOME>/skills` must exist (default `~/.vikram/skills`). A missing root is skipped
  silently, with no diagnostic — that is by design, not a bug to hunt.
- Each skill needs a directory whose name passes validation and a `SKILL.md` (or
  `skill.md`) inside it.
- `vikram skills doctor` prints the roots it probed and the catalog stats.

## `vikram skills list` shows a skill that `skill.load` cannot find

Check if it is a **builtin**. `skill-author` and `skill-audit` are compiled into the binary
and appear in the CLI (which includes builtins), but the runtime registry does not include
builtins, so `skill.load` answers `skill not found: skill-author`. This is a real gap, not a
configuration problem.

## "name does not match directory"

``name `x` does not match its directory `y` `` is a `Warning`. The skill loads under the
**directory** name. Fix the frontmatter or rename the directory; `vikram skills create`
already writes a matching pair.

## "missing `description`"

`description` is the only required field. A whitespace-only value counts as missing. Add it
and re-run `vikram skills validate <dir>`.

## "invalid skill name"

The directory name must be at most 64 bytes of lowercase ASCII letters, digits and `-`,
start with a letter or digit, and contain no trailing `-` or `--`. An invalid directory name
is an `Error` diagnostic and the directory is not added to the catalog at all — so it also
disappears from `list`.

## "budget exceeded" / body truncated

- Body card is `instruction_bytes` (24 000 bytes). Move detail into `references/`; a body
  that needs the truncation marker is doing too much.
- Catalogue card is `catalog_bytes` (16 000 bytes) for all skills together. It truncates
  alphabetically at a line boundary; the last skills simply stop appearing.
- A resource over `resource_bytes` (12 000) cannot be read at all — `TooLarge`.

## "path escapes its root"

Resource paths must be relative, inside the skill directory, with no `..`, no leading `/`,
no backslash and no NUL. Symlinks inside a skill are refused unless the caller opted in;
`skill.read` never opts in.

## Git install fails

- `git` must be on `PATH`.
- Network is refused until consent: `install --git` prints the source and asks; without a
  terminal, pass `--yes`.
- `--rev` is passed to `git clone --branch`, so branches and tags work and a **raw commit
  SHA does not**. Use a tag or branch name.
- `GIT_TERMINAL_PROMPT=0` is set, so a private URL fails immediately instead of hanging.
- `--subdir` must stay inside the checkout; a symlink that escapes it is refused.

## "already exists"

`create`, `import`, `duplicate` and `export` refuse an existing target. `install` is the
exception: it replaces, moving the old copy to `<state>/trash/` and printing
`replaced: yes`.

## Disable does not hide the skill

Correct — `disabled.json` is read by the CLI's `ENABLED` column and by `Selector`, which
the runtime does not call. `SkillRegistry::list()` and `skill.load` ignore it. Delete or
move the directory to remove it from the catalogue.

## Everything is disabled at once

`disabled.json` could not be parsed. Discovery fails closed: one `Error` diagnostic saying
`cannot read disabled list; treating every skill as disabled`, and every skill reports
`enabled: false`. Fix or delete the file.

## TUI skills overlay is empty

The overlay scans `app.workspace_root`, falling back to the current directory. Start VIKRAM
from the project root, or check that the user root exists. Press `F8` to open it.

## Debugging commands

```sh
vikram skills doctor
vikram skills list --all
vikram skills list --json
vikram skills show <name> --lines 0
vikram skills validate ~/.vikram/skills/<name>
```
