# Compatibility fixtures and integration tests

> Verified against `101895d` on 2026-11-27.

## Fixtures

`crates/vikram-skills/tests/fixtures/` holds five complete skill directories:

```text
tests/fixtures/
├── native-valid/           # minimal valid native skill
├── native-mismatch/        # frontmatter name != directory (warning, still loads)
├── missing-frontmatter/    # no --- fence at all
├── malformed-yaml/         # duplicate key
└── oversized-description/  # description over DESCRIPTION_MAX
```

They are consumed by `tests/fixtures_compat.rs` (5 tests, one per directory). Other cases
— Claude/OpenCode/Hermes compat, path escape, symlink refusal, deny rules — are built inline
in `tests/compatibility.rs` and `tests/discovery_and_trust.rs` rather than shipped as
fixtures.

## Test pattern

```rust
let tmp = tempfile::tempdir().unwrap();
let root = tmp.path().join("skills");
// write a SKILL.md under root/<name>/
let opts = DiscoveryOptions::roots_only()
    .with_root(Scope::User, Compat::Native, root)
    .with_state_dir(tmp.path().to_path_buf())
    .with_trust(TrustPolicy::default());
let catalog = Catalog::discover(&opts);
assert!(catalog.resolve("name").is_some());
```

`with_state_dir` and `with_trust` matter: without them discovery reads the real
`~/.vikram/skills/.vikram`, so a developer with a disabled list or a deny rule gets
different results than CI.

## Running

```sh
cargo test -p vikram-skills                  # unit + integration: 236 tests
cargo test -p vikram-skills --test compatibility
cargo test -p vikram-skills --test fixtures_compat
```

## What the integration files assert

| File | Assertions |
| - | - |
| `discovery_and_trust.rs` (8) | discovery from a user root; name/dir mismatch is a warning; two skills with the same name both kept; missing frontmatter reported not dropped; user scope is `UserTrusted`; deny overrides `project_trusted`; `project_trusted` grants `ProjectTrusted`; external scope is `Community` |
| `compatibility.rs` (8) | missing frontmatter reported; same frontmatter name in different dirs kept; symlink path escape refused; loader loads the body on demand; user trust; project without trust is `Community`; manager create/delete round trip; search finds by description |
| `bundles_and_history.rs` (5) | bundle resolve reports a missing member; history records and rolls back; duplicate refuses an existing name; disable/enable persists; the loader budget truncates a large body |
| `fixtures_compat.rs` (5) | each fixture produces the expected valid/invalid outcome and diagnostic |

## Adding a fixture

1. Create the directory under `tests/fixtures/`.
2. Add a valid or deliberately broken `SKILL.md`; keep it minimal.
3. Add an assertion to `fixtures_compat.rs`.
4. `cargo test -p vikram-skills --test fixtures_compat`.

Do not add fixture directories with names that violate the skill-name rules unless the test
is specifically about an invalid directory name — discovery reports those with an `Error`
diagnostic and drops them, which is easy to mistake for a broken test.
