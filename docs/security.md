# Security

## Threat model

Prompt injection (direct/indirect), tool injection, malicious files/plugins, unsafe shell
commands, secret leakage, permission escalation, cross-agent access, workspace isolation,
network access, browser security, database access, untrusted model outputs, supply chain.

## Mitigations

- Deny-first policy + non-widenable mandatory floor.
- Posture modes (incl. unattended, allow-list).
- Workspace root confinement + extra write roots.
- Untrusted-content verb floor (`grant.`/`policy.`/`self.`).
- Delegation depth limit.
- Secret redaction in evolution.
- Prompt-injection scanning for learned content.
- OS-level sandbox for spawned commands (`vikram-sandbox`: bubblewrap, sandbox-exec, landlock by
  profile — `Off`, `Build`, `Strict`), plus a per-request escalation path instead of "turn it off".
- ACP server handlers are confined to a workspace root; `terminal/*` PTYs are `cwd`-confined and
  only exposed when the handler is built `with_terminal_support`.

## Gaps

- No taint tracking on observations.
- The floor's path confinement applies to any request with a real side effect and a path
  resource (Write, and Execute/Delete when their resource resolves to a path) — not to Network
  calls, which carry a host rather than a path.
- No at-rest encryption for SQLite.
- Secrets are redacted from journaled tool arguments and results (`crates/vikram-runtime/src/redact.rs`, applied in `turn.rs`), not from the model's live context.
- No dependency vulnerability scanning in CI.
- MCP serve is a real JSON-RPC stdio server (`crates/vikram-mcp/src/server.rs`) that enforces
  `auth_required` and exposes only `approved_tools`; it has no per-client scopes, so any
  authenticated client can call every tool in that allowlist.
- No output validation before context entry.

## References

- `docs/research/security/agent-security-and-permissions.md`
- `crates/vikram-policy/src/lib.rs`
- `crates/vikram-sandbox/src/lib.rs`