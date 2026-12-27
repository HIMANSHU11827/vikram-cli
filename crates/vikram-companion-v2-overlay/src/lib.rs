//! `vikram-companion-v2-overlay`: Pure-Rust Wayland layer-shell host for Vikram Companion v2.

#![forbid(unsafe_code)]

pub mod sse;
pub mod state;
#[cfg(target_os = "linux")]
pub mod wayland;

use std::process::ExitCode;
use std::time::Duration;
use vikram_companion_v2::theme::{BodyForm, Look, PlacementMode};

pub fn run_cli<I: Iterator<Item = String>>(args: I) -> ExitCode {
    let mut mode = PlacementMode::Cursor;
    let mut form = BodyForm::Sphere;
    let mut look = Look::Vikram;
    let mut gateway_v2: Option<String> = std::env::var("VIKRAM_GATEWAY_URL").ok();
    let mut exit_after: Option<Duration> = None;

    let argv: Vec<String> = args.collect();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "vikram-companion-v2-overlay [--mode cursor|docked|notch|both|sidebar] [--form sphere|blob|cursor|hologram] [--look NAME] [--gateway-v2 URL] [--exit-after-secs N]"
                );
                return ExitCode::SUCCESS;
            }
            "--mode" => {
                i += 1;
                if let Some(v) = argv.get(i).and_then(|s| PlacementMode::parse(s)) {
                    mode = v;
                }
            }
            "--form" => {
                i += 1;
                if let Some(v) = argv.get(i).and_then(|s| BodyForm::parse(s)) {
                    form = v;
                }
            }
            "--look" => {
                i += 1;
                if let Some(v) = argv.get(i).and_then(|s| Look::parse(s)) {
                    look = v;
                }
            }
            "--gateway-v2" => {
                if let Some(next) = argv.get(i + 1).filter(|s| !s.starts_with('-')) {
                    i += 1;
                    gateway_v2 = Some(next.clone());
                } else {
                    gateway_v2 = Some("http://127.0.0.1:4096/v2/events".to_owned());
                }
            }
            "--exit-after-secs" => {
                i += 1;
                if let Some(secs) = argv.get(i).and_then(|s| s.parse::<f64>().ok())
                    && secs.is_finite()
                    && secs >= 0.0
                {
                    exit_after = Duration::try_from_secs_f64(secs).ok();
                }
            }
            _ => {}
        }
        i += 1;
    }

    let token = std::env::var("VIKRAM_GATEWAY_TOKEN")
        .ok()
        .or_else(|| std::env::var("VIKRAM_LINK_TOKEN").ok());

    #[cfg(target_os = "linux")]
    {
        let spec = wayland::LaunchSpec {
            mode,
            form,
            look,
            gateway_v2,
            token,
            exit_after,
        };
        match wayland::run(spec) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("vikram-companion-v2-overlay: {err}");
                ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (mode, form, look, gateway_v2, token, exit_after);
        eprintln!("vikram-companion-v2-overlay requires Linux Wayland");
        ExitCode::FAILURE
    }
}
