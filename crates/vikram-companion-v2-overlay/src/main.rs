use std::process::ExitCode;

fn main() -> ExitCode {
    vikram_companion_v2_overlay::run_cli(std::env::args().skip(1))
}
