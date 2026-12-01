use crate::memory::MemoryStore;
use crate::memory_files::{MemoryFile, memory_file, user_file};
use serde_json::Value;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;

pub trait MemoryProvider: Send + Sync {
    fn name(&self) -> &str;
    fn is_available(&self) -> bool;
    fn initialize(&self, session_id: &str);
    fn system_prompt_block(&self) -> String {
        String::new()
    }
    fn prefetch(&self, query: &str, session_id: &str) -> String {
        let _ = (query, session_id);
        String::new()
    }
    fn queue_prefetch(&self, query: &str, session_id: &str) {
        let _ = (query, session_id);
    }
    fn sync_turn(&self, user_content: &str, assistant_content: &str, session_id: &str) {
        let _ = (user_content, assistant_content, session_id);
    }
    fn get_tool_schemas(&self) -> Vec<Value> {
        Vec::new()
    }
    fn handle_tool_call(&self, tool_name: &str, args: &Value) -> String {
        let _ = (tool_name, args);
        serde_json::json!({"error": "not handled"}).to_string()
    }
    fn shutdown(&self) {}
    fn on_turn_start(&self, turn_number: usize, message: &str) {
        let _ = (turn_number, message);
    }
    fn on_session_end(&self, messages: Vec<Value>) {
        let _ = messages;
    }
    fn on_memory_write(&self, action: &str, target: &str, content: &str) {
        let _ = (action, target, content);
    }
    fn refresh_snapshot(&self) {}
}

pub struct BuiltInMemoryProvider {
    store: MemoryStore,
    memory_file: Mutex<MemoryFile>,
    user_file: Mutex<MemoryFile>,
    session_id: Mutex<Option<String>>,
}

impl BuiltInMemoryProvider {
    pub fn new(store: MemoryStore) -> Self {
        let home = crate::config::vikram_home();
        Self {
            store,
            memory_file: Mutex::new(memory_file(&home)),
            user_file: Mutex::new(user_file(&home)),
            session_id: Mutex::new(None),
        }
    }

    pub fn with_files(store: MemoryStore, memory: MemoryFile, user: MemoryFile) -> Self {
        Self {
            store,
            memory_file: Mutex::new(memory),
            user_file: Mutex::new(user),
            session_id: Mutex::new(None),
        }
    }

    pub fn from_store_and_files(store: MemoryStore, memory: MemoryFile, user: MemoryFile) -> Self {
        Self::with_files(store, memory, user)
    }
}

impl MemoryProvider for BuiltInMemoryProvider {
    fn name(&self) -> &str {
        "builtin"
    }

    fn is_available(&self) -> bool {
        true
    }

    fn initialize(&self, session_id: &str) {
        if let Ok(mut guard) = self.session_id.lock() {
            *guard = Some(session_id.to_owned());
        }
    }

    fn system_prompt_block(&self) -> String {
        let mut parts = Vec::new();
        if let Ok(mut mf) = self.memory_file.lock() {
            let snap = mf.snapshot();
            if !snap.trim().is_empty() {
                parts.push(format!("MEMORY:\n{}", snap));
            }
        }
        if let Ok(mut uf) = self.user_file.lock() {
            let snap = uf.snapshot();
            if !snap.trim().is_empty() {
                parts.push(format!("USER:\n{}", snap));
            }
        }
        parts.join("\n\n")
    }

    fn prefetch(&self, query: &str, session_id: &str) -> String {
        // Same term hygiene as production recall: stopwords, sub-4-letter tokens and
        // duplicates would otherwise turn "the" or "a" into a match-everything sweep.
        let terms = crate::runtime::RuntimeInner::retrieval_terms(query);
        let mut lines = Vec::new();
        if !terms.is_empty() {
            let scopes = vec!["global".to_owned(), session_id.to_owned()];
            if let Ok(entries) = self.store.recall_terms(&terms, &scopes, 8) {
                for (scope, key, value) in entries {
                    lines.push(format!("- [{scope}] {key}: {value}"));
                }
            }
        }
        if let Ok(mf) = self.memory_file.lock() {
            for entry in mf.load() {
                let lower = entry.to_lowercase();
                if terms.iter().any(|t| lower.contains(t)) {
                    lines.push(format!("- [memory] memory: {}", entry));
                }
            }
        }
        if let Ok(uf) = self.user_file.lock() {
            for entry in uf.load() {
                let lower = entry.to_lowercase();
                if terms.iter().any(|t| lower.contains(t)) {
                    lines.push(format!("- [user] user: {}", entry));
                }
            }
        }
        lines.join("\n")
    }

    fn queue_prefetch(&self, _query: &str, _session_id: &str) {}

    fn sync_turn(&self, _user_content: &str, _assistant_content: &str, _session_id: &str) {}

    fn get_tool_schemas(&self) -> Vec<Value> {
        Vec::new()
    }

    fn handle_tool_call(&self, _tool_name: &str, _args: &Value) -> String {
        serde_json::json!({"error": "builtin provider has no tools"}).to_string()
    }

    fn shutdown(&self) {}

    fn on_turn_start(&self, _turn_number: usize, _message: &str) {}

    fn on_session_end(&self, _messages: Vec<Value>) {}

    fn on_memory_write(&self, _action: &str, _target: &str, _content: &str) {}

    fn refresh_snapshot(&self) {
        if let Ok(mut mf) = self.memory_file.lock() {
            mf.refresh();
        }
        if let Ok(mut uf) = self.user_file.lock() {
            uf.refresh();
        }
    }
}

/// mem0 Platform REST backend (<https://docs.mem0.ai/api-reference>). Selected with
/// `memory_provider = "mem0"`; credentials come from `MEM0_API_KEY` and the base URL from
/// `MEM0_API_URL` (default `https://api.mem0.ai`) so secrets never sit in the config file.
/// All calls are best-effort: a mem0 outage degrades recall to empty, never fails a turn.
///
/// The provider is `Clone`-cheap: warm-up threads share the client, cache cell and endpoint
/// through one `Arc`, so a spawned search can feed the next `prefetch` without the manager
/// holding a second provider slot.
pub struct Mem0Provider {
    inner: std::sync::Arc<Mem0Inner>,
}

struct Mem0Inner {
    client: reqwest::blocking::Client,
    base_url: String,
    api_key: String,
    session_id: Mutex<Option<String>>,
    prefetched: Mutex<Option<(String, String, String)>>,
}

impl Clone for Mem0Provider {
    fn clone(&self) -> Self {
        Self {
            inner: std::sync::Arc::clone(&self.inner),
        }
    }
}

/// mem0 `user_id` scopes every call to the live session so one install does not leak
/// memories across sessions. Only word characters survive — session ids carry `:` and `/`.
fn mem0_scope(session_id: &str) -> String {
    let scope: String = session_id
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    scope.trim_matches('-').to_owned()
}

fn mem0_memory_text(item: &Value) -> Option<String> {
    for key in ["memory", "text", "content", "fact"] {
        if let Some(text) = item.get(key).and_then(Value::as_str) {
            let text = text.trim();
            if !text.is_empty() {
                return Some(text.to_owned());
            }
        }
    }
    None
}

fn mem0_format_results(results: &[Value]) -> String {
    results
        .iter()
        .filter_map(mem0_memory_text)
        .map(|text| format!("- [mem0] {text}"))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Mem0Provider {
    pub fn new(base_url: &str, api_key: &str) -> crate::Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .use_preconfigured_tls(crate::tls_config())
            .build()
            .map_err(|e| crate::RuntimeError::Config {
                path: crate::config::config_path(),
                reason: format!("mem0 http client: {e}"),
            })?;
        Ok(Self {
            inner: std::sync::Arc::new(Mem0Inner {
                client,
                base_url: base_url.trim().trim_end_matches('/').to_owned(),
                api_key: api_key.to_owned(),
                session_id: Mutex::new(None),
                prefetched: Mutex::new(None),
            }),
        })
    }

    /// Credentials from the environment: `MEM0_API_KEY` is required, `MEM0_API_URL` defaults
    /// to the hosted Platform. Returns `None` when no key is configured.
    pub fn from_env() -> Option<Self> {
        let api_key = std::env::var("MEM0_API_KEY").ok()?;
        if api_key.trim().is_empty() {
            return None;
        }
        let base_url = std::env::var("MEM0_API_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| "https://api.mem0.ai".to_owned());
        Self::new(&base_url, &api_key).ok()
    }

    fn post(inner: &Mem0Inner, path: &str, body: &Value) -> Result<Value, String> {
        let url = format!("{}{path}", inner.base_url);
        let response = inner
            .client
            .post(&url)
            .header("Authorization", format!("Token {}", inner.api_key))
            .header("Accept", "application/json")
            .json(body)
            .send()
            .map_err(|e| format!("mem0 request failed: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .map_err(|e| format!("mem0 response read failed: {e}"))?;
        if !status.is_success() {
            let snippet: String = text.chars().take(200).collect();
            return Err(format!("mem0 {path} returned {status}: {snippet}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("mem0 {path} returned non-JSON: {e}"))
    }

    /// `POST /v3/memories/search/` — hybrid retrieval scoped to `user_id`. Returns the raw
    /// `results` array; callers format it.
    fn search(&self, query: &str, session_id: &str) -> Result<Vec<Value>, String> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let body = serde_json::json!({
            "query": query,
            "filters": {"user_id": mem0_scope(session_id)},
            "top_k": 8,
        });
        let response = Self::post(&self.inner, "/v3/memories/search/", &body)?;
        Ok(response
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// `POST /v3/memories/add/` with `infer: false` stores the text verbatim — the right
    /// shape for an explicit "remember this" rather than letting mem0 re-extract facts.
    fn add_verbatim(&self, content: &str, session_id: &str) -> Result<(), String> {
        let body = serde_json::json!({
            "user_id": mem0_scope(session_id),
            "messages": [{"role": "user", "content": content}],
            "infer": false,
        });
        Self::post(&self.inner, "/v3/memories/add/", &body).map(|_| ())
    }

    /// `POST /v3/memories/add/` letting mem0 extract facts from a full turn. Asynchronous
    /// server-side; the response event id is not polled.
    fn add_turn(&self, user_content: &str, assistant_content: &str, session_id: &str) {
        let body = serde_json::json!({
            "user_id": mem0_scope(session_id),
            "messages": [
                {"role": "user", "content": user_content},
                {"role": "assistant", "content": assistant_content},
            ],
        });
        let _ = Self::post(&self.inner, "/v3/memories/add/", &body);
    }
}

impl MemoryProvider for Mem0Provider {
    fn name(&self) -> &str {
        "mem0"
    }

    fn is_available(&self) -> bool {
        !self.inner.api_key.is_empty() && !self.inner.base_url.is_empty()
    }

    fn initialize(&self, session_id: &str) {
        if let Ok(mut guard) = self.inner.session_id.lock() {
            *guard = Some(session_id.to_owned());
        }
    }

    fn prefetch(&self, query: &str, session_id: &str) -> String {
        let cached = self
            .inner
            .prefetched
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
            .filter(|(q, s, _)| q == query && s == session_id)
            .map(|(_, _, result)| result);
        if let Some(result) = cached {
            return result;
        }
        match self.search(query, session_id) {
            Ok(results) => mem0_format_results(&results),
            Err(_) => String::new(),
        }
    }

    fn queue_prefetch(&self, query: &str, session_id: &str) {
        if query.trim().is_empty() {
            return;
        }
        let query = query.to_owned();
        let session_id = session_id.to_owned();
        // The provider is Sync but the HTTP call is blocking: warm the cache off-thread so
        // turn start never stalls on mem0 latency. `prefetch` falls back to a direct call.
        let warmed = self.clone();
        std::thread::spawn(move || {
            if let Ok(results) = warmed.search(&query, &session_id) {
                let result = mem0_format_results(&results);
                if let Ok(mut guard) = warmed.inner.prefetched.lock() {
                    *guard = Some((query, session_id, result));
                }
            }
        });
    }

    fn sync_turn(&self, user_content: &str, assistant_content: &str, session_id: &str) {
        if user_content.trim().is_empty() && assistant_content.trim().is_empty() {
            return;
        }
        let user = user_content.to_owned();
        let assistant = assistant_content.to_owned();
        let session = session_id.to_owned();
        let provider = self.clone();
        std::thread::spawn(move || provider.add_turn(&user, &assistant, &session));
    }

    fn get_tool_schemas(&self) -> Vec<Value> {
        vec![
            serde_json::json!({
                "name": "mem0_search",
                "description": "Search the mem0 memory store for relevant facts, preferences, and context.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "What to look for in memory."}
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            }),
            serde_json::json!({
                "name": "mem0_remember",
                "description": "Store a fact verbatim in the mem0 memory store.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "description": "The fact to remember."}
                    },
                    "required": ["content"],
                    "additionalProperties": false
                }
            }),
        ]
    }

    fn handle_tool_call(&self, tool_name: &str, args: &Value) -> String {
        let session_id = self
            .inner
            .session_id
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| "vikram".to_owned());
        match tool_name {
            "mem0_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                match self.search(query, &session_id) {
                    Ok(results) => serde_json::json!({
                        "results": results.iter().filter_map(|item| {
                            mem0_memory_text(item).map(|text| serde_json::json!({"memory": text}))
                        }).collect::<Vec<_>>()
                    })
                    .to_string(),
                    Err(e) => serde_json::json!({"error": e}).to_string(),
                }
            }
            "mem0_remember" => {
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                match self.add_verbatim(content, &session_id) {
                    Ok(()) => serde_json::json!({"stored": true}).to_string(),
                    Err(e) => serde_json::json!({"error": e}).to_string(),
                }
            }
            other => {
                serde_json::json!({"error": format!("unknown mem0 tool `{other}`")}).to_string()
            }
        }
    }
}

/// `is_available` is provider code like everything else on this trait: a panic must not take
/// the whole fan-out down, and a provider that cannot say it is up is treated as down.
fn provider_available(p: &dyn MemoryProvider) -> bool {
    catch_unwind(AssertUnwindSafe(|| p.is_available())).unwrap_or(false)
}

#[derive(Default)]
pub struct MemoryProviderManager {
    providers: Vec<Box<dyn MemoryProvider>>,
    tool_providers: HashMap<String, String>,
    has_external: bool,
}

impl MemoryProviderManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build the memory backend `config.memory_provider` names. `builtin` is always
    /// available; `mem0` builds the REST provider from `MEM0_API_KEY`/`MEM0_API_URL` and
    /// fails boot when the key is missing. Any other name is an error, not a silent fall
    /// back to no memory.
    pub fn from_config(config: &crate::config::Config, store: MemoryStore) -> crate::Result<Self> {
        let mut manager = Self::new();
        match config.memory_provider.trim() {
            "builtin" => manager.add_provider(Box::new(BuiltInMemoryProvider::new(store))),
            "mem0" => {
                let provider =
                    Mem0Provider::from_env().ok_or_else(|| crate::RuntimeError::Config {
                        path: crate::config::config_path(),
                        reason: "memory_provider `mem0` requires MEM0_API_KEY in the environment"
                            .into(),
                    })?;
                manager.add_provider(Box::new(provider));
            }
            other => {
                return Err(crate::RuntimeError::Config {
                    path: crate::config::config_path(),
                    reason: format!(
                        "unknown memory provider `{other}`; expected `builtin` or `mem0`"
                    ),
                });
            }
        }
        Ok(manager)
    }

    pub fn add_provider(&mut self, provider: Box<dyn MemoryProvider>) {
        let is_builtin = provider.name() == "builtin";
        let is_external = !is_builtin;
        if is_external && self.has_external {
            return;
        }
        if is_external {
            self.has_external = true;
        }
        for raw in provider.get_tool_schemas() {
            if let Some(name) = raw.get("name").and_then(Value::as_str) {
                if !self.tool_providers.contains_key(name) {
                    self.tool_providers
                        .insert(name.to_owned(), provider.name().to_owned());
                }
            } else if let Some(function) = raw.get("function")
                && let Some(name) = function.get("name").and_then(Value::as_str)
                && !self.tool_providers.contains_key(name)
            {
                self.tool_providers
                    .insert(name.to_owned(), provider.name().to_owned());
            }
        }
        if is_builtin {
            self.providers.insert(0, provider);
        } else {
            self.providers.push(provider);
        }
    }

    pub fn add_external(&mut self, provider: Box<dyn MemoryProvider>) -> crate::Result<()> {
        if provider.name() == "builtin" {
            self.add_provider(provider);
            return Ok(());
        }
        if self.has_external {
            return Err(crate::RuntimeError::InvalidState(
                "external memory provider already registered".into(),
            ));
        }
        self.add_provider(provider);
        Ok(())
    }

    pub fn register(&mut self, provider: Box<dyn MemoryProvider>) {
        self.add_provider(provider);
    }

    pub fn providers(&self) -> &[Box<dyn MemoryProvider>] {
        &self.providers
    }

    /// The provider that claimed `tool_name` when its schemas were collected, if any.
    pub fn provider_for_tool(&self, tool_name: &str) -> Option<String> {
        self.tool_providers.get(tool_name).cloned()
    }

    pub fn get_provider(&self, name: &str) -> Option<&dyn MemoryProvider> {
        self.providers
            .iter()
            .find(|p| p.name() == name)
            .map(|p| p.as_ref())
    }

    pub fn initialize_all(&self, session_id: &str) {
        for p in &self.providers {
            let p = p.as_ref();
            let _ = catch_unwind(AssertUnwindSafe(|| p.initialize(session_id)));
        }
    }

    pub fn system_prompt_block(&self) -> String {
        self.build_system_prompt()
    }

    pub fn build_system_prompt(&self) -> String {
        let mut blocks = Vec::new();
        for p in &self.providers {
            let p = p.as_ref();
            if let Ok(block) = catch_unwind(AssertUnwindSafe(|| p.system_prompt_block()))
                && !block.trim().is_empty()
            {
                blocks.push(block);
            }
        }
        blocks.join("\n\n")
    }

    pub fn prefetch_all(&self, query: &str, session_id: &str) -> String {
        self.prefetch(query, session_id)
    }

    /// The recall half of the extension point for EXTERNAL providers only. The builtin
    /// provider's prefetch duplicates what `hybrid_recall` already retrieves, so the recall
    /// stage asks for the rest under its own label rather than counting memory twice.
    pub fn prefetch_external(&self, query: &str, session_id: &str) -> String {
        self.prefetch_filtered(query, session_id, true)
    }

    pub fn prefetch(&self, query: &str, session_id: &str) -> String {
        self.prefetch_filtered(query, session_id, false)
    }

    fn prefetch_filtered(&self, query: &str, session_id: &str, external_only: bool) -> String {
        let mut parts = Vec::new();
        for p in &self.providers {
            let p = p.as_ref();
            if external_only && p.name() == "builtin" {
                continue;
            }
            if !provider_available(p) {
                continue;
            }
            if let Ok(result) = catch_unwind(AssertUnwindSafe(|| p.prefetch(query, session_id)))
                && !result.trim().is_empty()
            {
                parts.push(result);
            }
        }
        parts.join("\n\n")
    }

    pub fn queue_prefetch_all(&self, query: &str, session_id: &str) {
        self.queue_prefetch(query, session_id);
    }

    pub fn queue_prefetch(&self, query: &str, session_id: &str) {
        for p in &self.providers {
            let p = p.as_ref();
            if !provider_available(p) {
                continue;
            }
            let _ = catch_unwind(AssertUnwindSafe(|| p.queue_prefetch(query, session_id)));
        }
    }

    pub fn sync_all(&self, user_content: &str, assistant_content: &str, session_id: &str) {
        for p in &self.providers {
            let p = p.as_ref();
            let _ = catch_unwind(AssertUnwindSafe(|| {
                p.sync_turn(user_content, assistant_content, session_id)
            }));
        }
    }

    pub fn get_all_tool_schemas(&self) -> Vec<Value> {
        self.tool_schemas()
    }

    pub fn tool_schemas(&self) -> Vec<Value> {
        let mut schemas = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for p in &self.providers {
            let p = p.as_ref();
            if !provider_available(p) {
                continue;
            }
            if let Ok(raw_schemas) = catch_unwind(AssertUnwindSafe(|| p.get_tool_schemas())) {
                for raw in raw_schemas {
                    let schema = if raw.get("type").and_then(Value::as_str) == Some("function")
                        && raw.get("function").is_some()
                    {
                        raw.get("function").cloned().unwrap_or(raw)
                    } else {
                        raw
                    };
                    if let Some(name) = schema.get("name").and_then(Value::as_str)
                        && !seen.contains(name)
                    {
                        seen.insert(name.to_owned());
                        schemas.push(schema);
                    }
                }
            }
        }
        schemas
    }

    pub fn handle_tool_call(&self, tool_name: &str, args: &Value) -> String {
        let provider_name = match self.tool_providers.get(tool_name) {
            Some(name) => name.clone(),
            None => {
                return serde_json::json!({"error": format!("no memory provider handles tool '{}'", tool_name)})
                    .to_string()
            }
        };
        for p in &self.providers {
            if p.name() == provider_name {
                let p = p.as_ref();
                if !provider_available(p) {
                    return serde_json::json!({"error": format!("memory provider `{provider_name}` is not available")})
                        .to_string();
                }
                return catch_unwind(AssertUnwindSafe(|| p.handle_tool_call(tool_name, args)))
                    .unwrap_or_else(|_| {
                        serde_json::json!({"error": "memory tool failed"}).to_string()
                    });
            }
        }
        serde_json::json!({"error": format!("no memory provider handles tool '{}'", tool_name)})
            .to_string()
    }

    pub fn on_turn_start(&self, turn_number: usize, message: &str) {
        for p in &self.providers {
            let p = p.as_ref();
            let _ = catch_unwind(AssertUnwindSafe(|| p.on_turn_start(turn_number, message)));
        }
    }

    pub fn on_session_end(&self, messages: Vec<Value>) {
        for p in &self.providers {
            let p = p.as_ref();
            let msgs = messages.clone();
            let _ = catch_unwind(AssertUnwindSafe(|| p.on_session_end(msgs)));
        }
    }

    pub fn on_memory_write(&self, action: &str, target: &str, content: &str) {
        let external: Vec<&Box<dyn MemoryProvider>> = self
            .providers
            .iter()
            .filter(|p| p.name() != "builtin")
            .collect();
        for p in external {
            let p = p.as_ref();
            let _ = catch_unwind(AssertUnwindSafe(|| {
                p.on_memory_write(action, target, content)
            }));
        }
    }

    pub fn shutdown_all(&self) {
        for p in self.providers.iter().rev() {
            let p = p.as_ref();
            let _ = catch_unwind(AssertUnwindSafe(|| p.shutdown()));
        }
    }

    /// Re-read the operator's memory files after a write that must be honoured in this session.
    pub fn refresh_snapshots(&self) {
        for p in &self.providers {
            let p = p.as_ref();
            let _ = catch_unwind(AssertUnwindSafe(|| p.refresh_snapshot()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockProvider {
        name: String,
        available: bool,
        sp_calls: Arc<AtomicUsize>,
        prefetch_calls: Arc<AtomicUsize>,
        queue_calls: Arc<AtomicUsize>,
        sync_calls: Arc<AtomicUsize>,
        turn_calls: Arc<AtomicUsize>,
        session_calls: Arc<AtomicUsize>,
        write_calls: Arc<AtomicUsize>,
        shutdown_calls: Arc<AtomicUsize>,
        panic_sp: bool,
    }

    impl MockProvider {
        fn new(name: &str) -> Self {
            Self {
                name: name.to_owned(),
                available: true,
                sp_calls: Arc::new(AtomicUsize::new(0)),
                prefetch_calls: Arc::new(AtomicUsize::new(0)),
                queue_calls: Arc::new(AtomicUsize::new(0)),
                sync_calls: Arc::new(AtomicUsize::new(0)),
                turn_calls: Arc::new(AtomicUsize::new(0)),
                session_calls: Arc::new(AtomicUsize::new(0)),
                write_calls: Arc::new(AtomicUsize::new(0)),
                shutdown_calls: Arc::new(AtomicUsize::new(0)),
                panic_sp: false,
            }
        }
    }

    impl MemoryProvider for MockProvider {
        fn name(&self) -> &str {
            &self.name
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn initialize(&self, _session_id: &str) {}
        fn system_prompt_block(&self) -> String {
            if self.panic_sp {
                panic!("boom");
            }
            self.sp_calls.fetch_add(1, Ordering::SeqCst);
            format!("block:{}", self.name)
        }
        fn prefetch(&self, _query: &str, _session_id: &str) -> String {
            self.prefetch_calls.fetch_add(1, Ordering::SeqCst);
            format!("prefetch:{}", self.name)
        }
        fn queue_prefetch(&self, _query: &str, _session_id: &str) {
            self.queue_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn sync_turn(&self, _u: &str, _a: &str, _s: &str) {
            self.sync_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn get_tool_schemas(&self) -> Vec<Value> {
            if self.name == "builtin" {
                Vec::new()
            } else {
                vec![
                    serde_json::json!({"name": format!("{}_tool", self.name), "description": "d", "parameters": {}}),
                ]
            }
        }
        fn handle_tool_call(&self, tool_name: &str, _args: &Value) -> String {
            serde_json::json!({"ok": true, "tool": tool_name, "provider": self.name}).to_string()
        }
        fn shutdown(&self) {
            self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn on_turn_start(&self, _n: usize, _m: &str) {
            self.turn_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn on_session_end(&self, _messages: Vec<Value>) {
            self.session_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn on_memory_write(&self, _a: &str, _t: &str, _c: &str) {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn builtin_provider_basics() {
        let store = MemoryStore::open_in_memory().unwrap();
        let p = BuiltInMemoryProvider::new(store);
        assert_eq!(p.name(), "builtin");
        assert!(p.is_available());
        p.initialize("s1");
    }

    #[test]
    fn builtin_with_files() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut mf = memory_file(home);
        let mut uf = user_file(home);
        mf.add("I like Rust").unwrap();
        uf.add("user pref").unwrap();
        let store = MemoryStore::open_in_memory().unwrap();
        let p = BuiltInMemoryProvider::with_files(store, mf, uf);
        let block = p.system_prompt_block();
        assert!(block.contains("Rust"));
    }

    #[test]
    fn manager_builtin_first_and_one_external() {
        let mut mgr = MemoryProviderManager::new();
        let ext1 = MockProvider::new("ext1");
        let ext2 = MockProvider::new("ext2");
        let builtin = BuiltInMemoryProvider::new(MemoryStore::open_in_memory().unwrap());
        mgr.add_provider(Box::new(ext1));
        mgr.add_provider(Box::new(builtin));
        mgr.add_provider(Box::new(ext2));
        let names: Vec<&str> = mgr.providers().iter().map(|p| p.name()).collect();
        assert_eq!(names, vec!["builtin", "ext1"]);
        assert_eq!(mgr.providers().len(), 2);
    }

    #[test]
    fn manager_fan_out_and_exception_isolation() {
        // The manager admits one external provider (see `manager_builtin_first_and_one_external`),
        // so isolation is proven with one panicking provider, then with one healthy provider.
        let mut mgr = MemoryProviderManager::new();
        let mut p1 = MockProvider::new("p1");
        p1.panic_sp = true;
        let p1_sp = p1.sp_calls.clone();
        let builtin = BuiltInMemoryProvider::new(MemoryStore::open_in_memory().unwrap());
        mgr.add_provider(Box::new(builtin));
        mgr.add_provider(Box::new(p1));
        let block = mgr.system_prompt_block();
        assert!(
            block.is_empty(),
            "a panicking provider contributes no block"
        );
        assert_eq!(p1_sp.load(Ordering::SeqCst), 0);

        let mut healthy = MemoryProviderManager::new();
        let p2 = MockProvider::new("p2");
        let p2_sp = p2.sp_calls.clone();
        healthy.add_provider(Box::new(BuiltInMemoryProvider::new(
            MemoryStore::open_in_memory().unwrap(),
        )));
        healthy.add_provider(Box::new(p2));
        let block = healthy.system_prompt_block();
        assert!(block.contains("block:p2"));
        assert_eq!(p2_sp.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn manager_tool_routing() {
        let mut mgr = MemoryProviderManager::new();
        let ext = MockProvider::new("ext");
        mgr.add_provider(Box::new(ext));
        let builtin = BuiltInMemoryProvider::new(MemoryStore::open_in_memory().unwrap());
        mgr.add_provider(Box::new(builtin));
        let schemas = mgr.get_all_tool_schemas();
        assert_eq!(schemas.len(), 1);
        let res = mgr.handle_tool_call("ext_tool", &serde_json::json!({}));
        assert!(res.contains("ext"));
    }

    #[test]
    fn manager_hooks_fan_out() {
        let mut mgr = MemoryProviderManager::new();
        let ext = MockProvider::new("ext");
        let turn = ext.turn_calls.clone();
        let session = ext.session_calls.clone();
        let write = ext.write_calls.clone();
        let sync = ext.sync_calls.clone();
        let shutdown = ext.shutdown_calls.clone();
        mgr.add_provider(Box::new(ext));
        let builtin = BuiltInMemoryProvider::new(MemoryStore::open_in_memory().unwrap());
        mgr.add_provider(Box::new(builtin));
        mgr.sync_all("u", "a", "s");
        mgr.on_turn_start(1, "hi");
        mgr.on_session_end(vec![serde_json::json!({"role":"user"})]);
        mgr.on_memory_write("add", "memory", "content");
        mgr.shutdown_all();
        assert_eq!(sync.load(Ordering::SeqCst), 1);
        assert_eq!(turn.load(Ordering::SeqCst), 1);
        assert_eq!(session.load(Ordering::SeqCst), 1);
        assert_eq!(write.load(Ordering::SeqCst), 1);
        assert_eq!(shutdown.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn builtin_prefetch_ignores_filler_words_and_short_tokens() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut mf = memory_file(home);
        let mut uf = user_file(home);
        mf.add("deploy checklist for releases").unwrap();
        uf.add("prefers concise answers").unwrap();
        let store = MemoryStore::open_in_memory().unwrap();
        store
            .save("deploy", "the deployment runbook", "global")
            .unwrap();
        let p = BuiltInMemoryProvider::with_files(store, mf, uf);

        // "the", "a", "to" carry no topic: nothing may match on them.
        assert!(p.prefetch("the a to", "s1").is_empty());
        let out = p.prefetch("how do I deploy the service?", "s1");
        assert!(out.contains("deployment runbook"), "{out}");
        assert!(out.contains("deploy checklist"), "{out}");
        assert!(
            !out.contains("concise answers"),
            "an unrelated USER.md entry must not match on filler: {out}"
        );
    }

    #[test]
    fn manager_prefetch() {
        let mut mgr = MemoryProviderManager::new();
        let ext = MockProvider::new("ext");
        mgr.add_provider(Box::new(ext));
        let out = mgr.prefetch_all("hello", "s");
        assert!(out.contains("prefetch:ext"));
    }

    #[test]
    fn prefetch_external_skips_the_builtin_provider() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let store = MemoryStore::open_in_memory().unwrap();
        store
            .save("deploy", "the deployment runbook", "global")
            .unwrap();
        let builtin = BuiltInMemoryProvider::with_files(
            store,
            memory_file(dir.path()),
            user_file(dir.path()),
        );
        let mut mgr = MemoryProviderManager::new();
        mgr.add_provider(Box::new(builtin));
        // The builtin's own recall flows through hybrid_recall, so the external-only fan-out
        // must not repeat it; the unfiltered one still carries it.
        assert!(mgr.prefetch_external("how do I deploy", "s").is_empty());
        assert!(
            mgr.prefetch_all("how do I deploy", "s")
                .contains("deployment runbook")
        );
        let ext = MockProvider::new("ext");
        mgr.add_provider(Box::new(ext));
        assert_eq!(mgr.prefetch_external("hello", "s"), "prefetch:ext");
    }

    #[test]
    fn unavailable_providers_are_skipped_in_prefetch_queue_and_tool_dispatch() {
        let mut mgr = MemoryProviderManager::new();
        let mut ext = MockProvider::new("ext");
        ext.available = false;
        let prefetch_calls = ext.prefetch_calls.clone();
        let queue_calls = ext.queue_calls.clone();
        mgr.add_provider(Box::new(ext));

        assert!(mgr.prefetch_all("hello", "s").is_empty());
        assert!(mgr.prefetch_external("hello", "s").is_empty());
        mgr.queue_prefetch_all("hello", "s");
        assert_eq!(prefetch_calls.load(Ordering::SeqCst), 0);
        assert_eq!(queue_calls.load(Ordering::SeqCst), 0);
        assert!(mgr.get_all_tool_schemas().is_empty());
        let res = mgr.handle_tool_call("ext_tool", &serde_json::json!({}));
        assert!(res.contains("not available"), "{res}");
    }

    #[test]
    fn queue_prefetch_fans_out_to_available_providers() {
        let mut mgr = MemoryProviderManager::new();
        let ext = MockProvider::new("ext");
        let queued = ext.queue_calls.clone();
        mgr.add_provider(Box::new(ext));
        mgr.queue_prefetch_all("hello", "s");
        assert_eq!(queued.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn add_external_error() {
        let mut mgr = MemoryProviderManager::new();
        let e1 = MockProvider::new("e1");
        let e2 = MockProvider::new("e2");
        mgr.add_external(Box::new(e1)).unwrap();
        assert!(mgr.add_external(Box::new(e2)).is_err());
    }

    #[test]
    fn from_config_builds_the_named_backend_or_fails() {
        let store = || MemoryStore::open_in_memory().unwrap();
        let builtin = crate::config::Config {
            memory_provider: "builtin".into(),
            ..Default::default()
        };
        let mgr = MemoryProviderManager::from_config(&builtin, store()).unwrap();
        assert_eq!(mgr.providers().len(), 1);
        assert_eq!(mgr.providers()[0].name(), "builtin");

        let unknown = crate::config::Config {
            memory_provider: "not-a-provider".into(),
            ..Default::default()
        };
        let err = MemoryProviderManager::from_config(&unknown, store())
            .err()
            .expect("an unknown memory provider must fail loudly");
        assert!(err.to_string().contains("not-a-provider"));
        assert!(err.to_string().contains("mem0"));
    }

    /// One-shot HTTP/1.1 server: accepts `responses.len()` connections in order, records each
    /// raw request on the returned channel, and replies with the canned status+body. Enough
    /// for reqwest's blocking client without pulling in a test framework.
    fn serve_mem0(responses: Vec<(u16, String)>) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                use std::io::{Read, Write};
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let Ok(n) = stream.read(&mut chunk) else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&buf[..pos]).to_string();
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + content_length {
                        break;
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
                let reason = if status == 200 { "OK" } else { "ERR" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{addr}"), rx)
    }

    #[test]
    fn mem0_scope_strips_characters_mem0_rejects() {
        assert_eq!(mem0_scope("sess:abc/def ghi"), "sess-abc-def-ghi");
        assert_eq!(mem0_scope("plain_session-1"), "plain_session-1");
        assert_eq!(mem0_scope(""), "");
    }

    #[test]
    fn mem0_search_returns_formatted_memories() {
        let (base, _rx) = serve_mem0(vec![(
            200,
            r#"{"results":[{"id":"m1","memory":"prefers dark mode"},{"id":"m2"}]}"#.into(),
        )]);
        let provider = Mem0Provider::new(&base, "test-key").unwrap();
        provider.initialize("sess-1");
        let out = provider.prefetch("ui preference", "sess-1");
        assert_eq!(out, "- [mem0] prefers dark mode");
    }

    #[test]
    fn mem0_search_sends_scoped_query_with_token_auth() {
        let (base, rx) = serve_mem0(vec![(200, r#"{"results":[]}"#.into())]);
        let provider = Mem0Provider::new(&base, "secret-key").unwrap();
        provider.initialize("sess:with/slash");
        let _ = provider.handle_tool_call("mem0_search", &serde_json::json!({"query": "deploy"}));
        let request = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(request.starts_with("POST /v3/memories/search/"));
        assert!(
            request.contains("authorization: Token secret-key")
                || request.contains("Authorization: Token secret-key")
        );
        let body = request.split("\r\n\r\n").nth(1).unwrap();
        let parsed: Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["filters"]["user_id"], "sess-with-slash");
        assert_eq!(parsed["query"], "deploy");
        assert_eq!(parsed["top_k"], 8);
    }

    #[test]
    fn mem0_remember_stores_verbatim() {
        let (base, rx) = serve_mem0(vec![(200, r#"{"results":[]}"#.into())]);
        let provider = Mem0Provider::new(&base, "k").unwrap();
        provider.initialize("s1");
        let out = provider.handle_tool_call(
            "mem0_remember",
            &serde_json::json!({"content": "the deploy runbook lives in ops/"}),
        );
        assert!(out.contains("\"stored\":true"));
        let request = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(request.starts_with("POST /v3/memories/add/"));
        let body = request.split("\r\n\r\n").nth(1).unwrap();
        let parsed: Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["infer"], false);
        assert_eq!(
            parsed["messages"][0]["content"],
            "the deploy runbook lives in ops/"
        );
    }

    #[test]
    fn mem0_http_error_surfaces_in_tool_output() {
        let (base, _rx) = serve_mem0(vec![(401, r#"{"detail":"bad key"}"#.into())]);
        let provider = Mem0Provider::new(&base, "bad").unwrap();
        provider.initialize("s1");
        let out = provider.handle_tool_call("mem0_search", &serde_json::json!({"query": "x"}));
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert!(parsed["error"].as_str().unwrap().contains("401"));
        // And prefetch degrades to empty rather than erroring into the prompt.
        let (base2, _rx2) = serve_mem0(vec![(500, "boom".into())]);
        let provider2 = Mem0Provider::new(&base2, "k").unwrap();
        assert!(provider2.prefetch("q", "s").is_empty());
    }

    #[test]
    fn mem0_queue_prefetch_warms_the_cache_for_prefetch() {
        let (base, rx) = serve_mem0(vec![(
            200,
            r#"{"results":[{"memory":"warmed fact"}]}"#.into(),
        )]);
        let provider = Mem0Provider::new(&base, "k").unwrap();
        provider.queue_prefetch("warm query", "s-warm");
        // Wait for the warm thread's request to complete before prefetch reads the cache.
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            provider.prefetch("warm query", "s-warm"),
            "- [mem0] warmed fact"
        );
    }
}
