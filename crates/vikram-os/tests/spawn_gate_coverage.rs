//! Invariant: every function that creates a process in the agent-facing crates routes that spawn
//! through the confinement gate (`Sandbox::wrap_command_enforced` / `require_enforced`).
//!
//! The scan is **function-level**, not file-level: a file with one gated and one ungated spawner
//! fails. Gating through a helper is allowed, because the helper's own body is scanned too, so an
//! ungated helper is still reported.
//!
//! `PENDING_GATE` records known debt as `path::function` with the reason. An entry goes stale — and
//! the test fails — as soon as the function is gated, renamed, or removed, so the debt list cannot
//! rot silently.
//!
//! The second invariant is stdio order: wrapping rebuilds the `Command`, so `stdin`/`stdout`/
//! `stderr` configured *before* the gate are dropped and the child inherits the runtime's
//! descriptors. That is how a wrapped `unzip` returned zero bytes with a success status, and how
//! a wrapped MCP server would talk to the terminal instead of its pipe. Stdio must follow the
//! wrap in the same function.
//!
//! Scope is the crates the v2 binary links. `vikram-runtime` is the v1 runtime and is intentionally
//! not scanned here.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::LineColumn;
use syn::spanned::Spanned;

const SCANNED_CRATES: &[&str] = &["vikram-tools", "vikram-mcp", "vikram-hive", "vikram-os"];

/// Markers proving a body passed the gate. Keep in sync with `vikram-sandbox`.
const GATE_MARKERS: &[&str] = &["wrap_command_enforced(", "require_enforced("];

/// Every `Command::new(...)` form (`std::process::`, `tokio::process::`, aliased `StdCommand::new`)
/// contains this substring.
const SPAWN_MARKER: &str = "Command::new(";

/// Functions that spawn without the gate, with the reason. Removing an entry requires gating the
/// function.
const PENDING_GATE: &[(&str, &str)] = &[
    (
        "crates/vikram-hive/src/integrator.rs::CommandWorkspaceCheck::verify",
        "hive runs integrator checks without a sandbox handle",
    ),
    (
        "crates/vikram-hive/src/worktree.rs::GitWorktreeManager::delete_branch_if_exists",
        "hive crate has no sandbox handle yet",
    ),
    (
        "crates/vikram-hive/src/worktree.rs::run_git",
        "hive crate has no sandbox handle yet",
    ),
    (
        "crates/vikram-hive/src/worktree.rs::git_config_present",
        "hive crate has no sandbox handle yet",
    ),
    (
        "crates/vikram-mcp/src/client.rs::establish",
        "stdio servers spawn from config before a session sandbox exists",
    ),
    (
        "crates/vikram-os/src/commands.rs::web",
        "xdg-open opens the host browser; sandbox rules cannot bind the display/DBus session",
    ),
    (
        "crates/vikram-tools/src/browser.rs::spawn_browser_session",
        "Chromium needs the host display/DBus session; SandboxRules cannot bind those sockets yet",
    ),
    (
        "crates/vikram-tools/src/computer.rs::run_helper_with_limit",
        "input automation needs X11/Wayland session sockets",
    ),
    (
        "crates/vikram-tools/src/lsp.rs::LspClient::spawn_and_initialize",
        "sandbox profile not threaded into LspManager yet",
    ),
    (
        "crates/vikram-tools/src/media.rs::run_command_capture",
        "ffmpeg needs display and audio session access",
    ),
    (
        "crates/vikram-tools/src/media.rs::spawn_mpv",
        "mpv needs display and audio session access",
    ),
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/<name> layout")
        .to_path_buf()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn relative(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn is_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && matches!(&attr.meta, syn::Meta::List(list) if list.tokens.to_string().contains("test"))
    })
}

fn line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (idx, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn offset(source: &str, starts: &[usize], at: LineColumn) -> usize {
    let base = starts
        .get(at.line.saturating_sub(1))
        .copied()
        .unwrap_or(source.len());
    (base + at.column).min(source.len())
}

fn body_text<'a>(source: &'a str, starts: &[usize], block: &syn::Block) -> &'a str {
    let span = block.span();
    let start = offset(source, starts, span.start());
    let end = offset(source, starts, span.end());
    source.get(start..end).unwrap_or_default()
}

fn self_ty_name(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(path) => path
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string())
            .unwrap_or_else(|| "impl".to_owned()),
        _ => "impl".to_owned(),
    }
}

struct FnInfo {
    label: String,
    gated: bool,
    /// The stdio method configured before the wrap, if any.
    stdio_before_wrap: Option<&'static str>,
}

const STDIO_MARKERS: &[&str] = &[".stdin(", ".stdout(", ".stderr("];

fn collect_block(
    label: String,
    block: &syn::Block,
    source: &str,
    starts: &[usize],
    out: &mut Vec<FnInfo>,
) {
    let body = body_text(source, starts, block);
    if !body.contains(SPAWN_MARKER) {
        return;
    }
    let gated = GATE_MARKERS.iter().any(|marker| body.contains(marker));
    let stdio_before_wrap = body.find("wrap_command").and_then(|wrap| {
        let head = body.get(..wrap).unwrap_or_default();
        STDIO_MARKERS
            .iter()
            .filter_map(|marker| head.find(marker).map(|at| (*marker, at)))
            .min_by_key(|(_, at)| *at)
            .map(|(marker, _)| marker)
    });
    out.push(FnInfo {
        label,
        gated,
        stdio_before_wrap,
    });
}

fn walk_items(items: &[syn::Item], source: &str, starts: &[usize], out: &mut Vec<FnInfo>) {
    for item in items {
        match item {
            syn::Item::Fn(function) => {
                if is_test(&function.attrs) {
                    continue;
                }
                collect_block(
                    function.sig.ident.to_string(),
                    &function.block,
                    source,
                    starts,
                    out,
                );
            }
            syn::Item::Mod(module) => {
                if is_test(&module.attrs) {
                    continue;
                }
                if let Some((_, inner)) = &module.content {
                    walk_items(inner, source, starts, out);
                }
            }
            syn::Item::Impl(block) => {
                if is_test(&block.attrs) {
                    continue;
                }
                let ty = self_ty_name(&block.self_ty);
                for member in &block.items {
                    if let syn::ImplItem::Fn(function) = member {
                        if is_test(&function.attrs) {
                            continue;
                        }
                        collect_block(
                            format!("{ty}::{}", function.sig.ident),
                            &function.block,
                            source,
                            starts,
                            out,
                        );
                    }
                }
            }
            syn::Item::Trait(item) => {
                if is_test(&item.attrs) {
                    continue;
                }
                let ty = item.ident.to_string();
                for member in &item.items {
                    if let syn::TraitItem::Fn(function) = member
                        && let Some(body) = &function.default
                    {
                        collect_block(
                            format!("{ty}::{}", function.sig.ident),
                            body,
                            source,
                            starts,
                            out,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

/// Every spawning function in the scanned crates, keyed `path::label`.
fn scanned_functions() -> Vec<(String, FnInfo)> {
    let root = repo_root();
    let mut files = Vec::new();
    for krate in SCANNED_CRATES {
        rust_files(&root.join("crates").join(krate).join("src"), &mut files);
    }
    files.sort();

    let mut scanned = Vec::new();
    for path in &files {
        let source = fs::read_to_string(path).unwrap_or_default();
        if !source.contains(SPAWN_MARKER) {
            continue;
        }
        let file = syn::parse_file(&source)
            .unwrap_or_else(|err| panic!("cannot parse {}: {err}", path.display()));
        let starts = line_starts(&source);
        let mut functions = Vec::new();
        walk_items(&file.items, &source, &starts, &mut functions);
        let file = relative(path, &root);
        for function in functions {
            let key = format!("{file}::{}", function.label);
            scanned.push((key, function));
        }
    }
    scanned
}

#[test]
fn every_spawn_site_passes_through_the_confinement_gate() {
    let spawners: Vec<String> = scanned_functions()
        .into_iter()
        .filter(|(_, function)| !function.gated)
        .map(|(key, _)| key)
        .collect();
    let pending: BTreeSet<&str> = PENDING_GATE.iter().map(|(key, _)| *key).collect();

    let unexpected: Vec<&String> = spawners
        .iter()
        .filter(|key| !pending.contains(key.as_str()))
        .collect();
    assert!(
        unexpected.is_empty(),
        "ungated spawn sites — route them through Sandbox::wrap_command_enforced, or add a \
         documented PENDING_GATE entry:\n{}",
        unexpected
            .iter()
            .map(|key| format!("  {key}"))
            .collect::<Vec<_>>()
            .join("\n")
    );

    let stale: Vec<&str> = pending
        .iter()
        .copied()
        .filter(|key| !spawners.iter().any(|spawner| spawner == key))
        .collect();
    assert!(
        stale.is_empty(),
        "PENDING_GATE entries are stale (function gated, renamed, removed, or label drift) — \
         remove or fix them:\n{}",
        stale
            .iter()
            .map(|key| format!("  {key}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// Wrapping rebuilds the command, and `Command` has no stdio getter, so pipes configured before
/// the gate are silently dropped: the child inherits the runtime's descriptors instead. That
/// produced a wrapped `unzip` that exited 0 with an empty capture, and would have made a wrapped
/// MCP server speak to the terminal rather than its JSON-RPC pipe.
#[test]
fn every_wrapped_command_configures_stdio_after_the_wrap() {
    let offenders: Vec<String> = scanned_functions()
        .into_iter()
        .filter_map(|(key, function)| {
            function
                .stdio_before_wrap
                .map(|marker| format!("  {key} — `{marker}` before the wrap"))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "stdio is configured before `wrap_command*`, so the wrapping will drop it — move the \
         `stdin`/`stdout`/`stderr` calls after the gate:\n{}",
        offenders.join("\n")
    );
}
