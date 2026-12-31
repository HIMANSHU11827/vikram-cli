//! Core async tools, fail-closed Bash AST, `<1ms` Code Mode, and capability-sandboxed
//! `wasmi` 6-hook plugins for Vikram.

pub mod approved_targets;
pub mod atspi_elements;
pub mod bash_ast;
pub mod browser;
pub mod checkpoint;
pub mod codeindex;
pub mod codemode;
pub mod computer;
pub mod db;
pub mod doc;
pub mod frame_ring;
pub mod fs;
pub mod git;
pub mod git_snapshot;
pub mod hands_guard;
pub mod instant;
pub mod lsp;
pub mod marks;
pub mod media;
pub mod output;
pub mod pilot;
pub mod plugin_v2;
pub mod plugins;
pub mod pointing;
pub mod process;
pub mod protected_paths;
pub mod search;
pub mod session_search;
pub mod shell;
pub mod skill_create;
pub mod skill_delete;
pub mod skill_learning;
pub mod system;
pub mod tickets;
pub mod time;
pub mod verify;
pub mod viewport;
pub mod web;

pub use approved_targets::ApprovedWriteTarget;
pub use atspi_elements::{
    CachedElementSnapshot, ELEMENT_SNAPSHOT_MAX_AGE_MS, ElementError, ElementInfo,
    ElementResolveError, ElementSnapshot, FetchOptions, LookupOutcome, MAX_ITEMS_CAP,
    MAX_TOTAL_TEXT_CHARS, MAX_TREE_NODES,
};
pub use bash_ast::{
    BashVerdict, PROTECTED_SUBPATHS, analyze_command, is_protected_path,
    looks_like_passing_test_command,
};
pub use browser::{
    BrowserClickTool, BrowserCloseTool, BrowserConsoleTool, BrowserDomTool, BrowserEvalTool,
    BrowserLinksTool, BrowserManager, BrowserNavigateTool, BrowserScreenshotTool,
    BrowserScrollTool, BrowserStreamTool, BrowserTabsTool, BrowserTextTool, BrowserTypeTool,
    discover_browser_binary,
};
pub use checkpoint::{
    CheckpointListTool, CheckpointRestoreTool, FileCheckpointRecord, list_checkpoints,
    restore_checkpoint,
};
pub use codeindex::{CodeOutlineTool, CodeReferencesTool, CodeRepoMapTool, CodeSymbolsTool};
pub use codemode::{CodeCallSpec, CodeExecuteTool, TransformSpec};
pub use computer::{
    CalmClickGuard, ComputerClickTool, ComputerControlMode, ComputerControlTool,
    ComputerController, ComputerElementsTool, ComputerFocusTool, ComputerGuideTool,
    ComputerKeyTool, ComputerPilotTool, ComputerScreenshotTool, ComputerScrollTool,
    ComputerTypeTool, ComputerWindowsTool, DEFAULT_CALM_PRE_CLICK_MS, GuideOverlayShape,
    GuideOverlayState, MAX_CALM_WAIT_MS,
};
pub use db::{DbQueryTool, DbTablesTool};
pub use doc::DocReadTool;
pub use ed25519_dalek::{SigningKey, VerifyingKey};
pub use frame_ring::{
    ChangeGate, DEFAULT_CHANGE_GATE_THRESHOLD, DEFAULT_FRAME_RING_CAPACITY, DEFAULT_HEARTBEAT_MS,
    DEFAULT_THUMB_HEIGHT, DEFAULT_THUMB_WIDTH, FrameGateVerdict, FrameRing, ScreenFrame,
    diff_score_luma, downsample_rgba_to_luma, downsample_rgba_to_luma_96x60,
};
pub use fs::{
    FsCopyTool, FsDeleteTool, FsEditTool, FsListTool, FsMoveTool, FsPatchTool, FsReadTool,
    FsStatTool, FsWriteTool,
};
pub use git::{
    GitBranchTool, GitCheckoutTool, GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool,
};
pub use git_snapshot::{capture_workspace_tree, diff_workspace_trees, restore_workspace_tree};
pub use hands_guard::{
    credential_field_hint, credential_input_context_reason, hands_off_app, is_risky_click_label,
    sensitive_app_window_reason,
};
pub use instant::{
    DEFAULT_SCROLL_NOTCHES, InstantAction, InstantOutcome, MAX_OPEN_APP_CHARS, MAX_OPEN_URL_CHARS,
    MAX_SCROLL_NOTCHES, MAX_SCROLL_PAGES, OpenTarget, ScrollAmount, ScrollDirection,
    execute_instant_action, execute_instant_reply, instant_dispatch_target, parse_instant_command,
};
pub use lsp::{LspDefinitionTool, LspDiagnosticsTool, LspHoverTool, LspManager, LspReferencesTool};
pub use marks::{MarkShape, describe_marks, place_of, shape_of};
pub use media::{
    MediaPlayTool, MediaPlayerManager, MediaProbeTool, MediaStatusTool, MediaStopTool,
};
pub use output::{OutputReadTool, PlanStepInput, PlanUpdateTool};
pub use pilot::{
    ACTION_AUDIT_CAP, ActionAuditEntry, DEFAULT_PILOT_MAX_STEPS, MAX_IDENTICAL_ACTIONS,
    MAX_PILOT_STEPS, PilotError, PilotSession, PilotStatus, PilotStatusView,
};
pub use plugin_v2::{
    AgentRegistration, CommandRegistration, ConfigKeyRegistration, PluginRegistrations, PluginTool,
    PluginV2, SkillRegistration, ToolRegistration, collect_plugin_tools,
};
pub use plugins::{
    HookDecision, HookExecutionResult, HookPoint6, HookPoint27, LoadedPlugin, PluginCapabilities,
    PluginCatalog, PluginError, PluginManifest, SkillDocument, SkillLoader, SkillSummary,
    WasmPluginHost, canonical_signing_bytes, is_valid_plugin_name, sha256_hex, sign_manifest,
    verify_manifest,
};
pub use pointing::{PointScale, ShotMap, shot_fits, shot_units, snap_rect};
pub use process::{
    ProcessKillTool, ProcessListTool, ProcessManager, ProcessReadTool, ProcessSpawnTool,
    ProcessWriteTool,
};
pub use search::{SearchGlobTool, SearchGrepTool};
pub use session_search::SessionSearchTool;
pub use shell::ShellRunTool;
pub use skill_create::SkillCreateTool;
pub use skill_delete::SkillDeleteTool;
pub use system::SystemInfoTool;
pub use tickets::{
    TicketComment, TicketCommentTool, TicketCreateTool, TicketDeleteTool, TicketListTool,
    TicketUpdateTool, WorkspaceTicket,
};
pub use time::TimeNowTool;
pub use verify::VerifyRunTool;
pub use viewport::{
    VIEWPORT_HEIGHT, VIEWPORT_WIDTH, decode_png_to_viewport_rgb, publish_viewport_closed,
    publish_viewport_frame,
};
pub use web::{WebFetchTool, WebSearchTool, validate_public_url};

use std::sync::Arc;
use vikram_kernel::EventBus;
use vikram_loop::ToolRegistry;
use vikram_sandbox::SandboxProfile;

/// Registers all core workspace tools on `registry` without a live viewport event bus.
pub fn register_core_tools(
    registry: &ToolRegistry,
    allow_code_mode: bool,
    sandbox_profile: SandboxProfile,
) {
    register_core_tools_with_bus(registry, allow_code_mode, sandbox_profile, None);
}

/// Registers all core workspace tools on `registry`, optionally streaming live
/// browser & desktop viewport frames onto `bus`.
pub fn register_core_tools_with_bus(
    registry: &ToolRegistry,
    allow_code_mode: bool,
    sandbox_profile: SandboxProfile,
    bus: Option<EventBus>,
) {
    let _ = register_core_tools_with_handles(registry, allow_code_mode, sandbox_profile, bus);
}

/// Registers all core workspace tools on `registry` and returns the shared [`ProcessManager`].
pub fn register_core_tools_with_handles(
    registry: &ToolRegistry,
    allow_code_mode: bool,
    sandbox_profile: SandboxProfile,
    bus: Option<EventBus>,
) -> Arc<ProcessManager> {
    let proc_mgr = Arc::new(ProcessManager::new(sandbox_profile));

    registry.register_core(Arc::new(FsReadTool));
    registry.register_core(Arc::new(FsWriteTool));
    registry.register_core(Arc::new(FsEditTool));
    registry.register_core(Arc::new(FsPatchTool));
    registry.register_core(Arc::new(FsListTool));
    registry.register_core(Arc::new(FsDeleteTool));
    registry.register_core(Arc::new(FsMoveTool));
    registry.register_core(Arc::new(FsCopyTool));
    registry.register_core(Arc::new(FsStatTool));
    registry.register_core(Arc::new(SearchGlobTool));
    registry.register_core(Arc::new(SearchGrepTool));
    registry.register_core(Arc::new(ShellRunTool::with_process_manager(
        sandbox_profile,
        Arc::clone(&proc_mgr),
    )));
    registry.register_core(Arc::new(OutputReadTool));
    registry.register_core(Arc::new(PlanUpdateTool));
    registry.register_core(Arc::new(GitStatusTool::new(sandbox_profile)));
    registry.register_core(Arc::new(GitDiffTool::new(sandbox_profile)));
    registry.register_core(Arc::new(GitLogTool::new(sandbox_profile)));
    registry.register_core(Arc::new(GitBranchTool::new(sandbox_profile)));
    registry.register_core(Arc::new(GitCommitTool::new(sandbox_profile)));
    registry.register_core(Arc::new(GitCheckoutTool::new(sandbox_profile)));
    registry.register_core(Arc::new(TimeNowTool));
    registry.register_core(Arc::new(WebFetchTool::default()));
    registry.register_core(Arc::new(WebSearchTool::default()));
    registry.register_core(Arc::new(CheckpointListTool));
    registry.register_core(Arc::new(CheckpointRestoreTool));
    registry.register_core(Arc::new(SessionSearchTool));
    registry.register_core(Arc::new(CodeSymbolsTool));
    registry.register_core(Arc::new(CodeOutlineTool));
    registry.register_core(Arc::new(CodeReferencesTool));
    registry.register_core(Arc::new(CodeRepoMapTool));
    registry.register_core(Arc::new(SystemInfoTool));

    registry.register_core(Arc::new(ProcessSpawnTool::new(Arc::clone(&proc_mgr))));
    registry.register_core(Arc::new(ProcessReadTool::new(Arc::clone(&proc_mgr))));
    registry.register_core(Arc::new(ProcessWriteTool::new(Arc::clone(&proc_mgr))));
    registry.register_core(Arc::new(ProcessListTool::new(Arc::clone(&proc_mgr))));
    registry.register_core(Arc::new(ProcessKillTool::new(Arc::clone(&proc_mgr))));

    let browser_mgr = Arc::new(BrowserManager::new(bus.clone()));
    registry.register_core(Arc::new(BrowserNavigateTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserClickTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserTypeTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserScreenshotTool::new(Arc::clone(
        &browser_mgr,
    ))));
    registry.register_core(Arc::new(BrowserEvalTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserScrollTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserTextTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserLinksTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserDomTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserTabsTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserConsoleTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserStreamTool::new(Arc::clone(&browser_mgr))));
    registry.register_core(Arc::new(BrowserCloseTool::new(browser_mgr)));

    let computer_ctrl = Arc::new(ComputerController::new(bus));
    registry.register_core(Arc::new(ComputerScreenshotTool::new(Arc::clone(
        &computer_ctrl,
    ))));
    registry.register_core(Arc::new(ComputerWindowsTool::new(Arc::clone(
        &computer_ctrl,
    ))));
    registry.register_core(Arc::new(ComputerElementsTool::new(Arc::clone(
        &computer_ctrl,
    ))));
    registry.register_core(Arc::new(ComputerFocusTool::new(Arc::clone(&computer_ctrl))));
    registry.register_core(Arc::new(ComputerClickTool::new(Arc::clone(&computer_ctrl))));
    registry.register_core(Arc::new(ComputerTypeTool::new(Arc::clone(&computer_ctrl))));
    registry.register_core(Arc::new(ComputerKeyTool::new(Arc::clone(&computer_ctrl))));
    registry.register_core(Arc::new(ComputerGuideTool::new(Arc::clone(&computer_ctrl))));
    registry.register_core(Arc::new(ComputerControlTool::new(Arc::clone(
        &computer_ctrl,
    ))));
    registry.register_core(Arc::new(ComputerPilotTool::new(Arc::clone(&computer_ctrl))));
    registry.register_core(Arc::new(ComputerScrollTool::new(computer_ctrl)));

    let lsp_mgr = Arc::new(LspManager::new(sandbox_profile));
    registry.register_core(Arc::new(LspDiagnosticsTool::new(Arc::clone(&lsp_mgr))));
    registry.register_core(Arc::new(LspDefinitionTool::new(Arc::clone(&lsp_mgr))));
    registry.register_core(Arc::new(LspHoverTool::new(Arc::clone(&lsp_mgr))));
    registry.register_core(Arc::new(LspReferencesTool::new(lsp_mgr)));

    registry.register_core(Arc::new(DbTablesTool));
    registry.register_core(Arc::new(DbQueryTool));

    registry.register_core(Arc::new(TicketCreateTool));
    registry.register_core(Arc::new(TicketListTool));
    registry.register_core(Arc::new(TicketUpdateTool));
    registry.register_core(Arc::new(TicketCommentTool));
    registry.register_core(Arc::new(TicketDeleteTool));

    registry.register_core(Arc::new(DocReadTool::new(sandbox_profile)));

    let media_mgr = Arc::new(MediaPlayerManager::default());
    registry.register_core(Arc::new(MediaPlayTool::new(Arc::clone(&media_mgr))));
    registry.register_core(Arc::new(MediaStopTool::new(Arc::clone(&media_mgr))));
    registry.register_core(Arc::new(MediaStatusTool::new(media_mgr)));
    registry.register_core(Arc::new(MediaProbeTool));

    registry.register_core(Arc::new(SkillCreateTool));
    registry.register_core(Arc::new(SkillDeleteTool));

    registry.register_core(Arc::new(VerifyRunTool::new(sandbox_profile)));

    if allow_code_mode {
        registry.register_core(Arc::new(CodeExecuteTool::new(registry.clone())));
    }

    proc_mgr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_core_tools_registers_all_80_tools() {
        let registry = ToolRegistry::new();
        let _proc_mgr =
            register_core_tools_with_handles(&registry, true, SandboxProfile::Off, None);

        let specs = registry.core_tool_specs();
        assert_eq!(specs.len(), 80);

        for name in [
            "browser.scroll",
            "browser.stream",
            "browser.text",
            "browser.links",
            "browser.dom",
            "browser.tabs",
            "browser.console",
            "computer.elements",
            "computer.focus",
            "computer.guide",
            "computer.control",
            "computer.pilot",
            "fs.copy",
            "fs.stat",
            "git.checkout",
            "media.probe",
            "skill.create",
            "skill.delete",
            "ticket.delete",
        ] {
            assert!(
                registry.get(name).is_some(),
                "expected `{name}` to be registered"
            );
        }
    }
}
