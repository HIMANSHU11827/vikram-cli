# `SKILL.md` frontmatter reference

> Verified against `101895d` on 2026-11-27.

Source of truth: `crates/vikram-skills/src/frontmatter.rs` (the parser),
`crates/vikram-skills/src/metadata.rs` (the schema and validation) and
`crates/vikram-skills/src/error.rs` (the failures). The runnable check is
`vikram skills validate <dir>` and `vikram skills show <name>`.

There is no serde struct for the frontmatter. The parser produces a generic `Yaml`
tree, and `SkillMetadata::from_frontmatter` reads named keys out of it. That has two
consequences worth knowing before reading the tables:

- There is no `deny_unknown_fields`. An unrecognised top-level key is never an error;
  it is kept and re-emitted.
- A known key with the wrong shape is usually ignored rather than rejected (a list where
  a string was expected falls back to the default, sometimes with a warning).

## Document skeleton

```markdown
---
name: example-skill
description: What it does and when to use it.
---

Body markdown.
```

The block is a line whose trimmed content is `---`, then YAML, then a second such line.
A leading `---` with no closing line is treated as a Markdown horizontal rule: the whole
file becomes the body and no frontmatter is read.

### YAML subset accepted

| Construct | Accepted |
| - | - |
| Plain, single-quoted, double-quoted scalars | yes; `\n \r \t \0 \\ \" \/ \uXXXX` escapes in double quotes |
| `\|` literal and `>` folded block scalars | yes, with `-` (strip) and `+` (keep) chomping; default is clip |
| Inline lists `[a, b]`, nested | yes |
| Indented maps and `- item` lists (scalars and `key: value` maps) | yes |
| `#` comments | yes, outside quotes, only after whitespace |
| `yes`/`no`/`true`/`false`, `~`, `null`, integers | typed, not strings |
| Floats, dates, anchors, aliases, flow maps `{a: b}` | **not** parsed; stay strings or fail |
| Duplicate key in one map | `Frontmatter` error, `duplicate key \`x\`` |
| Tab in indentation | `Frontmatter` error |
| Nesting deeper than 32 levels | `Frontmatter` error |
| Top-level sequence (`- a`) | `Frontmatter` error, `frontmatter must be a mapping, found a sequence` |
| Unknown keys | kept in `SkillMetadata.unknown`, re-emitted in source order |

A colon is only a key separator when followed by a space or end of line, so
`url: http://example.com/x` stays one string.

## Top-level fields

`KNOWN_KEYS` is exactly: `name`, `description`, `license`, `compatibility`,
`allowed-tools`, `allowed_tools`, `metadata`, `vikram`.

| Field | Type | Required | Constraint | When absent |
| - | - | - | - | - |
| `name` | string | no | at most 64 bytes; lowercase ASCII `a-z`, digits `0-9`, `-`; must start with a letter or digit; no trailing `-`; no `--` | the directory name is used and a warning is recorded |
| `description` | string (a list is flattened with spaces) | **yes** | non-empty; over 1024 bytes is `TooLarge`; over 400 bytes is a warning | `MissingField { field: "description" }` |
| `license` | string | no | none; trimmed, empty means absent | `None` |
| `compatibility` | string | no | none; trimmed, empty means absent | `None` |
| `allowed-tools` (alias `allowed_tools`) | list or scalar, flattened to strings | no | none | empty list |
| `metadata` | map | no | nested maps flatten to dotted keys; values joined with `, ` | empty |
| `vikram` | map | no | see below | every field defaulted |
| any other key | any YAML | no | none | — |

A `name` that is present but not a string is ignored with a warning
("`name` is not a string; using the directory name"). A `name` that does not match the
directory produces a warning and the skill still loads under the **directory** name.

`NAME_MAX = 64`, `DESCRIPTION_MAX = 1024`, `DESCRIPTION_WARN = 400`. All three are
**bytes**, not characters.

## The `vikram:` extension

Read only from the `vikram:` map (nested under it, indented). Keys are case-sensitive.

| Key | Type | Default | Notes |
| - | - | - | - |
| `version` | string | `None` | surfaced in `SkillSummary.version`; nothing enforces it |
| `min_vikram` (alias `min-vikram`) | string | `None` | carried only; no version comparison is implemented |
| `categories` | list of strings | empty | |
| `tags` | list of strings | empty | |
| `requires` | list of strings | empty | each item is `name` or `name@>=1.2`; the version part is stripped by `dependency_name`, and **nothing resolves it** |
| `recommends` | list of strings | empty | advisory, nothing reads it |
| `permissions` | list of strings | empty | `action:resource`; converted to policy requests on demand |
| `activation` | string | `suggested` | `auto`/`automatic`/`always`, `suggested`/`suggest`/`default`, `manual`/`never`/`off`; anything else warns and stays `suggested` |
| `author` | string | `None` | |
| `source` | string | `None` | |
| `tests` | list of strings | empty | relative paths inside the skill; `Manager::validate` warns for each that does not exist |

Unknown keys **inside** `vikram:` are not read and produce no warning. They survive only
because the whole frontmatter entry is re-emitted.

### What actually consumes each field

| Field | Consumer | Effect |
| - | - | - |
| `activation` | `Catalog::activation_policy`, `Selector::select` | `manual` excludes the skill from `Selector` output unless pinned. The runtime turn loop does not call `Selector`, so `manual` does not block `skill.load` |
| `permissions` | `TrustPolicy::permission_requests` | builds `PermissionRequest`s with `Trust::External`; nothing calls this automatically |
| `version` | `SkillSummary`, `vikram skills show`, export manifest | display only |
| `tags`, `categories` | `Catalog::search`, `Selector`, CLI table | search and scoring only |
| `requires`, `recommends`, `tags`, `categories`, `author`, `source`, `min_vikram` | `vikram skills show` | display and search only |
| `tests` | `Manager::validate` | each entry is treated as a relative path; a missing file produces the warning `declared test \`<path>\` does not exist` |

`requires` is **not** a dependency system. The only producer of
`SkillError::MissingDependency` is bundle resolution (`bundle.rs`), not a skill's
`requires` list. `SkillError::CircularDependency` exists but is never constructed.

### Permission verbs

`TrustPolicy::permission_request` splits on the first `:`; a missing resource becomes `*`.
`classify` maps the verb (case-insensitively) as follows:

| Verb | Action | Side effect |
| - | - | - |
| `fs.read`, `fs.list`, `fs.stat` | Read | None |
| `fs.write`, `fs.append`, `fs.delete`, `fs.move` | Write | LocalMutation |
| `shell.run`, `shell.exec`, `process.spawn` | Execute | ExternalChange |
| `net.http`, `net.fetch` | Network | ExternalChange |
| `delegate`, `agent.delegate` | Delegate | None |
| `admin`, `admin.configure` | Admin | Destructive |
| `spend`, `spend.purchase` | Spend | ExternalChange |
| any other `fs.*` | Write | LocalMutation |
| any other `shell.*` / `net.*` / `delegate.*` / `admin.*` / `spend.*` | same family as above | same as above |
| anything else | `SkillError::Unsupported` | — |

Unknown `fs.*` verbs are deliberately treated as writes: a permission the crate does not
understand must not look weaker than one it does.

## Dotted keys inside `metadata:`

The standard `metadata:` map is a fallback source for a few extension fields. The
explicit `vikram:` key always wins for that field; there is no union and no merge.

| Key inside `metadata:` | Fills | Fallback order |
| - | - | - |
| `vikram.version`, `version` | `vikram.version` | `vikram.version` → `metadata["vikram.version"]` → `metadata["version"]` |
| `vikram.tags`, `tags` | `vikram.tags` (split on commas) | `vikram.tags` → the first of those two |
| `category`, `categories` | `vikram.categories` (split on commas) | `vikram.categories` → `category` → `categories` |
| `author` | `vikram.author` | `vikram.author` → `metadata["author"]` |
| `vikram.activation` | `vikram.activation` | `vikram.activation` → `metadata["vikram.activation"]` |

Nested maps under `metadata:` flatten to dotted keys, so `metadata: { vikram: { tags: x } }`
also reaches `vikram.tags`.

## Fields the crate accepts but does not enforce

| Field | Behaviour |
| - | - |
| `allowed-tools` | stored in `SkillMetadata.allowed_tools`, read by nothing. Not a sandbox, not a grant, not a warning (uncommitted work in the tree is adding tool admission; at `101895d` there is no consumer) |
| `compatibility` | stored verbatim, no length cap, read by nothing |
| `license` | stored verbatim |
| `min_vikram` | stored verbatim; no comparison with the crate version |

## How the body is handled

| Property | Behaviour |
| - | - |
| Stored as | `Frontmatter.body`: everything after the closing `---` line, verbatim, including CRLF |
| Reaches the record as | `Skill.instructions` / `LoadedSkill.instructions`, possibly truncated |
| Missing frontmatter | not an error: empty entry list, whole file is the body |
| Hard cap | `Budget::instruction_bytes`, default 24 000 bytes |
| Truncation | cuts at the last whole line before the cap and appends `… (truncated at 24000 bytes; read references/<file> for the rest)`; the notice names the first reference resource in the skill, or `references/<file>` when there is none |
| Visible | `LoadedSkill.truncated = true`; `instructions_bytes` is what was kept |
| Resources | `resource_bytes` 12 000 and `max_resources` 32 by default; the rest land in `LoadedSkill.omitted` |
| Injected when | never automatically. The turn loop injects the catalogue (name + description + scope) only; the body arrives when the model calls `skill.load` |

## Validation error catalogue

| Variant | Cause |
| - | - |
| `NotFound { name, sources }` | `catalog.resolve` found nothing, or the loader cannot find `SKILL.md` |
| `InvalidName { name, reason }` | `validate_name` failed |
| `Io { path, reason }` | filesystem read/write failed |
| `Frontmatter { path, reason }` | parse failure; `reason` carries the line number where there is one |
| `MissingField { path, field }` | `description` absent or blank |
| `PathEscape { path }` | resource path absolute, contains `..`, contains `\` or NUL, or resolves outside the root |
| `Disabled { name }` | produced by bundle resolution when a member is disabled |
| `AlreadyExists { name, path }` | create, import, duplicate or export target already exists |
| `MissingDependency { owner, name }` | a **bundle** names a member the catalog does not have |
| `CircularDependency { chain }` | declared, never constructed |
| `UntrustedScript { name, level }` | `Loader::read_resource` on a script, or `read_script` at a level where `allows_scripts()` is false |
| `TooLarge { what, size, limit }` | description over 1024 bytes, or a resource over its read budget |
| `MissingResource { name, rel }` | resource absent, or any resource read on a builtin |
| `UpdateConflict { name, path }` | rollback found local edits |
| `InvalidBundle { path, reason }` | bundle file malformed, or `skills:` missing/empty |
| `Install(String)` | install failure, including every git failure |
| `Unsupported { what }` | unknown permission verb, or an empty permission string |
| `Denied { reason }` | policy refusal, e.g. a network clone without consent, a symlink |

`is_content_error()` is true for `Frontmatter`, `MissingField`, `InvalidName` and
`TooLarge`. Discovery keeps such a skill in the catalog with `valid: false` plus an
`Error` diagnostic instead of dropping it.

### Reasons inside the `Frontmatter` variant

| Reason | Cause |
| - | - |
| `duplicate key \`x\`` | the same key twice in one map |
| `tab characters are not allowed in indentation` | a tab opened a line |
| `unexpected indentation on line N` | a child is indented deeper than its parent expects |
| ``expected `key: value` on line N, found `...` `` | a line inside the block is not a mapping entry |
| `empty mapping key` | a line begins with `:` |
| `frontmatter must be a mapping, found a sequence` | the block starts with `- item` |
| `unexpected indentation ...` / `frontmatter nested deeper than 32` | nesting limit |
| `unterminated double-quoted scalar` / `unterminated single-quoted scalar` | missing closing quote |
| `unterminated escape in double-quoted scalar` | string ends on a backslash |
| `truncated \u escape` / `invalid \u escape` / `invalid code point` | bad `\u` escape |
| `unexpected content after quoted scalar` | text after the closing quote |
| `unterminated inline list` | `[a, b` with no `]` |

## Known drift

1. **Bytes, not characters.** `NAME_MAX`, `DESCRIPTION_MAX` and the 400-byte warning all
   compare `str::len()`. A 64-character name in a non-ASCII script is rejected for length
   before the character rule is checked.
2. **`Frontmatter.raw` is the inner block.** It holds the text between the delimiters.
   After `with()` it holds the canonical re-emit, not the source bytes — do not hash it.
3. **Duplicate `skills` entries in the schema table are absent by design.** The parser
   rejects duplicates; there is no "last wins".
4. **`expect_used`/`unwrap_used` are denied outside tests**, so a shape the parser does not
   handle surfaces as an error, never a panic.
