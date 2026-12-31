use std::process::ExitCode;

fn main() -> ExitCode {
    ExitCode::from(vikram_companion_ui::cli::run() as u8)
}
