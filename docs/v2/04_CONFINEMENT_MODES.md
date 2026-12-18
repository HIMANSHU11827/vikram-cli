# VIKRAM-OS v2: Confinement Modes Design

> **Status:** Approved by user 2026-12-15 (`none | sandbox | docker`); `none` and `sandbox` implemented, permission axis implemented, `docker` backend not implemented in this build (flag parses and fails closed with an explicit message)
> **Branch:** `v2/agent-loop-redesign`
> **Supersedes:** the single `--sandbox strict|build|off` flag as the *only* isolation control (it is retained as the policy profile inside `sandbox` mode)

---

## 1. Problem

The current model exposes one axis — `--sandbox strict|build|off` — which conflates two different questions:

1. **Where does the command run, and what can it reach?** (execution isolation)
2. **Who approves the command before it runs?** (approval policy)

Conflating them produces the familiar bad trade-offs: "turn the sandbox off so I can run this" also silently disables approval discipline, and "auto-approve in CI" is impossible without also weakening execution isolation. The v2 audit also found the enforcement gap is real: of 25 `Command::new` spawn sites in the v2 tool/hive/MCP layers, only 5 files route through the sandbox gate.

## 2. Research findings (verified 2026-12-15)

### 2.1 The four kernel primitives

Every Linux isolation mechanism answers one of four questions:

| Question | Primitive | Enforces | Cannot enforce |
|---|---|---|---|
| *What may you ask for?* | seccomp-BPF | syscall number + scalar args | pointer contents (TOCTOU) — not paths |
| *What can you see?* | namespaces (mount, PID, net, user, IPC, UTS, cgroup, time) | a smaller world | permission on objects reached another way (e.g. leaked fds) |
| *What may you touch?* | Landlock (unprivileged, stackable), AppArmor/SELinux (system policy) | per-object access at LSM hooks | syscalls with no object, resource exhaustion |
| *How much may you use?* | cgroups v2 (`cpu.max`, `memory.max`, `pids.max`) | CPU/memory/pids/IO caps | filesystem or network reach |

No single primitive is "the sandbox"; a real sandbox stacks them. All of them live inside **one shared host kernel**, which is the ceiling of every tier below except a VM.

Sources: kernel Landlock docs (merged Linux 5.13; TCP port rules from 6.7), seccomp(2), cgroups v2; Chromium's Linux sandbox README (uses namespaces + seccomp-BPF + Landlock/AppArmor/SELinux based on availability); [Linux sandboxing primitives — layering](https://security-notes.slawomirbabicz.com/linux/sandboxing-primitives-layering-and-workload-identity).

### 2.2 The tier hierarchy

| Tier | Boundary | Stops | Does not stop | Cost |
|---|---|---|---|---|
| `none` | — | nothing | everything | zero |
| approval rules only | policy | accidental commands | deliberate misuse | zero |
| **host sandbox** (bwrap/namespaces+seccomp+Landlock) | kernel primitives | filesystem damage, secret reads, network leaks, fork bombs | kernel exploits; needs kernel feature support | low |
| **container** (Docker) | same kernel + separate rootfs + cgroups | the above + host filesystem reach + resource exhaustion | kernel exploits, `--privileged`/`docker.sock` misconfig | medium |
| microVM (gVisor/Firecracker/Kata) | **second kernel** | kernel exploits too | — | high |

**Key finding:** Docker is *not* a categorical jump over a well-configured `bwrap` sandbox. Both rely on the same kernel; a namespace-escape CVE affects both equally. Docker's real gains are a **separate root filesystem** (host paths do not exist unless mounted), **enforced cgroup limits**, and **reproducibility**. The only categorical jump is a second kernel (VM/microVM), which is out of scope for these three modes.

Sources: [jai comparison — Docker vs bubblewrap vs VM](https://jai.scs.stanford.edu/comparison.html); [containers/bubblewrap](https://github.com/containers/bubblewrap); [container escape risk analysis](https://blaxel.ai/blog/container-escape).

### 2.3 Operational facts that shape the design

- **Docker defaults are decent but not sufficient alone:** classic Docker drops to ~14 capabilities, installs a seccomp filter denying ~44 syscalls, loads the `docker-default` AppArmor profile, and uses PID/mount/net/IPC/UTS namespaces — but **not a user namespace by default**, so container-root is host-root for privilege purposes unless rootless/user-ns is configured. A hardened invocation must add `--cap-drop ALL`, `no-new-privileges`, non-root user, read-only root + tmpfs, and `--network none`.
- **Most container escapes are kernel bugs reached through open syscalls, or config mistakes** (`--privileged`, mounting `docker.sock`, host PID namespace), not clever namespace breaks.
- **Ubuntu 24.04 restricts unprivileged user namespaces by default** (`kernel.apparmor_restrict_unprivileged_userns=1`). Our `sandbox` mode depends on userns; this is exactly why the fail-closed path must exist and must explain itself.
- **bwrap applies no CPU/memory limits** — resource caps require cgroups, which we get for free in `docker` mode and must add explicitly (if at all) in `sandbox` mode.
- **`chroot` is not a security mechanism** (documented as such); it is not a tier.

## 3. Design

### 3.1 One flag, three values

```
--confinement none|sandbox|docker     (default: sandbox)
```

The existing `--sandbox strict|build|off` is retained unchanged as the **policy profile** inside `sandbox` mode. The two flags compose; the new flag is additive and no existing invocation changes behaviour.

### 3.2 Two independent axes

| Axis | Values | Question |
|---|---|---|
| **Execution (confinement)** | `none`, `sandbox`, `docker` | Where does it run, and what can it reach? |
| **Approval (permission posture)** | `ask`, `accept edit`, `plan`, `auto`, `unattended`, `bypass`, `allow list` | Who signs off before it runs? |

The axes are **fully independent** (user decision, 2026-12-15): the posture never implies a
confinement mode and the confinement mode never implies a posture. Changing one never changes
the other. Isolation is never a substitute for a prompt — Hermes skips command approval inside
its container backend and Claude Code auto-allows sandboxed Bash by default
(`autoAllowBashIfSandboxed`); both couplings are deliberately rejected here. Approval can only
*add* a prompt; it can never widen what the kernel allows.

The posture (`crates/vikram-loop/src/permissions.rs`, seven values inherited from v1 minus
`auto safe`, whose one distinguishing job moved into the shared floor):

| posture | reads | writes | shell | delegate |
|---|---|---|---|---|
| `ask` | run | ask | ask | ask |
| `accept edit` (default) | run | run | ask | ask |
| `plan` | run | refuse | refuse | refuse |
| `auto` | run | run | run | run |
| `unattended` | run | refuse | refuse | refuse |
| `bypass` | run | run | run | run |
| `allow list` | ask | ask | ask | ask |

The floor has two tiers and outranks the table:

- **`Danger::Hardline`** (`rm -rf /` and system dirs, `mkfs`, `dd` to a device, fork bombs,
  shutdown/reboot) is refused by *every* posture including `bypass`, and no saved rule can
  approve it. Claude Code's engine has the same shape (deny and safety-check asks sit above
  bypass); ours additionally refuses rather than asks.
- **`Danger::Destructive`** (recursive delete, `git push`, history rewrite, pipe-to-shell,
  `sudo …`) is never taken silently on a posture default, but an operator's explicit saved
  answer for that exact command stands — otherwise operators abandon the posture for `bypass`.
  Lifting the destructive floor therefore requires an answer scoped to the **exact action**,
  keyed `sha256(tool, canonical args)` (`permissions::action_key`): approving `git status`
  never silently approves `git push --force`, while a repeated `rm -rf build` does not
  re-ask. Session and `always` answers still cover the whole tool for ordinary asks (v1
  parity); `always` persists two tuples — `approval_rule:{tool}` (ordinary, tool-wide) and
  `approval_rule:{tool}:{action}` (exact floor lift, carrying the `preview`) — and the
  executor consults tool-wide approval only when `danger != Destructive`. Legacy whole-tool
  tuples (`{"tool": …}`) hydrate as tool-wide ordinary answers and cannot lift the floor;
  `approvals list` shows the saved preview and `approvals revoke <tool>` retires every rule
  for that tool.

`plan` and `unattended` *deny* rather than ask (Claude Code's `dontAsk` is the same idea as a
post-pass), so no saved rule can widen either. Headless worker turns (subagent, bot, hive
verifier) run `bypass` internally because the spawn itself was already judged by the caller's
posture; the hardline floor and confinement still apply inside the worker.

Resolution mirrors confinement exactly, as an independent key: `--permissions` →
`VIKRAM_PERMISSIONS` → `config.json` `permissions` → one-time prompt → default `accept edit`.
Invalid values are hard errors. `vikram-os setup` asks both axes (confinement first, then
posture; `bypass` and `none` require the word typed back); the first run of an agent command
asks whatever is still unconfigured; non-TTY runs take the defaults, say so, and persist
nothing. Switch later with `config set permissions …`. OpenCode has no confinement axis at all
(commands run with full host authority behind a permission lattice); its settle-only fallback
layer for saved approvals is noted for the v1-parity approvals port.

### 3.3 Mode specifications

#### `none`
- No OS wrapping. `SandboxMechanism::PassThrough`, profile `Off`.
- Prints a one-line warning naming what is unprotected; `doctor` marks the session red.
- Approval axis still enforced. Policy deny floor still applies (tool policy, not OS).
- Intended for: trusted tasks, and debugging why isolation broke.

#### `sandbox` (default)
- Host-native confinement through `vikram-sandbox` (bubblewrap on Linux, seatbelt on macOS).
- Policy profiles: `strict` (workspace rw, no network, rest of `$HOME` hidden), `build` (toolchain + caches rw, network shared), `off`.
- Env scrubbed before spawn; git env-scrubbed.
- **Fails closed** when the mechanism is unavailable or missing required features (`require_enforced`), with an error that names the missing capability and the explicit escape (`--confinement none`).
- Every spawner routes through the gate.
- **Builds need `build`.** `strict` replaces `$HOME` with an empty tmpfs and unshares the network, so the rustup toolchain (`cargo`, `rustc`, registry cache) and the Go build cache are unreachable. Verified on this host: `cargo` under `strict` dies with `bwrap: execvp cargo: No such file or directory`, while `python3` and `npx` still run. The verifier therefore refuses a build it cannot run *before* spawning and names `--sandbox build`; a doomed spawn would read as a code failure and send the loop off to "fix" working code. Use `--sandbox build` for coding sessions and `strict` for running untrusted commands.

#### `docker`
- New `SandboxMechanism::Docker`. Per-session container; workspace bind-mounted at the same absolute path; `--workdir` set to it.
- Hardening baseline: `--cap-drop ALL`, `no-new-privileges`, non-root user inside, `--read-only` root with tmpfs `/tmp` + `/var/tmp`, `--network none` by default (per-tool network lease may widen inside the session), memory/CPU/pids caps.
- Never mounts `docker.sock`; never `--privileged`; never host PID namespace.
- Image: a shipped default, overridable with `--confinement-image`.
- **Fails closed** if Docker is unavailable or the daemon is unreachable — never silently degrades to `none`.

### 3.4 Single-gate invariant

All process spawns go through one gate function (`require_enforced` + `wrap_command_enforced` + `apply_scrubbed_env`). A test enumerates every `Command::new` site under `crates/vikram-tools`, `crates/vikram-mcp`, `crates/vikram-hive`, `crates/vikram-os` and fails if any is not gated.

The scan is **function-level**, not file-level: `crates/vikram-os/tests/spawn_gate_coverage.rs` parses each file with `syn` and checks every function body. A file with one gated spawner and one ungated spawner fails, which is what the file-level draft missed — `tools/git.rs` passed the file scan while eight of its nine git tools ran `git` on the host. Remaining debt is recorded in `PENDING_GATE` by `path::fn` with a reason; an entry whose function becomes gated, renamed, or deleted fails the test as stale.

Gated today (re-verified 2026-12-18 from `PENDING_GATE` in `crates/vikram-os/tests/spawn_gate_coverage.rs`): every spawner in the v2-linked crates — `tools/shell.rs`, `tools/process.rs`, `tools/git.rs` (all six git tools through one `run_git`), `tools/verify.rs`, `tools/doc.rs`, `tools/lsp.rs`, `tools/browser.rs`, `tools/computer.rs`, `tools/media.rs`, `os/verify.rs` (`CargoCheckRunner`), `os/commands.rs`, `os/mcp_client.rs` (`spawn_stdio_server`), `vikram-hive/worktree.rs`, `vikram-hive/integrator.rs`. The only remaining `PENDING_GATE` entry is `vikram-mcp/src/client.rs::establish` (v1-only crate not linked by v2, kept in the scan so a future v2 dependency fails the test).

**Stdio is configured after the wrap, never before.** `wrap_command_enforced` rebuilds the `Command` via `rewrap`, and `std::process::Command` exposes getters for program, args, env and cwd but *not* for stdio. Anything piped before the wrap is silently dropped and the child inherits the runtime's own descriptors. The failure is quiet, not loud: a wrapped `unzip` exited 0 with an empty capture, and a wrapped MCP server would have spoken to the terminal instead of its JSON-RPC pipe. A second mechanical test, `every_wrapped_command_configures_stdio_after_the_wrap`, fails the build on the wrong order; it was verified by temporarily reintroducing the bug.

Skipped verification is never a pass: `VerifyRunner` returning `passed && skipped` vetoes the stop, and `WorkspaceCheck` (the hive merge gate) returns an error, so a merge cannot be reported verified when no checker ran.

### 3.5 Doctor reporting

`doctor` reports: active confinement mode; kernel capabilities (userns availability, Landlock ABI, cgroups v2); bubblewrap presence and required-flag support; Docker presence, daemon reachability, and group membership; and every spawner currently outside the gate.

## 4. Decisions (user-approved 2026-12-15)

| # | Decision | Value |
|---|---|---|
| D1 | Default mode | `sandbox` |
| D2 | Mechanism unavailable / features missing | Refuse and explain; never silent fallback |
| D3 | Network default | Off; widened per-tool by lease |
| D4 | Docker image | Ship a default; override with `--confinement-image` |
| D5 | Docker resource caps | 2 GB memory, 2 CPUs, 256 pids |
| D6 | Approval axis naming | ~~`auto \| ask \| deny`~~ superseded by D8: seven v1 postures |
| D7 | Verification under `strict` | Refuse before the spawn and name `--sandbox build`; never escalate the profile silently |
| D8 | Permission axis (2026-12-15) | Seven postures `ask, accept edit, plan, auto, unattended, bypass, allow list` (default `accept edit`); `auto safe` dropped into the shared two-tier floor; axes fully independent; `vikram-os setup` + first-run ask both axes; headless worker turns run `bypass` internally (spawn already judged) |
| D9 | Posture scope (2026-12-18) | A posture governs **machine/workspace access only** (`Read` / `Write` / `Shell`). Agent-control tools (`Meta`: `plan.*`, `goal.*`, `cron.*`, `ticket.*`, `memory.*`) and delegation (`Delegate`: `subagent.spawn`, `bot.run`, `hive.message`) are allowed in **every** posture; only access classes are judged. Delegated calls receive a child lease narrowed to the parent posture's non-asking access set (`Plan`/`Unattended`/`Ask`/`AllowList` → read+meta tools, empty writable roots; `AcceptEdits` → read+write+meta, parent roots; `Auto`/`Bypass` → all), so a subagent in Plan mode can plan/read but cannot edit files. The model still has no tool to change its posture. |

### 3.6 TUI `/permissions` picker and OpenCode comparison (2026-12-18)

The interactive TUI now exposes the posture axis directly: `/permissions` (alias `/permission`)
opens a picker over the seven postures in `PermissionPosture::ALL` order, and `Tab` / `Shift+Tab`
cycle the postures directly in the composer, showing each posture's label and what it allows. Confirming a posture immediately updates the
running coordinator via `SessionCoordinator::set_permissions`, so the next turn uses it without a
restart, and persists the choice to `config.json` (`settings::persist_permissions`). `/status` and the composer
metadata row show the current posture; the old Build / Plan / Hive agent mode has been removed.
Saved permanent approvals remain under `/approvals` (alias `/allow`);
the `allow list` posture uses those saved rules.

OpenCode comparison (fetched 2026-12-18 from <https://opencode.ai/docs/permissions?format=md> and
<https://github.com/anomalyco/opencode/blob/dev/packages/core/src/permission/policy.ts>):
OpenCode V2 has no seven-posture picker. Its permission model is an ordered ruleset
(`action`/`resource`/`effect`) with `allow`, `ask`, and `deny` effects, last-match-wins layers
(defaults -> global -> agent -> session), simple `*`/`?` wildcards, a base policy that allows
everything except `.env` reads, per-agent policies (for example `plan` denies edits),
`--auto` to auto-approve asks, and saved `allow always` patterns scoped to the project.
Its implementation is a composable policy algebra in TypeScript with override and fallback
layers, reachable-effect analysis, and scanner extraction for shell commands.

Conclusion: keep our approved seven postures (D8) and independent confinement axis; do not
collapse them into an OpenCode-style allow/ask/deny rule list. The parity gaps worth considering
later are ordered wildcard rules per action/resource (currently our approvals are per tool and
per exact action fingerprint), project-scoped saved patterns proposed by tools, and per-agent
permission defaults such as a truly read-only plan agent. Introducing a full pattern rule engine
would be a large change: it needs a resource string on every `PermissionRequest` (73 tools), a
wildcard matcher, layered evaluation, and its own security tests. This change is limited to the
picker, live posture update, persistence, and command rename.

### 3.7 TUI `/thinking` picker and OpenCode comparison (2026-12-18)

The TUI now models OpenCode's reasoning variant idea as six choices: `default`, `off`, `low`,
`medium`, `high`, and `max`. `/thinking` (alias `/reasoning`) opens a picker; `/thinking <value>`
applies directly. Confirming immediately updates the running coordinator via
`SessionCoordinator::set_reasoning`, so the next turn picks it up, and persists it in `config.json`
under `thinking` (`settings::persist_thinking`). `vikram-os config set thinking <value>` validates
the same set. The display-only `ctrl+o` collapse of thinking blocks is unchanged.

`ReasoningMode` travels through `TurnPolicyConfig` -> `StepParams` -> `CompletionRequest`.
Provider adapters map it to their wire shapes:

- OpenAI-compatible: generic OpenAI models send `reasoning_effort` (`none` for `off`, then
  low/medium/high; `max` maps to `high`). Open-weight NVIDIA models use
  `chat_template_kwargs.enable_thinking`; DeepSeek/Kimi use the `thinking` field; GLM also sets
  `clear_thinking: false`.
- Anthropic: `off` sends `thinking: {type: disabled}`; effort levels send
  `thinking: {type: enabled, budget_tokens: N}` proportional to `max_tokens`
  (25/50/75/95%, clamped to at least 1024 and below `max_tokens`).

OpenCode comparison (fetched 2026-12-18 from the OpenCode variant capability description and
<https://github.com/anomalyco/opencode/blob/dev/packages/core/src/variant.ts>): OpenCode exposes
per-model reasoning variants with the same two controls — a thinking toggle and an effort level,
plus a token budget — and maps each variant to provider-specific fields (`reasoningEffort` for
OpenAI chat, `chat_template_kwargs` for NVIDIA, `thinking` for DeepSeek, and Anthropic
`thinking`/budget/adaptive fields). We adopt that model-level mapping while keeping one shared
mode in the loop/coordinator and our existing persist/config-set path; no permission or
confinement behaviour is coupled to thinking.

## 5. What v1 keeps (no regressions)

- Fail-closed policy layer.
- Loud warnings when isolation is off — v2's silent regression is reverted by design.
- Git env scrubbing.
- `strict` default posture and `strict|build|off` semantics unchanged.
- Verification ran on the host in v2; it is now behind the same gate as every other spawner, and a skipped check can no longer pass the merge gate.

## 6. Implementation plan (test-first, small commits)

1. **Flag + resolution:** `--confinement` parsed in `vikram-os`, mapped to `SandboxMechanism` + profile; unit tests for the mapping and for invalid combinations.
2. **Doctor reporting:** capability probe report + test.
3. **Spawner coverage test:** enumerate `Command::new` sites; RED (currently 20 ungated), then gate the remaining call sites one crate at a time.
4. **Docker mechanism:** `wrap_command` for `SandboxMechanism::Docker`; tests with a fake `docker` binary on `PATH` (no daemon needed); integration test behind `--ignored` for a real daemon. **(Not implemented: `SandboxMechanism` has no Docker variant; `--confinement docker` is rejected with a clear "designed but not implemented in this build" config error. The flag is parsed and resolved to fail closed.)**
5. **Approval axis:** shipped as the seven-posture `permissions.rs` axis (D8) with two-tier floor and approval broker, not the earlier `auto|ask|deny` sketch.
6. **Docs + `AGENTS.md`** updated in the same commits as each behaviour change.

## 7. Blockers

- **Docker mode is not implemented yet and cannot be integration-tested on this machine:** user `himanshu` is not in the `docker` group; `/var/run/docker.sock` is `root:docker 660`; `docker info` returns permission-denied. `--confinement docker` fails closed in the meantime; real-daemon verification requires group membership (sudo) plus the Docker backend itself.

## 8. Sources

- Kernel: Landlock documentation, `seccomp(2)`, cgroups v2 documentation.
- [Chromium Linux sandbox README](https://chromium.googlesource.com/chromium/src/%2B/HEAD/sandbox/linux/README.md)
- [containers/bubblewrap](https://github.com/containers/bubblewrap)
- [jai: comparison of host-native sandboxing vs Docker, bwrap, chroot, VM](https://jai.scs.stanford.edu/comparison.html)
- [Linux sandboxing primitives: layering and workload identity](https://security-notes.slawomirbabicz.com/linux/sandboxing-primitives-layering-and-workload-identity)
- [Container escape: risks, vulnerabilities, prevention](https://blaxel.ai/blog/container-escape)
