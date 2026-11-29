# Metadata — the `vikram:` extension

> Verified against `101895d` on 2026-11-27.

The open Agent Skills standard defines `metadata` as a string→string map. VIKRAM adds a
structured `vikram:` key in the frontmatter, parsed into `VikramExtension`.
Source: `crates/vikram-skills/src/metadata.rs`.

## `vikram:` fields

| Field | Type | Default | Description |
| - | - | - | - |
| `version` | string | `None` | display only |
| `min_vikram` (alias `min-vikram`) | string | `None` | stored, never compared |
| `categories` | list of strings | `[]` | search and scoring |
| `tags` | list of strings | `[]` | search and scoring |
| `requires` | list of strings | `[]` | `name` or `name@>=1.2`; **nothing resolves it** |
| `recommends` | list of strings | `[]` | stored, never read |
| `permissions` | list of strings | `[]` | `action:resource`; converted on demand only |
| `activation` | string | `suggested` | `auto`, `suggested`, `manual` and their aliases |
| `author` | string | `None` | display |
| `source` | string | `None` | display |
| `tests` | list of strings | `[]` | relative paths inside the skill; `validate` warns for each missing one |

`ActivationPolicy::parse` accepts `auto`/`automatic`/`always`, `suggested`/`suggest`/`default`,
`manual`/`never`/`off`, case-insensitively, trimmed. Anything else produces the warning
``unknown activation policy `x`; using `suggested` `` and keeps `suggested`.

## Caller-visible failure modes

| Case | Behaviour |
| - | - |
| `vikram:` absent | every field defaulted |
| `vikram:` present but not a map | ignored, every field defaulted |
| unknown subkey under `vikram:` | silently ignored; no warning; survives only in `frontmatter.entries` |
| `activation` not a string | ignored, `suggested` |
| `activation` a string that does not parse | warning, `suggested` |
| `tags`/`categories`/`requires`/… a scalar instead of a list | `Yaml::strings()` accepts it as a one-element list |
| a list-of-maps value (e.g. an unquoted `Bash(git:*)` under `tests`) | flattened as `key:value` per item |

## Dotted fallbacks inside `metadata:`

When the `vikram:` key does not set a field, a few dotted keys inside `metadata:` fill it.
The explicit map wins per field; there is no union.

| Field | Fallback keys, in order |
| - | - |
| `version` | `metadata["vikram.version"]`, then `metadata["version"]` |
| `tags` | `metadata["vikram.tags"]`, then `metadata["tags"]` (comma-split) |
| `categories` | `metadata["category"]`, then `metadata["categories"]` (comma-split) |
| `activation` | `metadata["vikram.activation"]` |
| `author` | `metadata["author"]` |

`requires`, `recommends`, `permissions`, `tests`, `source` and `min_vikram` have **no**
dotted fallback — only the `vikram:` map can set them.

## On-disk spelling

| Key | Emitted as | Accepted as |
| - | - | - |
| allowed tools | `allowed-tools` | `allowed-tools`, `allowed_tools` |
| minimum version | `min_vikram` | `min_vikram`, `min-vikram` |

Everything else is emitted with the spelling shown in the field table. Aliases are resolved
before unknown-key detection, so `allowed_tools` is never reported as unknown.

## `Yaml::strings()`

Total, never panics:

| YAML type | Result |
| - | - |
| `Null` | `vec![]` |
| `Bool(b)` | `vec!["true"]` / `vec!["false"]` |
| `Int(i)` | `vec![i.to_string()]` |
| `Str(s)` | `vec![s.clone()]` |
| `List(items)` | `items.iter().flat_map(strings)` |
| `Map(pairs)` | `vec!["key:value", ...]` in source order |

## Example

```yaml
---
name: my-skill
description: Does something useful when triggered.
metadata:
  author: example-org
  version: "1.0"
vikram:
  version: "1.0"
  activation: auto
  tags: [rust, testing]
  categories: [development]
  min_vikram: "0.2.0"
  permissions: ["fs.read:workspace"]
---
```

Note `metadata.version` and `vikram.version` both set: the `vikram:` block wins, and the
`metadata:` entry is only visible through `vikram skills show` under "labels" — it is not a
second source of truth.
