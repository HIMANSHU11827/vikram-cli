//! The overlay as a callable command, shared by the standalone binary and `vikram`.

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use crate::{args, sphere_radius, window_side};

/// Render the settled default state at the window's dimensions and write it as a P6 PPM. This is
/// the whole `--dump-frame` path: no display, no Wayland connection, no surface. The requested
/// `form`/`body_size` are honoured so the preview shows the body that would be drawn; the
/// frame's dimensions still come from `window_side`, globe-sized either way.
fn dump_default_frame(
    path: &Path,
    unit: f32,
    size: Option<u32>,
    form: vikram_companion::Form,
    look: vikram_companion::Look,
    body_size: vikram_companion::Size,
) -> std::io::Result<(u32, u32)> {
    let side = window_side(unit, size);
    let state = vikram_companion::CompanionState {
        form,
        look,
        size: body_size,
        ..vikram_companion::CompanionState::default()
    };
    let frame = vikram_companion::render(&state, side, side, unit);
    frame.save_ppm(path)?;
    Ok((frame.width, frame.height))
}

pub fn run<I: Iterator<Item = String>>(argv: I) -> ExitCode {
    let parsed = match args::parse(argv) {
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
        return match dump_default_frame(
            path,
            parsed.unit,
            parsed.size,
            parsed.form,
            parsed.look,
            parsed.body_size(),
        ) {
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

    let gateway_v2_env = std::env::var(args::GATEWAY_URL_ENV).ok();
    let gateway_v2 = args::gateway_v2_url(parsed.gateway_v2.as_deref(), gateway_v2_env.as_deref());

    let (panel_width, panel_height) =
        crate::panel::panel_size(window_side(parsed.unit, parsed.size));
    // The endpoint, never its query: the URL may carry the link token.
    let feed = if let Some(url) = parsed.gateway_v2.as_deref() {
        crate::bridge::redact_url(url)
    } else if let Some(url) = parsed.connect.as_deref() {
        crate::bridge::redact_url(url)
    } else if let Some(url) = gateway_v2.as_deref() {
        crate::bridge::redact_url(url)
    } else {
        "idle".to_string()
    };
    eprintln!(
        "vikram-companion-overlay: mode={} entrance={} form={:?} look={} body={:?} sphere={}x{} panel={}x{} unit={} radius={:.1} feed={} output={}",
        parsed.mode,
        parsed.entrance,
        parsed.form,
        parsed.look.as_str(),
        parsed.body_size(),
        window_side(parsed.unit, parsed.size),
        window_side(parsed.unit, parsed.size),
        panel_width,
        panel_height,
        parsed.unit,
        sphere_radius(parsed.unit),
        feed,
        parsed.output.as_deref().unwrap_or("-"),
    );

    // `--gateway-v2` (or `VIKRAM_GATEWAY_URL` when `--connect` is not set) launches the V3 SSE
    // reader; `--connect` keeps the legacy v1 WebSocket bridge intact.
    let source = if let Some(url) = parsed.gateway_v2.as_deref() {
        crate::surface::Source::GatewayV2(url.to_owned())
    } else if let Some(url) = parsed.connect.as_deref() {
        crate::surface::Source::Link(url.to_owned())
    } else if let Some(url) = gateway_v2 {
        crate::surface::Source::GatewayV2(url)
    } else {
        let (_no_producer, receiver) = std::sync::mpsc::channel();
        crate::surface::Source::Channel(receiver)
    };
    let spec = crate::surface::Spec {
        mode: parsed.mode,
        source,
        exit_after: parsed.exit_after,
        entrance: parsed.entrance,
        unit: parsed.unit,
        size: parsed.size,
        form: parsed.form,
        look: parsed.look,
        body_size: parsed.body_size(),
        reset_pin: parsed.reset_pin,
        auto_hide: parsed.auto_hide,
        // This command owns no audio: no microphone, no speaker. The envelopes stay silent.
        voice: None,
        // No runtime in this command either, so the face is read-only.
        control: None,
        capture: false,
        web_url: None,
        commands: None,
    };
    let started = Instant::now();
    match crate::surface::run(spec) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dumping_a_default_frame_writes_a_p6_with_the_window_dimensions() {
        let path =
            std::env::temp_dir().join(format!("vikram-dump-frame-{}.ppm", std::process::id()));
        let (width, height) = dump_default_frame(
            &path,
            args::DEFAULT_UNIT,
            Some(64),
            vikram_companion::Form::Sphere,
            vikram_companion::Look::Vikram,
            vikram_companion::Size::Default,
        )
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
    fn a_dumped_frame_takes_the_requested_form_and_size() {
        let sphere_path =
            std::env::temp_dir().join(format!("vikram-dump-sphere-{}.ppm", std::process::id()));
        let cursor_path =
            std::env::temp_dir().join(format!("vikram-dump-cursor-{}.ppm", std::process::id()));
        dump_default_frame(
            &sphere_path,
            args::DEFAULT_UNIT,
            Some(64),
            vikram_companion::Form::Sphere,
            vikram_companion::Look::Vikram,
            vikram_companion::Size::Default,
        )
        .expect("the sphere frame is written");
        dump_default_frame(
            &cursor_path,
            args::DEFAULT_UNIT,
            Some(64),
            vikram_companion::Form::Cursor,
            vikram_companion::Look::Vikram,
            vikram_companion::Size::Small,
        )
        .expect("the cursor frame is written");
        let sphere = std::fs::read(&sphere_path).expect("the sphere PPM exists");
        let cursor = std::fs::read(&cursor_path).expect("the cursor PPM exists");
        let _ = std::fs::remove_file(&sphere_path);
        let _ = std::fs::remove_file(&cursor_path);
        assert_eq!(sphere.len(), cursor.len(), "same frame, same dimensions");
        assert_ne!(
            sphere, cursor,
            "the reticle at the small size is not the default globe"
        );
    }

    #[test]
    fn the_default_unit_sizes_the_dump_like_the_window() {
        let path =
            std::env::temp_dir().join(format!("vikram-dump-unit-{}.ppm", std::process::id()));
        let (width, height) = dump_default_frame(
            &path,
            args::DEFAULT_UNIT,
            None,
            vikram_companion::Form::Sphere,
            vikram_companion::Look::Vikram,
            vikram_companion::Size::Default,
        )
        .expect("the default frame is written");
        let _ = std::fs::remove_file(&path);
        let side = window_side(args::DEFAULT_UNIT, None);
        assert_eq!((width, height), (side, side));
    }

    #[test]
    fn a_dumped_frame_takes_the_requested_look() {
        let default_path = std::env::temp_dir().join(format!(
            "vikram-dump-default-look-{}.ppm",
            std::process::id()
        ));
        let ember_path =
            std::env::temp_dir().join(format!("vikram-dump-ember-look-{}.ppm", std::process::id()));
        dump_default_frame(
            &default_path,
            args::DEFAULT_UNIT,
            Some(96),
            vikram_companion::Form::Sphere,
            vikram_companion::Look::Vikram,
            vikram_companion::Size::Default,
        )
        .expect("the default look frame is written");
        dump_default_frame(
            &ember_path,
            args::DEFAULT_UNIT,
            Some(96),
            vikram_companion::Form::Sphere,
            vikram_companion::Look::Ember,
            vikram_companion::Size::Default,
        )
        .expect("the ember look frame is written");
        let default = std::fs::read(&default_path).expect("the default PPM exists");
        let ember = std::fs::read(&ember_path).expect("the ember PPM exists");
        let _ = std::fs::remove_file(&default_path);
        let _ = std::fs::remove_file(&ember_path);
        assert_eq!(default.len(), ember.len(), "same frame dimensions");
        assert_ne!(
            default, ember,
            "the look changes the palette written to the PPM"
        );
    }
}
