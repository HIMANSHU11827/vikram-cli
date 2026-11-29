# Bundle authoring

> Verified against `101895d` on 2026-11-27.

How to write one and check it. The reference for the format is `bundles.md`.

## 1. Pick a name and a file name

The bundle name defaults to the file stem, so `starter.yaml` is bundle `starter` unless the
file says otherwise. If two files declare the same name, the first in sorted file order wins
and a `Warning` is recorded.

## 2. Write the file

`~/.vikram/bundles/starter.yaml`:

```yaml
name: starter
description: Core skills for new projects
skills:
  - code-review
  - git-workflow
  - testing
optional:
  - docker-basics
```

- `skills` is required and must be non-empty. An empty list is `InvalidBundle` —
  `skills must list at least one skill`.
- Every entry is a skill **name**, not a path. It must pass the skill-name rules
  (lowercase, digits, `-`, no `--`, 64 bytes), otherwise the bundle itself is invalid.
- `optional` entries are used when the catalog has them and are silently skipped when it
  does not.

## 3. Check it

```sh
vikram skills bundles
vikram skills bundle show starter
```

`bundle show` prints each required member's resolved directory or `MISSING`, marks optional
members `installed` / `not installed`, and ends with `resolved: N required member(s)`. It
exits 1 when a required member is missing.

## 4. Install the members

There is no bundle install. Install each skill:

```sh
vikram skills install ./code-review --yes
vikram skills install ./git-workflow --yes
```

An installed member is picked up by `bundle show` immediately; there is no index to refresh.

## JSON form

```json
{
  "name": "starter",
  "description": "Core skills for new projects",
  "skills": ["code-review", "git-workflow"],
  "optional": ["docker-basics"]
}
```

`skills` may also be a single string (`"skills": "code-review"`); `optional` must be an
array.

## Mistakes that fail the whole file

| Mistake | Error |
| - | - |
| No `skills` key | `missing skills` |
| `skills: []` | ``skills must list at least one skill`` |
| A member with an invalid name | ``skills contains `X`, which is not a valid skill name`` |
| An empty file | `the file is empty` |
| Top-level list instead of a map | `a bundle must be a mapping with a skills list` |
| Malformed JSON | the serde error message, as `InvalidBundle` |

A broken bundle does not stop the others: `BundleIndex::load` records a diagnostic per file
and keeps the valid ones.
