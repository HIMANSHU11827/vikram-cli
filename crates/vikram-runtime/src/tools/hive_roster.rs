use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vikram_contracts::{ActionKind, BotId, PermissionRequest, SideEffect, Trust, VikramError};

use crate::config::database_path;
use crate::hive_roster::HiveRosterManager;
use vikram_store::{BotRow, Store};

use crate::tools::*;
pub(crate) struct HiveCreate;

impl Tool for HiveCreate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hive.create".into(),
            description: "Create a new hive.".into(),
            schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let name = arg_str(args, "name")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "hive.create",
            name,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let name = arg_str(args, "name")?;
        let mgr = HiveRosterManager::load();
        match mgr.create(&name) {
            Ok(()) => Ok(ToolOutput {
                content: format!("created hive `{name}`"),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct HiveList;

impl Tool for HiveList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hive.list".into(),
            description: "List hives and their members.".into(),
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "hive.list",
            "rosters",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let mgr = HiveRosterManager::load();
        let rosters = mgr.list();
        if rosters.is_empty() {
            return Ok(ToolOutput {
                content: "no hives".into(),
                ok: true,
            });
        }
        let body = rosters
            .iter()
            .map(|t| {
                let members = t
                    .members
                    .iter()
                    .map(|m| m.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}: [{}]", t.name, members)
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

pub(crate) struct HiveShow;

impl Tool for HiveShow {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hive.show".into(),
            description: "Show details of a hive.".into(),
            schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let name = arg_str(args, "name")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "hive.show",
            name,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let name = arg_str(args, "name")?;
        let mgr = HiveRosterManager::load();
        match mgr.get(&name) {
            Some(roster) => {
                let members = roster
                    .members
                    .iter()
                    .map(|m| m.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let task = roster.task.clone().unwrap_or_else(|| "(none)".to_string());
                let content = format!(
                    "name: {}\nmembers: [{}]\ntask: {}\ncreated_ms: {}",
                    roster.name, members, task, roster.created_ms
                );
                Ok(ToolOutput {
                    content: carried(content, ctx),
                    ok: true,
                })
            }
            None => Ok(ToolOutput {
                content: format!("hive not found: {name}"),
                ok: false,
            }),
        }
    }
}

/// One `hive.delegate` call may start at most this many child runs. Each target becomes a
/// delegated session and a full agent turn, so an unbounded roster is unbounded model spend;
/// members past the cap are reported as skipped rather than silently dropped.
const MAX_DELEGATION_TARGETS: usize = 8;

/// Longest declared category kept. Categories are short labels (`fs`, `coding`, a ticket
/// `kind`); the cap keeps a roster's task record from becoming a paragraph.
const MAX_CATEGORY_LEN: usize = 64;

/// How far back agent routing scans recorded experiences across *all* agents — wider than the
/// per-agent model scan (`turn::ROUTED_MODEL_SCAN`) because one call must see every roster
/// member's record at once.
const AGENT_ROUTE_SCAN: usize = 200;

/// Recorded experiences a roster member needs in the declared category before routing prefers
/// it — the same evidence bar `turn::ROUTED_MODEL_MIN_SAMPLES` sets for models. Below it the
/// fan-out stays as it was: cold-start delegates to everyone, never to a guess.
const AGENT_ROUTE_MIN_SAMPLES: usize = 5;

/// The declared task category, or `"general"` when the caller did not name one. A non-string
/// value is a malformed call, not an absent one.
fn declared_category(args: &Value) -> Result<String, VikramError> {
    match args.get("category") {
        None | Some(Value::Null) => Ok("general".to_owned()),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok("general".to_owned());
            }
            Ok(trimmed.chars().take(MAX_CATEGORY_LEN).collect())
        }
        Some(_) => Err(VikramError::ToolInput(
            "argument `category` must be a string".to_owned(),
        )),
    }
}

/// The best-ranked score whose agent is a roster member with enough samples. Scores arrive
/// best-first, so the first member match is the top scorer *among members* — a better agent
/// outside the roster cannot win a delegation it was never eligible for.
fn pick_routed_member(
    scores: &[vikram_evolution::routing::AgentScore],
    members: &[BotId],
) -> Option<BotId> {
    scores
        .iter()
        .filter(|score| score.samples >= AGENT_ROUTE_MIN_SAMPLES)
        .find_map(|score| members.iter().find(|m| m.as_str() == score.agent))
        .cloned()
}

/// The roster member the recorded outcomes argue for `category`, or `None` when no member has
/// enough evidence — `None` keeps the all-members fan-out. Advisory only: this picks who runs,
/// it never refuses a delegation.
fn routed_member(
    inner: &crate::runtime::RuntimeInner,
    members: &[BotId],
    category: &str,
) -> Option<BotId> {
    let experiences = {
        let engine = inner.learning.evolution.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime evolution lock mutex poisoned; recovering");
            e.into_inner()
        });
        engine.experience.list(None, AGENT_ROUTE_SCAN).ok()?
    };
    let scores = vikram_evolution::routing::score_agents(&experiences, category);
    pick_routed_member(&scores, members)
}

pub(crate) struct HiveDelegate;

impl Tool for HiveDelegate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hive.delegate".into(),
            description: "Delegate a task to a hive's members — or to one bot via `agent` — each \
                          in its own session. For independent parallel subtasks or a specialist \
                          persona, not for sequential steps or work needing this conversation; the \
                          task brief must stand alone."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "hive": {"type": "string"},
                    "task": {"type": "string"},
                    "agent": {"type": "string"},
                    "category": {"type": "string", "description": "Declared task category. When `agent` is omitted, roster members with enough recorded outcomes in this category are preferred over the all-members fan-out; the declaration is recorded on the roster's task entry and carried into each child session's experience record. Defaults to \"general\"."}
                },
                "required": ["hive", "task"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let hive = arg_str(args, "hive")?;
        Ok(PermissionRequest::new(
            ActionKind::Delegate,
            "hive.delegate",
            hive,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let hive = arg_str(args, "hive")?;
        let task = arg_str(args, "task")?;
        let agent = args.get("agent").and_then(Value::as_str).map(BotId::new);
        let category = declared_category(args)?;
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "delegation needs a live runtime".into(),
                ok: false,
            });
        };
        let handle = crate::runtime::RuntimeHandle {
            inner: Arc::clone(runtime),
        };
        // The roster's task entry keeps the declaration visible in the roster's own record;
        // the spawn path carries it into the child session, where the recorded experience
        // picks it up as `task_category`.
        let recorded_task = if category == "general" {
            task.clone()
        } else {
            format!("{task} [category: {category}]")
        };
        if let Err(e) = handle.hive_roster_delegate(hive.clone(), recorded_task, agent.clone()) {
            return Ok(ToolOutput {
                content: e.to_string(),
                ok: false,
            });
        }
        // Recording the task on the roster is only half of delegating: each target member gets a
        // real session through `RuntimeHandle::spawn_agent`, the same path a bot invocation uses.
        // With `agent` omitted, recorded outcomes in the declared category pick the top member
        // when one clears the sample bar; otherwise every member still gets the task.
        let mut routed = None;
        let targets = match agent {
            Some(agent) => vec![agent],
            None => {
                let members = handle
                    .hive_roster_get(&hive)
                    .map(|roster| roster.members)
                    .unwrap_or_default();
                match routed_member(runtime, &members, &category) {
                    Some(member) => {
                        routed = Some(member.clone());
                        vec![member]
                    }
                    None => members,
                }
            }
        };
        if targets.is_empty() {
            return Ok(ToolOutput {
                content: format!("recorded task on hive `{hive}`, but it has no members to run it"),
                ok: false,
            });
        }
        let Some(parent) = ctx.session.clone() else {
            return Ok(ToolOutput {
                content: format!(
                    "recorded task on hive `{hive}` but did not run it: no session to delegate from"
                ),
                ok: false,
            });
        };
        let mut lines = vec![format!("delegated task to hive `{hive}`")];
        if let Some(member) = &routed {
            lines.push(format!(
                "- routed to {member}: best recorded `{category}` outcomes among members"
            ));
        }
        let mut started = 0usize;
        let mut skipped = 0usize;
        // `"general"` is the undeclared default, not a label worth stamping on every child.
        let declared = (category != "general").then(|| category.clone());
        for (index, target) in targets.iter().enumerate() {
            if index >= MAX_DELEGATION_TARGETS {
                skipped += 1;
                continue;
            }
            match handle.spawn_agent_with_category(
                target.clone(),
                task.clone(),
                parent.clone(),
                declared.clone(),
            ) {
                Ok(()) => {
                    started += 1;
                    lines.push(format!("- {target}: started"));
                }
                Err(e) => lines.push(format!("- {target}: {e}")),
            }
        }
        if skipped > 0 {
            lines.push(format!(
                "- {skipped} member(s) skipped: delegation fan-out is capped at {MAX_DELEGATION_TARGETS} per call"
            ));
        }
        Ok(ToolOutput {
            content: carried(lines.join("\n"), ctx),
            ok: started > 0,
        })
    }
}

/// Resolve a `bot` argument — id or name — to the stored profile's id, so roster membership always
/// names a bot that exists.
fn resolve_bot_id(arg: &str) -> Result<BotId, String> {
    let store = Store::open(&database_path()).map_err(|e| e.to_string())?;
    let rows = store.list_bots().map_err(|e| e.to_string())?;
    rows.iter()
        .find(|r| r.id.as_str() == arg || r.name == arg)
        .map(|r| r.id.clone())
        .ok_or_else(|| format!("bot not found: {arg} (use `bot.list` for ids and names)"))
}

pub(crate) struct HiveAddMember;

impl Tool for HiveAddMember {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hive.add_member".into(),
            description: "Add a bot to a hive's roster — required before `hive.delegate agent=` \
                          can reach it, since delegation only runs roster members. Take the bot \
                          id or name from `bot.list`/`bot.show`."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "hive": {"type": "string"},
                    "bot": {"type": "string", "description": "bot id or name"}
                },
                "required": ["hive", "bot"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let hive = arg_str(args, "hive")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "hive.add_member",
            hive,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let hive = arg_str(args, "hive")?;
        let bot = arg_str(args, "bot")?;
        let bot_id = match resolve_bot_id(&bot) {
            Ok(id) => id,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e,
                    ok: false,
                });
            }
        };
        let mgr = HiveRosterManager::load();
        match mgr.add_member(&hive, bot_id.clone()) {
            Ok(()) => Ok(ToolOutput {
                content: format!("added bot `{bot_id}` to hive `{hive}`"),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct HiveRemoveMember;

impl Tool for HiveRemoveMember {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hive.remove_member".into(),
            description: "Remove a bot from a hive's roster — it stops receiving that hive's \
                          delegated tasks. The bot profile itself is untouched; `bot.list` still \
                          shows it."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "hive": {"type": "string"},
                    "bot": {"type": "string", "description": "bot id or name"}
                },
                "required": ["hive", "bot"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let hive = arg_str(args, "hive")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "hive.remove_member",
            hive,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let hive = arg_str(args, "hive")?;
        let bot = arg_str(args, "bot")?;
        let bot_id = match resolve_bot_id(&bot) {
            Ok(id) => id,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e,
                    ok: false,
                });
            }
        };
        let mgr = HiveRosterManager::load();
        match mgr.remove_member(&hive, bot_id.clone()) {
            Ok(()) => Ok(ToolOutput {
                content: format!("removed bot `{bot_id}` from hive `{hive}`"),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub(crate) struct HiveDelete;

impl Tool for HiveDelete {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hive.delete".into(),
            description: "Delete a hive.".into(),
            schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let name = arg_str(args, "name")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "hive.delete",
            name,
            SideEffect::Destructive,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let name = arg_str(args, "name")?;
        let mgr = HiveRosterManager::load();
        match mgr.delete(&name) {
            Ok(()) => Ok(ToolOutput {
                content: format!("deleted hive `{name}`"),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

// ---- Bot tools (saved agent profiles in the store) ----

pub(crate) struct BotList;

impl Tool for BotList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bot.list".into(),
            description: "List saved bot profiles — persistent personas with a role, description \
                          and optional soul — before showing or running one."
                .into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "bot.list",
            "bots",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let store =
            Store::open(&database_path()).map_err(|e| VikramError::Storage(e.to_string()))?;
        let rows = store
            .list_bots()
            .map_err(|e| VikramError::Storage(e.to_string()))?;
        if rows.is_empty() {
            return Ok(ToolOutput {
                content: "no bots".into(),
                ok: true,
            });
        }
        let body = rows
            .iter()
            .map(|r| format!("{} ({}) - {}", r.name, r.role, r.description))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

pub(crate) struct BotShow;

impl Tool for BotShow {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bot.show".into(),
            description: "Show one saved bot profile in full — role, description, soul — before \
                          handing it work; a bot is a standing persona that keeps its memory \
                          across sessions, not a one-shot prompt."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let name = arg_str(args, "name")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "bot.show",
            name,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let name = arg_str(args, "name")?;
        let store =
            Store::open(&database_path()).map_err(|e| VikramError::Storage(e.to_string()))?;
        let rows = store
            .list_bots()
            .map_err(|e| VikramError::Storage(e.to_string()))?;
        match rows.into_iter().find(|r| r.name == name) {
            Some(row) => {
                let content = format!(
                    "id: {}\nname: {}\nrole: {}\ndescription: {}\nicon: {}\ncreated_ms: {}",
                    row.id.as_str(),
                    row.name,
                    row.role,
                    row.description,
                    row.icon.as_deref().unwrap_or("(none)"),
                    row.created_ms
                );
                Ok(ToolOutput {
                    content: carried(content, ctx),
                    ok: true,
                })
            }
            None => Ok(ToolOutput {
                content: format!("bot not found: {name}"),
                ok: false,
            }),
        }
    }
}

pub(crate) struct BotRun;

impl Tool for BotRun {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bot.run".into(),
            description: "Run a task as a saved bot persona in its own session — the bot's \
                          soul and role apply every turn and it keeps its own memory. For one \
                          specialist job; several bots at once or a standing group is \
                          `hive.delegate`. The task brief must stand alone."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "bot": {"type": "string", "description": "bot id or name from `bot.list`"},
                    "task": {"type": "string", "description": "the brief the bot session runs"},
                    "category": {"type": "string", "description": "Declared task category. Carried into the spawned session so its recorded experience uses it as `task_category` — the label agent routing scores by — instead of the tool-derived one. Defaults to \"general\" (undeclared)."}
                },
                "required": ["bot", "task"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let bot = arg_str(args, "bot")?;
        Ok(PermissionRequest::new(
            ActionKind::Delegate,
            "bot.run",
            bot,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let bot = arg_str(args, "bot")?;
        let task = arg_str(args, "task")?;
        // The declared category rides the spawn into the child session, where the turn's
        // recorded experience uses it as `task_category` — the label `score_agents` routes by.
        // `"general"` is the undeclared default, so it is passed as `None`.
        let category = declared_category(args)?;
        let bot_id = match resolve_bot_id(&bot) {
            Ok(id) => id,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e,
                    ok: false,
                });
            }
        };
        let Some(runtime) = ctx.runtime.as_ref() else {
            return Ok(ToolOutput {
                content: "running a bot needs a live runtime".into(),
                ok: false,
            });
        };
        let Some(parent) = ctx.session.clone() else {
            return Ok(ToolOutput {
                content: "running a bot needs a session to delegate from".into(),
                ok: false,
            });
        };
        let handle = crate::runtime::RuntimeHandle {
            inner: Arc::clone(runtime),
        };
        let declared = (category != "general").then(|| category.clone());
        match handle.spawn_agent_with_category(bot_id.clone(), task, parent, declared) {
            Ok(()) => {
                let declared = if category == "general" {
                    String::new()
                } else {
                    format!(" (declared category: {category})")
                };
                Ok(ToolOutput {
                    content: format!("started bot `{bot_id}` on the task{declared}"),
                    ok: true,
                })
            }
            Err(e) => Ok(ToolOutput {
                content: e.to_string(),
                ok: false,
            }),
        }
    }
}

pub(crate) struct BotCreate;

impl Tool for BotCreate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bot.create".into(),
            description: "Save a bot profile (name, role, description, optional soul) that \
                          sessions can run as. Create one when a specialist persona will recur \
                          across delegations; a single task needs no profile — `spawn_worker` or \
                          `hive.delegate` covers it."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "role": {"type": "string"},
                    "description": {"type": "string"},
                    "soul": {"type": "string", "description": "Standing instructions the bot follows every turn. Optional."}
                },
                "required": ["name", "role", "description"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let name = arg_str(args, "name")?;
        Ok(PermissionRequest::new(
            ActionKind::Write,
            "bot.create",
            name,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let name = arg_str(args, "name")?;
        let role = arg_str(args, "role")?;
        let description = arg_str(args, "description")?;
        let store =
            Store::open(&database_path()).map_err(|e| VikramError::Storage(e.to_string()))?;
        let row = BotRow {
            id: BotId::generate(),
            name: name.clone(),
            role,
            description,
            icon: None,
            created_ms: crate::types::now_ms(),
            // A bot made by a model may still be handed its own standing instructions; if none were
            // given, it starts with none rather than an invented paragraph.
            soul: args
                .get("soul")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim()
                .to_owned(),
        };
        store
            .save_bot(&row)
            .map_err(|e| VikramError::Storage(e.to_string()))?;
        Ok(ToolOutput {
            content: format!("created bot `{}` (id {})", name, row.id.as_str()),
            ok: true,
        })
    }
}

pub(crate) struct Diagnostics;

impl Tool for Diagnostics {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "diagnostics.collect".into(),
            description:
                "Collect compiler/lint diagnostics by running cargo check or an available linter."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        // `cargo check` compiles the workspace, which runs build scripts and proc macros — that is
        // code execution, not a read. Declaring it Read/None auto-allowed arbitrary build.rs code
        // with no approval and no floor check.
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "diagnostics.collect",
            "cargo check",
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        // Decide command.
        let cargo_toml = ctx.workspace_root.join("Cargo.toml");
        let (program, args) = if cargo_toml.exists() {
            ("cargo", vec!["check".to_string()])
        } else {
            // Fall back: try cargo check anyway? Or python compileall.
            // Attempt a generic lint: if package.json exists, run npm run lint? Keep simple: cargo check.
            ("cargo", vec!["check".to_string()])
        };

        let mut cmd = std::process::Command::new(program);
        cmd.args(&args).current_dir(&ctx.workspace_root);
        // Wrap before stdio is configured: the wrapper rebuilds the command and only carries
        // program, argv and working directory across.
        ctx.sandbox.wrap_command(&mut cmd, &ctx.workspace_root);
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolOutput {
                    content: format!("failed to start diagnostics: {e}"),
                    ok: false,
                });
            }
        };

        let timeout_ms: u64 = 120_000;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Ok(ToolOutput {
                            content: format!("diagnostics timed out after {timeout_ms} ms"),
                            ok: false,
                        });
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    return Ok(ToolOutput {
                        content: format!("failed while waiting: {e}"),
                        ok: false,
                    });
                }
            }
        }

        let output = child
            .wait_with_output()
            .map_err(|e| VikramError::EffectFailed(e.to_string()))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let mut body = stdout.clone();
        if !stderr.trim().is_empty() {
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&stderr);
        }
        if body.trim().is_empty() {
            body = format!("(no output, exit {:?})", output.status.code());
        }

        // Count errors/warnings.
        let mut errors: usize = 0;
        let mut warnings: usize = 0;
        for line in body.lines() {
            let t = line.trim_start();
            if t.starts_with("error") {
                errors += 1;
            } else if t.starts_with("warning") {
                warnings += 1;
            }
        }

        let content = format!("errors: {}, warnings: {}\n{}", errors, warnings, body);
        Ok(ToolOutput {
            content: carried(content, ctx),
            ok: output.status.success(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_evolution::routing::AgentScore;

    fn score(agent: &str, samples: usize, successes: usize, rate: f32, last_ms: u64) -> AgentScore {
        AgentScore {
            agent: agent.to_owned(),
            samples,
            successes,
            rate,
            last_ms,
        }
    }

    #[test]
    fn declared_category_defaults_to_general() {
        assert_eq!(declared_category(&json!({})).unwrap(), "general");
        assert_eq!(
            declared_category(&json!({"category": null})).unwrap(),
            "general"
        );
        assert_eq!(
            declared_category(&json!({"category": "  "})).unwrap(),
            "general"
        );
        assert_eq!(
            declared_category(&json!({"category": " coding "})).unwrap(),
            "coding"
        );
        assert!(declared_category(&json!({"category": 7})).is_err());
    }

    #[test]
    fn declared_category_is_bounded() {
        let long = "x".repeat(MAX_CATEGORY_LEN + 20);
        let category = declared_category(&json!({"category": long})).unwrap();
        assert_eq!(category.chars().count(), MAX_CATEGORY_LEN);
    }

    #[test]
    fn routing_picks_the_top_scoring_member_with_enough_samples() {
        let members = vec![
            BotId::new("bot-a"),
            BotId::new("bot-b"),
            BotId::new("bot-c"),
        ];
        // Best overall is not a member; the best member with the sample bar wins.
        let scores = vec![
            score("bot-outsider", 9, 9, 1.0, 100),
            score("bot-b", AGENT_ROUTE_MIN_SAMPLES, 5, 0.9, 90),
            score("bot-a", 3, 3, 1.0, 80),
        ];
        assert_eq!(
            pick_routed_member(&scores, &members),
            Some(BotId::new("bot-b"))
        );
    }

    #[test]
    fn routing_falls_back_when_no_member_clears_the_sample_bar() {
        let members = vec![BotId::new("bot-a"), BotId::new("bot-b")];
        let scores = vec![
            score("bot-a", AGENT_ROUTE_MIN_SAMPLES - 1, 4, 1.0, 100),
            score("bot-b", 2, 2, 1.0, 90),
        ];
        assert_eq!(pick_routed_member(&scores, &members), None);
        assert_eq!(pick_routed_member(&[], &members), None);
    }
}
