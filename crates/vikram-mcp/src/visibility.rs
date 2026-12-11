//! Visibility management — Private/Public per-server toggle.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Visibility {
    // Public is the default: Private is an explicit operator choice to withhold a server's
    // tools, and `McpTool::run` enforces it. Defaulting to Private would silently disable
    // every MCP server on first run.
    #[default]
    Public,
    Private,
}

impl Visibility {
    pub fn label(&self) -> &'static str {
        match self {
            Visibility::Private => "🔒 Private",
            Visibility::Public => "🌐 Public",
        }
    }

    pub fn is_public(&self) -> bool {
        matches!(self, Visibility::Public)
    }
}

/// Per-server visibility state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerVisibility {
    pub server_name: String,
    pub visibility: Visibility,
    pub exposed_tools: Vec<String>,
}

impl ServerVisibility {
    pub fn new(server_name: String) -> Self {
        Self {
            server_name,
            visibility: Visibility::Public,
            exposed_tools: Vec::new(),
        }
    }
}

/// Visibility manager — tracks and persists per-server visibility.
pub struct VisibilityManager {
    entries: std::collections::HashMap<String, ServerVisibility>,
    persist_path: Option<std::path::PathBuf>,
    corrupt_on_load: bool,
}

impl VisibilityManager {
    /// An in-memory manager with no persistence. Call [`VisibilityManager::save`]
    /// explicitly, or use [`VisibilityManager::with_persist_path`] to load
    /// existing entries from disk and persist every mutation.
    pub fn new() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            persist_path: None,
            corrupt_on_load: false,
        }
    }

    pub fn with_persist_path(path: std::path::PathBuf) -> Self {
        let mut vm = Self::new();
        vm.set_persist_path(path);
        vm
    }

    /// Load visibility state from disk.
    pub fn load(path: &std::path::Path) -> Self {
        Self::with_persist_path(path.to_path_buf())
    }

    /// Whether the most recently loaded persist file was corrupt or unreadable.
    pub fn is_corrupt(&self) -> bool {
        self.corrupt_on_load
    }

    /// Save visibility state to disk (if persist_path is set).
    pub fn save(&self) -> Result<(), String> {
        if let Some(path) = &self.persist_path {
            if self.corrupt_on_load {
                return Err(format!(
                    "refusing to overwrite unreadable visibility file {}",
                    path.display()
                ));
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let json = serde_json::to_string_pretty(&self.entries).map_err(|e| e.to_string())?;
            std::fs::write(path, json).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Set the persist path after construction. Existing entries on disk are
    /// loaded so a manager created with `new()` and then pointed at a file
    /// does not clobber state written by an earlier process. A corrupt or
    /// unreadable file warns, preserves existing in-memory entries, and keeps
    /// the manager fail-closed so Private markings cannot be silently reset.
    pub fn set_persist_path(&mut self, path: std::path::PathBuf) {
        self.persist_path = Some(path.clone());
        match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<
                std::collections::HashMap<String, ServerVisibility>,
            >(&raw)
            {
                Ok(entries) => {
                    self.entries = entries;
                    self.corrupt_on_load = false;
                }
                // A corrupt file must not silently reset Private markings to Public.
                Err(err) => {
                    eprintln!("vikram: ignoring unreadable {}: {err}", path.display());
                    self.corrupt_on_load = true;
                }
            },
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("vikram: cannot read {}: {err}", path.display());
                self.corrupt_on_load = true;
            }
            Err(_) => {
                self.corrupt_on_load = false;
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&ServerVisibility> {
        self.entries.get(name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut ServerVisibility> {
        self.entries.get_mut(name)
    }

    pub fn set_visibility(&mut self, name: &str, visibility: Visibility) {
        if let Some(entry) = self.entries.get_mut(name) {
            entry.visibility = visibility;
        } else {
            let mut entry = ServerVisibility::new(name.to_string());
            entry.visibility = visibility;
            self.entries.insert(name.to_string(), entry);
        }
        let _ = self.save();
    }

    /// Set the exposed-tool list for `name` and persist it, exactly like
    /// [`VisibilityManager::set_visibility`]. Previously this mutated only
    /// in-memory state, so exposed tools silently reverted on restart.
    pub fn set_exposed_tools(&mut self, name: &str, tools: Vec<String>) {
        if let Some(entry) = self.entries.get_mut(name) {
            entry.exposed_tools = tools;
        } else {
            let mut entry = ServerVisibility::new(name.to_string());
            entry.exposed_tools = tools;
            self.entries.insert(name.to_string(), entry);
        }
        let _ = self.save();
    }

    pub fn is_public(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .map(|e| e.visibility.is_public())
            .unwrap_or(false)
    }

    /// An empty `exposed_tools` list means every tool on a public server may run; a
    /// non-empty list is an allowlist of the server's tool names.
    pub fn is_exposed(&self, name: &str, tool: &str) -> bool {
        self.entries
            .get(name)
            .map(|e| e.exposed_tools.is_empty() || e.exposed_tools.iter().any(|t| t == tool))
            .unwrap_or(false)
    }

    pub fn list(&self) -> Vec<&ServerVisibility> {
        self.entries.values().collect()
    }

    /// Register a server for visibility tracking and persist the new entry.
    /// Registering an already-known server is a no-op (and does not rewrite
    /// the file), so existing visibility/exposed-tool state is preserved.
    /// When the persist file was corrupt on load, newly registered servers
    /// default to Private and the corrupt file is not overwritten.
    pub fn register(&mut self, name: String) {
        if !self.entries.contains_key(&name) {
            let mut entry = ServerVisibility::new(name.clone());
            if self.corrupt_on_load {
                entry.visibility = Visibility::Private;
            }
            self.entries.insert(name, entry);
            if !self.corrupt_on_load {
                let _ = self.save();
            }
        }
    }
}

impl Default for VisibilityManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vikram-mcp-visibility-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("visibility.json")
    }

    #[test]
    fn set_persist_path_preserves_private_and_fails_closed_on_corrupt_file() {
        let path = temp_path("corrupt-set");
        std::fs::write(&path, "{not valid json").expect("write corrupt file");

        let mut vm = VisibilityManager::new();
        vm.set_visibility("secret-db", Visibility::Private);
        vm.set_persist_path(path.clone());

        assert!(vm.is_corrupt());
        assert!(
            !vm.is_public("secret-db"),
            "existing Private entry must be preserved"
        );
        vm.register("newly-discovered".into());
        assert!(
            !vm.is_public("newly-discovered"),
            "newly registered server must fail closed when visibility file is corrupt"
        );
        assert!(
            vm.save().is_err(),
            "save must refuse to overwrite a corrupt visibility file"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("corrupt file untouched"),
            "{not valid json"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn with_persist_path_fails_closed_on_corrupt_file() {
        let path = temp_path("corrupt-with");
        std::fs::write(&path, "not-json").expect("write corrupt file");

        let mut vm = VisibilityManager::with_persist_path(path.clone());
        assert!(vm.is_corrupt());
        vm.register("srv".into());
        assert!(
            !vm.is_public("srv"),
            "register after corrupt load must not expose server as Public"
        );
        assert!(vm.save().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not-json");
        let _ = std::fs::remove_file(&path);
    }
}
