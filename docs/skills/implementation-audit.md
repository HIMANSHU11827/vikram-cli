# Skills subsystem — implementation audit

> Verified against `101895d` on 2026-11-27.

This file used to be a 48 KB pre-implementation audit of an earlier repo state (7 crates,
zero commits, tool line numbers in a `tools.rs` that no longer exists). Most of it described
code that has since been replaced. It is now a short audit of what is actually in the tree,
with the gaps ranked.

Everything below was read or run on this commit. Test and clippy results are from commands
executed for this pass.

## Inventory

| Component | Size | State |
| - | - | - |
| `crates/vikram-skills` | 9 121 lines across 16 modules | implemented, 236 tests pass, clippy clean |
| `crates/vikram-cli/src/skills.rs` | 1 385 lines, 19 subcommands | implemented, dispatch in `main.rs` |
| `crates/vikram-runtime/src/skills.rs` | 253 lines | adapter over `Catalog` + `Loader` |
| `crates/vikram-runtime/src/tools/skills.rs` | 195 lines | four tools: `skill.list/load/search/read` |
| `docs/skills/` | this directory | audited on this commit |

Module sizes (lines): `discovery` 1366, `frontmatter` 1141, `manager` 994, `metadata` 695,
`loader` 667, `history` 628, `activation` 579, `install` 574, `bundle` 555, `paths` 527,
`skill` 419, `trust` 390, `lint` 329, `error` 133, `builtin` 68, `lib` 56.

## Verified behaviour

**Discovery.** Sequential walk of persona (optional), project, user and extra roots, plus
builtins when enabled. `max_depth` 3, 11 excluded directory names, symlinks skipped by
default. Duplicate names keep every candidate, sorted by scope precedence: Persona 60 >
Builtin 50 > User 40 > Project 30 > Imported 20 > External 10. A user skill therefore beats
a project skill of the same name.

**Frontmatter.** A hand-written YAML subset parser producing a generic `Yaml` tree; no serde
struct and no `deny_unknown_fields`. `name` optional (directory name fallback plus warning),
`description` required, `allowed-tools` and `compatibility` accepted and unused, `metadata`
flattened, `vikram:` has twelve keys. Duplicate keys, tabs and a top-level sequence are
errors.

**Trust.** `level_for` is deny → Builtin → Persona/User/Project with a native/non-native
check → Imported via `trusted_sources` → External. Compat lowers trust and never raises it.
Policy file is `<state_dir>/trust.json`.

**Prompt injection.** One `System` message, `Trust::External`, containing
`- name: description [scope]` lines capped at 16 000 bytes, rebuilt every turn.

**Tools.** `skill.list`, `skill.load`, `skill.search`, `skill.read` — all `ActionKind::Read`,
`Trust::Model`, `SideEffect::None`, each rebuilding its own registry from
`ctx.workspace_root`.

**CLI.** 19 subcommands, all delegating to the crate. `validate` runs frontmatter checks,
the `vikram.tests` path check and lint budget checks.

**Install.** Directory, `.tar.gz` and git (`--depth 1 --branch`, `GIT_TERMINAL_PROMPT=0`).
Replaces an existing skill by moving it to trash, reports `replaced`.

## Gaps, ranked by how much they mislead

1. **The selector is dead code in practice.** `Selector`, `SelectionInput`, `ActivationSet`
   are implemented and unused. Nothing selects skills per turn; the model must call
   `skill.load`. Consequence: `activation: manual` does not prevent loading.
2. **Disabled does not mean hidden.** `SkillRegistry::list()` ignores `enabled`, so a
   disabled skill still appears in the prompt catalogue and can still be loaded. Only the
   CLI column and `Selector` respect the flag.
3. **`requires` is inert.** Stored, printed, never resolved. `MissingDependency` comes only
   from bundles; `CircularDependency` is never constructed.
4. **Builtins are unreachable at runtime.** `for_workspace` starts from `roots_only()`
   (`include_builtin: false`), so `skill-author` and `skill-audit` appear in `vikram skills
   list` but return `skill not found` from `skill.load`.
5. **`provenance.json` has no writer.** `paths::provenance_path()` exists; nothing reads or
   writes it. Provenance lives in the install history manifest. A builtin skill
   (`skill-audit`) still instructs the reader to check that file.
6. **`Scope::Imported` has no root.** The scope and its precedence exist; no default path
   produces it, and `import` writes to the user root.
7. **Permissions are never evaluated.** `permission_requests` converts a skill's declared
   strings correctly, and no caller uses it. `allowed-tools` is not even converted.
8. **Compat parsing differences do not exist.** One parser for all six values; `Codex` has
   no root at all.
9. **Edits are not in history.** Only install records a manifest, so rollback is unavailable
   for created or hand-edited skills.
10. **Skill tools rebuild the registry per call.** Two tool calls in one turn walk the roots
    twice, and neither sees the turn's persona root.

## What is solid

- Frontmatter parsing and validation, including the round-trip of unknown keys.
- Path confinement: `resolve_within`, `resolve_checked`, symlink refusal, staging +
  rename for every mutation.
- Precedence and duplicate handling: nothing is merged or silently dropped.
- Failure modes: a corrupt `disabled.json` fails closed; a corrupt `trust.json` degrades to
  defaults with a stderr message.
- Test coverage of exactly those areas: 236 tests, clippy `-D warnings` clean.

## Notes for the next pass

- Decide whether to wire `Selector` or delete it. Half a feature is worse than either.
- Make `enabled: false` hide a skill from `list()`/`catalog_listing()`, or document that
  disable is cosmetic.
- Either implement `requires` as a real dependency edge, or remove the field from the
  advertised schema.
- Include builtins in `for_workspace` or remove them from the CLI listing, so the two
  surfaces agree.
- Fix the builtin `skill-author` text (`vikram skill validate` → `vikram skills validate`)
  and `skill-audit`'s `provenance.json` step.
