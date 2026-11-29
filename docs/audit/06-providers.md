# 06 — Providers: talking to models, and surviving it

Scope: `crates/vikram-runtime/src/{provider.rs, providers.rs, openai.rs, anthropic.rs, titling.rs, error.rs, turn.rs (stream/usage), runtime.rs (error classification)}`.
There is no `provider/` directory and no `retry*.rs`: the retry loop lives inline in each provider and is **duplicated** between `openai.rs` and `anthropic.rs`.

Verdict: the **stream parser and the pre-output retry policy are genuinely good** — better than most production CLIs. The failures are concentrated in three places: **error *classification* after retries** (rate limits silently destroy failover), **in-stream errors** (type thrown away, hardcoded non-retryable), and **the request surface** (no sampling or control parameters at all).

---

## 1. Request bodies — exactly what goes on the wire

### OpenAI-compatible (`openai.rs:868-903`)

| Field | Sent | Evidence | Notes |
|---|---|---|---|
| `model` | always | `openai.rs:870` | rewritten by failover wrappers |
| `messages` | always | `openai.rs:871` → `map_messages` `905-990` | text, images (content-parts), `tool_calls`, `role:"tool"` |
| `stream` | `true` | `openai.rs:872` | |
| `stream_options.include_usage` | `true` | `openai.rs:873` | auto-stripped and resent once if a 400 names it (`openai.rs:585-591`, `303-315`) |
| `max_tokens` **or** `max_completion_tokens` | only if `max_output_tokens` set | `openai.rs:875-881` | field chosen by family prefix `o1,o3,o4,gpt-5` (`849-855`) |
| `reasoning_effort` | only for `o1,o3,o4,gpt-5` | `openai.rs:882-884`, `861-866` | defaults to `medium` when thinking is on and no level chosen |
| `tools[].function{name,description,parameters}` | if non-empty | `openai.rs:885-901` | names mangled reversibly via `wire_name` `766-800` |
| `temperature`, `top_p`, `top_k`, `stop`, `n` | **never** | absent from `build_request_body` | |
| `tool_choice`, `parallel_tool_calls` | **never** | absent | model default (`auto`, parallel on) is not controllable |
| `response_format` / `json_schema` (structured outputs) | **never** | absent | |
| `seed`, `user`, `metadata`, `service_tier`, `store`, `prompt_cache_key`, `logprobs` | **never** | absent | |

### Anthropic (`anthropic.rs:671-838`)

| Field | Sent | Evidence | Notes |
|---|---|---|---|
| `model` | always | `anthropic.rs:798` | |
| `messages` | always | `anthropic.rs:799` | alternation enforced by merging same-role turns `786-793`; `Role::Tool`→`user` `775-779` |
| `max_tokens` | always, default **4096** | `anthropic.rs:796, 800` | no clamp to context window |
| `stream` | `true` | `anthropic.rs:801` | |
| `thinking` | when enabled **and** family in table | `anthropic.rs:803-808`, `638-669` | `{"type":"adaptive"}` for 4.6+/5.x, `{"type":"enabled","budget_tokens":n}` for 4.x/3.7 |
| `output_config.effort` | adaptive only, if effort chosen | `anthropic.rs:805-807` | |
| `system[]` + `cache_control` on last host block | if any system text | `anthropic.rs:814-819`, `629-631` | two breakpoints max (systems + last tool) `809-836` |
| `tools[].{name,description,input_schema}` + `cache_control` on last | if non-empty | `anthropic.rs:820-836` | |
| `metadata.user_id` | **never** | absent | |
| `tool_choice` (`auto/any/tool`) | **never** | absent | cannot force a tool |
| `temperature`, `top_p`, `top_k`, `stop_sequences` | **never** | absent | |
| `anthropic-beta` header | **never** | `anthropic.rs:135-136` sends only `x-api-key` + hardcoded `anthropic-version: 2023-06-01` | no interleaved thinking, no 1M-context, no fine-grained tool streaming |
| `service_tier`, `container`, `mcp_servers` | **never** | absent | |

**Sampling is not configurable anywhere in the repo.** `grep -rn "temperature|top_p|top_k|stop_sequences|tool_choice|parallel_tool_calls|response_format|json_schema|service_tier|anthropic-beta" crates/` returns zero hits outside tests. `CompletionRequest` has exactly four fields (`provider.rs:173-179`), so the seam cannot carry one even if a caller wanted it.

---

## 2. Retry

| Property | Implementation | Evidence |
|---|---|---|
| Attempt cap | `MAX_ATTEMPTS = 3` | `openai.rs:144`, enforced in `retry_decision` `openai.rs:357-360` |
| Backoff | `500ms · 2^(attempt-1)`, ceiling 8 → 0.5s, 1s, 2s, 4s | `openai.rs:159-162` |
| Jitter | ±20% of the delay | `openai.rs:338-347`, applied at `openai.rs:373` (both the status path and the transport path `634`) |
| Retry-After | honoured, both delta-seconds and HTTP-date (IMF-fixdate / RFC 850 / asctime), capped 300s | `openai.rs:166-178`, `182-219` |
| Max wait tolerated | `MAX_RETRY_WAIT = 10s` — a longer server-directed wait is a refusal, not a retry | `openai.rs:141`, `367-372` |
| Retried statuses | 408, 425, 429, **all** 5xx | `openai.rs:154-156` |
| Not retried | 400/401/402/403/404/409/etc.; any credit/quota body; any 429 whose body names a spent window | `openai.rs:361-366`, `378-393`, `293-298` |
| Transport retried | timeout, connect, request-build | `openai.rs:496-498` |
| Notice surfaced | `ProviderEvent::Retrying{attempt,of,wait_ms,status}` → a Warn notice "retrying in 1.5s (attempt 1 of 3)" | `provider.rs:211-219`, `turn.rs:1524-1545` |
| Retry scope | **only** the initial `.send()`; once headers are out nothing is retried | `openai.rs:561-651` |

**Can a retry duplicate a tool call or duplicate streamed text? No.** The loop wraps only the request send; every retried branch happens before any body byte is parsed, and a broken body stream returns `ProviderTransient` immediately without replaying (`openai.rs:661-671`, `anthropic.rs:218-228`). This is structurally correct.

Caveats that are real but smaller:
- The `stream_options` strip-and-resend (`openai.rs:585-591`) `continue`s **before** consulting `retry_decision`, so it can produce a 4th wire attempt past `MAX_ATTEMPTS`.
- `.timeout(1800s)` covers the whole request including headers (`openai.rs:75-79`). A `send()` timeout after the server already accepted the request re-sends it: no transcript damage (no output was delivered), but the prompt can be billed twice.
- DNS/connect failures use the **same** 0.5/1/2s schedule as a 429. There is no separate long schedule for network errors (baseline has one). `retryable_transport` also lumps `is_request()` (a local build error that will fail identically) in with genuine transients (`openai.rs:496-498`).
- Jitter is derived from `SystemTime::now().subsec_nanos()` (`openai.rs:341-344`), not an RNG: parallel processes launched in the same instant can be correlated.

---

## 3. Failover

Three nested layers, built in `for_config` (`provider.rs:251-265`):

| Layer | Triggers on | Resets | Tells the user? | Evidence |
|---|---|---|---|---|
| `FallbackProvider` (same endpoint, `fallback_model`) | **any** error before the first real event | rewrites `request.model`, strips `Block::Reasoning` | **No** | `provider.rs:355-363`, `164-171`, `388-396` |
| `EndpointChainProvider` (`fallback_endpoints`) | **only** `VikramError::ProviderTransient` before first event | rewrites `request.model`, strips `Block::Reasoning` | **No** | `provider.rs:443-457`, `484-493` |
| `Retrying` notice | — | — | counts as *not* started, so it does not close the failover window | `provider.rs:381-385`, `479-482` |

What is correctly handled:
- Failover only **before** first output. A half-written answer is never continued under another model (`provider.rs:328-330`, `403-409`).
- Reasoning is stripped for the new model because a foreign thinking signature is a 400 (`provider.rs:160-171`, `356`, `448`).

What is wrong or missing:
- **`FallbackProvider` fires on any error**, including 401/402/403. A bad API key is therefore re-sent to the fallback model **with the same key**, fails identically, and the operator reads the *fallback's* error instead of "your key is wrong" (`provider.rs:388-396`).
- **Re-sanitization is only "drop Reasoning".** `max_output_tokens`, image blocks and tool schemas are not re-checked against the replacement model. Failover to a model without vision still sends images → 400 at the exact moment the user is already in a failure path (`provider.rs:355-363`, `443-457`).
- **The user is never told.** There is no `ProviderEvent::FailingOver` variant (`provider.rs:192-224`) and no notice emitted by either wrapper. A turn silently answers from a different (often cheaper/worse) model — cost and quality change with no trace in the UI or journal.
- `context_window()` reports the **primary's** window regardless of which model actually answered (`provider.rs:351-353`, `439-441`), so the context meter lies after a failover.
- `EndpointChainProvider::len()`/`is_empty()`/`as_any()` exist (`provider.rs:420-428`, `459-462`); `FallbackProvider` has no downcast hook, so a test cannot assert which layer fired.

---

## 4. Error classification — what is typed, what is sniffed

| Case | How it is detected | Evidence | Verdict |
|---|---|---|---|
| 429 / rate limit | status code | `openai.rs:154-156`, `retry_decision` `361-373` | Correct for *retry*, **wrong after retries** (below) |
| 5xx / overloaded | status code | `openai.rs:155` | Correct |
| Auth 401/403 | status code → words | `openai.rs:406-410`, `rejection` `anthropic.rs:616-625` | Correct |
| Credit/quota spent | **string sniffing**: 9 substrings incl. `"billing"`, `"no credit"`, `"payment required"` | `openai.rs:378-393` | Works, but `"billing"` alone will match any body mentioning billing |
| Quota **window** spent | string sniffing: `"free-models-per-day"`, `"per-day"`, `x-ratelimit-remaining == "0"` | `openai.rs:293-298` | Fragile; provider-specific |
| `stream_options` rejected | 400 **and** body names the field **and** body contains one of 5 refusal words | `openai.rs:303-315` | Good, narrow |
| Context overflow | **11-substring sniffing on the rendered error string**: `"context_length_exceeded"`, `"context length"`, `"maximum context"`, `"context window"`, `"too many tokens"`, `"prompt is too long"`, `"input is too long"`, `"reduce the length"`, `"exceeds the model"`, `"exceeds available"` | `runtime.rs:1348-1364` called from `turn.rs:1612-1630` | **Fragile and dangerous** — see below |
| Malformed stream | **not detected at all** | `openai.rs:1063`, `anthropic.rs:342` | See §6 |

### The two classification bugs that matter

**(a) A rate limit is a permanent rejection, which kills failover.**
```rust
// openai.rs:620-624
let _ = tx.send(Err(if billing || status.as_u16() == 429 {
    VikramError::ProviderRejected(text)
} else {
    VikramError::ProviderTransient(text)
}))
```
```rust
// anthropic.rs:618-624
let final_refusal = matches!(status.as_u16(), 402 | 429) || crate::openai::credit_exhausted(body);
if final_refusal { VikramError::ProviderRejected(text) } else { VikramError::ProviderTransient(text) }
```
```rust
// provider.rs:485-487 — the endpoint chain refuses to move on a Rejected
let transient = matches!(err, VikramError::ProviderTransient(_));
```
Consequence: a primary that is rate-limited after 3 attempts will **not** fail over to a configured backup endpoint — the single most common reason to configure a backup. Baseline treats rate-limit as a first-class case with a recovery action; Vikram treats it as the endpoint's final word.

**(b) In-stream errors throw the type away and are hardcoded non-retryable.**
```rust
// openai.rs:1067-1070 — code/type captured only into a sentence
if let Some(error) = value.get("error").filter(|v| !v.is_null()) {
    state.error = Some(summarize_stream_error(error));
```
```rust
// openai.rs:703-706 — and that sentence is always a permanent rejection
if let Some(text) = pending.error.take() {
    let _ = tx.send(Err(VikramError::ProviderRejected(text))).await;
```
```rust
// anthropic.rs:526-535 — Anthropic's typed `error.type` is read only for `.message`
"error" => { let msg = value.get("error").and_then(|e| e.get("message"))...; pending.error = Some(msg); }
```
So Anthropic's in-stream `overloaded_error` (529-class, plainly retryable) and `rate_limit_error`, and any in-band 429 from an OpenAI-compatible gateway, become **permanent, non-failover** failures with no retry.

**(c) `context_limit_error` is substring sniffing that can fire on a rate limit.**
`"too many tokens"` and `"exceeds available"` are not context-overflow phrases; TPM/rate-limit bodies use similar wording. When it fires, `turn.rs:1617-1630` **drops the oldest messages and retries** (max 2 times, `over_limit_retries < 2`). A rate-limit misread therefore silently deletes conversation from the live transcript (recoverable from the journal, per the notice text, but the model no longer sees it).

Any new provider whose wording is outside these 11 strings gets **no recovery at all** — the error is just shown. That is the documented behaviour for an unknown provider, and it fails closed: acceptable, but it means the ladder is a whitelist, not a taxonomy.

---

## 5. Token and cost accounting

| Question | Answer | Evidence |
|---|---|---|
| Where are tokens counted? | streamed text estimated per delta via `TokenMeter::estimate` | `turn.rs:1550` |
| Is provider usage trusted? | **Yes, and preferred.** `Finished{input,output}` overrides the estimate | `turn.rs:1604-1611`, `2266-2267` |
| Is the distinction recorded? | **Yes.** `measured: true` only when both halves were reported | `turn.rs:2277` |
| Persisted per session? | **Yes**, `store.record_usage(UsageRow{session,model,prompt_tokens,completion_tokens,total_tokens,measured})` | `turn.rs:2269-2278` |
| In-session counters? | `record_usage` → `record_reported` or `estimated_in/out` | `session.rs:591-606` |
| Estimator calibration | predicted vs charged compared every turn | `turn.rs:2260-2263` |
| **Cost in currency** | **Not computed anywhere.** No price table, no `usd`, no per-model rate | grep over `crates/` finds only prose ("pays a tenth of the input price", `anthropic.rs:628`) |
| **Session/turn budget cap** | **None.** No spend ceiling, no "stop when over $X" | grep: `budget` appears only for tool-output bytes, code-index tokens, verification attempts |

Two accounting holes even for tokens:
- Anthropic reports `cache_creation_input_tokens` and `cache_read_input_tokens`; only `input_tokens` is read (`anthropic.rs:349-354`), so a cached turn reports roughly 10× the real input cost implication — and cache savings are invisible.
- `output_tokens` is counted by estimating each delta **and** replaced by the provider figure only if reported; for Anthropic `output_tokens` arrives on `message_delta` (`anthropic.rs:510-513`) and is present at `Finished`, so this is fine — but a provider that reports only `prompt_tokens` leaves the estimate in place with no `measured` flag on that half.

---

## 6. Streaming robustness

| Failure mode | OpenAI behaviour | Anthropic behaviour | Verdict |
|---|---|---|---|
| Multi-byte UTF-8 split across chunks | incomplete tail held, decoded next chunk | same | ✅ Correct (`openai.rs:672-689`, `anthropic.rs:229-246`) |
| Unbounded line without `\n` | fails at `MAX_SSE_LINE_BYTES = 1 MiB` | same | ✅ Correct (`openai.rs:691-698`, `anthropic.rs:247-255`) |
| Final `data:` frame without trailing newline | flushed explicitly after the loop | same | ✅ Correct (`openai.rs:714-732`, `anthropic.rs:271-289`) |
| Tool call split across chunks | `ToolAccumulator.arguments.push_str` | `input_json_delta` → `tool.2.push_str` | ✅ Correct (`openai.rs:1147-1149`, `anthropic.rs:413-424`) |
| Two tool calls interleaved | `BTreeMap<usize>` keyed by `index` | `BTreeMap<u64>` keyed by content-block `index` | ✅ Correct (`openai.rs:1013`, `anthropic.rs:313`) |
| **Duplicate `index`** | second frame overwrites `id`/`name`, appends args | `content_block_start` **replaces** the entry: the earlier call is lost | ⚠️ Anthropic loses a call (`anthropic.rs:381`) |
| **Missing `index`** | falls back to the call's position in *that frame* → two index-less frames both land on `0` and their arguments **concatenate into one corrupt call** | n/a (`unwrap_or_default()` → 0, same class of risk) | ❌ Real bug (`openai.rs:1129-1135`) |
| Empty delta / empty text | skipped, no event emitted | skipped | ✅ Correct (`openai.rs:1122-1126`) |
| Mid-JSON break inside a `data:` line | `serde_json::from_str(data).ok()?` → **silently dropped frame** | same | ❌ No trace, no notice (`openai.rs:1063`, `anthropic.rs:342`) |
| Content block that never closes | `finish_pending` flushes calls; unparsable args → `ToolCallRejected` | same | ✅ Safe (`openai.rs:1194-1233`, `anthropic.rs:560-601`) |
| Truncated arguments (invalid JSON) | `ToolCallRejected` with a sentence the model reads; **never run** | same | ✅ Excellent (`openai.rs:1205-1221`) |
| Connection drops mid-stream | `ProviderTransient("stream interrupted: …")`, no replay | same | ✅ Correct (`openai.rs:661-671`) |
| **Stream ends cleanly without `[DONE]` / `message_stop`** | synthesizes `Finished{input:None,output:None}` → **a cut-off answer is committed as a complete one, no notice** | same | ❌ Silent truncation (`openai.rs:734-752`, `anthropic.rs:291-299`) |
| `finish_reason: length` / `stop_reason: max_tokens` | explicit truncation note + Warn notice + journal | same, via `TRUNCATION_MARKER` | ✅ Correct (`openai.rs:1165-1180`, `anthropic.rs:546-558`) |
| `content_filter` / `refusal` | note explaining withheld output | note + `REFUSAL_MARKER` | ✅ Correct |
| Reasoning blocks other than `thinking` (e.g. `redacted_thinking`) | n/a | falls into `_ => Some(vec![])` and is **dropped**, so it cannot be replayed next turn | ⚠️ `anthropic.rs:392`, `356-393` |

---

## 7. Model capability tables

| Table | Families recognised | Unknown model behaviour | Fail open/closed | Evidence |
|---|---|---|---|---|
| Anthropic thinking shape | 16 prefixes: `opus/sonnet/haiku 4/4-1/4-5/4-6/4-7/5`, `claude-3-7`, `fable`, `mythos` | `ThinkingSupport::None` — no `thinking` field | **closed** ✅ | `provider.rs:108-135` |
| OpenAI `reasoning_effort` | `o1`, `o3`, `o4`, `gpt-5` | no field sent | **closed** ✅ | `provider.rs:138-147` |
| `max_tokens` vs `max_completion_tokens` | same 4 prefixes | sends **`max_tokens`** | **open** ⚠️ | `openai.rs:849-855`, `876-880` |
| Vision | none — images always mapped | images sent anyway | **open** ❌ | `openai.rs:953-966`, `anthropic.rs:729-741` |
| Prompt caching | none — always on for `kind=anthropic` | 2 breakpoints sent regardless of model | **open** ⚠️ | `anthropic.rs:809-836` |
| Context window | **no table at all**; `context_window: None` default | no window known → no context metric / no compaction budget | **open** ❌ | `config.rs:669`, `provider.rs:232-234` |
| Structured outputs | none | never sent | n/a | — |

Two concrete defects in the tables:
- `o1-preview` and `o1-mini` **do not accept `reasoning_effort`**, but both match the `o1` prefix, so thinking-on with those models sends a field the endpoint 400s on (`provider.rs:138-147`).
- The prefix test is `family.starts_with(prefix)` on the last `/` segment (`provider.rs:151-158`), so `deepseek-r1-distill-o1` style routed names are not misread — good — but `gpt-5` matches `gpt-5-mini` *and* any future `gpt-5x`, which is a guess rather than a table entry.

`providers.rs` is **not** a capability table: it is a list of 8-ish endpoint presets (`id, name, kind, base_url, api_key_env, model, notes` — `providers.rs:15-34`). It carries no per-model facts.

`titling.rs` makes **zero network calls** (`grep -c "reqwest|http|await" = 0`): titles are heuristic, not a cheap-model call. Nothing to account for, but also no model-based summary fallback.

---

## 8. The ten worst gaps, ranked

### Correctness bugs

1. **In-stream provider errors are hardcoded non-retryable and lose their type.** Anthropic `overloaded_error`/`rate_limit_error` and in-band 429s from OpenAI-compatible gateways become permanent failures with no retry and no failover. `anthropic.rs:526-535` + `:260-263`; `openai.rs:1067-1070` + `:703-706`.
2. **A final 429 is `ProviderRejected`, which structurally disables endpoint failover** — the backup endpoint never gets the request that most needed it. `openai.rs:620-624`; `anthropic.rs:616-625`; `provider.rs:485-487`.
3. **A clean EOF without `[DONE]`/`message_stop` synthesizes `Finished{None,None}`** — a cut-off answer is committed, journalled and displayed as complete, with no truncation note. `openai.rs:734-752`; `anthropic.rs:291-299`.
4. **Tool calls with no `index` are merged into one corrupt call.** The fallback is the call's position within the current frame, so two index-less frames both resolve to `0` and their JSON arguments concatenate. `openai.rs:1129-1135`; `anthropic.rs:414-421`.
5. **Malformed SSE JSON is dropped in silence.** `serde_json::from_str(data).ok()?` loses a tool-call delta or the usage frame with no event, no notice, no log. `openai.rs:1063`; `anthropic.rs:342`.
6. **`FallbackProvider` retries on any error, including 401/402/403**, so a bad key is re-sent with the same key to the fallback model and the operator reads the wrong diagnosis. `provider.rs:388-396`.
7. **Failover does not re-sanitize for the new model beyond dropping `Reasoning`**: `max_output_tokens`, images and tool schemas are replayed unchecked, producing a 400 during recovery. `provider.rs:164-171`, `355-363`, `443-457`.
8. **`context_limit_error` is 11-substring sniffing that can fire on a rate limit** (`"too many tokens"`, `"exceeds available"`), and when it fires it **deletes the oldest transcript messages** and retries. `runtime.rs:1348-1364`; `turn.rs:1617-1630`.

### Missing niceties

9. **Almost the entire request surface is unauthorised**: no `temperature`, `top_p`, `top_k`, `stop`/`stop_sequences`, `tool_choice`, `parallel_tool_calls`, `response_format`/`json_schema`, `seed`, `metadata`/`user`, `service_tier`, or any `anthropic-beta` header — and `CompletionRequest` (`provider.rs:173-179`) has nowhere to put them. `openai.rs:868-903`; `anthropic.rs:671-838`.
10. **No cost model and no budget.** Tokens are measured, trusted, labelled `measured` and persisted per session (`turn.rs:2269-2278`) — genuinely good — but no USD price table exists anywhere in `crates/`, so spend is never shown, and there is no per-session or per-turn cap. Cache-creation/cache-read tokens are also ignored (`anthropic.rs:349-354`).

### Also worth fixing (below the top ten)

- Retry loop is **copied** between `openai.rs:561-651` and `anthropic.rs:130-208`; they will drift.
- No separate long schedule for DNS/network failures; `is_request()` retried although it cannot succeed.
- `stream_options` strip-and-resend can exceed `MAX_ATTEMPTS` by one (`openai.rs:585-591`).
- Failover is completely silent to the user (`provider.rs:192-224` has no variant for it).
- `context_window()` reports the primary's window after a failover (`provider.rs:351-353`, `439-441`).
- `o1-preview`/`o1-mini` get a `reasoning_effort` they reject (`provider.rs:138-147`).
- Anthropic sends `x-api-key: ""` unconditionally for keyless endpoints (`anthropic.rs:135`).
- `"billing"` as a credit-exhaustion needle will match unrelated bodies (`openai.rs:388`).

### What is already better than the baseline

- Pre-output retry safety is **exact**: no retried branch can replay output, and a `Retrying` notice deliberately does not close the failover window (`provider.rs:381-385`, `479-482`).
- `ToolCallRejected` — an unparsable tool call is put in the transcript and answered with a failed result instead of being run on a guess or quoted as assistant speech (`openai.rs:1205-1221`, `anthropic.rs:478-495`). This is a genuinely good idea the baseline list does not mention.
- Reasoning is stripped on model switch precisely because a foreign signature is a 400 (`provider.rs:160-171`).
- Anthropic cache breakpoints are placed on the **end of the stable prefix**, not the end of everything (`anthropic.rs:672-677`, `809-836`).
- `measured` vs estimated token accounting with per-turn estimator calibration (`turn.rs:2259-2278`).
