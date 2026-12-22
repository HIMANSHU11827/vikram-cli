//! Theme tokens, palettes, moods, emotes, and hit-testable UI zones for Companion v2.

/// 2D rectangle in logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    pub fn expand(self, pad: f32) -> Self {
        Self {
            x: self.x - pad,
            y: self.y - pad,
            w: self.w + pad * 2.0,
            h: self.h + pad * 2.0,
        }
    }
}

/// Commands in the right-click context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuCmd {
    Ask,
    CycleMode,
    CycleForm,
    CycleLook,
    Clear,
    Quit,
}

/// Interactive hit-test region reported to the Wayland layer-shell input shape.
#[derive(Clone, Debug, PartialEq)]
pub enum HitAction {
    Orb,
    Notch,
    AskBar,
    CloseAskBar,
    DismissBubble,
    DismissNotch,
    DismissSidebar,
    CloseCard,
    CloseOverlayCard,
    Approve(String),
    Deny(String),
    StopAgent(String),
    OpenArtifact(String),
    MenuItem(MenuCmd),
    AskQuestion,
    AskChoice(usize),
}

/// A pending `ask.user` question rendered as an interactive card in the overlay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuestionPrompt {
    pub question: String,
    pub choices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HitRect {
    pub rect: Rect,
    pub action: HitAction,
}

/// Visual state of an interactive control for the current frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ControlState {
    #[default]
    Normal,
    Hovered,
    Pressed,
    Activated,
}

impl ControlState {
    pub fn is_active(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// Pointer interaction snapshot passed into the renderer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Interaction {
    pub hovered: Option<HitAction>,
    pub pressed: Option<HitAction>,
    pub activated: Option<HitAction>,
}

impl Interaction {
    pub fn state(&self, action: &HitAction) -> ControlState {
        let hovered = self.hovered.as_ref() == Some(action);
        let pressed = self.pressed.as_ref() == Some(action);
        if pressed && hovered {
            ControlState::Pressed
        } else if self.activated.as_ref() == Some(action) {
            ControlState::Activated
        } else if hovered {
            ControlState::Hovered
        } else {
            ControlState::Normal
        }
    }
}

/// Short-lived click confirmation ring drawn at the activated pointer position.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClickPulse {
    pub x: f32,
    pub y: f32,
    pub progress: f32,
}

/// Linear blend between two RGBA colors.
pub fn mix_rgba(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| -> u8 {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [f(a[0], b[0]), f(a[1], b[1]), f(a[2], b[2]), f(a[3], b[3])]
}

/// Companion placement mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlacementMode {
    #[default]
    Cursor,
    Docked,
    Notch,
    Sidebar,
}

impl PlacementMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cursor" => Some(Self::Cursor),
            "docked" => Some(Self::Docked),
            "notch" => Some(Self::Notch),
            "sidebar" | "game" => Some(Self::Sidebar),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cursor => "cursor",
            Self::Docked => "docked",
            Self::Notch => "notch",
            Self::Sidebar => "sidebar",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Cursor => Self::Docked,
            Self::Docked => Self::Notch,
            Self::Notch => Self::Sidebar,
            Self::Sidebar => Self::Cursor,
        }
    }
}

/// Companion body form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BodyForm {
    #[default]
    Sphere,
    Blob,
    Cursor,
    Hologram,
}

impl BodyForm {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sphere" => Some(Self::Sphere),
            "blob" => Some(Self::Blob),
            "cursor" => Some(Self::Cursor),
            "hologram" | "person" => Some(Self::Hologram),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sphere => "sphere",
            Self::Blob => "blob",
            Self::Cursor => "cursor",
            Self::Hologram => "hologram",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Sphere => Self::Blob,
            Self::Blob => Self::Cursor,
            Self::Cursor => Self::Hologram,
            Self::Hologram => Self::Sphere,
        }
    }
}

/// 5-level LED palette (darkest to brightest) + look presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Look {
    #[default]
    Vikram,
    Ember,
    Tide,
    Orchid,
    Glacier,
    Solar,
    Rose,
    Cobalt,
}

impl Look {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vikram => "vikram",
            Self::Ember => "ember",
            Self::Tide => "tide",
            Self::Orchid => "orchid",
            Self::Glacier => "glacier",
            Self::Solar => "solar",
            Self::Rose => "rose",
            Self::Cobalt => "cobalt",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Vikram => Self::Ember,
            Self::Ember => Self::Tide,
            Self::Tide => Self::Orchid,
            Self::Orchid => Self::Glacier,
            Self::Glacier => Self::Solar,
            Self::Solar => Self::Rose,
            Self::Rose => Self::Cobalt,
            Self::Cobalt => Self::Vikram,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "vikram" | "classic" => Some(Self::Vikram),
            "ember" | "jarvis" => Some(Self::Ember),
            "tide" => Some(Self::Tide),
            "orchid" | "glayos" => Some(Self::Orchid),
            "glacier" => Some(Self::Glacier),
            "solar" => Some(Self::Solar),
            "rose" | "ultren" => Some(Self::Rose),
            "cobalt" => Some(Self::Cobalt),
            _ => None,
        }
    }

    pub const fn palette(self) -> [[u8; 3]; 5] {
        match self {
            Self::Vikram => [
                [8, 22, 26],
                [14, 56, 62],
                [26, 128, 134],
                [56, 206, 198],
                [188, 255, 248],
            ],
            Self::Ember => [
                [24, 12, 8],
                [76, 30, 14],
                [170, 68, 24],
                [242, 130, 44],
                [255, 224, 168],
            ],
            Self::Tide => [
                [8, 18, 32],
                [16, 52, 92],
                [28, 118, 178],
                [68, 194, 238],
                [202, 246, 255],
            ],
            Self::Orchid => [
                [22, 10, 28],
                [66, 26, 86],
                [140, 56, 176],
                [214, 110, 238],
                [250, 214, 255],
            ],
            Self::Glacier => [
                [14, 20, 28],
                [38, 62, 82],
                [88, 136, 168],
                [160, 212, 236],
                [236, 250, 255],
            ],
            Self::Solar => [
                [24, 18, 6],
                [76, 56, 14],
                [168, 122, 24],
                [242, 194, 56],
                [255, 246, 190],
            ],
            Self::Rose => [
                [28, 10, 16],
                [84, 24, 42],
                [176, 50, 82],
                [242, 108, 142],
                [255, 216, 228],
            ],
            Self::Cobalt => [
                [8, 14, 34],
                [20, 40, 108],
                [46, 94, 204],
                [98, 164, 255],
                [212, 234, 255],
            ],
        }
    }
}

/// A live browser viewport frame (downsampled RGB grid) shown on the overlay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveViewport {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// Emotional/activity state of the companion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mood {
    #[default]
    Neutral,
    Happy,
    Thinking,
    Speaking,
    Listening,
    Upset,
    Tired,
}

/// Short emote badge (`[hype]`, `[think]`, etc.).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Emote {
    #[default]
    None,
    Ask,
    Idea,
    Note,
    Hype,
    Error,
}

/// Frosted dark glass surface tokens matching Roamies (`glass.js`).
pub mod glass {
    pub const BG: [u8; 4] = [14, 17, 22, 232];
    pub const BG_ALT: [u8; 4] = [22, 27, 35, 240];
    pub const HOVER_BG: [u8; 4] = [32, 42, 54, 245];
    pub const PRESSED_BG: [u8; 4] = [42, 56, 72, 250];
    pub const BORDER: [u8; 4] = [255, 255, 255, 34];
    pub const TEXT: [u8; 4] = [238, 242, 247, 255];
    pub const MUTED: [u8; 4] = [154, 166, 182, 255];
    pub const INK_TEAL: [u8; 4] = [45, 212, 191, 255];
    pub const INK_HALO: [u8; 4] = [6, 24, 26, 200];
    pub const ALLOW_BG: [u8; 4] = [22, 128, 96, 235];
    pub const DENY_BG: [u8; 4] = [156, 48, 56, 235];
    pub const CLOSE_HOVER_BG: [u8; 4] = [156, 48, 56, 235];
    pub const CLOSE_PRESSED_BG: [u8; 4] = [202, 66, 78, 250];
    pub const CLOSE_HOVER_BORDER: [u8; 4] = [248, 130, 136, 255];
    pub const CLOSE_TEXT: [u8; 4] = [255, 244, 245, 255];
}
