//! The VIKRAM host.
//!
//! The kernel decides *whether* an effect may run; this crate supplies the things the kernel is
//! deliberately ignorant of: where sessions live, which model answers, which tools exist, which
//! MCP servers and plugins are configured, and how observations reach a connected interface.
//!
//! Nothing here formats terminal output. The TUI is one subscriber among possible others.

/// A rustls client config rooted at Mozilla's CAs via webpki anchors. Handed to reqwest through
/// `use_preconfigured_tls`, it bypasses `rustls-platform-verifier` — which panics on
/// Android/Termux because it expects a JVM — and behaves identically on every platform.
pub(crate) fn tls_config() -> rustls::ClientConfig {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

pub mod anthropic;
pub mod bots;
pub mod browser;
pub mod bus;
pub mod checkpoint;
pub(crate) mod claims;
pub mod compaction;
pub mod computer;
pub mod config;
pub mod config_jsonc;
pub mod config_layers;
pub mod config_schema;
pub(crate) mod config_surface;
pub mod config_variable;
pub mod consolidation;
pub mod context;
pub mod context_engine;
pub mod custom_commands;
pub mod delegation_graph;
pub mod dialectic;
pub mod embed;
pub mod error;
pub(crate) mod exec_scope;
pub mod hive_chat;
pub mod learning;
pub mod lsp;
pub mod mcp;
pub mod memory;
pub mod memory_files;
pub mod memory_provider;
pub mod openai;
pub mod orchestrator;
pub mod pipeline;
pub mod plugins;
pub mod provider;
pub mod providers;
pub mod pty;
pub mod redact;
pub mod rules;
pub mod runtime;
pub use vikram_sandbox as sandbox;
pub mod hive_roster;
pub mod hooks;
pub mod instructions;
pub mod search;
pub mod session;
pub mod skills;
pub mod spill;
pub mod tickets;
pub mod titling;
pub mod tools;
pub mod turn;
pub mod types;
pub mod verification;
pub(crate) mod worker_store;
pub mod workspace;

pub use bots::{BotManager, ManagedBot, TaskManager};
pub use bus::EventBus;
pub use compaction::{
    COMPACTION_FOLDED_KEY, COMPACTION_SUMMARY_KEY, COMPACTION_THROUGH_KEY, CompactionPolicy,
    CompactionReport, compact, delegation_answer, delegation_brief, digest_tool_output,
    is_compaction_summary, project_from_journal, should_compact,
};
pub use config::{
    Config, FallbackEndpoint, McpConfig, McpServerConfig, SearchBackend, SearchConfig,
    WebSearchConfig, WebSearchSelection, database_path, vikram_home,
};
pub use context::{ContextBundle, ContextLoader};
pub use context_engine::*;
pub use dialectic::{DialecticConfig, DialecticEngine, Insight, InsightKind};
pub use error::{Result, RuntimeError};
pub use hive_chat::HiveManager;
pub use hive_roster::{HiveRoster, HiveRosterManager};
pub use hooks::{Hook, HookContext, HookEffect, HookOutcome, HookPoint, HookRegistry, HookRule};
pub use instructions::{
    ConfiguredInstruction, load_configured_instructions, load_configured_instructions_for,
};
pub use learning::{LearningAuditEntry, LearningManager, LearningPolicy, LearningProposal};
pub use lsp::{LspClient, LspError, LspPool, ServerCommand};
pub use mcp::McpRegistry;
pub use memory::{HybridOptions, HybridWeights, MemoryStore, ScoredMemory};
pub use memory_provider::{BuiltInMemoryProvider, MemoryProvider, MemoryProviderManager};
pub use orchestrator::{
    AttemptOutcome, WorkerBrief, WorkerId, WorkerRecord, WorkerRegistry, WorkerStatus,
};
pub use plugins::PluginRegistry;
pub use provider::{CompletionRequest, Provider, ProviderEvent, ProviderStream, ToolSpec};
pub use providers::{PROVIDER_PRESETS, ProviderPreset, provider_preset};
pub use rules::RuleBook;
pub use runtime::{BotControl, PendingMessage, Runtime, RuntimeHandle};
pub use session::{QueuedFollowUp, SessionRuntime};
pub use skills::{Skill, SkillRegistry};
pub use tickets::TicketManager;
pub use tools::{Tool, ToolContext, ToolOutput, ToolRegistry};
pub use types::*;
pub use workspace::WorkspaceManager;
