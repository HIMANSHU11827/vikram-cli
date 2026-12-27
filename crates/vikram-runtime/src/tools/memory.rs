use serde_json::{Value, json};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::MemoryStore;
use crate::config::database_path;

use crate::tools::*;

/// Which scope a memory call lands in.
///
/// An explicit `scope` argument always wins — the caller asked for that shelf by name. Otherwise the
/// call belongs to whoever is speaking: a bot's notes go to that bot's own scope, so two bots never
/// share a brain and a bot keeps what it learned after its tab is closed, and everything else goes
/// to `global` exactly as before. The bot key is the bot's id, not its session, precisely so the
/// memory outlives the conversation.
fn scope_for(ctx: &ToolContext, asked: Option<&str>) -> String {
    match asked.map(str::trim) {
        Some(scope) if !scope.is_empty() => scope.to_owned(),
        _ => match ctx.bot.as_deref() {
            Some(bot) if !bot.is_empty() => format!("bot:{bot}"),
            // The memory table is shared by every account on a machine. A main
            // agent's default shelf is therefore the active user, not `global`,
            // so one user's notes are not recalled into another user's turns.
            // `global` stays reachable as an explicit read-only shared shelf.
            _ => ctx
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.store.get_active_identity().ok())
                .and_then(|identity| identity.user)
                .map(|user| format!("user:{user}"))
                .unwrap_or_else(|| "global".to_owned()),
        },
    }
}

/// The scopes a lookup may read: the speaker's own first, then the shared `global` shelf. A bot is
/// allowed to know what the operator told the machine; it is not allowed to know another bot's.
/// The scope this caller owns: its bot scope, or `global` for the main agent. A model-supplied
/// `scope` argument may only name this scope (writes) or this scope plus `global` (reads) —
/// the memory store is shared across every user, session, and bot, so an unchecked scope would
/// let one session read, overwrite, or delete another's notes.
fn caller_scope(ctx: &ToolContext) -> String {
    scope_for(ctx, None)
}

fn check_scope(ctx: &ToolContext, asked: Option<&str>, write: bool) -> Result<String, VikramError> {
    let own = caller_scope(ctx);
    match asked.map(str::trim) {
        Some(scope) if !scope.is_empty() => {
            let allowed = scope == own || (!write && scope == "global");
            if allowed {
                Ok(scope.to_owned())
            } else {
                Err(VikramError::Storage(format!(
                    "memory scope `{scope}` is not available to this session"
                )))
            }
        }
        _ => Ok(own),
    }
}

fn read_scopes(primary: &str) -> Vec<String> {
    if primary == "global" {
        vec!["global".to_owned()]
    } else {
        vec![primary.to_owned(), "global".to_owned()]
    }
}

pub(crate) struct MemorySave;

impl Tool for MemorySave {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory.save".into(),
            description: "Persist a key/value pair to durable memory for later sessions — a \
                          preference, a path, a decision worth keeping. Not this turn's scratch \
                          work; saving the same key again replaces it."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "value": {"type": "string"},
                    "scope": {"type": "string"}
                },
                "required": ["key", "value"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let key = arg_str(args, "key")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "memory.save",
            format!("memory:{key}"),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let key = arg_str(args, "key")?;
        let value = arg_str(args, "value")?;
        let scope = check_scope(ctx, args.get("scope").and_then(Value::as_str), true)?;
        let store =
            MemoryStore::open(database_path()).map_err(|e| VikramError::Storage(e.to_string()))?;
        store
            .save(&key, &value, &scope)
            .map_err(|e| VikramError::Storage(e.to_string()))?;
        Ok(ToolOutput {
            content: format!("saved memory `{key}` in scope `{scope}`"),
            ok: true,
        })
    }
}

pub(crate) struct MemorySearch;

impl Tool for MemorySearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory.search".into(),
            description: "Search durable memory by substring — look here before asking the user \
                          for something they may already have told you. `session.search` finds \
                          whole past conversations instead of stored facts."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "scope": {"type": "string"}
                },
                "required": ["query"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let query = arg_str(args, "query")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "memory.search",
            query,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let query = arg_str(args, "query")?;
        let scope = check_scope(ctx, args.get("scope").and_then(Value::as_str), false)?;
        let scopes = read_scopes(&scope);
        let store =
            MemoryStore::open(database_path()).map_err(|e| VikramError::Storage(e.to_string()))?;
        let mut hits: Vec<(String, String)> = Vec::new();
        for scope in &scopes {
            let found = store
                .search(&query, scope)
                .map_err(|e| VikramError::Storage(e.to_string()))?;
            for (key, value) in found {
                if hits.iter().any(|(seen, _)| *seen == key) {
                    continue;
                }
                hits.push((key, value));
            }
        }
        let searched = scopes.join(", ");
        if hits.is_empty() {
            return Ok(ToolOutput {
                content: format!("no memory matches for `{query}` in scopes `{searched}`"),
                ok: true,
            });
        }
        let body = hits
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput {
            content: carried(format!("searched scopes `{searched}`\n{body}"), ctx),
            ok: true,
        })
    }
}

pub(crate) struct MemoryList;

impl Tool for MemoryList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory.list".into(),
            description: "List every memory entry in a scope — keys and values — when you do not \
                          yet know which key holds what `memory.search` would find."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "scope": {"type": "string"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let scope = args
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("global");
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "memory.list",
            scope,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let scope = check_scope(ctx, args.get("scope").and_then(Value::as_str), false)?;
        let store =
            MemoryStore::open(database_path()).map_err(|e| VikramError::Storage(e.to_string()))?;
        let entries = store
            .list(&scope)
            .map_err(|e| VikramError::Storage(e.to_string()))?;
        if entries.is_empty() {
            return Ok(ToolOutput {
                content: format!("no memory entries in scope `{scope}`"),
                ok: true,
            });
        }
        let body = entries
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

pub(crate) struct MemoryDelete;

impl Tool for MemoryDelete {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory.delete".into(),
            description: "Delete one durable memory entry by key — irreversible; `memory.search` \
                          or `memory.list` confirms the key first."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "scope": {"type": "string"}
                },
                "required": ["key"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let key = arg_str(args, "key")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "memory.delete",
            format!("memory:{key}"),
            SideEffect::Destructive,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let key = arg_str(args, "key")?;
        let scope = check_scope(ctx, args.get("scope").and_then(Value::as_str), true)?;
        let store =
            MemoryStore::open(database_path()).map_err(|e| VikramError::Storage(e.to_string()))?;
        let deleted = store
            .delete(&key, &scope)
            .map_err(|e| VikramError::Storage(e.to_string()))?;
        Ok(ToolOutput {
            content: if deleted {
                format!("deleted memory `{key}` in scope `{scope}`")
            } else {
                format!("no memory entry `{key}` in scope `{scope}`")
            },
            ok: deleted,
        })
    }
}

pub(crate) struct MemoryConsolidate;

impl Tool for MemoryConsolidate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory.consolidate".into(),
            description: "Run the memory consolidation lifecycle: capture staged observations, deduplicate, detect contradictions (same key, differing value), supersede losers with provenance lineage, and expire stale low-score entries. Observations are key/value pairs with source, confidence, importance and timestamps.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["capture", "run", "list", "score"], "description": "capture stages one observation; run consolidates; list shows observations for a scope; score previews ranking. Default: run"},
                    "key": {"type": "string", "description": "observation key (capture only)"},
                    "value": {"type": "string", "description": "observation value (capture only)"},
                    "scope": {"type": "string", "description": "memory scope, default global"},
                    "source": {"type": "string", "description": "provenance source (capture only), default tool"},
                    "confidence": {"type": "number", "description": "0.0..1.0 provenance confidence (capture only), default 0.5"},
                    "importance": {"type": "number", "description": "0.0..1.0 importance weight (capture only), default 0.5"},
                    "status": {"type": "string", "enum": ["staged", "active", "superseded", "expired"], "description": "filter for list/score"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("run");
        let side_effect = if action == "capture" || action == "run" {
            SideEffect::LocalMutation
        } else {
            SideEffect::None
        };
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "memory.consolidate",
            format!("memory:consolidate:{action}"),
            side_effect,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        use crate::consolidation::{ConsolidationPolicy, ConsolidationStore, score};
        let action = args.get("action").and_then(Value::as_str).unwrap_or("run");
        // capture/run mutate the store, and so does the consolidation fallthrough for any
        // unknown action — only list/score are pure reads. The write flag keeps a bot from
        // capturing into or consolidating over the operator's `global` scope.
        let write = !matches!(action, "list" | "score");
        let scope = check_scope(ctx, args.get("scope").and_then(Value::as_str), write)?;
        let store = ConsolidationStore::open(crate::config::database_path())
            .map_err(|e| VikramError::Storage(e.to_string()))?;
        let policy = ConsolidationPolicy::default();

        match action {
            "capture" => {
                let key = arg_str(args, "key")?;
                let value = arg_str(args, "value")?;
                let source = args.get("source").and_then(Value::as_str).unwrap_or("tool");
                let confidence = args
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.5);
                let importance = args
                    .get("importance")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.5);
                let obs = store
                    .capture(&key, &value, &scope, source, confidence, importance)
                    .map_err(|e| VikramError::Storage(e.to_string()))?;
                Ok(ToolOutput {
                    content: format!(
                        "staged observation `{}` scope=`{}` source=`{}` confidence={:.2} importance={:.2} id=`{}`",
                        key, scope, source, obs.confidence, obs.importance, obs.id
                    ),
                    ok: true,
                })
            }
            "list" => {
                let observations = store
                    .load_scope(&scope)
                    .map_err(|e| VikramError::Storage(e.to_string()))?;
                let status_filter = args.get("status").and_then(Value::as_str);
                let filtered: Vec<_> = observations
                    .iter()
                    .filter(|o| status_filter.is_none_or(|s| o.status.as_str() == s))
                    .collect();
                if filtered.is_empty() {
                    return Ok(ToolOutput {
                        content: format!("no observations in scope `{scope}`"),
                        ok: true,
                    });
                }
                let body = filtered
                    .iter()
                    .map(|o| {
                        format!(
                            "[{}] {}: {} (source={}, confidence={:.2}, importance={:.2}, status={}, created={}, updated={}, accesses={})",
                            o.scope, o.key, o.value, o.source, o.confidence, o.importance,
                            o.status.as_str(), o.created_ms, o.updated_ms, o.access_count
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(ToolOutput {
                    content: carried(body, ctx),
                    ok: true,
                })
            }
            "score" => {
                let observations = store
                    .load_scope(&scope)
                    .map_err(|e| VikramError::Storage(e.to_string()))?;
                let now = crate::types::now_ms();
                let mut ranked: Vec<_> = observations.iter().collect();
                ranked.sort_by(|a, b| {
                    score(b, now, &policy)
                        .partial_cmp(&score(a, now, &policy))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                if ranked.is_empty() {
                    return Ok(ToolOutput {
                        content: format!("no observations in scope `{scope}`"),
                        ok: true,
                    });
                }
                let body = ranked
                    .iter()
                    .map(|o| {
                        format!(
                            "{:.4} {}: {} [{}]",
                            score(o, now, &policy),
                            o.key,
                            o.value,
                            o.status.as_str()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(ToolOutput {
                    content: carried(body, ctx),
                    ok: true,
                })
            }
            // "run" and any unknown action fall through to consolidation.
            _ => {
                // Scoped to the caller's own shelf: an unscoped sweep would let a bot dedup,
                // supersede, or expire rows on `global` and every other bot's scope.
                let memory_report = store
                    .memory_store()
                    .consolidate_in_scope(&scope)
                    .map_err(|e| VikramError::Storage(e.to_string()))?;
                let (report, observations) = store
                    .run_consolidation(Some(&scope), &policy)
                    .map_err(|e| VikramError::Storage(e.to_string()))?;
                let mut body = format!(
                    "captured={} deduplicated={} contradictions={} superseded={} expired={} active_after={} staged_after={}",
                    report.captured,
                    report.deduplicated,
                    report.contradictions_detected,
                    report.superseded,
                    report.expired,
                    report.active_after,
                    report.staged_after
                );
                body.push_str(&format!(
                    "\nmemory table: examined={} duplicates_removed={} contradictions={} superseded={} expired={}",
                    memory_report.examined,
                    memory_report.duplicates_removed,
                    memory_report.contradictions,
                    memory_report.superseded,
                    memory_report.expired
                ));
                if !observations.is_empty() {
                    body.push_str("\n--- observations (score desc) ---");
                    for o in &observations {
                        body.push_str(&format!(
                            "\n{:.4} [{}] {}: {} (source={}, confidence={:.2}, status={})",
                            score(o, crate::types::now_ms(), &policy),
                            o.scope,
                            o.key,
                            o.value,
                            o.source,
                            o.confidence,
                            o.status.as_str()
                        ));
                        if let Some(by) = &o.superseded_by {
                            body.push_str(&format!(" superseded_by={}", by));
                        }
                    }
                }
                Ok(ToolOutput {
                    content: carried(body, ctx),
                    ok: true,
                })
            }
        }
    }
}

pub(crate) struct MemoryNote;

impl Tool for MemoryNote {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "memory.note".into(),
            description: "Append a free-form note to MEMORY.md or USER.md (Hermes-style) — the \
                          prose files future sessions read. Use it for standing context the user \
                          states; a single key/value fact belongs in `memory.save`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "enum": ["memory", "user"]},
                    "note": {"type": "string"}
                },
                "required": ["note"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let note = arg_str(args, "note")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "memory.note",
            note,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let note = arg_str(args, "note")?;
        let target = args
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("memory");
        let home = crate::config::vikram_home();
        let mut f = if target == "user" {
            crate::memory_files::user_file(&home)
        } else {
            crate::memory_files::memory_file(&home)
        };
        f.add(&note).map_err(VikramError::Storage)?;
        Ok(ToolOutput {
            content: format!("noted in {target}"),
            ok: true,
        })
    }
}

/// One tool an external memory provider declared, dispatched back through the provider manager.
///
/// The provider's schema is advertised verbatim — the host does not rewrite what the provider
/// promised. What the host does decide is the permission shape: the `MemoryProvider` trait has
/// no per-tool effect declaration, so a name whose segments read like a lookup keeps `Read`,
/// and anything else is treated as a `Write`/`LocalMutation` against the provider's own store.
/// That is a guess on the conservative side, not a promise the provider can widen.
pub(crate) struct MemoryProviderTool {
    name: String,
    description: String,
    schema: Value,
    provider: String,
}

/// Name segments that mark a provider tool as a read of its store. Matched on `.`/`_`/`-`
/// separated words so `memory_target` does not read as `get`.
const PROVIDER_READ_SEGMENTS: &[&str] = &[
    "search", "get", "list", "read", "query", "recall", "find", "fetch", "lookup", "inspect",
    "browse", "describe", "show", "status",
];

fn provider_tool_reads(name: &str) -> bool {
    name.split(|c: char| !(c.is_alphanumeric()))
        .any(|segment| PROVIDER_READ_SEGMENTS.contains(&segment.to_lowercase().as_str()))
}

impl MemoryProviderTool {
    /// Build the dispatcher for one schema from `MemoryProviderManager::tool_schemas`
    /// (`{name, description, parameters}`), or `None` when it carries no usable name.
    pub(crate) fn from_schema(schema: &Value, provider: &str) -> Option<Self> {
        let name = schema.get("name").and_then(Value::as_str)?.trim();
        if name.is_empty() {
            return None;
        }
        let description = schema
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Memory provider tool `{name}`."));
        let parameters = schema
            .get("parameters")
            .or_else(|| schema.get("input_schema"))
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        let description = if provider.is_empty() {
            description
        } else {
            format!("[external memory provider `{provider}`] {description}")
        };
        Some(Self {
            name: name.to_owned(),
            description,
            schema: parameters,
            provider: provider.to_owned(),
        })
    }
}

impl Tool for MemoryProviderTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            schema: self.schema.clone(),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        let (action, side_effect) = if provider_tool_reads(&self.name) {
            (ActionKind::Read, SideEffect::None)
        } else {
            (ActionKind::Write, SideEffect::LocalMutation)
        };
        Ok(PermissionRequest::new(
            action,
            self.name.clone(),
            if self.provider.is_empty() {
                self.name.clone()
            } else {
                self.provider.clone()
            },
            side_effect,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "memory provider tools can only run inside a live session".into(),
                ok: false,
            });
        };
        let result = runtime
            .memory_providers()
            .handle_tool_call(&self.name, args);
        // Providers answer with a JSON string; an `error` member is the failure shape the
        // trait's own default returns, so it is the honest `ok` signal available.
        let ok = serde_json::from_str::<Value>(&result)
            .ok()
            .is_none_or(|value| value.get("error").is_none_or(|e| e.is_null()));
        Ok(ToolOutput {
            content: carried(result, ctx),
            ok,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context_with_bot(bot: Option<&str>) -> ToolContext {
        ToolContext {
            bot: bot.map(str::to_owned),
            ..ToolContext::default()
        }
    }

    #[test]
    fn an_explicit_scope_wins_over_the_speaker() {
        let ctx = context_with_bot(Some("b1"));
        assert_eq!(scope_for(&ctx, Some("scratch")), "scratch");
        assert_eq!(scope_for(&ctx, Some("  scratch  ")), "scratch");
    }

    #[test]
    fn a_bot_saves_into_its_own_scope_not_into_global() {
        let ctx = context_with_bot(Some("b1"));
        assert_eq!(scope_for(&ctx, None), "bot:b1");
    }

    #[test]
    fn an_empty_scope_falls_through_to_the_speaker() {
        let ctx = context_with_bot(Some("b1"));
        assert_eq!(scope_for(&ctx, Some("")), "bot:b1");
        assert_eq!(scope_for(&ctx, Some("   ")), "bot:b1");
    }

    #[test]
    fn a_turn_with_no_bot_still_uses_global() {
        assert_eq!(scope_for(&context_with_bot(None), None), "global");
    }

    #[test]
    fn a_lookup_reads_the_speaker_then_the_shared_shelf() {
        assert_eq!(read_scopes("bot:b1"), vec!["bot:b1", "global"]);
        assert_eq!(read_scopes("global"), vec!["global"]);
    }

    #[test]
    fn delete_is_a_destructive_write_on_the_key() {
        let req = MemoryDelete
            .permission(&json!({"key": "prefs.theme", "scope": "global"}))
            .unwrap();
        assert_eq!(req.action, ActionKind::Write);
        assert_eq!(req.side_effect, SideEffect::Destructive);
        assert_eq!(req.verb, "memory.delete");
        assert_eq!(req.resource, "memory:prefs.theme");
    }

    #[test]
    fn a_bot_cannot_delete_from_the_global_scope() {
        let ctx = context_with_bot(Some("b1"));
        let err = MemoryDelete
            .run(&json!({"key": "k", "scope": "global"}), &ctx)
            .unwrap_err();
        assert!(
            matches!(err, VikramError::Storage(_)),
            "bot delete into global must fail scope check: {err:?}"
        );
    }

    #[test]
    fn memory_note_writes_user_and_memory_files_with_secrets_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let _env = crate::config::lock_security_env();
        let home = dir.path().join("home");
        unsafe { std::env::set_var("VIKRAM_HOME", &home) };
        let ctx = ToolContext::default();

        let user = MemoryNote
            .run(
                &json!({"target": "user", "note": "Call me Captain; prefer short answers"}),
                &ctx,
            )
            .unwrap();
        assert!(user.ok, "{}", user.content);
        assert_eq!(user.content, "noted in user");

        let memory = MemoryNote
            .run(&json!({"note": "Project deadline is Friday"}), &ctx)
            .unwrap();
        assert!(memory.ok, "{}", memory.content);
        assert_eq!(memory.content, "noted in memory");

        let secret = format!("sk-ant-{}-leakykey123456", "api03");
        let redacted = MemoryNote
            .run(
                &json!({"target": "user", "note": format!("API key {secret}")}),
                &ctx,
            )
            .unwrap();
        assert!(redacted.ok, "{}", redacted.content);

        let user_text = std::fs::read_to_string(home.join("memories/USER.md")).unwrap();
        assert!(user_text.contains("Call me Captain; prefer short answers"));
        assert!(user_text.contains("[REDACTED]"));
        assert!(!user_text.contains(&secret), "secret leaked into USER.md");

        let memory_text = std::fs::read_to_string(home.join("memories/MEMORY.md")).unwrap();
        assert!(memory_text.contains("Project deadline is Friday"));
        assert!(!memory_text.contains("Call me Captain"));
    }

    #[test]
    fn delete_removes_the_key_and_reports_missing_keys_honestly() {
        let dir = tempfile::tempdir().unwrap();
        let _env = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        let ctx = context_with_bot(Some("b1"));

        MemorySave
            .run(&json!({"key": "prefs", "value": "dark"}), &ctx)
            .unwrap();
        let gone = MemoryDelete.run(&json!({"key": "prefs"}), &ctx).unwrap();
        assert!(gone.ok, "{}", gone.content);
        assert!(
            gone.content.contains("deleted memory `prefs`"),
            "{}",
            gone.content
        );

        let missing = MemoryDelete.run(&json!({"key": "prefs"}), &ctx).unwrap();
        assert!(!missing.ok, "a second delete must not pretend success");
        assert!(
            missing.content.contains("no memory entry"),
            "{}",
            missing.content
        );

        let store = MemoryStore::open(database_path()).unwrap();
        assert_eq!(store.list("bot:b1").unwrap(), Vec::new());
    }

    #[test]
    fn a_bot_cannot_capture_or_consolidate_into_the_global_scope() {
        let ctx = context_with_bot(Some("b1"));
        for action in ["capture", "run"] {
            let err = MemoryConsolidate
                .run(
                    &json!({"action": action, "key": "k", "value": "v", "scope": "global"}),
                    &ctx,
                )
                .unwrap_err();
            assert!(
                matches!(err, VikramError::Storage(_)),
                "{action} into global must fail scope check: {err:?}"
            );
        }
    }

    #[test]
    fn capture_then_run_promotes_the_observation_into_recallable_memory() {
        use crate::memory::{HybridOptions, promoted_observation_key};

        let dir = tempfile::tempdir().unwrap();
        let _env = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path().join("home")) };
        let ctx = ToolContext::default();

        let captured = MemoryConsolidate
            .run(
                &json!({
                    "action": "capture",
                    "key": "deploy-gateway",
                    "value": "ship the payment gateway",
                    "scope": "global"
                }),
                &ctx,
            )
            .unwrap();
        assert!(captured.ok, "{}", captured.content);
        let id = captured
            .content
            .split("id=`")
            .nth(1)
            .unwrap_or_else(|| panic!("capture reports its id: {}", captured.content))
            .trim_end_matches('`');
        let key = promoted_observation_key(id);

        let store = MemoryStore::open(database_path()).unwrap();
        assert_eq!(
            store.get(&key, "global").unwrap(),
            None,
            "staged observations are not recallable yet"
        );

        let ran = MemoryConsolidate
            .run(&json!({"action": "run", "scope": "global"}), &ctx)
            .unwrap();
        assert!(ran.ok, "{}", ran.content);
        assert!(
            ran.content.contains("memory table:"),
            "the memory-table report is present: {}",
            ran.content
        );
        assert_eq!(
            store.get(&key, "global").unwrap(),
            Some("ship the payment gateway".to_string()),
            "the run promoted the observation under its scope"
        );
        let hits = store
            .hybrid_recall(
                &["gateway".to_string()],
                &["global".to_string()],
                8,
                &HybridOptions::default(),
            )
            .unwrap();
        assert!(
            hits.iter().any(|h| h.key == key),
            "per-turn recall finds the promoted observation: {hits:?}"
        );

        // A second run re-promotes by upsert, not by duplicating the row.
        MemoryConsolidate
            .run(&json!({"action": "run", "scope": "global"}), &ctx)
            .unwrap();
        assert_eq!(store.count("global").unwrap(), 1);
    }

    #[test]
    fn a_provider_tool_advertises_the_schema_the_provider_declared() {
        let schema = json!({
            "name": "mem0_search",
            "description": "Search mem0.",
            "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}
        });
        let tool = MemoryProviderTool::from_schema(&schema, "mem0").expect("usable schema");
        let spec = tool.spec();
        assert_eq!(spec.name, "mem0_search");
        assert!(spec.description.contains("mem0"), "{}", spec.description);
        assert_eq!(spec.schema["properties"]["query"]["type"], json!("string"));
        assert!(MemoryProviderTool::from_schema(&json!({"description": "no name"}), "x").is_none());
    }

    #[test]
    fn a_provider_tool_gates_read_by_name_and_everything_else_as_a_write() {
        let read = MemoryProviderTool::from_schema(
            &json!({"name": "extmem_recall", "parameters": {}}),
            "extmem",
        )
        .unwrap();
        let request = read.permission(&json!({})).unwrap();
        assert_eq!(request.action, ActionKind::Read);
        assert_eq!(request.side_effect, SideEffect::None);

        let write = MemoryProviderTool::from_schema(
            &json!({"name": "extmem_store", "parameters": {}}),
            "extmem",
        )
        .unwrap();
        let request = write.permission(&json!({})).unwrap();
        assert_eq!(request.action, ActionKind::Write);
        assert_eq!(request.side_effect, SideEffect::LocalMutation);
        // `memory_target` must not read as `get`: segments, not substrings.
        assert!(!provider_tool_reads("extmem_target"));
    }

    #[test]
    fn a_provider_tool_without_a_runtime_refuses_instead_of_crashing() {
        let tool = MemoryProviderTool::from_schema(
            &json!({"name": "extmem_search", "parameters": {}}),
            "extmem",
        )
        .unwrap();
        let out = tool.run(&json!({}), &ToolContext::default()).unwrap();
        assert!(!out.ok);
        assert!(out.content.contains("live session"), "{}", out.content);
    }
}
