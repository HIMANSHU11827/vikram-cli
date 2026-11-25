//! `vikram-companion-overlay` — the desktop presence, as a command.

use std::process::ExitCode;
use std::time::Instant;

use vikram_companion_overlay::{args, sphere_radius, window_side};

fn main() -> ExitCode {
    let parsed = match args::parse(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("vikram-companion-overlay: {error}");
            eprintln!("{}", args::USAGE);
            return ExitCode::from(2);
        }
    };
    if parsed.help {
        println!("{}", args::USAGE);
        return ExitCode::SUCCESS;
    }

    let (panel_width, panel_height) =
        vikram_companion_overlay::panel::panel_size(window_side(parsed.unit, parsed.size));
    // The endpoint, never its query: the URL may carry the link token.
    let feed = match parsed.connect.as_deref() {
        Some(url) => vikram_companion_overlay::bridge::redact_url(url),
        None => "idle".to_string(),
    };
    eprintln!(
        "vikram-companion-overlay: mode={} entrance={} sphere={}x{} panel={}x{} unit={} radius={:.1} feed={}",
        parsed.mode,
        parsed.entrance,
        window_side(parsed.unit, parsed.size),
        window_side(parsed.unit, parsed.size),
        panel_width,
        panel_height,
        parsed.unit,
        sphere_radius(parsed.unit),
        feed,
    );

    #[cfg(target_os = "linux")]
    {
        // This command has no runtime of its own, so a bus to forward is not something it can
        // offer: `--connect` is the only feed it can follow. Without one the channel's sender is
        // already gone, which is the honest "no feed" and says so once.
        let source = match parsed.connect.as_deref() {
            Some(url) => vikram_companion_overlay::surface::Source::Link(url.to_owned()),
            None => {
                let (_no_producer, receiver) = std::sync::mpsc::channel();
                vikram_companion_overlay::surface::Source::Channel(receiver)
            }
        };
        let spec = vikram_companion_overlay::surface::Spec {
            mode: parsed.mode,
            source,
            exit_after: parsed.exit_after,
            entrance: parsed.entrance,
            unit: parsed.unit,
            size: parsed.size,
            reset_pin: parsed.reset_pin,
            auto_hide: parsed.auto_hide,
        };
        let started = Instant::now();
        match vikram_companion_overlay::surface::run(spec) {
            Ok(report) => {
                let rate = report.frames as f64 / started.elapsed().as_secs_f64().max(0.001);
                let pin = match report.pinned {
                    Some(centre) => format!("pinned at {:.0},{:.0}", centre.x, centre.y),
                    None => "no pin".to_string(),
                };
                eprintln!(
                    "vikram-companion-overlay: {} frames ({rate:.0} fps), {} dropped, {} window at \
                     {:.0},{:.0} ({:.0}x{:.0}) on {}, cursor {:?}, {pin}",
                    report.frames,
                    report.cache_misses,
                    report.mode,
                    report.window.x,
                    report.window.y,
                    report.window.w,
                    report.window.h,
                    report.output,
                    report.cursor,
                );
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("vikram-companion-overlay: {error}");
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        eprintln!(
            "vikram-companion-overlay: this host is not Linux, and the overlay is a wlroots \
             layer-shell surface; nothing was drawn"
        );
        ExitCode::FAILURE
    }
}
