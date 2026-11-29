# Refinement log

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Continuous pass over VIKRAM against the "every drawn control answers" standard. Each entry says
what was broken, what changed, and how it was verified. The per-batch log that used to live here
described commits that no longer resolve against `HEAD` and asserted states that have since
changed; it was removed rather than left unverifiable. `git log` still has it.

## 2026-11-27 — documentation truth pass

What was wrong: the core docs described a tool surface that had already been narrowed, a permission
default that had already been relaxed, a compaction guard that is the opposite of the code, and
feature statuses that had since shipped or changed. What changed: README, HARNESS, CONTINUE and the
`docs/` reference pages were re-checked against the source and corrected.

Verified by:

- counting tools off the pinned test (`every_builtin_tool_is_classified_and_the_count_is_pinned`,
  125) and the family gate (`families.rs`, `MAX_TOOLS = 40`, `MAX_SCHEMA_TOKENS = 4000`);
- reading `builtin_policy()` (`runtime.rs`) and `Policy::evaluate_at_depth` (`vikram-policy`) for
  the actual default decisions;
- reading `should_compact` (`compaction.rs`) rather than the prose about it;
- listing clap subcommands in `crates/vikram-cli/src/main.rs` for every command claim;
- counting the slash-command table (`crates/vikram-tui/src/commands.rs`, 42 entries).

## Still open at HEAD (verified)

- `ExpectationPolicy` checks declared expectations against git evidence, but a model's free-text
  claim is not parsed into them, so "tests pass, feature missing" is not caught automatically.
- No `prompts` plugin component type; manifests declare `stages` and `hooks` only.
- No designated presence session; liveness states are durable, but nothing resolves "talk to
  Vikram" to one conversation, so proactive turns have nowhere to land.
- Provider prompt caching and structured outputs are not sent by either backend.
- `relations` rows carry closeness but no temporal decay (dialectic insights do decay).
- `session fork` copies the journal, not artifacts or media.
- TUI rendering is a markdown pass; diffs and collapsed-reasoning states are not drawn.
- The store's zero-row sweep covers 45 keyed mutators; it is not provably complete for every
  remaining `UPDATE`/`DELETE` helper.

## Verified fixed (previously on the open list)

- Delivery ledger is wired into the gateway host (`crates/vikram-gateway/src/host.rs`), so a failed
  send is recorded and retried.
- The context estimator's anchor is cleared when the transcript is replaced (`session.rs`).
- Every bots-pane chip has a keyboard path routed through the same handler the mouse uses
  (`handle_bots`, `crates/vikram-tui/src/input.rs`).
- `computer.clipboard_read`/`clipboard_write` and `computer.notify` exist.
- Shell command timeouts kill the process group, not just the direct child.
