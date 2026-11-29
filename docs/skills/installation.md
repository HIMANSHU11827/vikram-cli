# Installation

> Verified against `101895d` on 2026-11-27.

## The binary

```sh
cargo install --path crates/vikram-cli --force
```

`install.sh` at the repository root does the same on a fresh machine. Nothing in the skills
path needs Python or a runtime dependency.

## Where skills go

Plain directories under `$VIKRAM_HOME/skills` (default `~/.vikram/skills`), each holding a
`SKILL.md` plus optional `references/`, `scripts/`, `assets/`. The directory name is the
identity. See `authoring-guide.md` for the format and `configuration.md` for the layout.

## Getting a skill onto the machine

```sh
vikram skills install ./my-skill --yes
vikram skills install ./my-skill.tar.gz
vikram skills install https://host/repo --git --rev v1.0.0 --subdir skills/my-skill --yes
vikram skills import ./from-elsewhere
vikram skills create my-skill --description "What it does."
```

- `install` from a directory or archive does **not** prompt. It replaces an existing skill
  of the same name by moving the old directory to `<state>/trash` and printing
  `replaced: yes`.
- `install --git` prints the source, rev and destination, then asks unless `--yes`. A git
  install without consent fails with `denied: network access is disabled`.
- An archive that contains several skill directories installs all of them and reports each
  failure individually.
- `import` copies a directory into the user root and refuses an existing name. It strips
  `EXPORT.json` if the source has one.
- `vikram skills doctor` shows where things live and whether the catalog parses.

Builtin skills (`skill-author`, `skill-audit`) are compiled in and need no install. They
appear in `vikram skills list` but are **not** visible to `skill.load` during a session —
the runtime registry does not include builtins (see `runtime-integration.md`).

## Verifying

```sh
vikram skills doctor
vikram skills reload
vikram skills list
vikram skills validate ~/.vikram/skills/<name>
```

## Upgrading and moving

Replacing the binary does not touch `$VIKRAM_HOME`. `vikram skills history` and
`vikram skills rollback` cover one skill's install revisions. `vikram dist export` /
`vikram dist import` move user-modifiable state between machines as a `.tar.gz`, with
SHA-256 verification of every manifest entry on import.

## Removing

`vikram skills delete <name>` moves the directory to `<state>/trash/<name>-<ts>`; it does
not delete files. Removing `$VIKRAM_HOME/skills/<name>` by hand is also safe — nothing
indexes skills outside a scan.
