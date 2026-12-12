//! The descriptions the model is actually sent, and the bridge to the deferred catalogue.
//!
//! A tool's `spec()` says what it is; this module says how to use it. The refinement table is
//! central because the shipped catalogue is assembled by many files and the one thing a caller
//! gets wrong is a property of the *set*, not of any single tool: `fs.edit` when `fs.write` was
//! meant, a rewrite that forgot the rest of the file, a foreground `shell.run` where a detached
//! process or a stdin prompt was meant. The table only
//! rewrites prose — names, types, enums and required lists pass through untouched, because those
//! are the wire contract.
//!
//! `tools.search` closes the other half of the bargain: a family that is not in the request is
//! still callable if the model names it, and discovery makes it stay callable for the session. It
//! reads the whole registry, not the admitted part of it, so a family nothing ever advertises — the
//! `Meta` tools — is still findable by name and by purpose.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

/// One tool's prose: the whole description and the parameter descriptions that were missing.
struct Refinement {
    name: &'static str,
    description: &'static str,
    params: &'static [(&'static str, &'static str)],
}

const REFINEMENTS: &[Refinement] = &[
    Refinement {
        name: "fs.read",
        description: "Read a text file in the workspace, one numbered line per line; page with \
                      `offset`/`limit`, because the default stops at 2000 lines, or set `tail` \
                      for the last `limit` lines (`tail` and `offset` are mutually exclusive). \
                      Use `fs.glob` when you know only a name's shape; a binary is refused, not \
                      decoded.",
        params: &[
            ("path", "file to read, relative to the workspace root"),
            (
                "offset",
                "1-based line to start from; numbers stay absolute; not with `tail`",
            ),
            ("limit", "maximum lines to return (default 2000)"),
            (
                "tail",
                "read the last `limit` lines instead of a window from `offset`",
            ),
        ],
    },
    Refinement {
        name: "fs.write",
        description: "Create or overwrite a whole text file, creating parent directories. Use \
                      `fs.edit` to change part of an existing file: here, whatever you omit is \
                      deleted. To append rather than replace, find `fs.append` via \
                      `tools.search`.",
        params: &[
            ("path", "file to write, relative to the workspace root"),
            (
                "content",
                "the complete contents; this replaces the file, it does not append",
            ),
        ],
    },
    Refinement {
        name: "fs.edit",
        description: "Replace an exact substring in a file and change nothing else. `old_string` \
                      must occur exactly once — include context to make it unique — unless \
                      `replace_all` is set; a non-unique match is refused and the file is \
                      untouched. An exact match that is not found is retried ignoring \
                      leading/trailing whitespace and CRLF.",
        params: &[
            ("path", "file to edit, relative to the workspace root"),
            (
                "old_string",
                "exact text to replace; it must appear exactly once unless `replace_all`",
            ),
            (
                "new_string",
                "text to put in its place; empty deletes the match",
            ),
            (
                "replace_all",
                "replace every occurrence instead of requiring a unique match",
            ),
        ],
    },
    Refinement {
        name: "fs.patch",
        description: "Apply a unified diff across one or more files atomically: every hunk must \
                      match and no file is written unless all of them do. `dry_run` previews the \
                      result without writing. For a single exact replacement use `fs.edit`; for a \
                      whole file use `fs.write`.",
        params: &[
            ("patch", "the unified diff to apply"),
            (
                "dry_run",
                "check every hunk and report without writing anything",
            ),
        ],
    },
    Refinement {
        name: "fs.list",
        description: "List one directory inside the workspace, marking directories with `/`. It \
                      does not recurse and skips `.git`/`target`: use `fs.glob` for a pattern \
                      across the tree.",
        params: &[(
            "path",
            "directory to list (default `.`), relative to the workspace root",
        )],
    },
    Refinement {
        name: "fs.glob",
        description: "Find files by path pattern across the workspace (`**/*.rs`), newest first. \
                      Use it when you know the shape of a name but not its directory; `search.text` \
                      needs contents to match, this needs only a path.",
        params: &[
            ("pattern", "glob to match, relative to the workspace root"),
            (
                "max_results",
                "maximum paths to return (default 200, cap 1000)",
            ),
        ],
    },
    Refinement {
        name: "search.text",
        description: "Search workspace files for text, ripgrep-style: respects `.gitignore`, skips \
                      binaries, prints `path:line:column: text`. Use it to find every mention of a \
                      symbol before editing; `fs.glob` finds a file by name instead.",
        params: &[
            ("query", "text to find, or a pattern when `is_regex` is set"),
            ("is_regex", "treat `query` as a regex, not literal text"),
            ("case_sensitive", "match case"),
            ("glob", "only search files matching this glob"),
            ("context_lines", "context lines around each match"),
            ("max_results", "cap on matches (hard cap 500)"),
            ("path", "file or directory to search (default `.`)"),
        ],
    },
    Refinement {
        name: "shell.run",
        description: "Run one shell command in the workspace and return stdout and stderr; \
                      foreground by default with a bounded `timeout_ms`. `background=true` \
                      returns the pid and a log path for a detached ad hoc command — poll the \
                      log instead of waiting. `stdin` feeds a one-shot prompt. `escalate` is a \
                      per-call sandbox grant the operator approves. Use `verify` for build+test \
                      proof, `process.start` when the job needs lifecycle control \
                      (signal/restart), `terminal` for an interactive PTY, and `terminal.exec` \
                      for docker/ssh.",
        params: &[
            ("command", "the command line; it runs in the workspace root"),
            (
                "timeout_ms",
                "kill a foreground command after this many milliseconds",
            ),
            (
                "stdin",
                "text fed to the command's standard input; closed when absent",
            ),
            (
                "background",
                "start detached and return the pid and log path instead of waiting",
            ),
            (
                "escalate",
                "one sandbox grant for this command only: `network`, `read:<path>`, or `write:<path>`",
            ),
        ],
    },
    Refinement {
        name: "web.search",
        description: "Search the web and return result snippets. Use `research` when a question \
                      needs several searches merged; snippets are truncated, so fetch before \
                      quoting.",
        params: &[
            ("query", "what to search for, in natural language"),
            ("limit", "maximum results to return (default 5)"),
        ],
    },
    Refinement {
        name: "memory.save",
        description: "Persist a key/value pair to durable memory. Use it for a fact worth having in \
                      a later session — a preference, a path, a decision — not this turn's scratch \
                      work; `memory.search` reads it back.",
        params: &[
            (
                "key",
                "name to store it under; saving the same key again replaces it",
            ),
            (
                "value",
                "what to remember, written so it stands with no conversation around it",
            ),
            (
                "scope",
                "whose memory: omit for this bot or the global scope",
            ),
        ],
    },
    Refinement {
        name: "memory.search",
        description: "Search durable memory by substring. Look here before asking for something \
                      the user may already have said; `session.search` finds whole past \
                      conversations instead of stored facts.",
        params: &[
            ("query", "text to look for inside stored keys and values"),
            (
                "scope",
                "whose memory to read: omit for this bot or the global scope",
            ),
        ],
    },
    Refinement {
        name: "spawn_worker",
        description: "Start a background worker on a typed brief and return its id; read the \
                      result with `worker.collect`. It cannot see this session, so the brief must \
                      stand alone. Use it for work that is separable, not for what needs this talk. \
                      `worker.status`/`worker.list` watch it, `worker.resume` continues a partial \
                      one, `worker.stop` ends a stuck one. Optional `preset` (`explore`|`plan`|\
                      `verify`) fills empty tool_allowlist/boundary/output_format/\
                      acceptance_criteria with registry-derived read-only defaults (verify also \
                      allows shell.run/verify/build.run/test.run); unknown names are refused.",
        params: &[
            (
                "objective",
                "the one job it must finish, as a result not a topic",
            ),
            (
                "output_format",
                "the shape its answer must take; that is all you see",
            ),
            (
                "tool_allowlist",
                "tools it may call; anything else is refused",
            ),
            ("file_scope", "absolute subtrees it may touch"),
            ("boundary", "what it must never do"),
            ("model", "model it runs on; omit to inherit"),
            ("effort", "reasoning effort; omit to inherit"),
            (
                "acceptance_criteria",
                "what done means beyond the objective; rendered into its brief",
            ),
            (
                "verify_command",
                "shell check the runtime runs after it reports done; non-zero resumes it once with the output, then degrades",
            ),
            ("max_turns", "turn budget before it is marked partial"),
            (
                "preset",
                "role preset filling absent fields: explore/plan read-only, verify adds \
                 shell.run/verify/build/test with a PASS/FAIL verdict; explicit fields win",
            ),
        ],
    },
    Refinement {
        name: "git",
        description: "Run one read-only git subcommand (`status`, `diff`, `log`, `branch`, `show`) \
                      to see what changed before editing or find the commit behind a line. For \
                      writes, prefer the matching `git.*` tool via `tools.search` — those carry \
                      the correct permission and hook semantics, and `git.push` is network-gated. \
                      Use `shell.run` only for git operations no dedicated tool covers.",
        params: &[
            ("subcommand", "the read-only subcommand to run"),
            (
                "staged",
                "with `diff`, compare the index instead of the working tree",
            ),
            ("commit", "commit or ref to show; required for `show`"),
        ],
    },
    Refinement {
        name: "verify",
        description: "Run the build and tests for this change and report pass or fail per step, \
                      naming the files to repair. It proves nothing unless you say what the change \
                      must contain: declare `expect` and/or `expected_changes`.",
        params: &[
            ("strict", "default true: an unmet expectation fails the run"),
            (
                "max_attempts",
                "attempts the loop may run (default 1, cap 10)",
            ),
            (
                "expected_changes",
                "workspace-relative paths the change must have modified",
            ),
            (
                "expect",
                "substrings the changed files' new content must contain",
            ),
        ],
    },
    // The three trackers overlap, and a model given all three picks at random. Each says which
    // question it answers, so the choice is a fact about the work rather than a coin toss.
    Refinement {
        name: "update_plan",
        description: "Replace this session's step list: the checklist the operator watches for \
                      the turn you are in. Send every step each time. For an item that must outlive \
                      the turn use `task`; for work another session claims, `kanban.*`.",
        params: &[("steps", "the whole plan, in order")],
    },
    Refinement {
        name: "task",
        description: "Create, list or update one task persisted in `$VIKRAM_HOME/tasks.json`: a \
                      durable item that outlives this turn. Use `update_plan` for the steps of the \
                      turn you are in, and `kanban.*` for work a session or bot claims and reports.",
        params: &[
            ("action", "create, list, or update one task"),
            ("title", "what the task is, for `create`"),
            (
                "description",
                "the detail someone else would need, for `create`",
            ),
            ("id", "the task to change, for `update`"),
            ("status", "where it stands after this call"),
        ],
    },
    Refinement {
        name: "kanban.create",
        description: "Put a card on the durable board that sessions and bots claim from. With no \
                      `depends_on` it is `ready` work a session claims with `kanban.claim`; with \
                      dependencies it stays `todo` until they are `done`. Use it for work \
                      dispatched across sessions — the turn's own checklist is `update_plan` and a \
                      single durable item is `task`.",
        params: &[],
    },
    Refinement {
        name: "kanban.list",
        description: "List cards on the durable board, optionally filtered by status or assignee. \
                      This is the queue other sessions are working from; the turn's own steps are \
                      `update_plan`.",
        params: &[],
    },
    Refinement {
        name: "kanban.claim",
        description: "Claim a `ready` card for this session or bot so no other session takes it, \
                      then report on it with `kanban.update`. Use it for work that was dispatched \
                      here — not for the steps of the turn you are in, which are `update_plan`.",
        params: &[],
    },
    Refinement {
        name: "kanban.update",
        description: "Report where a claimed card stands: `running` to `review`, `done`, `failed` or \
                      back to `ready`; `review` to `done` or `failed`; `failed` may retry via \
                      `ready`. Notes are appended for whoever picks it up next. The turn's own \
                      progress is `update_plan`, not this.",
        params: &[],
    },
    Refinement {
        name: "kanban.show",
        description: "Show one card in full: status, assignee, claiming session, notes and history. \
                      Read it before claiming or reporting, so the board stays the record of what \
                      actually happened.",
        params: &[],
    },
    Refinement {
        name: "ticket.create",
        description: "Open a ticket — the shared multi-agent work record several agents \
                      coordinate through (participants, assignments, a message journal). Use it \
                      for work more than one agent works on; a solo queue item a session claims \
                      and finishes is `kanban.*`. You become the owner and may post with \
                      `ticket.message`.",
        params: &[],
    },
    Refinement {
        name: "ticket.list",
        description: "List tickets — the shared work record other agents coordinate on — \
                      optionally filtered by status or kind. For the claimable work queue use \
                      `kanban.list` instead.",
        params: &[],
    },
    Refinement {
        name: "ticket.show",
        description: "Show one ticket in full: row fields, participants and the last messages \
                      its visibility rules let you read. Read before posting so the journal stays \
                      the record of what actually happened.",
        params: &[],
    },
    Refinement {
        name: "ticket.message",
        description: "Post a message to a ticket's journal as this session's identity. Only the \
                      owner and write-capable participants may post — the manager refuses anyone \
                      else, and `visibility: internal` needs admin. This is how agents coordinate \
                      on a ticket; it is not the turn's reply to the user.",
        params: &[],
    },
    Refinement {
        name: "ticket.add_participant",
        description: "Add a participant to a ticket — the shared multi-agent record — so \
                      another agent, bot or user can read, post and be assigned work on it. Only \
                      the ticket owner and admin participants may staff it; a member with write \
                      access can post but not add anyone. New members default to read+write, no \
                      admin.",
        params: &[
            ("id", "the ticket id"),
            (
                "key",
                "participant key, e.g. `bot:name` or an agent name — the same key space ticket.show prints",
            ),
            (
                "kind",
                "participant kind: agent (default), bot, user, hive_member",
            ),
            (
                "role",
                "label for the role, e.g. member or reviewer; `member` when omitted",
            ),
            ("can_read", "may read the journal (default true)"),
            (
                "can_write",
                "may post messages and take assignments (default true)",
            ),
            (
                "can_admin",
                "may staff the ticket and post internal notes (default false)",
            ),
        ],
    },
    Refinement {
        name: "ticket.remove_participant",
        description: "Remove a participant from a ticket. Only the owner and admin participants \
                      may staff it, and the ticket owner cannot be removed — their key is what \
                      ownership and admin checks resolve against.",
        params: &[
            ("id", "the ticket id"),
            ("key", "participant key to remove, as ticket.show prints it"),
        ],
    },
    Refinement {
        name: "ticket.assign",
        description: "Assign work on a ticket to a participant — the unit of staffed work \
                      several agents divide a ticket into. Only the owner and admin participants \
                      may create assignments; the assignee should already be a participant \
                      (`ticket.add_participant`) or the assignment points at a key nobody can \
                      claim. `assignee` is optional: omit it and recorded outcomes pick the \
                      eligible participant with the best success rate for `category` (the \
                      ticket's `kind` by default) — only when one clears the sample bar, \
                      otherwise pass `assignee` explicitly. Creating one moves an `open` ticket \
                      to `in_progress`.",
        params: &[
            ("id", "the ticket id"),
            (
                "assignee",
                "participant key the work is assigned to, in the ticket's key space; omit to \
                 route by recorded outcomes",
            ),
            ("title", "what this piece of work is"),
            ("description", "the brief the assignee reads"),
            (
                "kind",
                "the assignee's participant kind: agent (default), bot, user, hive_member; \
                 ignored when `assignee` is omitted",
            ),
            (
                "category",
                "routing category for recorded outcomes; the ticket's `kind` when omitted",
            ),
        ],
    },
    Refinement {
        name: "ticket.assignments",
        description: "List the assignments on a ticket: who each piece of work went to, its \
                      status and title. `ticket.show` covers participants and the journal; this is \
                      the work-division half of the same record.",
        params: &[("id", "the ticket id")],
    },
    // The thin one-liners below were too short to choose a tool by; each says what it does and
    // which sibling to prefer when two look alike.
    Refinement {
        name: "skill.load",
        description: "Load a skill's full instructions into this session. `skill.list` and \
                      `skill.search` find it first; loading is what makes its steps followable.",
        params: &[],
    },
    Refinement {
        name: "computer.type",
        description: "Type text into the focused window on the desktop. Needs a display; when \
                      the desktop family is hidden, find it with `tools.search`.",
        params: &[],
    },
    Refinement {
        name: "code.review",
        description: "Collect the workspace git worktree diff and diffstat (`git diff` against \
                      `base`, default `HEAD`) into a review summary — covering `staged`, \
                      `unstaged`, or `all` worktree changes (not scoped to one session).",
        params: &[
            (
                "base",
                "git ref to diff against (default `HEAD`); ignored when `scope` is `unstaged`",
            ),
            (
                "scope",
                "which git worktree changes to include: `staged`, `unstaged`, or `all` (default `all`)",
            ),
        ],
    },
    Refinement {
        name: "browser.fetch",
        description: "Fetch a URL and return its content as text — the one-shot read of a page \
                      you already have the address for. For a rendered page use `browser.dom`; \
                      `browser.open` only when the page needs interaction or session state; for \
                      pixels `browser.screenshot`.",
        params: &[],
    },
    Refinement {
        name: "browser.console",
        description: "Read the page's console output, warnings and page errors. Install the \
                      recorder with one call before the interaction, then read it again after.",
        params: &[],
    },
    Refinement {
        name: "browser.network",
        description: "Read the requests the page made — status, duration, failures — from hooked \
                      fetch/XHR calls and the browser's own resource timing.",
        params: &[],
    },
    Refinement {
        name: "browser.perf",
        description: "Read the page's performance counters and navigation timing, before and \
                      after an interaction to see what it cost.",
        params: &[],
    },
    Refinement {
        name: "browser.heap",
        description: "Read the page's JavaScript heap usage — used, total, embedder, backing \
                      storage — not a full snapshot.",
        params: &[],
    },
    Refinement {
        name: "browser.lighthouse",
        description: "Audit the page's URL with the `lighthouse` CLI: category scores and the \
                      audits below 90.",
        params: &[],
    },
    Refinement {
        name: "plugin.uninstall",
        description: "Remove an installed plugin's directory. Reversible by reinstalling; \
                      `plugin.list` shows what is installed first.",
        params: &[],
    },
    Refinement {
        name: "bot.create",
        description: "Save a bot profile (name, role, description, optional soul) that sessions \
                      can run as; `bot.list` and `bot.show` read the store. Create one when a \
                      specialist persona will recur across delegations — a single task needs no \
                      profile: `spawn_worker` or `hive.delegate` covers it.",
        params: &[],
    },
    Refinement {
        name: "bot.list",
        description: "List saved bot profiles — name, role and description — before showing or \
                      running one.",
        params: &[],
    },
    Refinement {
        name: "bot.show",
        description: "Show one saved bot profile in full — role, description, soul — before \
                      delegating work to it.",
        params: &[],
    },
    Refinement {
        name: "hive.create",
        description: "Create a named hive — a group of bots sharing a delegated task; staff it \
                      with `hive.delegate`.",
        params: &[],
    },
    Refinement {
        name: "bot.run",
        description: "Run a task as a saved bot persona in its own session — soul and role \
                      apply, memory persists. One specialist job; a group is `hive.delegate`. \
                      The answer arrives asynchronously as `[VIKRAM delegation result]` — keep \
                      synthesis and final verification yourself. A single task that needs no \
                      persona is `spawn_worker` or `hive.delegate` instead.",
        params: &[],
    },
    Refinement {
        name: "hive.add_member",
        description: "Add a bot (id or name from `bot.list`) to a hive's roster — required \
                      before `hive.delegate agent=` can reach it.",
        params: &[],
    },
    Refinement {
        name: "hive.delegate",
        description: "Delegate a task to a staffed hive — staff it first with `hive.create` and \
                      `hive.add_member`. Without `agent` the roster fans out (up to 8 members, or \
                      the best-recorded member for the declared `category`); `agent=` routes to \
                      one roster member. Answers arrive asynchronously as `[VIKRAM delegation \
                      result]` — keep synthesis and final verification yourself. The brief must \
                      stand alone.",
        params: &[],
    },
    Refinement {
        name: "hive.delete",
        description: "Delete a hive and its roster — irreversible, so check `hive.show` first if \
                      anyone still needs it.",
        params: &[],
    },
    Refinement {
        name: "hive.list",
        description: "List hives and their members — which bots share which delegated work.",
        params: &[],
    },
    Refinement {
        name: "hive.remove_member",
        description: "Remove a bot from a hive's roster — it stops receiving that hive's \
                      delegated tasks; the bot profile itself is untouched.",
        params: &[],
    },
    Refinement {
        name: "hive.show",
        description: "Show one hive in full — members, delegated tasks and their state.",
        params: &[],
    },
    Refinement {
        name: "session.read",
        description: "Read one past session's full transcript once `session.search` has \
                      named it — the whole conversation, tail-first when it is long.",
        params: &[],
    },
    Refinement {
        name: "memory.delete",
        description: "Delete one durable memory entry by key — irreversible; `memory.search` \
                      confirms the key first.",
        params: &[],
    },
    Refinement {
        name: "memory.list",
        description: "List durable memory entries in a scope — keys and values — when search \
                      terms are not yet known.",
        params: &[],
    },
    Refinement {
        name: "permission.check",
        description: "Ask policy whether an action would be permitted now, without running it — \
                      a dry run for risky calls.",
        params: &[],
    },
    Refinement {
        name: "process",
        description: "List or kill OS processes by pid — the escape hatch when `shell.run ps` or \
                      `kill` is not enough.",
        params: &[],
    },
    Refinement {
        name: "session.search",
        description: "Full-text search across past session transcripts (FTS5): what was said \
                      before, not what was saved to memory.",
        params: &[],
    },
    Refinement {
        name: "test_run",
        description: "Run `cargo test` (or `command`) and report the result. Prefer `test.run`, \
                      which detects the project's real test framework.",
        params: &[],
    },
    Refinement {
        name: "build_check",
        description: "Run `cargo build` (or `command`) and report the result. Prefer `build.run`, \
                      which detects the project's real build system.",
        params: &[],
    },
    // The canonical spellings the aliases above point at need their own entries: dedup hides the
    // alias, so the canonical name is the one a request actually carries.
    Refinement {
        name: "test.run",
        description: "Detect the project's test framework and run the suite — narrow, test-only \
                      proof. For build+test+expectations in one verdict use `verify`.",
        params: &[],
    },
    Refinement {
        name: "build.run",
        description: "Detect the project's build system and run a build — build-only, not proof \
                      the change works. For build+test+expectations in one verdict use `verify`.",
        params: &[],
    },
    Refinement {
        name: "diagnostics.collect",
        description: "Collect compiler/lint diagnostics quickly (`cargo check` or an available \
                      linter). Fast triage, not proof: it does not run tests and does not prove \
                      the change works — `verify` does.",
        params: &[],
    },
    Refinement {
        name: "git.log",
        description: "Show recent commit history, `limit` commits (default 20). `git.diff` for \
                      changes; `git` covers status/diff/log/branch/show in one call.",
        params: &[],
    },
    Refinement {
        name: "git_log",
        description: "Show recent commit history, `limit` commits (default 20). `git.diff` for \
                      changes; `git` covers status/diff/log/branch/show in one call.",
        params: &[],
    },
];

/// Rewrite one tool's prose without touching its wire shape.
pub(crate) fn refine(mut spec: ToolSpec) -> ToolSpec {
    let Some(refinement) = REFINEMENTS.iter().find(|r| r.name == spec.name) else {
        return spec;
    };
    spec.description = refinement.description.to_owned();
    if let Some(properties) = spec
        .schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        for (param, description) in refinement.params {
            if let Some(property) = properties.get_mut(*param).and_then(Value::as_object_mut) {
                property.insert(
                    "description".to_owned(),
                    Value::String((*description).to_owned()),
                );
            }
        }
    }
    spec
}

/// The discovery bridge. It reads the same maps the registry writes, so a tool registered after
/// this one — a plugin callable, an extension family — is discoverable too.
pub(crate) struct ToolSearch {
    tools: Arc<Mutex<BTreeMap<String, Arc<dyn Tool>>>>,
    disabled: Arc<Mutex<HashSet<String>>>,
    /// Sticky tools stamped with the admission round they were last found or
    /// called in, so `families::admit` can demote the long-unused ones.
    sticky: Arc<Mutex<BTreeMap<String, u64>>>,
    admission_rounds: Arc<AtomicU64>,
}

impl ToolSearch {
    pub(crate) fn new(
        tools: Arc<Mutex<BTreeMap<String, Arc<dyn Tool>>>>,
        disabled: Arc<Mutex<HashSet<String>>>,
        sticky: Arc<Mutex<BTreeMap<String, u64>>>,
        admission_rounds: Arc<AtomicU64>,
    ) -> Self {
        Self {
            tools,
            disabled,
            sticky,
            admission_rounds,
        }
    }

    /// Everything the host can currently run, minus tools the operator switched off — every
    /// family, including the ones a request never carries.
    ///
    /// There is deliberately no family filter here. The `Meta` family is never advertised by any
    /// request, so a filter that skipped it would leave five tools (the verification ledger, the
    /// permission probe, and the skill browser with `skill.read`) reachable only by guessing an
    /// exact name — which is not a route, it is luck. A tool that a request already carries may
    /// come back too; that costs one line of the answer and keeps the rule simple enough to trust.
    fn catalogue(&self) -> Vec<ToolSpec> {
        let tools: Vec<Arc<dyn Tool>> = self
            .tools
            .lock()
            .expect("tools lock")
            .values()
            .cloned()
            .collect();
        let disabled = self.disabled.lock().expect("disabled lock").clone();
        let mut specs: Vec<ToolSpec> = tools
            .into_iter()
            .map(|tool| tool.spec())
            .filter(|spec| !disabled.contains(&spec.name))
            .map(refine)
            .collect();
        // One capability, one spelling: the same dedup `admit` applies to a request, so a
        // search never offers `git.commit` and `git_commit` as two tools.
        let names: BTreeSet<String> = specs.iter().map(|spec| spec.name.clone()).collect();
        specs.retain(
            |spec| match crate::tools::families::alias_canonical(&spec.name) {
                Some(canonical) => !names.contains(canonical),
                None => true,
            },
        );
        specs
    }
}

impl Tool for ToolSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tools.search".into(),
            description:
                "Find a tool this request did not carry, by name or by what it does. It searches \
                          every registered tool — playback, browser, desktop, code index, research, \
                          plugins, the skill browser, the verification ledger — so nothing is out \
                          of reach. Try it before imitating a capability with `shell.run`. A match \
                          stays callable for the rest of the session; pass `full` for its schema now."
                    .into(),
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "what the tool should do, or part of its name (e.g. \"play music\", \"browser\", \"read a skill reference\", \"verify status\")"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "maximum tools to return (default 8, capped at 20)"
                    },
                    "full": {
                        "type": "boolean",
                        "description": "embed each match's full JSON schema (default: name, description and parameter names only)"
                    }
                },
                "required": ["query"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "tools.search",
            query,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let query = arg_str(args, "query")?;
        let full = match args.get("full") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(VikramError::ToolInput("`full` must be a boolean".into()));
            }
        };
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(8)
            .clamp(1, 20) as usize;
        let matches = rank(&self.catalogue(), &query, limit);
        if matches.is_empty() {
            return Ok(ToolOutput {
                content: format!(
                    "no tool matches `{query}`; try a shorter query, or the family name such as \
                     `browser`, `desktop`, `memory`, `plugin`"
                ),
                ok: false,
            });
        }
        // Discovery buys a place in the next request, but only for the matches most likely to be
        // called: promoting every match (up to twenty) spent the process-wide 40-tool budget on
        // names the caller was only browsing. The rest stay one narrower search or one direct call
        // away; `ToolRegistry::get` still makes a called tool sticky.
        const PROMOTED: usize = 3;
        let promoted = matches.len().min(PROMOTED);
        {
            let mut sticky = self.sticky.lock().expect("sticky lock");
            let round = self.admission_rounds.load(Ordering::Relaxed);
            for spec in matches.iter().take(promoted) {
                sticky.insert(spec.name.clone(), round);
            }
        }
        // The compact answer is the point: a match's schema is already on its way with the next
        // request (that is what sticky means), so embedding twenty schemas here would spend the
        // digest ceiling on bytes the model is about to be sent anyway. `full` keeps the old
        // behaviour for a caller that wants the contract in the same breath as the discovery.
        let body = if full {
            serde_json::to_string_pretty(&matches).unwrap_or_default()
        } else {
            matches
                .iter()
                .map(|spec| {
                    let params = spec
                        .schema
                        .get("properties")
                        .and_then(Value::as_object)
                        .map(|properties| properties.keys().cloned().collect::<Vec<_>>().join(", "))
                        .unwrap_or_default();
                    format!("- {} — {} (params: {params})", spec.name, spec.description)
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut content = format!(
            "{promoted} tool(s) are now callable for the rest of this session — call them by name; \
             their schemas arrive with the next request{}:\n{body}",
            if full { " (embedded below)" } else { "" }
        );
        if matches.len() > promoted {
            let rest = matches[promoted..]
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            content.push_str(&format!(
                "\nnot promoted: {rest} — a second search or a direct call by name will admit them"
            ));
        }
        Ok(ToolOutput { content, ok: true })
    }
}

/// Rank the catalogue against a query. Pure so the ordering can be tested without a registry.
///
/// The order is deliberate: an exact name beats a name that merely contains the query, which
/// beats a name built from the query's words (`run tests` finds `test.run` because `test` and
/// `run` are its segments), which beats a description hit. Terms are matched against name
/// segments before substrings so `test` scores `test.run` higher than `latest`.
pub(crate) fn rank(specs: &[ToolSpec], query: &str, limit: usize) -> Vec<ToolSpec> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let terms: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| term.len() > 1)
        .collect();
    // "test run", "test_run" and "test.run" are the same name to a caller; compare on words.
    let query_words = terms.join(" ");

    let mut scored: Vec<(u32, &ToolSpec)> = specs
        .iter()
        .filter_map(|spec| {
            let name = spec.name.to_lowercase();
            let description = spec.description.to_lowercase();
            let segments: Vec<&str> = name
                .split(['.', '_', '-'])
                .filter(|segment| !segment.is_empty())
                .collect();
            let name_words = segments.join(" ");
            let mut score = 0;
            if name == query {
                score += 100;
            } else if name_words == query_words && !query_words.is_empty() {
                score += 90;
            } else if name.contains(&query) {
                score += 50;
            } else if !query_words.is_empty() && name_words.contains(&query_words) {
                score += 45;
            }
            if description.contains(&query) {
                score += 5;
            }
            for term in &terms {
                if segments.contains(term) {
                    score += 12;
                } else if name.contains(term) {
                    score += 10;
                }
                if description.contains(term) {
                    score += 2;
                }
            }
            (score > 0).then_some((score, spec))
        })
        .collect();

    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.name.cmp(&right.1.name))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, spec)| spec.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NAMED: [&str; 9] = [
        "fs.read",
        "fs.write",
        "fs.edit",
        "fs.list",
        "search.text",
        "shell.run",
        "spawn_worker",
        "git",
        "web.search",
    ];

    /// Every tool the brief names as needing a real description, whether it is refined here or
    /// already documented in its own file.
    const DOCUMENTED: [&str; 11] = [
        "fs.read",
        "fs.write",
        "fs.edit",
        "fs.list",
        "search.text",
        "shell.run",
        "verify",
        "update_plan",
        "spawn_worker",
        "git",
        "web.search",
    ];

    fn registry() -> ToolRegistry {
        ToolRegistry::with_builtins_ignoring_home()
    }

    fn spec(name: &str) -> ToolSpec {
        registry().get(name).expect(name).spec()
    }

    fn refined(name: &str) -> ToolSpec {
        refine(spec(name))
    }

    #[test]
    fn the_named_tools_carry_a_real_description() {
        for name in DOCUMENTED {
            let description = refined(name).description;
            assert!(
                description.chars().count() >= 120,
                "`{name}` is still a one-liner: {description:?}"
            );
            assert!(
                description.matches(". ").count() >= 1,
                "`{name}` should say when to use it and when not to: {description:?}"
            );
        }
    }

    #[test]
    fn a_refined_tool_describes_every_top_level_parameter() {
        for name in NAMED {
            let refined = refine(spec(name));
            let properties = refined.schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("`{name}` has no properties"));
            for (param, schema) in properties {
                let described = schema
                    .get("description")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty());
                assert!(described, "`{name}.{param}` has no description");
            }
        }
    }

    #[test]
    fn refine_preserves_the_wire_shape_exactly() {
        for name in NAMED {
            let raw = spec(name);
            let refined = refine(raw.clone());

            assert_eq!(refined.name, raw.name, "`{name}` was renamed");
            assert_eq!(
                refined.schema["required"], raw.schema["required"],
                "`{name}` changed its required list"
            );
            let raw_props: BTreeSet<&String> = raw.schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect();
            let refined_props: BTreeSet<&String> = refined.schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect();
            assert_eq!(refined_props, raw_props, "`{name}` changed its parameters");
            for (param, schema) in refined.schema["properties"].as_object().unwrap() {
                assert_eq!(
                    schema["type"], raw.schema["properties"][param]["type"],
                    "`{name}.{param}` changed type"
                );
            }
        }
    }

    #[test]
    fn refine_is_idempotent_and_leaves_unknown_tools_alone() {
        for name in NAMED {
            let once = refine(spec(name));
            assert_eq!(refine(once.clone()), once);
        }
        let untouched = spec("computer.click");
        assert_eq!(refine(untouched.clone()), untouched);
    }

    #[test]
    fn tools_search_is_itself_a_read_tool_with_a_query() {
        let search = registry().searcher();
        let spec = search.spec();

        assert_eq!(spec.name, "tools.search");
        assert_eq!(spec.schema["required"][0], "query");
        let permission = search.permission(&json!({"query": "browser"})).unwrap();
        assert_eq!(permission.action, ActionKind::Read);
    }

    #[test]
    fn search_returns_a_compact_entry_and_makes_the_tool_sticky() {
        let registry = registry();
        let search = registry.searcher();

        let output = search
            .run(&json!({"query": "play music"}), &ToolContext::default())
            .expect("the search runs");

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("- media.play —"),
            "the deferred playback tool must match, as a one-line entry: {}",
            output.content
        );
        assert!(
            output.content.contains("(params:"),
            "the entry names the parameters without the schema: {}",
            output.content
        );
        assert!(
            !output.content.contains("\"description\""),
            "the default answer is compact — the schema rides the next request: {}",
            output.content
        );
        assert!(
            registry.sticky_names().contains("media.play"),
            "sticky: {:?}\n{}",
            registry.sticky_names(),
            output.content
        );
        assert!(
            registry
                .specs_for_mode(vikram_contracts::PermissionMode::Ask)
                .iter()
                .any(|spec| spec.name == "media.play"),
            "a discovered tool rides the next request"
        );
    }

    #[test]
    fn search_with_full_embeds_the_schema_on_request() {
        let registry = registry();
        let search = registry.searcher();

        let output = search
            .run(
                &json!({"query": "play music", "full": true}),
                &ToolContext::default(),
            )
            .expect("the search runs");

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("\"description\""),
            "`full` keeps the old behaviour: the schema comes back in the same breath: {}",
            output.content
        );
        assert!(output.content.contains("media.play"));
    }

    #[test]
    fn search_defaults_to_eight_matches() {
        let registry = registry();
        let search = registry.searcher();

        let output = search
            .run(&json!({"query": "a"}), &ToolContext::default())
            .expect("the search runs");

        assert!(output.ok, "{}", output.content);
        let entries = output
            .content
            .lines()
            .filter(|line| line.starts_with("- "))
            .count();
        assert!(
            entries <= 8,
            "the default page is small: {entries} entries\n{}",
            output.content
        );
    }

    #[test]
    fn search_promotes_only_the_top_three_and_names_the_rest() {
        let registry = registry();
        let search = registry.searcher();

        let output = search
            .run(&json!({"query": "a"}), &ToolContext::default())
            .expect("the search runs");

        let names: Vec<String> = output
            .content
            .lines()
            .filter_map(|line| line.strip_prefix("- "))
            .map(|line| line.split(" — ").next().unwrap_or(line))
            .map(str::to_owned)
            .collect();
        assert!(
            names.len() > 3,
            "the fixture needs more than three matches to exercise the cap: {}",
            output.content
        );

        let sticky = registry.sticky_names();
        assert_eq!(
            sticky.len(),
            3,
            "only the top three matches are promoted: {sticky:?}\n{}",
            output.content
        );
        for name in &names[..3] {
            assert!(sticky.contains(name), "{name} is promoted: {sticky:?}");
        }
        for name in &names[3..] {
            assert!(
                !sticky.contains(name),
                "{name} must wait for a call or a second search: {sticky:?}"
            );
        }

        let last = output.content.lines().last().unwrap_or_default();
        assert!(
            last.contains("not promoted") && last.contains(&names[3]),
            "the answer names what it did not promote: {last}"
        );
    }

    #[test]
    fn a_call_to_a_deferred_tool_makes_it_sticky_by_itself() {
        let registry = registry();
        assert!(
            !registry
                .specs_for_mode(vikram_contracts::PermissionMode::Ask)
                .iter()
                .any(|spec| spec.name == "computer.click"),
            "the desktop family starts hidden on a bare registry"
        );

        registry.get("computer.click").expect("still registered");

        assert!(
            registry
                .specs_for_mode(vikram_contracts::PermissionMode::Ask)
                .iter()
                .any(|spec| spec.name == "computer.click"),
            "a tool called without being advertised becomes sticky instead of failing"
        );
    }

    /// The family no request advertises. A filter here would leave these five reachable only by
    /// guessing an exact name, which is not a route.
    const META: [&str; 5] = [
        "verify.status",
        "permission.check",
        "skill.list",
        "skill.search",
        "skill.read",
    ];

    #[test]
    fn every_tool_in_an_unavertised_family_is_discoverable_by_name() {
        let registry = registry();
        let search = registry.searcher();

        for name in META {
            let output = search
                .run(
                    &json!({"query": name, "limit": 20}),
                    &ToolContext::default(),
                )
                .expect("the search runs");
            assert!(output.ok, "`{name}`: {}", output.content);
            assert!(
                output
                    .content
                    .lines()
                    .any(|line| line.starts_with(&format!("- {name} "))),
                "`{name}` cannot be discovered: {}",
                output.content
            );
        }
    }

    #[test]
    fn a_meta_tool_is_discoverable_by_purpose_as_well_as_by_name() {
        let registry = registry();
        let output = registry
            .searcher()
            .run(
                &json!({"query": "verification ledger gaps", "limit": 20}),
                &ToolContext::default(),
            )
            .expect("the search runs");

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("verify.status"),
            "the ledger must be findable by what it does, not only by its exact name: {}",
            output.content
        );
    }

    #[test]
    fn a_discovered_meta_tool_becomes_part_of_the_next_request() {
        let registry = registry();
        let advertised = |registry: &ToolRegistry| {
            registry
                .specs_for_mode(vikram_contracts::PermissionMode::Ask)
                .iter()
                .any(|spec| spec.name == "skill.read")
        };
        assert!(
            !advertised(&registry),
            "no family ever advertises `skill.read`, so it starts out of the request"
        );

        registry
            .searcher()
            .run(&json!({"query": "skill.read"}), &ToolContext::default())
            .expect("the search runs");

        assert!(
            advertised(&registry),
            "discovery is the way in: a found tool must ride the next request"
        );
    }

    #[test]
    fn a_disabled_tool_is_not_discoverable() {
        let registry = registry();
        registry.tool_disable("media.play");
        let search = registry.searcher();

        let output = search
            .run(&json!({"query": "media.play"}), &ToolContext::default())
            .expect("the search runs");

        assert!(
            !output
                .content
                .lines()
                .any(|line| line.starts_with("- media.play ")),
            "a disabled tool must not come back from discovery: {}",
            output.content
        );
        assert!(!registry.sticky_names().contains("media.play"));
    }

    #[test]
    fn ranking_prefers_a_name_hit_over_a_description_hit() {
        let specs = vec![
            ToolSpec {
                name: "memory.note".into(),
                description: "Save a note that mentions browser history".into(),
                schema: json!({"type": "object"}),
            },
            ToolSpec {
                name: "browser.open".into(),
                description: "Open a page".into(),
                schema: json!({"type": "object"}),
            },
        ];

        let ranked = rank(&specs, "browser", 5);

        assert_eq!(ranked[0].name, "browser.open");
    }

    #[test]
    fn an_empty_query_matches_nothing() {
        assert!(rank(&[spec("fs.read")], "   ", 5).is_empty());
    }

    #[test]
    fn a_query_in_plain_words_finds_the_tool_named_for_it() {
        let specs = vec![
            ToolSpec {
                name: "test.run".into(),
                description: "Detect the test framework and run tests.".into(),
                schema: json!({"type": "object"}),
            },
            ToolSpec {
                name: "shell.run".into(),
                description: "Run one shell command in the workspace.".into(),
                schema: json!({"type": "object"}),
            },
        ];

        let ranked = rank(&specs, "run tests", 5);

        assert_eq!(
            ranked[0].name, "test.run",
            "the tool whose name is built from the query's words outranks a substring hit"
        );
    }

    #[test]
    fn every_advertised_tool_spec_carries_a_real_description() {
        let registry = registry();
        let thin: Vec<String> = registry
            .specs()
            .into_iter()
            .filter(|spec| spec.description.trim().chars().count() < 40)
            .map(|spec| {
                format!(
                    "{} ({} chars)",
                    spec.name,
                    spec.description.trim().chars().count()
                )
            })
            .collect();
        assert!(
            thin.is_empty(),
            "these advertised tools have a description too thin to choose by: {thin:?}"
        );
    }

    #[test]
    fn the_catalogue_offers_one_spelling_of_each_alias_pair() {
        let registry = registry();
        let search = registry.searcher();

        let output = search
            .run(
                &json!({"query": "git commit", "limit": 20}),
                &ToolContext::default(),
            )
            .expect("the search runs");

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("git.commit"),
            "the canonical spelling must be offered: {}",
            output.content
        );
        assert!(
            !output
                .content
                .lines()
                .any(|line| line.starts_with("- git_commit ")),
            "the alias must not be offered beside its canonical spelling: {}",
            output.content
        );
    }

    #[test]
    fn every_refined_param_exists_in_its_tools_schema() {
        let registry = registry();
        let mut missing = Vec::new();
        for refinement in REFINEMENTS {
            let Some(tool) = registry.get(refinement.name) else {
                continue;
            };
            let spec = tool.spec();
            let properties = spec.schema.get("properties").and_then(Value::as_object);
            for (param, _) in refinement.params {
                let exists = properties.is_some_and(|props| props.contains_key(*param));
                if !exists {
                    missing.push(format!("{}.{param}", refinement.name));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "REFINEMENTS names parameters absent from tool schemas: {missing:?}"
        );
    }

    #[test]
    fn fs_glob_shell_run_and_code_review_specs_match_their_implementations() {
        let registry = registry();

        let glob = refine(registry.get("fs.glob").unwrap().spec());
        let glob_props = glob.schema["properties"].as_object().unwrap();
        assert!(
            glob_props.contains_key("max_results"),
            "fs.glob schema must expose max_results: {:?}",
            glob_props.keys().collect::<Vec<_>>()
        );
        assert!(
            !glob_props.contains_key("limit"),
            "fs.glob schema uses max_results, not a duplicate limit property"
        );
        assert!(
            glob_props["max_results"]["description"]
                .as_str()
                .is_some_and(|d| d.contains("maximum paths to return")),
            "fs.glob refinement must attach to max_results: {:?}",
            glob_props["max_results"]
        );

        let shell = refine(registry.get("shell.run").unwrap().spec());
        let shell_props = shell.schema["properties"].as_object().unwrap();
        assert!(
            shell_props.contains_key("stdin"),
            "shell.run schema must expose stdin"
        );
        assert!(
            shell.description.contains("stdin")
                && !shell.description.to_lowercase().contains("no stdin"),
            "shell.run description must document stdin support: {}",
            shell.description
        );

        let review = refine(registry.get("code.review").unwrap().spec());
        assert!(
            !review.description.to_lowercase().contains("this session's"),
            "code.review diffs the git worktree, not a single session: {}",
            review.description
        );
        assert!(
            review.description.contains("worktree") && review.description.contains("git diff"),
            "code.review description must state it diffs the git worktree: {}",
            review.description
        );
        let review_props = review.schema["properties"].as_object().unwrap();
        assert!(review_props["base"]["description"].as_str().is_some());
        assert!(review_props["scope"]["description"].as_str().is_some());
    }
}
