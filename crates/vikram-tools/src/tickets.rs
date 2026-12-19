//! Durable workspace ticket / kanban tools backed by `KernelStore` blackboard tuples
//! (`ticket.create`, `ticket.list`, `ticket.update`, `ticket.comment`, `ticket.delete`).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use vikram_kernel::{BlackboardTuple, KernelStore, now_ms};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const TICKETS_SPACE: &str = "tickets";
const TICKET_KIND: &str = "ticket";
const VALID_STATUSES: &[&str] = &["open", "in_progress", "blocked", "done"];
const VALID_PRIORITIES: &[&str] = &["low", "medium", "high", "urgent"];

/// A comment recorded on a [`WorkspaceTicket`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketComment {
    pub author: String,
    pub body: String,
    pub ts_ms: u64,
}

/// Persistent workspace ticket / kanban item stored in `KernelStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceTicket {
    pub id: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub priority: String,
    pub assignee: Option<String>,
    pub labels: Vec<String>,
    pub comments: Vec<TicketComment>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

fn validate_status(status: &str) -> Result<(), ToolError> {
    if VALID_STATUSES.contains(&status) {
        Ok(())
    } else {
        Err(ToolError::InvalidArguments(format!(
            "invalid ticket status `{status}`; expected one of: {}",
            VALID_STATUSES.join(", ")
        )))
    }
}

fn validate_priority(priority: &str) -> Result<(), ToolError> {
    if VALID_PRIORITIES.contains(&priority) {
        Ok(())
    } else {
        Err(ToolError::InvalidArguments(format!(
            "invalid ticket priority `{priority}`; expected one of: {}",
            VALID_PRIORITIES.join(", ")
        )))
    }
}

fn require_non_empty_string(input: &Value, field: &str) -> Result<String, ToolError> {
    input
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            ToolError::InvalidArguments(format!("missing non-empty string field `{field}`"))
        })
}

fn optional_string(input: &Value, field: &str) -> Result<Option<String>, ToolError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.to_owned())),
        Some(_) => Err(ToolError::InvalidArguments(format!(
            "field `{field}` must be a string"
        ))),
    }
}

fn parse_labels(val: Option<&Value>) -> Result<Vec<String>, ToolError> {
    match val {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut labels = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().ok_or_else(|| {
                    ToolError::InvalidArguments("`labels` elements must be strings".to_owned())
                })?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    labels.push(trimmed.to_owned());
                }
            }
            Ok(labels)
        }
        Some(_) => Err(ToolError::InvalidArguments(
            "`labels` must be an array of strings".to_owned(),
        )),
    }
}

async fn save_ticket(
    store: &KernelStore,
    owner: &str,
    ticket: &WorkspaceTicket,
) -> Result<(), ToolError> {
    let payload = serde_json::to_value(ticket)
        .map_err(|e| ToolError::ExecutionFailed(format!("failed serializing ticket: {e}")))?;
    store
        .put_tuple(BlackboardTuple {
            id: ticket.id.clone(),
            space: TICKETS_SPACE.to_owned(),
            kind: TICKET_KIND.to_owned(),
            payload,
            owner: owner.to_owned(),
            expires_ms: i64::MAX as u64,
            created_ms: ticket.created_ms,
        })
        .await?;
    Ok(())
}

async fn load_all_tickets(store: &KernelStore) -> Result<Vec<WorkspaceTicket>, ToolError> {
    let tuples = store
        .query_tuples(TICKETS_SPACE, Some(TICKET_KIND), 0)
        .await?;
    let mut tickets = Vec::with_capacity(tuples.len());
    for tuple in tuples {
        if let Ok(ticket) = serde_json::from_value::<WorkspaceTicket>(tuple.payload) {
            tickets.push(ticket);
        }
    }
    Ok(tickets)
}

async fn find_ticket(store: &KernelStore, id: &str) -> Result<WorkspaceTicket, ToolError> {
    let tuples = store
        .query_tuples(TICKETS_SPACE, Some(TICKET_KIND), 0)
        .await?;
    for tuple in tuples {
        if tuple.id == id
            && let Ok(ticket) = serde_json::from_value::<WorkspaceTicket>(tuple.payload)
        {
            return Ok(ticket);
        }
    }
    Err(ToolError::InvalidArguments(format!(
        "ticket `{id}` not found"
    )))
}

fn format_ticket_summary(ticket: &WorkspaceTicket) -> String {
    let assignee = ticket.assignee.as_deref().unwrap_or("-");
    let labels = if ticket.labels.is_empty() {
        String::new()
    } else {
        format!(" labels=[{}]", ticket.labels.join(","))
    };
    format!(
        "{} [{}] ({}) assignee={} comments={}{} | {}",
        ticket.id,
        ticket.status,
        ticket.priority,
        assignee,
        ticket.comments.len(),
        labels,
        ticket.title
    )
}

/// Creates a durable workspace ticket in `KernelStore` (`ticket.create`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TicketCreateTool;

#[async_trait]
impl Tool for TicketCreateTool {
    fn name(&self) -> &str {
        "ticket.create"
    }

    fn description(&self) -> &str {
        "Create a persistent workspace ticket in KernelStore under the `tickets` blackboard space. Use for work that outlives this session or needs human visibility (bugs found, features requested, multi-session tasks); check ticket.list first to avoid duplicates. Skip for work you can finish in this turn."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "Short ticket title" },
                "description": { "type": "string", "description": "Detailed description" },
                "priority": { "type": "string", "enum": ["low", "medium", "high", "urgent"], "default": "medium" },
                "assignee": { "type": "string", "description": "Optional assignee identifier" },
                "labels": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional labels"
                }
            },
            "required": ["title"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        Some("ticket.create".to_owned())
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let title = require_non_empty_string(&input, "title")?;
        let description = optional_string(&input, "description")?.unwrap_or_default();
        let priority = optional_string(&input, "priority")?.unwrap_or_else(|| "medium".to_owned());
        validate_priority(&priority)?;

        let assignee = optional_string(&input, "assignee")?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let labels = parse_labels(input.get("labels"))?;

        let now = now_ms();
        let hex8 = &Uuid::new_v4().simple().to_string()[..8];
        let id = format!("tkt-{hex8}");

        let ticket = WorkspaceTicket {
            id,
            title,
            description,
            status: "open".to_owned(),
            priority,
            assignee,
            labels,
            comments: Vec::new(),
            created_ms: now,
            updated_ms: now,
        };

        save_ticket(&ctx.store, &ctx.session_id, &ticket).await?;
        Ok(ToolOutput::ok(format!(
            "created {}",
            format_ticket_summary(&ticket)
        )))
    }
}

/// Lists persistent workspace tickets filtered by optional `status` and/or `assignee` (`ticket.list`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TicketListTool;

#[async_trait]
impl Tool for TicketListTool {
    fn name(&self) -> &str {
        "ticket.list"
    }

    fn description(&self) -> &str {
        "List workspace tickets from KernelStore, optionally filtered by status and/or assignee. Use at session start to pick up assigned or pending work and before creating a ticket to avoid duplicates."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "status": { "type": "string", "enum": ["open", "in_progress", "blocked", "done"] },
                "assignee": { "type": "string" }
            }
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let status_filter = optional_string(&input, "status")?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(ref status) = status_filter {
            validate_status(status)?;
        }
        let assignee_filter = optional_string(&input, "assignee")?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let mut tickets = load_all_tickets(&ctx.store).await?;
        tickets.retain(|t| {
            if let Some(ref st) = status_filter
                && &t.status != st
            {
                return false;
            }
            if let Some(ref who) = assignee_filter
                && t.assignee.as_deref() != Some(who.as_str())
            {
                return false;
            }
            true
        });

        tickets.sort_by(|a, b| {
            b.updated_ms
                .cmp(&a.updated_ms)
                .then_with(|| a.id.cmp(&b.id))
        });

        if tickets.is_empty() {
            return Ok(ToolOutput::ok("no matching tickets"));
        }

        let rows: Vec<String> = tickets.iter().map(format_ticket_summary).collect();
        Ok(ToolOutput::ok(rows.join("\n")))
    }
}

/// Updates fields on a persistent workspace ticket (`ticket.update`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TicketUpdateTool;

#[async_trait]
impl Tool for TicketUpdateTool {
    fn name(&self) -> &str {
        "ticket.update"
    }

    fn description(&self) -> &str {
        "Update status, priority, assignee, title, description, or labels of an existing workspace ticket. Use as ticket state changes (open -> in_progress -> done); keep it accurate rather than creating new tickets."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Ticket ID (e.g. tkt-1a2b3c4d)" },
                "status": { "type": "string", "enum": ["open", "in_progress", "blocked", "done"] },
                "priority": { "type": "string", "enum": ["low", "medium", "high", "urgent"] },
                "assignee": { "type": ["string", "null"] },
                "title": { "type": "string" },
                "description": { "type": "string" },
                "labels": {
                    "type": "array",
                    "items": { "type": "string" }
                }
            },
            "required": ["id"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        input
            .get("id")
            .and_then(Value::as_str)
            .map(|id| format!("ticket:{id}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let id = require_non_empty_string(&input, "id")?;
        let mut ticket = find_ticket(&ctx.store, &id).await?;

        if let Some(status) = optional_string(&input, "status")? {
            validate_status(&status)?;
            ticket.status = status;
        }
        if let Some(priority) = optional_string(&input, "priority")? {
            validate_priority(&priority)?;
            ticket.priority = priority;
        }
        if let Some(assignee_val) = input.get("assignee") {
            match assignee_val {
                Value::Null => ticket.assignee = None,
                Value::String(s) => {
                    let trimmed = s.trim();
                    ticket.assignee = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_owned())
                    };
                }
                _ => {
                    return Err(ToolError::InvalidArguments(
                        "`assignee` must be a string or null".to_owned(),
                    ));
                }
            }
        }
        if let Some(title) = optional_string(&input, "title")? {
            let trimmed = title.trim();
            if trimmed.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "`title` must not be empty".to_owned(),
                ));
            }
            ticket.title = trimmed.to_owned();
        }
        if let Some(description) = optional_string(&input, "description")? {
            ticket.description = description;
        }
        if input.get("labels").is_some() {
            ticket.labels = parse_labels(input.get("labels"))?;
        }

        ticket.updated_ms = now_ms();
        save_ticket(&ctx.store, &ctx.session_id, &ticket).await?;

        Ok(ToolOutput::ok(format!(
            "updated {}",
            format_ticket_summary(&ticket)
        )))
    }
}

/// Appends a comment to a persistent workspace ticket (`ticket.comment`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TicketCommentTool;

#[async_trait]
impl Tool for TicketCommentTool {
    fn name(&self) -> &str {
        "ticket.comment"
    }

    fn description(&self) -> &str {
        "Append a comment to an existing workspace ticket in KernelStore. Use to record findings, decisions, or handoff notes on a ticket that should survive the session."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Ticket ID (e.g. tkt-1a2b3c4d)" },
                "body": { "type": "string", "description": "Comment text" },
                "author": { "type": "string", "description": "Optional author name (defaults to agent/session)" }
            },
            "required": ["id", "body"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        input
            .get("id")
            .and_then(Value::as_str)
            .map(|id| format!("ticket:{id}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let id = require_non_empty_string(&input, "id")?;
        let body = require_non_empty_string(&input, "body")?;
        let author = optional_string(&input, "author")?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ctx.session_id.clone());

        let mut ticket = find_ticket(&ctx.store, &id).await?;
        let ts_ms = now_ms();
        ticket.comments.push(TicketComment {
            author,
            body,
            ts_ms,
        });
        ticket.updated_ms = ts_ms;

        save_ticket(&ctx.store, &ctx.session_id, &ticket).await?;
        Ok(ToolOutput::ok(format!(
            "comment added to {} (total comments: {})",
            ticket.id,
            ticket.comments.len()
        )))
    }
}

/// Deletes a persistent workspace ticket from KernelStore (`ticket.delete`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TicketDeleteTool;

#[async_trait]
impl Tool for TicketDeleteTool {
    fn name(&self) -> &str {
        "ticket.delete"
    }

    fn description(&self) -> &str {
        "Permanently delete a workspace ticket from KernelStore. Use only for duplicates, test artifacts, or mistaken tickets that should no longer appear in ticket.list; prefer ticket.update with status=done for finished work so history stays visible. Search ticket.list first to confirm the id; skip deleting anything you are not sure is a duplicate. Fails if the ticket id does not exist."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Ticket ID (e.g. tkt-1a2b3c4d)" }
            },
            "required": ["id"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::Mutating
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        input
            .get("id")
            .and_then(Value::as_str)
            .map(|id| format!("ticket:{id}"))
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let id = require_non_empty_string(&input, "id")?;
        let ticket = find_ticket(&ctx.store, &id).await?;
        ctx.store.delete_tuple(&ticket.id).await?;
        Ok(ToolOutput::ok(format!("deleted {}", ticket.id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::CapabilityLease;
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let lease =
            CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], false, 2);
        ToolContext {
            session_id: "test-tickets".to_owned(),
            step_seq: 1,
            workspace_root: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease,
            pre_approved: false,
        }
    }

    fn extract_ticket_id(output: &str) -> String {
        output
            .split_whitespace()
            .find(|tok| tok.starts_with("tkt-"))
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn create_list_filter_update_comment_and_errors() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;

        let created1 = TicketCreateTool
            .execute(
                json!({
                    "title": "Fix SQLite timeout",
                    "description": "Increase busy timeout",
                    "priority": "high",
                    "assignee": "alice",
                    "labels": ["db", "bug"]
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let id1 = extract_ticket_id(&created1.text);
        assert!(id1.starts_with("tkt-"));
        assert_eq!(id1.len(), 12);

        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        let created2 = TicketCreateTool
            .execute(
                json!({
                    "title": "Add LSP hover",
                    "priority": "low",
                    "assignee": "bob"
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        let id2 = extract_ticket_id(&created2.text);

        // List all -> sorted by updated_ms descending (id2 first).
        let list_all = TicketListTool
            .execute(json!({}), ctx.clone())
            .await
            .unwrap();
        let pos2 = list_all.text.find(&id2).unwrap();
        let pos1 = list_all.text.find(&id1).unwrap();
        assert!(pos2 < pos1);

        // Filter by assignee.
        let list_alice = TicketListTool
            .execute(json!({ "assignee": "alice" }), ctx.clone())
            .await
            .unwrap();
        assert!(list_alice.text.contains(&id1));
        assert!(!list_alice.text.contains(&id2));

        // Update id1 -> status in_progress, priority urgent.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let updated = TicketUpdateTool
            .execute(
                json!({
                    "id": id1,
                    "status": "in_progress",
                    "priority": "urgent",
                    "labels": ["db", "p0"]
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(updated.text.contains("[in_progress]"));
        assert!(updated.text.contains("(urgent)"));

        // Filter by status=in_progress.
        let list_in_prog = TicketListTool
            .execute(json!({ "status": "in_progress" }), ctx.clone())
            .await
            .unwrap();
        assert!(list_in_prog.text.contains(&id1));
        assert!(!list_in_prog.text.contains(&id2));

        // Comment on id1.
        let commented = TicketCommentTool
            .execute(
                json!({
                    "id": id1,
                    "body": "Confirmed busy_timeout=2000ms resolves lock contention.",
                    "author": "reviewer"
                }),
                ctx.clone(),
            )
            .await
            .unwrap();
        assert!(commented.text.contains("total comments: 1"));

        let stored = find_ticket(&ctx.store, &id1).await.unwrap();
        assert_eq!(stored.comments.len(), 1);
        assert_eq!(stored.comments[0].author, "reviewer");
        assert_eq!(stored.labels, vec!["db", "p0"]);

        // Invalid status & missing ticket errors.
        let bad_status = TicketUpdateTool
            .execute(json!({ "id": id1, "status": "wontfix" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(bad_status, ToolError::InvalidArguments(_)));

        let missing = TicketCommentTool
            .execute(json!({ "id": "tkt-00000000", "body": "hello" }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(missing, ToolError::InvalidArguments(_)));
    }

    #[tokio::test]
    async fn delete_removes_ticket_and_reports_missing() {
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        let created = TicketCreateTool
            .execute(json!({ "title": "Duplicate ticket" }), ctx.clone())
            .await
            .unwrap();
        let id = extract_ticket_id(&created.text);

        let deleted = TicketDeleteTool
            .execute(json!({ "id": id }), ctx.clone())
            .await
            .unwrap();
        assert!(deleted.text.contains(&format!("deleted {id}")));
        assert!(find_ticket(&ctx.store, &id).await.is_err());

        let listed = TicketListTool
            .execute(json!({}), ctx.clone())
            .await
            .unwrap();
        assert!(!listed.text.contains(&id));

        let missing = TicketDeleteTool
            .execute(json!({ "id": id }), ctx)
            .await
            .unwrap_err();
        assert!(matches!(missing, ToolError::InvalidArguments(_)));
    }
}
