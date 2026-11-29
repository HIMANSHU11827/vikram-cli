# Errors — `SkillError` and `DiagnosticLevel`

> Verified against `101895d` on 2026-11-27.

Source: `crates/vikram-skills/src/error.rs`.
`pub type Result<T> = std::result::Result<T, SkillError>;`

## `SkillError`

`#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]`. Display strings are the ones
below, verbatim, and are what the CLI prints.

| Variant | Display | `is_content_error()` |
| - | - | - |
| `NotFound { name, sources }` | ``skill `{name}` not found in {sources} sources`` | false |
| `InvalidName { name, reason }` | ``invalid skill name `{name}`: {reason}`` | true |
| `Io { path, reason }` | `io error at {path}: {reason}` | false |
| `Frontmatter { path, reason }` | `invalid frontmatter at {path}: {reason}` | true |
| `MissingField { path, field }` | ``missing `{field}` at {path}`` | true |
| `PathEscape { path }` | `path escapes its root: {path}` | false |
| `Disabled { name }` | ``skill `{name}` is disabled`` | false |
| `AlreadyExists { name, path }` | ``skill `{name}` already exists at {path}`` | false |
| `MissingDependency { owner, name }` | ``skill `{owner}` requires `{name}`, which is not available`` | false |
| `CircularDependency { chain }` | `circular skill dependency: {chain}` | false |
| `UntrustedScript { name, level }` | ``skill `{name}` may not run scripts at trust level {level:?}`` | false |
| `TooLarge { what, size, limit }` | `{what} is {size} bytes, over the {limit} byte limit` | true |
| `MissingResource { name, rel }` | ``skill `{name}` has no resource `{rel}` `` | false |
| `UpdateConflict { name, path }` | ``skill `{name}` was modified locally since install: {path}`` | false |
| `InvalidBundle { path, reason }` | `invalid bundle at {path}: {reason}` | false |
| `Install(String)` | `install failed: {message}` | false |
| `Unsupported { what }` | `unsupported: {what}` | false |
| `Denied { reason }` | `denied: {reason}` | false |

`is_content_error()` is true for exactly `InvalidName`, `Frontmatter`, `MissingField` and
`TooLarge`. Those mean "this skill is broken"; the rest mean the environment, the policy or
the request is the problem. Discovery keeps content-broken skills in the catalog with
`valid: false`.

### Where each variant is actually raised

| Variant | Raised by |
| - | - |
| `NotFound` | `Loader::load` (no `SKILL.md`), `Manager::delete/export`, `BundleIndex::resolve` (unknown bundle) |
| `InvalidName` | `validate_name`, via `SkillId::new`, `from_frontmatter`, `Manager::dir_for` |
| `Io` | every filesystem call, wrapped with the path |
| `Frontmatter` | `Frontmatter::parse_at` |
| `MissingField` | `from_frontmatter` (description), `Manager::create` |
| `PathEscape` | `resolve_within` |
| `Disabled` | `BundleIndex::resolve_in` when a required member is disabled |
| `AlreadyExists` | `Manager::reject_existing`, `Installer::place` |
| `MissingDependency` | `BundleIndex::resolve_in` only — never from a skill's `requires` |
| `CircularDependency` | **never constructed**; declared for a dependency resolver that does not exist |
| `UntrustedScript` | `Loader::read_resource` (any script), `Loader::read_script` (level without `allows_scripts`) |
| `TooLarge` | `from_frontmatter`, `Manager::create`, `Loader::read_text` |
| `MissingResource` | `Loader::read_text` (absent file, or any resource on a builtin) |
| `UpdateConflict` | `History::rollback` |
| `InvalidBundle` | `bundle.rs` parsing |
| `Install` | `Installer` — git failures, empty URL, subdir outside the repo |
| `Unsupported` | `TrustPolicy::permission_request` |
| `Denied` | `resolve_checked` (symlink), `Installer::install_git` (network off), `copy_dir` (symlink) |

## `Diagnostic`

A non-fatal finding from discovery, validation or bundle loading:

```rust
pub struct Diagnostic {
    pub level: DiagnosticLevel,
    pub path: PathBuf,
    pub message: String,
}
```

Constructed crate-internally (`Diagnostic::new` is `pub(crate)`).

## `DiagnosticLevel`

`Info < Warning < Error`. `Catalog::diagnostics_at(level)` returns findings **at or above**
the level, so `diagnostics_at(Warning)` includes errors.

| Level | Typical message |
| - | - |
| `Info` | `` `x` is provided by 2 sources: ...``, `symlink skipped; enable follow_symlinks to scan it` |
| `Warning` | `name \`x\` does not match its directory \`y\``, `missing \`name\`; using the directory name`, `description is N bytes; catalog listings get noisy over 400`, `symlink resolves outside its source root; refused` |
| `Error` | every `Frontmatter`, `MissingField`, `InvalidName` and `TooLarge` failure; `cannot read disabled list; treating every skill as disabled: ...` |

An `Error`-level diagnostic means the skill did not validate. It is still present in the
catalog. `vikram skills validate` exits 1 when any `Error`-level diagnostic exists.
