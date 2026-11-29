# Contributing — adding a compat format, a field, or a subcommand

> Verified against `101895d` on 2026-11-27.

## Adding a compat format

1. Add a variant to `Compat` in `crates/vikram-skills/src/skill.rs`, plus its `label()` arm.
2. Add the directory to `paths::user_skill_dirs()` and/or `paths::project_skill_dirs()`.
   If it is a subdirectory of the user skills root, also add it to
   `paths::compat_subdirs()` so the parent scan does not claim its children.
3. Decide its trust case in `TrustPolicy::level_for` — today any non-`Native` compat is
   `Community`, so a new variant needs no change unless you want different behaviour.
4. Update `format-compatibility.md`.
5. Add a discovery test asserting `SkillSummary::compat`.

Do not add per-format parsing. There is one parser and one schema; a new compat value is a
directory convention, nothing more.

## Adding a frontmatter field

The frontmatter has no serde struct — `Frontmatter` is a generic `Yaml` tree and
`metadata.rs` reads named keys. To add a field:

1. Add it to `SkillMetadata` or `VikramExtension` in `metadata.rs`.
2. Read it in `from_frontmatter` (top-level key) or `resolve_extension` (`vikram:` map).
3. Add it to `extension_entries` if it should be emitted by `to_frontmatter`.
4. Add it to `KNOWN_KEYS` if it is top-level — otherwise it lands in `unknown` and is
   re-emitted twice.
5. Update `frontmatter-reference.md` and `metadata.md`.
6. Add a round-trip test: `from_frontmatter` → `to_frontmatter` → `from_frontmatter` equal.

Do not add a warning for a field nothing consumes. Warnings are output; an ignored field is
documented in the "what consumes this" table, not announced per load.

## Adding a CLI subcommand

1. Add a variant to `SkillsAction` in `crates/vikram-cli/src/skills.rs`.
2. Add the arm in `run`.
3. Write the handler; it returns `Result<(), String>` and prints with `println!`.
4. Update `cli-reference.md`.
5. If it mutates, decide whether it needs `confirm()` (`--yes` bypasses it, and a non-TTY
   stdin refuses without it).

`main.rs` needs no change: the `Skills { action }` variant dispatches through
`skills::run`.

## Adding a doc

1. Create it under `docs/skills/`.
2. Start with `> Verified against \`<sha>\` on <date>.`
3. Cite the file the claim comes from.
4. Prefer a table when comparing, prose when explaining.
5. If the code does not implement something, say "not implemented" rather than describing
   the intent.

## Code style

- No `unwrap`/`expect`/`panic!`/`todo!`/`unimplemented!` in non-test code — denied by
  `lib.rs` and `clippy` config.
- New dependency? There is a hard rule against adding one to `vikram-skills` beyond serde,
  serde_json and thiserror (dev: tempfile). Hashing uses FNV-1a written in-tree for exactly
  this reason.
- Format touched files only; the workspace baseline is not `cargo fmt`-clean.
- `cargo test -p vikram-skills` and
  `cargo clippy -p vikram-skills --all-targets -- -D warnings` before claiming done.
- No commits unless asked.
