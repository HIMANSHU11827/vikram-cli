# Always-on session — design

**Partial** — the liveness switch (awake/dozing/asleep) is real, durable and audited; the "presence session" — one durable conversation every surface resolves to — does not exist, and no proactive turn lands in one.
> Verified against `101895d` on 2026-11-27.

Scope: how Vikram maintains a persistent, always-available presence without violating session
isolation, memory scoping, or the deny-first permission model. Companion to `docs/voice-plan.md`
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
- **Memory:** `user:` / `project:` / `session:` / `hive:` scopes; relation model (`relations`,
  `relation_facts`); consolidated recall into `retrieved_memory`.
- **Permissions:** deny-first tool permissions; `computer.*` helpers degrade honestly when host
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

- **Process-down is not a state.** `Asleep` is an operator-set switch, not "the daemon died". There
  is no heartbeat-staleness detector that writes a state on the next boot; `vikram daemon health`
  reports `stale · pid N is gone` from the lock file instead.
- **No presence session.** See §4.1. Nothing resolves "talk to Vikram" to a designated session, so
  a TUI turn, a CLI one-shot, a gateway message and a voice turn are separate conversations that
  share memory but not transcript.
- **No proactive turn into a conversation.** Triggers fire and jobs run; a finished run is delivered
  as a message into a session that may not exist (the daemon falls back to **Background reports**,
  `postbox.rs`). That is delivery, not a turn taken on the assistant's own initiative in a shared
  presence.
- **No voice transport binding.** `vikram voice chat` opens the most recent session or a fresh one;
  it does not resolve to a presence session.

## 4. Design only

### 4.1 The presence session

A designated `presence` session per user profile (config key, default on):

- Created lazily on first use; durable `SessionId` recorded in profile config.
- All surfaces resolve "talk to Vikram" to this session unless the operator
  explicitly opened another. CLI one-shots remain one-shots (no forced merge).
- Fork/compact operations on the presence session keep the same `SessionId`
  lineage — memory scope bindings (`user:`, `project:`) are inherited, matching
  the fork-scope fix already landed.

Status: **not implemented.** There is no `presence` config key; `Config` has no such field and no
surface resolves a session.

### 4.2 A liveness model tied to the process

The naming in the tree is deliberately small: `awake` starts work and speaks, `dozing` keeps
working but only urgent reports speak, `asleep` starts nothing and only urgent reports speak. An
ambient three-state model driven by the process itself is still a target:

| State | Would mean | Entry |
|---|---|---|
| `awake` | Runtime + daemon running; triggers armed | daemon start |
| `dozing` | Runtime up, triggers suppressed (idle timeout) | policy |
| `asleep` | Process down | exit/crash — detected on next boot via heartbeat staleness |

Only the middle column's *delivery and work-start* half exists today, and it is set by the operator
rather than observed. Transitions are audited (`presence.set`), which is the part that is built.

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
- **State:** not started.

### Phase B — liveness states + audit

- awake/dozing/asleep transitions, `/sleep` + `/wake` commands, status
  surfacing, heartbeat-staleness detection.
- **Accept:** `vikram daemon presence` reports correct state across daemon
  start/stop; every transition writes an audit row; tests cover each
  transition and the stale-heartbeat path.
- **State:** the states, commands, status line and audit are done; the
  stale-heartbeat **detection** is not. (`CONTINUE.md` still lists this phase as
  unchecked — that line is stale as of `101895d`.)

### Phase C — proactive turns via triggers

- Daemon triggers run bounded turns in the presence session under quiet-hours + permission
  policy.
- **State:** triggers run, but they deliver a report into a conversation, not a turn in a presence
  session.

### Phase D — voice as a transport

- `vikram-voice` session resolves to the presence session; barge-in and persona voice profiles.
- **State:** `vikram voice` exists and speaks; it does not resolve to a presence session, and there
  is no barge-in.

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
