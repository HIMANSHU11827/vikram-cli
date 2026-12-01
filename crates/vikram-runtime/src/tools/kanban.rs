//! `kanban.*` — the durable task board.
//!
//! Cards live in the store's `kanban_cards` table, so the board survives restarts and every
//! process sharing `$VIKRAM_HOME` sees the same one. `vikram-daemon` is the single-writer
//! dispatcher: each tick it claims `ready` cards (compare-and-swap on `status`, so two
//! workers racing one card cannot both win it), reclaims `running` cards whose worker is gone
//! up to `KANBAN_MAX_ATTEMPTS`, and requeues bounded failures. `kanban.claim` stays available
//! for a session that wants to take a card directly; `kanban.update` moves it on.

use serde_json::{Value, json};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};
use vikram_store::{
    KANBAN_DONE, KANBAN_FAILED, KANBAN_READY, KANBAN_REVIEW, KANBAN_RUNNING, KANBAN_TODO,
    KanbanCardId, KanbanCardRow, Store,
};

use crate::config::database_path;
use crate::tools::*;

fn open_store() -> Result<Store, VikramError> {
    Store::open(&database_path()).map_err(|e| VikramError::Storage(e.to_string()))
}

fn open_card(store: &Store, id: &KanbanCardId) -> Result<KanbanCardRow, ToolOutput> {
    match store
        .get_kanban_card(id)
        .map_err(|e| VikramError::Storage(e.to_string()))
    {
        Ok(Some(card)) => Ok(card),
        Ok(None) => Err(ToolOutput {
            content: format!("no kanban card `{id}`"),
            ok: false,
        }),
        Err(err) => Err(ToolOutput {
            content: err.to_string(),
            ok: false,
        }),
    }
}

/// Who is claiming: the bot, then the agent, then the session — whichever identity the call
/// carries. A claim with none of them cannot be attributed, so it is refused.
fn claimant(ctx: &ToolContext) -> Option<String> {
    if let Some(bot) = &ctx.bot {
        return Some(bot.clone());
    }
    if let Some(agent) = &ctx.agent {
        return Some(agent.clone());
    }
    ctx.session
        .as_ref()
        .map(|session| session.as_str().to_owned())
}

/// The transitions `kanban.update` may make. `running → ready` releases a claim back to the
/// queue and `failed → ready` is the retry path; everything else is a worker reporting where
/// its card stands. `todo`, `ready` and `done` are terminal for this tool: unclaimed work is
/// picked up with `kanban.claim`, finished work is finished.
fn transition_allowed(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        (
            KANBAN_RUNNING,
            KANBAN_REVIEW | KANBAN_DONE | KANBAN_FAILED | KANBAN_READY
        ) | (KANBAN_REVIEW, KANBAN_DONE | KANBAN_FAILED)
            | (KANBAN_FAILED, KANBAN_READY)
    )
}

/// `depends_on` arrives either as an array of card ids or one comma-separated string; both
/// fold into the stored comma-separated form. Missing or empty means no dependencies.
fn depends_on_arg(args: &Value) -> Result<Option<String>, ToolOutput> {
    let bad = |what: &str| ToolOutput {
        content: format!(
            "`depends_on` must be an array of card ids or a comma-separated string, not {what}"
        ),
        ok: false,
    };
    match args.get("depends_on") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(Value::Array(items)) => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(id) => ids.push(id.to_owned()),
                    None => return Err(bad("an array containing a non-string")),
                }
            }
            Ok(Some(ids.join(",")))
        }
        Some(other) => Err(bad(match other {
            Value::Bool(_) => "a boolean",
            Value::Number(_) => "a number",
            Value::Object(_) => "an object",
            _ => "that type",
        })),
    }
}

fn describe(card: &KanbanCardRow) -> String {
    let mut line = format!(
        "{}  {}  p{}  {}",
        card.id.as_str(),
        card.status,
        card.priority,
        card.title
    );
    if let Some(assignee) = &card.assignee {
        line.push_str(&format!("  @{assignee}"));
    }
    if !card.depends_on.is_empty() {
        line.push_str(&format!("  deps: {}", card.depends_on));
    }
    line
}

pub(crate) struct KanbanCreate;

impl Tool for KanbanCreate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kanban.create".into(),
            description: "Put a card on the durable kanban board. With no `depends_on` it is \
                `ready` work; with dependencies it starts `todo` and the daemon's sweep promotes \
                it to `ready` once every card it waits on is `done`. A running daemon also \
                dispatches `ready` cards that are unassigned or assigned to `daemon` as agent \
                turns — a card assigned to a named bot waits for that bot's `kanban.claim`. \
                Creating a card starts no work by itself; it runs when the daemon sweeps or a \
                worker claims it."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "what the card asks for"},
                    "description": {"type": "string", "description": "the brief a worker reads before claiming"},
                    "priority": {"type": "integer", "description": "higher claims the card sooner; 0 is normal"},
                    "assignee": {"type": "string", "description": "the bot or worker meant to take it; only that identity can claim it"},
                    "depends_on": {"description": "card ids this card waits on — an array of ids or one comma-separated string; the card stays `todo` until all of them are `done`"}
                },
                "required": ["title"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "kanban.create",
            arg_str(args, "title")?,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let title = arg_str(args, "title")?;
        let depends_on = match depends_on_arg(args) {
            Ok(deps) => deps.unwrap_or_default(),
            Err(output) => return Ok(output),
        };
        let now = crate::types::now_ms();
        let id = KanbanCardId::generate();
        let depends_on = vikram_store::normalize_depends_on(&depends_on, id.as_str());
        let row = KanbanCardRow {
            id,
            title,
            description: args
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            // Dependent work waits in `todo` for the sweep; dep-free cards are claimable now.
            status: if depends_on.is_empty() {
                KANBAN_READY.to_owned()
            } else {
                KANBAN_TODO.to_owned()
            },
            assignee: args
                .get("assignee")
                .and_then(Value::as_str)
                .map(str::to_owned),
            session_id: ctx.session.clone(),
            priority: args.get("priority").and_then(Value::as_i64).unwrap_or(0),
            notes: String::new(),
            created_ms: now,
            updated_ms: now,
            attempts: 0,
            last_error: None,
            depends_on,
        };
        let store = open_store()?;
        match store.create_kanban_card(&row) {
            Ok(card) => Ok(ToolOutput {
                content: format!(
                    "card `{}` created as `{}` — claim it with kanban.claim",
                    card.id.as_str(),
                    card.status
                ),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: err.to_string(),
                ok: false,
            }),
        }
    }
}

pub(crate) struct KanbanList;

impl Tool for KanbanList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kanban.list".into(),
            description: "List kanban cards, optionally filtered by status or assignee; \
                highest priority first."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "status": {"type": "string", "description": "todo|ready|running|review|done|failed"},
                    "assignee": {"type": "string", "description": "only cards assigned to or claimed by this name"}
                }
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "kanban.list",
            "kanban",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let status = args.get("status").and_then(Value::as_str);
        let assignee = args.get("assignee").and_then(Value::as_str);
        let store = open_store()?;
        match store.list_kanban_cards(status, assignee) {
            Ok(cards) => {
                if cards.is_empty() {
                    return Ok(ToolOutput {
                        content: "no kanban cards".into(),
                        ok: true,
                    });
                }
                Ok(ToolOutput {
                    content: carried(
                        cards.iter().map(describe).collect::<Vec<_>>().join("\n"),
                        ctx,
                    ),
                    ok: true,
                })
            }
            Err(err) => Ok(ToolOutput {
                content: err.to_string(),
                ok: false,
            }),
        }
    }
}

pub(crate) struct KanbanClaim;

impl Tool for KanbanClaim {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kanban.claim".into(),
            description: "Claim a `ready` card for the calling session or bot: it becomes \
                `running` under your name. The claim is atomic — if another worker got there \
                first, or the card is assigned to someone else, the claim fails and the card is \
                left untouched. Finish the work, then report through `kanban.update`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the card id, as kanban.list or kanban.create printed it"}
                },
                "required": ["id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "kanban.claim",
            arg_str(args, "id")?,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = KanbanCardId::new(arg_str(args, "id")?);
        let Some(claimant) = claimant(ctx) else {
            return Ok(ToolOutput {
                content: "kanban.claim needs a bot, agent or session identity to claim as".into(),
                ok: false,
            });
        };
        let store = open_store()?;
        let now = crate::types::now_ms();
        match store.claim_kanban_card(&id, &claimant, ctx.session.as_ref(), now) {
            Ok(true) => Ok(ToolOutput {
                content: format!(
                    "claimed `{id}` as `{claimant}` — it is `running`; report through kanban.update"
                ),
                ok: true,
            }),
            Ok(false) => match open_card(&store, &id) {
                Ok(card) => Ok(ToolOutput {
                    content: format!(
                        "could not claim `{id}`: it is `{}`, assignee `{}`",
                        card.status,
                        card.assignee.as_deref().unwrap_or("(unassigned)")
                    ),
                    ok: false,
                }),
                Err(output) => Ok(output),
            },
            Err(err) => Ok(ToolOutput {
                content: err.to_string(),
                ok: false,
            }),
        }
    }
}

pub(crate) struct KanbanUpdate;

impl Tool for KanbanUpdate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kanban.update".into(),
            description: "Report where a claimed card stands: `running` may move to `review`, \
                `done`, `failed` or back to `ready` (releasing the claim); `review` may move to \
                `done` or `failed`; `failed` may retry via `ready`. `notes` are appended to the \
                card's worker notes and `error` is kept as `last_error`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the card id"},
                    "status": {"type": "string", "description": "review|done|failed|ready — the transition must be legal from the card's current status"},
                    "notes": {"type": "string", "description": "appended to the card's notes for whoever picks it up next"},
                    "error": {"type": "string", "description": "why it failed; stored as last_error"},
                    "depends_on": {"description": "replace the card's dependency list — an array of card ids or one comma-separated string; only editable while the card is `todo` or `ready`"}
                },
                "required": ["id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "kanban.update",
            arg_str(args, "id")?,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = KanbanCardId::new(arg_str(args, "id")?);
        let status = args.get("status").and_then(Value::as_str);
        let notes = args.get("notes").and_then(Value::as_str);
        let error = args.get("error").and_then(Value::as_str);
        let depends_on = match depends_on_arg(args) {
            Ok(deps) => deps,
            Err(output) => return Ok(output),
        };
        let store = open_store()?;
        let card = match open_card(&store, &id) {
            Ok(card) => card,
            Err(output) => return Ok(output),
        };
        if let Some(to) = status
            && !transition_allowed(&card.status, to)
        {
            return Ok(ToolOutput {
                content: format!("cannot move `{id}` from `{}` to `{to}`", card.status),
                ok: false,
            });
        }
        // Dependencies are editable only before work starts: once a card is claimed or
        // finished, changing what it waits on would rewrite history the worker already saw.
        if depends_on.is_some() && !matches!(card.status.as_str(), KANBAN_TODO | KANBAN_READY) {
            return Ok(ToolOutput {
                content: format!(
                    "cannot edit `depends_on` on `{id}`: it is `{}`, only `todo` or `ready` cards take dependency edits",
                    card.status
                ),
                ok: false,
            });
        }
        let now = crate::types::now_ms();
        // The dependency edit lands first; it can move the card between `todo` and `ready`
        // as a side effect, so the status write below sees the reconciled state.
        if let Some(raw) = &depends_on {
            let Some(updated) = store
                .set_kanban_card_dependencies(&id, raw, now)
                .map_err(|e| VikramError::Storage(e.to_string()))?
            else {
                return Ok(ToolOutput {
                    content: format!("no kanban card `{id}`"),
                    ok: false,
                });
            };
            // Reconcile the queue position with the new deps: unmet deps hold a `ready`
            // card back in `todo`, met deps release a `todo` card to `ready`. Only `done`
            // dependencies count as met — same rule the sweep applies.
            let blocked = store
                .kanban_card_blocked(&updated)
                .map_err(|e| VikramError::Storage(e.to_string()))?;
            let desired = if blocked {
                Some(KANBAN_TODO)
            } else if updated.status == KANBAN_TODO {
                Some(KANBAN_READY)
            } else {
                None
            };
            if let Some(desired) = desired
                && desired != updated.status.as_str()
                && let Err(err) = store.update_kanban_card(&id, Some(desired), None, None, now)
            {
                return Ok(ToolOutput {
                    content: err.to_string(),
                    ok: false,
                });
            }
        }
        match store.update_kanban_card(&id, status, notes, error, now) {
            Ok(Some(card)) => Ok(ToolOutput {
                content: format!("`{}` is now `{}`", card.id.as_str(), card.status),
                ok: true,
            }),
            Ok(None) => Ok(ToolOutput {
                content: format!("no kanban card `{id}`"),
                ok: false,
            }),
            Err(err) => Ok(ToolOutput {
                content: err.to_string(),
                ok: false,
            }),
        }
    }
}

pub(crate) struct KanbanShow;

impl Tool for KanbanShow {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kanban.show".into(),
            description: "Show one kanban card in full: status, assignee, claiming session, \
                priority, attempts, notes and last error."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the card id"}
                },
                "required": ["id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "kanban.show",
            arg_str(args, "id")?,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = KanbanCardId::new(arg_str(args, "id")?);
        let store = open_store()?;
        match open_card(&store, &id) {
            Ok(card) => {
                let mut content = format!(
                    "id: {}\ntitle: {}\nstatus: {}\npriority: {}\nattempts: {}\ncreated_ms: {}\nupdated_ms: {}\n",
                    card.id.as_str(),
                    card.title,
                    card.status,
                    card.priority,
                    card.attempts,
                    card.created_ms,
                    card.updated_ms
                );
                if let Some(assignee) = &card.assignee {
                    content.push_str(&format!("assignee: {assignee}\n"));
                }
                if let Some(session) = &card.session_id {
                    content.push_str(&format!("session: {}\n", session.as_str()));
                }
                if !card.depends_on.is_empty() {
                    content.push_str(&format!("depends_on: {}\n", card.depends_on));
                }
                if !card.description.is_empty() {
                    content.push_str(&format!("description: {}\n", card.description));
                }
                if let Some(error) = &card.last_error {
                    content.push_str(&format!("last_error: {error}\n"));
                }
                if !card.notes.is_empty() {
                    content.push_str(&format!("notes:\n{}\n", card.notes));
                }
                Ok(ToolOutput {
                    content: carried(content, ctx),
                    ok: true,
                })
            }
            Err(output) => Ok(output),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolRegistry;
    use vikram_contracts::SessionId;

    #[test]
    fn the_tools_are_registered_and_advertise_their_permissions() {
        let registry = ToolRegistry::with_builtins();

        let create = registry
            .get("kanban.create")
            .expect("kanban.create is registered");
        let spec = create.spec();
        assert_eq!(spec.name, "kanban.create");
        let required: Vec<&str> = spec.schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(required, vec!["title"]);
        let permission = create
            .permission(&json!({"title": "fix the flaky test"}))
            .unwrap();
        assert_eq!(permission.action, ActionKind::Write);
        assert_eq!(permission.side_effect, SideEffect::LocalMutation);

        for (name, action, side_effect) in [
            ("kanban.list", ActionKind::Read, SideEffect::None),
            ("kanban.show", ActionKind::Read, SideEffect::None),
            ("kanban.claim", ActionKind::Write, SideEffect::LocalMutation),
            (
                "kanban.update",
                ActionKind::Write,
                SideEffect::LocalMutation,
            ),
        ] {
            let tool = registry
                .get(name)
                .unwrap_or_else(|| panic!("{name} is registered"));
            let args = if name == "kanban.list" {
                json!({})
            } else {
                json!({"id": "kanban-1"})
            };
            let permission = tool.permission(&args).unwrap();
            assert_eq!(permission.action, action, "{name}");
            assert_eq!(permission.side_effect, side_effect, "{name}");
        }
    }

    #[test]
    fn a_card_created_listed_claimed_and_finished_through_the_tools() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir.path()) };

        let ctx = ToolContext {
            session: Some(SessionId::new("ses-worker")),
            ..ToolContext::default()
        };
        let created = KanbanCreate
            .run(&json!({"title": "audit the board", "priority": 3}), &ctx)
            .unwrap();
        assert!(created.ok, "{}", created.content);
        let id = created
            .content
            .split('`')
            .nth(1)
            .expect("the create output names the card id")
            .to_owned();

        let listed = KanbanList.run(&json!({"status": "ready"}), &ctx).unwrap();
        assert!(
            listed.ok && listed.content.contains(&id),
            "{}",
            listed.content
        );

        let claimed = KanbanClaim.run(&json!({"id": id}), &ctx).unwrap();
        assert!(claimed.ok, "{}", claimed.content);
        assert!(
            claimed.content.contains("ses-worker"),
            "{}",
            claimed.content
        );

        let other = ToolContext {
            session: Some(SessionId::new("ses-other")),
            ..ToolContext::default()
        };
        let second = KanbanClaim.run(&json!({"id": id}), &other).unwrap();
        assert!(!second.ok, "a claimed card cannot be claimed again");

        let done = KanbanUpdate
            .run(
                &json!({"id": id, "status": "done", "notes": "board audited"}),
                &ctx,
            )
            .unwrap();
        assert!(done.ok, "{}", done.content);
        assert!(done.content.contains("`done`"), "{}", done.content);

        let bad = KanbanUpdate
            .run(&json!({"id": id, "status": "ready"}), &ctx)
            .unwrap();
        assert!(!bad.ok, "done is terminal: {bad:?}");

        let shown = KanbanShow.run(&json!({"id": id}), &ctx).unwrap();
        assert!(shown.ok);
        assert!(shown.content.contains("status: done"), "{}", shown.content);
        assert!(shown.content.contains("board audited"), "{}", shown.content);
    }
}
