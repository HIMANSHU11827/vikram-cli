# Benchmarks

> Verified against `101895d` on 2026-11-27.

## What exists

One harness: `crates/vikram-skills/examples/bench.rs`, using `std::time::Instant` and no
dependencies. It creates 100 synthetic skills in a temp directory and times discovery and
catalogue listing.

```sh
cargo run --example bench -p vikram-skills
```

It prints timings to stdout. It asserts nothing, so it is a measurement, not a regression
gate.

## What does not exist

- No `crates/vikram-skills/benches/` directory.
- No `criterion` (or any other bench crate) in the workspace.
- No `[[bench]]` target in `Cargo.toml`, so `cargo bench -p vikram-skills` has nothing
  registered to run.

If a real benchmark suite is added, `criterion` is the obvious choice and the harness above
becomes its fixture builder.

## What to measure, and where the cost is

| Area | Why it can be slow | Bound |
| - | - | - |
| Discovery | one directory walk per root, per registry construction | `max_depth` 3, 11 excluded names |
| Frontmatter parse | hand-written line parser, no regex | file size |
| Resource walk | recursive, depth 4, excludes applied per entry | `max_resources` 32 listed |
| Catalogue listing | one `format!` per skill, stop at 16 000 bytes | `catalog_bytes` |
| Selector | O(skills × tokens); unused by the runtime | — |
| `hash_dir` | reads every file, FNV-1a | directory size |

The registry is reconstructed per turn and per skill-tool call, so discovery dominates any
session that uses skills at all. That is the number worth watching.

## Current numbers

None recorded. No timing has been captured on a defined machine, so any figure here would
be invented. Run the example above if you need one.
