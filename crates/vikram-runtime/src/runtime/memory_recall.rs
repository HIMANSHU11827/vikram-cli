//! Per-turn memory recall on [`RuntimeInner`]: the budgeted durable-memory
//! block for a turn, its two recall-only helpers, and query term hygiene.

use std::sync::Arc;

use crate::session::SessionRuntime;

impl super::RuntimeInner {
    /// Relevant long-term memory for this turn, inside the configured budget, or nothing at all.
    ///
    /// Terms come from the most recent instruction rather than the whole transcript, because the
    /// thing worth remembering is what the agent is being asked about now. Also returns the
    /// `scope:key` labels of the entries actually injected, so the learning pipeline can
    /// attribute a turn's outcome to the memories the model saw; entries trimmed by the
    /// budget are not listed.
    pub fn retrieved_memory_detailed(
        &self,
        session: &Arc<SessionRuntime>,
    ) -> Option<(String, Vec<String>)> {
        if !self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .memory_retrieval
        {
            return None;
        }
        let estimator = session.estimator();
        let budget_tokens = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .context
            .memory_budget_tokens;
        let mut block = String::new();
        let mut injected: Vec<String> = Vec::new();
        let mut spent = 0u64;
        let transcript = session.messages();
        let query = transcript
            .iter()
            .rev()
            .find(|m| m.role == vikram_contracts::Role::User)
            .map(|m| m.text_body())
            .unwrap_or_default();
        if !query.trim().is_empty() {
            let terms = Self::retrieval_terms(&query);
            // A conversation may draw on shared `global` notes and its own; nothing else in the
            // shared table. Entity/user-scoped recall waits until the host assigns those scopes.
            // A bot session also recalls its own bot shelf (`bot:<id>`, where the memory tools
            // save a bot's notes): without it those saves were write-only. Only this session's
            // bot is named — never another bot's scope.
            let mut scopes = vec!["global".to_owned(), session.id.as_str().to_owned()];
            if let Some(bot) = session.bot() {
                scopes.push(format!("bot:{bot}"));
            }
            // Hybrid recall: BM25 (FTS5) + token overlap + recency/importance, MMR-reranked.
            // No local query embedding is available to the runtime (no cloud API is used), so
            // the cosine signal is skipped unless a future embedder supplies one.
            let opts = crate::HybridOptions::default();
            if let Ok(scored) = self.memory.hybrid_recall(&terms, &scopes, 8, &opts) {
                let mut entries: Vec<(String, String, String)> = scored
                    .into_iter()
                    .map(|s| (s.scope, s.key, s.value))
                    .collect();
                // Also pull free-form notes from MEMORY.md / USER.md (Hermes-style).
                let home = crate::config::vikram_home();
                let mf = crate::memory_files::memory_file(&home);
                let uf = crate::memory_files::user_file(&home);
                // Entries already carried by the frozen snapshot are not repeated: the block is
                // in every prompt, so a keyword match on it would only spend budget twice.
                let snapshot = self.memory_snapshot().unwrap_or_default();
                for (scope, e) in [("memory", mf), ("user", uf)] {
                    for entry in e.load() {
                        let lower = entry.to_lowercase();
                        if terms.iter().any(|t| lower.contains(&t.to_lowercase()))
                            && !snapshot.contains(entry.trim())
                        {
                            entries.push((scope.to_owned(), scope.to_owned(), entry));
                        }
                    }
                }
                // Reflection auto-apply writes correction-derived facts to the evolution
                // engine's layered memory under `agent:<id>` — a second store nothing else
                // reads. Same budget and same section; a value already injected above is
                // not repeated (auto-apply can land the same correction in both stores).
                let agent_id = session
                    .bot()
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "main".to_owned());
                let engine = self.learning.evolution.lock().unwrap_or_else(|e| {
                    eprintln!("vikram: runtime evolution lock mutex poisoned; recovering");
                    e.into_inner()
                });
                // An empty query recalls the scope's most recent live entries: correction
                // memories are few and agent-scoped, so recency is the relevance signal.
                if let Ok(hits) = engine
                    .memory
                    .recall(Some(&format!("agent:{agent_id}")), "", 4)
                {
                    let mut known: std::collections::HashSet<String> = entries
                        .iter()
                        .map(|(_, _, value)| value.trim().to_owned())
                        .collect();
                    for hit in hits {
                        let value = hit.value.trim();
                        if value.is_empty() || !known.insert(value.to_owned()) {
                            continue;
                        }
                        entries.push(("evolution".to_owned(), hit.key.clone(), hit.value.clone()));
                    }
                }
                drop(engine);
                if !entries.is_empty() {
                    let mut memory_block = String::from(
                        "Relevant memory (durable notes from earlier sessions; may be stale, verify before relying on it):\n",
                    );
                    let mut memory_spent = estimator.estimate_text(&memory_block);
                    let mut used = 0usize;
                    for (scope, key, value) in entries {
                        let line = format!("- [{scope}] {key}: {value}\n");
                        let cost = estimator.estimate_text(&line);
                        if memory_spent + cost > budget_tokens {
                            break;
                        }
                        memory_spent += cost;
                        used += 1;
                        // File-shelf entries carry the shelf name as both scope and key.
                        let label = if key == scope {
                            format!("recall:{scope}:file")
                        } else {
                            format!("recall:{scope}:{key}")
                        };
                        injected.push(label);
                        memory_block.push_str(&line);
                    }
                    if used > 0 {
                        block.push_str(&memory_block);
                        spent = memory_spent;
                    }
                }
            }
            // An external memory provider's prefetch is the recall half of the extension
            // point: `queue_prefetch_all` warmed it at turn start and this is where its answer
            // lands, labelled apart from the builtin recall above so the model (and the
            // experience records behind `injected`) can tell the two stores apart.
            let provider_recall = self
                .memory_providers()
                .prefetch_external(&query, session.id.as_str());
            if !provider_recall.trim().is_empty() {
                let section = format!(
                    "External memory provider recall (a registered memory provider's own retrieval; may be stale, verify before relying on it):\n{provider_recall}\n"
                );
                let cost = estimator.estimate_text(&section);
                if spent + cost <= budget_tokens {
                    block.push_str(&section);
                    spent += cost;
                    injected.push("provider:external".to_owned());
                }
            }
        }
        // Experiences are write-mostly without this: the last few outcomes for this agent,
        // budgeted against whatever the memory lines left.
        let experience_lines = self.recent_experiences(session);
        if !experience_lines.is_empty() {
            let section = format!(
                "Recent experience (what earlier turns for this agent did; outcomes, not guarantees):\n{}\n",
                experience_lines.join("\n")
            );
            let cost = estimator.estimate_text(&section);
            if spent + cost <= budget_tokens {
                block.push_str(&section);
                spent += cost;
            }
        }
        // Standing relationships are small and always relevant: the head of the relation table
        // with its facts, against whatever budget the memory and experience lines left.
        let relations = self.known_relations();
        if !relations.is_empty() {
            let section = format!("{relations}\n");
            let cost = estimator.estimate_text(&section);
            if spent + cost <= budget_tokens {
                block.push_str(&section);
            }
        }
        if block.is_empty() {
            None
        } else {
            Some((block, injected))
        }
    }

    /// The active identity's relationship context — names, closeness, last-seen and recorded
    /// facts — or nothing when there is no active identity or no relations.
    fn known_relations(&self) -> String {
        let identity = self.store.get_active_identity().unwrap_or_default();
        let (Some(user), Some(profile)) = (identity.user, identity.profile) else {
            return String::new();
        };
        self.store
            .relation_context(&user, &profile, 10, crate::types::now_ms())
            .unwrap_or_default()
    }

    /// The last few experiences recorded for this session's agent, as compact outcome lines,
    /// or nothing when the evolution store has none to offer.
    fn recent_experiences(&self, session: &Arc<SessionRuntime>) -> Vec<String> {
        let agent_id = session
            .bot()
            .map(|id| id.to_string())
            .unwrap_or_else(|| "main".to_owned());
        let engine = self.learning.evolution.lock().unwrap_or_else(|e| {
            eprintln!("vikram: runtime evolution lock mutex poisoned; recovering");
            e.into_inner()
        });
        let Ok(experiences) = engine.experience.list(Some(&agent_id), 3) else {
            return Vec::new();
        };
        drop(engine);
        experiences
            .iter()
            .map(|exp| {
                let request: String = exp.user_request.chars().take(120).collect();
                let mut line = format!(
                    "- {}: {request} -> {}",
                    exp.task_category,
                    exp.outcome.as_str()
                );
                if let Some(error) = exp.errors.first() {
                    let error: String = error.chars().take(120).collect();
                    line.push_str(&format!(" ({error})"));
                }
                line
            })
            .collect()
    }

    /// Content words worth matching on, longest first, capped so one broad instruction cannot
    /// pull in the entire memory table.
    pub(crate) fn retrieval_terms(query: &str) -> Vec<String> {
        const STOP: &[&str] = &[
            "the", "and", "with", "that", "this", "from", "have", "has", "are", "was", "were",
            "will", "would", "could", "should", "about", "into", "your", "you", "for", "not",
            "but", "can", "did", "does", "just", "please", "make", "them", "they", "their",
            "there", "then", "than", "here", "what", "when", "where", "which", "while", "all",
            "any", "some", "more", "most", "other", "each", "per", "use", "using", "used",
        ];
        let mut terms: Vec<String> = query
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .filter(|word| word.len() >= 4 && !STOP.contains(word))
            .map(str::to_owned)
            .collect();
        terms.sort_by_key(|word| std::cmp::Reverse(word.len()));
        terms.dedup();
        terms.truncate(8);
        terms
    }
}
