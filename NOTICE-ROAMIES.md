# Third-party notice — Roamies UI in Vikram Companion

Vikram's desktop companion overlay (`crates/vikram-overlay/ui`) includes UI code and assets
copied directly from [Roamies](https://github.com/KenKaiii/Roamies) at commit
`ce779ad68899a3ce0b17afbecf060a8f7885177e`.

- Roamies is licensed under **AGPL-3.0** — see [`LICENSE-AGPL-3.0`](LICENSE-AGPL-3.0) and
  [`crates/vikram-overlay/ui/NOTICE.md`](crates/vikram-overlay/ui/NOTICE.md).
- Vikram's own source remains MIT/Apache-2.0 (see [`LICENSE-MIT`](LICENSE-MIT) and
  [`LICENSE-APACHE`](LICENSE-APACHE)).
- Any binary or combined distribution that ships these copied files must comply with
  AGPL-3.0: include the license text and notices, and make the corresponding source
  available. The companion overlay's UI lives under `crates/vikram-overlay/ui` and is
  loaded at runtime from that source tree.

Copied paths: `ui/index.html` (from `showcase/desktop.html`, with local bridge script tags
added), `ui/roamies/*`, `ui/onboarding/*`, `ui/panel/*`.
