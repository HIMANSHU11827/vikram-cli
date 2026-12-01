use std::path::Path;

use vikram_daemon::daemon::{KANBAN_DISPATCHER, KANBAN_MAX_ATTEMPTS, KANBAN_STALE_MS};
use vikram_store::{
    KANBAN_DONE, KANBAN_FAILED, KANBAN_READY, KANBAN_REVIEW, KANBAN_RUNNING, KANBAN_TODO,
    KanbanCardId, KanbanCardRow, Store,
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
                depends_on: String::new(),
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
        KanbanAction::Reclaim {
            stale_minutes,
            max_attempts,
        } => reclaim(&store, stale_minutes, max_attempts, now)?,
        KanbanAction::DispatchStatus => dispatch_status(&store, now)?,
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

const STATUSES: &[&str] = &[
    KANBAN_TODO,
    KANBAN_READY,
    KANBAN_RUNNING,
    KANBAN_REVIEW,
    KANBAN_DONE,
    KANBAN_FAILED,
];

fn list(
    store: &Store,
    status: Option<&str>,
    assignee: Option<&str>,
) -> Result<Vec<String>, String> {
    // An unknown status filters to zero rows, which reads as an empty board — a typo must be
    // named, not reported as "no kanban cards".
    if let Some(status) = status
        && !STATUSES.contains(&status)
    {
        return Err(format!(
            "unknown status `{status}`; choose from {}",
            STATUSES.join(", ")
        ));
    }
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

/// The same reclaim the daemon's sweep runs each tick, on demand: `running` cards whose last
/// update is older than the window go back to `ready`, or to `failed` once the claim cap is
/// burned. Cards a live worker is still updating are untouched — the store's compare-and-set
/// is what makes that safe.
fn reclaim(
    store: &Store,
    stale_minutes: u64,
    max_attempts: u32,
    now: u64,
) -> Result<Vec<String>, String> {
    let stale_before = now.saturating_sub(stale_minutes.saturating_mul(60_000));
    let rows = store
        .reclaim_stale_kanban_cards(stale_before, max_attempts, now)
        .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(vec![format!(
            "no `running` card is older than {stale_minutes}m — nothing to reclaim"
        )]);
    }
    let mut out = vec![format!("{} card(s) reclaimed", rows.len())];
    for row in rows {
        out.push(format!(
            "`{}` is now `{}` after {} attempt(s)",
            row.id.as_str(),
            row.status,
            row.attempts
        ));
    }
    Ok(out)
}

/// The dispatcher's view of the board, read-only: how many cards sit in each state, which
/// `running` cards are already past the stale window, and which `ready` cards the daemon
/// would claim on its next tick.
fn dispatch_status(store: &Store, now: u64) -> Result<Vec<String>, String> {
    let rows = store
        .list_kanban_cards(None, None)
        .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(vec!["no kanban cards".to_string()]);
    }
    let mut counts = std::collections::BTreeMap::new();
    let mut stale = 0_u64;
    let mut dispatchable = 0_u64;
    let stale_before = now.saturating_sub(KANBAN_STALE_MS.max(0) as u64);
    for row in &rows {
        *counts.entry(row.status.as_str()).or_insert(0_u64) += 1;
        if row.status == KANBAN_RUNNING && row.updated_ms <= stale_before {
            stale += 1;
        }
        if row.status == KANBAN_READY
            && row
                .assignee
                .as_deref()
                .map(|a| a == KANBAN_DISPATCHER)
                .unwrap_or(true)
        {
            dispatchable += 1;
        }
    }
    let mut out = vec![format!("{} card(s) on the board", rows.len())];
    for status in STATUSES {
        out.push(format!(
            "  {status}: {}",
            counts.get(status).copied().unwrap_or(0)
        ));
    }
    out.push(format!(
        "dispatcher: {} `ready` card(s) it would claim as `{KANBAN_DISPATCHER}`",
        dispatchable
    ));
    out.push(format!(
        "stale: {stale} `running` card(s) past {}m — `vikram kanban reclaim` or the next daemon tick returns them",
        KANBAN_STALE_MS / 60_000
    ));
    out.push(format!(
        "retries: `failed` cards under {} attempt(s) are requeued by the sweep",
        KANBAN_MAX_ATTEMPTS
    ));
    Ok(out)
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
            depends_on: String::new(),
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
    fn a_misspelled_status_is_named_not_reported_as_an_empty_board() {
        let (_dir, store) = store_with(vec![card_row(
            "kanban-a",
            "audit the board",
            KANBAN_DONE,
            0,
        )]);
        let err = list(&store, Some("don"), None).expect_err("`don` is not a status");
        assert!(err.contains("unknown status `don`"), "{err}");
        assert!(err.contains("done"), "{err}");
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
    fn reclaim_returns_a_stale_running_card_and_spares_a_fresh_one() {
        let (_dir, store) = store_with(vec![
            card_row("kanban-old", "crashed", KANBAN_RUNNING, 0),
            card_row("kanban-new", "working", KANBAN_RUNNING, 0),
        ]);
        // Age the first card past the window; the second stays fresh.
        for (id, updated) in [("kanban-old", 1_000_u64), ("kanban-new", 9_000_000_u64)] {
            store
                .update_kanban_card(
                    &KanbanCardId::new(id),
                    Some(KANBAN_RUNNING),
                    None,
                    None,
                    updated,
                )
                .unwrap();
        }
        let lines = reclaim(&store, 15, 3, 9_000_000).unwrap();
        assert_eq!(lines[0], "1 card(s) reclaimed");
        assert!(
            lines[1].contains("`kanban-old` is now `ready`"),
            "{lines:?}"
        );
        let old = card(&store, "kanban-old").unwrap();
        assert_eq!(old.status, KANBAN_READY);
        let new = card(&store, "kanban-new").unwrap();
        assert_eq!(new.status, KANBAN_RUNNING, "a fresh card is not reclaimed");
    }

    #[test]
    fn reclaim_says_so_when_nothing_is_stale() {
        let (_dir, store) = store_with(vec![card_row(
            "kanban-a",
            "audit the board",
            KANBAN_READY,
            0,
        )]);
        let lines = reclaim(&store, 15, 3, 9_000_000).unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("nothing to reclaim"), "{lines:?}");
    }

    #[test]
    fn dispatch_status_counts_the_board_and_names_dispatchable_work() {
        let (_dir, store) = store_with(vec![
            card_row("kanban-r", "free for all", KANBAN_READY, 0),
            card_row("kanban-b", "bot only", KANBAN_READY, 0),
            card_row("kanban-s", "crashed", KANBAN_RUNNING, 0),
            card_row("kanban-d", "finished", KANBAN_DONE, 0),
        ]);
        // Point kanban-b at a bot: claim adopts the claimant as assignee, then the card goes
        // back to `ready` still addressed to it.
        store
            .claim_kanban_card(&KanbanCardId::new("kanban-b"), "bot-a", None, 9_000_000)
            .unwrap();
        store
            .update_kanban_card(
                &KanbanCardId::new("kanban-b"),
                Some(KANBAN_READY),
                None,
                None,
                9_000_000,
            )
            .unwrap();
        // Age kanban-s past the stale window.
        store
            .update_kanban_card(
                &KanbanCardId::new("kanban-s"),
                Some(KANBAN_RUNNING),
                None,
                None,
                1_000,
            )
            .unwrap();

        let lines = dispatch_status(&store, 9_000_000).unwrap();
        assert!(lines[0].starts_with("4 card(s)"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("ready: 2")), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("would claim as `daemon`") && l.contains('1')),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("stale: 1")), "{lines:?}");
    }

    #[test]
    fn an_unknown_card_is_named_in_the_error() {
        let (_dir, store) = store_with(Vec::new());
        let err = show(&store, "kanban-ghost").expect_err("no such card");
        assert_eq!(err, "no kanban card `kanban-ghost`");
    }
}
