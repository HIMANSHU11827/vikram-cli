# Third-party notice — Roamies-derived routing code

Vikram includes a Rust port of the keyword job router and Lite-mode profile from
[Roamies](https://github.com/KenKaiii/Roamies) (`sidecar/route.mjs`, `sidecar/lite.mjs`) at
`crates/vikram-loop/src/roamies_route.rs`.

- Roamies is licensed under **AGPL-3.0** — see [`LICENSE-AGPL-3.0`](LICENSE-AGPL-3.0).
- Vikram's own source remains MIT/Apache-2.0 except that derived file (see
  [`LICENSE-MIT`](LICENSE-MIT) and [`LICENSE-APACHE`](LICENSE-APACHE)).
- The earlier copied Roamies WebKit companion UI has been removed from this tree; the companion
  desktop UI is now the original pure-Rust `crates/vikram-companion-ui` crate.
