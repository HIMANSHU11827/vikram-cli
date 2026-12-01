//! `vikram approvals`: mine the journal for approvals worth keeping, and dry-run the real policy
//! evaluator against a candidate action. Nothing here writes a rule — `suggest` prints lines the
//! operator applies with `vikram allow add`, and `test` only reads.

use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::Subcommand;
use vikram_contracts::{
    ActionKind, Decision, JournalSink, PermissionMode, PermissionRequest, RecordKind, SideEffect,
    Trust, amendment_for,
};
use vikram_runtime::config::Config;
use vikram_runtime::runtime::builtin_policy;
use vikram_runtime::{RuleBook, ToolRegistry};
use vikram_store::Store;

/// Records read per session when mining. A session journal is append-only and pruned by
/// retention, so this is a ceiling, not a page size.
const RECORD_LIMIT: usize = 20_000;

#[derive(Debug, Subcommand)]
pub enum ApprovalsAction {
    /// Scan journaled approvals and print `vikram allow add` lines for the shapes a human kept
    /// approving. Suggestions only — nothing is written to the allow-list.
    Suggest {
        /// Minimum times an approval must repeat before it is suggested.
        #[arg(long, default_value_t = 2)]
        min: usize,
        /// How many sessions to scan, most recently active first.
        #[arg(long, default_value_t = 25)]
        sessions: usize,
    },
    /// Dry-run one candidate action through the same evaluator and posture the runtime uses, and
    /// print the decision plus the tier that produced it.
    Test {
        /// Action kind: read, write, execute, network, delegate, spend, admin.
        action: String,
        /// Tool verb, e.g. `shell.run` or `fs.write`.
        verb: String,
        /// Resource: an absolute path, a URL host, or the whole command line.
        resource: String,
        /// Side effect: none, local, external, or destructive. Defaults suit the action kind.
        #[arg(long)]
        effect: Option<String>,
    },
}

pub fn run(action: ApprovalsAction, config: &Config) -> Result<(), String> {
    match action {
        ApprovalsAction::Suggest { min, sessions } => suggest(config, min, sessions),
        ApprovalsAction::Test {
            action,
            verb,
            resource,
            effect,
        } => test(config, &action, &verb, &resource, effect.as_deref()),
    }
}

fn open_store() -> Result<Store, String> {
    let db = vikram_runtime::config::database_path();
    if !db.exists() {
        return Err(format!(
            "no database at {} — the runtime has not recorded anything yet",
            db.display()
        ));
    }
    Store::open(&db).map_err(|e| e.to_string())
}

fn workspace_root(config: &Config) -> PathBuf {
    let root = config.workspace_root();
    std::fs::canonicalize(&root).unwrap_or(root)
}

fn rule_book(config: &Config) -> RuleBook {
    let mut book = RuleBook::open();
    book.set_workspace_root(Some(workspace_root(config)));
    book
}

/// The approvals a human said yes to, paired back to the tool call that produced them. The
/// approval record carries the verb and resource the gate saw; the `ActionKind` and side effect
/// come from the tool's own `permission` — the same declaration the turn loop evaluated — so a
/// suggestion is built from what actually ran, not a guess at the verb's meaning.
fn approved_requests(
    store: &Store,
    sessions: usize,
) -> Result<(Vec<PermissionRequest>, usize), String> {
    let registry = ToolRegistry::with_builtins();
    let journal = store.journal();
    let rows = store
        .list_all_sessions_page(Some(sessions.max(1)), 0)
        .map_err(|e| e.to_string())?;
    let mut requests = Vec::new();
    let mut scanned = 0usize;
    for row in &rows {
        let records = journal
            .read_after(&row.id, 0, RECORD_LIMIT)
            .map_err(|e| e.to_string())?;
        scanned += 1;
        // ToolCall records are journaled after the approval they answer, so pair each approval
        // with the first later call whose declared verb matches.
        let calls: Vec<_> = records
            .iter()
            .filter(|r| r.kind == RecordKind::ToolCall)
            .collect();
        for record in records.iter().filter(|r| r.kind == RecordKind::Approval) {
            let answered = record.payload.get("answered").and_then(|v| v.as_str());
            if answered != Some("allow") {
                continue;
            }
            let verb = record
                .payload
                .get("verb")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let resource = record
                .payload
                .get("resource")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            if verb.is_empty() || resource.is_empty() {
                continue;
            }
            for call in calls.iter().filter(|c| c.seq > record.seq) {
                let Some(name) = call.payload.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(tool) = registry.get(name) else {
                    continue;
                };
                let arguments = call
                    .payload
                    .get("arguments")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let Ok(declared) = tool.permission(&arguments) else {
                    continue;
                };
                if declared.verb != verb {
                    continue;
                }
                // The journaled resource is the resolved one; keep it — it is what the gate saw.
                requests.push(PermissionRequest::new(
                    declared.action,
                    verb,
                    resource,
                    declared.side_effect,
                    Trust::Model,
                ));
                break;
            }
        }
    }
    Ok((requests, scanned))
}

fn suggest(config: &Config, min: usize, sessions: usize) -> Result<(), String> {
    let store = open_store()?;
    let root = workspace_root(config);
    let (requests, scanned) = approved_requests(&store, sessions)?;
    if requests.is_empty() {
        println!(
            "no approved actions found in the last {scanned} session(s); approvals are journaled \
             when a prompt is answered `allow`"
        );
        return Ok(());
    }

    let book = rule_book(config);
    let policy = builtin_policy(config, &root, config.mode, book.snapshot());
    let min = min.max(1);

    // Group by the amendment the runtime itself would have proposed, so `cargo test` and
    // `cargo build` land on the same `cargo *` suggestion.
    let mut counts: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut already = 0usize;
    for request in &requests {
        let amendment = amendment_for(request);
        // `parse_amendment` is the only grammar `vikram allow add` accepts; a suggestion that
        // cannot parse (the destructive-command edge) could never be saved, so do not print it.
        let Some(rule) = vikram_policy::parse_amendment(&amendment) else {
            continue;
        };
        let (decision, tier) = policy.evaluate_tiered(request);
        if book.rules().contains(&rule) || decision.is_allowed() {
            already += 1;
            continue;
        }
        // A rule can never widen the mandatory floor, so a vetoed shape is not worth suggesting.
        if tier == "mandatory floor" {
            continue;
        }
        let entry = counts
            .entry(amendment)
            .or_insert((0, request.resource.clone()));
        entry.0 += 1;
    }
    let suggestions: Vec<_> = counts
        .into_iter()
        .filter(|(_, (count, _))| *count >= min)
        .collect();
    if suggestions.is_empty() {
        println!(
            "{} approval(s) across {scanned} session(s); none repeated {min}+ time(s) with a \
             shape worth saving ({already} already covered by a rule or the evaluator)",
            requests.len()
        );
        return Ok(());
    }
    println!(
        "{} approval(s) across {scanned} session(s); {already} already covered. Apply a line \
         with `vikram allow add \"<line>\"`:",
        requests.len()
    );
    for (amendment, (count, example)) in suggestions {
        println!("{count}×  {amendment}   # e.g. {example}");
    }
    Ok(())
}

fn parse_action(name: &str) -> Result<ActionKind, String> {
    match name.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "read" => Ok(ActionKind::Read),
        "write" => Ok(ActionKind::Write),
        "execute" | "exec" => Ok(ActionKind::Execute),
        "network" | "net" => Ok(ActionKind::Network),
        "delegate" => Ok(ActionKind::Delegate),
        "spend" => Ok(ActionKind::Spend),
        "admin" => Ok(ActionKind::Admin),
        other => Err(format!(
            "unknown action `{other}` — expected read, write, execute, network, delegate, spend, or admin"
        )),
    }
}

fn parse_effect(name: &str) -> Result<SideEffect, String> {
    match name.to_ascii_lowercase().replace('_', "").as_str() {
        "none" => Ok(SideEffect::None),
        "local" | "localmutation" => Ok(SideEffect::LocalMutation),
        "external" | "externalchange" => Ok(SideEffect::ExternalChange),
        "destructive" => Ok(SideEffect::Destructive),
        other => Err(format!(
            "unknown side effect `{other}` — expected none, local, external, or destructive"
        )),
    }
}

fn default_effect(action: ActionKind) -> SideEffect {
    match action {
        ActionKind::Read => SideEffect::None,
        ActionKind::Write => SideEffect::LocalMutation,
        _ => SideEffect::ExternalChange,
    }
}

fn decision_line(decision: &Decision) -> String {
    match decision {
        Decision::Allow => "allow".to_owned(),
        Decision::Deny { reason } => format!("deny — {reason}"),
        Decision::RequireApproval { reason, .. } => format!("ask — {reason}"),
    }
}

fn test(
    config: &Config,
    action: &str,
    verb: &str,
    resource: &str,
    effect: Option<&str>,
) -> Result<(), String> {
    let action = parse_action(action)?;
    let side_effect = match effect {
        Some(name) => parse_effect(name)?,
        None => default_effect(action),
    };
    let request = PermissionRequest::new(action, verb, resource, side_effect, Trust::Model);

    let root = workspace_root(config);
    let book = rule_book(config);
    if let Some(problem) = book.error() {
        eprintln!("vikram: warning: {problem}");
    }
    let policy = builtin_policy(config, &root, config.mode, book.snapshot());

    // The same two steps `judge_scoped` takes: the evaluator answers what the rules say, then the
    // posture in force decides what to do with a prompt. Depth 0 and an unrestricted scope — a
    // dry run has no session envelope to violate.
    let (raw, tier) = policy.evaluate_tiered(&request);
    let root_text = root.to_string_lossy().into_owned();
    let listed = policy.has_allow(&request);
    let decided = config.mode.resolve(
        raw.clone(),
        &request,
        vikram_contracts::Posture {
            workspace_root: Some(&root_text),
            listed,
        },
    );
    let auto = PermissionMode::auto_resolved(&raw, &decided);

    println!(
        "request   {} {} \"{resource}\" ({}, trust={:?})",
        action,
        verb,
        effect_name(side_effect),
        request.originating_trust
    );
    println!("policy    {} — decided by {tier}", decision_line(&raw));
    if raw != decided {
        println!(
            "mode      {} resolves it to {}{}",
            config.mode,
            decision_line(&decided),
            if auto {
                " (auto-approved, no prompt)"
            } else {
                ""
            }
        );
    } else {
        println!("mode      {} leaves it unchanged", config.mode);
    }
    println!(
        "listed    {}",
        if listed {
            "yes — an operator rule covers it"
        } else {
            "no"
        }
    );
    println!("amendment {}", amendment_for(&request));
    Ok(())
}

fn effect_name(effect: SideEffect) -> &'static str {
    match effect {
        SideEffect::None => "no side effect",
        SideEffect::LocalMutation => "local mutation",
        SideEffect::ExternalChange => "external change",
        SideEffect::Destructive => "destructive",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_contracts::Trust;

    fn request(action: ActionKind, verb: &str, resource: &str) -> PermissionRequest {
        PermissionRequest::new(
            action,
            verb,
            resource,
            SideEffect::LocalMutation,
            Trust::Model,
        )
    }

    #[test]
    fn action_and_effect_names_parse() {
        assert_eq!(parse_action("Execute").unwrap(), ActionKind::Execute);
        assert_eq!(parse_action("network").unwrap(), ActionKind::Network);
        assert!(parse_action("everything").is_err());
        assert_eq!(
            parse_effect("external_change").unwrap(),
            SideEffect::ExternalChange
        );
        assert_eq!(
            parse_effect("destructive").unwrap(),
            SideEffect::Destructive
        );
        assert!(parse_effect("catastrophic").is_err());
    }

    #[test]
    fn tiered_evaluation_names_the_deciding_tier() {
        let policy = vikram_policy::Policy::with_defaults(
            vec![vikram_policy::Rule::allow(
                ActionKind::Execute,
                vikram_policy::ResourcePattern::Any,
            )],
            vec![vikram_policy::Rule::ask(
                ActionKind::Network,
                vikram_policy::ResourcePattern::Any,
                "net",
            )],
            vikram_policy::MandatoryFloor::default(),
        );
        let (decision, tier) =
            policy.evaluate_tiered(&request(ActionKind::Execute, "shell.run", "cargo test"));
        assert!(decision.is_allowed());
        assert_eq!(tier, "operator rule");

        let (_, tier) = policy.evaluate_tiered(&request(
            ActionKind::Network,
            "web.fetch",
            "https://example.com",
        ));
        assert_eq!(tier, "built-in default");

        let (_, tier) =
            policy.evaluate_tiered(&request(ActionKind::Read, "doc.read", "/tmp/notes.md"));
        assert_eq!(tier, "no rule");
    }

    #[test]
    fn grouping_key_is_the_amendment_not_the_resource() {
        let a = request(ActionKind::Execute, "shell.run", "cargo test");
        let b = request(ActionKind::Execute, "shell.run", "cargo build");
        assert_eq!(amendment_for(&a), amendment_for(&b));
        assert_eq!(
            amendment_for(&a),
            "allow execute shell.run resource=cargo *"
        );
    }
}
