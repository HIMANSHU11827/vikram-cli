# Permissions and trust

A skill's declared permissions are a **request**, never a grant. Trust is determined by where the
skill lives, not by what it says.

## Trust levels

| Level | Meaning |
| - | - |
| `Builtin` | Shipped with VIKRAM. Highest trust. |
| `Verified` | Imported skill under a trusted source prefix. |
| `UserTrusted` | User (or persona) skill in the native layout under `<VIKRAM_HOME>/skills`. |
| `ProjectTrusted` | Native project root skill, project marked trusted. |
| `Community` | Default for non-native layouts, untrusted project skills, untrusted imports, external. |
| `Untrusted` | Matches a deny rule. |

## How `level_for` decides (R3)

Ordered: deny first, then the scope/compat match, first match wins:

1. Deny rule matches (name, absolute path, path prefix) → `Untrusted`.
2. `Scope::Builtin` → `Builtin`.
3. `Scope::Persona` — `Native` → `UserTrusted`, else `Community`.
4. `Scope::User` — `Native` → `UserTrusted`, else `Community`.
5. `Scope::Project` — `Native` **and** `project_trusted` → `ProjectTrusted`, else `Community`.
6. `Scope::Imported` under a `trusted_sources` canonicalized prefix → `Verified`, else `Community`.
7. `Scope::External` → `Community`.

`compat` matters only through that rule: a Claude/OpenCode/Hermes layout under the user root is
`Community`, not `UserTrusted`; format is not itself a trust signal, layout plus location is.

## Deny rules

`TrustPolicy` holds a `deny` list. An entry matches when it is the skill directory name, the exact
absolute directory path, a path prefix of it, or a trailing `/<entry>` segment. First match wins; a
deny entry that matches nothing is not an error.

## Permission requests

`TrustPolicy::permission_request(name, perm)` builds a `PermissionRequest` for a declared permission.
The policy layer (MandatoryFloor) evaluates it. A skill can never bypass a deny.

## Operator controls

- `TrustPolicy::load()` / `load_in(state_dir)` — read policy from disk.
- `TrustPolicy::save()` / `save_in(state_dir)` — persist.
- Policy file lives in the state dir.

## Non-negotiables

- Skill text always enters the model as `Trust::External`, regardless of root.
- Declared permissions are requests, never grants.
- A skill cannot raise its own trust by editing its frontmatter.
- `Verified` is reachable only via Imported + trusted_sources.
