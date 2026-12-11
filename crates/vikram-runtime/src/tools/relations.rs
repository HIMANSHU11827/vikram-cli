use serde_json::{Value, json};
use vikram_contracts::{
    ActionKind, PermissionRequest, ProfileId, SideEffect, Trust, UserId, VikramError,
};
use vikram_store::{RelationRow, Store};

use crate::config::database_path;

use crate::tools::*;

fn open_store() -> Result<Store, VikramError> {
    Store::open(&database_path()).map_err(|e| VikramError::Storage(e.to_string()))
}

/// The (user, profile) every relation call is confined to. There is deliberately no `user` or
/// `profile` argument: a call can only ever name the active identity, so a session cannot reach
/// another user's table by asking for it. Missing identity denies the call outright.
fn scope(store: &Store) -> Result<(UserId, ProfileId), VikramError> {
    let identity = store
        .get_active_identity()
        .map_err(|e| VikramError::Storage(e.to_string()))?;
    match (identity.user, identity.profile) {
        (Some(user), Some(profile)) => Ok((user, profile)),
        _ => Err(VikramError::PolicyDenied {
            reason: "relations need an active user and profile".into(),
        }),
    }
}

fn render(row: &RelationRow) -> String {
    let mut line = format!("{} ({}) — closeness {}", row.name, row.kind, row.closeness);
    if !row.aliases.is_empty() {
        line.push_str(&format!(", aka {}", row.aliases.join(", ")));
    }
    if !row.notes.is_empty() {
        line.push_str(&format!(", notes: {}", row.notes));
    }
    line
}

fn aliases_arg(args: &Value) -> Option<Vec<String>> {
    args.get("aliases").and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

fn closeness_arg(args: &Value) -> Option<i32> {
    args.get("closeness")
        .and_then(Value::as_i64)
        .map(|v| v.clamp(-100, 100) as i32)
}

fn notes_arg(args: &Value) -> Option<String> {
    args.get("notes")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
}

/// Facts are prompt context, so they stay one line and bounded — a paragraph belongs in memory.
fn fact_args(args: &Value) -> Result<(String, String, String), VikramError> {
    let key = arg_str(args, "key")?;
    let value = arg_str(args, "value")?;
    if key.len() > 64 || value.len() > 500 {
        return Err(VikramError::ToolInput(
            "relation fact key is capped at 64 chars and value at 500".into(),
        ));
    }
    let source = args
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("told")
        .to_owned();
    Ok((key, value, source))
}

/// Facts are written once and nothing ever lowers their stored confidence; on read, age does.
/// Each 30 days without a rewrite halves the effective confidence — the same staleness idea
/// `dialectic::effective_confidence` applies to insights, on wall-clock instead of turn count.
/// Stale facts stay visible but discounted until rewritten or removed with `delete_fact`.
fn effective_fact_confidence(fact: &vikram_store::RelationFactRow, now_ms: u64) -> f64 {
    const HALF_LIFE_MS: u64 = 30 * 24 * 60 * 60 * 1000;
    let halvings = now_ms.saturating_sub(fact.updated_ms) / HALF_LIFE_MS;
    fact.confidence * 0.5f64.powi(halvings.min(20) as i32)
}

fn render_facts(facts: &[vikram_store::RelationFactRow], now_ms: u64) -> String {
    facts
        .iter()
        .map(|fact| {
            let inferred = if fact.source == "inferred" {
                " (inferred)"
            } else {
                ""
            };
            let effective = effective_fact_confidence(fact, now_ms);
            let stale = if effective < fact.confidence {
                format!(" (confidence {effective:.2})")
            } else {
                String::new()
            };
            format!("  - {}: {}{}{}", fact.key, fact.value, inferred, stale)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) struct Relation;

impl Tool for Relation {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "relation".into(),
            description: "Record and recall durable facts about the people, projects, places and \
                          pets the user has a standing relationship with — `save` a relation when \
                          someone or something will recur, `fact` for one-line truths about them; \
                          transient conversation detail belongs in memory, not here. Actions: list \
                          (all known relations), get (one by kind+name or alias, with its facts), \
                          save (create or refresh; optional aliases, closeness -100..100, notes), \
                          fact (record a key/value about a relation; source observed|told|inferred), \
                          facts (list a relation's facts), delete_fact (remove one fact by key), \
                          touch (mark a relation as just seen), delete (by kind+name or alias)."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "get", "save", "fact", "facts", "delete_fact", "touch", "delete"], "description": "default list"},
                    "kind": {"type": "string", "description": "person, project, place, org, pet, or any short label (get/save/fact/facts/delete_fact/touch/delete)"},
                    "name": {"type": "string", "description": "canonical name or alias; matched case-insensitively (get/save/fact/facts/delete_fact/touch/delete)"},
                    "aliases": {"type": "array", "items": {"type": "string"}, "description": "other names this relation answers to (save)"},
                    "closeness": {"type": "integer", "description": "-100 (adversarial) to 100 (immediate family); clamped (save)"},
                    "notes": {"type": "string", "description": "standing note about this relation (save)"},
                    "key": {"type": "string", "description": "fact name, e.g. `allergic_to`, `new_job` (fact/delete_fact)"},
                    "value": {"type": "string", "description": "what is true, one line (fact)"},
                    "source": {"type": "string", "enum": ["observed", "told", "inferred"], "description": "how the fact is known; default told (fact)"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
        let (kind, side_effect) = match action {
            "save" | "fact" | "touch" => (ActionKind::Write, SideEffect::LocalMutation),
            "delete" | "delete_fact" => (ActionKind::Write, SideEffect::Destructive),
            _ => (ActionKind::Read, SideEffect::None),
        };
        let target = match (
            args.get("kind").and_then(Value::as_str),
            args.get("name").and_then(Value::as_str),
        ) {
            (Some(kind), Some(name)) => format!("relation:{kind}:{name}"),
            _ => "relations".to_owned(),
        };
        Ok(PermissionRequest::new(
            kind,
            "relation",
            target,
            side_effect,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let store = open_store()?;
        run_with_store(&store, args, ctx)
    }
}

fn run_with_store(
    store: &Store,
    args: &Value,
    ctx: &ToolContext,
) -> Result<ToolOutput, VikramError> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
    let (user, profile) = scope(store)?;
    let now = crate::types::now_ms();

    match action {
        "list" => {
            let rows = store
                .list_relations(&user, &profile)
                .map_err(|e| VikramError::Storage(e.to_string()))?;
            if rows.is_empty() {
                return Ok(ToolOutput {
                    content: "no known relations".into(),
                    ok: true,
                });
            }
            let body = rows.iter().map(render).collect::<Vec<_>>().join("\n");
            Ok(ToolOutput {
                content: carried(body, ctx),
                ok: true,
            })
        }
        "get" => {
            let kind = arg_str(args, "kind")?;
            let name = arg_str(args, "name")?;
            let row = store
                .get_relation(&user, &profile, &kind, &name)
                .map_err(|e| VikramError::Storage(e.to_string()))?;
            match row {
                Some(row) => {
                    let facts = store
                        .relation_facts(&row.id)
                        .map_err(|e| VikramError::Storage(e.to_string()))?;
                    let mut content = format!(
                        "{}\nid: {}\nlast seen: {}",
                        render(&row),
                        row.id.as_str(),
                        row.last_seen_ms
                            .map(|ts| ts.to_string())
                            .unwrap_or_else(|| "never".into())
                    );
                    if !facts.is_empty() {
                        content.push_str("\nfacts:\n");
                        content.push_str(&render_facts(&facts, now));
                    }
                    Ok(ToolOutput { content, ok: true })
                }
                None => Ok(ToolOutput {
                    content: format!("no relation `{kind}/{name}`"),
                    ok: false,
                }),
            }
        }
        "save" => {
            let kind = arg_str(args, "kind")?;
            let name = arg_str(args, "name")?;
            let row = store
                .upsert_relation(&user, &profile, &kind, &name, now)
                .map_err(|e| VikramError::Storage(e.to_string()))?;
            if let Some(aliases) = aliases_arg(args) {
                store
                    .set_relation_aliases(&row.id, &aliases, now)
                    .map_err(|e| VikramError::Storage(e.to_string()))?;
            }
            if let Some(closeness) = closeness_arg(args) {
                store
                    .set_relation_closeness(&row.id, closeness, now)
                    .map_err(|e| VikramError::Storage(e.to_string()))?;
            }
            if let Some(notes) = notes_arg(args) {
                store
                    .set_relation_notes(&row.id, &notes, now)
                    .map_err(|e| VikramError::Storage(e.to_string()))?;
            }
            let row = store
                .get_relation(&user, &profile, &kind, &name)
                .map_err(|e| VikramError::Storage(e.to_string()))?
                .unwrap_or(row);
            Ok(ToolOutput {
                content: format!("saved relation `{}`", render(&row)),
                ok: true,
            })
        }
        "fact" | "facts" | "delete_fact" | "touch" => {
            let kind = arg_str(args, "kind")?;
            let name = arg_str(args, "name")?;
            let row = store
                .get_relation(&user, &profile, &kind, &name)
                .map_err(|e| VikramError::Storage(e.to_string()))?;
            let Some(row) = row else {
                return Ok(ToolOutput {
                    content: format!("no relation `{kind}/{name}` — save it first"),
                    ok: false,
                });
            };
            match action {
                "fact" => {
                    let (key, value, source) = fact_args(args)?;
                    store
                        .set_relation_fact(&row.id, &key, &value, 1.0, &source, now)
                        .map_err(|e| VikramError::Storage(e.to_string()))?;
                    Ok(ToolOutput {
                        content: format!("recorded {key} on `{}`", render(&row)),
                        ok: true,
                    })
                }
                "facts" => {
                    let facts = store
                        .relation_facts(&row.id)
                        .map_err(|e| VikramError::Storage(e.to_string()))?;
                    if facts.is_empty() {
                        return Ok(ToolOutput {
                            content: format!("no facts recorded for `{}`", render(&row)),
                            ok: true,
                        });
                    }
                    Ok(ToolOutput {
                        content: format!("{}\nfacts:\n{}", render(&row), render_facts(&facts, now)),
                        ok: true,
                    })
                }
                "delete_fact" => {
                    let key = arg_str(args, "key")?;
                    let deleted = store
                        .delete_relation_fact(&row.id, &key)
                        .map_err(|e| VikramError::Storage(e.to_string()))?;
                    if deleted {
                        Ok(ToolOutput {
                            content: format!("deleted fact `{key}` from `{}`", render(&row)),
                            ok: true,
                        })
                    } else {
                        Ok(ToolOutput {
                            content: format!("no fact `{key}` on `{}`", render(&row)),
                            ok: false,
                        })
                    }
                }
                _ => {
                    store
                        .touch_relation(&row.id, now)
                        .map_err(|e| VikramError::Storage(e.to_string()))?;
                    Ok(ToolOutput {
                        content: format!("marked `{}` as seen now", render(&row)),
                        ok: true,
                    })
                }
            }
        }
        "delete" => {
            let kind = arg_str(args, "kind")?;
            let name = arg_str(args, "name")?;
            let row = store
                .get_relation(&user, &profile, &kind, &name)
                .map_err(|e| VikramError::Storage(e.to_string()))?;
            match row {
                Some(row) => {
                    store
                        .delete_relation(&row.id)
                        .map_err(|e| VikramError::Storage(e.to_string()))?;
                    Ok(ToolOutput {
                        content: format!("deleted relation `{}`", render(&row)),
                        ok: true,
                    })
                }
                None => Ok(ToolOutput {
                    content: format!("no relation `{kind}/{name}`"),
                    ok: false,
                }),
            }
        }
        other => Err(VikramError::ProviderRejected(format!(
            "unknown relation action `{other}`"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_contracts::RelationId;

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;

    fn fact(key: &str, updated_ms: u64, confidence: f64) -> vikram_store::RelationFactRow {
        vikram_store::RelationFactRow {
            relation: RelationId::new("rel-1"),
            key: key.into(),
            value: "started at Acme".into(),
            confidence,
            source: "told".into(),
            created_ms: updated_ms,
            updated_ms,
        }
    }

    #[test]
    fn a_fresh_fact_keeps_its_confidence() {
        let now = 1_000_000 * DAY_MS;
        assert_eq!(effective_fact_confidence(&fact("k", now, 1.0), now), 1.0);
        // Under one half-life there is no decay at all.
        assert_eq!(
            effective_fact_confidence(&fact("k", now - 29 * DAY_MS, 1.0), now),
            1.0
        );
    }

    #[test]
    fn each_half_life_without_a_rewrite_halves_confidence() {
        let now = 10 * 365 * DAY_MS;
        assert_eq!(
            effective_fact_confidence(&fact("k", now - 30 * DAY_MS, 1.0), now),
            0.5
        );
        assert_eq!(
            effective_fact_confidence(&fact("k", now - 60 * DAY_MS, 0.8), now),
            0.2
        );
    }

    #[test]
    fn render_marks_only_the_facts_that_have_decayed() {
        let now = 10 * 365 * DAY_MS;
        let fresh = fact("fresh", now, 1.0);
        let stale = fact("stale", now - 120 * DAY_MS, 1.0);
        let rendered = render_facts(&[fresh, stale], now);
        assert!(
            rendered.contains("  - fresh: started at Acme\n"),
            "a fact inside its first half-life carries no marker: {rendered}"
        );
        // 120 days is four half-lives: 1.0 * 0.5^4 = 0.0625, printed as 0.06.
        assert!(rendered.contains("(confidence 0.06)"), "{rendered}");
    }

    fn seeded_store() -> Store {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("Himanshu", 1).unwrap();
        let profile = store.create_profile(&user.id, "default", 1).unwrap();
        store
            .set_active_identity(&vikram_store::ActiveIdentity {
                user: Some(user.id),
                profile: Some(profile.id),
                main_agent: None,
            })
            .unwrap();
        store
    }

    #[test]
    fn save_wires_notes_and_get_resolves_alias() {
        let store = seeded_store();
        let ctx = ToolContext::new(
            std::path::PathBuf::from("."),
            &crate::config::SandboxSettings::default(),
        );

        let saved = run_with_store(
            &store,
            &json!({
                "action": "save",
                "kind": "person",
                "name": "Sunita",
                "aliases": ["mom"],
                "closeness": 95,
                "notes": "Calls on Sunday evenings"
            }),
            &ctx,
        )
        .unwrap();
        assert!(saved.ok);
        assert!(saved.content.contains("notes: Calls on Sunday evenings"));

        let got = run_with_store(
            &store,
            &json!({
                "action": "get",
                "kind": "person",
                "name": "MOM"
            }),
            &ctx,
        )
        .unwrap();
        assert!(got.ok);
        assert!(got.content.contains("Sunita (person)"));
        assert!(got.content.contains("notes: Calls on Sunday evenings"));
    }

    #[test]
    fn delete_fact_removes_fact_via_alias_and_requires_destructive_permission() {
        let store = seeded_store();
        let ctx = ToolContext::new(
            std::path::PathBuf::from("."),
            &crate::config::SandboxSettings::default(),
        );

        let perm = Relation
            .permission(&json!({
                "action": "delete_fact",
                "kind": "person",
                "name": "mom",
                "key": "tea"
            }))
            .unwrap();
        assert_eq!(perm.action, ActionKind::Write);
        assert_eq!(perm.side_effect, SideEffect::Destructive);

        run_with_store(
            &store,
            &json!({
                "action": "save",
                "kind": "person",
                "name": "Sunita",
                "aliases": ["mom"]
            }),
            &ctx,
        )
        .unwrap();
        run_with_store(
            &store,
            &json!({
                "action": "fact",
                "kind": "person",
                "name": "mom",
                "key": "tea",
                "value": "masala chai"
            }),
            &ctx,
        )
        .unwrap();

        let deleted = run_with_store(
            &store,
            &json!({
                "action": "delete_fact",
                "kind": "person",
                "name": "mom",
                "key": "tea"
            }),
            &ctx,
        )
        .unwrap();
        assert!(deleted.ok, "{}", deleted.content);

        let missing = run_with_store(
            &store,
            &json!({
                "action": "delete_fact",
                "kind": "person",
                "name": "mom",
                "key": "tea"
            }),
            &ctx,
        )
        .unwrap();
        assert!(!missing.ok);

        let facts = run_with_store(
            &store,
            &json!({
                "action": "facts",
                "kind": "person",
                "name": "Sunita"
            }),
            &ctx,
        )
        .unwrap();
        assert!(
            facts.content.contains("no facts recorded"),
            "{}",
            facts.content
        );
    }
}
