# State and configuration

> Verified against `101895d` on 2026-11-27.

Home-directory resolution, root layout and environment variables are covered once, in
`configuration.md`. This page is only about mutable state and its lifetime.

## State directory

`paths::state_dir()` = `<home>/skills/.vikram` = `$VIKRAM_HOME/skills/.vikram`.
`Manager` uses `self.root.join(".vikram")`, which is the same path for the default
`Manager::new()` (`root = user_skills_dir()`) and stays self-contained for `Manager::at(tmp)`.

| Path | Content | Lifecycle |
| - | - | - |
| `disabled.json` | JSON array of skill names | written by enable/disable; read once per `Catalog::discover` |
| `trust.json` | `TrustPolicy` JSON | read once per discover; defaults when missing |
| `history/<name>/history.json` | array of `Manifest`, newest 20 kept | appended by install |
| `history/<name>/snapshots/<installed_ms>/` | file copies for rollback | written with each manifest, pruned with the oldest |
| `trash/<name>-<ts>/` | deleted or replaced skill directories | never pruned automatically |
| `staging/` | half-built skills during install/create | removed on success and on failure |

Nothing is cached in memory between processes. Within one process, `Catalog` is rebuilt per
call and per turn; `TrustPolicy` and `BundleIndex` are re-read on each `load()`.

## `disabled.json`

A JSON array of names. Invalid names in the file are dropped silently; a file that cannot be
parsed is an `Error` diagnostic and **all** skills report as disabled for that scan (fail
closed). There is no per-scope or per-persona disable.

## Process globals

| Global | Effect |
| - | - |
| `VIKRAM_HOME` | changes every path in this subtree; environment reads are not synchronized |
| current directory | the last-resort home (`.vikram`) and the CLI's workspace when `config.workspace_root` is unset |

Concurrency rule: do not mutate `VIKRAM_HOME` in a threaded test. Use
`DiscoveryOptions::with_home`, `with_state_dir`, `with_trust`, `Manager::at`,
`History::load_in`, `TrustPolicy::load_in`, `BundleIndex::load_in`.
