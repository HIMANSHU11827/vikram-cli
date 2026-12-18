# Local profiles (`--profile`)

## Scope

This increment closes comparison gap A12: `vikram-os` accepts a global
`--profile <name>` flag that isolates the Vikram home directory, matching the
shape of MiniMax Code's `--profile` handling.

A profile relocates only `VIKRAM_HOME`, which holds `config.json`, `.env`,
skills, commands, plugins, and MCP configuration. Kernel state (`kernel.db`,
sessions, artifacts) still follows `--data-dir`; combine `--profile` with
`--data-dir` for full isolation.

## Behavior

- `--profile <name>` resolves to `<HOME>/.vikram-<name>` and sets
  `VIKRAM_HOME` before the Tokio runtime starts, so every command
  (`config`, `doctor`, `run`, `tui`, `acp`, ...) sees the same isolated home.
- Names must be 1–32 ASCII letters, digits, `-`, or `_`, start with a letter or
  digit, and not be a reserved Windows device name (`CON`, `NUL`, `COM1`, ...).
  Names such as `.`, `..`, `../escape`, or `.hidden` are rejected.
- `--profile` cannot be combined with an explicit non-empty `VIKRAM_HOME`
  (fails closed instead of silently overriding it).
- Invalid names, the `VIKRAM_HOME` conflict, and a missing `HOME`/`USERPROFILE`
  exit with code 3 (`Config`) before any directory is created.
- The flag is global, so it parses before or after subcommands and nested
  subcommands (`vikram-os --profile work doctor` and
  `vikram-os config get confinement --profile work`).
- On macOS, the Seatbelt sandbox now always denies the resolved `VIKRAM_HOME`,
  including profile homes such as `~/.vikram-<name>` inside `$HOME`, because
  their `.env` may carry provider keys. Sandboxed children continue to scrub
  `VIKRAM_HOME` from their environment.

## Implementation

- `crates/vikram-os/src/profile.rs`: name validation and
  `resolve_profile_home`, with unit tests for valid/invalid names, home
  resolution, conflict rejection, missing `HOME`, and validation-before-
  conflict ordering.
- `crates/vikram-os/src/main.rs`: global `--profile` flag; `fn main()` parses
  and applies the profile, then manually builds the Tokio runtime and runs
  `async_main(cli)`. Parsing tests cover flag placement before/after
  subcommands.
- `crates/vikram-os/tests/cli_e2e.rs`: end-to-end test proves config written
  under `--profile alpha` lands in `$HOME/.vikram-alpha` and leaves
  `$HOME/.vikram` untouched; conflict/bad-name test asserts exit 3 and no home
  creation.
- `crates/vikram-sandbox/src/lib.rs`: `seatbelt_sensitive_dirs` always appends
  the resolved `VIKRAM_HOME`; test covers a profile home inside `$HOME`.
