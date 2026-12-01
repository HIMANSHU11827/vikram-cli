#!/usr/bin/env bash
# gateway-fidelity.sh — regenerate the per-adapter fidelity table in docs/gateway-platforms.md.
#
# What it does
#   Scans crates/vikram-gateway/src/platforms/*.rs for `impl PlatformAdapter for` blocks and
#   reports which trait verbs each adapter overrides: send_media, send_card, add/remove_reaction,
#   send_poll, send_draft. Anything not overridden inherits the trait default in
#   crates/vikram-gateway/src/platform.rs, which refuses honestly.
#
# How to read it
#   A check mark means the adapter file contains the trait method signature. Test helpers are
#   excluded by construction: tests use suffixed names (send_media_posts_...) while the trait
#   methods match `fn <name>(` exactly. Buzz is the exception worth knowing: it has an inherent
#   `send_reaction` (NIP-25 kind-7 publish) that the PlatformAdapter trait does not expose, so
#   host-driven reactions still refuse — the table shows that as a dash plus a footnote.
#
# Usage
#   scripts/gateway-fidelity.sh            # markdown table for docs/gateway-platforms.md
set -euo pipefail
cd "$(dirname "$0")/.."

DIR=crates/vikram-gateway/src/platforms

has_trait_impl() { grep -q 'impl PlatformAdapter for' "$1"; }
has_fn() { grep -qE "fn $2\(" "$1"; }

printf '| Adapter | `send_media` | `send_card` | reactions | `send_poll` | `send_draft` |\n'
printf '|---|---|---|---|---|---|\n'

for f in "$DIR"/*.rs; do
  name=$(basename "$f" .rs)
  [ "$name" = mod ] && continue
  has_trait_impl "$f" || continue
  media=$(has_fn "$f" send_media && echo '✓' || echo '—')
  card=$(has_fn "$f" send_card && echo '✓' || echo '—')
  if has_fn "$f" add_reaction && has_fn "$f" remove_reaction; then
    react='✓'
  elif grep -q 'fn send_reaction(' "$f"; then
    react='— (client-only `send_reaction`)'
  else
    react='—'
  fi
  poll=$(has_fn "$f" send_poll && echo '✓' || echo '—')
  draft=$(has_fn "$f" send_draft && echo '✓' || echo '—')
  printf '| %s | %s | %s | %s | %s | %s |\n' "$name" "$media" "$card" "$react" "$poll" "$draft"
done
