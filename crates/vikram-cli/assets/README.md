# Vendored browser assets

`vikram web` embeds these files in the binary (`include_bytes!`), so the server
works offline and never pulls code from a CDN at runtime.

| File | Package | Version | License | SHA-256 |
| --- | --- | --- | --- | --- |
| `xterm.js` | `@xterm/xterm` | 6.0.0 | MIT | `14903579ff54664cd72f8e8699e6961a6272c21863ec1c3b118cdc8af5d4a972` |
| `xterm.css` | `@xterm/xterm` | 6.0.0 | MIT | `854a7c0fb70e8b1a083c16797ab827299fb18744f5ad34f227b48337e33293c6` |
| `addon-fit.js` | `@xterm/addon-fit` | 0.11.0 | MIT | `ba3ea256ce0620a0992a197d6c9baea64823fc93d8da07a9e366ca9943c18527` |

Source URLs:

- `https://unpkg.com/@xterm/xterm@6.0.0/lib/xterm.js`
- `https://unpkg.com/@xterm/xterm@6.0.0/css/xterm.css`
- `https://unpkg.com/@xterm/addon-fit@0.11.0/lib/addon-fit.js`

`xterm-LICENSE` is the upstream MIT license text. `index.html` and `app.js` are
ours and are covered by the repository license.

Upgrading: replace the files, update the table, run `cargo test -p vikram-cli web`,
and check that a browser still renders the TUI and sends resize events.
