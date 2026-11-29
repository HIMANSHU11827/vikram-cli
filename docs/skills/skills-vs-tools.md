# Skills vs tools

> Verified against `101895d` on 2026-11-27.

Two different kinds of thing, handled by different code.

| | Skill | Tool |
| - | - | - |
| What it is | Markdown instructions plus optional resources | A callable capability |
| How it reaches the model | A catalogue line in the system message; the body only via `skill.load` | Its own entry in the tool list |
| Who provides it | Anyone with a directory in a scanned root | The runtime (compiled in or registered) |
| Trust | `Trust::External`, level from the root | Per-tool `permission()` plus policy |
| Can it execute? | No — nothing in `vikram-skills` runs skill content | Yes — `Tool::run` |
| Can it grant permissions? | No | It declares its own permission request |

## Why the distinction matters

A skill that says "run `rm -rf /`" gives the model nothing. The model still needs the shell
tool, and the shell tool still goes through the policy engine. A skill changes what the
model *tries*; a tool decides what it *can*.

A tool with no skill backing is fully usable. Skills are optional context, not a capability
prerequisite.

## In VIKRAM

- `vikram-skills` parses, validates, copies and describes. It never executes.
- `vikram-runtime::tools` registers the four skill tools — `skill.list`, `skill.load`,
  `skill.search`, `skill.read` — alongside filesystem, shell and the rest.
- `crates/vikram-runtime/src/skills.rs` wraps `Catalog` + `Loader`, exposing a
  metadata-only list and on-demand body/resource reads.
- `turn.rs` prepends one `System` message with `Trust::External` containing the budgeted
  catalogue. Bodies are never loaded there.
- The skill tools build their own registry from `ctx.workspace_root`; home resolution goes
  through `vikram_skills::paths::home()` (`VIKRAM_HOME`, then `$HOME/.vikram`), not through
  `vikram_runtime::config`. The two agree in practice because both read `VIKRAM_HOME`.

## The non-negotiables that follow

1. Skill text always enters as `Trust::External`.
2. Declared permissions are requests, never grants.
3. Metadata first, body on demand.
4. No auto-execution of skill scripts.
5. No skill can widen its own trust by editing frontmatter.
