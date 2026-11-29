# Plugins

> **Implemented** — `crates/vikram-runtime/src/plugins/` (11 modules) plus `vikram plugins` in the CLI; install, integrity, permissions, hooks, WASM and transforms all have code and tests behind them.
> Verified against `101895d` on 2026-11-27.

Plugin manifests, lifecycle, dependencies and integrity checks. Loaded at boot from the
default directory (`PluginRegistry::from_default_dir()` in `runtime.rs`; workspace plugins are
discovered but marked not-installed and cannot be executed).

## What a manifest can and cannot change

- **Can:** declare hooks (`components.hooks`), stage handlers (`components.stages`), WASM entries
  (`components.wasm`), tools (top-level `tools`), declarative `hook_rules`, `transforms`, and ask for
  permissions.
- **Cannot:** grant itself a permission (the policy decides), register a provider/channel/service/UI
  through `components` (those keys parse and are ignored — see `modular-platform.md`), or run at all
  without `process` or `network`.

## Features

- Manifest-based plugin definitions (`plugin.json`).
- Dependency resolution and version checks.
- Integrity checks (a recorded hash that must match).
- Permission declarations, evaluated by policy — never granted by the manifest.
- `wasm` execution (`plugins/wasm.rs`) or tool calls into the host (`plugins/exec.rs`).
- Audit trail of install/enable/disable and integrity advice (`plugins/audit.rs`).
- File transforms applied, inspected and rolled back with `vikram transforms`.

## Files

- `crates/vikram-runtime/src/plugins/` (`manifest.rs`, `registry.rs`, `permission.rs`,
  `install.rs`, `wasm.rs`, `exec.rs`, `audit.rs`, `integrity.rs`, `version.rs`, `util.rs`)
- `crates/vikram-runtime/src/hooks.rs` — hook engine; see [hooks.md](hooks.md)
- `crates/vikram-cli/src/plugins.rs` — `vikram plugins list|show|validate|doctor|install|uninstall|enable|disable|update|rollback|permissions|run|registry`

## Tests

Plugin tests in `vikram-runtime` (`plugins/tests.rs`).
