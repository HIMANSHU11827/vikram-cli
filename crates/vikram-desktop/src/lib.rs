//! The native desktop surface for Vikram.
//!
//! The UI stays the terminal interface: a `vikram tui` child runs in a PTY and this crate
//! turns its bytes into a grid with `rio-vt`. The renderer draws the grid; this crate owns
//! the PTY, the terminal state, and the input encoding.

pub mod input;
pub mod pty;
pub mod session;
pub mod term;
#[cfg(feature = "desktop")]
pub mod window;

#[cfg(feature = "desktop")]
pub use window::run;

pub use input::{Key, Modifiers, MouseAction, MouseButton, encode_key, encode_mouse, encode_paste};
pub use pty::Pty;
pub use session::Session;
pub use term::{Cell, Screen, Terminal};
