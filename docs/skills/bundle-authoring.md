# Bundle Authoring

A bundle is a named group of skills that are installed and activated together. A bundle is one file in the
bundles directory (see `paths::bundles_dir()`), with a `.yaml`, `.yml` or `.json` extension.

## Bundle file format

```yaml
name: starter
description: Core skills for new projects
skills: [code-review, git-workflow, testing]
optional: [docker-basics]
```

| Field | Required | Type | Description |
| - | - | - | - |
| `name` | Yes | string | Unique bundle identifier (defaults from the file name if absent) |
| `description` | No | string | Human-readable summary |
| `skills` | Yes | array of strings | Skill names that must resolve, and must be non-empty |
| `optional` | No | array of strings | Skill names included only when the catalog has them |

The same shape works as JSON (`starter.json`): `skills` and `optional` are arrays.

## Resolution

`BundleIndex::resolve(name) -> Result<Vec<SkillId>>` resolves the bundle against the default catalog;
`resolve_in(name, &Catalog)` takes an explicit one. A required member that is missing from the catalog is a
`SkillError::MissingDependency` — the bundle does not resolve into a partial set. Optional members are added only
when present.

## CLI usage

```bash
vikram skills bundles              # list all bundles
vikram skills bundle show starter  # show members, mark missing ones
```

## Installing a bundle

There is no single "install bundle" command; a bundle is a declaration and each member is installed on its own:

```bash
vikram skills install <source> --yes   # for each member
```

## Bundle directory

Bundles live in `<home>/bundles/` (see `paths::bundles_dir()`), one file per bundle: `<home>/bundles/starter.yaml`.
A duplicate bundle name keeps the first definition and records a `Warning`.

## Validation

`BundleIndex::load()` reads every `.yaml`/`.yml`/`.json` file in the bundles directory. A malformed file produces a
diagnostic but does not prevent other bundles from loading.
