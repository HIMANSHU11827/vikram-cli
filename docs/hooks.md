# Hooks

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Hooks are the extension surface for modifying the agent turn. A plugin contributes hooks through
its manifest; the host evaluates them at 17 points across the turn loop
(`crates/vikram-runtime/src/hooks.rs`). Nothing is replaced: the default context assembly, model
call and tool execution still run, and the hook changes what they receive.

## Points

| Point | Runs | Permission | Input it judges |
| --- | --- | --- | --- |
| `session_start` | A session row is created and about to go live | `agents` | — |
| `user_input` | A user message enters a turn, before it is durable | `agents` | The message text (rewritable) |
| `turn_start` | The turn is accepted, about to assemble context | `agents` | The request text |
| `context_build` | System prefix assembled, before the transcript is fitted | `agents` | The assembled context text |
| `pre_compact` | The transcript is over budget and a fold is about to run (auto or `/compact`) | `agents` | Fold trigger details; `deny` vetoes the fold |
| `post_compact` | The transcript was folded and the shortened version is live | `agents` | Fold report (folded/kept/token counts) |
| `memory_recall` | Long-term memory is being read into the context | `tools` | Recalled text (withhold/rewrite) |
| `model_request` | The completion request is built, before it is sent | `agents` | Request text; may cap output |
| `tool_call` | A tool call is about to be judged by policy and run | `tools` | Tool name + arguments |
| `approval_request` | Policy judged a call as needing operator approval, before the prompt is shown | `tools` | Verb, resource, reason; `deny` refuses without asking |
| `memory_write` | A `memory.*` call is about to be judged and run | `tools` | Tool name + arguments |
| `tool_result` | A tool returned, before its output is committed | `tools` | Tool name, arguments, result |
| `response_delivery` | Assistant prose is about to be committed | `agents` | The reply text (rewritable) |
| `turn_end` | The turn finished or failed, before `TurnFinished` | `agents` | Outcome name and details |
| `delegation_start` | A delegated run is about to be spawned | `agents` | Delegation details |
| `delegation_end` | A delegated answer is handed back | `agents` | Delegation details |
| `session_end` | A session leaves the live set | `agents` | — |

A tool-surface point (`tool_call`, `approval_request`, `tool_result`, `memory_recall`,
`memory_write`) requires the `tools` permission and accepts a `tool` glob; every other point
requires `agents`. A `tool_call`
hook therefore judges rewritten arguments, and a `tool_result` hook can withhold or replace content
before the model sees it.

## Manifest

A plugin declares points under `components.hooks` and rules under `hook_rules`:

```json
{
  "id": "guard-rm-recursive",
  "version": "1.0.0",
  "components": { "hooks": ["tool_call"] },
  "permissions": ["tools"],
  "priority": 100,
  "hook_rules": [
    {
      "point": "tool_call",
      "tool": "shell.*",
      "arguments_contain": "rm -rf",
      "deny": "recursive force-delete is refused; delete the specific paths instead"
    }
  ]
}
```

Conditions are case-insensitive substring tests except `tool`, which is a glob (`*`, `shell.*`).
A rule with no effect, an effect on the wrong point, or an unknown point is refused at load time
and reported; it is not silently registered.

Effects, and the points that accept them:

- `deny` — refuse the operation. The first denial in the chain ends it. Every point.
- `prepend` / `append` — system text before or after the assembled context (and around the reply at
  `response_delivery`). `user_input`, `memory_recall`, `context_build`, `model_request`,
  `response_delivery`, `turn_start`.
- `arguments_set` — a JSON object merged into the tool arguments. `tool_call` only.
- `append_result` / `replace_result` / `set_ok` — rewrite a tool result. `tool_result` only.
- `max_output_tokens` — cap the completion. `model_request` only.
- `replace_text` — replace the point's prose. `user_input` and `response_delivery` only.

## Ordering and isolation

Hooks run by `priority` descending, then plugin id ascending. Denials short-circuit; other effects
chain, and each hook sees the previous rewrite. Every hook call is wrapped so a panic or error is
recorded and the chain continues. `HookRegistry::rejected` records every manifest or rule the host
refused and why.

A plugin that declares a hook point without the matching permission is not registered at all.
Process and wasm hooks additionally need an execution permission (`process` or `network`).

## Process and wasm hooks

A manifest with an `entry` also receives a `ProcessHook`. The entry point is invoked as
`entry <point>`, gets the context as JSON on stdin, and writes a JSON effect object to stdout.
It has `HOOK_TIMEOUT` = 5 seconds; overrun is killed and recorded as a failure. `.sh`/`.bash`
entries run under `sh`/`bash`, `.py` under `python3`, anything else directly.

A `.wasm` module declared under `components.wasm` (or as the manifest `entry` when it carries the
`.wasm` extension) runs in-process through `wasmi` inside the same permission envelope. It is not a
sandbox substitute: reads and resolution stay strictly inside the plugin directory, and no
filesystem or network host function is granted beyond what the plugin's permissions name.

## The shipped catalog

`modules/` contains 100 ready modules: 25 context instructions, 35 tool-call guards (34 refusals and
one argument rewrite), 20 result inspectors, 10 model-request caps/reminders and 10 turn-start
refusals. `modules/README.md` lists them all. They are plain plugin directories — no scripts, no
network — so the runtime evaluates them in-process.

```
vikram modules list
vikram modules install --all
vikram modules install guard-rm-recursive
vikram modules hooks
```

`vikram modules install` copies a module into the configured plugin directory; hooks reload on the
next plugin change, and `vikram plugins disable <id>` restores the default behaviour without
editing the runtime.

## Limitations

- Declarative rules are static: they cannot compute values or consult the clock.
- Matching is substring and glob only; there are no regular expressions.
- Hook decisions are journaled as `RecordKind::Hook`, but they are not replayed.
- A process hook is a separate process per call; it is not a persistent service.
