# Sample Vikram plugin (`vikram-plugin-sample`)

A Rust-to-Wasm plugin for Vikram's plugin ABI v2. It registers:

- tool `plugin.sample.echo` (read-only, idempotent)
- skill `sample-skill`
- command `sample`
- config key `plugin.sample.greeting`
- event hook `pre_tool`

## Build

The guest target is `wasm32-unknown-unknown` and must be installed:

```sh
rustup target add wasm32-unknown-unknown
cargo build --manifest-path plugins/vikram-plugin-sample/Cargo.toml \
  --target wasm32-unknown-unknown --release
```

The artifact is
`plugins/vikram-plugin-sample/target/wasm32-unknown-unknown/release/vikram_plugin_sample.wasm`.

## Sign and install

`vikram plugins sign` computes the SHA-256, signs the canonical manifest bytes
with Ed25519, writes `manifest.json` + `plugin.wasm` into
`<workspace>/.vikram/plugins/sample/`, and pins the public key to
`$VIKRAM_HOME/plugin-keys/sample.hex`.

```sh
cargo run -p vikram-os -- plugins sign sample \
  --wasm plugins/vikram-plugin-sample/target/wasm32-unknown-unknown/release/vikram_plugin_sample.wasm \
  --capabilities tools,skills,commands,config,events
```

For a home-installed plugin (key co-located in the plugin directory), add
`--global`.

## Verify and reload

```sh
cargo run -p vikram-os -- plugins list
cargo run -p vikram-os -- plugins verify sample
cargo run -p vikram-os -- plugins reload
```

`plugins reload` swaps the live catalog without restarting the process. A
plugin that fails verification keeps its previously loaded version.

The sample plugin builds for the host as an `rlib` as well, so
`cargo test --manifest-path plugins/vikram-plugin-sample/Cargo.toml` runs its
unit tests even when the wasm target is not installed.
