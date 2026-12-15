//! OpenCode v2 color palettes and RGB color interpolation helpers.

use ratatui::style::Color;

/// Built-in OpenCode v2 theme presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeName {
    #[default]
    OpenCodeV2Dark,
    OpenCodeV2Light,
    OpenCodeClassic,
    Catppuccin,
    TokyoNight,
    System,
}

impl ThemeName {
    /// All available themes in display order.
    pub fn all() -> &'static [ThemeName] {
        &[
            ThemeName::OpenCodeV2Dark,
            ThemeName::OpenCodeV2Light,
            ThemeName::OpenCodeClassic,
            ThemeName::Catppuccin,
            ThemeName::TokyoNight,
            ThemeName::System,
        ]
    }

    /// Canonical CLI/config identifier.
    pub fn id(self) -> &'static str {
        match self {
            Self::OpenCodeV2Dark => "opencode-v2-dark",
            Self::OpenCodeV2Light => "opencode-v2-light",
            Self::OpenCodeClassic => "opencode-classic",
            Self::Catppuccin => "catppuccin",
            Self::TokyoNight => "tokyonight",
            Self::System => "system",
        }
    }

    /// Human-readable label shown in the theme picker.
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenCodeV2Dark => "OpenCode v2 Dark",
            Self::OpenCodeV2Light => "OpenCode v2 Light",
            Self::OpenCodeClassic => "OpenCode Classic",
            Self::Catppuccin => "Catppuccin Mocha",
            Self::TokyoNight => "Tokyo Night",
            Self::System => "System (Terminal)",
        }
    }

    /// Parse a theme identifier (case-insensitive), falling back to `OpenCodeV2Dark`.
    pub fn from_name(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "opencode-v2-light" | "light" => Self::OpenCodeV2Light,
            "opencode-classic" | "classic" => Self::OpenCodeClassic,
            "catppuccin" | "catppuccin-mocha" => Self::Catppuccin,
            "tokyonight" | "tokyo-night" => Self::TokyoNight,
            "default" | "system" | "terminal" | "auto" => Self::System,
            _ => Self::OpenCodeV2Dark,
        }
    }

    /// Resolve this theme into its concrete RGB palette.
    pub fn palette(self) -> ThemePalette {
        ThemePalette::for_theme(self)
    }
}

/// Complete RGB palette matching OpenCode v2's semantic surface and syntax roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    pub name: ThemeName,
    pub is_dark: bool,
    pub bg_base: Color,
    pub bg_panel: Color,
    pub bg_element: Color,
    pub bg_raised_max: Color,
    pub border: Color,
    pub border_active: Color,
    pub primary: Color,
    pub secondary: Color,
    pub accent: Color,
    pub warning: Color,
    pub error: Color,
    pub info: Color,
    pub brand: Color,
    pub text: Color,
    pub text_muted: Color,
    pub action_focused_bg: Color,
    pub diff_added_fg: Color,
    pub diff_added_bg: Color,
    pub diff_removed_fg: Color,
    pub diff_removed_bg: Color,
    pub diff_hunk: Color,
}

impl Default for ThemePalette {
    fn default() -> Self {
        Self::for_theme(ThemeName::OpenCodeV2Dark)
    }
}

impl ThemePalette {
    /// Construct the palette for a given preset.
    pub fn for_theme(name: ThemeName) -> Self {
        match name {
            ThemeName::OpenCodeV2Dark => Self {
                name,
                is_dark: true,
                bg_base: Color::Rgb(0x08, 0x08, 0x08),
                bg_panel: Color::Rgb(0x14, 0x14, 0x14),
                bg_element: Color::Rgb(0x20, 0x20, 0x20),
                bg_raised_max: Color::Rgb(0x30, 0x30, 0x30),
                border: Color::Rgb(0x48, 0x48, 0x48),
                border_active: Color::Rgb(0x60, 0x60, 0x60),
                primary: Color::Rgb(0x76, 0x99, 0xfe),
                secondary: Color::Rgb(0xa3, 0x83, 0xe2),
                accent: Color::Rgb(0x9e, 0xe7, 0x7a),
                warning: Color::Rgb(0xf5, 0xa7, 0x42),
                error: Color::Rgb(0xef, 0x6c, 0x6c),
                info: Color::Rgb(0x76, 0x99, 0xfe),
                brand: Color::Rgb(0xff, 0xff, 0xff),
                text: Color::Rgb(0xff, 0xff, 0xff),
                text_muted: Color::Rgb(0x80, 0x80, 0x80),
                action_focused_bg: Color::Rgb(0x23, 0x34, 0x4b),
                diff_added_fg: Color::Rgb(0x4f, 0xd6, 0xbe),
                diff_added_bg: Color::Rgb(0x20, 0x30, 0x3b),
                diff_removed_fg: Color::Rgb(0xc5, 0x3b, 0x53),
                diff_removed_bg: Color::Rgb(0x37, 0x22, 0x2c),
                diff_hunk: Color::Rgb(0x82, 0x8b, 0xb8),
            },
            ThemeName::OpenCodeV2Light => Self {
                name,
                is_dark: false,
                bg_base: Color::Rgb(0xff, 0xff, 0xff),
                bg_panel: Color::Rgb(0xf2, 0xf2, 0xf2),
                bg_element: Color::Rgb(0xee, 0xee, 0xee),
                bg_raised_max: Color::Rgb(0xe0, 0xe0, 0xe0),
                border: Color::Rgb(0xc8, 0xc8, 0xc8),
                border_active: Color::Rgb(0x90, 0x90, 0x90),
                primary: Color::Rgb(0x6c, 0x8f, 0xfe),
                secondary: Color::Rgb(0x9d, 0x78, 0xdf),
                accent: Color::Rgb(0x62, 0xec, 0x62),
                warning: Color::Rgb(0xd6, 0x8c, 0x27),
                error: Color::Rgb(0xec, 0x62, 0x62),
                info: Color::Rgb(0x6c, 0x8f, 0xfe),
                brand: Color::Rgb(0x10, 0x10, 0x10),
                text: Color::Rgb(0x10, 0x10, 0x10),
                text_muted: Color::Rgb(0x66, 0x66, 0x66),
                action_focused_bg: Color::Rgb(0xdc, 0xe6, 0xff),
                diff_added_fg: Color::Rgb(0x1c, 0x7c, 0x6b),
                diff_added_bg: Color::Rgb(0xe2, 0xf4, 0xf0),
                diff_removed_fg: Color::Rgb(0xb8, 0x2c, 0x45),
                diff_removed_bg: Color::Rgb(0xfa, 0xe6, 0xe9),
                diff_hunk: Color::Rgb(0x5c, 0x66, 0x99),
            },
            ThemeName::OpenCodeClassic => Self {
                name,
                is_dark: true,
                bg_base: Color::Rgb(0x0a, 0x0a, 0x0a),
                bg_panel: Color::Rgb(0x14, 0x14, 0x14),
                bg_element: Color::Rgb(0x1e, 0x1e, 0x1e),
                bg_raised_max: Color::Rgb(0x2c, 0x2c, 0x2c),
                border: Color::Rgb(0x44, 0x44, 0x44),
                border_active: Color::Rgb(0x60, 0x60, 0x60),
                primary: Color::Rgb(0x5c, 0x9c, 0xf5),
                secondary: Color::Rgb(0x9d, 0x7c, 0xd8),
                accent: Color::Rgb(0x7f, 0xd8, 0x8f),
                warning: Color::Rgb(0xf5, 0xa7, 0x42),
                error: Color::Rgb(0xe0, 0x6c, 0x75),
                info: Color::Rgb(0x5c, 0x9c, 0xf5),
                brand: Color::Rgb(0xfa, 0xb2, 0x83),
                text: Color::Rgb(0xee, 0xee, 0xee),
                text_muted: Color::Rgb(0x80, 0x80, 0x80),
                action_focused_bg: Color::Rgb(0x22, 0x30, 0x44),
                diff_added_fg: Color::Rgb(0x7f, 0xd8, 0x8f),
                diff_added_bg: Color::Rgb(0x1a, 0x2c, 0x22),
                diff_removed_fg: Color::Rgb(0xe0, 0x6c, 0x75),
                diff_removed_bg: Color::Rgb(0x34, 0x1e, 0x24),
                diff_hunk: Color::Rgb(0xfa, 0xb2, 0x83),
            },
            ThemeName::Catppuccin => Self {
                name,
                is_dark: true,
                bg_base: Color::Rgb(0x1e, 0x1e, 0x2e),
                bg_panel: Color::Rgb(0x18, 0x18, 0x25),
                bg_element: Color::Rgb(0x11, 0x11, 0x1b),
                bg_raised_max: Color::Rgb(0x31, 0x32, 0x44),
                border: Color::Rgb(0x45, 0x47, 0x5a),
                border_active: Color::Rgb(0x58, 0x5b, 0x70),
                primary: Color::Rgb(0x89, 0xb4, 0xfa),
                secondary: Color::Rgb(0xcb, 0xa6, 0xf7),
                accent: Color::Rgb(0xa6, 0xe3, 0xa1),
                warning: Color::Rgb(0xf9, 0xe2, 0xaf),
                error: Color::Rgb(0xf3, 0x8b, 0xa8),
                info: Color::Rgb(0x89, 0xb4, 0xfa),
                brand: Color::Rgb(0xcd, 0xd6, 0xf4),
                text: Color::Rgb(0xcd, 0xd6, 0xf4),
                text_muted: Color::Rgb(0x6c, 0x70, 0x86),
                action_focused_bg: Color::Rgb(0x2a, 0x33, 0x52),
                diff_added_fg: Color::Rgb(0xa6, 0xe3, 0xa1),
                diff_added_bg: Color::Rgb(0x20, 0x33, 0x2c),
                diff_removed_fg: Color::Rgb(0xf3, 0x8b, 0xa8),
                diff_removed_bg: Color::Rgb(0x38, 0x22, 0x32),
                diff_hunk: Color::Rgb(0x89, 0xb4, 0xfa),
            },
            ThemeName::TokyoNight => Self {
                name,
                is_dark: true,
                bg_base: Color::Rgb(0x1a, 0x1b, 0x26),
                bg_panel: Color::Rgb(0x1e, 0x20, 0x30),
                bg_element: Color::Rgb(0x22, 0x24, 0x36),
                bg_raised_max: Color::Rgb(0x2f, 0x33, 0x4d),
                border: Color::Rgb(0x3b, 0x42, 0x61),
                border_active: Color::Rgb(0x54, 0x5c, 0x7e),
                primary: Color::Rgb(0x82, 0xaa, 0xff),
                secondary: Color::Rgb(0xc0, 0x99, 0xff),
                accent: Color::Rgb(0x4f, 0xd6, 0xbe),
                warning: Color::Rgb(0xff, 0x96, 0x6c),
                error: Color::Rgb(0xff, 0x75, 0x7f),
                info: Color::Rgb(0x82, 0xaa, 0xff),
                brand: Color::Rgb(0xc8, 0xd3, 0xf5),
                text: Color::Rgb(0xc8, 0xd3, 0xf5),
                text_muted: Color::Rgb(0x73, 0x7a, 0xa2),
                action_focused_bg: Color::Rgb(0x28, 0x34, 0x57),
                diff_added_fg: Color::Rgb(0x4f, 0xd6, 0xbe),
                diff_added_bg: Color::Rgb(0x20, 0x30, 0x3b),
                diff_removed_fg: Color::Rgb(0xff, 0x75, 0x7f),
                diff_removed_bg: Color::Rgb(0x37, 0x22, 0x2c),
                diff_hunk: Color::Rgb(0x82, 0x8b, 0xb8),
            },
            ThemeName::System => Self {
                name,
                is_dark: true,
                bg_base: Color::Reset,
                bg_panel: Color::Rgb(0x1f, 0x22, 0x2e),
                bg_element: Color::Rgb(0x28, 0x2c, 0x3b),
                bg_raised_max: Color::Rgb(0x32, 0x37, 0x49),
                border: Color::Rgb(0x45, 0x4b, 0x62),
                border_active: Color::Rgb(0x63, 0x6c, 0x8a),
                primary: Color::Rgb(0x76, 0x99, 0xfe),
                secondary: Color::Rgb(0xa3, 0x83, 0xe2),
                accent: Color::Rgb(0x9e, 0xe7, 0x7a),
                warning: Color::Rgb(0xf5, 0xa7, 0x42),
                error: Color::Rgb(0xef, 0x6c, 0x6c),
                info: Color::Rgb(0x76, 0x99, 0xfe),
                brand: Color::Rgb(0xf2, 0xf4, 0xf8),
                text: Color::Rgb(0xf2, 0xf4, 0xf8),
                text_muted: Color::Rgb(0x8b, 0x92, 0xa8),
                action_focused_bg: Color::Rgb(0x25, 0x34, 0x4f),
                diff_added_fg: Color::Rgb(0x4f, 0xd6, 0xbe),
                diff_added_bg: Color::Rgb(0x20, 0x30, 0x3b),
                diff_removed_fg: Color::Rgb(0xc5, 0x3b, 0x53),
                diff_removed_bg: Color::Rgb(0x37, 0x22, 0x2c),
                diff_hunk: Color::Rgb(0x82, 0x8b, 0xb8),
            },
        }
    }
}

fn color_to_rgb(c: Color) -> (u8, u8, u8) {
    match c {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Black => (0, 0, 0),
        Color::White => (255, 255, 255),
        Color::Red => (205, 49, 49),
        Color::Green => (13, 188, 121),
        Color::Yellow => (229, 229, 16),
        Color::Blue => (36, 114, 200),
        Color::Magenta => (188, 63, 188),
        Color::Cyan => (17, 168, 205),
        Color::Gray => (160, 160, 160),
        Color::DarkGray => (100, 100, 100),
        Color::LightRed => (241, 76, 76),
        Color::LightGreen => (35, 209, 139),
        Color::LightYellow => (245, 245, 67),
        Color::LightBlue => (59, 142, 234),
        Color::LightMagenta => (214, 112, 214),
        Color::LightCyan => (41, 184, 219),
        Color::Reset | Color::Indexed(_) => (0, 0, 0),
    }
}

/// Linearly interpolate between RGB colors `a` (`t = 0.0`) and `b` (`t = 1.0`).
pub fn rgb_tint(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let (ar, ag, ab) = color_to_rgb(a);
    let (br, bg, bb) = color_to_rgb(b);
    let lerp = |x: u8, y: u8| -> u8 {
        let xf = f32::from(x);
        let yf = f32::from(y);
        (xf + (yf - xf) * t).round().clamp(0.0, 255.0) as u8
    };
    Color::Rgb(lerp(ar, br), lerp(ag, bg), lerp(ab, bb))
}

/// Scale the brightness of `c` by `alpha` (`0.0` = black, `1.0` = unchanged).
pub fn dim_color(c: Color, alpha: f32) -> Color {
    rgb_tint(Color::Rgb(0, 0, 0), c, alpha)
}
