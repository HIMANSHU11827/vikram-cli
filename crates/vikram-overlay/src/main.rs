use std::process::ExitCode;

fn main() -> ExitCode {
    vikram_overlay::run_cli(std::env::args().skip(1))
}
