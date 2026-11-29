# Bundles

> Verified against `101895d` on 2026-11-27.

A **bundle** is a named list of skills that belong together. It is a file, never a copy:
it names members and resolves them against the current catalog, so it cannot drift out of
sync. Source: `crates/vikram-skills/src/bundle.rs`.

## Where bundles live

- Directory: `<home>/bundles/` — `paths::bundles_dir()`, i.e. `~/.vikram/bundles/`
  (not under `skills/`).
- One file per bundle: `.yaml`, `.yml` or `.json`. Extension matching is case-insensitive;
  the JSON parser is chosen by extension.
- `BundleIndex::load()` reads the real home. `load_in(dir)` reads an explicit directory. A
  missing directory is an empty index, not an error.

## Shape

```yaml
name: starter
description: A minimal starter set
skills: [skill-a, skill-b]
optional: [skill-c]
```

| Key | Required | Default | Notes |
| - | - | - | - |
| `name` | no | the file stem | duplicate names keep the first file and record a `Warning` |
| `description` | no | `""` | display only |
| `skills` | **yes** | — | must resolve to at least one valid name; empty is `InvalidBundle` |
| `optional` | no | `[]` | added only when the catalog has them |

JSON accepts `skills` as an array or a single string; `optional` must be an array.

Each member must be a valid skill name, so a typo like `data..clean` is `InvalidBundle`,
not a missing member. Duplicate members collapse.

## Resolution

- `BundleIndex::resolve(name)` resolves against `Catalog::discover(&DiscoveryOptions::default())`.
- `resolve_in(name, &catalog)` takes an explicit catalog — use this when you already have one,
  because the default scans the real home.
- A required member missing from the catalog is `MissingDependency { owner, name }`; a
  disabled required member is `Disabled`. Either way the bundle fails as a whole — no
  partial set.
- Optional members are appended when present and enabled, deduplicated.

## CLI

```sh
vikram skills bundles                # name, skill count, optional count, description
vikram skills bundle show starter    # members with paths or MISSING, optional members with
                                     # installed/not installed, and a resolve summary
```

`bundle show` exits 1 if any required member is missing.

## What a bundle is not

- Not an install unit: there is no `install bundle`. Install each member with
  `vikram skills install`.
- Not a permission source: it cannot grant tools or raise trust.
- Not executable: it groups names and nothing else.
