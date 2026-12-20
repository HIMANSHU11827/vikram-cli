//! Original colour looks for the companion LED grid.
//!
//! A look is nothing but five RGB levels, darkest first, mapped 1:1 onto the renderer's five
//! LED levels. Geometry, dither, bloom and timing never depend on the look, so switching looks
//! preserves the same picture in a different palette. `Look::Vikram` reproduces the original
//! companion palette byte-for-byte.

/// One palette look. [`Look::Vikram`] is the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Look {
    /// The original teal/cyan companion palette. Preserved byte-for-byte.
    #[default]
    Vikram,
    /// Warm orange embers on a near-black brown base.
    Ember,
    /// Deep ocean blue with a bright aqua highlight.
    Tide,
    /// Violet and magenta.
    Orchid,
    /// Cool desaturated ice blue.
    Glacier,
    /// Golden amber.
    Solar,
    /// Crimson and soft pink.
    Rose,
    /// Saturated royal blue.
    Cobalt,
}

impl Look {
    /// Every look, in the order the CLI and help text list them.
    pub const ALL: [Look; 8] = [
        Look::Vikram,
        Look::Ember,
        Look::Tide,
        Look::Orchid,
        Look::Glacier,
        Look::Solar,
        Look::Rose,
        Look::Cobalt,
    ];

    /// Every accepted look name, matching [`Look::ALL`] order.
    pub const NAMES: [&'static str; 8] = [
        "vikram", "ember", "tide", "orchid", "glacier", "solar", "rose", "cobalt",
    ];

    /// The lowercase canonical name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Look::Vikram => "vikram",
            Look::Ember => "ember",
            Look::Tide => "tide",
            Look::Orchid => "orchid",
            Look::Glacier => "glacier",
            Look::Solar => "solar",
            Look::Rose => "rose",
            Look::Cobalt => "cobalt",
        }
    }

    /// Parse a look name, ignoring surrounding whitespace and ASCII case.
    pub fn parse(text: &str) -> Option<Look> {
        let text = text.trim();
        Self::ALL
            .into_iter()
            .find(|look| look.as_str().eq_ignore_ascii_case(text))
    }

    /// The five LED levels, darkest first.
    pub const fn palette(self) -> [[u8; 3]; 5] {
        match self {
            Look::Vikram => [
                [4, 16, 18],
                [14, 92, 96],
                [40, 196, 184],
                [120, 255, 226],
                [230, 255, 250],
            ],
            Look::Ember => [
                [18, 6, 4],
                [104, 28, 14],
                [220, 84, 36],
                [255, 170, 96],
                [255, 242, 224],
            ],
            Look::Tide => [
                [4, 12, 24],
                [14, 52, 108],
                [36, 132, 224],
                [108, 196, 255],
                [226, 244, 255],
            ],
            Look::Orchid => [
                [16, 6, 20],
                [76, 28, 104],
                [168, 72, 224],
                [224, 150, 255],
                [250, 236, 255],
            ],
            Look::Glacier => [
                [8, 14, 20],
                [40, 76, 96],
                [96, 164, 184],
                [178, 226, 236],
                [240, 252, 255],
            ],
            Look::Solar => [
                [20, 14, 4],
                [112, 76, 8],
                [232, 168, 24],
                [255, 224, 112],
                [255, 250, 224],
            ],
            Look::Rose => [
                [20, 6, 12],
                [112, 20, 48],
                [224, 56, 104],
                [255, 140, 168],
                [255, 236, 240],
            ],
            Look::Cobalt => [
                [4, 8, 28],
                [20, 36, 124],
                [48, 88, 240],
                [120, 156, 255],
                [232, 238, 255],
            ],
        }
    }
}
