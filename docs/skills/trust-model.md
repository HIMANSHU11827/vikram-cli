# VIKRAM skill trust model

Trust is a property of **where a skill came from**, never of what it claims to be. A skill's frontmatter cannot
grant itself permissions; declared permissions are requests evaluated by policy.

## Trust levels

| Level | Meaning | Typical source |
| - | - | - |
| `Builtin` | Ships inside the VIKRAM binary | `builtin::catalog()` |
| `Verified` | Imported from an explicitly trusted source | a root under `trusted_sources` |
| `UserTrusted` | Native layout under the operator's own skills root | `~/.vikram/skills`, `<persona>/skills` |
| `ProjectTrusted` | Native project skill **and** `project_trusted = true` | `<project>/.vikram/skills` |
| `Community` | Everything else that is not denied | compat layouts, untrusted repos, external paths |
| `Untrusted` | Matched by `deny` | any |

`compat` is an input only in one direction: a non-native layout (`claude`, `opencode`, `hermes`)
under a user or project root is `Community`, not `UserTrusted`/`ProjectTrusted`. A native layout
in a trusted location keeps the higher level. (R3 in `docs/skills/skills-api-contract.md`.)

## How `level_for` decides (R3, in order)

1. If the deny list matches (bare name, exact absolute dir, path prefix, or `/<entry>` suffix) → `Untrusted`.
   First match wins; a deny entry matching nothing is not an error.
2. `Scope::Builtin` → `Builtin`.
3. `Scope::Persona` — native → `UserTrusted`, else `Community`.
4. `Scope::User` — native → `UserTrusted`, else `Community`.
5. `Scope::Project` — native **and** `project_trusted == true` → `ProjectTrusted`, else `Community`.
6. `Scope::Imported` + dir under a `trusted_sources` prefix → `Verified`, else `Community`.
7. `Scope::External` → `Community`.

`Verified` is reachable only via step 6. `deny` wins over every scope, `Builtin` included.

## What a skill can never do, regardless of level

- It cannot execute itself. Nothing in `vikram-skills` runs skill content ("it parses, validates, copies and
  describes it"). Scripts run only through the shell tool, under the same approval policy as any other command.
- It cannot become a permission grant. A skill's `allowed-tools` / `vikram.permissions` are requests; the policy
  layer evaluates them. `Trust::External` is the floor for skill text entering the model.
- It cannot widen its own trust by editing its frontmatter. `Manager::install` derives the directory name from the
  validated `name`, so a skill can never be installed under a mismatched identity.
- It cannot be silently overwritten. `Manager` refuses to clobber an existing directory (install aborts if the
  destination exists).
- It cannot carry its permissions across turns. Activation is per-turn; "Do not carry skills across turns unless
  re-mentioned."

## Declared permissions are requests

`TrustPolicy::permission_request(name, perm)` and `permission_requests(name, perms)` build `PermissionRequest`
values for the policy layer. The skill declares; the policy decides. A skill at `Community` level that asks for
`shell.exec` is denied by default policy — the operator must explicitly allow it.

## User roots are not all trusted the same way

- Native user roots (`<home>/skills`, and `<home>/skills/agents`) are `UserTrusted`.
- Compat layouts under the user root (`skills/claude`, `skills/opencode`, `skills/hermes`) are
  `Community`: nobody verified who wrote them.
- Project roots are `Community` unless the layout is native **and** `project_trusted` is set.
  This is a deliberate asymmetry: a skill checked into a repository is reviewed by you, not by the
  system.

## Operator controls

- `project_trusted: bool` — whether native project-tree skills get `ProjectTrusted`.
- `trusted_sources: Vec<String>` — directory prefixes whose imported skills become `Verified`.
- `deny: Vec<String>` — names, absolute paths, or path prefixes that become `Untrusted`.

State lives at `<state_dir>/trust-policy.json` — `$VIKRAM_HOME/skills/.vikram/trust-policy.json`
(`TrustPolicy::load` / `save`). Default is all-false / empty.
