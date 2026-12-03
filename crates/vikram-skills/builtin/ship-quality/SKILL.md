---
name: ship-quality
description: Use when asked to build or change a user-facing artifact — app, game, dashboard, site, tool, script — so the deliverable matches its audience, is verified by actually running and experiencing it, and is self-reviewed before claiming done.
license: MIT
vikram:
  version: 0.1.0
  categories:
    - engineering
  tags:
    - quality
    - verification
    - planning
  activation: suggested
---

# Ship quality

A deliverable is not done when the code exists. It is done when the person who asked for it
could use it. AI agents can drive a terminal game; humans cannot. Choose for humans.

## Before the first edit

1. Name the audience and the platform. "Build me a game" means a person sitting in front of a
   screen — a browser page or native app — not a TUI, unless the operator asked for terminal.
   When the artifact's shape is ambiguous (game, dashboard, tool, CLI), ask ONE focused
   `ask_user` question covering platform and what "done" looks like, then proceed. Do not
   guess the expensive part.
2. Pick the simplest stack that serves the audience, not the fastest one for you. A static
   HTML/JS page served locally beats a Rust binary nobody can launch. Prefer what the user
   can open, not what impresses a benchmark.
3. Write the plan with `update_plan` before acting: steps, the check that proves each step,
   and the final acceptance check. Keep it current.

## While building

- Follow existing project conventions. Read before you write.
- After each meaningful change, run the narrowest check that would fail if you were wrong:
  one test, one command, one assertion — not just "it compiles".

## Before claiming done

1. Experience the result like the user will. Serve the app and open it (`browser.open`,
   `browser.screenshot`), run the game headless or screenshot it, read the rendered output.
   If you cannot experience it, say exactly what you could not check.
2. Self-review the diff against the original request: did you build what was asked, on the
   right platform, at a quality bar a human would accept? Name what you did NOT verify.
3. Fix what the review finds, re-run the check, then report: what was delivered, the platform,
   how to run it, and the evidence (command output, screenshot description, test result).

## Red flags that mean you are not done

- You chose terminal/CLI for something a human is meant to look at or play.
- You have not run or opened the thing you built.
- Your proof is "it compiles" or "the code looks right".
- The plan has unchecked steps and you are stopping anyway.
