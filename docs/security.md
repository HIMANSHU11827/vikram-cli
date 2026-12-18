# Security

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

## Threat model

Prompt injection (direct/indirect), tool injection, malicious files/plugins, unsafe shell
commands, secret leakage, permission escalation, cross-agent access, workspace isolation,
network access, browser security, database access, untrusted model outputs, supply chain.

## Mitigations

- Permission-based policy + non-widenable mandatory floor (`crates/vikram-policy/src/lib.rs`).
- Posture modes (incl. `unattended` and `allow list`), with the floor applied underneath all of
  them.
- Workspace root confinement + host-declared `extra_write_roots` (VIKRAM's own session workspaces).
- Untrusted-content verb floor (`grant.`/`policy.`/`self.`) and a delegation depth cap of 3.
- A per-session `CapabilityScope` for workers: a child's tool list and file scope are the
  intersection of its parent's envelope and its brief.
- A command denylist that turns privilege escalation, filesystem formatting, raw device writes,
  power-state changes, out-of-workspace recursive deletes/writes, download-piped-to-shell and
  `git push` into prompts with no saveable amendment (segment-level matching, so a redirection or
  substitution past an allow rule is still caught).
- Secret redaction of journaled tool arguments and results (`crates/vikram-runtime/src/redact.rs`,
  applied in `turn.rs`).
- Prompt-injection scanning for learned content in the evolution/learning pipeline.
- OS-level sandbox for spawned commands (`vikram-sandbox`): bubblewrap on Linux, Seatbelt on
  macOS. Profiles are `Off`, `Build` (the runtime default) and `Strict`; Windows has only a
  Job-Objects stub, so it degrades to an honest pass-through with the reason reported. Landlock is
  detected and reported but **not applied** by this crate. A denied command can be retried once
  with one named grant (`shell.run` `escalate`: `network`, `read:<path>`, `write:<path>`); the
  grant always prompts — saved allow rules cover the command, never the grant — and applies to
  that command only.
- Plugin ids are validated and canonicalized under the plugin root, so `plugin.uninstall` cannot
  escape it.
- ACP server handlers are confined to a workspace root; `terminal/*` PTYs are `cwd`-confined and
  only exposed when the handler is built `with_terminal_support`.

## Gaps

- No taint tracking on observations.
- The floor's path confinement applies to any request with a real side effect and a path
  resource (Write, and Execute/Delete when their resource resolves to a path) — not to Network
  calls, which carry a host rather than a path.
- No at-rest encryption for SQLite.
- Secrets are redacted from journaled arguments and results, not from the model's live context.
- No dependency vulnerability scanning in CI (`.github/workflows/ci.yml` runs fmt, clippy, test,
  doc, MSRV and a build matrix; there is no `cargo-audit`/`cargo-deny` job).
- MCP serve is a real JSON-RPC stdio server (`crates/vikram-mcp/src/server.rs`). Its
  `approved_tools` list is an explicit allowlist with no implicit allow-all, and `auth_required`
  with an empty `auth_token` fails validation. It has no per-client scopes, so any authenticated
  client can call every tool in that allowlist.
- No output validation before context entry.
- Windows sandboxing is a stub (child tracking, no ACL), reported as degraded rather than silently
  enforced.

## References

- `docs/research/security/agent-security-and-permissions.md`
- `crates/vikram-policy/src/lib.rs`
- `crates/vikram-sandbox/src/lib.rs`
