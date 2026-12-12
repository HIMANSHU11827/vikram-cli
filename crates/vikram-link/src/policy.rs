//! One question, one function: may this token do this thing to this target?
//!
//! Every endpoint asks [`authorize`] before it touches the runtime, and the WebSocket asks it once
//! per event before it writes one. That is the whole point of keeping it in one place: a route
//! that forgets to ask is visible here, not scattered through a router.

use crate::tier::{SessionOwner, Tier};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    ListSessions,
    /// Read the full runtime snapshot, transcripts included. That is far more than the
    /// session catalogue: owner and root assistant only, never a read token.
    ReadSnapshot,
    /// Read the session catalogue: every session the store knows, closed tabs included,
    /// with titles and message counts. Same gate as the snapshot — titles are not for
    /// read tokens.
    ReadCatalogue,
    /// Open a new root session. The creator is not a linked device acting on an existing
    /// conversation, so this is the root assistant's (and the owner's) act.
    CreateSession,
    ReadEvents,
    /// Read the runtime's permission posture and the postures it may take. Reading is
    /// available to every tier that can list sessions.
    ReadMode,
    /// Change a session's permission posture. This persists as the standing choice, so it
    /// is an owner act: admin only, never a linked bot or the root assistant itself.
    SetMode,
    /// Declare (or clear) a session's acceptance check. Steering one conversation, so it
    /// carries the same reach as submitting to it.
    SetVerify,
    /// Annotate the last turn's recorded experience. Same reach as [`Action::Submit`].
    Feedback,
    Submit,
    /// Submit a whole message, attachments included. The same reach as [`Action::Submit`];
    /// a distinct action so the audit can tell a text turn from an image-bearing one.
    SubmitMessage,
    /// Post a host message into a session without starting a turn (imports, reports).
    /// Same reach as [`Action::Submit`].
    PostMessage,
    /// Stop the turn running in a session. It is the same reach as submitting one: whoever may
    /// steer a conversation may also halt it.
    Cancel,
    /// Open (load) a durable session in the runtime. Submitting already opens rows; this is
    /// the explicit form a surface that picks a conversation needs before it reads one.
    OpenSession,
    /// Steer the running turn with a follow-up instruction. Same reach as submitting.
    Steer,
    /// Close a session tab. Same reach as submitting: whoever may steer a conversation may
    /// also set it aside.
    CloseSession,
    /// Rename a session. Same reach as submitting.
    RenameSession,
    /// Answer a question the agent put to its operator. Questions arrive on the event
    /// stream; answering one is the operator's act, like answering an approval.
    AnswerQuestion,
    /// Dismiss a pending question without answering. Same reach as answering.
    DismissQuestion,
    /// Edit the messages queued behind a running turn (rewrite, remove, reorder, flip).
    /// Steering the conversation, so it carries submit's reach.
    PendingEdit,
    /// Run a user command (a slash expansion) in a session. Submitting by another name,
    /// so it carries submit's reach.
    RunUserCommand,
    /// Compact a session's context on demand. Host work on one conversation: submit's reach.
    CompactSession,
    /// Export a session's transcript wholesale. Owner and root assistant only, like the
    /// snapshot: a transcript leaving the machine is not a read-tier act.
    ExportSession,
    /// Read the durable allow-list. Owner and root assistant only: the rules name what
    /// runs without asking.
    ReadAllowlist,
    /// Change the durable allow-list (keep an approval, drop a rule). Writes permissions
    /// that outlive the decision, so only the owner admin token may — the same gate as
    /// persisting an approval answer.
    ManageAllowlist,
    /// Create, rename, re-role, delete and drive the runtime's bots. Owner and root
    /// assistant only: a bot token managing other bots would be an escalation.
    ManageBots,
    /// Create, inspect, empty and delete HIVE rosters. Same gate as bots.
    ManageHives,
    /// Run a hive conversation to its transcript end (`hive_run`). Same gate as rosters:
    /// a run spends the host's provider on every participant, so it is not a read-tier act.
    RunHive,
    /// Complete a background task. Same gate as bots.
    ManageTasks,
    /// Read the admin panels' lists (skills, plugins, memory, MCP servers, tools).
    /// Owner and root assistant only, like the snapshot.
    ReadPanels,
    /// Change skills on disk (create, rename, delete, import, enable, disable). Owner
    /// admin only: skills are code the runtime will execute as instructions.
    ManageSkills,
    /// Install, uninstall and enable plugins. Owner admin only, same reason as skills.
    ManagePlugins,
    /// Write or delete durable memory by hand. Owner admin only: memory steers every
    /// later turn's context.
    ManageMemory,
    /// Toggle an MCP server's visibility. Owner admin only.
    ManageMcp,
    /// Enable or disable tools in the registry. Owner admin only.
    ManageTools,
    /// Rewire the provider (endpoint, key env, provider name). Owner admin only.
    ManageProvider,
    /// Switch one session's model. Steering a conversation, so submit's reach.
    SetModel,
    /// Refresh the model list from the provider. Admin/main, like reading panels.
    RefreshModels,
    /// Reload the runtime's configuration from disk (model/provider rewiring included).
    /// Owner admin only, like the provider verbs it can trigger.
    ReloadConfig,
    ListApprovals,
    /// Answering an approval. `persist` is the difference between one decision and a durable rule.
    AnswerApproval {
        persist: bool,
    },
    ListTokens,
    ManageTokens,
    ReadAudit,
    /// Firing a webhook hook (`POST /triggers/<name>`): an external system's way to raise a daemon
    /// event. Main and admin only — a fired hook can wake jobs, so it is not a read-tier act.
    FireTrigger,
    /// Listing the hook names something subscribes to (`GET /triggers`). Same tiers as firing:
    /// the list tells an automation exactly what it can set off.
    ListTriggers,
}

impl Action {
    pub fn as_str(&self) -> &'static str {
        match self {
            Action::ListSessions => "sessions",
            Action::ReadSnapshot => "snapshot",
            Action::ReadCatalogue => "catalogue",
            Action::CreateSession => "create-session",
            Action::ReadEvents => "events",
            Action::ReadMode => "mode",
            Action::SetMode => "set-mode",
            Action::SetVerify => "verify",
            Action::Feedback => "feedback",
            Action::Submit => "submit",
            Action::SubmitMessage => "submit-message",
            Action::PostMessage => "post-message",
            Action::Cancel => "cancel",
            Action::OpenSession => "open-session",
            Action::Steer => "steer",
            Action::CloseSession => "close-session",
            Action::RenameSession => "rename-session",
            Action::AnswerQuestion => "answer-question",
            Action::DismissQuestion => "dismiss-question",
            Action::PendingEdit => "pending",
            Action::RunUserCommand => "run-command",
            Action::CompactSession => "compact",
            Action::ExportSession => "export",
            Action::ReadAllowlist => "allowlist",
            Action::ManageAllowlist => "manage-allowlist",
            Action::ManageBots => "bots",
            Action::ManageHives => "hives",
            Action::RunHive => "run-hive",
            Action::ManageTasks => "tasks",
            Action::ReadPanels => "panels",
            Action::ManageSkills => "skills",
            Action::ManagePlugins => "plugins",
            Action::ManageMemory => "memory",
            Action::ManageMcp => "mcp",
            Action::ManageTools => "tools",
            Action::ManageProvider => "provider",
            Action::SetModel => "set-model",
            Action::RefreshModels => "refresh-models",
            Action::ReloadConfig => "reload-config",
            Action::ListApprovals => "approvals",
            Action::AnswerApproval { persist: false } => "answer-approval",
            Action::AnswerApproval { persist: true } => "keep-approval",
            Action::ListTokens => "list-tokens",
            Action::ManageTokens => "manage-tokens",
            Action::ReadAudit => "audit",
            Action::FireTrigger => "fire-trigger",
            Action::ListTriggers => "list-triggers",
        }
    }

    /// The phrase a 403 uses: "tier `bot:alpha` may not <this>".
    fn phrase(&self) -> &'static str {
        match self {
            Action::ListSessions => "list sessions",
            Action::ReadSnapshot => "read the full snapshot",
            Action::ReadCatalogue => "read the session catalogue",
            Action::CreateSession => "open a session",
            Action::ReadEvents => "read the event stream",
            Action::ReadMode => "read the permission posture",
            Action::SetMode => "change the permission posture",
            Action::SetVerify => "set a session's acceptance check",
            Action::Feedback => "annotate a turn's experience",
            Action::Submit => "submit a turn",
            Action::SubmitMessage => "submit a turn with attachments",
            Action::PostMessage => "post a host message",
            Action::Cancel => "stop a turn",
            Action::OpenSession => "open a session",
            Action::Steer => "steer a turn",
            Action::CloseSession => "close a session",
            Action::RenameSession => "rename a session",
            Action::AnswerQuestion => "answer a question",
            Action::DismissQuestion => "dismiss a question",
            Action::PendingEdit => "edit pending messages",
            Action::RunUserCommand => "run a user command",
            Action::CompactSession => "compact a session",
            Action::ExportSession => "export a session transcript",
            Action::ReadAllowlist => "read the allow-list",
            Action::ManageAllowlist => "change the allow-list",
            Action::ManageBots => "manage bots",
            Action::ManageHives => "manage hives",
            Action::RunHive => "run a hive",
            Action::ManageTasks => "complete tasks",
            Action::ReadPanels => "read the admin panels",
            Action::ManageSkills => "manage skills",
            Action::ManagePlugins => "manage plugins",
            Action::ManageMemory => "manage memory",
            Action::ManageMcp => "manage MCP servers",
            Action::ManageTools => "manage tools",
            Action::ManageProvider => "rewire the provider",
            Action::SetModel => "switch a session's model",
            Action::RefreshModels => "refresh the model list",
            Action::ReloadConfig => "reload the configuration",
            Action::ListApprovals => "list approvals",
            Action::AnswerApproval { persist: false } => "answer an approval",
            Action::AnswerApproval { persist: true } => "keep an approval as a durable rule",
            Action::ListTokens => "list link tokens",
            Action::ManageTokens => "mint or revoke link tokens",
            Action::ReadAudit => "read the audit log",
            Action::FireTrigger => "fire a webhook trigger",
            Action::ListTriggers => "list webhook triggers",
        }
    }
}

/// What an action is aimed at. A session target carries who owns it, because that is the only
/// thing that decides whether a bot or team tier reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub id: String,
    pub owner: SessionOwner,
}

/// A refusal. `Unauthorized` is a 401 (the caller has no usable token); `Forbidden` is a 403 that
/// names the tier, so a linked device knows exactly which tier it needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Denial {
    Unauthorized(String),
    Forbidden { tier: String, reason: String },
}

impl fmt::Display for Denial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Denial::Unauthorized(reason) => f.write_str(reason),
            Denial::Forbidden { reason, .. } => f.write_str(reason),
        }
    }
}

fn forbidden(tier: &Tier, action: Action, detail: &str) -> Denial {
    Denial::Forbidden {
        tier: tier.to_string(),
        reason: format!("tier `{tier}` may not {}: {detail}", action.phrase()),
    }
}

/// The boundary. `is_owner` is whether this token is the one `admin` token that owns the runtime;
/// it only matters for keeping an approval, which writes a rule that outlives the decision.
pub fn authorize(
    tier: &Tier,
    is_owner: bool,
    action: Action,
    target: Option<&Target>,
) -> Result<(), Denial> {
    match action {
        Action::ListSessions | Action::ReadEvents | Action::ReadMode => Ok(()),
        Action::SetMode => match tier {
            Tier::Admin => Ok(()),
            _ => Err(forbidden(
                tier,
                action,
                "the permission posture is the owner's standing choice; a linked token may \
                 read it but not move it",
            )),
        },
        Action::CreateSession => match tier {
            Tier::Admin | Tier::Main => Ok(()),
            _ => Err(forbidden(
                tier,
                action,
                "opening sessions belongs to the owner and the root assistant",
            )),
        },
        Action::Submit
        | Action::SubmitMessage
        | Action::PostMessage
        | Action::Cancel
        | Action::SetVerify
        | Action::Feedback
        | Action::OpenSession
        | Action::Steer
        | Action::CloseSession
        | Action::RenameSession
        | Action::PendingEdit
        | Action::RunUserCommand
        | Action::CompactSession
        | Action::SetModel => {
            let Some(target) = target else {
                return Err(forbidden(tier, action, "no session was named"));
            };
            if tier.may_submit(&target.owner) {
                Ok(())
            } else if matches!(tier, Tier::Read) {
                Err(forbidden(
                    tier,
                    action,
                    "a read token receives events and acts on nothing",
                ))
            } else {
                Err(forbidden(
                    tier,
                    action,
                    &format!(
                        "session `{}` belongs to the {} {}",
                        target.id,
                        target.owner.kind(),
                        target.owner.name().unwrap_or("operator")
                    ),
                ))
            }
        }
        Action::ListApprovals
        | Action::AnswerQuestion
        | Action::DismissQuestion
        | Action::FireTrigger
        | Action::ListTriggers
        | Action::ReadSnapshot
        | Action::ReadCatalogue
        | Action::ExportSession
        | Action::ReadAllowlist
        | Action::ManageBots
        | Action::ManageHives
        | Action::RunHive
        | Action::ManageTasks
        | Action::ReadPanels
        | Action::RefreshModels => match tier {
            Tier::Admin | Tier::Main => Ok(()),
            _ => Err(forbidden(
                tier,
                action,
                "this belongs to the owner and the root assistant",
            )),
        },
        Action::ManageAllowlist
        | Action::ManageSkills
        | Action::ManagePlugins
        | Action::ManageMemory
        | Action::ManageMcp
        | Action::ManageTools
        | Action::ManageProvider
        | Action::ReloadConfig => match tier {
            Tier::Admin if is_owner => Ok(()),
            Tier::Admin => Err(forbidden(
                tier,
                action,
                "only the owner admin token may do this",
            )),
            _ => Err(forbidden(tier, action, "this belongs to the owner")),
        },
        Action::AnswerApproval { persist } => match (tier, persist) {
            (Tier::Admin, true) if !is_owner => Err(forbidden(
                tier,
                action,
                "only the owner admin token may keep a durable rule",
            )),
            (Tier::Admin, _) | (Tier::Main, false) => Ok(()),
            (Tier::Main, true) => Err(forbidden(
                tier,
                action,
                "keeping a rule is an owner decision; answer without `persist` instead",
            )),
            _ => Err(forbidden(
                tier,
                action,
                "approvals belong to the owner and the root assistant",
            )),
        },
        Action::ListTokens | Action::ManageTokens | Action::ReadAudit => match tier {
            Tier::Admin => Ok(()),
            _ => Err(forbidden(
                tier,
                action,
                "token administration and the audit log are the admin tier's",
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> Target {
        Target {
            id: "ses_root".into(),
            owner: SessionOwner::Root,
        }
    }

    fn bot() -> Target {
        Target {
            id: "ses_bot".into(),
            owner: SessionOwner::Bot("alpha".into()),
        }
    }

    fn team() -> Target {
        Target {
            id: "ses_team".into(),
            owner: SessionOwner::Team("alpha".into()),
        }
    }

    fn can(tier: &str, action: Action, target: Option<&Target>) -> bool {
        let tier = Tier::parse(tier).unwrap();
        authorize(&tier, true, action, target).is_ok()
    }

    #[test]
    fn the_submit_matrix_is_the_tier_table() {
        let cases: [(&str, &Target, bool); 10] = [
            ("admin", &root(), true),
            ("main", &root(), true),
            ("bots", &bot(), true),
            ("bots", &root(), false),
            ("bot:alpha", &bot(), true),
            ("bot:beta", &bot(), false),
            ("team", &team(), true),
            ("team:alpha", &team(), true),
            ("team:beta", &team(), false),
            ("read", &root(), false),
        ];
        for (tier, target, expected) in cases {
            assert_eq!(
                can(tier, Action::Submit, Some(target)),
                expected,
                "`{tier}` submitting to a {} session",
                target.owner.kind()
            );
        }
        assert!(
            !can("read", Action::Submit, Some(&bot())),
            "read never writes"
        );
    }

    #[test]
    fn opening_a_session_belongs_to_the_root_assistant() {
        assert!(can("admin", Action::CreateSession, None));
        assert!(can("main", Action::CreateSession, None));
        for tier in ["bots", "bot:alpha", "team", "team:alpha", "read"] {
            assert!(
                !can(tier, Action::CreateSession, None),
                "`{tier}` may not create a session"
            );
        }
    }

    #[test]
    fn stopping_a_turn_has_the_same_reach_as_submitting_one() {
        for (tier, target) in [
            ("admin", root()),
            ("main", root()),
            ("bots", bot()),
            ("team", team()),
        ] {
            assert!(
                can(tier, Action::Cancel, Some(&target)),
                "`{tier}` may stop what it may submit"
            );
        }
        assert!(!can("bots", Action::Cancel, Some(&root())));
        assert!(!can("read", Action::Cancel, Some(&root())));
        assert!(!can("admin", Action::Cancel, None), "a session is named");
    }

    #[test]
    fn the_posture_is_readable_by_all_but_changeable_only_by_the_owner() {
        for tier in ["admin", "main", "bots", "bot:alpha", "team", "read"] {
            assert!(
                can(tier, Action::ReadMode, None),
                "`{tier}` may read the posture"
            );
        }
        assert!(can("admin", Action::SetMode, None));
        for tier in ["main", "bots", "bot:alpha", "team", "team:alpha", "read"] {
            assert!(
                !can(tier, Action::SetMode, None),
                "`{tier}` may not move the posture"
            );
        }
    }

    #[test]
    fn the_allowlist_is_read_by_main_and_changed_only_by_the_owner() {
        assert!(can("admin", Action::ReadAllowlist, None));
        assert!(can("main", Action::ReadAllowlist, None));
        assert!(!can("bots", Action::ReadAllowlist, None));
        assert!(!can("read", Action::ReadAllowlist, None));

        let admin = Tier::parse("admin").unwrap();
        assert!(authorize(&admin, true, Action::ManageAllowlist, None).is_ok());
        assert!(
            authorize(&admin, false, Action::ManageAllowlist, None).is_err(),
            "a non-owner admin token may answer approvals but not rewrite durable rules"
        );
        assert!(!can("main", Action::ManageAllowlist, None));
        assert!(!can("read", Action::ManageAllowlist, None));
    }

    #[test]
    fn bots_hives_and_tasks_belong_to_main_and_admin() {
        for action in [Action::ManageBots, Action::ManageHives, Action::ManageTasks] {
            assert!(can("admin", action, None), "admin may {}", action.as_str());
            assert!(can("main", action, None), "main may {}", action.as_str());
            for tier in ["bots", "bot:alpha", "team", "team:alpha", "read"] {
                assert!(
                    !can(tier, action, None),
                    "`{tier}` may not {}",
                    action.as_str()
                );
            }
        }
    }

    #[test]
    fn running_a_hive_belongs_to_main_and_admin() {
        assert!(can("admin", Action::RunHive, None), "admin may run a hive");
        assert!(can("main", Action::RunHive, None), "main may run a hive");
        for tier in ["bots", "bot:alpha", "team", "team:alpha", "read"] {
            assert!(
                !can(tier, Action::RunHive, None),
                "`{tier}` may not run a hive"
            );
        }
    }

    #[test]
    fn panels_read_at_main_and_change_only_for_the_owner() {
        for action in [Action::ReadPanels, Action::RefreshModels] {
            assert!(can("admin", action, None));
            assert!(can("main", action, None));
            assert!(!can("bots", action, None));
            assert!(!can("read", action, None));
        }
        let admin = Tier::parse("admin").unwrap();
        for action in [
            Action::ManageSkills,
            Action::ManagePlugins,
            Action::ManageMemory,
            Action::ManageMcp,
            Action::ManageTools,
            Action::ManageProvider,
            Action::ReloadConfig,
        ] {
            assert!(
                authorize(&admin, true, action, None).is_ok(),
                "the owner may {}",
                action.as_str()
            );
            assert!(
                authorize(&admin, false, action, None).is_err(),
                "a non-owner admin may not {}",
                action.as_str()
            );
            assert!(
                !can("main", action, None),
                "main may not {}",
                action.as_str()
            );
        }
        // SetModel rides the submit reach.
        assert!(can("admin", Action::SetModel, Some(&root())));
        assert!(can("bots", Action::SetModel, Some(&bot())));
        assert!(!can("bots", Action::SetModel, Some(&root())));
        assert!(!can("read", Action::SetModel, Some(&root())));
    }

    #[test]
    fn questions_belong_to_main_and_admin() {
        for action in [Action::AnswerQuestion, Action::DismissQuestion] {
            assert!(can("admin", action, None), "admin may {}", action.as_str());
            assert!(can("main", action, None), "main may {}", action.as_str());
            for tier in ["bots", "bot:alpha", "team", "team:alpha", "read"] {
                assert!(
                    !can(tier, action, None),
                    "`{tier}` may not {}",
                    action.as_str()
                );
            }
        }
    }

    #[test]
    fn the_catalogue_shares_the_snapshots_gate() {
        for action in [
            Action::ReadSnapshot,
            Action::ReadCatalogue,
            Action::ExportSession,
        ] {
            assert!(can("admin", action, None));
            assert!(can("main", action, None));
            assert!(!can("read", action, None), "titles are not for read tokens");
            assert!(!can("bots", action, None));
        }
    }

    #[test]
    fn the_full_snapshot_belongs_to_main_and_admin() {
        assert!(can("admin", Action::ReadSnapshot, None));
        assert!(can("main", Action::ReadSnapshot, None));
        for tier in ["bots", "bot:alpha", "team", "team:alpha", "read"] {
            assert!(
                !can(tier, Action::ReadSnapshot, None),
                "`{tier}` may not read transcripts wholesale"
            );
        }
    }

    #[test]
    fn verify_and_feedback_have_the_same_reach_as_submitting() {
        for action in [
            Action::SetVerify,
            Action::Feedback,
            Action::SubmitMessage,
            Action::OpenSession,
            Action::Steer,
            Action::CloseSession,
            Action::RenameSession,
            Action::PendingEdit,
            Action::RunUserCommand,
            Action::CompactSession,
        ] {
            assert!(can("admin", action, Some(&root())));
            assert!(can("bots", action, Some(&bot())));
            assert!(!can("bots", action, Some(&root())));
            assert!(!can("read", action, Some(&root())));
            assert!(!can("admin", action, None), "a session is named");
        }
    }

    #[test]
    fn administration_is_admin_only() {
        for action in [
            Action::ListTokens,
            Action::ManageTokens,
            Action::ReadAudit,
            Action::AnswerApproval { persist: true },
        ] {
            assert!(can("admin", action, None), "admin may {}", action.as_str());
            for tier in ["main", "bots", "bot:alpha", "team", "team:alpha", "read"] {
                assert!(
                    !can(tier, action, None),
                    "`{tier}` may not {}",
                    action.as_str()
                );
            }
        }
    }

    #[test]
    fn triggers_belong_to_main_and_admin() {
        for action in [Action::FireTrigger, Action::ListTriggers] {
            assert!(can("admin", action, None), "admin may {}", action.as_str());
            assert!(can("main", action, None), "main may {}", action.as_str());
            for tier in ["bots", "bot:alpha", "team", "team:alpha", "read"] {
                assert!(
                    !can(tier, action, None),
                    "`{tier}` may not {}",
                    action.as_str()
                );
            }
        }
    }

    #[test]
    fn keeping_a_rule_needs_the_owner_not_merely_admin() {
        let admin = Tier::parse("admin").unwrap();
        assert!(
            authorize(
                &admin,
                false,
                Action::AnswerApproval { persist: true },
                None
            )
            .is_err()
        );
        assert!(
            authorize(
                &admin,
                false,
                Action::AnswerApproval { persist: false },
                None
            )
            .is_ok()
        );
        assert!(authorize(&admin, true, Action::AnswerApproval { persist: true }, None).is_ok());
    }

    #[test]
    fn a_refusal_names_the_tier() {
        let tier = Tier::parse("bot:alpha").unwrap();
        let err = authorize(&tier, false, Action::Submit, Some(&root())).unwrap_err();
        match err {
            Denial::Forbidden { tier, reason } => {
                assert_eq!(tier, "bot:alpha");
                assert!(reason.contains("bot:alpha"));
                assert!(reason.contains("root"));
            }
            other => panic!("expected a forbidden refusal, got {other:?}"),
        }
    }

    #[test]
    fn every_tier_reads_events_and_sessions() {
        for tier in [
            "admin",
            "main",
            "bots",
            "bot:alpha",
            "team",
            "team:alpha",
            "read",
        ] {
            assert!(can(tier, Action::ListSessions, None));
            assert!(can(tier, Action::ReadEvents, None));
        }
    }
}
