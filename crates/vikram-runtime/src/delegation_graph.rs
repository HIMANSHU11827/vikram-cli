//! The delegation graph, phase 1: a read-only projection over the tables delegation
//! already writes (`docs/delegation-graphs.md` §2.4). No `delegation_edges` table exists —
//! every edge kind is derived here from `workers`, session lineage, `tickets`,
//! `assignments` and `hive_participants`, so the graph can never disagree with the
//! records it projects.
//!
//! Node keys follow the doc's §2.1 space: `bot:<id>` when a session belongs to a bot,
//! `agent:<name>`/`bot:<slug>` for hive entities, `worker:<id>`, `hive:<id>`,
//! `session:<id>`, plus `ticket:<id>` and `assignment:<id>` for the `depends_on`
//! edges — tickets and assignments are edge endpoints even though they are not
//! agent nodes.

use std::collections::{HashMap, HashSet};

use vikram_contracts::{EntityId, HiveId, SessionId};
use vikram_store::{
    AssignmentRow, EntityKind, EntityRow, HiveRow, SessionRow, Store, TicketRow, WorkerRow,
};

/// The four edge kinds of `docs/delegation-graphs.md` §2.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DelegationEdgeKind {
    /// A delegator spawned or assigned the target: parent → child.
    DelegatesTo,
    /// A child waits on its parent: `tickets.parent_ticket`,
    /// `assignments.parent_assignment`.
    DependsOn,
    /// The inverse of `delegates_to`: child → parent.
    ReportsTo,
    /// Hive roster membership: participant → hive.
    MemberOf,
}

impl DelegationEdgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DelegatesTo => "delegates_to",
            Self::DependsOn => "depends_on",
            Self::ReportsTo => "reports_to",
            Self::MemberOf => "member_of",
        }
    }
}

/// Edge lifecycle per §2.3, derived from the child's own status — never stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DelegationEdgeState {
    Open,
    Settled,
    Failed,
}

impl DelegationEdgeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Settled => "settled",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegationEdge {
    pub from_key: String,
    pub to_key: String,
    pub kind: DelegationEdgeKind,
    pub state: DelegationEdgeState,
    pub created_ms: u64,
    /// Best available settlement timestamp; `updated_ms`/`closed_ms` stand in where the
    /// source row records no dedicated settled column.
    pub settled_ms: Option<u64>,
}

/// Project the whole store into graph edges. Read-only: every query is a list/get.
pub fn delegation_graph(store: &Store) -> vikram_store::Result<Vec<DelegationEdge>> {
    let mut edges = Vec::new();
    let sessions = session_keys(store)?;
    let entities = entity_rows(store)?;
    let hives = hive_rows(store)?;

    worker_edges(store, &sessions, &mut edges)?;
    session_edges(store, &sessions, &mut edges)?;
    ticket_edges(store, &mut edges)?;
    assignment_edges(store, &mut edges)?;
    member_edges(store, &entities, &hives, &mut edges)?;

    edges.sort_by(|a, b| {
        (a.created_ms, &a.from_key, &a.to_key, a.kind).cmp(&(
            b.created_ms,
            &b.from_key,
            &b.to_key,
            b.kind,
        ))
    });
    // Two sources can spell the same edge (e.g. a bot session and its worker share a
    // parent); the projection keeps one.
    let mut seen = HashSet::new();
    edges.retain(|edge| seen.insert((edge.from_key.clone(), edge.to_key.clone(), edge.kind)));
    Ok(edges)
}

/// `SessionId` → node key for every session the store knows, archived included — a
/// delegated child may point at a parent that is no longer active.
fn session_keys(store: &Store) -> vikram_store::Result<HashMap<SessionId, String>> {
    Ok(store
        .list_all_sessions()?
        .iter()
        .map(|row| (row.id.clone(), session_key(row)))
        .collect())
}

/// The key a session speaks under: its bot when it has one, else the session itself.
fn session_key(row: &SessionRow) -> String {
    match &row.bot {
        Some(bot) => format!("bot:{bot}"),
        None => format!("session:{}", row.id),
    }
}

fn key_for_session(sessions: &HashMap<SessionId, String>, id: &SessionId) -> String {
    sessions
        .get(id)
        .cloned()
        .unwrap_or_else(|| format!("session:{id}"))
}

/// `workers.parent` stores the raw session-id string; resolve it like any other session.
fn key_for_session_str(sessions: &HashMap<SessionId, String>, raw: &str) -> String {
    key_for_session(sessions, &SessionId::new(raw))
}

fn worker_edges(
    store: &Store,
    sessions: &HashMap<SessionId, String>,
    edges: &mut Vec<DelegationEdge>,
) -> vikram_store::Result<()> {
    for row in store.list_workers()? {
        let worker_key = format!("worker:{}", row.id);
        let parent_key = key_for_session_str(sessions, &row.parent);
        let (state, settled_ms) = worker_state(&row);
        push_pair(
            edges,
            DelegationEdge {
                from_key: parent_key.clone(),
                to_key: worker_key.clone(),
                kind: DelegationEdgeKind::DelegatesTo,
                state,
                created_ms: row.created_ms,
                settled_ms,
            },
            DelegationEdge {
                from_key: worker_key,
                to_key: parent_key,
                kind: DelegationEdgeKind::ReportsTo,
                state,
                created_ms: row.created_ms,
                settled_ms,
            },
        );
    }
    Ok(())
}

fn session_edges(
    store: &Store,
    sessions: &HashMap<SessionId, String>,
    edges: &mut Vec<DelegationEdge>,
) -> vikram_store::Result<()> {
    for (row, _depth) in store.sessions_with_lineage()? {
        let Some(parent) = &row.parent_session else {
            continue;
        };
        let parent_key = key_for_session(sessions, parent);
        let child_key = session_key(&row);
        let (state, settled_ms) = session_state(&row);
        push_pair(
            edges,
            DelegationEdge {
                from_key: parent_key.clone(),
                to_key: child_key.clone(),
                kind: DelegationEdgeKind::DelegatesTo,
                state,
                created_ms: row.created_ms,
                settled_ms,
            },
            DelegationEdge {
                from_key: child_key,
                to_key: parent_key,
                kind: DelegationEdgeKind::ReportsTo,
                state,
                created_ms: row.created_ms,
                settled_ms,
            },
        );
    }
    Ok(())
}

fn ticket_edges(store: &Store, edges: &mut Vec<DelegationEdge>) -> vikram_store::Result<()> {
    for row in store.list_tickets()? {
        let Some(parent) = &row.parent_ticket else {
            continue;
        };
        edges.push(DelegationEdge {
            from_key: format!("ticket:{}", row.id),
            to_key: format!("ticket:{parent}"),
            kind: DelegationEdgeKind::DependsOn,
            state: ticket_state(&row),
            created_ms: row.created_ms,
            settled_ms: row.closed_ms,
        });
    }
    Ok(())
}

fn assignment_edges(store: &Store, edges: &mut Vec<DelegationEdge>) -> vikram_store::Result<()> {
    for row in store.list_all_assignments()? {
        let Some(parent) = &row.parent_assignment else {
            continue;
        };
        edges.push(DelegationEdge {
            from_key: format!("assignment:{}", row.id),
            to_key: format!("assignment:{parent}"),
            kind: DelegationEdgeKind::DependsOn,
            state: assignment_state(&row),
            created_ms: row.created_ms,
            settled_ms: row.completed_ms,
        });
    }
    Ok(())
}

fn member_edges(
    store: &Store,
    entities: &HashMap<EntityId, EntityRow>,
    hives: &HashMap<HiveId, HiveRow>,
    edges: &mut Vec<DelegationEdge>,
) -> vikram_store::Result<()> {
    for row in store.list_all_hive_participants()? {
        let hive = hives.get(&row.hive);
        let (state, settled_ms) = match hive {
            Some(hive) if is_settled_state(&hive.state) => {
                (DelegationEdgeState::Settled, Some(hive.updated_ms))
            }
            _ => (DelegationEdgeState::Open, None),
        };
        edges.push(DelegationEdge {
            from_key: entity_key(&row.entity, entities.get(&row.entity), row.kind),
            to_key: format!("hive:{}", row.hive),
            kind: DelegationEdgeKind::MemberOf,
            state,
            created_ms: row.joined_ms,
            settled_ms,
        });
    }
    Ok(())
}

fn entity_rows(store: &Store) -> vikram_store::Result<HashMap<EntityId, EntityRow>> {
    Ok(store
        .list_entities()?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect())
}

fn hive_rows(store: &Store) -> vikram_store::Result<HashMap<HiveId, HiveRow>> {
    Ok(store
        .list_hives()?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect())
}

/// A hive participant's node key. Entities are the store's unified registry, so the kind
/// picks the prefix and the slug (the stable directory name) is the id part; a participant
/// whose entity row is gone degrades to `entity:<id>` rather than disappearing.
fn entity_key(id: &EntityId, entity: Option<&EntityRow>, kind: EntityKind) -> String {
    let prefix = match kind {
        EntityKind::MainAgent | EntityKind::Agent => "agent",
        EntityKind::Bot => "bot",
    };
    if let Some(entity) = entity {
        let name = if entity.slug.is_empty() {
            &entity.name
        } else {
            &entity.slug
        };
        if !name.is_empty() {
            return format!("{prefix}:{name}");
        }
    }
    format!("entity:{id}")
}

/// `delegates_to` and its `reports_to` inverse share one birth and one settlement.
fn push_pair(
    edges: &mut Vec<DelegationEdge>,
    delegates_to: DelegationEdge,
    reports_to: DelegationEdge,
) {
    edges.push(delegates_to);
    edges.push(reports_to);
}

fn worker_state(row: &WorkerRow) -> (DelegationEdgeState, Option<u64>) {
    let state = match row.status.as_str() {
        "done" => DelegationEdgeState::Settled,
        "degraded" | "cancelled" => DelegationEdgeState::Failed,
        // running, partial, and anything a newer build adds: still in flight.
        _ => DelegationEdgeState::Open,
    };
    let settled_ms = match state {
        DelegationEdgeState::Open => None,
        _ => Some(row.updated_ms),
    };
    (state, settled_ms)
}

fn session_state(row: &SessionRow) -> (DelegationEdgeState, Option<u64>) {
    // Sessions have no dedicated settled column; archiving is the closest durable signal
    // that a delegated conversation is over.
    let state = if row.status == "archived" {
        DelegationEdgeState::Settled
    } else {
        DelegationEdgeState::Open
    };
    let settled_ms = match state {
        DelegationEdgeState::Open => None,
        _ => Some(row.updated_ms),
    };
    (state, settled_ms)
}

fn ticket_state(row: &TicketRow) -> DelegationEdgeState {
    match row.status.as_str() {
        "completed" => DelegationEdgeState::Settled,
        "failed" | "cancelled" => DelegationEdgeState::Failed,
        _ => DelegationEdgeState::Open,
    }
}

fn assignment_state(row: &AssignmentRow) -> DelegationEdgeState {
    match row.status.as_str() {
        "completed" => DelegationEdgeState::Settled,
        "failed" | "cancelled" => DelegationEdgeState::Failed,
        _ => DelegationEdgeState::Open,
    }
}

fn is_settled_state(state: &str) -> bool {
    matches!(state, "closed" | "archived" | "deleted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use vikram_contracts::{AssignmentId, BotId, EntityId, HiveId, TicketId, UserId};
    use vikram_store::{
        AssignmentRow, EntityRow, HiveParticipantRow, HiveRow, TicketRow, WorkerRow,
    };

    fn worker(id: &str, session: &str, parent: &str, status: &str, created_ms: u64) -> WorkerRow {
        WorkerRow {
            id: id.into(),
            session: session.into(),
            parent: parent.into(),
            status: status.into(),
            attempts: 1,
            record: "{}".into(),
            created_ms,
            updated_ms: created_ms + 5,
        }
    }

    fn ticket(
        id: &TicketId,
        parent: Option<&TicketId>,
        status: &str,
        created_ms: u64,
    ) -> TicketRow {
        TicketRow {
            id: id.clone(),
            owner_key: "user:u1".into(),
            owner_kind: "user".into(),
            title: "t".into(),
            description: String::new(),
            request: String::new(),
            kind: "task".into(),
            status: status.into(),
            parent_ticket: parent.cloned(),
            hive_id: None,
            session_id: None,
            strategy: None,
            result: None,
            failure_reason: None,
            created_ms,
            updated_ms: created_ms,
            closed_ms: None,
            priority: 0,
        }
    }

    fn assignment(
        id: &AssignmentId,
        ticket: &TicketId,
        parent: Option<&AssignmentId>,
        status: &str,
        created_ms: u64,
    ) -> AssignmentRow {
        AssignmentRow {
            id: id.clone(),
            ticket: ticket.clone(),
            parent_assignment: parent.cloned(),
            assignee_key: "agent:rudra".into(),
            assignee_kind: "agent".into(),
            entity_id: None,
            title: "a".into(),
            description: String::new(),
            status: status.into(),
            strategy: None,
            result: None,
            error: None,
            created_ms,
            updated_ms: created_ms,
            completed_ms: None,
        }
    }

    fn entity(slug: &str, kind: EntityKind) -> EntityRow {
        EntityRow {
            id: EntityId::generate(),
            owner_user: None,
            kind,
            name: slug.into(),
            slug: slug.into(),
            title: String::new(),
            role: "agent".into(),
            specialization: String::new(),
            description: String::new(),
            icon: None,
            model: None,
            profile_id: None,
            status: "active".into(),
            created_ms: 1,
            updated_ms: 1,
        }
    }

    fn hive(id: &HiveId, user: &UserId, state: &str) -> HiveRow {
        HiveRow {
            id: id.clone(),
            owner_user: user.clone(),
            profile_id: None,
            name: "h".into(),
            objective: String::new(),
            session_id: None,
            state: state.into(),
            policy: "cooperative".into(),
            created_ms: 1,
            updated_ms: 7,
        }
    }

    fn find<'a>(
        edges: &'a [DelegationEdge],
        kind: DelegationEdgeKind,
        from: &str,
        to: &str,
    ) -> Option<&'a DelegationEdge> {
        edges
            .iter()
            .find(|e| e.kind == kind && e.from_key == from && e.to_key == to)
    }

    #[test]
    fn empty_store_projects_no_edges() {
        let store = Store::open_in_memory().unwrap();
        assert!(delegation_graph(&store).unwrap().is_empty());
    }

    #[test]
    fn worker_spawn_projects_delegates_to_and_reports_to() {
        let store = Store::open_in_memory().unwrap();
        let parent = store
            .create_session("parent", Path::new("/w"), None, 10)
            .unwrap();
        let child_session = store
            .create_session("child", Path::new("/w"), None, 11)
            .unwrap();
        store
            .set_session_lineage(&child_session.id, Some(&parent.id), 1)
            .unwrap();
        store
            .upsert_worker(&worker(
                "wrk-1",
                child_session.id.as_str(),
                parent.id.as_str(),
                "done",
                20,
            ))
            .unwrap();

        let edges = delegation_graph(&store).unwrap();
        let parent_key = format!("session:{}", parent.id);
        let child_key = format!("session:{}", child_session.id);

        let delegates = find(
            &edges,
            DelegationEdgeKind::DelegatesTo,
            &parent_key,
            "worker:wrk-1",
        )
        .expect("worker delegates_to edge");
        assert_eq!(delegates.state, DelegationEdgeState::Settled);
        assert_eq!(delegates.created_ms, 20);
        assert_eq!(delegates.settled_ms, Some(25));

        let reports = find(
            &edges,
            DelegationEdgeKind::ReportsTo,
            "worker:wrk-1",
            &parent_key,
        )
        .expect("worker reports_to edge");
        assert_eq!(reports.state, DelegationEdgeState::Settled);

        // The child's own session lineage is a separate edge pair.
        assert!(
            find(
                &edges,
                DelegationEdgeKind::DelegatesTo,
                &parent_key,
                &child_key
            )
            .is_some()
        );
        assert!(
            find(
                &edges,
                DelegationEdgeKind::ReportsTo,
                &child_key,
                &parent_key
            )
            .is_some()
        );
    }

    #[test]
    fn bot_sessions_key_under_their_bot() {
        let store = Store::open_in_memory().unwrap();
        let parent = store
            .create_session("parent", Path::new("/w"), None, 1)
            .unwrap();
        let child = store
            .create_session("bot session", Path::new("/w"), None, 2)
            .unwrap();
        store
            .set_session_bot(&child.id, Some(&BotId::new("coder")), 3)
            .unwrap();
        store
            .set_session_lineage(&child.id, Some(&parent.id), 1)
            .unwrap();

        let edges = delegation_graph(&store).unwrap();
        assert!(
            find(
                &edges,
                DelegationEdgeKind::DelegatesTo,
                &format!("session:{}", parent.id),
                "bot:coder"
            )
            .is_some()
        );
    }

    #[test]
    fn ticket_and_assignment_parents_project_depends_on() {
        let store = Store::open_in_memory().unwrap();
        let parent_ticket = TicketId::generate();
        let child_ticket = TicketId::generate();
        store
            .create_ticket(&ticket(&parent_ticket, None, "open", 1))
            .unwrap();
        store
            .create_ticket(&ticket(&child_ticket, Some(&parent_ticket), "completed", 2))
            .unwrap();
        let parent_asg = AssignmentId::generate();
        let child_asg = AssignmentId::generate();
        store
            .create_assignment(&assignment(
                &parent_asg,
                &parent_ticket,
                None,
                "completed",
                3,
            ))
            .unwrap();
        store
            .create_assignment(&assignment(
                &child_asg,
                &child_ticket,
                Some(&parent_asg),
                "failed",
                4,
            ))
            .unwrap();

        let edges = delegation_graph(&store).unwrap();
        let ticket_edge = find(
            &edges,
            DelegationEdgeKind::DependsOn,
            &format!("ticket:{child_ticket}"),
            &format!("ticket:{parent_ticket}"),
        )
        .expect("ticket depends_on edge");
        assert_eq!(ticket_edge.state, DelegationEdgeState::Settled);

        let asg_edge = find(
            &edges,
            DelegationEdgeKind::DependsOn,
            &format!("assignment:{child_asg}"),
            &format!("assignment:{parent_asg}"),
        )
        .expect("assignment depends_on edge");
        assert_eq!(asg_edge.state, DelegationEdgeState::Failed);
    }

    #[test]
    fn hive_participants_project_member_of() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("U", 1).unwrap();
        let hive = store
            .create_hive(&hive(&HiveId::generate(), &user.id, "active"))
            .unwrap();
        let member = entity("rudra", EntityKind::Agent);
        store.save_entity(&member).unwrap();
        store
            .add_hive_participant(&HiveParticipantRow {
                hive: hive.id.clone(),
                entity: member.id.clone(),
                kind: EntityKind::Agent,
                role: "member".into(),
                joined_ms: 9,
            })
            .unwrap();

        let edges = delegation_graph(&store).unwrap();
        let edge = find(
            &edges,
            DelegationEdgeKind::MemberOf,
            "agent:rudra",
            &format!("hive:{}", hive.id),
        )
        .expect("member_of edge");
        assert_eq!(edge.state, DelegationEdgeState::Open);
        assert_eq!(edge.created_ms, 9);
    }

    #[test]
    fn forks_do_not_project_delegation_edges() {
        let store = Store::open_in_memory().unwrap();
        let parent = store
            .create_session("parent", Path::new("/w"), None, 1)
            .unwrap();
        store.fork_session(&parent.id, 2).unwrap();
        let edges = delegation_graph(&store).unwrap();
        assert!(
            edges
                .iter()
                .all(|e| e.kind != DelegationEdgeKind::DelegatesTo),
            "a fork shares parent_session but is not a delegation: {edges:?}"
        );
    }
}
