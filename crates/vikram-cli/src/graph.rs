//! `vikram graph` — the delegation graph projection, read-only.
//!
//! The edges come from `vikram_runtime::delegation_graph`, which joins the tables
//! delegation already writes; this module only formats them. Nothing here mutates
//! the store or the runtime's delegation behavior.

use std::collections::BTreeSet;
use std::path::Path;

use vikram_runtime::delegation_graph::{
    DelegationEdge, DelegationEdgeKind, DelegationEdgeState, delegation_graph,
};
use vikram_runtime::types::now_ms;
use vikram_store::Store;

use crate::GraphAction;

pub fn run(action: GraphAction, db: &Path) -> Result<(), String> {
    match action {
        GraphAction::Show => {}
    }
    if !db.exists() {
        return Err(format!(
            "no database at {} — the runtime has not recorded anything yet",
            db.display()
        ));
    }
    let store = Store::open(db).map_err(|e| e.to_string())?;
    for line in graph_lines(&store)? {
        println!("{line}");
    }
    Ok(())
}

fn graph_lines(store: &Store) -> Result<Vec<String>, String> {
    let edges = delegation_graph(store).map_err(|e| e.to_string())?;
    if edges.is_empty() {
        return Ok(vec!["no delegation recorded yet".to_string()]);
    }
    let mut nodes = BTreeSet::new();
    for edge in &edges {
        nodes.insert(edge.from_key.as_str());
        nodes.insert(edge.to_key.as_str());
    }
    let now = now_ms();
    let mut out = vec![format!(
        "delegation graph — {} edge(s), {} node(s)",
        edges.len(),
        nodes.len()
    )];
    for kind in [
        DelegationEdgeKind::DelegatesTo,
        DelegationEdgeKind::DependsOn,
        DelegationEdgeKind::ReportsTo,
        DelegationEdgeKind::MemberOf,
    ] {
        let section: Vec<&DelegationEdge> = edges.iter().filter(|edge| edge.kind == kind).collect();
        if section.is_empty() {
            continue;
        }
        out.push(String::new());
        out.push(format!("{} ({})", kind.as_str(), section.len()));
        for edge in section {
            out.push(format!("  {}", edge_line(edge, now)));
        }
    }
    Ok(out)
}

fn edge_line(edge: &DelegationEdge, now: u64) -> String {
    let mut line = format!(
        "{} → {}  [{}]  created {}",
        edge.from_key,
        edge.to_key,
        edge.state.as_str(),
        crate::format_age(now, edge.created_ms),
    );
    if let Some(settled_ms) = edge.settled_ms
        && edge.state != DelegationEdgeState::Open
    {
        line.push_str(&format!(", settled {}", crate::format_age(now, settled_ms)));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use vikram_contracts::{AssignmentId, SessionId, TicketId};
    use vikram_store::{AssignmentRow, TicketRow, WorkerRow};

    fn worker(id: &str, session: &SessionId, parent: &SessionId, status: &str) -> WorkerRow {
        WorkerRow {
            id: id.into(),
            session: session.as_str().into(),
            parent: parent.as_str().into(),
            status: status.into(),
            attempts: 1,
            record: "{}".into(),
            created_ms: 1_000,
            updated_ms: 2_000,
        }
    }

    #[test]
    fn empty_store_says_so() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(graph_lines(&store).unwrap(), ["no delegation recorded yet"]);
    }

    #[test]
    fn lines_group_edges_by_kind() {
        let store = Store::open_in_memory().unwrap();
        let parent = store
            .create_session("parent", Path::new("/w"), None, 1_000)
            .unwrap();
        let child = store
            .create_session("child", Path::new("/w"), None, 1_001)
            .unwrap();
        store
            .set_session_lineage(&child.id, Some(&parent.id), 1)
            .unwrap();
        store
            .upsert_worker(&worker("wrk-1", &child.id, &parent.id, "running"))
            .unwrap();

        let lines = graph_lines(&store).unwrap();
        assert!(lines[0].starts_with("delegation graph —"));
        let delegates = lines
            .iter()
            .position(|l| l.starts_with("delegates_to"))
            .expect("delegates_to section");
        let reports = lines
            .iter()
            .position(|l| l.starts_with("reports_to"))
            .expect("reports_to section");
        assert!(delegates < reports);
        assert!(lines.iter().any(|l| l.contains("worker:wrk-1")));
        assert!(lines.iter().any(|l| l.contains("[open]")));
    }

    #[test]
    fn ticket_parents_render_as_depends_on() {
        let store = Store::open_in_memory().unwrap();
        let parent = TicketId::generate();
        let child = TicketId::generate();
        let ticket = |id: &TicketId, parent: Option<&TicketId>| TicketRow {
            id: id.clone(),
            owner_key: "user:u".into(),
            owner_kind: "user".into(),
            title: "t".into(),
            description: String::new(),
            request: String::new(),
            kind: "task".into(),
            status: "open".into(),
            parent_ticket: parent.cloned(),
            hive_id: None,
            session_id: None,
            strategy: None,
            result: None,
            failure_reason: None,
            created_ms: 1,
            updated_ms: 1,
            closed_ms: None,
            priority: 0,
        };
        store.create_ticket(&ticket(&parent, None)).unwrap();
        store.create_ticket(&ticket(&child, Some(&parent))).unwrap();
        // An assignment exercises list_all_assignments through the projection.
        store
            .create_assignment(&AssignmentRow {
                id: AssignmentId::generate(),
                ticket: parent.clone(),
                parent_assignment: None,
                assignee_key: "agent:x".into(),
                assignee_kind: "agent".into(),
                entity_id: None,
                title: "a".into(),
                description: String::new(),
                status: "assigned".into(),
                strategy: None,
                result: None,
                error: None,
                created_ms: 1,
                updated_ms: 1,
                completed_ms: None,
            })
            .unwrap();

        let lines = graph_lines(&store).unwrap();
        assert!(lines.iter().any(|l| l.starts_with("depends_on")));
        assert!(lines.iter().any(|l| l.contains(&format!("ticket:{child}"))));
    }
}
