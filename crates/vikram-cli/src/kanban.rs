use std::path::Path;

use vikram_store::{
    KANBAN_DONE, KANBAN_FAILED, KANBAN_READY, KANBAN_REVIEW, KANBAN_RUNNING, KanbanCardId,
    KanbanCardRow, Store,
};

use crate::KanbanAction;
use crate::evolution::truncate;

pub fn run(action: KanbanAction, db: &Path) -> Result<(), String> {
    let store = open_existing(db)?;
    let now = vikram_runtime::types::now_ms();
    let lines = match action {
        KanbanAction::List { status, assignee } => {
            list(&store, status.as_deref(), assignee.as_deref())?
        }
        KanbanAction::New {
            title,
            description,
            priority,
            assignee,
        } => {
            let row = KanbanCardRow {
                id: KanbanCardId::generate(),
                title,
                description,
                status: KANBAN_READY.to_string(),
                assignee,
                session_id: None,
                priority,
                notes: String::new(),
                created_ms: now,
                updated_ms: now,
                attempts: 0,
                last_error: None,
            };
            let card = store.create_kanban_card(&row).map_err(|e| e.to_string())?;
            vec![format!(
                "card `{}` created as `{}` — claim it with `vikram kanban claim {}`",
                card.id.as_str(),
                card.status,
                card.id.as_str()
            )]
        }
        KanbanAction::Show { id } => show(&store, &id)?,
        KanbanAction::Claim { id, name } => claim(&store, &id, &name, now)?,
        KanbanAction::Done { id, notes } => {
            finish(&store, &id, KANBAN_DONE, notes.as_deref(), None, now)?
        }
        KanbanAction::Fail { id, error } => {
            finish(&store, &id, KANBAN_FAILED, None, error.as_deref(), now)?
        }
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

fn open_existing(db: &Path) -> Result<Store, String> {
    if !db.exists() {
        return Err(format!(
            "no database at {} — the runtime has not recorded anything yet",
            db.display()
        ));
    }
    Store::open(db).map_err(|e| e.to_string())
}

fn list(
    store: &Store,
    status: Option<&str>,
    assignee: Option<&str>,
) -> Result<Vec<String>, String> {
    let rows = store
        .list_kanban_cards(status, assignee)
        .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(vec!["no kanban cards".to_string()]);
    }
    let mut out = vec![format!("{} card(s), highest priority first", rows.len())];
    for row in rows {
        out.push(describe(&row));
    }
    Ok(out)
}

fn show(store: &Store, id: &str) -> Result<Vec<String>, String> {
    let card = card(store, id)?;
    let mut out = vec![
        format!("id: {}", card.id.as_str()),
        format!("title: {}", card.title),
        format!(
            "status: {}  priority: {}  attempts: {}",
            card.status, card.priority, card.attempts
        ),
        format!(
            "created_ms: {}  updated_ms: {}",
            card.created_ms, card.updated_ms
        ),
    ];
    if let Some(assignee) = &card.assignee {
        out.push(format!("assignee: {assignee}"));
    }
    if let Some(session) = &card.session_id {
        out.push(format!("session: {}", session.as_str()));
    }
    if !card.description.is_empty() {
        out.push(format!("description: {}", card.description));
    }
    if let Some(error) = &card.last_error {
        out.push(format!("last_error: {error}"));
    }
    if !card.notes.is_empty() {
        out.push("notes:".to_string());
        for note in card.notes.lines() {
            out.push(format!("  {}", truncate(note.trim(), 200)));
        }
    }
    Ok(out)
}

/// The CLI claim is the same CAS the `kanban.claim` tool runs: `ready` → `running`, and a card
/// assigned to someone else refuses even while it sits ready.
fn claim(store: &Store, id: &str, claimant: &str, now: u64) -> Result<Vec<String>, String> {
    let card_id = KanbanCardId::new(id);
    match store
        .claim_kanban_card(&card_id, claimant, None, now)
        .map_err(|e| e.to_string())?
    {
        true => Ok(vec![format!(
            "claimed `{id}` as `{claimant}` — it is `running`; finish it with `vikram kanban done {id}`"
        )]),
        false => {
            let card = card(store, id)?;
            Err(format!(
                "could not claim `{id}`: it is `{}`, assignee `{}`",
                card.status,
                card.assignee.as_deref().unwrap_or("(unassigned)")
            ))
        }
    }
}

/// `done`/`fail` are how the operator closes out a card a worker left `running` or parked in
/// `review`. Anything earlier in the lifecycle must be claimed first — the board does not let a
/// card skip the work.
fn finish(
    store: &Store,
    id: &str,
    status: &str,
    notes: Option<&str>,
    error: Option<&str>,
    now: u64,
) -> Result<Vec<String>, String> {
    let card_id = KanbanCardId::new(id);
    let card = card(store, id)?;
    if !matches!(card.status.as_str(), KANBAN_RUNNING | KANBAN_REVIEW) {
        return Err(format!(
            "card `{id}` is `{}`; only a `running` or `review` card can be marked `{status}` — claim it first",
            card.status
        ));
    }
    let updated = store
        .update_kanban_card(&card_id, Some(status), notes, error, now)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no kanban card `{id}`"))?;
    Ok(vec![format!(
        "`{}` is now `{}`",
        updated.id.as_str(),
        updated.status
    )])
}

fn card(store: &Store, id: &str) -> Result<KanbanCardRow, String> {
    store
        .get_kanban_card(&KanbanCardId::new(id))
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no kanban card `{id}`"))
}

fn describe(card: &KanbanCardRow) -> String {
    let mut line = format!(
        "{}  {}  p{}  attempt {}  {}",
        card.id.as_str(),
        card.status,
        card.priority,
        card.attempts,
        truncate(card.title.trim(), 80)
    );
    if let Some(assignee) = &card.assignee {
        line.push_str(&format!("  @{assignee}"));
    }
    if let Some(error) = &card.last_error {
        line.push_str(&format!("  ({})", truncate(error.trim(), 60)));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(cards: Vec<KanbanCardRow>) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("vikram.db");
        let store = Store::open(&db).unwrap();
        for row in cards {
            store.create_kanban_card(&row).unwrap();
        }
        (dir, store)
    }

    fn card_row(id: &str, title: &str, status: &str, priority: i64) -> KanbanCardRow {
        KanbanCardRow {
            id: KanbanCardId::new(id),
            title: title.into(),
            description: String::new(),
            status: status.into(),
            assignee: None,
            session_id: None,
            priority,
            notes: String::new(),
            created_ms: 1_000,
            updated_ms: 1_000,
            attempts: 0,
            last_error: None,
        }
    }

    #[test]
    fn the_list_names_each_card_with_its_state() {
        let (_dir, store) = store_with(vec![
            card_row("kanban-a", "audit the board", KANBAN_READY, 3),
            card_row("kanban-b", "port the exporter", KANBAN_RUNNING, 0),
        ]);
        let lines = list(&store, None, None).unwrap();
        assert_eq!(lines[0], "2 card(s), highest priority first");
        assert!(lines[1].starts_with("kanban-a  ready  p3"));
        assert!(lines[2].starts_with("kanban-b  running  p0"));
    }

    #[test]
    fn a_status_filter_that_matches_nothing_says_the_board_is_empty() {
        let (_dir, store) = store_with(vec![card_row(
            "kanban-a",
            "audit the board",
            KANBAN_DONE,
            0,
        )]);
        let lines = list(&store, Some("running"), None).unwrap();
        assert_eq!(lines, vec!["no kanban cards".to_string()]);
    }

    #[test]
    fn show_prints_the_card_in_full() {
        let (_dir, store) = store_with(vec![card_row(
            "kanban-a",
            "audit the board",
            KANBAN_READY,
            1,
        )]);
        store
            .claim_kanban_card(&KanbanCardId::new("kanban-a"), "bot-a", None, 2_000)
            .unwrap();
        store
            .update_kanban_card(
                &KanbanCardId::new("kanban-a"),
                Some(KANBAN_REVIEW),
                Some("half done"),
                None,
                3_000,
            )
            .unwrap();
        let lines = show(&store, "kanban-a").unwrap();
        assert!(lines.contains(&"status: review  priority: 1  attempts: 1".to_string()));
        assert!(lines.contains(&"assignee: bot-a".to_string()));
        assert!(lines.contains(&"  half done".to_string()));
    }

    #[test]
    fn claim_then_done_closes_a_card_and_a_ready_card_cannot_skip_to_done() {
        let (_dir, store) = store_with(vec![card_row(
            "kanban-a",
            "audit the board",
            KANBAN_READY,
            0,
        )]);
        let err = finish(&store, "kanban-a", KANBAN_DONE, None, None, 2_000)
            .expect_err("a ready card has no work to close");
        assert!(err.contains("only a `running` or `review` card"), "{err}");

        claim(&store, "kanban-a", "cli", 2_000).unwrap();
        let lines = finish(
            &store,
            "kanban-a",
            KANBAN_DONE,
            Some("audited"),
            None,
            3_000,
        )
        .unwrap();
        assert_eq!(lines, vec!["`kanban-a` is now `done`".to_string()]);
        let card = card(&store, "kanban-a").unwrap();
        assert_eq!(card.status, KANBAN_DONE);
        assert_eq!(card.notes, "audited");
    }

    #[test]
    fn an_unknown_card_is_named_in_the_error() {
        let (_dir, store) = store_with(Vec::new());
        let err = show(&store, "kanban-ghost").expect_err("no such card");
        assert_eq!(err, "no kanban card `kanban-ghost`");
    }
}
