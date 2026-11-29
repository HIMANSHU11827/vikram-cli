# Testing

> Verified against `101895d` on 2026-11-27.

All counts below were produced by running the commands on this commit, not copied from a
report.

## Crate tests

```sh
cargo test -p vikram-skills
```

Result: **236 passed, 0 failed** — 210 unit tests in `src/lib.rs` plus four integration
binaries (5 + 8 + 8 + 5).

```sh
cargo clippy -p vikram-skills --all-targets -- -D warnings
```

Result: clean on this commit.

## What the suites cover

| File | Focus |
| - | - |
| `src/*.rs` `mod tests` | frontmatter parse edges, metadata resolution, name validation, path confinement, trust mapping, discovery precedence, loader budgets, selector scoring, manager atomicity, bundles, install, history |
| `tests/discovery_and_trust.rs` (8) | discovery from a temp root, name/dir mismatch warning, same-name skills both kept, missing frontmatter kept, user trust, deny overrides `project_trusted`, `project_trusted` grants `ProjectTrusted`, external is `Community` |
| `tests/compatibility.rs` (8) | missing frontmatter, same frontmatter name in different dirs, symlink path escape, on-demand body load, user trust, untrusted project, create/delete round trip, description search |
| `tests/bundles_and_history.rs` (5) | bundle missing member, history record + rollback, duplicate refusal, disable/enable persistence, budget truncation |
| `tests/fixtures_compat.rs` (5) | the five fixtures in `tests/fixtures/` |

Fixtures present: `native-valid`, `native-mismatch`, `missing-frontmatter`,
`malformed-yaml`, `oversized-description`. There is no fixture per compat format: no
integration test currently asserts a Claude/OpenCode/Hermes-specific outcome, because compat
changes nothing except the trust level, which the trust tests cover directly.

## Runtime and CLI

```sh
cargo test -p vikram-runtime
cargo test -p vikram-cli --bins
```

Not run for this doc pass. Treat any figure in older docs ("106 pass", "10 unit tests") as
stale; the skills-relevant tests are the crate ones above.

## Isolation rules

- `VIKRAM_HOME` is process-global. Tests that must set it serialize on a mutex.
- Everything else uses `DiscoveryOptions::with_home` / `with_state_dir` / `with_trust`,
  `Manager::at`, `History::load_in`, `TrustPolicy::load_in`, `BundleIndex::load_in`.
- `tempfile` is the only dev dependency of the crate.
- No `unwrap`/`expect`/`panic!`/`todo!` in non-test code; `clippy::unwrap_used`,
  `expect_used`, `panic`, `todo` are denied by `lib.rs`, and `unsafe_code = "forbid"` is set
  in `Cargo.toml`.

## Non-negotiables

- A test is not "passing" without the exit code.
- Do not widen a budget to make a test pass; use a smaller fixture.
- Never run `cargo fmt` workspace-wide (the baseline is not clean).
