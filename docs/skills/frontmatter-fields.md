# Frontmatter fields — field-by-field notes

> Verified against `101895d` on 2026-11-27.

The schema, the YAML subset and the full error catalogue live in
`frontmatter-reference.md`. This page is the short version: one section per field, with
the traps.

## `name`

- Type: string. Optional.
- Identity is the **directory name**; `name` must equal it or you get
  ``name `x` does not match its directory `y` `` as a `Warning`.
- Validation: at most 64 **bytes**; lowercase ASCII `a-z`, digits, `-`; must start with a
  letter or digit; no trailing `-`; no `--`. Anything else is `InvalidName`.
- Absent: the directory name is used, with a warning. If the directory name is itself
  invalid, loading fails.
- Present but not a string: ignored with a warning, directory name used.

## `description`

- Type: string. **Required.** A YAML list is flattened with single spaces.
- Empty or whitespace-only → `MissingField { field: "description" }`.
- Over 1024 bytes → `TooLarge`.
- Over 400 bytes → warning only; the skill still loads.
- This is the string the catalogue shows the model. It is the whole routing surface for
  `skill.search` and for `Selector`, if you ever call the selector.

## `license`

- Type: string, optional, trimmed. No validation, no length cap, nothing reads it but
  `vikram skills show`.

## `compatibility`

- Type: string, optional, trimmed. No validation, no length cap.
- It does **not** affect trust. `Compat` (the discovery layout) does; `compatibility` (this
  field) does not. They share a word and nothing else.

## `allowed-tools` / `allowed_tools`

- Type: list of strings, or a scalar (one element). Both key spellings are accepted; the
  hyphenated form is emitted.
- Stored in `SkillMetadata.allowed_tools` and read by nothing. Not a sandbox, not a grant,
  not a warning. Tool access is decided by the policy engine.

## `metadata`

- Type: map. Nested maps flatten to dotted keys (`vikram.tags`); values stringify and join
  with `, `. Stored as `Vec<(String, String)>` in source order.
- A few dotted keys are read as fallbacks for the `vikram:` block; see `metadata.md`.
- Setting both `vikram.tags` and `metadata.tags` is a per-field override, not a union: the
  `vikram:` value wins.

## `vikram`

- Type: map. All twelve subkeys are optional; see `metadata.md`.
- `activation: manual` only affects `Selector`, which the runtime does not call — it does
  not stop `skill.load`.
- `permissions` are requests on paper; nothing converts them automatically.
- `requires` is not a dependency system. Only bundles produce `MissingDependency`.

## Anything else

Kept as `(key, Yaml)` in `SkillMetadata.unknown`, printed by `vikram skills show` under
`unknown keys:`, and re-emitted by any edit. Never rejected, never read.
