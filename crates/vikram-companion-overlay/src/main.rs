//! `vikram-companion-overlay` — the desktop presence, as a command.

use std::process::ExitCode;

fn main() -> ExitCode {
    vikram_companion_overlay::run(std::env::args().skip(1))
}
