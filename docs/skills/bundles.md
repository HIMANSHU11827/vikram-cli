# Bundles

A **bundle** is a named group of skills that are meant to be installed and enabled together. A bundle
is a file, never a copy: it lists members by name and resolves them against the current catalog, so
it cannot drift out of sync with the skills it names.

## Where bundles live

- Directory: `<VIKRAM_HOME>/bundles/` (`paths::bundles_dir()`), i.e. `~/.vikram/bundles/`.
- One file per bundle, with a `.yaml`, `.yml` or `.json` extension.
- `BundleIndex::load()` reads the real home; `BundleIndex::load_in(dir)` reads a custom one. A
  missing directory is an empty index, not an error — bundles are optional.

## Bundle shape

```yaml
name: starter
description: A minimal starter set
skills: [skill-a, skill-b]
optional: [skill-c]
```

`skills:` is required and must be non-empty; an empty bundle is treated as a broken file. `optional:`
members are included by `resolve` only when the catalog has them. A duplicate bundle name keeps the
first definition and records a `Warning`.

## Resolution semantics

- `BundleIndex::resolve(name)` returns `Vec<SkillId>` for a bundle against the default catalog;
  `resolve_in(name, &Catalog)` takes an explicit one.
- A required member missing from the catalog is a `SkillError::MissingDependency` — the bundle does
  not resolve into a partial set.
- A bundle is **not** auto-installed. It is a declaration; `install`/`enable` are still per-skill.
- There is no implicit dependency resolution beyond membership.

## CLI

- `vikram skills bundles` — list all bundles with member counts.
- `vikram skills bundle show <name>` — list members with `installed`/`not installed` and a
  `resolved: N required member(s)` summary.

## Non-negotiables

- Bundles never execute skill content. They only group names.
- A bundle cannot grant permissions or raise trust. Trust is per-skill, per-root.
