//! Render the two companion panels to `/tmp/vikram-bubble.ppm` and `/tmp/vikram-card.ppm`.
//!
//! Run with `cargo run -p vikram-companion --example ui_ppm`, then open the files in any image
//! viewer: `feh /tmp/vikram-bubble.ppm /tmp/vikram-card.ppm`.

use vikram_companion::{
    BubbleSize, BubbleState, CardBody, CardState, TailSide, render_bubble, render_card,
};

fn main() {
    let bubble = BubbleState {
        text: "The signal is a wave, not a dot. 1916 to 2015 and still counting.",
        visible_chars: 38,
        level: 0.72,
        tail: TailSide::Bottom,
        size: BubbleSize::Medium,
        t: 0.0625,
        pop_t: 1.0,
    };
    let card = CardState {
        title: "Cygnus X-1",
        body: CardBody::Stats {
            left: ("predicted", "1916"),
            right: ("waves heard", "2015"),
        },
        footer: Some("Clear all - 3"),
        width_cells: 120,
        reveal_t: 1.0,
    };

    for (name, frame) in [
        ("bubble", render_bubble(&bubble, 200)),
        ("card", render_card(&card)),
    ] {
        let path = format!("/tmp/vikram-{name}.ppm");
        match frame.save_ppm(&path) {
            Ok(()) => println!("{path}  {}×{}", frame.width, frame.height),
            Err(err) => eprintln!("{path}: {err}"),
        }
    }

    // The other two bodies, so the look can be compared side by side with it.
    let timeline = CardState {
        title: "Gravitational waves",
        body: CardBody::Timeline {
            points: &[
                ("1971", "Cygnus X-1"),
                ("2015", "first heard"),
                ("2019", "first photo"),
            ],
        },
        footer: None,
        width_cells: 96,
        reveal_t: 1.0,
    };
    let bullets = CardState {
        title: "Listening",
        body: CardBody::Bullets(&[
            "three detectors online",
            "noise floor 0.4 Hz",
            "waiting for a chirp",
        ]),
        footer: Some("Clear all - 3"),
        width_cells: 96,
        reveal_t: 1.0,
    };
    for (name, frame) in [
        ("card-timeline", render_card(&timeline)),
        ("card-bullets", render_card(&bullets)),
    ] {
        let path = format!("/tmp/vikram-{name}.ppm");
        match frame.save_ppm(&path) {
            Ok(()) => println!("{path}  {}×{}", frame.width, frame.height),
            Err(err) => eprintln!("{path}: {err}"),
        }
    }
}
