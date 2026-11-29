//! The descriptions the model is actually sent, and the bridge to the deferred catalogue.
//!
//! A tool's `spec()` says what it is; this module says how to use it. The refinement table is
//! central because the shipped catalogue is assembled by many files and the one thing a caller
//! gets wrong is a property of the *set*, not of any single tool: `fs.edit` when `fs.write` was
//! meant, a rewrite that forgot the rest of the file, a shell command with no stdin. The table only
//! rewrites prose — names, types, enums and required lists pass through untouched, because those
//! are the wire contract.
//!
//! `tools.search` closes the other half of the bargain: a family that is not in the request is
//! still callable if the model names it, and discovery makes it stay callable for the session. It
//! reads the whole registry, not the admitted part of it, so a family nothing ever advertises — the
//! `Meta` tools — is still findable by name and by purpose.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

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
                      `offset`/`limit`, because the default stops at 2000 lines. Use `fs.glob` \
                      when you know only a name's shape; a binary is refused, not decoded.",
        params: &[
            ("path", "file to read, relative to the workspace root"),
            (
                "offset",
                "1-based line to start from; numbers stay absolute",
            ),
            ("limit", "maximum lines to return (default 2000)"),
        ],
    },
    Refinement {
        name: "fs.write",
        description: "Create or overwrite a whole text file, creating parent directories. Use \
                      `fs.edit` to change part of an existing file: here, whatever you omit is \
                      deleted.",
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
                      must occur exactly once, so include context to make it unique, or the call \
                      is refused and the file is untouched.",
        params: &[
            ("path", "file to edit, relative to the workspace root"),
            (
                "old_string",
                "exact text to replace; it must appear exactly once",
            ),
            (
                "new_string",
                "text to put in its place; empty deletes the match",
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
            ("limit", "maximum paths to return"),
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
        description: "Run one shell command in the workspace and return stdout and stderr. Use \
                      `verify` for build+test and a specific tool wherever one exists: an imitation \
                      loses the structured result. There is no stdin, so a prompt hangs.",
        params: &[
            ("command", "the command line; it runs in the workspace root"),
            ("timeout_ms", "kill it after this many milliseconds"),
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
                      stand alone. Use it for work that is separable, not for what needs this talk.",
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
            ("max_turns", "turn budget before it is marked partial"),
        ],
    },
    Refinement {
        name: "git",
        description: "Run one read-only git subcommand (`status`, `diff`, `log`, `branch`, `show`) \
                      to see what changed before editing or find the commit behind a line. Use \
                      `shell.run` for writes: this cannot add or push.",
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
    sticky: Arc<Mutex<BTreeSet<String>>>,
}

impl ToolSearch {
    pub(crate) fn new(
        tools: Arc<Mutex<BTreeMap<String, Arc<dyn Tool>>>>,
        disabled: Arc<Mutex<HashSet<String>>>,
        sticky: Arc<Mutex<BTreeSet<String>>>,
    ) -> Self {
        Self {
            tools,
            disabled,
            sticky,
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
        tools
            .into_iter()
            .map(|tool| tool.spec())
            .filter(|spec| !disabled.contains(&spec.name))
            .map(refine)
            .collect()
    }
}

impl Tool for ToolSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tools.search".into(),
            description:
                "Find a tool this request did not carry, by name or by what it does, and get its \
                          schema back. It searches every registered tool — playback, browser, desktop, \
                          code index, research, plugins, the skill browser, the verification ledger — \
                          so nothing is out of reach. Try it before imitating a capability with \
                          `shell.run`. A match stays callable for the rest of the session."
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
                        "description": "maximum tools to return with their schemas (default 6, capped at 20)"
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
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(6)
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
        {
            let mut sticky = self.sticky.lock().expect("sticky lock");
            for spec in &matches {
                sticky.insert(spec.name.clone());
            }
        }
        let body = serde_json::to_string_pretty(&matches).unwrap_or_default();
        Ok(ToolOutput {
            content: format!(
                "{} tool(s) are now callable for the rest of this session:\n{body}",
                matches.len()
            ),
            ok: true,
        })
    }
}

/// Rank the catalogue against a query. Pure so the ordering can be tested without a registry: a
/// name hit outranks a description hit, and the full query as a name prefix outranks both.
pub(crate) fn rank(specs: &[ToolSpec], query: &str, limit: usize) -> Vec<ToolSpec> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let terms: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| term.len() > 1)
        .collect();

    let mut scored: Vec<(u32, &ToolSpec)> = specs
        .iter()
        .filter_map(|spec| {
            let name = spec.name.to_lowercase();
            let description = spec.description.to_lowercase();
            let mut score = 0;
            if name == query {
                score += 100;
            } else if name.contains(&query) {
                score += 50;
            }
            for term in &terms {
                if name.contains(term) {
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
    fn search_returns_a_deferred_schema_and_makes_it_sticky() {
        let registry = registry();
        let search = registry.searcher();

        let output = search
            .run(&json!({"query": "play music"}), &ToolContext::default())
            .expect("the search runs");

        assert!(output.ok, "{}", output.content);
        assert!(
            output.content.contains("media.play"),
            "the deferred playback tool must match: {}",
            output.content
        );
        assert!(
            output.content.contains("\"description\""),
            "the full schema comes back, not just a name"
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
                output.content.contains(&format!("\"name\": \"{name}\"")),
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
            !output.content.contains("\"name\": \"media.play\""),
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
}
