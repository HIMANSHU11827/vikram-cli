# Trust Policy File

The trust policy controls which skill sources are trusted and which are denied. It is stored as JSON in the
state directory.

## File location

`<state_dir>/trust-policy.json` (see `paths::state_dir()`). Loaded via `TrustPolicy::load()` or
`TrustPolicy::load_in(state_dir)`.

## File format

```json
{
  "project_trusted": false,
  "trusted_sources": ["/home/user/imports"],
  "deny": ["/tmp/untrusted", "suspicious-skill"]
}
```

| Field | Type | Default | Description |
| - | - | - | - |
| `project_trusted` | bool | `false` | Whether project-scoped skills are auto-trusted |
| `trusted_sources` | array of strings | `[]` | Canonicalized directory prefixes whose Imported skills get `Verified` |
| `deny` | array of strings | `[]` | Deny rules (name or path) |

## Deny rule matching order

An entry matches when it is the skill directory name, the exact absolute directory path, a path
prefix of it, or a trailing `/<entry>` segment. There is no source-id form.

First match wins. A deny entry that matches nothing is not an error.

## Saving

`TrustPolicy::save()` writes to the default state dir. `save_in(state_dir)` writes to a specific dir. Both use
atomic write (temp file + rename).

## Permission requests

`TrustPolicy::permission_request(name, perm)` builds a `PermissionRequest` verbatim from the
declared `action:resource` string, always originating at `Trust::External` — content a skill declares
can never be the thing that authorises it. The policy layer decides; an unknown verb is refused
(`SkillError::Unsupported`) rather than treated as harmless.

## Operator controls

- Edit `trust-policy.json` directly, or use `vikram skills` commands.
- `vikram skills doctor` shows the current trust configuration.
- `project_trusted` should only be set to `true` in environments where the project directory is fully trusted.
