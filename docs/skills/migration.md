# Migration — from the old `skills.rs` scanner to `vikram-skills`

> Verified against `101895d` on 2026-11-27.

What changed for callers, and what still compiles unchanged.

## What the old scanner was

`crates/vikram-runtime/src/skills.rs` used to be a ~230-line read-only directory scan:
`Skill { name, description, instructions, path, loaded }`, description taken from the first
line of the file, full body read eagerly, `SkillRegistry::scan(&Path)` and a `merge` that
dropped duplicates. That code is gone; the module is now an adapter over `Catalog` +
`Loader`.

## What the adapter looks like now

`Skill` gained two fields:

```rust
pub struct Skill {
    pub name: String,
    pub description: String,
    pub instructions: String,   // empty unless loaded on demand
    pub path: PathBuf,
    pub loaded: bool,           // frontmatter validated
    pub enabled: bool,          // not in disabled.json
    pub scope: String,          // Debug of Scope, lowercased
}
```

`SkillRegistry` methods that exist:

| Method | Notes |
| - | - |
| `scan(&Path)` | one root, `Scope::User`, `Compat::Native` |
| `default_dir()`, `skills_dir()`, `default_skills_dir()` | `$VIKRAM_HOME/skills` |
| `from_default_dir()` | scan of the default dir |
| `for_workspace(&Path)` | user roots + project roots; **no builtins** |
| `for_workspace_and_persona(&Path, &Path, Option<(&str, PersonaKind)>)` | adds one persona root |
| `list()`, `skills()` | metadata only |
| `count()` | resolved name count |
| `get`, `find`, `load`, `get_skill`, `load_skill` | all identical: resolve and load the body |
| `catalog_listing()` | budgeted `- name: description [scope]` |
| `search(&str)` | metadata-only |
| `read_resource(name, rel)` | `Result<String, String>` |

**Removed:** `scan_dir`, `merge`. Anything calling either must switch to
`for_workspace` (which does the merge by precedence, not by first-wins drop) or to
`DiscoveryOptions` directly with multiple roots.

## What callers must know

1. **Skill text is `Trust::External`.** The catalogue message and `skill.load` output are
   both external. Code that reads instructions and re-injects them must keep that.
2. **`skill.list` is metadata only.** `instructions` is empty; a caller that assumed the
   body was there must call `load(name)`.
3. **Precedence is by scope, not scan order.** A user skill now beats a project skill of the
   same name; the old `merge` was first-wins, which happened to give user priority too, but
   for a different reason and only for the roots it knew.
4. **Builtins are not in the runtime registry.** `for_workspace` sets
   `include_builtin: false` through `roots_only()`. The CLI includes them.
5. **There are no install/edit/delete tools.** The mandatory floor denies writes outside the
   workspace, so management is CLI-side.
6. **`ToolContext` carries only `workspace_root`.** Skill tools rebuild the registry per
   call; home resolution goes through `vikram_skills::paths::home()`.

## Migration checklist

- [ ] Replace `scan_dir` with `scan`.
- [ ] Replace `merge(other)` with two `with_root` entries and one `Catalog::discover`.
- [ ] Stop reading `Skill.instructions` from `list()`; call `load(name)`.
- [ ] Keep `Trust::External` on anything derived from a skill body.
- [ ] Do not expect builtins from `for_workspace`; load them by name only if you also scan
      `<builtin>` (you cannot — there is no such directory).
- [ ] Isolate tests with `DiscoveryOptions::with_state_dir` / `Manager::at`.
