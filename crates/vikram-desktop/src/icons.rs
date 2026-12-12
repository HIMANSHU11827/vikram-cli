// Lucide icons (ISC License, https://lucide.dev) — vendored SVGs under assets/icons/.

use gpui::{Hsla, Svg, prelude::*, px, svg};

/// Vendored Lucide set; some glyphs land with their surfaces (cron, skills).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    ArrowLeftRight,
    AudioLines,
    Bot,
    CalendarClock,
    Check,
    ChevronDown,
    ChevronRight,
    Command,
    Download,
    Eye,
    FileText,
    Folder,
    Globe,
    Home,
    Layers,
    LayoutGrid,
    MessageSquare,
    Mic,
    PanelLeft,
    PanelRight,
    Paperclip,
    Pause,
    Pin,
    Play,
    Plus,
    RefreshCw,
    Search,
    SendHorizontal,
    Settings,
    Shield,
    Sparkles,
    Square,
    Terminal,
    Trash,
    Trash2,
    X,
    Zap,
}

impl Icon {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Icon::ArrowLeftRight => include_bytes!("../assets/icons/arrow-left-right.svg"),
            Icon::AudioLines => include_bytes!("../assets/icons/audio-lines.svg"),
            Icon::Bot => include_bytes!("../assets/icons/bot.svg"),
            Icon::CalendarClock => include_bytes!("../assets/icons/calendar-clock.svg"),
            Icon::Check => include_bytes!("../assets/icons/check.svg"),
            Icon::ChevronDown => include_bytes!("../assets/icons/chevron-down.svg"),
            Icon::ChevronRight => include_bytes!("../assets/icons/chevron-right.svg"),
            Icon::Command => include_bytes!("../assets/icons/command.svg"),
            Icon::Download => include_bytes!("../assets/icons/download.svg"),
            Icon::Eye => include_bytes!("../assets/icons/eye.svg"),
            Icon::FileText => include_bytes!("../assets/icons/file-text.svg"),
            Icon::Folder => include_bytes!("../assets/icons/folder.svg"),
            Icon::Globe => include_bytes!("../assets/icons/globe.svg"),
            Icon::Home => include_bytes!("../assets/icons/home.svg"),
            Icon::Layers => include_bytes!("../assets/icons/layers.svg"),
            Icon::LayoutGrid => include_bytes!("../assets/icons/layout-grid.svg"),
            Icon::MessageSquare => include_bytes!("../assets/icons/message-square.svg"),
            Icon::Mic => include_bytes!("../assets/icons/mic.svg"),
            Icon::PanelLeft => include_bytes!("../assets/icons/panel-left.svg"),
            Icon::PanelRight => include_bytes!("../assets/icons/panel-right.svg"),
            Icon::Paperclip => include_bytes!("../assets/icons/paperclip.svg"),
            Icon::Pause => include_bytes!("../assets/icons/pause.svg"),
            Icon::Pin => include_bytes!("../assets/icons/pin.svg"),
            Icon::Play => include_bytes!("../assets/icons/play.svg"),
            Icon::Plus => include_bytes!("../assets/icons/plus.svg"),
            Icon::RefreshCw => include_bytes!("../assets/icons/refresh-cw.svg"),
            Icon::Search => include_bytes!("../assets/icons/search.svg"),
            Icon::SendHorizontal => include_bytes!("../assets/icons/send-horizontal.svg"),
            Icon::Settings => include_bytes!("../assets/icons/settings.svg"),
            Icon::Shield => include_bytes!("../assets/icons/shield.svg"),
            Icon::Sparkles => include_bytes!("../assets/icons/sparkles.svg"),
            Icon::Square => include_bytes!("../assets/icons/square.svg"),
            Icon::Terminal => include_bytes!("../assets/icons/terminal.svg"),
            Icon::Trash => include_bytes!("../assets/icons/trash.svg"),
            Icon::Trash2 => include_bytes!("../assets/icons/trash-2.svg"),
            Icon::X => include_bytes!("../assets/icons/x.svg"),
            Icon::Zap => include_bytes!("../assets/icons/zap.svg"),
        }
    }
}

pub fn icon(kind: Icon, size: f32, color: Hsla) -> Svg {
    svg().data(kind.bytes()).size(px(size)).text_color(color)
}
