# Skills platform — status

> Verified against `101895d` on 2026-11-27.

Status vocabulary: **DONE** (verified by a command run on this commit), **PARTIAL**
(works, with a named gap), **DEFERRED**, **TODO**.

## Goal

A skills system in VIKRAM-CLI: discovery, validation, trust classification, catalogue
injection, on-demand loading, install/remove, and a TUI browser — on the existing runtime,
without a second agent loop.

## Non-negotiables

1. No fake skill data — no hardcoded counts or placeholder rows.
2. Metadata first, bodies on demand.
3. A skill that cannot be parsed is reported, not dropped.
4. No silent overwrite. (`install` replaces, but moves the old copy to trash and reports
   `replaced: true` — that is not silent; `create`/`import`/`duplicate`/`export` refuse.)
5. No auto-execution of skill scripts.
6. Declared permissions are requests, never grants.
7. Vikram / Karma / Verifier stay bots.
8. Docs describe implemented behaviour only.
9. A test is not passing without the exit code.

## Crate — `crates/vikram-skills`

| Item | Status | Evidence |
| - | - | - |
| 16 modules, 9 121 lines | DONE | `wc -l crates/vikram-skills/src/*.rs` |
| Frontmatter parser + validation | DONE | `metadata.rs`, `frontmatter.rs` tests |
| Discovery, precedence, diagnostics | DONE | `discovery.rs` tests |
| Trust mapping (permission based, compat-aware) | DONE | `trust.rs` tests |
| Loader with five budgets | DONE | `loader.rs` tests |
| Manager mutations (atomic, trash) | DONE | `manager.rs` tests |
| Bundles | DONE | `bundle.rs` tests |
| Install (dir / archive / git) + history | DONE | `install.rs`, `history.rs` tests |
| Selector / ActivationSet | PARTIAL | implemented and tested, **no caller outside the crate** |
| Lint | DONE | used by `Manager::validate` |
| `cargo test -p vikram-skills` | DONE | 236 passed, 0 failed |
| `cargo clippy -p vikram-skills --all-targets -D warnings` | DONE | clean |

## CLI — `vikram skills`

| Item | Status | Evidence |
| - | - | - |
| 19 subcommands wired | DONE | `crates/vikram-cli/src/skills.rs`, dispatch in `main.rs` |
| `list --json` → `SkillRow` | DONE | serialization in `skills.rs` |
| `validate` covers frontmatter + tests + lint | DONE | `Manager::validate` |
| `doctor` reports roots, stats, trust | DONE | `skills.rs::doctor` |
| `install` replaces with a trash backup | DONE | `Installer::place` |
| CLI tests | TODO | not run for this pass |

## Runtime

| Item | Status | Evidence |
| - | - | - |
| Adapter over `Catalog` + `Loader` | DONE | `crates/vikram-runtime/src/skills.rs` |
| Four skill tools | DONE | `tools/skills.rs` |
| Catalogue injected per turn, metadata only, `Trust::External` | DONE | `turn.rs::assemble_context` |
| `RuntimeEvent::SkillsChanged` | DONE | `types.rs`, `turn.rs` |
| Selector called before a request | **not implemented** | no caller; see `activation.md` |
| Builtins visible to the runtime | **not implemented** | `for_workspace` uses `roots_only()` |
| `disabled.json` honoured by the catalogue | **not implemented** | `SkillRegistry::list()` ignores it |
| `vikram.permissions` evaluated | **not implemented** | converter exists, no caller |

## TUI

| Item | Status | Evidence |
| - | - | - |
| `Overlay::Skills`, F8 to open, Esc/q to close | DONE | `input.rs`, `app.rs` |
| Listing via `SkillRegistry::for_workspace` | DONE | `widgets/panels.rs::skills_lines` |

The overlay shares the runtime's blind spots: no builtins, disabled skills still listed.

## Docs

| Item | Status |
| - | - |
| 34 files under `docs/skills/` | DONE — audited and corrected on this commit |
| Every file states the commit it was verified against | DONE |
| Benchmark harness | PARTIAL — `examples/bench.rs` only; no `benches/`, no `criterion` |

## Known gaps, with the decision still open

| Gap | Why it matters | Options |
| - | - | - |
| Selector unused | `activation`, `pinned`, `manual` are inert at runtime | wire it into `turn.rs`, or delete the module |
| Disabled ≠ hidden | the flag does not do what operators expect | filter `list()` and `catalog_listing()` |
| Builtins missing at runtime | CLI and session disagree about what exists | include builtins in `for_workspace` |
| `requires` inert | authors expect dependency resolution | implement, or remove from the schema |
| `provenance.json` absent | `skill-audit` tells readers to consult a file that does not exist | fix the builtin skill, or write the file |
| `Scope::Imported` root absent | the scope is unreachable | add `<home>/skills/imported`, or drop the scope |
| History only on install | rollback cannot help a hand-edited skill | record on edit as well |

## Verification commands

```sh
cargo test -p vikram-skills
cargo clippy -p vikram-skills --all-targets -- -D warnings
cargo test -p vikram-runtime
cargo test -p vikram-cli --bins
```

Only the first two were run for this document pass. Treat the other two as unverified here.
