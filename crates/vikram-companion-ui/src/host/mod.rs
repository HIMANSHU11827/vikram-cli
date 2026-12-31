//! GTK4 + WebKitGTK 6.0 + gtk4-layer-shell host for the Loom web UI.

pub mod gtk;
pub mod placement;

use crate::cli::RunConfig;

/// Fatal startup/runtime error with the process exit code it maps to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostError {
    pub code: i32,
    pub message: String,
}

impl HostError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub const LAYER_SHELL_MISSING_MESSAGE: &str = "Wayland compositor does not provide wlr-layer-shell; use Hyprland, Sway, niri, or another wlr-layer-shell compositor.";

/// Runs the companion UI until the user quits, `--exit-after-secs` elapses or the
/// compositor closes the surface.
pub fn run(config: &RunConfig) -> Result<(), HostError> {
    gtk::run(config)
}
