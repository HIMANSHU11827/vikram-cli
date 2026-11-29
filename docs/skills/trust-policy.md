# Trust Policy File

> Verified against `101895d` on 2026-11-27.

Source: `crates/vikram-skills/src/trust.rs`.

## Location

`<state_dir>/trust.json`, which is `$VIKRAM_HOME/skills/.vikram/trust.json` for the
default home. The constant is `TRUST_FILE: &str = "trust.json"` — **not**
`trust-policy.json`, which several older docs name.

`TrustPolicy::load()` reads the default state dir; `TrustPolicy::load_in(dir)` reads an
explicit one.

## Format

JSON, deserialized with `#[serde(default)]`, so any subset of the keys works:

```json
{
  "project_trusted": false,
  "trusted_sources": ["/home/user/imports"],
  "deny": ["suspicious-skill", "/tmp/untrusted"]
}
```

| Field | Type | Default | Effect |
| - | - | - | - |
| `project_trusted` | bool | `false` | native project roots become `ProjectTrusted` instead of `Community` |
| `trusted_sources` | array of strings | `[]` | an `Imported` skill whose full path equals an entry or starts with `<entry>/` becomes `Verified` |
| `deny` | array of strings | `[]` | matching skills become `Untrusted` |

## Failure modes

| Situation | Behaviour |
| - | - |
| File absent | default policy, no message |
| File unreadable or invalid JSON | message on stderr (`vikram: ignoring unreadable <path>: ...`), then the default policy |
| Unknown JSON keys | ignored by serde |

A corrupt file falls back to permissive defaults rather than refusing to start. That is a
deliberate trade: the tool must run, and `doctor` prints the policy it is using.

## Deny matching, precisely

An entry matches when it is the skill's directory name, the exact full path, a trailing
`/<entry>` of the full path, or a raw string prefix of the full path. First match wins
conceptually, though the implementation is a single `any()`. Empty entries are skipped. A
deny entry that matches nothing is not an error.

There is no source-id form (`project:claude` is not a thing here).

## Saving

`TrustPolicy::save()` and `save_in(dir)` write pretty JSON through `paths::atomic_write`
(temp file sibling, then rename). Nothing in the CLI calls `save`; edit the file by hand.

`vikram skills doctor` prints `project trusted: yes/no`, the trusted sources and the deny
list.

## Permission conversion

`TrustPolicy::permission_request(name, perm)` and `permission_requests(name, perms)` turn
`action:resource` strings into `PermissionRequest`s originating at `Trust::External`. A
missing resource becomes `*`. Unknown verbs are `SkillError::Unsupported`, not silently
granted. No code path calls these automatically — the skill's `permissions` list is an
inert declaration until something evaluates it.
