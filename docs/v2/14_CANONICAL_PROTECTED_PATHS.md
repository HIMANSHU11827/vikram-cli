# VIKRAM-OS v2: Canonical Protected-Path Service

> **Status:** Implemented for gap row A7 in `docs/v2/05_MINIMAX_CODE_COMPARISON.md`
> **Scope:** `vikram-tools` protected-path policy only
> **Compatibility:** Existing `vikram_tools::is_protected_path` and `vikram_tools::PROTECTED_SUBPATHS` exports remain available

---

## 1. Problem

The protected-path predicate previously lived in the shell-AST module, `bash_ast.rs`, even though filesystem tools also depended on it. The shell-token matcher and the filesystem path predicate therefore had different homes and could drift even though both decided whether sensitive paths were protected.

Gap row A7 requires one canonical, testable service that owns the protected-path rules and is shared by both filesystem and shell enforcement.

## 2. Single source of truth

`crates/vikram-tools/src/protected_paths.rs` is now the canonical protected-path service.

Its stable public API is:

- `vikram_tools::protected_paths::is_protected_path(&Path) -> bool`
- `vikram_tools::protected_paths::PROTECTED_SUBPATHS` (retained public compatibility view)

The shell-only token matcher is crate-private:

- `has_protected_subpath(&str) -> bool`

Both entry points evaluate the same internal `PROTECTED_RULES` list. The filesystem tool imports the canonical predicate directly. The shell AST imports the canonical token matcher and re-exports the canonical predicate and compatibility constant, so existing importers do not break.

`PROTECTED_SUBPATHS` and the internal path rules use the same path constants; they are not independently maintained rule lists.

## 3. Protected-path rules

The canonical rules are path-only and contain no secret values.

### Environment-file rules

- `.env`
- `.env.*`

### Exact path rules

- `.git/hooks`
- `.git/config`
- `.git/config.worktree`
- `.ssh`
- `.aws`
- `.gnupg`
- `.kube`
- `.vikram`

A multi-component rule matches an ordered sequence of path components. A one-component rule matches that component anywhere in a path.

### Shell-glob basename targets

The legacy shell matcher also treats dot-hiding glob components that can match these basenames as protected:

- `.env`
- `.git`
- `.ssh`
- `.aws`
- `.gnupg`
- `.kube`
- `.vikram`

Broad globs such as `*` and `*.rs` remain unprotected, preserving the legacy false-positive boundary.

## 4. MiniMax Code evidence

The read-only MiniMax Code reference at commit `787f87a` centralizes protected runtime roots and sensitive path identity checks in one filesystem-permission module:

- `packages/agent-modules/permission/src/tools/fs-permission.ts:875-1029`

That module defines protected runtime roots, computes the protected read scope, and centralizes the path-identity checks. Vikram follows the same architectural pattern with a small Rust service dedicated to protected-path policy.

## 5. Files changed

- `crates/vikram-tools/src/protected_paths.rs` — new canonical service, shared rule list, and pinned tests
- `crates/vikram-tools/src/bash_ast.rs` — uses the canonical token matcher; compatibility re-exports; agreement tests
- `crates/vikram-tools/src/fs.rs` — imports the canonical predicate directly; agreement test
- `crates/vikram-tools/src/lib.rs` — module declaration only
- `docs/v2/14_CANONICAL_PROTECTED_PATHS.md` — this design and verification record

## 6. RED evidence

The canonical API tests and filesystem/shell agreement tests were added before the implementation. The focused RED command was:

```text
CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-paths-target \
cargo test --manifest-path /home/himanshu/Work/vikram-v2-paths/Cargo.toml \
  -p vikram-tools protected_paths --no-fail-fast
```

Result: exit code `101`, with seven `E0425` compile errors. The failures were the expected missing canonical symbols:

- `crate::protected_paths::is_protected_path`
- `crate::protected_paths::has_protected_subpath`
- `PROTECTED_SUBPATHS`

This demonstrated that the tests could not pass without the new service.

## 7. GREEN evidence

All commands used the dedicated target directory `/home/himanshu/Work/vikram-v2-paths-target`.

| Gate | Result |
|---|---|
| `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-paths/Cargo.toml -p vikram-tools` | exit `0` |
| `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-paths/Cargo.toml -p vikram-tools --all-targets -- -D warnings` | exit `0` |
| `cargo test --manifest-path /home/himanshu/Work/vikram-v2-paths/Cargo.toml -p vikram-tools` | 98 unit + 17 integration + 0 doc tests passed; 0 failed |
| `cargo check --manifest-path /home/himanshu/Work/vikram-v2-paths/Cargo.toml -p vikram-loop -p vikram-os` | exit `0` |

The focused canonical suite passed 3 tests after implementation.

## 8. Compatibility and limitations

- A workspace-wide importer scan found `is_protected_path` users only inside `vikram-tools` (`fs.rs`, `search.rs`, `media.rs`, and `verify.rs`) plus the crate-root re-export. No importer outside `vikram-tools` was broken.
- This increment intentionally preserves legacy behavior exactly. In particular, the `.git` directory alone is not protected, and `.?env` does not match `.env` because the legacy shell glob requires matching character counts.
- Expanding or tightening protected paths is intentionally outside this refactor; any such change requires a separate security decision and test update.
