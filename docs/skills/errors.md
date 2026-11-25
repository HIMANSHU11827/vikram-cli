# Errors — SkillError and DiagnosticLevel

## `SkillError`

The crate's error type (`crates/vikram-skills/src/error.rs`). Variants:

| Variant | Cause | `is_content_error()` |
| - | - | - |
| `NotFound { name, sources }` | Skill not found by name | false |
| `InvalidName { name, reason }` | Name fails validation | true |
| `Io { path, reason }` | File system error | false |
| `Frontmatter { path, reason }` | Missing delimiters, malformed YAML, duplicate keys | true |
| `MissingField { path, field }` | A required frontmatter field is absent | true |
| `PathEscape { path }` | Path traversal attempt | false |
| `Disabled { name }` | Skill is disabled | false |
| `AlreadyExists { name, path }` | Install/create would clobber | false |
| `MissingDependency { owner, name }` | A skill dependency is absent | false |
| `CircularDependency { chain }` | Dependency cycle | false |
| `UntrustedScript { name, level }` | Script refused at this trust level | false |
| `TooLarge { what, size, limit }` | A budget was exceeded | true |
| `MissingResource { name, rel }` | Resource path does not exist | false |
| `UpdateConflict { name, path }` | Modified locally since install | false |
| `InvalidBundle { path, reason }` | Bundle definition is broken | false |
| `Install(String)` | Install failed | false |
| `Unsupported { what }` | Unknown permission/verb | false |
| `Denied { reason }` | Policy refused | false |

`is_content_error()` returns `true` for `InvalidName`, `Frontmatter`, `MissingField` and `TooLarge` —
the skill itself is broken — and `false` for infrastructure, policy and identity errors. Use it to
distinguish content problems from environment problems.

## `Diagnostic`

A non-fatal finding produced during discovery or validation. Carries:

- `level: DiagnosticLevel`
- `path: PathBuf` — the file or directory the diagnostic refers to.
- `message: String`

## `DiagnosticLevel`

`Info`, `Warning`, `Error`, in that order. `Catalog::diagnostics_at(level)` filters. An `Error`-level
diagnostic means the skill did not load; nothing is silently dropped regardless of level.
