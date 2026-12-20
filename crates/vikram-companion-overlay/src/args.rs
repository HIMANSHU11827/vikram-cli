//! The command line: the flags, hand-parsed so the parse errors are ours.

use std::fmt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use vikram_companion::{Form, Look, Size};

use crate::bridge;
use crate::gateway_v2;
use crate::mode::{Mode, UnknownMode};
use crate::presence::Entrance;

/// The renderer's typical desktop unit; also the default sphere scale.
pub const DEFAULT_UNIT: f32 = 340.0;

/// How much empty space the window keeps around the sphere, for its bloom.
pub const WINDOW_PADDING: f64 = 16.0;

/// The smallest window worth creating.
pub const MIN_SIZE: u32 = 32;

/// The largest window the overlay will allocate for: 4096² × 4 bytes is 64 MiB of shared memory,
/// and anything past that is a typo rather than a desktop.
pub const MAX_SIZE: u32 = 4096;

/// The smallest renderer unit: the sphere's radius is `unit · 0.15`, so below this the body is
/// smaller than the LED pitch it is drawn on.
pub const MIN_UNIT: f32 = 64.0;

/// The largest renderer unit. The LED cell is `4·round(unit/110·1.3/4)` device pixels, so past
/// this a single cell outgrows the bubble's own type.
pub const MAX_UNIT: f32 = 2000.0;

/// Every name `--form` accepts, in the order the usage text lists them.
const FORM_NAMES: [&str; 3] = ["sphere", "blob", "cursor"];

/// The usage text, printed for `--help` and for a bad argument.
pub const USAGE: &str = "\
vikram-companion-overlay — the Vikram companion as a click-through desktop sphere

usage: vikram-companion-overlay [--mode cursor|docked] [--connect [URL]] [--gateway-v2 [URL]]
                             [--exit-after-secs N]
                             [--entrance materialize|crt|drop|none] [--form sphere|blob|cursor]
                             [--look NAME] [--output NAME|INDEX] [--small] [--size PX] [--unit U]
                             [--dump-frame PATH.ppm] [--reset-pin] [--reduce-motion]

  --mode cursor|docked   where the sphere lives (default: cursor; set at launch)
  --output NAME|INDEX    put the sphere on this monitor: a wl-output name (HDMI-A-1,
                         case-insensitive) or a 0-based index (1 is the second monitor).
                         An unknown name or an out-of-range index keeps the first output
                         and says so (default: the compositor's pick). A chosen output is
                         followed across hot-plug: if it appears later the sphere moves
                         to it, and if it goes away the sphere moves to the first output
                         that remains
  --connect [URL]        follow the event stream of a running `vikram link serve`
                         (default: ws://127.0.0.1:7717/events; VIKRAM_LINK_TOKEN is sent as
                         the token when it is set). Without it, the sphere just idles.
  --gateway-v2 [URL]     follow the V3 Gateway v2 SSE stream of `vikram serve` / `vikram web`
                         (default: http://127.0.0.1:4096/v2/events, or VIKRAM_GATEWAY_URL when set;
                         VIKRAM_GATEWAY_TOKEN is sent as Bearer auth when set)
  --exit-after-secs N    stop after N seconds; useful for a smoke run
  --entrance KIND        the entrance played on the first frame and on every wake
                         (default: materialize; none is the static start)
  --size PX              side of the square window in logical pixels (32..4096)
  --unit U               renderer unit, which sets the sphere radius (64..2000, default: 340)
  --form sphere|blob|cursor   which body is drawn inside the frame (default: sphere;
                         blob is the Bayer-dithered metaball; cursor is the reticle form,
                         with no emote or readout; this is not --mode placement)
  --look NAME            palette look: vikram, ember, tide, orchid, glacier, solar, rose,
                         cobalt (default: vikram; case-insensitive)
  --small                draw the body at half scale; the window frame stays globe-sized
  --dump-frame PATH.ppm  render one default frame at the --unit/--size dimensions and write it
                         as a binary PPM, then exit without opening a Wayland surface
  --reset-pin            ignore and delete the saved pin, docking bottom-right
  --auto-hide            fade the sphere away after a while with nothing happening
                         (default: it stays where it is)
  --reduce-motion        freeze spin, ripple, breath and the thinking scan; keep the colour and
                         the heart (default: full motion; VIKRAM_REDUCED_MOTION=1 does the same)
  -h, --help             print this text and exit
";

/// A parsed command line.
#[derive(Clone, Debug, PartialEq)]
pub struct Args {
    pub mode: Mode,
    /// The link server's event stream to follow, when one was asked for.
    pub connect: Option<String>,
    /// The V3 Gateway v2 SSE stream to follow, when `--gateway-v2` was passed.
    pub gateway_v2: Option<String>,
    /// Stop after this many seconds, when given.
    pub exit_after: Option<Duration>,
    /// The entrance played once on the first frame.
    pub entrance: Entrance,
    /// An explicit window side, in logical pixels.
    pub size: Option<u32>,
    pub unit: f32,
    /// Which body is drawn inside the frame: the globe, or the cursor reticle. Distinct from
    /// `mode`, which is only where the frame is placed; `--small` is this body's scale, not
    /// the window's `size` above.
    pub form: Form,
    /// Palette look used for every frame. Geometry does not depend on it.
    pub look: Look,
    /// Draw the body at half scale (`Size::Small`); see [`Args::body_size`].
    pub small: bool,
    /// Write one default frame to this PPM path and exit, before any Wayland surface is opened.
    pub dump_frame: Option<PathBuf>,
    /// Forget the saved pin: the sphere docks bottom-right, and the file is deleted.
    pub reset_pin: bool,
    /// Fade away when nothing has happened for a while. Off by default: a companion that was
    /// turned on is meant to stay visible.
    pub auto_hide: bool,
    /// Freeze the animated terms: spin, ripple, breath and the thinking scan.
    pub reduced_motion: bool,
    /// Which monitor to place the sphere on: a wl-output name or a 0-based index, as given.
    /// `None` is the compositor's own pick, which is what the overlay always did. Resolution
    /// against the live output list happens in the surface (see `layout::resolve_output`).
    pub output: Option<String>,
    pub help: bool,
}

impl Args {
    /// The renderer scale `--small` asks for. Named apart from the window's `size` so the two
    /// cannot be confused: the frame keeps the globe's size either way.
    pub fn body_size(&self) -> Size {
        if self.small {
            Size::Small
        } else {
            Size::Default
        }
    }
}

impl Default for Args {
    fn default() -> Self {
        Self {
            mode: Mode::DEFAULT,
            connect: None,
            gateway_v2: None,
            exit_after: None,
            entrance: Entrance::default(),
            size: None,
            unit: DEFAULT_UNIT,
            form: Form::Sphere,
            look: Look::Vikram,
            small: false,
            dump_frame: None,
            reset_pin: false,
            auto_hide: false,
            reduced_motion: false,
            output: None,
            help: false,
        }
    }
}

/// A command line that cannot be understood.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgError {
    UnknownFlag(String),
    MissingValue(&'static str),
    BadNumber { flag: &'static str, value: String },
    BadUrl(String),
    BadGatewayUrl(String),
    UnknownMode(UnknownMode),
    UnknownEntrance(String),
    UnknownForm(String),
    UnknownLook(String),
    TooSmall(u32),
    TooLarge(u32),
    UnitOutOfRange(String),
}

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArgError::UnknownFlag(flag) => {
                write!(f, "unrecognised argument {flag:?}; see --help")
            }
            ArgError::MissingValue(flag) => write!(f, "{flag} needs a value"),
            ArgError::BadNumber { flag, value } => {
                write!(f, "{flag} expects a number, got {value:?}")
            }
            ArgError::BadUrl(url) => write!(
                f,
                "--connect expects a ws:// URL, got {:?}: the link server prints \
                 http://host:port, and its event stream is ws://host:port/events",
                bridge::redact_url(url)
            ),
            ArgError::BadGatewayUrl(url) => write!(
                f,
                "--gateway-v2 expects an http:// URL, got {:?}",
                bridge::redact_url(url)
            ),
            ArgError::UnknownMode(error) => write!(f, "{error}"),
            ArgError::UnknownEntrance(entrance) => write!(
                f,
                "unknown entrance {entrance:?}; expected one of {}",
                Entrance::NAMES.join(", ")
            ),
            ArgError::UnknownForm(form) => write!(
                f,
                "unknown form {form:?}; expected one of {}",
                FORM_NAMES.join(", ")
            ),
            ArgError::UnknownLook(look) => write!(
                f,
                "unknown look {look:?}; expected one of {}",
                Look::NAMES.join(", ")
            ),
            ArgError::TooSmall(size) => {
                write!(f, "--size must be at least {MIN_SIZE} pixels, got {size}")
            }
            ArgError::TooLarge(size) => {
                write!(f, "--size must be at most {MAX_SIZE} pixels, got {size}")
            }
            ArgError::UnitOutOfRange(value) => write!(
                f,
                "--unit must be between {MIN_UNIT:.0} and {MAX_UNIT:.0}, got {value}"
            ),
        }
    }
}

impl std::error::Error for ArgError {}

/// Parse one of [`FORM_NAMES`], ignoring surrounding whitespace and case, like `--mode`.
fn parse_form(text: &str) -> Option<Form> {
    let text = text.trim();
    FORM_NAMES
        .iter()
        .zip([Form::Sphere, Form::Blob, Form::Cursor])
        .find(|(name, _)| name.eq_ignore_ascii_case(text))
        .map(|(_, form)| form)
}

impl From<UnknownMode> for ArgError {
    fn from(error: UnknownMode) -> Self {
        ArgError::UnknownMode(error)
    }
}

/// Parse arguments without the program name.
pub fn parse<I, S>(args: I) -> Result<Args, ArgError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let args: Vec<String> = args.into_iter().map(Into::into).collect();
    let mut parsed = Args::default();
    let mut index = 0;
    while index < args.len() {
        let argument = args[index].clone();
        index += 1;
        match argument.as_str() {
            "-h" | "--help" => parsed.help = true,
            "--dump-frame" => {
                parsed.dump_frame = Some(PathBuf::from(value(&args, &mut index, "--dump-frame")?));
            }
            "--reset-pin" => parsed.reset_pin = true,
            "--auto-hide" => parsed.auto_hide = true,
            "--small" => parsed.small = true,
            "--reduce-motion" => parsed.reduced_motion = true,
            "--mode" => {
                let value = value(&args, &mut index, "--mode")?;
                parsed.mode = Mode::parse(&value).ok_or(UnknownMode(value))?;
            }
            // The URL is optional: bare `--connect` means the loopback server the CLI prints.
            "--connect" => {
                let next = args
                    .get(index)
                    .filter(|value| !value.starts_with('-'))
                    .cloned();
                let url = match next {
                    Some(url) => {
                        index += 1;
                        url
                    }
                    None => bridge::DEFAULT_URL.to_string(),
                };
                if !url.starts_with("ws://") {
                    return Err(ArgError::BadUrl(url));
                }
                parsed.connect = Some(url);
            }
            "--gateway-v2" => {
                let next = args
                    .get(index)
                    .filter(|value| !value.starts_with('-'))
                    .cloned();
                let url = match next {
                    Some(url) => {
                        index += 1;
                        url
                    }
                    None => gateway_v2::DEFAULT_GATEWAY_V2_URL.to_string(),
                };
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err(ArgError::BadGatewayUrl(url));
                }
                parsed.gateway_v2 = Some(url);
            }
            "--exit-after-secs" => {
                let value = value(&args, &mut index, "--exit-after-secs")?;
                let seconds: f64 = value.parse().map_err(|_| ArgError::BadNumber {
                    flag: "--exit-after-secs",
                    value: value.clone(),
                })?;
                if !seconds.is_finite() || seconds < 0.0 {
                    return Err(ArgError::BadNumber {
                        flag: "--exit-after-secs",
                        value,
                    });
                }
                // A finite but enormous number of seconds is still more than `Duration` can hold
                // (`--exit-after-secs 1e19`); converting is a checked operation, not an assertion.
                let exit_after =
                    Duration::try_from_secs_f64(seconds).map_err(|_| ArgError::BadNumber {
                        flag: "--exit-after-secs",
                        value,
                    })?;
                parsed.exit_after = Some(exit_after);
            }
            "--entrance" => {
                let value = value(&args, &mut index, "--entrance")?;
                parsed.entrance =
                    Entrance::parse(&value).ok_or(ArgError::UnknownEntrance(value))?;
            }
            "--form" => {
                let value = value(&args, &mut index, "--form")?;
                parsed.form = parse_form(&value).ok_or(ArgError::UnknownForm(value))?;
            }
            "--look" => {
                let value = value(&args, &mut index, "--look")?;
                parsed.look = Look::parse(&value).ok_or(ArgError::UnknownLook(value))?;
            }
            // Stored verbatim (trimmed): whether the name exists, or the index is in range,
            // only the surface knows, once it has the compositor's output list.
            "--output" => {
                let value = value(&args, &mut index, "--output")?;
                let value = value.trim().to_owned();
                parsed.output = (!value.is_empty()).then_some(value);
            }
            "--size" => {
                let value = value(&args, &mut index, "--size")?;
                let size: u32 = value.parse().map_err(|_| ArgError::BadNumber {
                    flag: "--size",
                    value: value.clone(),
                })?;
                if size < MIN_SIZE {
                    return Err(ArgError::TooSmall(size));
                }
                if size > MAX_SIZE {
                    return Err(ArgError::TooLarge(size));
                }
                parsed.size = Some(size);
            }
            "--unit" => {
                let value = value(&args, &mut index, "--unit")?;
                let unit: f32 = value.parse().map_err(|_| ArgError::BadNumber {
                    flag: "--unit",
                    value: value.clone(),
                })?;
                if !unit.is_finite() || unit <= 0.0 {
                    return Err(ArgError::BadNumber {
                        flag: "--unit",
                        value,
                    });
                }
                if !(MIN_UNIT..=MAX_UNIT).contains(&unit) {
                    return Err(ArgError::UnitOutOfRange(value));
                }
                parsed.unit = unit;
            }
            other => return Err(ArgError::UnknownFlag(other.to_string())),
        }
    }
    set_reduced_motion(parsed.reduced_motion);
    set_launch_output(parsed.output.clone());
    Ok(parsed)
}

/// The environment variable that asks for reduced motion when the flag is absent.
pub const REDUCED_MOTION_ENV: &str = "VIKRAM_REDUCED_MOTION";

/// The environment variable that configures the V3 Gateway v2 SSE endpoint.
pub const GATEWAY_URL_ENV: &str = "VIKRAM_GATEWAY_URL";

/// Resolve the Gateway v2 SSE endpoint from `--gateway-v2` and `VIKRAM_GATEWAY_URL`.
/// Explicit `--gateway-v2 <url>` wins; otherwise a non-empty `VIKRAM_GATEWAY_URL` is used.
pub fn gateway_v2_url(flag: Option<&str>, env: Option<&str>) -> Option<String> {
    if let Some(url) = flag {
        return Some(url.to_owned());
    }
    env.map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
}

/// Whether reduced motion was asked for: the flag wins, and `VIKRAM_REDUCED_MOTION=1` enables it
/// when no flag was given. Any other environment value, or no value, leaves full motion on.
pub fn reduced_motion_enabled(flag: bool, env: Option<&str>) -> bool {
    flag || env.is_some_and(|value| value.trim() == "1")
}

/// The launch flag, recorded by [`parse`] and by `vikram companion`. It lives for the process
/// because the surface has no other channel from the command line: the overlay binary's `main`
/// builds its `Spec` from the parsed flags, and this is the one setting the surface reads itself.
static LAUNCH_REDUCED_MOTION: AtomicBool = AtomicBool::new(false);

/// Record the launch flag for the surface. Called once per process, before `surface::run`.
pub fn set_reduced_motion(on: bool) {
    LAUNCH_REDUCED_MOTION.store(on, Ordering::Relaxed);
}

/// The `--output` selector, recorded by [`parse`] like the reduced-motion flag above, for the
/// same reason: the surface reads its launch choices from here, and a `Spec` field would be a
/// second channel every host (including `vikram companion`, which builds its `Spec` in-process)
/// would have to learn. `None` is no selector: the compositor picks, as it always did.
static LAUNCH_OUTPUT: Mutex<Option<String>> = Mutex::new(None);

/// Record the launch selector for the surface. Called by [`parse`]; a host that builds a
/// `surface::Spec` directly calls this once before `surface::run` to ask for a monitor.
pub fn set_launch_output(selector: Option<String>) {
    if let Ok(mut recorded) = LAUNCH_OUTPUT.lock() {
        *recorded = selector;
    }
}

/// The selector the surface should place on, read once at start-up.
pub fn requested_output() -> Option<String> {
    LAUNCH_OUTPUT
        .lock()
        .ok()
        .and_then(|recorded| recorded.clone())
}

/// The setting the surface should draw with: the recorded flag, or the environment when the flag
/// was absent. Read once at start-up, so a frame never consults mutable state.
pub fn requested_reduced_motion() -> bool {
    reduced_motion_enabled(
        LAUNCH_REDUCED_MOTION.load(Ordering::Relaxed),
        std::env::var(REDUCED_MOTION_ENV).ok().as_deref(),
    )
}

/// The value a flag needs, or the flag's name when it has none.
fn value(args: &[String], index: &mut usize, flag: &'static str) -> Result<String, ArgError> {
    let value = args
        .get(*index)
        .cloned()
        .ok_or(ArgError::MissingValue(flag))?;
    *index += 1;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_run_is_the_cursor_mode_with_no_deadline() {
        let args = parse(Vec::<String>::new()).unwrap();
        assert_eq!(args.mode, Mode::Cursor);
        assert_eq!(args.connect, None, "no feed is followed unless asked");
        assert_eq!(args.gateway_v2, None, "no gateway v2 feed unless asked");
        assert_eq!(args.exit_after, None);
        assert_eq!(args.entrance, Entrance::Materialize, "the default entrance");
        assert_eq!(args.size, None);
        assert_eq!(args.unit, DEFAULT_UNIT);
        assert_eq!(args.dump_frame, None, "no frame is written unless asked");
        assert!(!args.reduced_motion, "motion is on unless asked for");
        assert!(!args.help);
    }

    #[test]
    fn every_entrance_name_is_accepted() {
        for name in Entrance::NAMES {
            let args = parse(["--entrance", name]).unwrap();
            assert_eq!(args.entrance, Entrance::parse(name).unwrap(), "{name}");
        }
        assert_eq!(
            parse(["--entrance", "NONE"]).unwrap().entrance,
            Entrance::None,
            "the value is case-insensitive"
        );
    }

    #[test]
    fn an_unknown_entrance_is_refused_and_the_names_are_listed() {
        let error = parse(["--entrance", "fade"]).unwrap_err();
        assert_eq!(error, ArgError::UnknownEntrance("fade".into()));
        let text = error.to_string();
        for name in Entrance::NAMES {
            assert!(text.contains(name), "{text}");
        }
        assert_eq!(
            parse(["--entrance"]).unwrap_err(),
            ArgError::MissingValue("--entrance")
        );
        assert!(USAGE.contains("--entrance materialize|crt|drop|none"));
    }

    #[test]
    fn a_bare_connect_flag_takes_the_link_servers_own_endpoint() {
        let args = parse(["--connect"]).unwrap();
        assert_eq!(args.connect.as_deref(), Some(bridge::DEFAULT_URL));
    }

    #[test]
    fn the_connect_flag_takes_a_url_when_one_is_given() {
        let args = parse(["--connect", "ws://127.0.0.1:9000/events?token=vlink_abc"]).unwrap();
        assert_eq!(
            args.connect.as_deref(),
            Some("ws://127.0.0.1:9000/events?token=vlink_abc")
        );
    }

    #[test]
    fn the_url_after_connect_is_not_swallowed_by_the_next_flag() {
        let args = parse(["--connect", "--mode", "docked"]).unwrap();
        assert_eq!(args.connect.as_deref(), Some(bridge::DEFAULT_URL));
        assert_eq!(args.mode, Mode::Docked);
    }

    #[test]
    fn an_http_url_is_refused_and_the_event_route_is_named() {
        let error = parse(["--connect", "http://127.0.0.1:7717/events"]).unwrap_err();
        assert_eq!(
            error,
            ArgError::BadUrl("http://127.0.0.1:7717/events".into())
        );
        assert!(error.to_string().contains("ws://host:port/events"));
    }

    #[test]
    fn gateway_v2_accepts_http_url_and_rejects_ws_url() {
        let args = parse(["--gateway-v2", "http://127.0.0.1:4096/v2/events"]).unwrap();
        assert_eq!(
            args.gateway_v2.as_deref(),
            Some("http://127.0.0.1:4096/v2/events")
        );
        assert!(parse(["--gateway-v2", "ws://127.0.0.1:7717/events"]).is_err());
    }

    #[test]
    fn the_docked_mode_is_parsed() {
        let args = parse(["--mode", "docked"]).unwrap();
        assert_eq!(args.mode, Mode::Docked);
    }

    #[test]
    fn an_unknown_mode_is_refused() {
        let error = parse(["--mode", "float"]).unwrap_err();
        assert_eq!(error, ArgError::UnknownMode(UnknownMode("float".into())));
        assert!(error.to_string().contains("cursor, docked"));
    }

    #[test]
    fn exit_after_seconds_is_parsed() {
        let args = parse(["--exit-after-secs", "2.5"]).unwrap();
        assert_eq!(args.exit_after, Some(Duration::from_millis(2500)));
    }

    #[test]
    fn a_negative_deadline_is_refused() {
        let error = parse(["--exit-after-secs", "-1"]).unwrap_err();
        assert!(error.to_string().contains("--exit-after-secs"));
    }

    #[test]
    fn a_missing_mode_value_is_refused() {
        assert_eq!(
            parse(["--mode"]).unwrap_err(),
            ArgError::MissingValue("--mode")
        );
    }

    #[test]
    fn an_unknown_flag_is_named() {
        let error = parse(["--scale", "2"]).unwrap_err();
        assert_eq!(error, ArgError::UnknownFlag("--scale".into()));
        assert!(error.to_string().contains("--scale"));
    }

    #[test]
    fn a_tiny_window_is_refused() {
        assert_eq!(parse(["--size", "8"]).unwrap_err(), ArgError::TooSmall(8));
    }

    #[test]
    fn an_enormous_window_is_refused_with_the_bound_named() {
        let error = parse(["--size", "100000"]).unwrap_err();
        assert_eq!(error, ArgError::TooLarge(100_000));
        assert!(error.to_string().contains("4096"), "{error}");
        assert_eq!(
            parse(["--size", &MAX_SIZE.to_string()]).unwrap().size,
            Some(MAX_SIZE),
            "the bound itself is allowed"
        );
    }

    #[test]
    fn an_enormous_exit_after_is_refused_not_a_panic() {
        // `Duration::from_secs_f64` panics on overflow; the parse has to refuse instead. 1e19 is
        // still under `Duration::MAX` (u64::MAX ≈ 1.8e19 s), so the first value past it is used.
        for seconds in ["1e20", "1.9e19", "1e300"] {
            let error = parse(["--exit-after-secs", seconds]).unwrap_err();
            assert!(
                matches!(&error, ArgError::BadNumber { flag, .. } if *flag == "--exit-after-secs"),
                "{seconds}: {error:?}"
            );
        }
        assert!(
            parse(["--exit-after-secs", "1e-9"]).is_ok(),
            "a tiny wait is fine"
        );
        assert!(
            parse(["--exit-after-secs", "1e19"]).is_ok(),
            "a huge but representable wait is a deadline, not an error"
        );
    }

    #[test]
    fn the_unit_is_bounded_at_both_ends() {
        assert_eq!(parse(["--unit", "64"]).unwrap().unit, MIN_UNIT);
        assert_eq!(parse(["--unit", "2000"]).unwrap().unit, MAX_UNIT);
        for bad in ["63.9", "2001", "1e9"] {
            let error = parse(["--unit", bad]).unwrap_err();
            assert!(
                matches!(&error, ArgError::UnitOutOfRange(value) if value == bad),
                "{bad}: {error:?}"
            );
            assert!(error.to_string().contains("64"), "{error}");
            assert!(error.to_string().contains("2000"), "{error}");
        }
    }

    #[test]
    fn a_refused_url_is_printed_without_its_token() {
        let error = parse([
            "--connect",
            "http://127.0.0.1:7717/events?token=vlink_secret",
        ]);
        let text = error.unwrap_err().to_string();
        assert!(!text.contains("vlink_secret"), "{text}");
        assert!(text.contains("127.0.0.1:7717/events"), "{text}");
    }

    #[test]
    fn the_help_flag_is_recognised_in_both_spellings() {
        assert!(parse(["-h"]).unwrap().help);
        assert!(parse(["--help"]).unwrap().help);
        assert!(USAGE.contains("--mode cursor|docked"));
    }

    #[test]
    fn a_dump_frame_path_is_parsed_and_needs_a_value() {
        let args = parse(["--dump-frame", "/tmp/frame.ppm"]).unwrap();
        assert_eq!(args.dump_frame, Some(PathBuf::from("/tmp/frame.ppm")));
        assert_eq!(
            parse(["--dump-frame"]).unwrap_err(),
            ArgError::MissingValue("--dump-frame")
        );
        assert!(USAGE.contains("--dump-frame PATH.ppm"));
    }

    #[test]
    fn the_reset_pin_flag_is_off_by_default_and_turns_on_when_given() {
        assert!(!parse(Vec::<String>::new()).unwrap().reset_pin);
        assert!(parse(["--reset-pin"]).unwrap().reset_pin);
        assert!(
            USAGE.contains("--reset-pin"),
            "the usage text names the flag"
        );
        assert!(
            !parse(["--reset-pin"]).unwrap().help,
            "--reset-pin is not swallowed as a help flag"
        );
    }

    #[test]
    fn a_bad_unit_is_refused() {
        assert!(matches!(
            parse(["--unit", "0"]).unwrap_err(),
            ArgError::BadNumber { .. }
        ));
    }

    #[test]
    fn the_reduce_motion_flag_is_off_by_default_and_turns_on_when_given() {
        assert!(!parse(Vec::<String>::new()).unwrap().reduced_motion);
        assert!(parse(["--reduce-motion"]).unwrap().reduced_motion);
        assert!(
            USAGE.contains("--reduce-motion"),
            "the usage text names the flag"
        );
        assert!(
            !parse(["--reduce-motion"]).unwrap().help,
            "--reduce-motion is not swallowed as a help flag"
        );
    }

    #[test]
    fn reduced_motion_is_the_flag_or_the_environment_one() {
        assert!(!reduced_motion_enabled(false, None), "nothing asked for");
        assert!(
            reduced_motion_enabled(true, None),
            "the flag alone is enough"
        );
        assert!(
            reduced_motion_enabled(false, Some("1")),
            "VIKRAM_REDUCED_MOTION=1 enables it without the flag"
        );
        assert!(
            reduced_motion_enabled(false, Some(" 1 ")),
            "the environment value is trimmed"
        );
        for off in ["0", "", "true", "yes", "2"] {
            assert!(
                !reduced_motion_enabled(false, Some(off)),
                "{off:?} is not the documented 1"
            );
        }
        assert!(
            reduced_motion_enabled(true, Some("0")),
            "the flag is not turned off by the environment"
        );
    }

    #[test]
    fn the_default_form_is_the_sphere_at_the_default_size() {
        let args = parse(Vec::<String>::new()).unwrap();
        assert_eq!(args.form, Form::Sphere, "the globe is the default body");
        assert!(!args.small, "the full size is the default");
        assert_eq!(args.body_size(), Size::Default);
    }

    #[test]
    fn the_cursor_form_and_small_flag_are_parsed() {
        assert_eq!(parse(["--form", "cursor"]).unwrap().form, Form::Cursor);
        assert_eq!(parse(["--form", "blob"]).unwrap().form, Form::Blob);
        assert_eq!(parse(["--form", "BLOB"]).unwrap().form, Form::Blob);
        assert_eq!(parse(["--form", "sphere"]).unwrap().form, Form::Sphere);
        assert_eq!(
            parse(["--form", "CURSOR"]).unwrap().form,
            Form::Cursor,
            "the value is case-insensitive, like --mode and --entrance"
        );
        let small = parse(["--small"]).unwrap();
        assert!(small.small);
        assert_eq!(small.body_size(), Size::Small);
        assert_eq!(
            small.size, None,
            "--small is the body's scale, not the window's --size"
        );
        assert!(
            USAGE.contains("--form sphere|blob|cursor"),
            "usage names --form"
        );
        assert!(USAGE.contains("--small"), "usage names --small");
        assert!(
            !parse(["--form", "cursor"]).unwrap().small,
            "--form alone does not shrink the body"
        );
        assert_eq!(
            parse(["--form", "cursor"]).unwrap().mode,
            Mode::Cursor,
            "--form is the drawn body; --mode (placement) is untouched"
        );
    }

    #[test]
    fn the_output_selector_defaults_to_none_and_is_parsed_verbatim() {
        assert_eq!(parse(Vec::<String>::new()).unwrap().output, None);
        assert_eq!(
            parse(["--output", "HDMI-A-1"]).unwrap().output.as_deref(),
            Some("HDMI-A-1")
        );
        assert_eq!(
            parse(["--output", "1"]).unwrap().output.as_deref(),
            Some("1"),
            "an index is stored as the selector string; resolution needs the output list"
        );
        assert_eq!(
            parse(["--output", "  DP-1 "]).unwrap().output.as_deref(),
            Some("DP-1"),
            "surrounding whitespace is trimmed, like the other values"
        );
        assert_eq!(
            parse(["--output", ""]).unwrap().output,
            None,
            "an empty selector asks for nothing, so the default stands"
        );
        assert_eq!(
            parse(["--output"]).unwrap_err(),
            ArgError::MissingValue("--output")
        );
        assert!(
            USAGE.contains("--output NAME|INDEX"),
            "usage names --output"
        );
    }

    #[test]
    fn the_default_look_is_vikram_and_every_look_name_is_accepted() {
        assert_eq!(parse(Vec::<String>::new()).unwrap().look, Look::Vikram);
        for name in Look::NAMES {
            let args = parse(["--look", name]).unwrap();
            assert_eq!(
                args.look,
                Look::parse(name).expect("every listed name parses"),
                "{name}"
            );
        }
        assert_eq!(
            parse(["--look", "EMBER"]).unwrap().look,
            Look::Ember,
            "look names are case-insensitive"
        );
        assert!(USAGE.contains("--look NAME"), "usage names --look: {USAGE}");
    }

    #[test]
    fn an_unknown_look_is_refused_and_the_choices_are_listed() {
        let error = parse(["--look", "infrared"]).unwrap_err();
        assert_eq!(error, ArgError::UnknownLook("infrared".into()));
        let text = error.to_string();
        for name in Look::NAMES {
            assert!(text.contains(name), "{name} missing from {text}");
        }
        assert_eq!(
            parse(["--look"]).unwrap_err(),
            ArgError::MissingValue("--look")
        );
    }

    #[test]
    fn an_unknown_form_is_refused_and_the_choices_are_listed() {
        let error = parse(["--form", "globe"]).unwrap_err();
        assert_eq!(error, ArgError::UnknownForm("globe".into()));
        let text = error.to_string();
        assert!(text.contains("sphere"), "{text}");
        assert!(text.contains("blob"), "{text}");
        assert!(text.contains("cursor"), "{text}");
        assert_eq!(
            parse(["--form"]).unwrap_err(),
            ArgError::MissingValue("--form")
        );
    }

    #[test]
    fn gateway_v2_flag_and_env_are_parsed() {
        let bare = parse(["--gateway-v2"]).unwrap();
        assert_eq!(
            bare.gateway_v2.as_deref(),
            Some(gateway_v2::DEFAULT_GATEWAY_V2_URL)
        );

        let custom = parse(["--gateway-v2", "http://127.0.0.1:5050/v2/events"]).unwrap();
        assert_eq!(
            custom.gateway_v2.as_deref(),
            Some("http://127.0.0.1:5050/v2/events")
        );

        let next_flag = parse(["--gateway-v2", "--mode", "docked"]).unwrap();
        assert_eq!(
            next_flag.gateway_v2.as_deref(),
            Some(gateway_v2::DEFAULT_GATEWAY_V2_URL)
        );
        assert_eq!(next_flag.mode, Mode::Docked);

        assert!(matches!(
            parse(["--gateway-v2", "ws://127.0.0.1:4096/v2/events"]).unwrap_err(),
            ArgError::BadGatewayUrl(_)
        ));

        assert_eq!(
            gateway_v2_url(None, Some(" http://127.0.0.1:4096/v2/events ")),
            Some("http://127.0.0.1:4096/v2/events".to_owned())
        );
        assert_eq!(
            gateway_v2_url(
                Some("http://localhost:9000/v2/events"),
                Some("http://other")
            ),
            Some("http://localhost:9000/v2/events".to_owned())
        );
        assert_eq!(gateway_v2_url(None, Some("   ")), None);
    }
}
