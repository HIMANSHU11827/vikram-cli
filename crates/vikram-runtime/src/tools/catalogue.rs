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
//! still callable if the model names it, and discovery makes it stay callable for the session.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::families::{ToolFamily, family_of};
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
        description: "Read a text file inside the workspace, one numbered line per line. Use \
                      `search.text` when you cannot name the file; page with `offset`/`limit`, \
                      because the default stops at 2000 lines and a short answer does not mean the \
                      file ended. A binary file is refused, not decoded.",
        params: &[
            (
                "path",
                "file to read, relative to the workspace root; a path outside it is refused",
            ),
            (
                "offset",
                "1-based line to start from (default 1); output line numbers stay absolute",
            ),
            (
                "limit",
                "maximum lines to return (default 2000); the reply says when it stopped early",
            ),
        ],
    },
    Refinement {
        name: "fs.write",
        description: "Create or overwrite a whole text file inside the workspace, creating parent \
                      directories. Use `fs.edit` to change part of an existing file: here, whatever \
                      you omit is deleted. Returns the byte count written.",
        params: &[
            (
                "path",
                "file to write, relative to the workspace root; missing parents are created",
            ),
            (
                "content",
                "the complete contents; this replaces the file, it does not append",
            ),
        ],
    },
    Refinement {
        name: "fs.edit",
        description: "Replace an exact substring in a file and change nothing else. `old_string` \
                      must occur exactly once, so include a line of context to make it unique, or \
                      the call is refused and the file is untouched. Use `fs.write` for a \
                      whole-file replacement.",
        params: &[
            ("path", "file to edit, relative to the workspace root"),
            (
                "old_string",
                "exact text to replace; it must appear exactly once",
            ),
            (
                "new_string",
                "text to put in its place; an empty string deletes the match",
            ),
        ],
    },
    Refinement {
        name: "fs.list",
        description: "List one directory inside the workspace, marking directories with `/` and \
                      skipping `.git` and `target`. Use it to learn a layout; it does not recurse, \
                      and `search.text` is faster once you know the path.",
        params: &[(
            "path",
            "directory to list, relative to the workspace root (default `.`)",
        )],
    },
    Refinement {
        name: "search.text",
        description: "Search workspace files for text, ripgrep-style; respects `.gitignore` and \
                      skips binaries. Use it to find every mention of a symbol before editing, and \
                      `fs.read` once you know the file. A regex needs `is_regex`; otherwise the \
                      pattern is literal.",
        params: &[],
    },
    Refinement {
        name: "shell.run",
        description: "Run one shell command in the workspace and return stdout and stderr. Use \
                      `verify` for build+test and a specific tool wherever one exists. There is no \
                      stdin, so a command that prompts hangs until its timeout.",
        params: &[
            (
                "command",
                "the command line; it runs through the platform shell in the workspace root",
            ),
            (
                "timeout_ms",
                "kill it after this many milliseconds; omit for the runtime's limit",
            ),
        ],
    },
    Refinement {
        name: "spawn_worker",
        description: "Start a background worker on a typed brief and return its id; read the result \
                      with `worker.collect`. The worker cannot see this session, so the brief must \
                      stand alone; do the work yourself when it needs this conversation.",
        params: &[
            (
                "objective",
                "the one job it must finish, stated as a result rather than a topic",
            ),
            (
                "output_format",
                "the shape its answer must take; that answer is all you will see",
            ),
            (
                "boundary",
                "what it must never do; it has no memory of being told twice",
            ),
        ],
    },
    Refinement {
        name: "git",
        description: "Run one read-only git subcommand (`status`, `diff`, `log`, `branch`, `show`). \
                      Use it to see what changed before editing or to find the commit behind a \
                      line; use `shell.run` for anything that writes. There is no add or push here.",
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
        name: "web.search",
        description: "Search the web and return result snippets (Bing HTML, or Brave with a key). \
                      Use `research` when a question needs several searches merged; snippets are \
                      truncated, so fetch a page before quoting it.",
        params: &[
            ("query", "what to search for, in natural language"),
            ("limit", "maximum results to return (default 5)"),
        ],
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

    /// Everything the host can currently run, minus tools the operator switched off. The tools a
    /// request already carries (`core`, `meta`) are not deferred, so discovery does not spend its
    /// answer on schemas the model is looking at.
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
            .filter(|spec| {
                !matches!(
                    family_of(&spec.name),
                    Some(ToolFamily::Core) | Some(ToolFamily::Meta)
                )
            })
            .map(refine)
            .collect()
    }
}

impl Tool for ToolSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tools.search".into(),
            description:
                "Find a tool that this request did not carry, by name or by what it does, \
                          and return its full schema. Use it when the work needs a capability you \
                          were not given — playback, browser, desktop, delegation, code index, \
                          memory, plugins — instead of running a shell command to imitate it. A \
                          match becomes callable for the rest of the session; there is no need to \
                          search for the same tool twice."
                    .into(),
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "what the tool should do, or part of its name (e.g. \"play music\", \"browser\", \"spawn worker\")"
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
