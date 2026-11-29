# Runtime integration

> Verified against `101895d` on 2026-11-27.

How `vikram-runtime` uses `vikram-skills`. Nothing here executes skill content; the runtime
reads, injects and describes. Source: `crates/vikram-runtime/src/skills.rs`,
`crates/vikram-runtime/src/tools/skills.rs`, `crates/vikram-runtime/src/turn.rs`.

## The adapter (`crates/vikram-runtime/src/skills.rs`)

`SkillRegistry` wraps `Catalog` + `Loader`:

| Method | Behaviour |
| - | - |
| `scan(dir)` | one root, `Scope::User`, `Compat::Native` |
| `default_dir()`, `skills_dir()`, `default_skills_dir()` | `$VIKRAM_HOME/skills` |
| `from_default_dir()` | `scan(default_dir())` |
| `for_workspace(&Path)` | user roots + project roots, no builtins, no persona |
| `for_workspace_and_persona(ws, home, Option<(slug, kind)>)` | the above plus one persona root — what the turn loop uses |
| `list()`, `skills()` | metadata only; `instructions` is empty |
| `count()` | number of resolved names |
| `get(name)`, `find(name)`, `load(name)`, `get_skill(name)`, `load_skill(name)` | all the same: resolve the winner, load its body through `Loader::load` |
| `catalog_listing()` | `(String, bool)` — budgeted `- name: description [scope]` lines |
| `search(query)` | metadata-only, delegates to `Catalog::search` |
| `read_resource(name, rel)` | load then `Loader::read_resource`, `Result<String, String>` |

`Skill` fields: `name`, `description`, `instructions`, `path`, `loaded`, `enabled`, `scope`.
`path` is `dir/SKILL.md` even for a builtin, where that path does not exist.

There is no `merge()` and no `scan_dir()`; both were in the old scanner and are gone. The
public re-export is `vikram_runtime::{Skill, SkillRegistry}`.

Because `for_workspace` starts from `DiscoveryOptions::roots_only()`, `include_builtin` is
false. **Builtin skills never enter the runtime registry**, so they are absent from the
prompt catalogue and from the TUI overlay, and `skill.load skill-author` fails with
`skill not found: skill-author` even though `vikram skills list` shows it.

## Skill tools (`crates/vikram-runtime/src/tools/skills.rs`)

| Tool | Schema | Permission | Behaviour |
| - | - | - | - |
| `skill.list` | `{}` | Read / `skills` / None / `Trust::Model` | `name: description` per skill, or `no skills available` |
| `skill.load` | `{name}` | Read / the name | the body, clipped at `MAX_TOOL_OUTPUT`; `skill not found: <name>` with `ok: false` |
| `skill.search` | `{query}` | Read / `skills` | `name: description` matches, or `no matching skills` |
| `skill.read` | `{name, path}` | Read / the name | one resource, clipped; error text in `content` with `ok: false` |

All four are `ActionKind::Read`, `SideEffect::None`, `Trust::Model`. They build a **fresh**
registry per call — `SkillRegistry::for_workspace(&ctx.workspace_root)` — so every tool call
re-walks the disk and ignores any persona root the turn was assembled with. `ToolContext`
carries only `workspace_root`.

Management (install, delete, enable) is not exposed as a tool. The mandatory floor denies
writes outside the workspace, so it stays host-side in the CLI.

## Turn injection (`crates/vikram-runtime/src/turn.rs`)

In `assemble_context`, once per provider round:

1. `SkillRegistry::for_workspace_and_persona(workspace_root, vikram_home(), active_persona())`.
2. `RuntimeEvent::SkillsChanged { discovered, loaded }` is emitted.
3. `reg.catalog_listing()` → if non-empty, a `Message::text(Role::System, text, Trust::External)`
   labelled `"skill catalogue"` is pushed first.
4. The rest of the prefix follows: project instructions, memory snapshot, machine line,
   voice, contract, capability note.

Bodies are never loaded here. `Selector` is not called; there is no per-turn skill
selection. The catalogue is the entire automatic surface, and the model opts in with
`skill.load`.

## Events, metrics, snapshot

- `RuntimeEvent::SkillsChanged { discovered, loaded }` — `discovered` is the registry count,
  `loaded` counts entries whose frontmatter validated. Emitted from the turn loop and from
  the runtime's skill reload paths.
- The TUI handles the event in `App::on_event`; the skills overlay (`F8`) rebuilds its own
  registry with `SkillRegistry::for_workspace(workspace_root)`.

## What the runtime must never do

- Execute skill content. Scripts run only through the shell tool, under normal approval.
- Treat `vikram.permissions` as a grant.
- Load every body into context.
- Silently overwrite a skill directory (install moves the old one to trash and reports
  `replaced`, which is not silent).
