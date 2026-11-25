//! Render a handful of companion states to `/tmp/vikram-*.ppm` so a human can look at them.
//!
//! Run with `cargo run -p vikram-companion --example sphere_ppm`, then open the files in any image
//! viewer: `feh /tmp/vikram-*.ppm` or convert them with ImageMagick.

use vikram_companion::{CompanionState, Entrance, Form, Mood, Size, render};

fn main() {
    let frames = [
        (
            "sphere-idle",
            CompanionState {
                t: 1.7,
                ..Default::default()
            },
        ),
        (
            "sphere-speaking",
            CompanionState {
                t: 1.7,
                speaking: 0.85,
                ..Default::default()
            },
        ),
        (
            "sphere-thinking",
            CompanionState {
                t: 2.4,
                mood: Mood::Thinking,
                ..Default::default()
            },
        ),
        (
            "sphere-happy-small",
            CompanionState {
                t: 3.1,
                mood: Mood::Happy,
                size: Size::Small,
                ..Default::default()
            },
        ),
        (
            "sphere-blink",
            CompanionState {
                t: 1.0,
                blink: true,
                ..Default::default()
            },
        ),
        (
            "cursor-idle",
            CompanionState {
                t: 0.8,
                form: Form::Cursor,
                ..Default::default()
            },
        ),
        (
            "cursor-speaking-happy",
            CompanionState {
                t: 0.8,
                form: Form::Cursor,
                mood: Mood::Happy,
                speaking: 0.8,
                ..Default::default()
            },
        ),
        (
            "cursor-thinking",
            CompanionState {
                t: 0.8,
                form: Form::Cursor,
                thinking: true,
                ..Default::default()
            },
        ),
    ];

    for (name, state) in frames {
        let frame = render(&state, 480, 480, 340.0);
        let path = format!("/tmp/vikram-{name}.ppm");
        match frame.save_ppm(&path) {
            Ok(()) => println!("{path}  {}×{}", frame.width, frame.height),
            Err(err) => eprintln!("{path}: {err}"),
        }
    }

    // Each entrance at three moments of its own duration: the start, a middle sample and the
    // settled frame, which is byte-identical to the neutral sphere.
    for entrance in [Entrance::Materialize, Entrance::Crt, Entrance::Drop] {
        let name = match entrance {
            Entrance::Materialize => "materialize",
            Entrance::Crt => "crt",
            Entrance::Drop => "drop",
            Entrance::None => "none",
        };
        for milliseconds in [0u32, 50, 100] {
            let progress = milliseconds as f32 / entrance.duration_ms() as f32;
            let state = CompanionState {
                t: 1.7,
                entrance,
                entrance_t: progress.clamp(0.0, 1.0),
                ..Default::default()
            };
            let frame = render(&state, 480, 480, 340.0);
            let path = format!("/tmp/vikram-entrance-{name}-{milliseconds}.ppm");
            match frame.save_ppm(&path) {
                Ok(()) => println!("{path}  {}×{}", frame.width, frame.height),
                Err(err) => eprintln!("{path}: {err}"),
            }
        }
    }
}
