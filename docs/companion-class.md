# The companion class — what we are actually building

**Partial** — the components named below are real code and were checked one by one, but the class itself (a voice-first assistant that acts unasked, remembers a life, and keeps one personality) is a target: there is no presence session, no wake word, no speaker identification and no proactive turn into a designated conversation.
> Verified against `101895d` on 2026-11-27.

This document exists because "AI assistant" is used for five different things, and a project
that confuses them builds the wrong one. Everything below is either quoted from a primary
source (link given), read from this repository (crate or file given), or marked **unverified**.

Legend: **quoted** = primary source, linked. **repo** = read in this workspace. **unverified** =
no evidence; treated as unknown, never as fact.

---

## 1. What exists (repo evidence)

| Companion property | Where it lives | State, as of `101895d` |
|---|---|---|
| Memory | `crates/vikram-store` — SQLite, per user/profile/entity isolation, hybrid recall; scopes `user:` / `project:` / `session:` / `hive:` in `crates/vikram-runtime/src/memory.rs` | **built** |
| Personality continuity | `SOUL.md` / `INSTRUCTIONS.md` context files (`crates/vikram-runtime/src/context.rs`, `config.rs`); consistency measured by `vikram bench personality` (`crates/vikram-bench/src/personality.rs`, wired at `crates/vikram-cli/src/bench.rs:22`) | **built** |
| Hands | `crates/vikram-skills`, `crates/vikram-mcp`, runtime tool exec, browser + computer use (`crates/vikram-runtime/src/tools/`, `computer.rs`) | **built** |
| Safety | `crates/vikram-policy` — permission-based, non-widenable floor; `crates/vikram-sandbox` | **built** |
| Liveness states | `crates/vikram-daemon/src/presence.rs` — `Liveness::{Awake, Dozing, Asleep}` stored in `daemon_state`, audited on every change; `vikram daemon presence\|sleep\|doze\|wake`; TUI `/presence`, `/sleep`, `/doze`, `/wake` | **built** |
| Presence session ("talk to Vikram" resolves everywhere) | none — no config key, no resolver | **missing** |
| Reach across platforms | `crates/vikram-gateway/src/platforms/` — **28** platform modules, not 27 | **built (28 adapters)** |
| Desktop presence | `crates/vikram-companion` renderer + `crates/vikram-companion-overlay` layer-shell surface; fed by the in-process bus for `vikram companion`, by `vikram link serve` for the TUI-owned child | **built (Linux/Wayland only)** |
| Proactivity | `crates/vikram-daemon`: cron **and** event triggers (`on <trigger>`), EventBus, `daemon_events` dedup, quiet hours, `daemon_audit` (`triggers.rs`, `cron.rs`, `daemon.rs`) | **built (scheduled + event-driven)** |
| Self-evaluation / improvement | `crates/vikram-evolution` — experience → reflection → gated proposals → verify | **partial: operator-gated; `lib.rs` is 252 lines of staging, not a self-editing loop** |
| Voice | `crates/vikram-voice` — `cpal` 0.18 capture (feature `pipewire`), `wavo` 0.6 GGUF whisper on wgpu, piper/espeak-ng synthesis, live captions, sentence streaming, `tts_language` | **built (not interruptible: the mic is closed while speaking)** |
| Always-on / wake-free | `/voice` hands-free mode and `Ctrl+G` dictation; no wake word | **partial (a mode, not a listening presence)** |
| Speaker identification | none | **missing** |
| Environment awareness (screen, apps, time, place) | computer-use + code index, on demand only | **partial** |
| Relationship model | `relations` + `relation_facts` injected as `known_relations` (10 closest, `crates/vikram-runtime/src/runtime.rs:1570`); `USER.md`; dialectic store | **built (no mood model)** |

Two corrections to the earlier version of this table, both caught in this pass:

- **`projects` is not part of the relationship model.** The `projects` table in `vikram-store`
  (`id`, `name`, `path`, `status`, `created_ms`, `updated_ms`) holds workspace directories. Nothing
  about a user's projects-by-relationship reaches the prompt; only `list_relations` does.
- **Liveness is not the presence session.** Awake/dozing/asleep is a durable operator-set switch
  that decides whether the daemon starts work and whether non-urgent reports may be delivered
  (`Presence::starts_work`, `Presence::speaks`). It is not "the runtime is up" and not "this is the
  one conversation every surface shares".

The honest summary: **VIKRAM has both halves in some form** — memory, policy, tools, gateway,
evolution on the backbone side; voice I/O, liveness switches and a relationship table on the
human-facing side. What separates it from the filmed assistant is not a missing organ but
unfinished ones: voice that cannot be interrupted by speech, presence without a wake word or a
speaker model, no single presence session, and an improvement loop whose self-editing is still
operator-gated.

## 2. What works end to end

- A typed or spoken turn reaches a real model with tools, under the policy gate, with durable memory.
- The daemon runs a cron schedule **and** event-triggered jobs, holds reports outside quiet hours,
  audits every decision, and can be told to doze or sleep.
- The desktop sphere renders, drags, pins and animates real runtime events on Wayland.
- `vikram bench personality` scores style consistency deterministically and offline.
- Relationships persist and are injected before a turn.

## 3. What is partial, and where it stops

1. **Interruptible voice.** ASR in, TTS out, and the mic stays open while it speaks so a word stops
   it. Today the worker deliberately never listens while speaking
   (`crates/vikram-cli/src/terminal.rs:510-515`) and playback stops only when a *typed* turn is
   submitted (`terminal.rs:191-193`). Without barge-in it is a CLI with a speaker.
2. **Presence session.** Design only — see `docs/always-on.md` §2.1.
3. **Speaker identification.** Missing.
4. **Semantic verification** (P0 in `CONTINUE.md`) — the difference between "tests pass" and "the
   feature exists".
5. **Always-on session** — a resident process that keeps working memory warm instead of paying cold
   start every turn.

## 4. Design: the class we are aiming at (intent, not behaviour)

Everything in this section is rationale and a target. It is not a description of the tree.

### 4.1 The five things

#### LLM — a model, not a product

A parameterised autoregressive distribution over token sequences:

```
P(w₁..T | W₀) = ∏ P(wₜ | w₁..t−1, W₀)
```

Trained on next-token cross-entropy. Chat behaviour, refusals, tool calls and reasoning traces
are post-training on top of that one objective.

- **Stateless.** "The Messages API can be used for either single queries or stateless
  multi-turn conversations." — [Anthropic, Messages API](https://platform.claude.com/docs/en/api/messages)
- **Context is working memory, not knowledge, and it degrades.** "As token count grows, accuracy
  and recall degrade, a phenomenon known as context rot." — [Anthropic, context windows](https://platform.claude.com/docs/en/build-with-claude/context-windows).
  Information in the middle of a long context is recalled worst — [Lost in the Middle](https://arxiv.org/abs/2307.03172).
- **Hallucination is structural.** "Language models hallucinate because the training and evaluation
  procedures reward guessing over acknowledging uncertainty." — [arXiv 2509.04664](https://arxiv.org/abs/2509.04664).
  It is engineered around with grounding and verification, not prompted away.
- **"Just next-token prediction" understates it.** Preference tuning alone put a 1.3B model above
  175B GPT-3 in human preference — [InstructGPT](https://arxiv.org/abs/2203.02155).

#### Chatbot — a modality

> "A chatbot is a software application that communicates with people through text or voice."
> "Traditional chatbots follow predefined rules, decision trees and scripted conversation flows."
> — [IBM](https://www.ibm.com/think/topics/chatbots)

The decisive line:

> "These chatbots are a modality whereas agency is a technological framework."
> — [IBM, AI agents](https://www.ibm.com/think/topics/ai-agents)

A chatbot is a *shape of interaction*. It says nothing about what is inside. "Chatbot or LLM" is
therefore a malformed question: one is the mouth, the other is the brain.

#### AI agent — an architecture, and vendors disagree on the boundary

| Source | Definition | Dividing line |
|---|---|---|
| **Anthropic** | "Workflows are systems where LLMs and tools are orchestrated through predefined code paths. Agents are systems where LLMs dynamically direct their own processes and tool usage." ([building effective agents](https://www.anthropic.com/engineering/building-effective-agents)) | Who controls the loop |
| **OpenAI** | "Agents are systems that independently accomplish tasks on your behalf." Explicitly excludes "simple chatbots, single-turn LLMs". ([practical guide to agents](https://cdn.openai.com/business-guides-and-resources/a-practical-guide-to-building-agents.pdf)) | Task completion, not conversation |
| **Google** | "An application that attempts to achieve a goal by observing the world and acting upon it using the tools that it has at its disposal." ([agents whitepaper](https://www.kaggle.com/whitepaper-agents)) | Autonomy + observation |
| **IBM** | "A system that autonomously performs tasks by designing workflows with available tools." ([AI agents](https://www.ibm.com/think/topics/ai-agents)) | Tool-driven autonomy |
| **Microsoft AutoGen** | "A software entity that communicates via messages, maintains its own state, and performs actions." | Does not even require an LLM |

Useful negative definition, IBM: **"Nonagentic AI chatbots are ones without available tools, memory
or reasoning."** Three missing things — a checklist.

**No vendor definition requires proactivity.** Google comes closest ("can act independently"), but
none defines an agent as acting *unasked*. The proactivity requirement is ours, and it is an
additional axis no framework ships.

#### Alexa-class — a deterministic pipeline

Amazon's own stage description: wake word → ASR ("speech is streamed to the Alexa service in the
cloud") → NLU ("Alexa recognizes that this request represents the `OneshotTideIntent` intent") →
slot filling → skill dispatch → TTS. ([Alexa interaction model](https://developer.amazon.com/en-US/docs/alexa/custom-skills/understanding-custom-skills.html))

The cost is explicit: "There can be a many-to-one mapping of utterances to intents because the model
must define every way a user might communicate the same request." Coverage is bounded by what
someone wrote down. That is the strength (deterministic, near-zero hallucination, low latency) and
the weakness (brittle to phrasing).

**Alexa+ (Feb 2025)** is "our next-generation assistant powered by generative AI". What changed is
the *response layer*. What stayed is the *device-control substrate*. Google made the same
substitution: Gemini for Home "replaces the Google Assistant on speakers and displays". So
Alexa+ is an LLM chatbot wearing an Alexa-class body; the remaining constraint is the deterministic
device layer, not the model.

IBM's tell for the whole industry shift: Watson renamed the unit of work from **intent** to
**action** — "an action represents a discrete outcome you want your assistant to accomplish."

#### The film assistant — a character, not a specification

Verified from the films:

- **He is explicitly not a person.** In *Age of Ultron*, Tony calls him "a UI"; he says to
  Ultron: **"I am a program. I am without form."**
- **He has no permission model.** He reroutes Tony unasked, flies the suit, pulls him off the
  seafloor, runs offensive cyber operations. Irreversible real-world state, zero confirmation.
- **He does not self-improve.** No film shows learning or self-modification; *Age of Ultron* states
  the opposite — "our sentience integration trials have been unsuccessful."
- **There is no architecture literature.** Published papers using the name are student clone
  projects. Any architecture claiming that name online is unvetted.

The film is from 2008-2010 and guessed the *interface* wrong (holograms; phones won). It guessed the
*relationship* right. We take the relationship, not the interface.

### 4.2 The layer model

These are not five alternatives. They stack:

```
LLM         → the engine          (stateless function)
Agent       → engine + tools + loop + memory   (the architecture)
Chatbot     → a mouth             (the modality)
Alexa-class → ears + mouth + a phone book of skills   (the product)
Companion   → all of it + standing authority + lifelong memory + judgement + presence
```

### 4.3 Side by side

| Property | LLM | Chatbot | Agent | Alexa-class | Film assistant | VIKRAM target |
|---|---|---|---|---|---|---|
| Remembers you across months | no | usually no | partial | limited | yes | **yes** |
| Has tools / hands | no | no | yes | fixed skill list | yes | **yes** |
| Decides its own steps | no | no | yes | no | yes | **yes** |
| Acts without being asked | no | no | no | no | yes | **yes** |
| Consistent personality | no | scripted | prompt-only | fixed persona | yes | **yes** |
| Permission model | n/a | n/a | yes | yes | **no** | **yes (stricter than film)** |
| Learns from its own work | no | no | rare | no | no | **yes** |
| Voice-first | n/a | often | rarely | yes | yes | **yes** |
| Presence beyond one window | no | no | no | yes (devices) | yes | **yes (gateway)** |

### 4.4 What "companion-class" means here

One sentence:

> **A voice-first AI that knows you as a person, remembers your life, and acts on your behalf
> without being briefed — with a personality that stays the same and judgement of its own.**

The nine core properties, as acceptance criteria:

| # | Property | Plain meaning | Status in the tree |
|---|---|---|---|
| 1 | Memory | Remembers you, your history, your preferences | built |
| 2 | Personality | Same tone, same values, every time | built + measured |
| 3 | Context understanding | Knows what is going on without being told | partial |
| 4 | Acts without asking | Does the job instead of interrogating first | partial (triggers, not turns in a presence session) |
| 5 | Own judgement | Can disagree, warn, refuse | built (policy + persona) |
| 6 | Real tasks | Actually touches files, apps, devices, APIs | built |
| 7 | Self-check | Reviews its own work, fixes mistakes | partial (operator-gated) |
| 8 | Friend/family feel | Relationship, not a service | intent |
| 9 | Voice | Talks; no floating screens | built, not interruptible |

Four of these carry the whole thing: **memory, hands, personality, safety**. The rest makes it nicer.

**Deliberately excluded:** holograms (interface guess that lost to phones), a literal soul, and
unbounded self-modification. All three are film-only or dangerous.

**Deliberately added, against the film:** scoped permissions, audit log, undo, kill switch,
confirmation on irreversible actions. The film assistant has none of these; copying him exactly would
be negligent.

The nine above are the acceptance criteria. There is no separate 55-item specification in this repo
— `docs/concepts.md` does not contain one.

## 5. Build order

1. **Interruptible voice** — the mic stays open while it speaks.
2. **Presence session** — one durable conversation every surface resolves to.
3. **Proactive turns** — triggers already fire; they do not yet land in a presence session.
4. **Speaker identification** — who is talking.
5. **Semantic verification** — P0 in `CONTINUE.md`.

Sequencing rationale: voice and relationship are what make it feel like a companion; proactivity
without them is noise; proactivity without policy is dangerous, and policy is already built.

## 6. What we refuse to claim

- That VIKRAM is the film's assistant. It is aiming at the class; the class is defined above.
- That any benchmark here proves assistant quality. Agent benchmarks measure task success:
  OSWorld human 72.4% vs best agent 12.2%; WebArena 78.2% vs 14.4%; GAIA 92% vs 15%;
  τ-bench pass^8 below 25% in retail. Delegated authority inherits that failure rate, which is
  exactly why the permission floor is not negotiable.
- That the film supplies an architecture. It supplies a target.
- That this is production software. It is a working tree with 34 crates and a long P0 list.

## 7. Sources

Primary, linked above: Anthropic (Messages API, context windows, building effective agents),
OpenAI (practical guide to agents), Google (agents whitepaper), IBM (chatbots, AI agents,
watsonx Assistant), Amazon (Alexa interaction model, Alexa+ announcement), Apple (Private Cloud
Compute), HuggingFace (how-to-generate), arXiv (InstructGPT 2203.02155, Lost in the Middle
2307.03172, hallucination 2509.04664), Chroma (context rot).

Film canon: *Iron Man* (2008), *Iron Man 2* (2010), *The Avengers* (2012), *Iron Man 3* (2013),
*Avengers: Age of Ultron* (2015).
