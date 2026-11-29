# Performance — budgets, costs and scaling

> Verified against `101895d` on 2026-11-27.

Measured facts only where a number comes from code. Nothing here was timed on this machine;
`benchmarks.md` records the one benchmark harness that exists.

## Budgets

`Budget::default()` in `crates/vikram-skills/src/loader.rs`:

| Budget | Default | Limits |
| - | - | - |
| `catalog_bytes` | 16 000 | the whole catalogue listing injected into the prompt |
| `instruction_bytes` | 24 000 | one skill's instructions |
| `total_skill_bytes` | 48 000 | one skill's instructions plus its listed resources |
| `resource_bytes` | 12 000 | one resource file read |
| `max_resources` | 32 | resources listed for one skill |

Note: uncommitted work in the tree renames `catalog_bytes` to `catalog_tokens: u64`
(default 2 000). This page describes `101895d`. See `docs/audit/docs-skills-report.md`.

`catalog_bytes` is enforced in exactly one place: `Loader::catalog_listing`, which is what
`assemble_context` in `turn.rs` calls. There is no separate per-description character cap
and no "N skills omitted" marker. The listing is cut at a line boundary and ends with
`… (catalog truncated at 16000 bytes)`.

## Degradation, stage by stage

| Stage | When over budget | Visible signal |
| - | - | - |
| A — catalogue | stop adding lines, append the truncation marker | `catalog_listing()` returns `truncated: true` (the turn loop ignores it) |
| B — instructions | cut at the last whole line, append `… (truncated at 24000 bytes; read <first reference> for the rest)` | `LoadedSkill.truncated`, `instructions_bytes` |
| B — resource listing | drop resources until `total_skill_bytes` fits; each listed resource costs `bytes + rel.len()` | `LoadedSkill.omitted` |
| C — one resource | refuse the read | `TooLarge { what: "resource ..." }` |

`Listing cost = bytes + rel.len()` matters: 500 one-byte files with long names can exhaust
the budget without much content.

## Discovery cost

- One single-threaded walk per `Catalog::discover` call. No thread pool, no background
  index, no cache between calls.
- `max_depth` defaults to 3; `default_excludes` prunes 11 directory names before they are
  read.
- State files (`disabled.json`, `trust.json`) are read once per discover.
- The runtime builds a registry **per turn** and the skill tools build one **per tool
  call**, so a turn that calls `skill.list` and then `skill.load` walks the roots twice.

## Memory

- `Catalog` holds one `SkillSummary` per candidate — name, description, paths, trust,
  tags, categories. No body.
- A body is allocated only inside `Loader::load`, which the registry calls per
  `skill.load` and discards afterwards.
- `catalog_listing` allocates one string per turn.

## Scaling

The catalogue line per skill is `- {name}: {description} [{scope}]`. At 16 000 bytes and a
typical 120-byte line, roughly 130 skills fit in the prompt before truncation. Past that,
later names are silently absent from the listing — alphabetical by name, because
`Catalog::list()` iterates a `BTreeMap`.

If you have more skills than fit, the fix is shorter descriptions or fewer skills, not a
bigger budget: the byte cap is the only governor, and nothing else measures it.
