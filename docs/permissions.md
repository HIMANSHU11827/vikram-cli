# Permissions & Postures

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

VIKRAM uses a permission-based access model: you choose a posture, and a non-widenable safety floor blocks the dangerous cases no matter the posture. All
permission decisions are runtime-enforced, never UI-enforced.

## Vocabulary

- `ActionKind`: Read, Write, Execute, Network, Delegate, Spend, Admin.
- `SideEffect`: None, LocalMutation, ExternalChange, Destructive.
- `PermissionRequest`: action, verb (e.g. `shell.run`), resource, side_effect, originating_trust.
- `Decision`: Allow, Deny { reason }, RequireApproval { reason, amendment }.
- `PermissionMode` (posture): `ask`, `accept edit`, `plan`, `auto`, `unattended`, `bypass`,
  `allow list` — the canonical names `as_str()`/serde emit, identical to the display labels modulo
  case. The Rust variants are Ask, AcceptEdits, Plan, Auto, Unattended, Bypass, AllowList, and
  `PermissionMode::parse` still accepts every earlier spelling (`edit-ok`, `smart`, `yolo`,
  `allow-list`, …).
- `PermissionPolicy` trait: `evaluate` / `evaluate_at_depth` / `is_specially_allowed` /
  `workspace_root`.
- `MandatoryFloor`: workspace_root, extra_write_roots, forbidden_from_untrusted,
  max_delegation_depth.
- `CapabilityScope`: a worker's `tools` list and `file_scope`, computed at spawn as the
  intersection of the parent's envelope and the brief's asks.

## Evaluation order

`Policy::evaluate_at_depth` runs in this order, and the first refusal wins:

1. **Capability scope** — a verb outside the session's tool allowlist, or a file action outside
   its file scope, is denied before any rule is looked at.
2. **`MandatoryFloor::veto()`** — returns `Some(reason)` → Deny. Checks:
   - untrusted content calling `grant.`/`policy.`/`self.` verbs;
   - delegation depth >= `max_delegation_depth` (3);
   - Write outside `workspace_root` and `extra_write_roots`.
3. **Tool override `deny`** — `security.tool_permissions` / `tool_permissions` can refuse a verb
   outright.
4. **Deny scan across both rule tiers** — a `Deny` anywhere is final, whatever an `Allow` says.
5. **Command denylist** — a command verb whose resource matches `command_hazard` becomes
   `RequireApproval` with no amendment (so it cannot be saved as a rule). In `unattended` that
   prompt becomes a denial.
6. **Tool override `allow`/`ask`**.
7. **Operator rules** (config + saved allow-list). Within one tier an `ask` outranks an `allow`.
8. **Conventions** — read-only network verbs (`web.search`, `research`, `browser.fetch`, …) run
   without a prompt on every posture except `unattended`, where they stay shut unless
   `security.sandbox.allow_network` is set.
9. **Built-in defaults**:
   - Read → Allow.
   - Write under `workspace_root` → Allow.
   - Execute → **Allow** (`security.ask_for_every_command` turns this into Ask).
   - Delegate → Allow.
   - Network → Ask (read-only fetches are covered by step 8).
10. **No rule matched** → Deny (`no rule permits …`).
11. `PermissionMode::resolve()` applies the posture to a `RequireApproval` — never to a `Deny`.

The default posture is therefore permissive where the effect stays on this machine and local to the
workspace: `cargo build`, `git status`, `fs.write` and `fs.edit` run without a prompt in `accept edit`.
Anything whose effect leaves the workspace — `sudo`, `mkfs`, `dd of=/dev/…`, `shutdown`, a
recursive delete or redirect outside the workspace, download-piped-to-shell, `git push` — stops for
a prompt via the denylist. `security.ask_for_every_command` restores the older ask-before-any-command
posture; `security.allow_push` is the one escape hatch for `git push`.

## Postures

- **Ask** (`ask`): reads, in-workspace writes and ordinary commands run; gated actions prompt.
- **Accept edit** (`accept edit`, was `edit-ok`): ask + workspace writes auto-approved.
- **Plan** (`plan`): read-only; mutations refused.
- **Auto** (`auto`, was `smart`): deterministic risk tiers (no model call); `Destructive` is never
  auto-approved.
- **Unattended** (`unattended`): prompts become denials ("do not retry"). This is what
  `vikram chat` takes when `--permission` is not given.
- **Bypass** (`bypass`, was `yolo`): prompts auto-approved; the floor and every `Deny` still apply.
- **Allow list** (`allow list`, was `allow-list`): only operator-saved rules run quietly;
  built-in conveniences stop being automatic.

## Allow-list

Durable rules in `~/.vikram/rules.json`. Amendments proposed by the runtime
(`amendment_for`) are parsed back strictly (`parse_amendment`); the parser refuses `allow execute
… resource=*`-shaped grants. A hand-edited file is re-checked on load and over-broad `Allow` rules
on non-read actions are dropped with a reported count. Managed via `vikram allow list|add|rm` and
`RuntimeHandle::allow`/`unallow`.

## Depth and delegation

`evaluate_at_depth(request, depth)` takes the delegation depth, and `evaluate_scoped` adds the
worker's `CapabilityScope`. A child can never hold more than its parent: the scope is an
intersection, and a denial the parent earned is inherited. Durable authority has exactly one path —
an `ApprovalTicket`; a policy auto-approval never mints one, and a ticket from untrusted content is
refused.

## Trust

`Trust`: Host > User > Model > External (authority ordering). Originating trust travels
with content; untrusted content cannot grant authority.

## Files

- `crates/vikram-contracts/src/policy.rs` — vocabulary.
- `crates/vikram-policy/src/lib.rs` — evaluator + floor + amendment parsing.
- `crates/vikram-runtime/src/turn.rs` — turn dispatch applies posture.
- `crates/vikram-runtime/src/rules.rs` — RuleBook persistence.
- `crates/vikram-runtime/src/runtime.rs` — `builtin_policy()`, `judge()`, `set_mode()`, `allow()`.

## Tests

- `vikram-policy`: permission-based, floor, posture resolution and amendment parsing unit tests.
- `vikram-runtime`: posture/allow-list tests.
