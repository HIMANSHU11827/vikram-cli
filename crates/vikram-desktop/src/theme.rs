include!("themes_gen.rs");

use gpui::{Hsla, rgb};
use std::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMode {
    Light,
    Dark,
    #[default]
    System,
}

impl fmt::Display for ColorMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Light => write!(f, "Light"),
            Self::Dark => write!(f, "Dark"),
            Self::System => write!(f, "System"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Theme {
    pub preset: &'static str,
    pub colors: Palette,
}

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

impl Theme {
    pub fn new(preset: &str, mode: ColorMode, system_dark: bool) -> Self {
        let dark = match mode {
            ColorMode::Dark => true,
            ColorMode::Light => false,
            ColorMode::System => system_dark,
        };
        let found = THEME_PRESETS
            .iter()
            .find(|preset_entry| preset_entry.name == preset)
            .or_else(|| THEME_PRESETS.iter().find(|p| p.name == "nous"))
            .copied();
        match found {
            Some(entry) => Self {
                preset: entry.name,
                colors: if dark { entry.dark } else { entry.light },
            },
            None => Self {
                preset: "nous",
                colors: Palette {
                    background: 0x0d1117,
                    foreground: 0xe6edf3,
                    card: 0x161b22,
                    card_foreground: 0xe6edf3,
                    muted: 0x1a1e24,
                    muted_foreground: 0x7d8590,
                    popover: 0x161b22,
                    popover_foreground: 0xe6edf3,
                    primary: 0x0053fd,
                    primary_foreground: 0xffffff,
                    secondary: 0x1f382b,
                    secondary_foreground: 0xe6edf3,
                    accent: 0x192a24,
                    accent_foreground: 0xe6edf3,
                    border: 0x30363d,
                    input: 0x0d1117,
                    ring: 0x0053fd,
                    midground: 0x0053fd,
                    midground_foreground: 0xffffff,
                    composer_ring: 0x0053fd,
                    destructive: 0xf85149,
                    destructive_foreground: 0xffffff,
                    sidebar_background: 0x010409,
                    sidebar_border: 0x30363d,
                    user_bubble: 0x0f2018,
                    user_bubble_border: 0x30363d,
                },
            },
        }
    }

    pub fn names() -> impl Iterator<Item = &'static str> {
        THEME_PRESETS.iter().map(|preset| preset.name)
    }

    pub fn background(&self) -> Hsla {
        c(self.colors.background)
    }
    pub fn foreground(&self) -> Hsla {
        c(self.colors.foreground)
    }
    pub fn card(&self) -> Hsla {
        c(self.colors.card)
    }
    pub fn muted(&self) -> Hsla {
        c(self.colors.muted)
    }
    pub fn muted_foreground(&self) -> Hsla {
        c(self.colors.muted_foreground)
    }
    pub fn popover(&self) -> Hsla {
        c(self.colors.popover)
    }
    pub fn primary(&self) -> Hsla {
        c(self.colors.primary)
    }
    pub fn primary_foreground(&self) -> Hsla {
        c(self.colors.primary_foreground)
    }
    pub fn destructive_foreground(&self) -> Hsla {
        c(self.colors.destructive_foreground)
    }
    pub fn secondary(&self) -> Hsla {
        c(self.colors.secondary)
    }
    pub fn accent(&self) -> Hsla {
        c(self.colors.accent)
    }
    pub fn border(&self) -> Hsla {
        c(self.colors.border)
    }
    pub fn input(&self) -> Hsla {
        c(self.colors.input)
    }
    pub fn destructive(&self) -> Hsla {
        c(self.colors.destructive)
    }
    pub fn sidebar_background(&self) -> Hsla {
        c(self.colors.sidebar_background)
    }
    pub fn sidebar_border(&self) -> Hsla {
        c(self.colors.sidebar_border)
    }
    pub fn user_bubble(&self) -> Hsla {
        c(self.colors.user_bubble)
    }
    pub fn user_bubble_border(&self) -> Hsla {
        c(self.colors.user_bubble_border)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_cover_hermes_builtins() {
        let names: Vec<_> = Theme::names().collect();
        for expected in [
            "github",
            "nous",
            "catppuccin",
            "everforest",
            "solarized",
            "midnight",
            "ember",
            "mono",
            "cyberpunk",
            "slate",
        ] {
            assert!(names.contains(&expected), "missing preset {expected}");
        }
    }

    #[test]
    fn dark_and_light_differ() {
        let light = Theme::new("github", ColorMode::Light, false);
        let dark = Theme::new("github", ColorMode::Dark, false);
        assert_ne!(light.colors.background, dark.colors.background);
        assert_eq!(light.preset, "github");
    }
}
