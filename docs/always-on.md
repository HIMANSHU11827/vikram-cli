# Always-on session — design

**Partial** — the liveness switch (awake/dozing/asleep) is real, durable and audited; the presence session now has a durable per-identity binding and a resolver (`Store::presence_session`, `vikram daemon presence` shows it), but chat surfaces do not yet resolve their turns into it.
> Verified against `101895d` on 2026-11-27.

Scope: how Vikram maintains a persistent, always-available presence without violating session
isolation, memory scoping, or the permission-based permission model. Companion to `docs/voice-plan.md`
(voice is one input to this session, not the session itself) and `docs/companion-class.md`.

## 0. What "always-on" must mean here

Not "the TUI runs forever." An always-on session is:

- **One durable identity.** The main Vikram agent has a persistent session
  (or session chain) that survives restarts, compaction and idle periods.
- **Reachable from every surface.** TUI, CLI one-shots, ACP, gateway platforms
  and voice all address the same presence — same memory scopes, same
  relation model, same persona.
- **Proactive within policy.** It can act unasked only through the daemon's
  trigger system, quiet-hours policy and granted permissions. Silence is the
  default; speaking/acting requires a granted reason.
- **Honest about liveness.** If the runtime is down, status says so; it does not
  report a state it cannot observe.

## 1. What exists (repo-verified)

- **Liveness switch.** `crates/vikram-daemon/src/presence.rs` defines
  `Liveness::{Awake, Dozing, Asleep}`, persisted in `daemon_state` (`presence.state`,
  `presence.since`, `presence.reason`) and audited as `presence.set` on every change.
- **Operator commands.** `vikram daemon presence|sleep|doze|wake`
  (`crates/vikram-daemon/src/cli.rs:813-853`), and `/presence`, `/sleep`, `/doze`, `/wake` in the
  TUI command table (`crates/vikram-tui/src/commands.rs:218-238`).
- **What the switch actually controls.** `Presence::starts_work()` — only `Asleep` stops new work;
  `Presence::speaks(priority)` — `Dozing` and `Asleep` hold back every report below
  `URGENT_PRIORITY`. The scheduler consults it per tick (`daemon.rs:447-458`).
- **Sessions are durable rows** (`SessionId`, title provenance, journal) in `vikram-store`; they
  survive restarts.
- **Daemon runtime:** cron scheduler + postbox + notify + heartbeat, plus event triggers
  (`on <trigger>` schedules, `EventBus`, `daemon_events` dedup, quiet hours, `daemon_audit`).
- **Local hub.** A long-lived surface (the TUI, a standalone companion) can serve its runtime on
  loopback and publish `$VIKRAM_HOME/hub.json` (0600, kernel-chosen port, per-run secret, audit in
  `hub/audit.jsonl`). Other surfaces — `vikram chat` (one-shot and interactive), the companion,
  the gateway, `acp serve` — discover it, prove it with an authenticated ping, and run their turns
  on that one runtime instead of booting their own, so a turn is one turn on one journal no matter
  which surface started it. `VIKRAM_HUB=0` opts out of both hosting and attaching. A second TUI attaches only on
  request (`vikram tui --attach`): the full surface works attached — sessions, turns, approvals, bots, hives,
  skills, plugins, memory, tools and provider panels all drive the hosting runtime — and quitting detaches
  rather than stopping the host.
- **Memory:** `user:` / `project:` / `session:` / `hive:` scopes; relation model (`relations`,
  `relation_facts`); consolidated recall into `retrieved_memory`.
- **Permissions:** permission-based tool permissions; `computer.*` helpers degrade honestly when host
  binaries are missing.
- **Multi-entity execution:** `RuntimeHandle::spawn_agent`, hive sessions, tickets.

## 2. What works end to end

- Set `asleep`, and the daemon's next tick starts no new job; routine reports are withheld and the
  decision is recorded. Set `awake`, and both resume. The state survives a restart because it lives
  in the database, not the process.
- Quiet hours suppress dispatch and delivery independently of presence, and both are audited.
- Heartbeats still run while dozing/asleep — they report, they do not deliver below the urgent
  priority.
- Sessions and their journals survive a restart; memory scopes are per user/profile/entity.

## 3. What is partial, and where it stops

- **Process-down is now detected once, at boot.** `Asleep` is still primarily an operator-set
  switch, but on startup the daemon reads the previous lock owner *before* `Lock::acquire`
  overwrites it (`Daemon::settle_stale_lock`): a lock naming a dead pid transitions presence to
  `asleep` with a `presence.set` audit row and a recorded `stale-heartbeat` reason. A live pid,
  a missing lock, or an unreadable file changes nothing — staleness is only acted on when it is
  provable. `vikram daemon health` still reports `stale · pid N is gone` from the lock file.
- **Presence session routing is mostly built.** Interactive `vikram chat` resolves a fresh
  start to the recorded session (`presence.enabled`, default on; `--session <id>` and
  `--fresh` still win), inbound gateway *DMs* resolve to it (groups/channels/threads keep
  per-key sessions — the presence transcript is one shared conversation), and the TUI routes
  its first launch to it (`SwitchSession` on the first snapshot; any later explicit pick
  wins), and `vikram voice chat` resolves to it before the turn (`--fresh` still starts a
  new session). Still separate: CLI one-shots (by design — `run_prepared` never resolves
  presence) and ACP `session/new` (an editor explicitly opening a session counts as the
  operator choosing another).
- **Proactive turns are routed into the presence session.** An event-driven agent job
  (`on <trigger>` schedule, agent mode) runs its turn *in* it — the daemon resolves it at
  dispatch (`Daemon::presence_session_for`) and `AgentRequest::in_session` submits there
  instead of opening a fresh session. Clock-scheduled agent jobs, delegates and workflows
  keep their own named sessions.
- **Voice transport binding is partial.** `vikram voice chat` now resolves "talk to Vikram"
  to the presence session under `presence.enabled` (falling back to most-recent-or-fresh on
  any failure); there is still no barge-in — one utterance per invocation, nothing spoken
  over the user.

## 4. Design only

### 4.1 The presence session

A designated `presence` session per user profile (config key, default on):

- Created lazily on first use; durable `SessionId` recorded in profile config.
- All surfaces resolve "talk to Vikram" to this session unless the operator
  explicitly opened another. CLI one-shots remain one-shots (no forced merge).
- Closing it is an operator decision that sticks: the TUI resolves a launch to a
  presence session only while that row is still open, so a closed tab is not
  reopened on the next launch. The binding is kept, so this is "set aside", not
  "forgotten".
- Fork/compact operations on the presence session keep the same `SessionId`
  lineage — memory scope bindings (`user:`, `project:`) are inherited, matching
  the fork-scope fix already landed.

Status: **partially implemented.** The durable identity is built: `presence_sessions` binds one
`SessionId` per (user, profile) scope — absent dimensions folded to the empty string — and
`Store::presence_session(identity, cwd, model, now)` resolves it, creating the session lazily on
first use, stamping it with the scope's user/profile like any other session, and rebinding when
the recorded row was deleted. `vikram daemon presence` resolves and prints it. The
`presence.enabled` config key exists (default on, settable via `vikram config set
presence.enabled` and the settings panel). Five surfaces resolve through it: interactive
`vikram chat` and gateway DMs via `crates/vikram-cli/src/presence.rs`, the TUI at launch via
`crates/vikram-tui/src/presence.rs`, `vikram voice chat` via the same CLI resolver
(`Presence::stored_session`, so a named session that went missing degrades instead of
failing the spoken turn), and event-driven daemon agent jobs at dispatch. Fork-inheritance
coverage remains.

### 4.2 A liveness model tied to the process

The naming in the tree is deliberately small: `awake` starts work and speaks, `dozing` keeps
working but only urgent reports speak, `asleep` starts nothing and only urgent reports speak. An
ambient three-state model driven by the process itself is still a target:

| State | Would mean | Entry |
|---|---|---|
| `awake` | Runtime + daemon running; triggers armed | daemon start |
| `dozing` | Runtime up, triggers suppressed (idle timeout) | policy |
| `asleep` | Process down | exit/crash — detected on next boot via heartbeat staleness |

The liveness half is operator-set; the *detection* half now exists: boot-time stale-lock
settlement writes `asleep` when the previous owner is provably dead. Transitions are audited
(`presence.set`), which is the part that was already built.

### 4.3 Proactive surface

Proactivity flows through the daemon trigger system only:

```
trigger fires → quiet-hours check → permission check → job/turn runs
     → audit entry (fire, decision, outcome)
```

- Triggers: postbox messages, schedule, file changes, notification delivery.
- Every proactive action would be a normal runtime turn in the presence session —
  same tools, same permissions, same journal. No privileged back channel.
- Quiet hours suppress non-urgent triggers; urgent class is an explicit,
  auditable escalation, not a default.

Status: the trigger half is built; the "turn in the presence session" half is not.

### 4.4 Context continuity

- Presence session would use the same compaction path as any long session;
  compaction markers + prunable-prefix journal rules already exist.
- Cross-session memory is *not* duplicated into the presence session — recall
  goes through the existing memory scopes so `user:` facts apply everywhere.
- Relation model supplies "who is X" continuity; the presence session is where
  those facts get updated (`relation_facts` writes on turn end, gated).

### 4.5 Isolation guarantees (unchanged)

- Presence session belongs to one user profile; entity isolation and
  hive-participant scoping rules apply exactly as in interactive sessions.
- Sub-agent/hive sessions never silently merge into presence; delegation is
  explicit (tickets/assignments).
- Voice input is just another transport into the same session — same permissions,
  same journal.

## 5. Phases

### Phase A — durable presence identity

- `presence` session config + lazy creation + surface resolution.
- **Accept:** restart Vikram, send a message via CLI and via TUI — both land
  in the same session; `vikram sessions` shows one presence session per
  profile; tests cover lazy-create, resolution and fork inheritance.
- **State:** in progress. The durable binding (`presence_sessions` table), the lazy resolver
  (`Store::presence_session` / `vikram_daemon::presence::session`) and the inspect surface
  (`vikram daemon presence` prints `presence session: <id> (Presence)`) are done and tested —
  create-once, per-scope isolation, identity stamping, restart durability, rebind-after-delete.
  Remaining: routing TUI and voice "talk to Vikram" turns into the resolved session (CLI
  interactive and gateway DMs already do), plus fork-inheritance coverage.

### Phase B — liveness states + audit

- awake/dozing/asleep transitions, `/sleep` + `/wake` commands, status
  surfacing, heartbeat-staleness detection.
- **Accept:** `vikram daemon presence` reports correct state across daemon
  start/stop; every transition writes an audit row; tests cover each
  transition and the stale-heartbeat path.
- **State:** done — states, commands, status line, audit, and boot-time stale-heartbeat
  detection (`settle_stale_lock`) are all implemented and tested.

### Phase C — proactive turns via triggers

- Daemon triggers run bounded turns in the presence session under quiet-hours + permission
  policy.
- **State:** built for the surfaces that should share it. Event-driven `agent` jobs resolve the
  presence session at dispatch (`AgentRequest::session`); interactive `vikram chat`, gateway
  DMs and the TUI launch resolve to it (`presence.enabled`, default on). Voice transport
  binding remains open (Phase D).

### Phase D — voice as a transport

- `vikram-voice` session resolves to the presence session; barge-in and persona voice profiles.
- **State:** `vikram voice` exists and speaks, and `vikram voice chat` resolves to the presence
  session (`presence.enabled`, default on; `--fresh` wins, resolution failures fall back to
  most-recent-or-fresh). Barge-in and persona voice profiles remain open.

## 6. Honest limits

- **Not literally always-on.** Process down is not detected as a presence state; we do not claim
  24/7 availability, only a durable switch and a durable store.
- **Proactivity is bounded.** Trigger volume is capped per window; a noisy trigger source cannot
  spam a session (rate limit + dedup).
- **One presence per profile.** Multi-user deployments get one each; there is no shared "house
  assistant" crossing profile isolation.
- **Context rot is real.** A never-compacted session degrades; compaction cadence is part of the
  design, not an afterthought.
- **Cost.** Every proactive turn is a real model call. Budgets and quiet hours exist partly for this
  reason; we do not hide the cost.

## 7. Verification strategy

- Store-level tests: presence session creation/resolution, scope inheritance — **do not exist yet**
  because the feature does not.
- Daemon tests: presence transitions and audit rows exist today
  (`crates/vikram-daemon/src/cli.rs:1107-1145`); the trigger → policy → turn → audit matrix is
  partially covered by the daemon's own 168 tests.
- Integration: scripted daemon + runtime, assert journal entries and audit rows; restart mid-test to
  prove durability.
- Manual acceptance per phase above; numbers (latency, trigger rates) recorded in test output, not
  asserted into existence.
