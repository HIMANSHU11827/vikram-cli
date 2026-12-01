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

/// How far back agent routing scans recorded experiences — wider than the per-agent model scan
/// because one call must see every eligible participant's record at once (same bar
/// `hive.delegate` sets in `tools::hive_roster`).
const AGENT_ROUTE_SCAN: usize = 200;

/// Recorded experiences an eligible participant needs in the routing category before
/// `ticket.assign` prefers them — the same evidence bar model routing uses. Below it the
/// explicit `assignee` stays the only way to staff: routing is advisory, never a refusal of
/// an honest call and never a guess.
const AGENT_ROUTE_MIN_SAMPLES: usize = 5;

/// The agent id a participant key claims in the experience table's spelling. Experiences record
/// `agent_id` as the session's `BotId` (or `"main"`), while ticket keys are `bot:<id>`; stripping
/// the prefix is the only translation the two key spaces share.
fn participant_agent_id(key: &str) -> &str {
    key.strip_prefix("bot:").unwrap_or(key)
}

/// The best-ranked score whose agent is an eligible participant with enough samples. Scores
/// arrive best-first, so the first eligible match is the top scorer *among participants* — a
/// better agent who is not on this ticket cannot win work it was never eligible for.
fn pick_routed_assignee<'a>(
    scores: &[vikram_evolution::routing::AgentScore],
    participants: &'a [TicketParticipantRow],
) -> Option<&'a TicketParticipantRow> {
    scores
        .iter()
        .filter(|score| score.samples >= AGENT_ROUTE_MIN_SAMPLES)
        .find_map(|score| {
            participants.iter().find(|p| {
                (p.can_write || p.can_admin)
                    && participant_agent_id(&p.participant_key) == score.agent
            })
        })
}

/// The eligible participant recorded outcomes argue for `category`, or `None` when no
/// participant clears the sample bar — `None` keeps the call an explicit-assignee matter.
fn routed_assignee(
    inner: &crate::runtime::RuntimeInner,
    participants: &[TicketParticipantRow],
    category: &str,
) -> Option<TicketParticipantRow> {
    let experiences = {
        let engine = inner.learning.evolution.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime evolution lock mutex poisoned; recovering");
            e.into_inner()
        });
        engine.experience.list(None, AGENT_ROUTE_SCAN).ok()?
    };
    let scores = vikram_evolution::routing::score_agents(&experiences, category);
    pick_routed_assignee(&scores, participants).cloned()
}

pub(crate) struct TicketAssign;

impl Tool for TicketAssign {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ticket.assign".into(),
            description: "Assign work on a ticket to a participant — the unit of staffed work \
                several agents divide a ticket into. Only the owner and admin participants may \
                create assignments; the assignee should already be a participant (`ticket.\
                add_participant`) or the assignment points at a key nobody can claim. When \
                `assignee` is omitted, recorded outcomes pick the eligible participant with the \
                best success rate for `category` (the ticket's `kind` unless `category` names one) \
                — only when one has enough samples; otherwise pass `assignee` explicitly. \
                Creating one moves an `open` ticket to `in_progress`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "the ticket id"},
                    "assignee": {"type": "string", "description": "participant key the work is assigned to, in the ticket's key space; omit to route by recorded outcomes"},
                    "title": {"type": "string", "description": "what this piece of work is"},
                    "description": {"type": "string", "description": "the brief the assignee reads"},
                    "kind": {"type": "string", "description": "the assignee's participant kind: agent (default), bot, user, hive_member; ignored when `assignee` is omitted — the routed participant's own kind is used"},
                    "category": {"type": "string", "description": "routing category for recorded outcomes; the ticket's `kind` when omitted"}
                },
                "required": ["id", "title"]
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
        let title = arg_str(args, "title")?;
        let explicit = args
            .get("assignee")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|assignee| !assignee.is_empty());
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
        // An explicit `assignee` is always honored — routing only fills the slot when the caller
        // left it open, and only among participants who can actually take work (can_write or
        // can_admin, the same bar `TicketManager::can_write` applies).
        let (assignee, assignee_kind, routed_note) = match explicit {
            Some(assignee) => (
                assignee.to_owned(),
                args.get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("agent")
                    .to_owned(),
                None,
            ),
            None => {
                let category = args
                    .get("category")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|category| !category.is_empty())
                    .unwrap_or(ticket.kind.as_str());
                let Some(runtime) = ctx.runtime.as_ref() else {
                    return Ok(ToolOutput {
                        content: "ticket.assign without `assignee` routes by recorded \
                                  outcomes, which needs a live runtime — pass `assignee` \
                                  explicitly"
                            .into(),
                        ok: false,
                    });
                };
                let participants = match mgr.participants(&id) {
                    Ok(participants) => participants,
                    Err(err) => {
                        return Ok(ToolOutput {
                            content: err,
                            ok: false,
                        });
                    }
                };
                match routed_assignee(runtime, &participants, category) {
                    Some(participant) => {
                        let note = format!(
                            "routed to `{}`: best recorded `{category}` outcomes among eligible participants",
                            participant.participant_key
                        );
                        (
                            participant.participant_key.clone(),
                            participant.participant_kind.clone(),
                            Some(note),
                        )
                    }
                    None => {
                        return Ok(ToolOutput {
                            content: format!(
                                "no eligible participant has at least {AGENT_ROUTE_MIN_SAMPLES} \
                                 recorded `{category}` outcomes to route by — pass `assignee` \
                                 explicitly"
                            ),
                            ok: false,
                        });
                    }
                }
            }
        };
        match mgr.create_assignment(
            &id,
            &assignee,
            &assignee_kind,
            None,
            &title,
            args.get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
            None,
            None,
            now,
        ) {
            Ok(assignment) => {
                let mut content = format!(
                    "assignment `{}` created on `{id}` for `{assignee}`: {title} (status: {})",
                    assignment.id.as_str(),
                    assignment.status
                );
                if let Some(note) = routed_note {
                    content.push_str(&format!(" — {note}"));
                }
                Ok(ToolOutput { content, ok: true })
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_evolution::routing::AgentScore;

    fn participant(key: &str, can_write: bool, can_admin: bool) -> TicketParticipantRow {
        TicketParticipantRow {
            ticket: TicketId::generate(),
            participant_key: key.to_owned(),
            participant_kind: "bot".to_owned(),
            entity_id: None,
            user_id: None,
            role: "member".to_owned(),
            can_read: true,
            can_write,
            can_admin,
            joined_ms: 1,
        }
    }

    fn score(agent: &str, samples: usize) -> AgentScore {
        AgentScore {
            agent: agent.to_owned(),
            samples,
            successes: samples,
            rate: 1.0,
            last_ms: 1,
        }
    }

    #[test]
    fn participant_agent_id_strips_the_bot_prefix() {
        assert_eq!(participant_agent_id("bot:bot-a"), "bot-a");
        assert_eq!(participant_agent_id("agent:x"), "agent:x");
        assert_eq!(participant_agent_id("main"), "main");
    }

    #[test]
    fn routed_assignee_picks_top_scorer_among_eligible_participants() {
        let participants = vec![
            participant("bot:bot-a", true, false),
            participant("bot:bot-b", true, false),
            participant("bot:bot-c", false, false),
        ];
        // Scores arrive best-first: bot-c outscores everyone but cannot take work, so the
        // first *eligible* match wins.
        let scores = vec![score("bot-c", 9), score("bot-b", 7), score("bot-a", 6)];
        let picked = pick_routed_assignee(&scores, &participants).unwrap();
        assert_eq!(picked.participant_key, "bot:bot-b");
    }

    #[test]
    fn routed_assignee_needs_the_sample_bar() {
        let participants = vec![participant("bot:bot-a", true, false)];
        let scores = vec![score("bot-a", AGENT_ROUTE_MIN_SAMPLES - 1)];
        assert!(pick_routed_assignee(&scores, &participants).is_none());
        let scores = vec![score("bot-a", AGENT_ROUTE_MIN_SAMPLES)];
        assert!(pick_routed_assignee(&scores, &participants).is_some());
    }

    #[test]
    fn routed_assignee_skips_agents_not_on_the_ticket() {
        let participants = vec![participant("bot:bot-a", true, false)];
        let scores = vec![score("bot-elsewhere", 50), score("bot-a", 5)];
        let picked = pick_routed_assignee(&scores, &participants).unwrap();
        assert_eq!(picked.participant_key, "bot:bot-a");
    }

    #[test]
    fn admin_without_write_still_counts_as_eligible() {
        let participants = vec![participant("bot:bot-a", false, true)];
        let scores = vec![score("bot-a", 5)];
        assert!(pick_routed_assignee(&scores, &participants).is_some());
    }
}
