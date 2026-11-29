# `vikram-skills` — deviations from the API contract

> Verified against `101895d` on 2026-11-27.

Append-only log. Each entry names what the code does differently from
`docs/skills/skills-api-contract.md` and why. A wrong entry gets a correction below it
rather than being edited to look right.

Verification run for this pass: `cargo test -p vikram-skills` → 236 passed, 0 failed;
`cargo clippy -p vikram-skills --all-targets -- -D warnings` → clean.

---

## D1 — `DiscoveryOptions` gains fields beyond the contract

```rust
pub state_dir: Option<PathBuf>,
pub trust: Option<TrustPolicy>,
pub home: Option<PathBuf>,
pub persona: Option<PersonaSource>,
```

**Why.** Discovery reads `disabled.json` and the trust policy from a state directory, and
needs to scan a persona root first. Without overrides every test would read the real
`~/.vikram`.

**Effect.** `None` reproduces the default behaviour. Builders: `roots_only()`,
`with_root()`, `with_state_dir()`, `with_trust()`, `with_workspace()`, `with_home()`,
`with_persona()`.

## D2 — `Catalog` carries two private fields

```rust
pub(crate) policies: BTreeMap<SkillId, ActivationPolicy>,
pub(crate) disabled_names: BTreeSet<SkillId>,
```

**Why.** `SkillSummary` is fixed by the contract and cannot carry the activation policy,
but `Selector` must exclude `Manual` skills and know disabled names.

**Effect.** No public surface change; a caller cannot build a `Catalog` by literal.

## D3 — `History` owns its state directory, and `record` merges on disk

- `History::load(name)` uses `paths::state_dir()`.
- `History::load_in(dir, name)` keeps `dir`, so `record`, `snapshot` and `rollback` write
  there.
- `record(&self, manifest)` re-reads the log, appends, caps at 20, writes back. It does not
  append to `self.entries`.

**Why.** Keeps `Manager::at(tmp)` self-contained, and stops two writers overwriting each
other's entries with a stale vector.

**Effect.** `latest()` on the receiver does not see the manifest just recorded; reload to
observe your own write.

## D4 — `export` produces a directory archive, not a zip

**Why.** No archive dependency is allowed. A directory is inspectable and diffable.

**Shape.** `dest` is the skill directory itself, unless it already exists as a directory, in
which case it is `dest/<name>`. Files are copied with `default_excludes`, then `EXPORT.json`
is written: `{ name, version, content_hash, exported_ms, source }`. `import` skips
`EXPORT.json` and re-derives everything from `SKILL.md`. An existing target is
`AlreadyExists`; the write is staged and renamed.

## D5 — Additive helper surface

| Item | Purpose |
| - | - |
| `SkillId::new(&str)` | validate-and-construct |
| `Catalog::{len, is_empty, diagnostics_at, activation_policy}` | size, filtered diagnostics, policy lookup (`activation_policy` is `pub(crate)`) |
| `DiagnosticLevel::label` | render a level; `Diagnostic::new` is `pub(crate)` |
| `TrustPolicy::{load_in, save_in, permission_requests}` | scoped IO, plural conversion |
| `BundleIndex::{load_in, resolve_in}` | explicit dir and catalog |
| `History::{load_in, entries, snapshot, previous}` | explicit state dir, full list |
| `Loader::{report, catalog_listing}` | budget report, catalogue rendering |
| `Activation::{new, for_agent, in_scope, with_resources}`, `ActivationSet::{get, len, is_empty, clear}`, `SelectionInput::new`, `ActivationSource::label` | builders |
| `Manager::{create_from, set_metadata, validate}` | mutation helpers |
| `lint`, `lint_parts`, `SkillLint`, `LintIssue` | budget lint; used by `Manager::validate` and `vikram-runtime::learning` |

`frontmatter::parse_at`, `render_document` and `parse_document` are `pub(crate)`.

## D6 — Selector scoring: exact name is exclusive; `project` and `agent_role` score

Exact name is 10 total, not 10 + 3 per token. `project` and `agent_role` contribute +2 each
and name themselves in `reason`. Everything else follows the contract: description token 1,
tag/category 2, pinned +100, `Manual` excluded unless pinned, `Untrusted` excluded, invalid
and disabled skipped.

## D7 — Git install pins a ref with `--branch`, not an arbitrary SHA

```text
git clone --depth 1 --branch <rev> <url> <staging>
```

with `GIT_TERMINAL_PROMPT=0`. `--branch` accepts branches and tags, so a raw commit SHA
fails with git's own message as `SkillError::Install`. Network is refused before any command
runs unless `Installer::allow_network` is true.

## D8 — `Manager::enable`/`disable` do not require the skill to exist

`disabled.json` is a preference list, not a mirror of the catalog. Disabling an absent name
succeeds at the `Manager` level.

**Correction (2026-11-27).** The **CLI** does require existence: `vikram skills enable|disable`
calls `find(&catalog, name)?` before touching `disabled.json`, precisely so a typo cannot
write a junk entry that disables a future skill. `delete` and `edit` also require a source
(`NotFound { sources: 1 }`). So: the library method is permissive, the command is strict.

## D9 — `Manager` state lives at `<root>/.vikram`

`Manager::state_dir()` is `self.root.join(".vikram")`, not `paths::state_dir()`. For the
default root they are the same path (`$VIKRAM_HOME/skills/.vikram`), and `Manager::at(tmp)` is
self-contained.

## D10 — Builtin skills have a virtual directory

Compiled in with `include_str!`, exposed under `<builtin>/<name>`. `SkillSummary::dir` for a
builtin does not exist on disk. Load builtin content through `Loader::load`, never
`fs::read(dir)`.

**Consequence not stated at the time.** `SkillRegistry::for_workspace` starts from
`DiscoveryOptions::roots_only()`, which sets `include_builtin: false`. The runtime therefore
never sees builtins: they are absent from the prompt catalogue, and `skill.load skill-author`
returns `skill not found`. Only the CLI (which uses `DiscoveryOptions::default()`) lists
them.

## D11 — Stage B budget accounting counts `bytes + rel.len()`

`listing_cost` charges each listed resource its size plus the length of its relative path,
because the listing line contains both. Charging size alone lets many tiny files overshoot
`total_skill_bytes`.

## D12 — `SkillError` derives more than the contract shows

`#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]`. `Clone` and equality are
additive; `Display` comes from `thiserror`.

## D13 — (superseded) the trust file is `trust-policy.json`

D13 previously claimed the implementation reads and writes `<state_dir>/trust-policy.json`.

**Correction (2026-11-27).** That is wrong. `trust.rs` defines
`const TRUST_FILE: &str = "trust.json"`, and both `load_in` and `save_in` join that. The full
path is `$VIKRAM_HOME/skills/.vikram/trust.json`. D13 introduced the error it claimed to fix;
D1's original `trust.json` was correct. Every doc that says `trust-policy.json` has been
corrected.

---

## D14 — `requires` is not a dependency resolver

`VikramExtension::requires` stores `name` / `name@>=1.2` strings and `required_names()`
strips the version. **Nothing resolves them.** The only producer of
`SkillError::MissingDependency` is `BundleIndex::resolve_in`. `CircularDependency` is never
constructed. A skill that requires another skill loads fine when that skill is absent.

**Why not fixed.** Dependency resolution needs a global ordering across catalogs and a
policy decision about transitive activation. Neither exists, and pretending the field is
enforced is worse than documenting it as advisory.

## D15 — `Selector` and `ActivationSet` are unwired

Both are public, tested and re-exported; nothing outside `activation.rs` constructs them.
The turn loop injects `catalog_listing()` and stops. Consequences:

- no per-turn selection, so the scoring table has no runtime effect;
- `ActivationPolicy::Manual` does not block `skill.load`;
- `enabled: false` does not remove a skill from the catalogue listing, because
  `SkillRegistry::list()` ignores it;
- `TrustLevel::Untrusted` is likewise not filtered from the listing.

**Why recorded.** The docs described an activation system that does not run. Either wire it
or describe the catalogue-plus-explicit-load model; the docs now do the latter.

## D16 — `provenance.json` is a path helper with no writer

`paths::provenance_path()` returns `<state_dir>/provenance.json`. No code writes or reads it.
Install provenance lives in `history/<name>/history.json` (`source`, `rev`, `content_hash`).
`Manager::import` writes no provenance at all.

## D17 — Compat does not select a parser

The contract's R3 said compat never changes trust; the code says the opposite, in one
direction: a non-native compat can only lower a level (`UserTrusted` → `Community`). The
contract's R5 (`<home>/skills/imported` root) was never implemented. The contract's R8
(warnings for non-scalar `metadata` values, unknown `vikram:` keys, tag union) was never
implemented either: those cases are silent.

## D18 — Install replaces; it does not refuse to overwrite

The contract says "existing skills are never overwritten without `AlreadyExists`".
`Installer::place` moves an existing target to `<state>/trash/replaced-*` and installs over
it, reporting `replaced: true`. `Manager::create`, `import`, `duplicate` and `export` do
refuse. The docs now distinguish the two paths.
