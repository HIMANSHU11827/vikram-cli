# Audit — `docs/skills/` vs the code

Date: 2026-11-27. Commit: `101895d`.
Scope: all 34 files under `docs/skills/`, checked against `crates/vikram-skills`
(9 121 lines), `crates/vikram-cli/src/skills.rs` (1 385), `crates/vikram-runtime/src/skills.rs`
(253) and `crates/vikram-runtime/src/tools/skills.rs` (270).

Commands run for this audit, in a clean export of `101895d`
(`git archive HEAD | tar -x -C /tmp/vikram-head`), not in the working tree:

```sh
cargo test -p vikram-skills                                # 236 passed, 0 failed
cargo clippy -p vikram-skills --all-targets -- -D warnings  # clean
```

Everything else is read from source. No runtime behaviour was exercised beyond the tests.

### Worktree drift (read this before trusting a line number)

The working tree is **not** `101895d`. During this pass another process was editing it; at
the time of writing, `crates/vikram-skills/src/loader.rs` and
`crates/vikram-runtime/src/tools/skills.rs` differ from HEAD, and the latter currently
references an `admit_declared` function that does not exist yet, so the worktree does not
build. Two consequences for these docs:

- The budget table says `catalog_bytes` (bytes, 16 000). The worktree renames it to
  `catalog_tokens: u64` with a default of 2 000. That is uncommitted, unbuilt work.
- The worktree is adding "a loaded skill admits its declared tools", which would make
  `allowed-tools` functional. At `101895d` it is stored and has no consumer, and that is
  what the docs say.

If you are reading these docs against a newer commit, check those two files first.

---

## 1. Verified frontmatter schema

There is no serde struct. `Frontmatter::parse` builds a generic `Yaml` tree; the schema is
whatever `SkillMetadata::from_frontmatter` reads out of it. There is no
`deny_unknown_fields` behaviour: unknown keys are preserved and re-emitted.

`KNOWN_KEYS` (exactly): `name`, `description`, `license`, `compatibility`,
`allowed-tools`, `allowed_tools`, `metadata`, `vikram`.

| Field | Type | Required | Constraint | Absent |
| - | - | - | - | - |
| `name` | string | no | ≤ 64 bytes, lowercase `a-z0-9-`, starts alnum, no trailing `-`, no `--` | directory name + warning |
| `description` | string (list flattened with spaces) | **yes** | non-empty, ≤ 1024 bytes; > 400 warns | `MissingField { field: "description" }` |
| `license` | string | no | none, trimmed | `None` |
| `compatibility` | string | no | none, trimmed | `None` |
| `allowed-tools` / `allowed_tools` | list or scalar | no | none | `[]` |
| `metadata` | map | no | nested maps → dotted keys; values joined `, ` | `[]` |
| `vikram` | map | no | 12 keys below | all defaults |
| other | any YAML | no | none | kept in `unknown` |

`vikram:` subkeys (all optional):

| Key | Type | Default | Consumer |
| - | - | - | - |
| `version` | string | `None` | display |
| `min_vikram` (`min-vikram`) | string | `None` | nothing (no comparison) |
| `categories` | list | `[]` | search, selector |
| `tags` | list | `[]` | search, selector |
| `requires` | list | `[]` | nothing (bundle-only dependency errors) |
| `recommends` | list | `[]` | nothing |
| `permissions` | list | `[]` | `permission_requests`, no caller |
| `activation` | string | `suggested` | `Selector` only |
| `author` | string | `None` | display |
| `source` | string | `None` | display |
| `tests` | list | `[]` | `Manager::validate` path check |

Dotted fallbacks from `metadata:`: `vikram.version`/`version`, `vikram.tags`/`tags`,
`category`/`categories`, `vikram.activation`, `author`. Explicit `vikram:` wins per field;
no union, no diagnostic.

Constants: `NAME_MAX = 64`, `DESCRIPTION_MAX = 1024`, `DESCRIPTION_WARN = 400` — all bytes.

---

## 2. Verified discovery order

`collect_sources` (scan order):

1. persona root — `<home>/{main-agents,agents,bots}/<slug>/skills`, when `persona` is set
2. project roots — `.vikram/skills`, `skills`, `.agents/skills`, `.claude/skills`,
   `.opencode/skills`, `.hermes/skills`
3. user roots — `<home>/skills`, then `agents`, `claude`, `opencode`, `hermes` subdirs
4. `opts.extra`

Builtins are recorded first, separately, when `include_builtin` is true. If
`include_compat` is false, non-`Native` roots are dropped after assembly.

Precedence (stable sort within a name, highest first):

| Rank | Scope |
| - | - |
| 60 | Persona |
| 50 | Builtin |
| 40 | User |
| 30 | Project |
| 20 | Imported |
| 10 | External |

Consequences the docs had wrong: a user skill beats a project skill; a persona skill beats a
builtin; `<home>/skills/agents` is `Community`, not `UserTrusted`; `Imported` has no root.

Walk: `max_depth` 3 (`0` = unlimited), `SKILL.md` or `skill.md`, 11 excluded names,
symlinks skipped unless `follow_symlinks`, `Info` diagnostic for a skipped symlink.

---

## 3. Verified CLI surface

`vikram skills [subcommand]`; no subcommand means `list`.

| Verb | Arguments |
| - | - |
| `list` | `--json`, `--all`, `--scope <persona\|builtin\|user\|project\|imported\|external>`, `--search <Q>` |
| `search` | `<query>` |
| `show` | `<name>`, `--lines <N>` (default 40, 0 = all) |
| `validate` | `[<path>]` |
| `create` | `<name>`, `--description <D>` (required), `--from <dir>` |
| `edit` | `<name>`, `--body <file>` |
| `delete` | `<name>`, `--yes` |
| `enable` | `<name>` |
| `disable` | `<name>` |
| `duplicate` | `<name> <as>` |
| `export` | `<name> <dest>` |
| `import` | `<path>` |
| `install` | `<source>`, `--git`, `--rev <R>`, `--subdir <S>`, `--yes` |
| `bundles` | — |
| `bundle show` | `<name>` |
| `history` | `<name>` |
| `rollback` | `<name>`, `--yes` |
| `doctor` | — |
| `reload` | — |

There is no `bundle install`, no `--branch`, no `--force`, no `skills run`.

Runtime tool surface: `skill.list`, `skill.load {name}`, `skill.search {query}`,
`skill.read {name, path}`. No `skill.install`, `skill.enable`, `skill.save`.

---

## 4. Docs that were substantially wrong

Severity: **S1** = describes behaviour that does not exist, in a way that would cause a
broken skill/config; **S2** = wrong field, flag, path or number; **S3** = stale or
incomplete.

| File | Sev | Wrong claim | Reality |
| - | - | - | - |
| `implementation-audit.md` | S1 | 48 KB audit of a "pre-implementation" repo with 7 crates, zero commits, and `tools.rs` line references | Repo has 23 crates and the crate is built; replaced with a 150-line dated audit |
| `activation.md` | S1 | `$skill-name` / `[$name](skill://path)` sigil, `TOOL_MENTION_SIGIL`, `UserInput::Skill`, `<skills_instructions>` developer message, `policy.allow_implicit_invocation`, per-turn reset | None exist. One plain `System` message with `- name: description [scope]`; the model calls `skill.load` by name |
| `activation.md` | S1 | "descriptions shrink first via `DescriptionChars(n)`", then `- {n} additional skill(s) omitted…` | One truncation marker: `… (catalog truncated at 16000 bytes)` |
| `skills-api-contract.md` | S1 | R3: "compat selects the parser and never changes the level"; deny matches a `scope:compat` source id | Compat lowers the level for non-native layouts; no source-id deny form exists |
| `skills-api-contract.md` | S1 | R5: `<home>/skills/imported` root, `import` writes it and `provenance.json` | No such root; `import` writes the user root; nothing writes `provenance.json` |
| `skills-api-contract.md` | S1 | R8: warnings for non-scalar `metadata`, unknown `vikram:` keys, and a tag union with an `Info` | All three are silent; explicit `vikram:` field wins |
| `skills-api-contract.md` | S2 | `Scope { Builtin, User, Project, Imported, External }` | Six variants including `Persona` |
| `performance.md` | S1 | `MAX_SCAN_DEPTH = 6`, `MAX_SKILLS_ENTRIES_PER_ROOT = 20 000`, `MAX_SKILLS_DIRS_PER_ROOT = 2 000`, `SKILL_METADATA_CONTEXT_WINDOW_PERCENT` (2 % window cap) | None of these exist; only the five `Budget` fields |
| `format-compatibility.md` | S1 | Claude `allowed-tools` comma normalisation, OpenCode V1/V2 handling, Codex `agents/openai.yaml` sidecar read | One parser, one schema; only the trust level differs by compat |
| `authoring-guide.md` | S1 | "crate is mid-build… `metadata.rs` did not exist… no binary validates a skill today" | Crate complete, 236 tests pass, `Manager::validate` wired to the CLI |
| `authoring-guide.md` | S1 | "`requires`: a missing member is an error" | Only bundles raise `MissingDependency`; skill `requires` is never resolved |
| `authoring-guide.md` | S2 | "Builtin wins over everything. A skill you name identically to an embedded one never appears" | Persona (60) > Builtin (50); a user skill does lose, a persona skill wins |
| `authoring-guide.md` | S2 | Trust table labelled INFERRED "levers, not values" | `level_for` is implemented and total; the exact table is now stated |
| `trust-model.md`, `permissions.md`, `trust-policy.md`, `configuration.md`, `state-and-configuration.md`, `benchmarks.md` | S2 | Policy file is `<state_dir>/trust-policy.json` | `trust.json` (`TRUST_FILE`) |
| `trust-model.md`, `scopes.md` | S2 | `<home>/skills/agents` is `UserTrusted` | `Compat::AgentsSkills` → `Community` |
| `configuration.md`, `state-and-configuration.md`, `trust-model.md` | S2 | `provenance.json` holds recorded install provenance | `paths::provenance_path()` exists; no writer. Provenance is in `history/<name>/history.json` |
| `frontmatter-fields.md` | S2 | Description "truncated to 1 024 chars in the catalog listing (`MAX_CATALOG_SKILL_DESCRIPTION_CHARS`)" | No such constant; the catalogue cap is 16 000 bytes for the whole listing |
| `frontmatter-fields.md` | S2 | `metadata: BTreeMap<String, Yaml>` | `Vec<(String, String)>`, dotted flatten |
| `frontmatter-fields.md` | S2 | "compat is deliberately excluded from `level_for`" | It is an input to `level_for` |
| `metadata.md` | S2 | `vikram.tags` + `metadata.tags` → "union, deduped, one `Info`" | Explicit map wins; no union, no diagnostic |
| `metadata.md` | S2 | Unknown `vikram:` subkey → `Warning`; `min_vikram` warns when newer | Both silent; no version comparison |
| `metadata.md` | S2 | `activation` is "string or list"; `vikram.allowed-tools` is a field | String only; `allowed-tools` is top-level only |
| `installation.md` | S2 | "`install` refuses to overwrite an existing skill directory" | It replaces, moves the old copy to `trash/`, prints `replaced: yes` |
| `history-and-rollback.md` | S2 | "Every mutating operation (create, edit, delete, install, import, rollback) is recorded" | Only `Installer` records |
| `runtime-integration.md`, `migration.md` | S2 | `scan_dir`, `merge`, `get_skill` "retained for backward compatibility" | `scan_dir` and `merge` are gone; `Skill` has 7 fields, not 5 |
| `cli-reference.md`, `discovery-and-precedence.md` | S2 | `enable`/`disable` "do not require the skill to exist" (presented as CLI behaviour) | The `Manager` methods do not; the CLI resolves the name first and fails |
| `troubleshooting.md` | S2 | "Raw SHAs are refused; use `--branch` instead" | The flag is `--rev`, passed to `git clone --branch` |
| `security.md` | S2 | `Manager::install`, "deny rules are evaluated before loading", "cannot be silently overwritten" | `Installer::install`; deny only changes the level (the skill still loads and is listed); install replaces with a trash backup |
| `activation-selectors.md` | S2 | "min_score … typically 0.5"; "the runtime calls `Selector::select` before each `CompletionRequest`" | Default is 1.0; nothing calls `select` |
| `skills-vs-tools.md` | S3 | Skill tools resolve home via `config::vikram_home()` | They call `SkillRegistry::for_workspace`; home comes from `vikram_skills::paths::home()` |
| `contributing.md` | S3 | "Update `frontmatter.rs` to parse and emit the field" | The parser is generic; a field is added in `metadata.rs` |
| `contributing.md` | S3 | Frontmatter held in `BTreeMap` | No — arrays |
| `PROGRESS.md` | S3 | 7 814 lines / 190 tests / 15 modules / 1 092-line CLI / "D1–D12" | 9 121 lines / 236 tests / 16 modules / 1 385 lines / D1–D18 |
| `benchmarks.md` | S3 | Only a missing `benches/` directory | `examples/bench.rs` exists and runs |
| `testing.md`, `compatibility-fixtures.md` | S3 | Test names and coverage that do not match the files | Replaced with the real 26 integration test names |
| `api-deviations.md` | S2 | D13 "correction": the trust file is `trust-policy.json`; D8 applied to the CLI; D5 `Diagnostic::new` public, lint unwired | D13 was wrong; D8 needed a CLI exception; `Diagnostic::new` is `pub(crate)` and lint *is* wired through `Manager::validate` |
| `scopes.md` | S3 | `External` = "any path passed explicitly (`Manager::at`)" | `Manager::at` is not a discovery root; External requires `with_root(Scope::External, …)` |
| `bundles.md`, `bundle-authoring.md` | S3 | Bundles are "installed and activated together" | Nothing installs or activates a bundle; only listing and resolution exist |

Not wrong enough to list: `errors.md` (accurate; added "never constructed" for
`CircularDependency`), `discovery-and-precedence.md`'s precedence table (correct).

---

## 5. Contradictions that existed between docs

The same fact had two answers in the set. Picked the code's answer everywhere:

| Fact | Answers found | Chosen |
| - | - | - |
| Trust file name | `trust.json`, `trust-policy.json` | `trust.json` |
| Precedence | "builtin wins over everything", "persona > builtin > user > project" | Persona 60 > Builtin 50 > User 40 > Project 30 > Imported 20 > External 10 |
| Activation | sigil + implicit description matching + per-turn reset vs catalogue + explicit `skill.load` | catalogue + explicit `skill.load` (selector is unwired) |
| `requires` | "missing member is an error" vs "advisory" | inert; bundles only |
| Install overwrite | "refuses" vs "replaces" | replaces, with a trash backup |
| `<home>/skills/agents` trust | `UserTrusted` vs `Community` | `Community` |
| `name` limit | characters vs bytes | bytes |
| Description cap | 1 024 characters in the listing vs 16 000 bytes for the listing | the byte budget |

---

## 6. Gaps in the code, recorded not fixed

These are implementation gaps, not doc errors. They are now documented as gaps rather than
described as features:

1. `Selector` / `ActivationSet` have no caller — `activation` and `manual` are inert.
2. `enabled: false` does not hide a skill from `catalog_listing()` or `skill.load`.
3. `requires` never resolves; `CircularDependency` is never constructed.
4. Builtins are absent from the runtime registry (`roots_only()` sets `include_builtin: false`).
5. `provenance.json` has no writer; the builtin `skill-audit` still tells readers to check it.
6. `Scope::Imported` has no default root.
7. `vikram.permissions` is never converted or evaluated.
8. `Compat::Codex` has no root.
9. Only install writes history; edit/create/import do not.
10. Skill tools rebuild the registry per call and ignore the turn's persona root.

Two builtin skill files carry stale instructions that reference these gaps
(`builtin/skill-author/SKILL.md` says `vikram skill validate`, `builtin/skill-audit/SKILL.md`
says to read `provenance.json`). They are outside `docs/skills/` and were not edited.

---

## 7. Files changed

All 34. Every file now carries
`> Verified against \`101895d\` on 2026-11-27.` as its first or second line.

Largest reductions: `implementation-audit.md` 48 KB → 5.9 KB (aspirational audit → dated
audit), `skills-api-contract.md` 26 KB → 20.8 KB (intent → surface plus a deviations table),
`frontmatter-reference.md` 17.5 KB → 13 KB (speculation removed, "known drift" corrected).

Additions that did not exist before: the "where each variant is actually raised" table, the
"what consumes each field" table, the exact truncation markers, the `tests` path semantics,
and the wiring status of every runtime component.
