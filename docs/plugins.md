# Plugins

Plugin manifests, lifecycle, dependencies and integrity checks. Loaded at boot from the
default directory.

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
