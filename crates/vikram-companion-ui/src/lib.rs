//! Loom: the desktop companion UI for Vikram.
//!
//! Pure core (model, reducer, gateway protocol helpers, CLI parsing, JSON bridge) plus a
//! GTK4 + WebKitGTK 6.0 + gtk4-layer-shell host that renders the HTML/CSS/JS UI in a
//! transparent `wlr-layer-shell` overlay surface.

#![forbid(unsafe_code)]

pub mod bridge;
pub mod cli;
pub mod events;
pub mod gateway;
pub mod geom;
pub mod host;
pub mod input;
pub mod model;
pub mod reducer;
