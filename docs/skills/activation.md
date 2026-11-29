# Skill activation

> Verified against `101895d` on 2026-11-27.

What the runtime actually does today, and what exists in the crate but is not wired in.
Source: `crates/vikram-runtime/src/turn.rs` (`assemble_context`),
`crates/vikram-runtime/src/tools/skills.rs`, `crates/vikram-skills/src/activation.rs`.

## The activation story, as implemented

1. At the start of every turn, `assemble_context` builds a fresh
   `SkillRegistry::for_workspace_and_persona(workspace_root, vikram_home, persona)`.
2. `SkillRegistry::catalog_listing()` renders one line per resolved skill —
   `- {name}: {description} [{scope}]` — capped at `Budget::catalog_bytes` (16 000).
3. If the listing is non-empty it is pushed as the **first** message of the request:
   `Message::text(Role::System, catalog_text, Trust::External)`, labelled
   `"skill catalogue"` in the inspector.
4. That is the whole of automatic activation. No body is read, no score is computed, no
   skill is selected.
5. The model reads a body by calling `skill.load {"name": "..."}`. The instructions come
   back as tool output (clipped at `MAX_TOOL_OUTPUT = 20 000` bytes), as `Trust::External`
   content because every tool output is.
6. Resources come from `skill.read {"name": "...", "path": "references/x.md"}`.

There is no sigil, no `$name` syntax, no `UserInput::Skill` type, no
`<skills_instructions>` wrapper, no `developer`-role message and no
`policy.allow_implicit_invocation`. None of those exist in this repository; do not write
a skill or a config that depends on them.

Catalogue text is a plain Markdown bullet list. The model decides whether to call
`skill.load`; the catalogue itself contains no instruction to do so.

## What the crate provides but the runtime does not call

`Selector`, `Selection`, `SelectionInput` and `ActivationSet` are implemented, tested and
re-exported from `vikram_skills`, and **nothing outside `activation.rs` constructs them**.
A `grep` for `Selector` across `crates/` finds only the re-export; the turn loop, the CLI
and the TUI never call `select()`.

So the scoring table below describes a library, not a live behaviour. It matters for two
reasons: it is the only definition of what `activation` and tags are for, and it is where
`manual` is honoured. If you are reading this to predict what the agent will load, the
answer is "whatever it asks for by name".

## `Selector` scoring (library)

`Selector::select(&catalog, &SelectionInput) -> Vec<Selection>`:

| Signal | Score | Notes |
| - | - | - |
| Whole skill name appears in the task (case-insensitive substring) | +10 | exclusive: name-token scoring is skipped |
| Otherwise, per name token present in the task | +3 each | tokens are lowercase alphanumeric runs of 2+ chars |
| Per description token present in the task, not already a name token | +1 each | |
| Tag or category appearing in the task | +2 each | substring match on the lowercased label |
| `SelectionInput::project` contains the skill dir | +2 | canonicalized prefix |
| `agent_role` equals a tag/category or a name token | +2 | |
| `pinned` names the skill | +100 | also bypasses the `manual` exclusion |

Filters before scoring: `exclude` list, `!enabled`, `!valid`, `TrustLevel::Untrusted`, and
`ActivationPolicy::Manual` unless pinned. Results below `min_score` (default 1.0) are
dropped, sorted by score descending then name, truncated to `limit` (default 3; `0` means
default). `reason` is a comma-separated list such as `name, description:migration`,
or `listed` if nothing matched.

`ActivationPolicy::Suggested` and `Auto` are treated identically by `is_automatic()`; the
three-way distinction is parsed and stored but never branches differently.

## `Activation` / `ActivationSet` (library)

`Activation` records `name`, `source` (`Explicit`, `Automatic`, `Bundle(name)`,
`Role(role)`, `Pinned`), `reason`, `at_ms`, `agent`, `scope`, `loaded_resources`.
Builders: `Activation::new`, `.for_agent`, `.in_scope`, `.with_resources`.

`ActivationSet` is a `Vec<Activation>` with `activate` (returns `false` when already
present), `deactivate`, `contains`, `names`, `get`, `len`, `is_empty`, `clear`. Nothing
calls `clear()` at turn end because nothing builds a set in the first place.

## Budgets

`crates/vikram-skills/src/loader.rs`, `Budget::default()`:

| Field | Default | Meaning |
| - | - | - |
| `catalog_bytes` | 16 000 | cap on the whole catalogue listing string |
| `instruction_bytes` | 24 000 | cap on one skill body |
| `total_skill_bytes` | 48 000 | body plus listed resources for one skill |
| `resource_bytes` | 12 000 | cap on one resource read |
| `max_resources` | 32 | resources listed for one skill |

The catalogue degrades by truncation at a line boundary, appending
`… (catalog truncated at 16000 bytes)`; it does not shrink per-description text and it
does not emit an "N skills omitted" marker. The body marker is
`… (truncated at 24000 bytes; read references/<file> for the rest)`.

## Enabling and disabling

`vikram skills disable <name>` writes the name to `disabled.json`. A disabled skill stays
in the catalog with `enabled: false` and shows as `no` in the CLI's `ENABLED` column.

That flag is read in exactly two places: `Selector` skips disabled skills, and the CLI
prints it. `SkillRegistry::list()` — and therefore the prompt catalogue and the TUI
overlay — does **not** filter on `enabled`, and `skill.load` resolves by name without
checking it. Disabling a skill today changes its label, not its availability. Delete it
(or move it out of a scanned root) if you need it gone.
