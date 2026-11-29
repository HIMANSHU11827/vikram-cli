# VIKRAM skill trust model

> Verified against `101895d` on 2026-11-27.

Trust is a property of **where a skill was found**, never of what its frontmatter claims.
Source: `crates/vikram-skills/src/skill.rs` (`TrustLevel`),
`crates/vikram-skills/src/trust.rs` (`TrustPolicy`).

## Levels

| Level | `label()` | Meaning |
| - | - | - |
| `Builtin` | `builtin` | compiled into the binary via `include_str!` |
| `Verified` | `verified` | an `Imported`-scope skill under a `trusted_sources` prefix |
| `UserTrusted` | `user` | native layout in a user or persona root |
| `ProjectTrusted` | `project` | native project skill, with `project_trusted = true` |
| `Community` | `community` | everything else not denied |
| `Untrusted` | `untrusted` | matched by a `deny` entry |

`TrustLevel` derives `Ord` in exactly that declaration order, but nothing sorts on it; the
`level_for` mapping below is the only thing that assigns a level.

## `level_for(scope, compat, dir)` — the real order

```text
1. deny matches name / full path / path prefix / "<path>/<entry>"  -> Untrusted
2. scope == Builtin                                                -> Builtin
3. scope == Persona, compat == Native                              -> UserTrusted
4. scope == Persona, otherwise                                     -> Community
5. scope == User,    compat == Native                              -> UserTrusted
6. scope == User,    otherwise                                     -> Community
7. scope == Project, compat == Native, project_trusted             -> ProjectTrusted
8. scope == Project, otherwise                                     -> Community
9. scope == Imported, dir under a trusted_sources entry            -> Verified
10. scope == Imported                                              -> Community
11. scope == External                                              -> Community
```

`deny` is evaluated first, so even a builtin can be denied. `compat` matters, but only as
"native or not native": a non-native layout never reaches `UserTrusted` or
`ProjectTrusted`, and a non-native project skill is `Community` even when the project is
trusted.

`Verified` is reachable only through step 9. No other branch produces it, and no default
root produces `Scope::Imported` at all — you have to register one with
`DiscoveryOptions::with_root(Scope::Imported, ...)`.

## Deny matching

Entries are trimmed; empty entries are ignored. An entry matches when:

- it equals the skill directory's file name, or
- it equals the full directory path, or
- the full path ends with `/<entry>`, or
- the full path **starts with** the entry (a plain string prefix, not a path-aware one).

There is no `scope:compat` source-id form and no canonicalization. Prefix matching is
literal, so `deny: ["/tmp/sk"]` also matches `/tmp/skills/x`.

## Policy file

`<state_dir>/trust.json` — i.e. `$VIKRAM_HOME/skills/.vikram/trust.json`. Schema and
behaviour are in `trust-policy.md`.

## What a skill can never do

- Execute itself. Nothing in `vikram-skills` runs skill content; scripts are read as bytes
  and refused at levels where `allows_scripts()` is false (`Builtin`, `Verified`,
  `UserTrusted` only).
- Become a grant. `vikram.permissions` entries are converted to `PermissionRequest`s with
  `Trust::External` on demand; nothing calls the conversion automatically.
- Raise its own level by editing frontmatter. The level is computed from the root.
- Reach the prompt unbidden. The turn loop injects names and descriptions only.
- Carry state across turns. There is no activation carry-over because there is no
  activation state.

## `allows_scripts()` / `allows_activation()`

| Level | `allows_scripts()` | `allows_activation()` |
| - | - | - |
| `Builtin` | yes | yes |
| `Verified` | yes | yes |
| `UserTrusted` | yes | yes |
| `ProjectTrusted` | no | yes |
| `Community` | no | yes |
| `Untrusted` | no | **no** |

`allows_activation()` is false only for `Untrusted`. Nothing in the runtime consults it
today; the selector is the only consumer of `TrustLevel` outside the CLI, and it simply
skips `Untrusted`.
