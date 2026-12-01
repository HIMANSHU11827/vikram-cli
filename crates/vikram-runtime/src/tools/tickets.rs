//! `ticket.*` — the shared multi-agent work record.
//!
//! Tickets live in the store's `tickets` tables through `TicketManager`, so they survive
//! restarts and every process sharing `$VIKRAM_HOME` sees the same ones: participants,
//! assignments and a message journal with per-message visibility. They are the record several
//! agents coordinate *through*; a solo queue item a session claims and finishes is `kanban.*`.
//! The manager enforces participant authz itself — the owner and `can_write`/`can_admin`
//! participants may post, and visibility rules decide who reads which message.

use serde_json::{Value, json};
use std::sync::Arc;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, TicketId, Trust, VikramError};
use vikram_store::{Store, TicketParticipantRow, TicketRow};

use crate::config::database_path;
use crate::tickets::TicketManager;
use crate::tools::*;

fn open_store() -> Result<Store, VikramError> {
    Store::open(&database_path()).map_err(|e| VikramError::Storage(e.to_string()))
}

/// The live runtime's manager when there is one — same store connection the session already
/// uses — else a fresh handle on the database file, the way `kanban.*` opens its store.
fn manager(ctx: &ToolContext) -> Result<TicketManager, VikramError> {
    if let Some(runtime) = ctx.runtime.as_ref() {
        return Ok(TicketManager::new(runtime.tickets.manager.store()));
    }
    Ok(TicketManager::new(Arc::new(open_store()?)))
}

/// Who is calling, in the key space tickets already use: `bot:<name>` for a bot session (the
/// same spelling memory scopes use), the agent name for a background agent, else the session
/// id. A call with none of them cannot be attributed, so writes are refused.
fn caller(ctx: &ToolContext) -> Option<(String, &'static str)> {
    if let Some(bot) = ctx.bot.as_deref()
        && !bot.is_empty()
    {
        return Some((format!("bot:{bot}"), "bot"));
    }
    if let Some(agent) = ctx.agent.as_deref()
        && !agent.is_empty()
    {
        return Some((agent.to_owned(), "agent"));
    }
    ctx.session
        .as_ref()
        .map(|session| (session.as_str().to_owned(), "session"))
}

fn open_ticket(mgr: &TicketManager, id: &TicketId) -> Result<vikram_store::TicketRow, ToolOutput> {
    match mgr.get(id) {
        Ok(Some(ticket)) => Ok(ticket),
        Ok(None) => Err(ToolOutput {
            content: format!("no ticket `{id}`"),
            ok: false,
        }),
        Err(err) => Err(ToolOutput {
            content: err,
            ok: false,
        }),
    }
}

fn describe(ticket: &vikram_store::TicketRow) -> String {
    format!(
        "{}  {}  {}  {}  {}",
        ticket.id.as_str(),
        ticket.kind,
        ticket.status,
        ticket.owner_key,
        ticket.title
    )
}

/// How many messages `ticket.show` prints before `carried` takes over; the journal can be long
/// and the row fields are what the model usually needs first.
const SHOW_MESSAGES: usize = 20;

pub(crate) struct TicketCreate;

impl Tool for TicketCreate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.create".into(),
            description: "Open a ticket — the shared multi-agent work record several agents \
                coordinate through (participants, assignments, a message journal). Use it for \
                work more than one agent works on; a solo queue item a session claims and \
                finishes is `kanban.*`. You become the owner and may post with `ticket.message`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "what the ticket asks for"},
                    "request": {"type": "string", "description": "the brief others read before working it"},
                    "description": {"type": "string", "description": "extra context; not part of the request"},
                    "kind": {"type": "string", "description": "ticket kind; `general` when omitted"},
                    "parent": {"type": "string", "description": "parent ticket id, for a sub-task of an existing ticket"}
                },
                "required": ["title"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "ticket.create",
            arg_str(args, "title")?,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let title = arg_str(args, "title")?;
        let Some((owner_key, owner_kind)) = caller(ctx) else {
            return Ok(ToolOutput {
                content:
                    "ticket.create needs a bot, agent or session identity to own the ticket as"
                        .into(),
                ok: false,
            });
        };
        let parent = args
            .get("parent")
            .and_then(Value::as_str)
            .map(TicketId::new);
        let mgr = manager(ctx)?;
        if let Some(parent) = &parent
            && mgr.get(parent).map_err(VikramError::Storage)?.is_none()
        {
            return Ok(ToolOutput {
                content: format!("no ticket `{parent}` to parent under"),
                ok: false,
            });
        }
        let now = crate::types::now_ms();
        let ticket = match mgr.create(
            &owner_key,
            owner_kind,
            args.get("kind")
                .and_then(Value::as_str)
                .unwrap_or("general"),
            &title,
            args.get("request").and_then(Value::as_str).unwrap_or(""),
            args.get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
            None,
            parent,
            None,
            ctx.session.clone(),
            now,
        ) {
            Ok(ticket) => ticket,
            Err(err) => {
                return Ok(ToolOutput {
                    content: err,
                    ok: false,
                });
            }
        };
        // The owner joins as an admin participant, the same row the CLI's `tickets new` and the
        // typed `create_*_ticket` helpers write, so the creator can post and read at once.
        if let Err(err) = mgr.add_participant(&TicketParticipantRow {
            ticket: ticket.id.clone(),
            participant_key: owner_key,
            participant_kind: owner_kind.to_owned(),
            entity_id: None,
            user_id: None,
            role: "owner".to_owned(),
            can_read: true,
            can_write: true,
            can_admin: true,
            joined_ms: now,
        }) {
            return Ok(ToolOutput {
                content: format!(
                    "ticket `{}` was created but the owner participant row failed: {err}",
                    ticket.id.as_str()
                ),
                ok: false,
            });
        }
        Ok(ToolOutput {
            content: format!(
                "ticket `{}` created as `open` — read it with ticket.show, post with ticket.message",
                ticket.id.as_str()
            ),
            ok: true,
        })
    }
}

pub(crate) struct TicketList;

impl Tool for TicketList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.list".into(),
            description: "List tickets — the shared work record other agents coordinate on — \
                optionally filtered by status or kind. For the claimable work queue use \
                `kanban.list` instead."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "status": {"type": "string", "description": "open|in_progress|completed|failed|cancelled|reopened"},
                    "kind": {"type": "string", "description": "only tickets of this kind"}
                }
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "ticket.list",
            "tickets",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let status = args.get("status").and_then(Value::as_str);
        let kind = args.get("kind").and_then(Value::as_str);
        let mgr = manager(ctx)?;
        let mut rows = match mgr.list() {
            Ok(rows) => rows,
            Err(err) => {
                return Ok(ToolOutput {
                    content: err,
                    ok: false,
                });
            }
        };
        if let Some(status) = status {
            rows.retain(|t| t.status == status);
        }
        if let Some(kind) = kind {
            rows.retain(|t| t.kind == kind);
        }
        if rows.is_empty() {
            return Ok(ToolOutput {
                content: "no tickets".into(),
                ok: true,
            });
        }
        Ok(ToolOutput {
            content: carried(
                rows.iter().map(describe).collect::<Vec<_>>().join("\n"),
                ctx,
            ),
            ok: true,
        })
    }
}

pub(crate) struct TicketShow;

impl Tool for TicketShow {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.show".into(),
            description: "Show one ticket in full: row fields, participants and the last \
                messages its visibility rules let you read. Read before posting so the journal \
                stays the record of what actually happened."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the ticket id, as ticket.list or ticket.create printed it"}
                },
                "required": ["id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "ticket.show",
            arg_str(args, "id")?,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = TicketId::new(arg_str(args, "id")?);
        let mgr = manager(ctx)?;
        let ticket = match open_ticket(&mgr, &id) {
            Ok(ticket) => ticket,
            Err(output) => return Ok(output),
        };
        let mut content = format!(
            "id: {}\nkind: {}\nstatus: {}\nowner: {} ({})\ntitle: {}\n",
            ticket.id.as_str(),
            ticket.kind,
            ticket.status,
            ticket.owner_key,
            ticket.owner_kind,
            ticket.title
        );
        if !ticket.request.is_empty() {
            content.push_str(&format!("request: {}\n", ticket.request));
        }
        if !ticket.description.is_empty() {
            content.push_str(&format!("description: {}\n", ticket.description));
        }
        if let Some(parent) = &ticket.parent_ticket {
            content.push_str(&format!("parent: {}\n", parent.as_str()));
        }
        if let Some(result) = &ticket.result {
            content.push_str(&format!("result: {result}\n"));
        }
        if let Some(failure) = &ticket.failure_reason {
            content.push_str(&format!("failure: {failure}\n"));
        }
        content.push_str(&format!(
            "created_ms: {}\nupdated_ms: {}\n",
            ticket.created_ms, ticket.updated_ms
        ));
        if let Some(closed) = ticket.closed_ms {
            content.push_str(&format!("closed_ms: {closed}\n"));
        }
        content.push_str("participants:\n");
        match mgr.participants(&id) {
            Ok(participants) => {
                if participants.is_empty() {
                    content.push_str("  (none)\n");
                }
                for p in participants {
                    content.push_str(&format!(
                        "  - {} ({}) role={} read={} write={} admin={}\n",
                        p.participant_key,
                        p.participant_kind,
                        p.role,
                        p.can_read,
                        p.can_write,
                        p.can_admin
                    ));
                }
            }
            Err(err) => content.push_str(&format!("  (unreadable: {err})\n")),
        }
        // Messages are read as the caller: a viewer who is not owner/participant gets the
        // manager's refusal, reported as-is rather than silently widened.
        let viewer = caller(ctx)
            .map(|(key, _)| key)
            .unwrap_or_else(|| ticket.owner_key.clone());
        match mgr.messages_for(&id, &viewer) {
            Ok(messages) => {
                let shown: Vec<_> = messages.iter().rev().take(SHOW_MESSAGES).collect();
                if shown.is_empty() {
                    content.push_str("messages: (none visible)\n");
                } else {
                    content.push_str(&format!(
                        "messages (last {}, as `{viewer}`):\n",
                        shown.len()
                    ));
                    for m in shown.into_iter().rev() {
                        content.push_str(&format!(
                            "  [{}] {} ({}): {}\n",
                            m.ts_ms, m.author_key, m.visibility, m.content
                        ));
                    }
                }
            }
            Err(err) => content.push_str(&format!("messages: unreadable — {err}\n")),
        }
        Ok(ToolOutput {
            content: carried(content, ctx),
            ok: true,
        })
    }
}

pub(crate) struct TicketMessage;

impl Tool for TicketMessage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.message".into(),
            description: "Post a message to a ticket's journal as this session's identity. Only \
                the owner and write-capable participants may post — the manager refuses anyone \
                else, and `visibility: internal` needs admin. This is how agents coordinate on a \
                ticket; it is not the turn's reply to the user."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the ticket id"},
                    "content": {"type": "string", "description": "what to post to the journal"},
                    "visibility": {"type": "string", "description": "shared (default), private, or internal for owner/admin eyes only"}
                },
                "required": ["id", "content"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "ticket.message",
            arg_str(args, "id")?,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = TicketId::new(arg_str(args, "id")?);
        let content = arg_str(args, "content")?;
        let Some((author_key, author_kind)) = caller(ctx) else {
            return Ok(ToolOutput {
                content: "ticket.message needs a bot, agent or session identity to post as".into(),
                ok: false,
            });
        };
        let visibility = args
            .get("visibility")
            .and_then(Value::as_str)
            .unwrap_or("shared");
        let mgr = manager(ctx)?;
        let now = crate::types::now_ms();
        match mgr.post_message(
            &id,
            &author_key,
            author_kind,
            &content,
            visibility,
            None,
            now,
        ) {
            Ok(_) => Ok(ToolOutput {
                content: format!("posted to `{id}` as `{author_key}` ({visibility})"),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: err,
                ok: false,
            }),
        }
    }
}

/// Staffing a ticket is an admin act: the ticket owner or a participant whose row carries
/// `can_admin`. The manager records the event either way, so the check lives here where the
/// caller's identity is known — a plain write participant may post but not re-staff.
fn require_admin(
    mgr: &TicketManager,
    ticket: &TicketRow,
    caller_key: &str,
) -> Result<(), ToolOutput> {
    if mgr.is_owner(ticket, caller_key) || mgr.can_admin(&ticket.id, caller_key) {
        return Ok(());
    }
    Err(ToolOutput {
        content: format!(
            "`{caller_key}` may not staff ticket `{}` — only the owner and admin participants can",
            ticket.id.as_str()
        ),
        ok: false,
    })
}

/// Bool arg with a default, for the participant permission flags.
fn arg_bool(args: &Value, name: &str, default: bool) -> bool {
    args.get(name).and_then(Value::as_bool).unwrap_or(default)
}

pub(crate) struct TicketAddParticipant;

impl Tool for TicketAddParticipant {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.add_participant".into(),
            description: "Add a participant to a ticket — the shared multi-agent record — so \
                another agent, bot or user can read, post and be assigned work on it. Only the \
                ticket owner and admin participants may staff it; a member with write access can \
                post but not add anyone. New members default to read+write, no admin."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the ticket id"},
                    "key": {"type": "string", "description": "participant key, e.g. `bot:name` or an agent name — the same key space ticket.show prints"},
                    "kind": {"type": "string", "description": "participant kind: agent (default), bot, user, hive_member"},
                    "role": {"type": "string", "description": "label for the role, e.g. member or reviewer; `member` when omitted"},
                    "can_read": {"type": "boolean", "description": "may read the journal (default true)"},
                    "can_write": {"type": "boolean", "description": "may post messages and take assignments (default true)"},
                    "can_admin": {"type": "boolean", "description": "may staff the ticket and post internal notes (default false)"}
                },
                "required": ["id", "key"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "ticket.add_participant",
            arg_str(args, "id")?,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = TicketId::new(arg_str(args, "id")?);
        let key = arg_str(args, "key")?;
        let Some((caller_key, _)) = caller(ctx) else {
            return Ok(ToolOutput {
                content: "ticket.add_participant needs a bot, agent or session identity to act as"
                    .into(),
                ok: false,
            });
        };
        let mgr = manager(ctx)?;
        let ticket = match open_ticket(&mgr, &id) {
            Ok(ticket) => ticket,
            Err(output) => return Ok(output),
        };
        if let Err(output) = require_admin(&mgr, &ticket, &caller_key) {
            return Ok(output);
        }
        let now = crate::types::now_ms();
        let row = TicketParticipantRow {
            ticket: id.clone(),
            participant_key: key.clone(),
            participant_kind: args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("agent")
                .to_owned(),
            entity_id: None,
            user_id: None,
            role: args
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("member")
                .to_owned(),
            can_read: arg_bool(args, "can_read", true),
            can_write: arg_bool(args, "can_write", true),
            can_admin: arg_bool(args, "can_admin", false),
            joined_ms: now,
        };
        match mgr.add_participant(&row) {
            Ok(()) => Ok(ToolOutput {
                content: format!(
                    "`{key}` added to `{id}` as {} (read={} write={} admin={})",
                    row.role, row.can_read, row.can_write, row.can_admin
                ),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: err,
                ok: false,
            }),
        }
    }
}

pub(crate) struct TicketRemoveParticipant;

impl Tool for TicketRemoveParticipant {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.remove_participant".into(),
            description: "Remove a participant from a ticket. Only the owner and admin \
                participants may staff it, and the ticket owner cannot be removed — their key is \
                what ownership and admin checks resolve against."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the ticket id"},
                    "key": {"type": "string", "description": "participant key to remove, as ticket.show prints it"}
                },
                "required": ["id", "key"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "ticket.remove_participant",
            arg_str(args, "id")?,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = TicketId::new(arg_str(args, "id")?);
        let key = arg_str(args, "key")?;
        let Some((caller_key, _)) = caller(ctx) else {
            return Ok(ToolOutput {
                content:
                    "ticket.remove_participant needs a bot, agent or session identity to act as"
                        .into(),
                ok: false,
            });
        };
        let mgr = manager(ctx)?;
        let ticket = match open_ticket(&mgr, &id) {
            Ok(ticket) => ticket,
            Err(output) => return Ok(output),
        };
        if let Err(output) = require_admin(&mgr, &ticket, &caller_key) {
            return Ok(output);
        }
        if key == ticket.owner_key {
            return Ok(ToolOutput {
                content: format!(
                    "`{key}` owns `{id}` and cannot be removed — transfer ownership first"
                ),
                ok: false,
            });
        }
        let now = crate::types::now_ms();
        match mgr.remove_participant(&id, &key, &caller_key, now) {
            Ok(()) => Ok(ToolOutput {
                content: format!("`{key}` removed from `{id}`"),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: err,
                ok: false,
            }),
        }
    }
}

pub(crate) struct TicketAssign;

impl Tool for TicketAssign {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.assign".into(),
            description: "Assign work on a ticket to a participant — the unit of staffed work \
                several agents divide a ticket into. Only the owner and admin participants may \
                create assignments; the assignee should already be a participant (`ticket.\
                add_participant`) or the assignment points at a key nobody can claim. Creating \
                one moves an `open` ticket to `in_progress`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the ticket id"},
                    "assignee": {"type": "string", "description": "participant key the work is assigned to, in the ticket's key space"},
                    "title": {"type": "string", "description": "what this piece of work is"},
                    "description": {"type": "string", "description": "the brief the assignee reads"},
                    "kind": {"type": "string", "description": "the assignee's participant kind: agent (default), bot, user, hive_member"}
                },
                "required": ["id", "assignee", "title"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "ticket.assign",
            arg_str(args, "id")?,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = TicketId::new(arg_str(args, "id")?);
        let assignee = arg_str(args, "assignee")?;
        let title = arg_str(args, "title")?;
        let Some((caller_key, _)) = caller(ctx) else {
            return Ok(ToolOutput {
                content: "ticket.assign needs a bot, agent or session identity to act as".into(),
                ok: false,
            });
        };
        let mgr = manager(ctx)?;
        let ticket = match open_ticket(&mgr, &id) {
            Ok(ticket) => ticket,
            Err(output) => return Ok(output),
        };
        if let Err(output) = require_admin(&mgr, &ticket, &caller_key) {
            return Ok(output);
        }
        let now = crate::types::now_ms();
        match mgr.create_assignment(
            &id,
            &assignee,
            args.get("kind")
                .and_then(Value::as_str)
                .unwrap_or("agent"),
            None,
            &title,
            args.get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
            None,
            None,
            now,
        ) {
            Ok(assignment) => Ok(ToolOutput {
                content: format!(
                    "assignment `{}` created on `{id}` for `{assignee}`: {title} (status: assigned)",
                    assignment.id.as_str()
                ),
                ok: true,
            }),
            Err(err) => Ok(ToolOutput {
                content: err,
                ok: false,
            }),
        }
    }
}

pub(crate) struct TicketAssignments;

impl Tool for TicketAssignments {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.assignments".into(),
            description: "List the assignments on a ticket: who each piece of work went to, its \
                status and title. `ticket.show` covers participants and the journal; this is the \
                work-division half of the same record."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the ticket id"}
                },
                "required": ["id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "ticket.assignments",
            arg_str(args, "id")?,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let id = TicketId::new(arg_str(args, "id")?);
        let mgr = manager(ctx)?;
        if let Err(output) = open_ticket(&mgr, &id) {
            return Ok(output);
        }
        match mgr.assignments(&id) {
            Ok(rows) => {
                if rows.is_empty() {
                    return Ok(ToolOutput {
                        content: "no assignments".into(),
                        ok: true,
                    });
                }
                let text = rows
                    .iter()
                    .map(|a| {
                        format!(
                            "{}  {}  {} -> {} ({})",
                            a.id.as_str(),
                            a.status,
                            a.title,
                            a.assignee_key,
                            a.assignee_kind
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(ToolOutput {
                    content: carried(text, ctx),
                    ok: true,
                })
            }
            Err(err) => Ok(ToolOutput {
                content: err,
                ok: false,
            }),
        }
    }
}
