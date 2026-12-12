# wavo (vendored)

Upstream: https://github.com/vladkens/wavo
Tag: v0.9.0 (commit a6b48a110fad6ec8c76d78e9760b276ed747184b)
License: MIT

Vendored so the ASR engine can be modified in-tree (streaming, quantization, latency).
`crates/vikram-voice/Cargo.toml` depends on this path, not on crates.io.
Update by replacing the tree with a newer tag and re-running the voice tests.
Upgraded from v0.6.0 to v0.9.0 wholesale: the v0.6.0 local K-quant mods were
dropped (upstream 0.9.0 publishes only the pinned Q8_0 file per model).
