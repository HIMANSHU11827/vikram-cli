# Permissions and trust

> Verified against `101895d` on 2026-11-27.

A skill's declared permissions are a **request**, never a grant. Trust is determined by
where the skill lives, not by what it says. Source: `crates/vikram-skills/src/trust.rs`.

## Trust levels

| Level | Meaning |
| - | - |
| `Builtin` | shipped inside the binary (`include_str!`) |
| `Verified` | `Imported` scope under a `trusted_sources` prefix |
| `UserTrusted` | native layout under a user root or a persona root |
| `ProjectTrusted` | native project root, `project_trusted = true` |
| `Community` | non-native layout, untrusted project, untrusted import, external path |
| `Untrusted` | matches a `deny` entry |

## `level_for`, in order

1. `deny` match → `Untrusted`.
2. `Scope::Builtin` → `Builtin`.
3. `Scope::Persona` — native → `UserTrusted`, else `Community`.
4. `Scope::User` — native → `UserTrusted`, else `Community`.
5. `Scope::Project` — native **and** `project_trusted` → `ProjectTrusted`, else `Community`.
6. `Scope::Imported` under a `trusted_sources` entry → `Verified`, else `Community`.
7. `Scope::External` → `Community`.

`compat` matters or not: a non-native layout is never `UserTrusted` or `ProjectTrusted`.
That means `<home>/skills/agents`, `<home>/skills/claude`, `<home>/skills/opencode` and
`<home>/skills/hermes` are all `Community`; only `<home>/skills` itself is `UserTrusted`.

## Deny rules

Entries match by directory name, exact path, `/<entry>` suffix, or raw path prefix. They
are checked before the scope, so a denied builtin is `Untrusted`. A deny entry that matches
nothing is not an error.

## Permission requests

```rust
TrustPolicy::permission_request(&name, "fs.write:workspace")?
TrustPolicy::permission_requests(&name, &perms)?
```

Both produce `PermissionRequest`s with `Trust::External` as the origin. The policy engine
decides whether anything is granted; `vikram-skills` only translates the string. A verb it
does not recognise is `SkillError::Unsupported`. The verb table is in
`frontmatter-reference.md`.

No caller invokes these converters today: a skill's `vikram.permissions` list is stored and
displayed, and that is all.

## Operator controls

| Control | Where |
| - | - |
| `project_trusted` | `<state_dir>/trust.json` |
| `trusted_sources` | same |
| `deny` | same |
| disable / delete a skill | `vikram skills disable`, `vikram skills delete` |
| see the effective levels | `vikram skills list` (TRUST column), `vikram skills show <name>` |

## Non-negotiables

- Skill text enters the model as `Trust::External`, both as the catalogue system message
  and as `skill.load` tool output.
- Declared permissions are requests, never grants.
- A skill cannot raise its own trust by editing its frontmatter.
- `Verified` is reachable only through `Imported` + `trusted_sources`.
- Compat can lower a level; it can never raise one.
