//! Pure UI state model shared by the reducer, scene builder, renderer and gateway worker.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::input::{HitRect, TextEditor};

pub const MAX_CARDS: usize = 6;
pub const MAX_CAPTION_RAW_CHARS: usize = 16_000;
pub const MAX_CARD_TEXT_CHARS: usize = 4_096;
pub const MAX_PREVIEW_CHARS: usize = 1_200;
pub const MAX_CHOICES: usize = 8;
pub const MAX_ACTIVITY_CHARS: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Look {
    Weft,
    Kiln,
    Orchard,
    Dusk,
    Carbon,
    Newsprint,
}

impl Look {
    pub const ALL: [Look; 6] = [
        Look::Weft,
        Look::Kiln,
        Look::Orchard,
        Look::Dusk,
        Look::Carbon,
        Look::Newsprint,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Look::Weft => "weft",
            Look::Kiln => "kiln",
            Look::Orchard => "orchard",
            Look::Dusk => "dusk",
            Look::Carbon => "carbon",
            Look::Newsprint => "newsprint",
        }
    }

    pub fn parse(raw: &str) -> Option<Look> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "weft" | "vikram" | "classic" => Some(Look::Weft),
            "kiln" | "ember" | "adrian" | "ultron" => Some(Look::Kiln),
            "orchard" | "orchid" | "sarah" | "rose" | "anime" => Some(Look::Orchard),
            "dusk" | "tide" | "jarvis" | "cobalt" | "ultren" => Some(Look::Dusk),
            "carbon" | "glacier" | "glayos" => Some(Look::Carbon),
            "newsprint" | "solar" | "rita" => Some(Look::Newsprint),
            _ => None,
        }
    }

    pub fn next(self) -> Look {
        let idx = Look::ALL.iter().position(|l| *l == self).unwrap_or(0);
        Look::ALL[(idx + 1) % Look::ALL.len()]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Form {
    Knot,
    Spindle,
    Reed,
}

impl Form {
    pub const ALL: [Form; 3] = [Form::Knot, Form::Spindle, Form::Reed];

    pub fn name(self) -> &'static str {
        match self {
            Form::Knot => "knot",
            Form::Spindle => "spindle",
            Form::Reed => "reed",
        }
    }

    pub fn parse(raw: &str) -> Option<Form> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "knot" | "companion" | "sphere" => Some(Form::Knot),
            "spindle" | "blob" => Some(Form::Spindle),
            "reed" | "cursor" | "hologram" => Some(Form::Reed),
            _ => None,
        }
    }

    pub fn next(self) -> Form {
        let idx = Form::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Form::ALL[(idx + 1) % Form::ALL.len()]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Docked,
    Float,
    Rail,
    Paired,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Docked => "docked",
            Mode::Float => "float",
            Mode::Rail => "rail",
            Mode::Paired => "paired",
        }
    }

    pub fn parse(raw: &str) -> Option<Mode> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "docked" | "dock" => Some(Mode::Docked),
            "float" | "cursor" => Some(Mode::Float),
            "rail" | "notch" | "sidebar" => Some(Mode::Rail),
            "paired" | "both" => Some(Mode::Paired),
            _ => None,
        }
    }

    pub fn next(self) -> Mode {
        match self {
            Mode::Docked => Mode::Float,
            Mode::Float => Mode::Rail,
            Mode::Rail => Mode::Paired,
            Mode::Paired => Mode::Docked,
        }
    }
}

/// Selectable orb/avatar renderer styles (all drawn in Canvas 2D by the web UI).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Avatar {
    PixelReactor,
    HolographicGlobe,
    ParticleRingCore,
    PixelParticleSphere,
    DigitalShardOrb,
    WavePixelCore,
    OrbitPixelSystem,
    MeshPixelSphere,
    AiCrystal,
    HybridCore,
}

impl Avatar {
    pub const ALL: [Avatar; 10] = [
        Avatar::PixelReactor,
        Avatar::HolographicGlobe,
        Avatar::ParticleRingCore,
        Avatar::PixelParticleSphere,
        Avatar::DigitalShardOrb,
        Avatar::WavePixelCore,
        Avatar::OrbitPixelSystem,
        Avatar::MeshPixelSphere,
        Avatar::AiCrystal,
        Avatar::HybridCore,
    ];

    /// Stable identifier shared with the JavaScript orb registry.
    pub fn name(self) -> &'static str {
        match self {
            Avatar::PixelReactor => "pixel-reactor",
            Avatar::HolographicGlobe => "holographic-globe",
            Avatar::ParticleRingCore => "particle-ring-core",
            Avatar::PixelParticleSphere => "pixel-particle-sphere",
            Avatar::DigitalShardOrb => "digital-shard-orb",
            Avatar::WavePixelCore => "wave-pixel-core",
            Avatar::OrbitPixelSystem => "orbit-pixel-system",
            Avatar::MeshPixelSphere => "mesh-pixel-sphere",
            Avatar::AiCrystal => "ai-crystal",
            Avatar::HybridCore => "hybrid-core",
        }
    }

    /// Human-readable label shown in the index menu.
    pub fn label(self) -> &'static str {
        match self {
            Avatar::PixelReactor => "Pixel Reactor",
            Avatar::HolographicGlobe => "Holographic Globe",
            Avatar::ParticleRingCore => "Particle Ring Core",
            Avatar::PixelParticleSphere => "Pixel Particle Sphere",
            Avatar::DigitalShardOrb => "Digital Shard Orb",
            Avatar::WavePixelCore => "Wave Pixel Core",
            Avatar::OrbitPixelSystem => "Orbit Pixel System",
            Avatar::MeshPixelSphere => "Mesh Pixel Sphere",
            Avatar::AiCrystal => "AI Crystal",
            Avatar::HybridCore => "Hybrid Core",
        }
    }

    pub fn parse(raw: &str) -> Option<Avatar> {
        let norm = raw
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '_'], "-");
        match norm.as_str() {
            "pixel-reactor" | "reactor" | "01" => Some(Avatar::PixelReactor),
            "holographic-globe" | "globe" | "holo-globe" | "02" => {
                Some(Avatar::HolographicGlobe)
            }
            "particle-ring-core" | "particle-ring" | "ring" | "03" => {
                Some(Avatar::ParticleRingCore)
            }
            "pixel-particle-sphere" | "pixel-sphere" | "particle-sphere" | "04" => {
                Some(Avatar::PixelParticleSphere)
            }
            "digital-shard-orb" | "digital-shard" | "shard" | "05" => {
                Some(Avatar::DigitalShardOrb)
            }
            "wave-pixel-core" | "wave" | "06" => Some(Avatar::WavePixelCore),
            "orbit-pixel-system" | "orbit" | "orbit-system" | "07" => {
                Some(Avatar::OrbitPixelSystem)
            }
            "mesh-pixel-sphere" | "mesh-sphere" | "mesh" | "08" => {
                Some(Avatar::MeshPixelSphere)
            }
            "ai-crystal" | "crystal" | "09" => Some(Avatar::AiCrystal),
            "hybrid-core" | "hybrid" | "jarvis" | "jarvis+" | "default" | "10" => {
                Some(Avatar::HybridCore)
            }
            _ => None,
        }
    }

    pub fn next(self) -> Avatar {
        let idx = Avatar::ALL.iter().position(|a| *a == self).unwrap_or(9);
        Avatar::ALL[(idx + 1) % Avatar::ALL.len()]
    }

    /// Legacy `--form` presets map onto three representative avatars.
    pub fn from_form(form: Form) -> Avatar {
        match form {
            Form::Knot => Avatar::HybridCore,
            Form::Spindle => Avatar::HolographicGlobe,
            Form::Reed => Avatar::OrbitPixelSystem,
        }
    }
}

pub const ACCEPTED_AVATARS: &str = "pixel-reactor, holographic-globe, particle-ring-core, pixel-particle-sphere, digital-shard-orb, wave-pixel-core, orbit-pixel-system, mesh-pixel-sphere, ai-crystal, hybrid-core";

pub const ACCEPTED_MODES: &str =
    "docked, float, rail, paired (aliases: dock, cursor, notch, sidebar, both)";
pub const ACCEPTED_FORMS: &str =
    "knot, spindle, reed (aliases: companion, sphere, blob, cursor, hologram)";
pub const ACCEPTED_LOOKS: &str = "weft, kiln, orchard, dusk, carbon, newsprint";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mood {
    Neutral,
    Listening,
    Thinking,
    Speaking,
    Happy,
    Concerned,
    Attention,
}

impl Mood {
    pub fn label(self) -> &'static str {
        match self {
            Mood::Neutral => "REST",
            Mood::Listening => "LISTENING",
            Mood::Thinking => "THINKING",
            Mood::Speaking => "SPEAKING",
            Mood::Happy => "HAPPY",
            Mood::Concerned => "CONCERNED",
            Mood::Attention => "ATTENTION",
        }
    }

    /// Maps gateway `pet_frame` mood names; unknown values rest at neutral.
    pub fn from_pet_frame(raw: &str) -> Mood {
        match raw.trim().to_ascii_lowercase().as_str() {
            "neutral" => Mood::Neutral,
            "happy" | "hype" => Mood::Happy,
            "upset" | "sad" | "shout" => Mood::Concerned,
            "thinking" => Mood::Thinking,
            "dizzy" | "tired" | "sleepy" => Mood::Neutral,
            _ => Mood::Neutral,
        }
    }

    /// Maps companion_say / notice mood hints; returns None when unrecognised.
    pub fn from_companion_mood(raw: &str) -> Option<Mood> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "remind" | "reminder" | "alert" | "attention" => Some(Mood::Attention),
            "happy" | "hype" => Some(Mood::Happy),
            "upset" | "sad" | "shout" | "error" => Some(Mood::Concerned),
            "thinking" => Some(Mood::Thinking),
            "listening" => Some(Mood::Listening),
            "neutral" => Some(Mood::Neutral),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Emote {
    Hype,
    Idea,
    Note,
    Ask,
    Error,
}

impl Emote {
    pub fn mood(self) -> Option<Mood> {
        match self {
            Emote::Hype | Emote::Idea => Some(Mood::Happy),
            Emote::Ask => Some(Mood::Listening),
            Emote::Error => Some(Mood::Concerned),
            Emote::Note => None,
        }
    }
}

const EMOTE_TAGS: [(&str, Emote); 5] = [
    ("[hype]", Emote::Hype),
    ("[idea]", Emote::Idea),
    ("[note]", Emote::Note),
    ("[ask]", Emote::Ask),
    ("[error]", Emote::Error),
];

/// Strips `[hype]`, `[idea]`, `[note]`, `[ask]`, `[error]` tags (case-insensitive) from
/// streamed text. A trailing incomplete tag is withheld until more deltas arrive.
/// Returns the visible text and the last recognised emote.
pub fn strip_emotes(raw: &str) -> (String, Option<Emote>) {
    let lower = raw.to_ascii_lowercase();
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut emote = None;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let rest = &lower[i..];
            let mut matched = false;
            for (tag, e) in EMOTE_TAGS {
                if rest.starts_with(tag) {
                    emote = Some(e);
                    i += tag.len();
                    matched = true;
                    break;
                }
            }
            if matched {
                continue;
            }
            // A trailing proper prefix of a known tag is withheld until the rest arrives.
            if EMOTE_TAGS
                .iter()
                .any(|(tag, _)| rest.len() < tag.len() && tag.starts_with(rest))
            {
                break;
            }
        }
        if let Some(ch) = raw[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    (out, emote)
}

/// Truncates to at most `max` chars, appending an ellipsis when shortened.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Keeps at most `max` chars from the tail of a string (used for bounded captions).
pub fn keep_tail_chars(s: &mut String, max: usize) {
    let count = s.chars().count();
    if count <= max {
        return;
    }
    let skip = count - max;
    let byte = s
        .char_indices()
        .nth(skip)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    s.replace_range(..byte, "");
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Connection {
    NoGateway,
    Connecting,
    Live,
    Reconnecting {
        attempt: u32,
        next_retry_in_ms: u64,
        reason: String,
    },
    Fatal {
        reason: String,
    },
}

impl Connection {
    pub fn is_live(&self) -> bool {
        matches!(self, Connection::Live)
    }

    pub fn is_offline(&self) -> bool {
        matches!(
            self,
            Connection::Reconnecting { .. } | Connection::Fatal { .. }
        )
    }

    /// Rail pill label. "Live" is only ever produced by an open SSE stream.
    pub fn pill_label(&self) -> String {
        match self {
            Connection::NoGateway => "No gateway configured".to_owned(),
            Connection::Connecting => "Connecting…".to_owned(),
            Connection::Live => "Live".to_owned(),
            Connection::Reconnecting {
                next_retry_in_ms, ..
            } => {
                let secs = next_retry_in_ms.div_ceil(1000).max(1);
                format!("Reconnecting in {secs}s")
            }
            Connection::Fatal { .. } => "Stream error".to_owned(),
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Connection::Reconnecting { reason, .. } | Connection::Fatal { reason } => reason,
            _ => "",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionData {
    pub permission: String,
    pub label: String,
    pub options: Vec<PermissionOption>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionsState {
    pub data: Option<PermissionData>,
    pub error: Option<String>,
    pub loading: bool,
    pub disabled: bool,
    pub attempted: bool,
}

impl PermissionsState {
    /// Next posture value in server order, wrapping around; None until options load.
    pub fn next_value(&self) -> Option<String> {
        let data = self.data.as_ref()?;
        if data.options.is_empty() {
            return None;
        }
        let current = data
            .options
            .iter()
            .position(|o| o.value == data.permission)
            .unwrap_or(data.options.len() - 1);
        let next = (current + 1) % data.options.len();
        Some(data.options[next].value.clone())
    }

    pub fn chip_label(&self) -> String {
        if self.disabled {
            return "Locked".to_owned();
        }
        match &self.data {
            Some(data) => data.label.clone(),
            None if self.loading => "Checking…".to_owned(),
            None => "Unavailable".to_owned(),
        }
    }

    pub fn row_value(&self) -> String {
        if self.disabled {
            return "Locked".to_owned();
        }
        if self.loading {
            return "Checking…".to_owned();
        }
        match &self.data {
            Some(data) => data.label.clone(),
            None => "Unavailable".to_owned(),
        }
    }
}

pub fn is_auth_error(error: &str) -> bool {
    error.starts_with("HTTP 401") || error.starts_with("HTTP 403")
}

#[derive(Clone, Debug, PartialEq)]
pub enum CardKind {
    Approval {
        tool: String,
        preview: String,
    },
    Question {
        question: String,
        choices: Vec<String>,
        answer: TextEditor,
    },
    Notice {
        title: String,
        text: String,
    },
}

impl CardKind {
    pub fn is_notice(&self) -> bool {
        matches!(self, CardKind::Notice { .. })
    }

    pub fn is_question(&self) -> bool {
        matches!(self, CardKind::Question { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardAction {
    Allow,
    Deny,
    AnswerChoice(usize),
    AnswerText,
}

impl CardAction {
    pub fn label(self) -> &'static str {
        match self {
            CardAction::Allow => "Approving…",
            CardAction::Deny => "Denying…",
            CardAction::AnswerChoice(_) | CardAction::AnswerText => "Sending…",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub request_id: String,
    pub session_id: String,
    pub kind: CardKind,
    pub created_ms: u64,
    pub busy: Option<CardAction>,
    pub error: Option<String>,
}

impl Card {
    pub fn is_question(&self) -> bool {
        self.kind.is_question()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Focus {
    None,
    Shuttle,
    Card(String),
}

/// Hit targets exposed by the scene. The host resolves pointer coordinates to these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitTarget {
    Presence,
    MenuButton,
    ShuttleInput,
    SendOrStop,
    IndexAsk,
    IndexStop,
    IndexPermission,
    IndexLook,
    IndexForm,
    IndexMode,
    IndexAvatar,
    IndexQuit,
    ApprovalAllow(String),
    ApprovalDeny(String),
    QuestionChoice { request_id: String, index: usize },
    QuestionInput(String),
    QuestionSubmit(String),
    CardDismiss(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Submit,
    Interrupt,
    Allow,
    Deny,
    Answer,
    SetPermission,
    FetchPermissions,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingAction {
    pub kind: ActionKind,
    pub request_id: Option<String>,
    pub prompt: Option<String>,
    pub session_id: Option<String>,
    pub allow: bool,
    pub answer: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GatewayEvent {
    pub session_id: String,
    pub ts_ms: u64,
    pub kind: String,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GatewayUpdate {
    Connection(Connection),
    Event(GatewayEvent),
    ActionDone {
        action_id: u64,
        result: Result<Value, String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct DragState {
    pub start_pos: (f32, f32),
    pub last_x: f32,
    pub last_y: f32,
    pub acc_x: f32,
    pub acc_y: f32,
    pub moved: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PressedState {
    pub target: HitTarget,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug)]
pub struct UiState {
    pub look: Look,
    pub form: Form,
    pub avatar: Avatar,
    pub mode: Mode,
    pub gateway_configured: bool,
    pub connection: Connection,
    pub mood: Mood,
    pub mood_since_ms: u64,
    pub pet_mood: Mood,
    pub turn_mood: Mood,
    pub emote_mood: Option<Mood>,
    pub voice_listening: bool,
    pub turn_active: bool,
    pub streaming: bool,
    pub caption_raw: String,
    pub caption: String,
    pub caption_session: Option<String>,
    pub activity: Option<String>,
    pub shuttle_open: bool,
    pub shuttle_draft: TextEditor,
    pub shuttle_error: Option<String>,
    pub cards: Vec<Card>,
    pub focus: Focus,
    pub index_open: bool,
    pub permissions: PermissionsState,
    pub permission_row_error: Option<String>,
    pub float_pos: Option<(f32, f32)>,
    pub viewport: (f32, f32),
    pub cluster_size: (f32, f32),
    pub hits: Vec<HitRect>,
    pub hover: Option<HitTarget>,
    pub drag: Option<DragState>,
    pub pressed: Option<PressedState>,
    pub voice_level: f32,
    pub level_env: f32,
    pub voice_last_ms: u64,
    pub last_tick_ms: Option<u64>,
    pub now_ms: u64,
    pub seq: u64,
    pub next_action_id: u64,
    pub notice_seq: u64,
    pub pending_actions: BTreeMap<u64, PendingAction>,
}

impl UiState {
    pub fn new(mode: Mode, form: Form, look: Look, gateway_configured: bool) -> Self {
        Self {
            look,
            form,
            avatar: Avatar::from_form(form),
            mode,
            gateway_configured,
            connection: if gateway_configured {
                Connection::Connecting
            } else {
                Connection::NoGateway
            },
            mood: Mood::Neutral,
            mood_since_ms: 0,
            pet_mood: Mood::Neutral,
            turn_mood: Mood::Neutral,
            emote_mood: None,
            voice_listening: false,
            turn_active: false,
            streaming: false,
            caption_raw: String::new(),
            caption: String::new(),
            caption_session: None,
            activity: None,
            shuttle_open: false,
            shuttle_draft: TextEditor::new(),
            shuttle_error: None,
            cards: Vec::new(),
            focus: Focus::None,
            index_open: false,
            permissions: PermissionsState::default(),
            permission_row_error: None,
            float_pos: None,
            viewport: (1920.0, 1080.0),
            cluster_size: (360.0, 44.0),
            hits: Vec::new(),
            hover: None,
            drag: None,
            pressed: None,
            voice_level: 0.0,
            level_env: 0.0,
            voice_last_ms: 0,
            last_tick_ms: None,
            now_ms: 0,
            seq: 0,
            next_action_id: 1,
            notice_seq: 0,
            pending_actions: BTreeMap::new(),
        }
    }

    pub fn cloth_visible(&self) -> bool {
        if matches!(self.mode, Mode::Paired) {
            return true;
        }
        self.turn_active || !self.caption.is_empty()
    }

    pub fn cloth_status(&self) -> String {
        let mut status = format!("VIKRAM / {}", self.mood.label());
        if let Some(activity) = &self.activity
            && !activity.is_empty()
        {
            status.push_str(" · ");
            status.push_str(&truncate_chars(activity, 30));
        }
        status
    }

    pub fn needs_keyboard(&self) -> bool {
        self.shuttle_open || self.index_open || self.cards.iter().any(|c| c.is_question())
    }

    pub fn voice_speaking(&self) -> bool {
        self.level_env > 0.02
    }

    /// Recomputes the visible mood from voice, turn, cards, emote tags and pet hints.
    pub fn recompute_mood(&mut self, now_ms: u64) {
        let next = if self.voice_speaking() {
            Mood::Speaking
        } else if self.voice_listening {
            Mood::Listening
        } else if let Some(m) = self.emote_mood {
            m
        } else if self.turn_active {
            match self.turn_mood {
                Mood::Neutral | Mood::Attention | Mood::Listening | Mood::Speaking => {
                    Mood::Thinking
                }
                other => other,
            }
        } else if self.has_attention_cards() {
            Mood::Attention
        } else {
            self.pet_mood
        };
        self.set_mood(next, now_ms);
    }

    pub fn set_mood(&mut self, mood: Mood, now_ms: u64) {
        if self.mood != mood {
            self.mood = mood;
            self.mood_since_ms = now_ms;
        }
    }

    /// True when the scene may animate at the fast frame cadence.
    pub fn is_animating(&self) -> bool {
        self.needs_keyboard()
            || self.turn_active
            || self.streaming
            || self.voice_speaking()
            || self.voice_listening
            || self.drag.is_some()
            || self.mood != Mood::Neutral
            || matches!(
                self.connection,
                Connection::Connecting | Connection::Reconnecting { .. } | Connection::Fatal { .. }
            )
    }

    pub fn question_card(&self, request_id: &str) -> Option<&Card> {
        self.cards
            .iter()
            .find(|c| c.request_id == request_id && c.is_question())
    }

    pub fn question_card_mut(&mut self, request_id: &str) -> Option<&mut Card> {
        self.cards
            .iter_mut()
            .find(|c| c.request_id == request_id && c.is_question())
    }

    pub fn card(&self, request_id: &str) -> Option<&Card> {
        self.cards.iter().find(|c| c.request_id == request_id)
    }

    pub fn card_mut(&mut self, request_id: &str) -> Option<&mut Card> {
        self.cards.iter_mut().find(|c| c.request_id == request_id)
    }

    pub fn first_question_id(&self) -> Option<String> {
        self.cards
            .iter()
            .find(|c| c.is_question())
            .map(|c| c.request_id.clone())
    }

    pub fn has_attention_cards(&self) -> bool {
        self.cards.iter().any(|c| match &c.kind {
            CardKind::Approval { .. } => true,
            CardKind::Notice { title, .. } => title == "REMINDER",
            CardKind::Question { .. } => false,
        })
    }

    /// Stores the latest scene layout so pointer hit-testing and float clamping stay current.
    pub fn sync_layout(&mut self, width: f32, height: f32, hits: Vec<HitRect>) {
        self.cluster_size = (width, height);
        self.hits = hits;
        if let Some(pos) = self.float_pos {
            self.float_pos = Some(crate::geom::clamp_float_pos(
                pos,
                self.cluster_size,
                self.viewport,
            ));
        }
    }

    pub fn set_viewport(&mut self, width: f32, height: f32) {
        if width > 0.0 && height > 0.0 {
            self.viewport = (width, height);
            if let Some(pos) = self.float_pos {
                self.float_pos = Some(crate::geom::clamp_float_pos(
                    pos,
                    self.cluster_size,
                    self.viewport,
                ));
            }
        }
    }

    pub fn current_float_pos(&self) -> (f32, f32) {
        self.float_pos
            .unwrap_or_else(|| crate::geom::default_float_pos(self.cluster_size, self.viewport))
    }

    pub fn next_action_id(&mut self) -> u64 {
        let id = self.next_action_id;
        self.next_action_id = self.next_action_id.wrapping_add(1).max(1);
        id
    }

    pub fn next_submission_id(&mut self, now_ms: u64) -> String {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        format!("ui-{now_ms}-{seq}")
    }
}
