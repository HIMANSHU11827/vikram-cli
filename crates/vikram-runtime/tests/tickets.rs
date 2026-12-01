// The process-global home lock is deliberately held across the turn: it is what keeps two tests
// from sharing one `VIKRAM_HOME`, and the guard is not used as a channel between tasks.
#![allow(clippy::await_holding_lock)]

use vikram_runtime::{Config, Runtime};

fn isolated_home(dir: &std::path::Path) -> std::sync::MutexGuard<'static, ()> {
    let guard = vikram_runtime::config::lock_security_env();
    unsafe { std::env::set_var("VIKRAM_HOME", dir.join("home")) };
    guard
}

fn config_for(dir: &std::path::Path) -> Config {
    Config {
        model: "test-model".into(),
        workspace_root: Some(dir.to_path_buf()),
        ..Config::default()
    }
}

fn now() -> u64 {
    vikram_runtime::types::now_ms()
}

#[tokio::test]
async fn bot_tickets_are_independent_and_private() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let tm = handle.tickets();

    let bot_a = "bot:codebot";
    let bot_b = "bot:reviewbot";
    let ta = tm
        .create_bot_ticket(bot_a, "Fix Python app", "fix it", now())
        .unwrap()
        .id;
    let tb = tm
        .create_bot_ticket(bot_b, "Review code", "review it", now())
        .unwrap()
        .id;

    // Each bot owns its own ticket.
    let a_rows = tm.list_by_owner(bot_a).unwrap();
    let b_rows = tm.list_by_owner(bot_b).unwrap();
    assert_eq!(a_rows.len(), 1);
    assert_eq!(b_rows.len(), 1);
    assert_ne!(ta, tb);

    // Bot A posts a private message.
    tm.post_message(&ta, bot_a, "bot", "secret progress", "private", None, now())
        .unwrap();

    // Bot A can read its own private message.
    let a_msgs = tm.messages_for(&ta, bot_a).unwrap();
    assert_eq!(a_msgs.len(), 1);

    // Bot B cannot read Bot A's ticket messages (not a participant).
    let b_read = tm.messages_for(&ta, bot_b);
    assert!(
        b_read.is_err(),
        "bot B must not read bot A's private ticket"
    );

    // Bot B's ticket has no messages from A.
    let b_msgs = tm.messages_for(&tb, bot_b).unwrap();
    assert!(b_msgs.is_empty());
}

#[tokio::test]
async fn hive_ticket_shared_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let tm = handle.tickets();

    let coord = "hive:rudra";
    let members = vec![("hive:karma".to_string(), "hive_member".to_string())];
    let tid = tm
        .create_hive_ticket(
            &vikram_contracts::HiveId::generate(),
            coord,
            "Build Rust browser",
            "build browser",
            "parallel",
            &members,
            now(),
        )
        .unwrap()
        .id;

    // Coordinator posts shared message.
    tm.post_message(
        &tid,
        coord,
        "hive_member",
        "decide rendering",
        "shared",
        None,
        now(),
    )
    .unwrap();
    // Member posts shared reply.
    tm.post_message(
        &tid,
        "hive:karma",
        "hive_member",
        "separate layout/paint",
        "shared",
        None,
        now(),
    )
    .unwrap();
    // Member posts private note.
    tm.post_message(
        &tid,
        "hive:karma",
        "hive_member",
        "private scratch",
        "private",
        None,
        now(),
    )
    .unwrap();

    // Coordinator sees all (shared + private as admin).
    let coord_msgs = tm.messages_for(&tid, coord).unwrap();
    assert_eq!(coord_msgs.len(), 3);

    // Member sees shared (2) + own private (1) = 3; cannot see other members' private (none here).
    let member_msgs = tm.messages_for(&tid, "hive:karma").unwrap();
    assert_eq!(member_msgs.len(), 3);

    // A non-participant cannot read.
    assert!(tm.messages_for(&tid, "outsider").is_err());
}

#[tokio::test]
async fn subagent_assignment_isolation_and_parent_report() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let tm = handle.tickets();

    let parent = "agent:rudra";
    let tid = tm
        .create(
            parent,
            "agent",
            "general",
            "Implement JWT",
            "implement jwt auth",
            "",
            None,
            None,
            None,
            None,
            now(),
        )
        .unwrap()
        .id;

    // Parent creates two sub-agent assignments.
    let a1 = tm
        .create_subagent_assignment(
            &tid,
            "sub:karma",
            "subagent",
            None,
            "Implement JWT",
            "impl",
            now(),
        )
        .unwrap();
    let a2 = tm
        .create_subagent_assignment(
            &tid,
            "sub:rohit",
            "subagent",
            None,
            "Write tests",
            "tests",
            now(),
        )
        .unwrap();

    // Assignments are linked to parent ticket.
    let asgs = tm.assignments(&tid).unwrap();
    assert_eq!(asgs.len(), 2);

    // Sub-agent A posts a private execution message.
    // First add sub-agent A as participant with write (owner adds).
    tm.add_participant(&vikram_store::TicketParticipantRow {
        ticket: tid.clone(),
        participant_key: "sub:karma".into(),
        participant_kind: "subagent".into(),
        entity_id: None,
        user_id: None,
        role: "assignee".into(),
        can_read: true,
        can_write: true,
        can_admin: false,
        joined_ms: now(),
    })
    .unwrap();
    tm.add_participant(&vikram_store::TicketParticipantRow {
        ticket: tid.clone(),
        participant_key: "sub:rohit".into(),
        participant_kind: "subagent".into(),
        entity_id: None,
        user_id: None,
        role: "assignee".into(),
        can_read: true,
        can_write: true,
        can_admin: false,
        joined_ms: now(),
    })
    .unwrap();

    tm.post_message(
        &tid,
        "sub:karma",
        "subagent",
        "private impl detail",
        "private",
        None,
        now(),
    )
    .unwrap();

    // Sub-agent B cannot see A's private message.
    let b_msgs = tm.messages_for(&tid, "sub:rohit").unwrap();
    assert!(
        !b_msgs.iter().any(|m| m.content == "private impl detail"),
        "sub-agent B must not read A's private message"
    );

    // Parent (owner) can see A's private message.
    tm.add_participant(&vikram_store::TicketParticipantRow {
        ticket: tid.clone(),
        participant_key: parent.into(),
        participant_kind: "agent".into(),
        entity_id: None,
        user_id: None,
        role: "owner".into(),
        can_read: true,
        can_write: true,
        can_admin: true,
        joined_ms: now(),
    })
    .unwrap();
    let parent_msgs = tm.messages_for(&tid, parent).unwrap();
    assert!(
        parent_msgs
            .iter()
            .any(|m| m.content == "private impl detail")
    );

    // Complete assignment A -> posts a shared report; parent sees it.
    tm.complete_assignment(&a1.id, "JWT implemented", "sub:karma", now())
        .unwrap();
    let parent_msgs2 = tm.messages_for(&tid, parent).unwrap();
    assert!(parent_msgs2.iter().any(|m| m.content.contains("[report]")));

    // Assignment completion does not complete the parent ticket.
    let t = tm.get(&tid).unwrap().unwrap();
    assert_ne!(t.status, "completed");

    // But assignment status is completed.
    let a1r = tm.get_assignment(&a1.id).unwrap().unwrap();
    assert_eq!(a1r.status, "completed");
    let _ = a2;
}

#[tokio::test]
async fn ticket_persistence_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let tid = {
        let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
        let handle = runtime.handle();
        let tm = handle.tickets();
        let t = tm
            .create(
                "bot:x",
                "bot",
                "bot",
                "Persist me",
                "req",
                "",
                None,
                None,
                None,
                None,
                now(),
            )
            .unwrap()
            .id;
        tm.post_message(&t, "bot:x", "bot", "hello", "shared", None, now())
            .unwrap();
        t
    };
    // reopen (new runtime, same home)
    let runtime2 = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle2 = runtime2.handle();
    let tm2 = handle2.tickets();
    let t2 = tm2.get(&tid).unwrap().unwrap();
    assert_eq!(t2.title, "Persist me");
    let msgs = tm2.messages_for(&tid, "bot:x").unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].content, "hello");
}

#[tokio::test]
async fn unauthorized_participant_cannot_post() {
    let dir = tempfile::tempdir().unwrap();
    let _home = isolated_home(dir.path());
    let runtime = Runtime::start(config_for(dir.path())).await.unwrap();
    let handle = runtime.handle();
    let tm = handle.tickets();
    let tid = tm
        .create(
            "owner",
            "user",
            "general",
            "T",
            "r",
            "",
            None,
            None,
            None,
            None,
            now(),
        )
        .unwrap()
        .id;
    // outsider not participant -> cannot post
    let res = tm.post_message(&tid, "outsider", "user", "hi", "shared", None, now());
    assert!(res.is_err());
}
