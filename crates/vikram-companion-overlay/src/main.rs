//! `vikram-companion-overlay` — the desktop presence, as a command.

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use vikram_companion_overlay::{args, sphere_radius, window_side};

/// Render the settled default state at the window's dimensions and write it as a P6 PPM. This is
/// the whole `--dump-frame` path: no display, no Wayland connection, no surface.
fn dump_default_frame(path: &Path, unit: f32, size: Option<u32>) -> std::io::Result<(u32, u32)> {
    let side = window_side(unit, size);
    let frame = vikram_companion::render(
        &vikram_companion::CompanionState::default(),
        side,
        side,
        unit,
    );
    frame.save_ppm(path)?;
    Ok((frame.width, frame.height))
}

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

    // `--dump-frame` is deliberately before every surface or feed path: it renders an in-memory
    // frame, writes it, and exits, so it works on a host with no compositor at all.
    if let Some(path) = parsed.dump_frame.as_deref() {
        return match dump_default_frame(path, parsed.unit, parsed.size) {
            Ok((width, height)) => {
                eprintln!(
                    "vikram-companion-overlay: wrote {} ({width}x{height}, P6)",
                    path.display()
                );
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!(
                    "vikram-companion-overlay: could not write {}: {error}",
                    path.display()
                );
                ExitCode::FAILURE
            }
        };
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
            // This binary owns no audio: no microphone, no speaker. The envelopes stay silent.
            voice: None,
            // No runtime in this binary either, so the face is read-only.
            control: None,
            capture: false,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dumping_a_default_frame_writes_a_p6_with_the_window_dimensions() {
        let path =
            std::env::temp_dir().join(format!("vikram-dump-frame-{}.ppm", std::process::id()));
        let (width, height) = dump_default_frame(&path, args::DEFAULT_UNIT, Some(64))
            .expect("the default frame is written");
        let saved = std::fs::read(&path).expect("the PPM exists");
        let _ = std::fs::remove_file(&path);

        let header = format!("P6\n{width} {height}\n255\n");
        assert_eq!(
            (width, height),
            (64, 64),
            "the explicit size is the frame size"
        );
        assert!(
            saved.starts_with(header.as_bytes()),
            "P6 header: {header:?}"
        );
        assert_eq!(
            saved.len(),
            header.len() + 64 * 64 * 3,
            "one RGB triple per pixel after the header"
        );
    }

    #[test]
    fn the_default_unit_sizes_the_dump_like_the_window() {
        let path =
            std::env::temp_dir().join(format!("vikram-dump-unit-{}.ppm", std::process::id()));
        let (width, height) = dump_default_frame(&path, args::DEFAULT_UNIT, None)
            .expect("the default frame is written");
        let _ = std::fs::remove_file(&path);
        let side = window_side(args::DEFAULT_UNIT, None);
        assert_eq!((width, height), (side, side));
    }
}
