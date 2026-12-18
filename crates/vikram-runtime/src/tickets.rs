//! Unified Ticket System manager.
//!
//! One engine for all three participant models (Hive teams, independent bots,
//! sub-agents). Participant type only changes collaboration/visibility rules,
//! never the storage or lifecycle. Persistence goes through `vikram_store`,
//! so tickets, participants, messages, assignments and events survive restarts.

// Every method maps a row of the ticket schema; grouping those fields into a struct would only
// move the same parameters one level down.
#![allow(clippy::too_many_arguments)]

use std::sync::Arc;

use vikram_contracts::{
    AssignmentId, EntityId, HiveId, SessionId, TicketEventId, TicketId, TicketMessageId, UserId,
};
use vikram_store::{
    AssignmentRow, Store, TicketEventRow, TicketMessageRow, TicketParticipantRow, TicketRow,
};

pub struct TicketManager {
    store: Arc<Store>,
}

impl TicketManager {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    pub fn store(&self) -> Arc<Store> {
        Arc::clone(&self.store)
    }

    // ---- tickets ---------------------------------------------------------

    pub fn create(
        &self,
        owner_key: &str,
        owner_kind: &str,
        kind: &str,
        title: &str,
        request: &str,
        description: &str,
        strategy: Option<&str>,
        parent_ticket: Option<TicketId>,
        hive_id: Option<HiveId>,
        session_id: Option<SessionId>,
        now_ms: u64,
    ) -> Result<TicketRow, String> {
        let row = TicketRow {
            id: TicketId::generate(),
            owner_key: owner_key.to_owned(),
            owner_kind: owner_kind.to_owned(),
            title: title.to_owned(),
            description: description.to_owned(),
            request: request.to_owned(),
            kind: kind.to_owned(),
            status: "open".to_owned(),
            parent_ticket,
            hive_id,
            session_id,
            strategy: strategy.map(str::to_owned),
            result: None,
            failure_reason: None,
            created_ms: now_ms,
            updated_ms: now_ms,
            closed_ms: None,
            priority: 0,
        };
        self.store.create_ticket(&row).map_err(|e| e.to_string())
    }

    pub fn get(&self, id: &TicketId) -> Result<Option<TicketRow>, String> {
        self.store.get_ticket(id).map_err(|e| e.to_string())
    }

    pub fn list(&self) -> Result<Vec<TicketRow>, String> {
        self.store.list_tickets().map_err(|e| e.to_string())
    }

    pub fn list_by_owner(&self, owner_key: &str) -> Result<Vec<TicketRow>, String> {
        self.store
            .list_tickets_by_owner(owner_key)
            .map_err(|e| e.to_string())
    }

    pub fn list_by_kind(&self, kind: &str) -> Result<Vec<TicketRow>, String> {
        self.store
            .list_tickets_by_kind(kind)
            .map_err(|e| e.to_string())
    }

    pub fn list_by_status(&self, status: &str) -> Result<Vec<TicketRow>, String> {
        self.store
            .list_tickets_by_status(status)
            .map_err(|e| e.to_string())
    }

    pub fn children(&self, parent: &TicketId) -> Result<Vec<TicketRow>, String> {
        self.store
            .list_child_tickets(parent)
            .map_err(|e| e.to_string())
    }

    pub fn search(&self, query: &str) -> Result<Vec<TicketRow>, String> {
        self.store.search_tickets(query).map_err(|e| e.to_string())
    }

    /// Wholesale row update for descriptive fields only. Identity, ownership,
    /// kind, links, status and timestamps are owned by the lifecycle methods
    /// (`create`, `set_status`, `close`, `reopen`, `cancel`, `set_result`,
    /// `set_failure`) and are restored from the stored row here, so a caller
    /// cannot reassign a ticket or forge a terminal state through `update`.
    pub fn update(&self, row: &TicketRow) -> Result<(), String> {
        let stored = self
            .store
            .get_ticket(&row.id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("ticket {} not found", row.id.as_str()))?;
        let mut merged = row.clone();
        merged.owner_key = stored.owner_key;
        merged.owner_kind = stored.owner_kind;
        merged.kind = stored.kind;
        merged.status = stored.status;
        merged.parent_ticket = stored.parent_ticket;
        merged.hive_id = stored.hive_id;
        merged.session_id = stored.session_id;
        merged.created_ms = stored.created_ms;
        merged.closed_ms = stored.closed_ms;
        self.store.update_ticket(&merged).map_err(|e| e.to_string())
    }

    /// Non-terminal statuses that carry no `closed_ms` semantics. Terminal
    /// transitions (`completed`, `failed`, `cancelled`) and `reopened` go
    /// through `close`/`set_failure`/`cancel`/`reopen`, which also record the
    /// matching lifecycle event — setting them here would split the event log
    /// from the row state.
    pub fn set_status(
        &self,
        id: &TicketId,
        status: &str,
        actor: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        if !matches!(status, "open" | "in_progress") {
            return Err(format!(
                "ticket status `{status}` must go through close/cancel/set_failure/reopen"
            ));
        }
        self.store
            .set_ticket_status(id, status, now_ms)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(
            id,
            "status_change",
            Some(actor),
            serde_json::json!({"status": status}),
            now_ms,
        );
        Ok(())
    }

    pub fn close(&self, id: &TicketId, actor: &str, now_ms: u64) -> Result<(), String> {
        self.store
            .set_ticket_status(id, "completed", now_ms)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(id, "closed", Some(actor), serde_json::json!({}), now_ms);
        Ok(())
    }

    pub fn reopen(&self, id: &TicketId, actor: &str, now_ms: u64) -> Result<(), String> {
        self.store
            .reopen_ticket(id, now_ms)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(id, "reopened", Some(actor), serde_json::json!({}), now_ms);
        Ok(())
    }

    pub fn cancel(&self, id: &TicketId, actor: &str, now_ms: u64) -> Result<(), String> {
        self.store
            .cancel_ticket(id, now_ms)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(id, "cancelled", Some(actor), serde_json::json!({}), now_ms);
        Ok(())
    }

    pub fn set_result(
        &self,
        id: &TicketId,
        result: &str,
        actor: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        self.store
            .set_ticket_result(id, result, now_ms)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(
            id,
            "result",
            Some(actor),
            serde_json::json!({"result": result}),
            now_ms,
        );
        Ok(())
    }

    pub fn set_failure(
        &self,
        id: &TicketId,
        reason: &str,
        actor: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        self.store
            .set_ticket_failure(id, reason, now_ms)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(
            id,
            "failed",
            Some(actor),
            serde_json::json!({"reason": reason}),
            now_ms,
        );
        Ok(())
    }

    pub fn delete(&self, id: &TicketId) -> Result<(), String> {
        self.store.delete_ticket(id).map_err(|e| e.to_string())
    }

    // ---- participants ----------------------------------------------------

    pub fn add_participant(&self, row: &TicketParticipantRow) -> Result<(), String> {
        if self
            .store
            .get_ticket(&row.ticket)
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Err(format!("ticket {} not found", row.ticket.as_str()));
        }
        self.store
            .add_ticket_participant(row)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(
            &row.ticket,
            "participant_added",
            Some(&row.participant_key),
            serde_json::json!({"key": row.participant_key, "kind": row.participant_kind, "role": row.role}),
            row.joined_ms,
        );
        Ok(())
    }

    pub fn remove_participant(
        &self,
        ticket: &TicketId,
        key: &str,
        actor: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        self.store
            .remove_ticket_participant(ticket, key)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(
            ticket,
            "participant_removed",
            Some(actor),
            serde_json::json!({"key": key}),
            now_ms,
        );
        Ok(())
    }

    pub fn participants(&self, ticket: &TicketId) -> Result<Vec<TicketParticipantRow>, String> {
        self.store
            .list_ticket_participants(ticket)
            .map_err(|e| e.to_string())
    }

    pub fn participant(
        &self,
        ticket: &TicketId,
        key: &str,
    ) -> Result<Option<TicketParticipantRow>, String> {
        self.store
            .get_ticket_participant(ticket, key)
            .map_err(|e| e.to_string())
    }

    pub fn is_participant(&self, ticket: &TicketId, key: &str) -> bool {
        self.store
            .get_ticket_participant(ticket, key)
            .map(|o| o.is_some())
            .unwrap_or(false)
    }

    pub fn can_read(&self, ticket: &TicketId, key: &str) -> bool {
        self.store
            .get_ticket_participant(ticket, key)
            .map(|o| o.map(|p| p.can_read).unwrap_or(false))
            .unwrap_or(false)
    }

    pub fn can_write(&self, ticket: &TicketId, key: &str) -> bool {
        self.store
            .get_ticket_participant(ticket, key)
            .map(|o| o.map(|p| p.can_write || p.can_admin).unwrap_or(false))
            .unwrap_or(false)
    }

    pub fn can_admin(&self, ticket: &TicketId, key: &str) -> bool {
        self.store
            .get_ticket_participant(ticket, key)
            .map(|o| o.map(|p| p.can_admin).unwrap_or(false))
            .unwrap_or(false)
    }

    pub fn is_owner(&self, ticket: &TicketRow, key: &str) -> bool {
        ticket.owner_key == key
    }

    // ---- messages --------------------------------------------------------

    pub fn post_message(
        &self,
        ticket: &TicketId,
        author_key: &str,
        author_kind: &str,
        content: &str,
        visibility: &str,
        task_ref: Option<&str>,
        now_ms: u64,
    ) -> Result<TicketMessageRow, String> {
        // Permission check: author must be a participant with write permission,
        // OR the ticket owner. Enforced here (backend), not in the UI.
        if !self.can_write(ticket, author_key) && !self.is_owner_of(ticket, author_key)? {
            return Err(format!(
                "participant `{author_key}` may not post to ticket {ticket}"
            ));
        }
        // Visibility rules by participant type are enforced at read time; posting
        // `internal` requires admin.
        if visibility == "internal"
            && !self.can_admin(ticket, author_key)
            && !self.is_owner_of(ticket, author_key)?
        {
            return Err(format!(
                "participant `{author_key}` may not post internal notes"
            ));
        }
        let row = TicketMessageRow {
            id: TicketMessageId::generate(),
            ticket: ticket.clone(),
            author_key: author_key.to_owned(),
            author_kind: author_kind.to_owned(),
            content: content.to_owned(),
            visibility: visibility.to_owned(),
            ts_ms: now_ms,
            task_ref: task_ref.map(str::to_owned),
        };
        let saved = self
            .store
            .append_ticket_message(&row)
            .map_err(|e| e.to_string())?;
        let _ = self.record_event(
            ticket,
            "message",
            Some(author_key),
            serde_json::json!({"visibility": visibility, "len": content.len()}),
            now_ms,
        );
        Ok(saved)
    }

    fn is_owner_of(&self, ticket: &TicketId, key: &str) -> Result<bool, String> {
        Ok(self
            .store
            .get_ticket(ticket)
            .map_err(|e| e.to_string())?
            .map(|t| t.owner_key == key)
            .unwrap_or(false))
    }

    /// Returns messages the viewer is allowed to see, applying visibility rules.
    pub fn messages_for(
        &self,
        ticket: &TicketId,
        viewer_key: &str,
    ) -> Result<Vec<TicketMessageRow>, String> {
        self.visible_messages(ticket, viewer_key)
    }

    /// One page of [`Self::messages_for`]. Visibility is still resolved over the
    /// full history (the store query has no `LIMIT`), but only `limit` rows are
    /// returned, bounding what callers hold in memory.
    pub fn messages_for_page(
        &self,
        ticket: &TicketId,
        viewer_key: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<TicketMessageRow>, String> {
        let all = self.visible_messages(ticket, viewer_key)?;
        Ok(all.into_iter().skip(offset).take(limit).collect())
    }

    fn visible_messages(
        &self,
        ticket: &TicketId,
        viewer_key: &str,
    ) -> Result<Vec<TicketMessageRow>, String> {
        let ticket_row = self
            .store
            .get_ticket(ticket)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("ticket {ticket} not found"))?;
        let is_owner = ticket_row.owner_key == viewer_key;
        let is_admin = self.can_admin(ticket, viewer_key);
        // A participant row alone is not enough: the row's can_read flag (or
        // can_admin, or ticket ownership) is required to read messages.
        let can_read = self.can_read(ticket, viewer_key);
        if !can_read && !is_admin && !is_owner {
            return Err(format!(
                "participant `{viewer_key}` may not read ticket {ticket}"
            ));
        }
        let all = self
            .store
            .list_ticket_messages(ticket)
            .map_err(|e| e.to_string())?;
        let out: Vec<TicketMessageRow> = all
            .into_iter()
            .filter(|m| {
                match m.visibility.as_str() {
                    "shared" => true,
                    "private" => {
                        // author, owner, admins may read. For sub-agent tickets, the
                        // parent (owner) already covered by is_owner.
                        m.author_key == viewer_key || is_owner || is_admin
                    }
                    "internal" => is_owner || is_admin,
                    _ => false,
                }
            })
            .collect();
        Ok(out)
    }

    // ---- assignments -----------------------------------------------------

    /// Whether this assignment's chain is sequential: the assignment itself or its ticket
    /// declares `strategy = "sequential"`, so a `parent_assignment` edge orders the work.
    fn sequential_ordering(&self, row: &AssignmentRow) -> Result<bool, String> {
        if row.strategy.as_deref() == Some("sequential") {
            return Ok(true);
        }
        Ok(self
            .store
            .get_ticket(&row.ticket)
            .map_err(|e| e.to_string())?
            .and_then(|t| t.strategy)
            .as_deref()
            == Some("sequential"))
    }

    /// The parent assignment while it is not `completed`, or `None` when the edge does not
    /// order this assignment (no parent, non-sequential, or parent already completed/missing).
    fn sequential_blocker(&self, row: &AssignmentRow) -> Result<Option<AssignmentRow>, String> {
        let Some(parent_id) = &row.parent_assignment else {
            return Ok(None);
        };
        if !self.sequential_ordering(row)? {
            return Ok(None);
        }
        match self
            .store
            .get_assignment(parent_id)
            .map_err(|e| e.to_string())?
        {
            Some(parent) if parent.status != "completed" => Ok(Some(parent)),
            _ => Ok(None),
        }
    }

    pub fn create_assignment(
        &self,
        ticket: &TicketId,
        assignee_key: &str,
        assignee_kind: &str,
        entity_id: Option<EntityId>,
        title: &str,
        description: &str,
        strategy: Option<&str>,
        parent_assignment: Option<AssignmentId>,
        now_ms: u64,
    ) -> Result<AssignmentRow, String> {
        // Only admins/owner may create assignments.
        // (Caller identity is not passed here; enforcement happens at runtime layer.
        //  The store-level manager trusts the runtime to gate; we still record the event.)
        if self
            .store
            .get_ticket(ticket)
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Err(format!("ticket {} not found", ticket.as_str()));
        }
        let mut row = AssignmentRow {
            id: AssignmentId::generate(),
            ticket: ticket.clone(),
            parent_assignment,
            assignee_key: assignee_key.to_owned(),
            assignee_kind: assignee_kind.to_owned(),
            entity_id,
            title: title.to_owned(),
            description: description.to_owned(),
            status: "assigned".to_owned(),
            strategy: strategy.map(str::to_owned),
            result: None,
            error: None,
            created_ms: now_ms,
            updated_ms: now_ms,
            completed_ms: None,
        };
        // Sequential ordering: a child assignment parks `pending` until its parent completes.
        // `complete_assignment` promotes it; this is a gate, not a scheduler — nothing polls.
        let blocker = self.sequential_blocker(&row)?;
        if blocker.is_some() {
            row.status = "pending".to_owned();
        }
        let saved = self
            .store
            .create_assignment(&row)
            .map_err(|e| e.to_string())?;
        // Update ticket status to in_progress if it was open and work is actually assigned.
        if saved.status == "assigned"
            && let Ok(Some(t)) = self.store.get_ticket(ticket)
            && (t.status == "open" || t.status == "reopened")
        {
            self.store
                .set_ticket_status(ticket, "in_progress", now_ms)
                .map_err(|e| e.to_string())?;
        }
        let _ = self.record_event(
            ticket,
            "assignment_created",
            Some(assignee_key),
            serde_json::json!({"assignment": saved.id.as_str(), "assignee": assignee_key, "title": title, "status": saved.status}),
            now_ms,
        );
        if let Some(parent) = blocker {
            let _ = self.record_event(
                ticket,
                "assignment_blocked",
                Some(assignee_key),
                serde_json::json!({
                    "assignment": saved.id.as_str(),
                    "parent": parent.id.as_str(),
                    "parent_status": parent.status,
                }),
                now_ms,
            );
        }
        Ok(saved)
    }

    pub fn get_assignment(&self, id: &AssignmentId) -> Result<Option<AssignmentRow>, String> {
        self.store.get_assignment(id).map_err(|e| e.to_string())
    }

    pub fn assignments(&self, ticket: &TicketId) -> Result<Vec<AssignmentRow>, String> {
        self.store
            .list_assignments(ticket)
            .map_err(|e| e.to_string())
    }

    pub fn assignments_for(&self, assignee_key: &str) -> Result<Vec<AssignmentRow>, String> {
        self.store
            .list_assignments_by_assignee(assignee_key)
            .map_err(|e| e.to_string())
    }

    pub fn update_assignment_status(
        &self,
        id: &AssignmentId,
        status: &str,
        actor: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        // Sequential ordering gates activation: a child may not become `assigned`/`in_progress`
        // while its `parent_assignment` is incomplete. The refusal names the blocker so the
        // caller knows what to finish first; demotions (`pending`, terminal states) are free.
        if matches!(status, "assigned" | "in_progress")
            && let Ok(Some(a)) = self.store.get_assignment(id)
            && let Some(parent) = self.sequential_blocker(&a)?
        {
            return Err(format!(
                "assignment {} is blocked by parent assignment {} (status: `{}`) under sequential ordering",
                id.as_str(),
                parent.id.as_str(),
                parent.status
            ));
        }
        self.store
            .set_assignment_status(id, status, now_ms)
            .map_err(|e| e.to_string())?;
        if let Ok(Some(a)) = self.store.get_assignment(id) {
            let _ = self.record_event(
                &a.ticket,
                "assignment_status",
                Some(actor),
                serde_json::json!({"assignment": id.as_str(), "status": status}),
                now_ms,
            );
        }
        Ok(())
    }

    pub fn complete_assignment(
        &self,
        id: &AssignmentId,
        result: &str,
        actor: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        self.store
            .set_assignment_result(id, result, now_ms)
            .map_err(|e| e.to_string())?;
        if let Ok(Some(a)) = self.store.get_assignment(id) {
            // Post a report message to the parent ticket (shared visibility) so the
            // parent/owner receives the result.
            let _ = self.post_message(
                &a.ticket,
                &a.assignee_key,
                &a.assignee_kind,
                &format!("[report] {}: {}", a.title, result),
                "shared",
                Some(id.as_str()),
                now_ms,
            );
            let _ = self.record_event(
                &a.ticket,
                "assignment_completed",
                Some(actor),
                serde_json::json!({"assignment": id.as_str(), "result": result}),
                now_ms,
            );
            // Sequential ordering: children parked `pending` on this parent become assignable.
            // One pass over the assignments table — a check on the completion edge, not a scheduler.
            if let Ok(children) = self.store.list_all_assignments() {
                for child in children
                    .into_iter()
                    .filter(|c| c.parent_assignment.as_ref() == Some(id) && c.status == "pending")
                {
                    if !self.sequential_ordering(&child).unwrap_or(false) {
                        continue;
                    }
                    if self
                        .store
                        .set_assignment_status(&child.id, "assigned", now_ms)
                        .is_ok()
                    {
                        let _ = self.record_event(
                            &child.ticket,
                            "assignment_unblocked",
                            Some(actor),
                            serde_json::json!({
                                "assignment": child.id.as_str(),
                                "parent": id.as_str(),
                            }),
                            now_ms,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn fail_assignment(
        &self,
        id: &AssignmentId,
        error: &str,
        actor: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        self.store
            .set_assignment_error(id, error, now_ms)
            .map_err(|e| e.to_string())?;
        if let Ok(Some(a)) = self.store.get_assignment(id) {
            let _ = self.post_message(
                &a.ticket,
                &a.assignee_key,
                &a.assignee_kind,
                &format!("[blocked] {}: {}", a.title, error),
                "shared",
                Some(id.as_str()),
                now_ms,
            );
            let _ = self.record_event(
                &a.ticket,
                "assignment_failed",
                Some(actor),
                serde_json::json!({"assignment": id.as_str(), "error": error}),
                now_ms,
            );
        }
        Ok(())
    }

    pub fn cancel_assignment(
        &self,
        id: &AssignmentId,
        actor: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        self.update_assignment_status(id, "cancelled", actor, now_ms)
    }

    // ---- events ----------------------------------------------------------

    pub fn record_event(
        &self,
        ticket: &TicketId,
        kind: &str,
        actor_key: Option<&str>,
        payload: serde_json::Value,
        now_ms: u64,
    ) -> Result<TicketEventRow, String> {
        let row = TicketEventRow {
            id: TicketEventId::generate(),
            ticket: ticket.clone(),
            ts_ms: now_ms,
            kind: kind.to_owned(),
            actor_key: actor_key.map(str::to_owned),
            payload,
        };
        self.store
            .append_ticket_event(&row)
            .map_err(|e| e.to_string())
    }

    pub fn events(&self, ticket: &TicketId) -> Result<Vec<TicketEventRow>, String> {
        self.store
            .list_ticket_events(ticket)
            .map_err(|e| e.to_string())
    }

    // ---- participant-type helpers ---------------------------------------

    /// Create a Hive team ticket with shared collaboration: all hive members are
    /// added as participants with shared read/write permission.
    pub fn create_hive_ticket(
        &self,
        hive_id: &HiveId,
        owner_key: &str,
        title: &str,
        request: &str,
        strategy: &str,
        member_keys: &[(String, String)], // (key, kind)
        now_ms: u64,
    ) -> Result<TicketRow, String> {
        let ticket = self.create(
            owner_key,
            "hive_member",
            "hive",
            title,
            request,
            "",
            Some(strategy),
            None,
            Some(hive_id.clone()),
            None,
            now_ms,
        )?;
        // Owner as admin participant.
        let _ = self.add_participant(&TicketParticipantRow {
            ticket: ticket.id.clone(),
            participant_key: owner_key.to_owned(),
            participant_kind: "hive_member".to_owned(),
            entity_id: None,
            user_id: None,
            role: "coordinator".to_owned(),
            can_read: true,
            can_write: true,
            can_admin: true,
            joined_ms: now_ms,
        });
        for (key, kind) in member_keys {
            let _ = self.add_participant(&TicketParticipantRow {
                ticket: ticket.id.clone(),
                participant_key: key.clone(),
                participant_kind: kind.clone(),
                entity_id: None,
                user_id: None,
                role: "member".to_owned(),
                can_read: true,
                can_write: true,
                can_admin: false,
                joined_ms: now_ms,
            });
        }
        Ok(ticket)
    }

    /// Create an independent bot ticket: only the bot (owner) and explicitly
    /// added participants can access it. No automatic cross-bot visibility.
    pub fn create_bot_ticket(
        &self,
        bot_key: &str,
        title: &str,
        request: &str,
        now_ms: u64,
    ) -> Result<TicketRow, String> {
        let ticket = self.create(
            bot_key,
            "bot",
            "bot",
            title,
            request,
            "",
            Some("single"),
            None,
            None,
            None,
            now_ms,
        )?;
        let _ = self.add_participant(&TicketParticipantRow {
            ticket: ticket.id.clone(),
            participant_key: bot_key.to_owned(),
            participant_kind: "bot".to_owned(),
            entity_id: None,
            user_id: None,
            role: "owner".to_owned(),
            can_read: true,
            can_write: true,
            can_admin: true,
            joined_ms: now_ms,
        });
        Ok(ticket)
    }

    /// Create a sub-agent assignment under a parent ticket. The sub-agent gets
    /// its own assignment; its private execution messages are isolated from
    /// other sub-agents (visibility=private).
    pub fn create_subagent_assignment(
        &self,
        ticket: &TicketId,
        assignee_key: &str,
        assignee_kind: &str,
        entity_id: Option<EntityId>,
        title: &str,
        description: &str,
        now_ms: u64,
    ) -> Result<AssignmentRow, String> {
        self.create_assignment(
            ticket,
            assignee_key,
            assignee_kind,
            entity_id,
            title,
            description,
            None,
            None,
            now_ms,
        )
    }

    /// Participant key helpers.
    pub fn user_key(id: &UserId) -> String {
        format!("user:{}", id.as_str())
    }
    pub fn entity_key(id: &EntityId) -> String {
        format!("entity:{}", id.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> TicketManager {
        TicketManager::new(Arc::new(vikram_store::Store::open_in_memory().unwrap()))
    }

    fn participant(ticket: &TicketId, key: &str, can_read: bool) -> TicketParticipantRow {
        TicketParticipantRow {
            ticket: ticket.clone(),
            participant_key: key.to_owned(),
            participant_kind: "user".to_owned(),
            entity_id: None,
            user_id: None,
            role: "member".to_owned(),
            can_read,
            can_write: false,
            can_admin: false,
            joined_ms: 1,
        }
    }

    #[test]
    fn participant_without_can_read_gets_no_messages() {
        let m = manager();
        let ticket = m
            .create(
                "owner", "user", "general", "T", "req", "", None, None, None, None, 1,
            )
            .unwrap();
        m.add_participant(&participant(&ticket.id, "viewer", false))
            .unwrap();
        m.post_message(&ticket.id, "owner", "user", "hello", "shared", None, 2)
            .unwrap();

        assert!(m.messages_for(&ticket.id, "viewer").is_err());
        assert_eq!(m.messages_for(&ticket.id, "owner").unwrap().len(), 1);
    }

    #[test]
    fn participant_with_can_read_sees_shared_messages() {
        let m = manager();
        let ticket = m
            .create(
                "owner", "user", "general", "T", "req", "", None, None, None, None, 1,
            )
            .unwrap();
        m.add_participant(&participant(&ticket.id, "viewer", true))
            .unwrap();
        m.post_message(&ticket.id, "owner", "user", "hello", "shared", None, 2)
            .unwrap();

        let msgs = m.messages_for(&ticket.id, "viewer").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "hello");
    }

    #[test]
    fn set_status_rejects_lifecycle_and_unknown_statuses() {
        let m = manager();
        let ticket = m
            .create(
                "owner", "user", "general", "T", "req", "", None, None, None, None, 1,
            )
            .unwrap();
        assert!(m.set_status(&ticket.id, "completed", "owner", 2).is_err());
        assert!(m.set_status(&ticket.id, "failed", "owner", 2).is_err());
        assert!(m.set_status(&ticket.id, "cancelled", "owner", 2).is_err());
        assert!(m.set_status(&ticket.id, "reopened", "owner", 2).is_err());
        assert!(m.set_status(&ticket.id, "bogus", "owner", 2).is_err());
        // Rejected transitions leave the row untouched.
        let row = m.get(&ticket.id).unwrap().unwrap();
        assert_eq!(row.status, "open");
        assert!(row.closed_ms.is_none());
        m.set_status(&ticket.id, "in_progress", "owner", 2).unwrap();
        assert_eq!(m.get(&ticket.id).unwrap().unwrap().status, "in_progress");
    }

    #[test]
    fn update_cannot_rewrite_identity_or_lifecycle_fields() {
        let m = manager();
        let ticket = m
            .create(
                "owner", "user", "general", "T", "req", "", None, None, None, None, 1,
            )
            .unwrap();
        m.close(&ticket.id, "owner", 2).unwrap();
        let mut forged = m.get(&ticket.id).unwrap().unwrap();
        forged.owner_key = "mallory".to_owned();
        forged.status = "open".to_owned();
        forged.closed_ms = None;
        forged.title = "renamed".to_owned();
        forged.request = "new request".to_owned();
        m.update(&forged).unwrap();
        let row = m.get(&ticket.id).unwrap().unwrap();
        assert_eq!(row.owner_key, "owner");
        assert_eq!(row.status, "completed");
        assert!(row.closed_ms.is_some());
        assert_eq!(row.title, "renamed");
        assert_eq!(row.request, "new request");
        // Updating a missing ticket is an error, not a silent insert.
        let mut ghost = forged;
        ghost.id = TicketId::generate();
        assert!(m.update(&ghost).is_err());
    }

    #[test]
    fn messages_for_page_returns_only_the_requested_window() {
        let m = manager();
        let ticket = m
            .create(
                "owner", "user", "general", "T", "req", "", None, None, None, None, 1,
            )
            .unwrap();
        for i in 0..5 {
            m.post_message(
                &ticket.id,
                "owner",
                "user",
                &format!("m{i}"),
                "shared",
                None,
                10 + i,
            )
            .unwrap();
        }
        let page = m.messages_for_page(&ticket.id, "owner", 2, 1).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].content, "m1");
        assert_eq!(page[1].content, "m2");
        assert_eq!(
            m.messages_for_page(&ticket.id, "owner", 10, 4)
                .unwrap()
                .len(),
            1
        );
        assert!(
            m.messages_for_page(&ticket.id, "owner", 2, 5)
                .unwrap()
                .is_empty()
        );
        // Permission checks still apply to paged reads.
        assert!(m.messages_for_page(&ticket.id, "outsider", 2, 0).is_err());
    }

    fn ticket_with_strategy(m: &TicketManager, strategy: Option<&str>) -> TicketRow {
        m.create(
            "owner", "user", "general", "T", "req", "", strategy, None, None, None, 1,
        )
        .unwrap()
    }

    fn assign(
        m: &TicketManager,
        ticket: &TicketId,
        parent: Option<AssignmentId>,
        strategy: Option<&str>,
        now: u64,
    ) -> AssignmentRow {
        m.create_assignment(
            ticket, "worker", "agent", None, "piece", "", strategy, parent, now,
        )
        .unwrap()
    }

    #[test]
    fn sequential_child_parks_pending_until_parent_completes() {
        let m = manager();
        let ticket = ticket_with_strategy(&m, Some("sequential"));
        let parent = assign(&m, &ticket.id, None, None, 2);
        assert_eq!(parent.status, "assigned");

        let child = assign(&m, &ticket.id, Some(parent.id.clone()), None, 3);
        assert_eq!(child.status, "pending");
        let events = m.events(&ticket.id).unwrap();
        assert!(
            events.iter().any(
                |e| e.kind == "assignment_blocked" && e.payload["parent"] == parent.id.as_str()
            )
        );

        // The gate refuses activation while the parent is incomplete and names the blocker.
        let err = m
            .update_assignment_status(&child.id, "in_progress", "owner", 4)
            .unwrap_err();
        assert!(err.contains(parent.id.as_str()), "{err}");
        assert!(err.contains("assigned"), "{err}");
        // Demotion is always allowed.
        m.update_assignment_status(&child.id, "pending", "owner", 4)
            .unwrap();

        m.complete_assignment(&parent.id, "done", "worker", 5)
            .unwrap();
        let child = m.get_assignment(&child.id).unwrap().unwrap();
        assert_eq!(child.status, "assigned");
        let events = m.events(&ticket.id).unwrap();
        assert!(
            events.iter().any(|e| e.kind == "assignment_unblocked"
                && e.payload["assignment"] == child.id.as_str())
        );
    }

    #[test]
    fn non_sequential_parent_does_not_gate_the_child() {
        let m = manager();
        let ticket = ticket_with_strategy(&m, Some("parallel"));
        let parent = assign(&m, &ticket.id, None, None, 2);
        let child = assign(&m, &ticket.id, Some(parent.id.clone()), None, 3);
        assert_eq!(child.status, "assigned");
        m.update_assignment_status(&child.id, "in_progress", "owner", 4)
            .unwrap();
    }

    #[test]
    fn assignment_level_sequential_strategy_gates_without_ticket_strategy() {
        let m = manager();
        let ticket = ticket_with_strategy(&m, None);
        let parent = assign(&m, &ticket.id, None, None, 2);
        let child = assign(
            &m,
            &ticket.id,
            Some(parent.id.clone()),
            Some("sequential"),
            3,
        );
        assert_eq!(child.status, "pending");
        assert!(
            m.update_assignment_status(&child.id, "assigned", "owner", 4)
                .is_err()
        );
    }

    #[test]
    fn failed_parent_keeps_child_pending_and_named() {
        let m = manager();
        let ticket = ticket_with_strategy(&m, Some("sequential"));
        let parent = assign(&m, &ticket.id, None, None, 2);
        let child = assign(&m, &ticket.id, Some(parent.id.clone()), None, 3);
        m.fail_assignment(&parent.id, "boom", "owner", 4).unwrap();
        // A failed parent is still not `completed`: the child stays parked and the refusal
        // names the blocker with its terminal status, so an operator can cancel the chain.
        let err = m
            .update_assignment_status(&child.id, "in_progress", "owner", 5)
            .unwrap_err();
        assert!(err.contains("failed"), "{err}");
        assert_eq!(
            m.get_assignment(&child.id).unwrap().unwrap().status,
            "pending"
        );
    }

    #[test]
    fn child_of_completed_parent_assigns_immediately() {
        let m = manager();
        let ticket = ticket_with_strategy(&m, Some("sequential"));
        let parent = assign(&m, &ticket.id, None, None, 2);
        m.complete_assignment(&parent.id, "done", "worker", 3)
            .unwrap();
        let child = assign(&m, &ticket.id, Some(parent.id.clone()), None, 4);
        assert_eq!(child.status, "assigned");
    }
}
