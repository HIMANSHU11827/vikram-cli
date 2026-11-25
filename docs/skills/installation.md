# Installation

## The binary

```sh
cargo install --path crates/vikram-cli --force     # from the workspace
```

`install.sh` at the repository root does the same on a fresh machine. Everything the skills
platform needs is compiled in; no Python, no runtime dependencies.

## Where skills go

Skills are plain directories under `$VIKRAM_HOME/skills` (default `~/.vikram/skills`). A directory
holds a `SKILL.md` plus optional `scripts/`, `references/` and resources. See
[authoring-guide.md](authoring-guide.md) for the format and [configuration.md](configuration.md) for
the full path layout.

## Getting a skill onto the machine

```sh
vikram skills install ./my-skill --yes                  # a local directory
vikram skills install ./my-skill.tar.gz --yes           # a packed skill
vikram skills install https://host/repo --git --rev v1  # a git repository
vikram skills import ./from-elsewhere                   # copy an existing skill dir
vikram skills bundles                                   # list bundled sets
vikram skills bundle show starter                       # what a bundle contains
```

`install` refuses to overwrite an existing skill directory, prints the source and revision it used,
and asks before writing on a terminal. Builtin skills (`skill-audit`, `skill-author`) ship inside
the binary and need no install.

## Checking the install

```sh
vikram skills doctor      # where skills live, whether the catalog is healthy
vikram skills reload      # re-scan and print the count
vikram skills list        # the resolved catalog
```

## Upgrading

Skills are files, not packages: replacing the binary does not touch them. `vikram skills history`
and `vikram skills rollback` cover a skill's own revisions; `vikram dist export|import` moves the
whole `$VIKRAM_HOME` state between machines.
