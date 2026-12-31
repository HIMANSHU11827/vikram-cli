//! `vikram`: unified runnable CLI and 4-Plane daemon binary for VIKRAM-OS v2.
//!
//! The crate exposes its building blocks (`app`, `memory_tools`, `runtime`, `render`, `verify`,
//! `commands`) so integration tests can drive the same wiring the binary uses.

pub mod app;
pub mod attach;
pub mod commands;
pub mod companion_activity;
pub mod companion_bootstrap;
pub mod companion_diagnostics;
pub mod companion_habits;
pub mod companion_live;
pub mod companion_prompt;
pub mod companion_sync;
pub mod companion_tools;
pub mod cron;
pub mod custom_agents;
pub mod custom_commands;
pub mod exit_policy;
pub mod extensions;
pub mod formatter;
pub mod mcp_client;
pub mod memory_tools;
pub mod profile;
pub mod reminder_scheduler;
pub mod render;
pub mod runtime;
pub mod settings;
pub mod skill_compile;
pub mod skills_service;
pub mod stream_json;
pub mod verify;

pub use app::VikramOsApp;
pub use memory_tools::{MemoryAssertTool, MemorySearchTool};
pub use runtime::{OsError, Result};
