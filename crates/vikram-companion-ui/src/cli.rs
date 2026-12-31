//! Command-line parsing and process orchestration for `vikram-companion-ui`.
//!
//! Parsing is pure: arguments and environment lookups are injected so every flag, alias and
//! error path is unit-tested without a display or network.

use std::fmt::Write as _;
use std::io::Write;

use crate::gateway::http::{HttpTarget, parse_http_url};
use crate::gateway::protocol::{redact_secret, redact_url};
use crate::host::{self, HostError};
use crate::model::{ACCEPTED_AVATARS, ACCEPTED_FORMS, ACCEPTED_LOOKS, ACCEPTED_MODES, Avatar, Form, Look, Mode};

pub const DEFAULT_EVENTS_URL: &str = "http://127.0.0.1:4096/v2/events";
pub const HELP_TEXT: &str = "\
vikram-companion-ui — Loom desktop companion for Vikram (wlr-layer-shell)

USAGE:
    vikram-companion-ui [--mode MODE] [--form FORM] [--orb AVATAR] [--look LOOK]
                        [--gateway-v2 [URL]] [--exit-after-secs N] [-h|--help]

OPTIONS:
    --mode MODE            Placement mode (default: docked)
    --form FORM            Presence mark preset (default: knot)
    --orb AVATAR           Orb/avatar style (default: hybrid-core); cycle in the index menu
    --look LOOK            Loom cloth look (default: weft)
    --gateway-v2 [URL]     Gateway v2 events URL (default: http://127.0.0.1:4096/v2/events);
                           without a URL argument the default URL is used. When the flag is
                           absent, VIKRAM_GATEWAY_URL is used if set.
    --exit-after-secs N    Exit cleanly after N seconds
    -h, --help             Print this help and exit

ENVIRONMENT:
    WAYLAND_DISPLAY, WAYLAND_SOCKET   Required Wayland session
    VIKRAM_GATEWAY_URL                Gateway events URL when --gateway-v2 is absent
    VIKRAM_GATEWAY_TOKEN              Bearer token (falls back to VIKRAM_LINK_TOKEN)
    VIKRAM_COMPANION_EXIT_AFTER_SECS  Exit timer when --exit-after-secs is absent

Accepted modes: docked, float, rail, paired (aliases: dock, cursor, notch, sidebar, both)
Accepted forms: knot, spindle, reed (aliases: companion, sphere, blob, cursor, hologram)
Accepted avatars: pixel-reactor, holographic-globe, particle-ring-core, pixel-particle-sphere,
                  digital-shard-orb, wave-pixel-core, orbit-pixel-system, mesh-pixel-sphere,
                  ai-crystal, hybrid-core
Accepted looks: weft, kiln, orchard, dusk, carbon, newsprint
Look aliases: vikram/classic=weft, ember/adrian/ultron=kiln, tide/jarvis/cobalt/ultren=dusk,
              orchid/sarah/rose/anime=orchard, glacier/glayos=carbon, solar/rita=newsprint
";

#[derive(Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    pub url: String,
    pub token: Option<String>,
}

impl std::fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("url", &redact_url(&self.url))
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunConfig {
    pub mode: Mode,
    pub form: Form,
    pub avatar: Avatar,
    pub look: Look,
    pub gateway: Option<GatewayConfig>,
    pub exit_after_secs: Option<u64>,
    pub notes: Vec<String>,
}

impl RunConfig {
    /// Token to redact from any diagnostic text.
    pub fn secret(&self) -> Option<&str> {
        self.gateway.as_ref().and_then(|g| g.token.as_deref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Parsed {
    Help,
    Run(Box<RunConfig>),
}

fn accepted_suffix() -> String {
    format!(
        "Accepted modes: {ACCEPTED_MODES}\nAccepted forms: {ACCEPTED_FORMS}\nAccepted avatars: {ACCEPTED_AVATARS}\nAccepted looks: {ACCEPTED_LOOKS}\nRun with --help for usage."
    )
}

fn parse_error(message: impl AsRef<str>) -> String {
    format!("{}\n{}", message.as_ref(), accepted_suffix())
}

/// Validates a gateway URL: plain `http://host:port/path[?query]` with an explicit port.
pub fn validate_gateway_url(raw: &str) -> Result<HttpTarget, String> {
    let target = parse_http_url(raw)?;
    let after_scheme = raw.trim().strip_prefix("http://").unwrap_or("");
    let authority_end = after_scheme.find(['/', '?']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let has_port = if let Some(stripped) = authority.strip_prefix('[') {
        stripped
            .split_once(']')
            .map(|(_, rest)| rest.starts_with(':'))
            .unwrap_or(false)
    } else {
        authority.contains(':')
    };
    if !has_port {
        return Err("gateway URL must include an explicit port (http://host:port/path)".to_owned());
    }
    if target.path.is_empty() || target.path == "/" {
        return Err("gateway URL must include a path (http://host:port/path)".to_owned());
    }
    Ok(target)
}

fn env_nonempty(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn take_value(
    args: &[String],
    i: &mut usize,
    flag: &str,
    inline: Option<String>,
) -> Result<String, String> {
    if let Some(v) = inline {
        if v.is_empty() {
            return Err(parse_error(format!("{flag} requires a value")));
        }
        return Ok(v);
    }
    let Some(next) = args.get(*i + 1) else {
        return Err(parse_error(format!("{flag} requires a value")));
    };
    if next.starts_with('-') {
        return Err(parse_error(format!("{flag} requires a value")));
    }
    *i += 1;
    Ok(next.clone())
}

/// Parses CLI arguments with injected environment lookup.
pub fn parse(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> Result<Parsed, String> {
    let mut mode_raw: Option<String> = None;
    let mut form_raw: Option<String> = None;
    let mut orb_raw: Option<String> = None;
    let mut look_raw: Option<String> = None;
    let mut gateway_flag = false;
    let mut gateway_value: Option<String> = None;
    let mut exit_after_raw: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (arg.as_str(), None),
        };
        match flag {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--mode" => {
                let v = take_value(args, &mut i, "--mode", inline)?;
                mode_raw = Some(v);
            }
            "--form" => {
                let v = take_value(args, &mut i, "--form", inline)?;
                form_raw = Some(v);
            }
            "--orb" | "--avatar" => {
                let v = take_value(args, &mut i, flag, inline)?;
                orb_raw = Some(v);
            }
            "--look" => {
                let v = take_value(args, &mut i, "--look", inline)?;
                look_raw = Some(v);
            }
            "--exit-after-secs" => {
                let v = take_value(args, &mut i, "--exit-after-secs", inline)?;
                exit_after_raw = Some(v);
            }
            "--gateway-v2" => {
                gateway_flag = true;
                if let Some(v) = inline {
                    if v.is_empty() {
                        return Err(parse_error("--gateway-v2 URL is empty"));
                    }
                    gateway_value = Some(v);
                } else if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                {
                    gateway_value = Some(next.clone());
                    i += 1;
                }
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(parse_error(format!("unknown option '{other}'")));
            }
            other => {
                return Err(parse_error(format!("unexpected argument '{other}'")));
            }
        }
        i += 1;
    }

    let mut notes = Vec::new();
    let mode = match mode_raw.as_deref() {
        None => Mode::Docked,
        Some(raw) => match Mode::parse(raw) {
            Some(m) => {
                if raw.trim().eq_ignore_ascii_case("cursor") {
                    notes.push(
                        "note: --mode cursor maps to float; wlr-layer-shell cannot track the global cursor position."
                            .to_owned(),
                    );
                }
                m
            }
            None => {
                return Err(parse_error(format!(
                    "unknown mode '{raw}'. Accepted modes: {ACCEPTED_MODES}"
                )));
            }
        },
    };
    let form = match form_raw.as_deref() {
        None => Form::Knot,
        Some(raw) => Form::parse(raw).ok_or_else(|| {
            parse_error(format!(
                "unknown form '{raw}'. Accepted forms: {ACCEPTED_FORMS}"
            ))
        })?,
    };
    let avatar = match orb_raw.as_deref() {
        None => Avatar::from_form(form),
        Some(raw) => Avatar::parse(raw).ok_or_else(|| {
            parse_error(format!(
                "unknown orb/avatar '{raw}'. Accepted avatars: {ACCEPTED_AVATARS}"
            ))
        })?,
    };
    let look = match look_raw.as_deref() {
        None => Look::Weft,
        Some(raw) => Look::parse(raw).ok_or_else(|| {
            parse_error(format!(
                "unknown look '{raw}'. Accepted looks: {ACCEPTED_LOOKS}"
            ))
        })?,
    };

    let gateway_url = if gateway_flag {
        Some(gateway_value.unwrap_or_else(|| DEFAULT_EVENTS_URL.to_owned()))
    } else {
        env_nonempty(env, "VIKRAM_GATEWAY_URL")
    };
    let gateway = match gateway_url {
        Some(url) => {
            match validate_gateway_url(&url) {
                Ok(_) => {}
                Err(err) => {
                    return Err(parse_error(format!(
                        "invalid gateway URL '{}': {err}",
                        redact_url(&url)
                    )));
                }
            }
            let token = env_nonempty(env, "VIKRAM_GATEWAY_TOKEN")
                .or_else(|| env_nonempty(env, "VIKRAM_LINK_TOKEN"));
            Some(GatewayConfig { url, token })
        }
        None => {
            notes.push("No gateway configured; actions are disabled.".to_owned());
            None
        }
    };

    let exit_after_secs = match exit_after_raw {
        Some(raw) => Some(raw.trim().parse::<u64>().map_err(|_| {
            parse_error(format!(
                "--exit-after-secs expects a whole number of seconds, got '{raw}'"
            ))
        })?),
        None => match env_nonempty(env, "VIKRAM_COMPANION_EXIT_AFTER_SECS") {
            Some(raw) => Some(raw.parse::<u64>().map_err(|_| {
                parse_error(format!(
                    "VIKRAM_COMPANION_EXIT_AFTER_SECS expects a whole number of seconds, got '{raw}'"
                ))
            })?),
            None => None,
        },
    };

    Ok(Parsed::Run(Box::new(RunConfig {
        mode,
        form,
        avatar,
        look,
        gateway,
        exit_after_secs,
        notes,
    })))
}

fn wayland_display_present(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env_nonempty(env, "WAYLAND_DISPLAY").is_some() || env_nonempty(env, "WAYLAND_SOCKET").is_some()
}

/// Testable entry point: prints to injected writers and delegates to `host` when a display
/// is present.
pub fn run_with_env<F>(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    host: F,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32
where
    F: FnOnce(&RunConfig) -> Result<(), HostError>,
{
    let parsed = match parse(args, env) {
        Ok(p) => p,
        Err(message) => {
            let _ = writeln!(err, "vikram-companion-ui: {message}");
            return 2;
        }
    };
    let Parsed::Run(config) = parsed else {
        let _ = write!(out, "{HELP_TEXT}");
        return 0;
    };
    let secret = config.secret().map(str::to_owned);
    for note in &config.notes {
        let _ = writeln!(err, "vikram-companion-ui: {note}");
    }
    if let Some(gateway) = &config.gateway {
        let _ = writeln!(
            err,
            "vikram-companion-ui: gateway {}",
            redact_url(&gateway.url)
        );
    }
    if !wayland_display_present(env) {
        let msg = "no Wayland session found: set WAYLAND_DISPLAY or WAYLAND_SOCKET";
        let _ = writeln!(err, "vikram-companion-ui: {msg}");
        return 2;
    }
    match host(&config) {
        Ok(()) => 0,
        Err(e) => {
            let msg = redact_secret(&e.message, secret.as_deref());
            let _ = writeln!(err, "vikram-companion-ui: {msg}");
            e.code
        }
    }
}

/// Runs the CLI with the real process arguments, environment, stdout/stderr and Wayland host.
pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = |key: &str| std::env::var(key).ok();
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    run_with_env(&args, &env, host::run, &mut out, &mut err)
}

/// Formats the config summary line used in startup diagnostics (never includes the token).
pub fn startup_summary(config: &RunConfig) -> String {
    let mut s = String::new();
    let _ = write!(
        s,
        "mode={} form={} avatar={} look={}",
        config.mode.name(),
        config.form.name(),
        config.avatar.name(),
        config.look.name()
    );
    match &config.gateway {
        Some(g) => {
            let _ = write!(s, " gateway={}", redact_url(&g.url));
            if g.token.is_some() {
                s.push_str(" token=<redacted>");
            }
        }
        None => s.push_str(" gateway=none"),
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn run_cfg(list: &[&str], env: &dyn Fn(&str) -> Option<String>) -> RunConfig {
        match parse(&args(list), env) {
            Ok(Parsed::Run(c)) => *c,
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn defaults_are_docked_knot_weft_no_gateway() {
        let c = run_cfg(&[], &no_env);
        assert_eq!(c.mode, Mode::Docked);
        assert_eq!(c.form, Form::Knot);
        assert_eq!(c.look, Look::Weft);
        assert!(c.gateway.is_none());
        assert!(c.exit_after_secs.is_none());
        assert!(c.notes.iter().any(|n| n.contains("No gateway configured")));
    }

    #[test]
    fn every_mode_and_alias_parses() {
        for (raw, expect) in [
            ("docked", Mode::Docked),
            ("dock", Mode::Docked),
            ("float", Mode::Float),
            ("rail", Mode::Rail),
            ("notch", Mode::Rail),
            ("sidebar", Mode::Rail),
            ("paired", Mode::Paired),
            ("both", Mode::Paired),
            ("cursor", Mode::Float),
        ] {
            let c = run_cfg(&["--mode", raw], &no_env);
            assert_eq!(c.mode, expect, "mode {raw}");
        }
        let c = run_cfg(&["--mode", "cursor"], &no_env);
        assert_eq!(
            c.notes
                .iter()
                .filter(|n| n.contains("wr-layer-shell") || n.contains("wlr-layer-shell"))
                .count(),
            1
        );
        assert!(c.notes.iter().any(|n| n.contains("global cursor")));
        // Non-legacy modes do not emit the cursor note.
        let d = run_cfg(&["--mode", "float"], &no_env);
        assert!(!d.notes.iter().any(|n| n.contains("global cursor")));
    }

    #[test]
    fn every_form_and_alias_parses() {
        for (raw, expect) in [
            ("knot", Form::Knot),
            ("companion", Form::Knot),
            ("sphere", Form::Knot),
            ("spindle", Form::Spindle),
            ("blob", Form::Spindle),
            ("reed", Form::Reed),
            ("cursor", Form::Reed),
            ("hologram", Form::Reed),
        ] {
            assert_eq!(run_cfg(&["--form", raw], &no_env).form, expect, "{raw}");
        }
    }

    #[test]
    fn every_look_and_alias_parses() {
        for (raw, expect) in [
            ("weft", Look::Weft),
            ("vikram", Look::Weft),
            ("classic", Look::Weft),
            ("kiln", Look::Kiln),
            ("ember", Look::Kiln),
            ("adrian", Look::Kiln),
            ("ultron", Look::Kiln),
            ("orchard", Look::Orchard),
            ("orchid", Look::Orchard),
            ("sarah", Look::Orchard),
            ("rose", Look::Orchard),
            ("anime", Look::Orchard),
            ("dusk", Look::Dusk),
            ("tide", Look::Dusk),
            ("jarvis", Look::Dusk),
            ("cobalt", Look::Dusk),
            ("ultren", Look::Dusk),
            ("carbon", Look::Carbon),
            ("glacier", Look::Carbon),
            ("glayos", Look::Carbon),
            ("newsprint", Look::Newsprint),
            ("solar", Look::Newsprint),
            ("rita", Look::Newsprint),
        ] {
            assert_eq!(run_cfg(&["--look", raw], &no_env).look, expect, "{raw}");
        }
    }

    #[test]
    fn unknown_mode_form_look_or_flag_is_exit_2_with_accepted_lists() {
        for (list, needles) in [
            (
                vec!["--mode", "bogus"],
                vec!["docked", "float", "rail", "paired"],
            ),
            (
                vec!["--form", "bogus"],
                vec!["knot", "spindle", "reed", "companion"],
            ),
            (
                vec!["--look", "bogus"],
                vec!["weft", "kiln", "orchard", "dusk", "carbon", "newsprint"],
            ),
            (vec!["--frobnicate"], vec!["unknown option", "docked"]),
            (vec!["positional"], vec!["unexpected argument"]),
        ] {
            let err = parse(&args(&list), &no_env).expect_err("must fail");
            for n in &needles {
                assert!(err.contains(n), "error for {list:?} missing {n}: {err}");
            }
            let mut out = Vec::new();
            let mut errw = Vec::new();
            let code = run_with_env(&args(&list), &no_env, |_| Ok(()), &mut out, &mut errw);
            assert_eq!(code, 2, "{list:?}");
            let text = String::from_utf8(errw).unwrap();
            for n in &needles {
                assert!(text.contains(n), "stderr for {list:?} missing {n}");
            }
        }
    }

    #[test]
    fn missing_values_are_rejected() {
        for list in [
            vec!["--mode"],
            vec!["--look"],
            vec!["--form"],
            vec!["--exit-after-secs"],
            vec!["--mode", "--look", "kiln"],
        ] {
            assert!(parse(&args(&list), &no_env).is_err(), "{list:?}");
        }
    }

    #[test]
    fn help_flag_exits_zero_and_prints_usage() {
        let mut out = Vec::new();
        let mut errw = Vec::new();
        let code = run_with_env(
            &args(&["--help"]),
            &no_env,
            |_| panic!("host must not run for --help"),
            &mut out,
            &mut errw,
        );
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("USAGE"));
        assert!(text.contains("--gateway-v2"));
        assert_eq!(parse(&args(&["--help"]), &no_env), Ok(Parsed::Help));
        assert_eq!(parse(&args(&["-h"]), &no_env), Ok(Parsed::Help));
    }

    #[test]
    fn gateway_flag_default_and_explicit_forms() {
        let env = env_of(&[("VIKRAM_GATEWAY_URL", "http://10.0.0.1:9000/v2/events")]);
        // Flag with following value wins over env.
        let c = run_cfg(
            &[
                "--gateway-v2",
                "http://127.0.0.1:5000/v2/events?session_id=companion",
            ],
            &env,
        );
        let g = c.gateway.unwrap();
        assert_eq!(
            g.url,
            "http://127.0.0.1:5000/v2/events?session_id=companion"
        );
        // Flag with no following argument uses the default URL.
        let c = run_cfg(&["--gateway-v2"], &env);
        assert_eq!(c.gateway.unwrap().url, DEFAULT_EVENTS_URL);
        let c = run_cfg(&["--gateway-v2", "--look", "kiln"], &env);
        assert_eq!(c.gateway.unwrap().url, DEFAULT_EVENTS_URL);
        assert_eq!(c.look, Look::Kiln);
        // Absent flag falls back to env.
        let c = run_cfg(&[], &env);
        assert_eq!(c.gateway.unwrap().url, "http://10.0.0.1:9000/v2/events");
        // Empty env is treated as unset.
        let empty = env_of(&[("VIKRAM_GATEWAY_URL", "  ")]);
        assert!(run_cfg(&[], &empty).gateway.is_none());
    }

    #[test]
    fn gateway_url_validation_rejects_non_http_and_missing_parts() {
        for bad in [
            "https://127.0.0.1:4096/v2/events",
            "ftp://host:1/path",
            "http://host/v2/events",
            "http://host:4096",
            "http://host:4096/",
            "http://user:pw@host:4096/v2/events",
            "http://host:abc/v2/events",
            "http:///v2/events",
            "http://host:4096/v2/events#frag",
            "http://host:4096/v2/events x",
            "",
            "ws://127.0.0.1:4096/v2/events",
        ] {
            let res = parse(&args(&["--gateway-v2", bad]), &no_env);
            assert!(res.is_err(), "expected reject for {bad:?}");
        }
        for good in [
            "http://127.0.0.1:4096/v2/events",
            "http://localhost:1/v2/events?session_id=companion",
            "http://[::1]:4096/v2/events",
        ] {
            assert!(
                validate_gateway_url(good).is_ok(),
                "expected accept for {good:?}"
            );
        }
    }

    #[test]
    fn invalid_gateway_url_exits_2_and_redacts_userinfo() {
        let mut out = Vec::new();
        let mut errw = Vec::new();
        let code = run_with_env(
            &args(&[
                "--gateway-v2",
                "http://alice:hunter2@127.0.0.1:4096/v2/events",
            ]),
            &no_env,
            |_| Ok(()),
            &mut out,
            &mut errw,
        );
        assert_eq!(code, 2);
        let text = String::from_utf8(errw).unwrap();
        assert!(!text.contains("hunter2"), "secret leaked: {text}");
        assert!(!text.contains("alice"));
    }

    #[test]
    fn token_prefers_gateway_token_then_link_token() {
        let both = env_of(&[
            ("VIKRAM_GATEWAY_TOKEN", "gw-token"),
            ("VIKRAM_LINK_TOKEN", "link-token"),
        ]);
        let c = run_cfg(&["--gateway-v2"], &both);
        assert_eq!(
            c.gateway.as_ref().unwrap().token.as_deref(),
            Some("gw-token")
        );
        let link_only = env_of(&[("VIKRAM_LINK_TOKEN", "link-token")]);
        let c = run_cfg(&["--gateway-v2"], &link_only);
        assert_eq!(
            c.gateway.as_ref().unwrap().token.as_deref(),
            Some("link-token")
        );
        let blank_gw = env_of(&[
            ("VIKRAM_GATEWAY_TOKEN", "   "),
            ("VIKRAM_LINK_TOKEN", "link-token"),
        ]);
        let c = run_cfg(&["--gateway-v2"], &blank_gw);
        assert_eq!(
            c.gateway.as_ref().unwrap().token.as_deref(),
            Some("link-token")
        );
        // No gateway means token is ignored/not carried.
        let c = run_cfg(&[], &link_only);
        assert!(c.gateway.is_none());
    }

    #[test]
    fn debug_and_summary_redact_token_and_query() {
        let env = env_of(&[("VIKRAM_GATEWAY_TOKEN", "super-secret-token")]);
        let c = run_cfg(
            &[
                "--gateway-v2",
                "http://127.0.0.1:4096/v2/events?session_id=companion",
            ],
            &env,
        );
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("super-secret-token"), "{dbg}");
        assert!(dbg.contains("<redacted>"));
        let summary = startup_summary(&c);
        assert!(!summary.contains("super-secret-token"));
        assert!(!summary.contains("session_id"));
        assert!(summary.contains("<redacted>"));
    }

    #[test]
    fn host_error_is_redacted_and_exit_code_preserved() {
        let env = env_of(&[
            ("VIKRAM_GATEWAY_TOKEN", "tok-abc-123"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ]);
        let mut out = Vec::new();
        let mut errw = Vec::new();
        let code = run_with_env(
            &args(&["--gateway-v2"]),
            &env,
            |_| {
                Err(HostError {
                    code: 1,
                    message: "connect failed with token tok-abc-123".to_owned(),
                })
            },
            &mut out,
            &mut errw,
        );
        assert_eq!(code, 1);
        let text = String::from_utf8(errw).unwrap();
        assert!(!text.contains("tok-abc-123"), "{text}");
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn missing_wayland_display_exits_2_before_host() {
        let mut out = Vec::new();
        let mut errw = Vec::new();
        let code = run_with_env(
            &args(&[]),
            &no_env,
            |_| panic!("host must not run without a display"),
            &mut out,
            &mut errw,
        );
        assert_eq!(code, 2);
        let text = String::from_utf8(errw).unwrap();
        assert!(text.contains("WAYLAND_DISPLAY"));
        // Any of the two variables is sufficient.
        for key in ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"] {
            let env = env_of(&[(key, "wayland-1")]);
            let mut out = Vec::new();
            let mut errw = Vec::new();
            let code = run_with_env(&args(&[]), &env, |_| Ok(()), &mut out, &mut errw);
            assert_eq!(code, 0, "{key}");
        }
    }

    #[test]
    fn no_gateway_note_is_printed_and_exit_zero_on_host_ok() {
        let mut out = Vec::new();
        let mut errw = Vec::new();
        let env = env_of(&[("WAYLAND_DISPLAY", "wayland-1")]);
        let code = run_with_env(&args(&[]), &env, |_| Ok(()), &mut out, &mut errw);
        assert_eq!(code, 0);
        let text = String::from_utf8(errw).unwrap();
        assert!(text.contains("No gateway configured"));
        assert!(text.contains("actions are disabled"));
    }

    #[test]
    fn exit_after_flag_and_env_parse() {
        let c = run_cfg(
            &["--exit-after-secs", "7"],
            &env_of(&[("VIKRAM_COMPANION_EXIT_AFTER_SECS", "99")]),
        );
        assert_eq!(c.exit_after_secs, Some(7));
        let c = run_cfg(&["--exit-after-secs=0"], &no_env);
        assert_eq!(c.exit_after_secs, Some(0));
        let c = run_cfg(&[], &env_of(&[("VIKRAM_COMPANION_EXIT_AFTER_SECS", "3")]));
        assert_eq!(c.exit_after_secs, Some(3));
        assert!(parse(&args(&["--exit-after-secs", "soon"]), &no_env).is_err());
        assert!(parse(&args(&["--exit-after-secs", "-3"]), &no_env).is_err());
        let bad_env = env_of(&[("VIKRAM_COMPANION_EXIT_AFTER_SECS", "later")]);
        assert!(parse(&args(&[]), &bad_env).is_err());
    }

    #[test]
    fn equals_form_flags_parse_too() {
        let c = run_cfg(&["--mode=rail", "--form=spindle", "--look=carbon"], &no_env);
        assert_eq!(c.mode, Mode::Rail);
        assert_eq!(c.form, Form::Spindle);
        assert_eq!(c.look, Look::Carbon);
        assert_eq!(c.avatar, Avatar::HolographicGlobe);
    }

    #[test]
    fn orb_flag_parses_all_ten_avatars_and_rejects_unknown() {
        assert_eq!(run_cfg(&[], &no_env).avatar, Avatar::HybridCore);
        for avatar in Avatar::ALL {
            let c = run_cfg(&["--orb", avatar.name()], &no_env);
            assert_eq!(c.avatar, avatar, "{}", avatar.name());
            let c = run_cfg(&["--avatar", avatar.label()], &no_env);
            assert_eq!(c.avatar, avatar, "{}", avatar.label());
        }
        assert_eq!(run_cfg(&["--orb", "jarvis"], &no_env).avatar, Avatar::HybridCore);
        assert!(parse(&args(&["--orb", "bogus"]), &no_env).is_err());
    }
}
