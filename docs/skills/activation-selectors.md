# Activation selectors

> Verified against `101895d` on 2026-11-27.

`Selector` is a deterministic, stateless scorer over a `Catalog`. No model, no embeddings.
Source: `crates/vikram-skills/src/activation.rs`.

**It is a library, not a live behaviour.** `Selector::select` has no caller outside its own
tests: the runtime turn loop injects the catalogue and lets the model call `skill.load`. Read
this page as the reference for that API, not as a description of how a turn loads skills.

## Signature

```rust
pub struct Selector { pub min_score: f32 }        // default 1.0
impl Selector {
    pub fn new(min_score: f32) -> Selector;
    pub fn select(&self, catalog: &Catalog, input: &SelectionInput<'_>) -> Vec<Selection>;
}
```

## Filters, before any scoring

A skill is skipped when:

- its name is in `input.exclude`;
- `!summary.enabled` or `!summary.valid`;
- `summary.trust == TrustLevel::Untrusted`;
- `catalog.activation_policy(name) == Manual` and it is not pinned.

## Scoring

| Signal | Score |
| - | - |
| Whole skill name appears as a substring of the lowercased task | +10, and no name-token scoring |
| Otherwise, per name token present in the task | +3 each |
| Per description token present in the task, excluding name tokens | +1 each |
| Tag or category label appearing in the task | +2 each |
| Skill dir under `input.project` (canonicalized prefix) | +2 |
| Tag/category equal to `agent_role`, or role is a name token | +2 |
| `input.pinned` contains the skill | +100 |

Tokens are lowercase alphanumeric runs of at least two characters, deduplicated in
first-seen order. Matching for names, tags and categories is substring on the lowercased
strings, so `test` matches `testing`.

## Output

Sorted by score descending, then by name. Below `min_score` is dropped. Truncated to
`limit` (default 3; `0` means default 3). Each `Selection` has `name`, `score` and `reason`
— a comma-separated list of the signals that fired (`name`, `name-token:review`,
`description:migration`, `tag:security`, `project`, `role:reviewer`, `pinned`), or `listed`
if none did.

## `SelectionInput`

```rust
SelectionInput {
    task: "review this migration",
    project: Some("/ws"),
    agent_role: Some("reviewer"),
    pinned: vec![],
    exclude: vec![],
    limit: 3,
}
```

`SelectionInput::new(task)` fills the rest with defaults. `task` is borrowed and must
outlive the returned vector.

## Where `ActivationPolicy` actually bites

`Auto` and `Suggested` behave identically (`is_automatic()` is true for both). `Manual` is
the only value with an effect, and only inside `select`. The runtime ignores all three, so a
`manual` skill is still returned by `skill.load`.

## `Activation` and `ActivationSet`

`Activation` records `name`, `source` (`Explicit`, `Automatic`, `Bundle(String)`,
`Role(String)`, `Pinned`), `reason`, `at_ms`, `agent`, `scope`, `loaded_resources`, with
builders `new`, `for_agent`, `in_scope`, `with_resources`.

`ActivationSet` is `{ active: Vec<Activation> }` plus `activate` (false when already
present), `deactivate`, `contains`, `names`, `get`, `len`, `is_empty`, `clear`. Nothing
constructs one outside tests; there is no per-turn set to clear.

## Tuning, if you wire it up

- `min_score` 1.0 is the default and means one description token is enough. Raise it to 3+
  to require a name signal.
- `limit` 0 is not "no limit" — it is the default of 3.
- The catalogue budget (`catalog_bytes`, 16 000) is separate: `select` scores the whole
  catalog regardless of what the prompt listing could hold.
