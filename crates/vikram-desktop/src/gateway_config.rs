//! Host-local access to the gateway's platform credentials
//! (see `docs/hermes-desktop-phase3.md` §5a).
//!
//! The CLI owns the live surface (`crates/vikram-cli/src/gateway_config.rs`):
//! credentials resolve env-first, then `$VIKRAM_HOME/.env` (`env()`, `:395`);
//! `vikram gateway add` scaffolds `KEY=value` lines into that same file at
//! 0600 (`write_scaffold`, `:848`); per-platform on/off toggles live separately
//! in `$VIKRAM_HOME/gateway.json` (`GatewayConfig`, `:429`) and are *not*
//! handled here. That crate is a binary with no library surface, so the
//! platform table below mirrors `PLATFORM_SPECS` (`:91-262`) — keep it in
//! step when a platform is added there.
//!
//! Presence only: nothing here returns a stored value. `configured` mirrors
//! `vikram gateway list` (`PlatformSpec::missing`, `:412`): every required
//! variable present, plus `GATEWAY_WEBHOOK_BIND` for webhook platforms
//! (without it the routes are never built). Writes go through the same
//! mechanism as `vikram-runtime`'s `write_secret` (`config.rs:1298`): the
//! operator's `.env` with comments and unrelated lines preserved, the target
//! line rewritten in place, created 0600 via a same-directory temp file
//! swapped in by rename.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use vikram_runtime::config::{parse_dotenv, vikram_home};

/// One gateway platform for a settings page: its canonical name, whether its
/// required credentials are present, and the variable names it accepts.
/// Field *names* only — never values.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct PlatformInfo {
    pub name: String,
    pub configured: bool,
    pub fields: Vec<String>,
}

/// Mirror of the CLI's `PlatformSpec` rows (`gateway_config.rs:91-262`):
/// `(name, required, optional, webhook-only-behind-the-listener)`.
struct Spec {
    name: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
    webhook: bool,
}

const fn spec(
    name: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
    webhook: bool,
) -> Spec {
    Spec {
        name,
        required,
        optional,
        webhook,
    }
}

const SPECS: &[Spec] = &[
    spec(
        "telegram",
        &["TELEGRAM_BOT_TOKEN"],
        &["TELEGRAM_API_BASE"],
        false,
    ),
    spec(
        "discord",
        &["DISCORD_BOT_TOKEN"],
        &["DISCORD_API_BASE", "DISCORD_GATEWAY_URL"],
        false,
    ),
    spec("signal", &["SIGNAL_HTTP_URL", "SIGNAL_ACCOUNT"], &[], false),
    spec(
        "ntfy",
        &["NTFY_TOPIC"],
        &["NTFY_SERVER_URL", "NTFY_TOKEN"],
        false,
    ),
    spec(
        "weixin",
        &["WEIXIN_ACCOUNT_ID", "WEIXIN_TOKEN"],
        &["WEIXIN_BASE_URL"],
        false,
    ),
    spec("simplex", &["SIMPLEX_WS_URL"], &[], false),
    spec(
        "irc",
        &["IRC_SERVER", "IRC_NICKNAME"],
        &["IRC_PORT", "IRC_CHANNEL"],
        false,
    ),
    spec(
        "matrix",
        &["MATRIX_HOMESERVER", "MATRIX_ACCESS_TOKEN"],
        &[],
        false,
    ),
    spec(
        "mattermost",
        &[
            "MATTERMOST_URL",
            "MATTERMOST_TOKEN",
            "MATTERMOST_CHANNEL_ID",
        ],
        &[],
        false,
    ),
    spec("whatsapp", &["WHATSAPP_BRIDGE_URL"], &[], false),
    spec(
        "wecom",
        &["WECOM_BOT_ID", "WECOM_SECRET"],
        &["WECOM_WEBSOCKET_URL", "WECOM_DEVICE_ID"],
        false,
    ),
    spec(
        "email",
        &["EMAIL_FROM", "EMAIL_SMTP_HOST", "EMAIL_IMAP_HOST"],
        &[
            "EMAIL_TLS",
            "EMAIL_SMTP_PORT",
            "EMAIL_IMAP_PORT",
            "EMAIL_USERNAME",
            "EMAIL_PASSWORD",
            "EMAIL_MAILBOX",
        ],
        false,
    ),
    spec(
        "yuanbao",
        &["YUANBAO_APP_ID", "YUANBAO_APP_SECRET"],
        &["YUANBAO_BOT_ID", "YUANBAO_WS_URL", "YUANBAO_API_DOMAIN"],
        false,
    ),
    spec("buzz", &["BUZZ_RELAY_URL", "BUZZ_PRIVATE_KEY"], &[], false),
    spec(
        "dingtalk",
        &["DINGTALK_CLIENT_ID", "DINGTALK_CLIENT_SECRET"],
        &[],
        false,
    ),
    spec(
        "dingtalk_robot",
        &["DINGTALK_ACCESS_TOKEN"],
        &[
            "DINGTALK_ROBOT_SECRET",
            "DINGTALK_API_BASE",
            "DINGTALK_CALLBACK_TOKEN",
        ],
        true,
    ),
    spec(
        "photon",
        &["PHOTON_SIDECAR_URL", "PHOTON_SIDECAR_TOKEN"],
        &[],
        false,
    ),
    spec(
        "bluebubbles",
        &["BLUEBUBBLES_SERVER_URL", "BLUEBUBBLES_PASSWORD"],
        &[],
        true,
    ),
    spec(
        "whatsapp_cloud",
        &[
            "WHATSAPP_CLOUD_ACCESS_TOKEN",
            "WHATSAPP_CLOUD_PHONE_NUMBER_ID",
            "WHATSAPP_CLOUD_APP_SECRET",
            "WHATSAPP_CLOUD_VERIFY_TOKEN",
        ],
        &[],
        true,
    ),
    spec(
        "sms",
        &[
            "TWILIO_ACCOUNT_SID",
            "TWILIO_AUTH_TOKEN",
            "TWILIO_FROM_NUMBER",
            "TWILIO_WEBHOOK_URL",
        ],
        &[],
        true,
    ),
    spec(
        "feishu",
        &["FEISHU_APP_ID", "FEISHU_APP_SECRET"],
        &["FEISHU_VERIFICATION_TOKEN", "FEISHU_API_BASE"],
        true,
    ),
    spec(
        "line",
        &["LINE_CHANNEL_ACCESS_TOKEN", "LINE_CHANNEL_SECRET"],
        &[],
        true,
    ),
    spec(
        "slack",
        &["SLACK_BOT_TOKEN", "SLACK_SIGNING_SECRET"],
        &["SLACK_API_BASE"],
        true,
    ),
    spec("qqbot", &["QQ_BOT_APP_ID", "QQ_BOT_SECRET"], &[], true),
    spec(
        "raft",
        &["RAFT_BRIDGE_TOKEN"],
        &[
            "RAFT_HOST",
            "RAFT_PORT",
            "RAFT_PATH",
            "RAFT_RUNTIME_SESSION",
        ],
        true,
    ),
    spec(
        "google_chat",
        &["GOOGLE_CHAT_WEBHOOK_URL", "GOOGLE_CHAT_PROJECT_NUMBER"],
        &[],
        true,
    ),
    spec(
        "teams",
        &["TEAMS_TENANT_ID", "TEAMS_CLIENT_ID", "TEAMS_CLIENT_SECRET"],
        &[],
        true,
    ),
    // A2A needs no credential of its own; each POST is checked against
    // the optional A2A_TOKEN (gateway_config.rs:259-261).
    spec("a2a", &[], &["A2A_TOKEN"], true),
];

/// The shared listener bind a webhook platform also needs (gateway_config.rs:419).
const WEBHOOK_BIND: &str = "GATEWAY_WEBHOOK_BIND";

fn fields_of(spec: &Spec) -> Vec<String> {
    let mut fields: Vec<String> = spec
        .required
        .iter()
        .chain(spec.optional.iter())
        .map(|field| field.to_string())
        .collect();
    if spec.webhook && !fields.iter().any(|field| field == WEBHOOK_BIND) {
        fields.push(WEBHOOK_BIND.to_string());
    }
    fields
}

fn find_spec(platform: &str) -> Option<&'static Spec> {
    let normalized = platform.trim().to_lowercase();
    SPECS.iter().find(|spec| spec.name == normalized)
}

fn dotenv_path_at(home: &Path) -> PathBuf {
    home.join(".env")
}

/// The value the gateway would resolve for `name`: the process environment
/// first, then the `.env` file — presence only, trimmed, empty is absent
/// (gateway_config.rs:395-407).
fn is_present(
    name: &str,
    file_vars: &BTreeMap<String, String>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> bool {
    env_lookup(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .is_some()
        || file_vars
            .get(name)
            .is_some_and(|value| !value.trim().is_empty())
}

/// Every built-in platform with whether its required credentials are present
/// on this machine. Discovered user/project manifest platforms
/// (`$VIKRAM_HOME/platforms/<name>/platform.json`; gateway_config.rs:284)
/// are not listed here.
#[allow(dead_code)]
pub fn list_platforms() -> Result<Vec<PlatformInfo>, String> {
    list_platforms_at(&dotenv_path_at(&vikram_home()), &|name| {
        std::env::var(name).ok()
    })
}

fn list_platforms_at(
    env_path: &Path,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<PlatformInfo>, String> {
    let file_vars = read_dotenv(env_path)?;
    Ok(SPECS
        .iter()
        .map(|spec| {
            let required_present = spec
                .required
                .iter()
                .all(|field| is_present(field, &file_vars, env_lookup));
            let listener_present =
                !spec.webhook || is_present(WEBHOOK_BIND, &file_vars, env_lookup);
            PlatformInfo {
                name: spec.name.to_string(),
                configured: required_present && listener_present,
                fields: fields_of(spec),
            }
        })
        .collect())
}

/// A missing `.env` is the normal unconfigured state; any other read
/// failure is reported rather than silently read as "nothing configured".
fn read_dotenv(env_path: &Path) -> Result<BTreeMap<String, String>, String> {
    match std::fs::read_to_string(env_path) {
        Ok(raw) => Ok(parse_dotenv(&raw)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(format!("could not read {}: {err}", env_path.display())),
    }
}

/// Set one credential field for `platform` in `$VIKRAM_HOME/.env`, the file
/// `vikram gateway add` scaffolds and the gateway reads. The platform name
/// is matched the way `gateway enable|disable` matches it (trimmed,
/// lowercased); `field` must be one of the platform's required or optional
/// variables (plus `GATEWAY_WEBHOOK_BIND` on webhook platforms). The value
/// is trimmed; empty values are refused rather than silently clearing a
/// stored credential — edit `.env` by hand to forget one. Unknown
/// platforms/fields are errors, never panics, and leave the file untouched.
#[allow(dead_code)]
pub fn set_credential(platform: &str, field: &str, value: &str) -> Result<(), String> {
    set_credential_at(&dotenv_path_at(&vikram_home()), platform, field, value)
}

fn set_credential_at(
    env_path: &Path,
    platform: &str,
    field: &str,
    value: &str,
) -> Result<(), String> {
    let spec = find_spec(platform).ok_or_else(|| {
        format!(
            "unknown gateway platform '{platform}'\nvalid platforms: {}",
            SPECS
                .iter()
                .map(|spec| spec.name)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let field = field.trim();
    if !fields_of(spec).iter().any(|known| known == field) {
        return Err(format!(
            "unknown credential field '{field}' for platform '{}'\nvalid fields: {}",
            spec.name,
            fields_of(spec).join(", ")
        ));
    }
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("empty value for {field}; not writing"));
    }
    if value.contains(['\n', '\r']) {
        return Err(format!("value for {field} cannot span lines"));
    }
    write_dotenv_value(env_path, field, value)
}

/// Rewrite `field=value` into the dotenv file at `env_path`: preserve every
/// other line verbatim, replace the first uncommented (or commented
/// placeholder) line for the key in place, drop later duplicates of it, or
/// append when the key is absent. Written to a same-directory temp file at
/// 0600 and swapped in by rename, mirroring `write_secret`.
fn write_dotenv_value(env_path: &Path, field: &str, value: &str) -> Result<(), String> {
    let home = env_path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(home)
        .map_err(|err| format!("could not create {}: {err}", home.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("could not make {} private (0o700): {err}", home.display()))?;
    }
    let existing = match std::fs::read_to_string(env_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("could not read {}: {err}", env_path.display())),
    };
    let replacement = format!("{field}={value}");
    let mut kept: Vec<String> = Vec::new();
    let mut placed = false;
    for line in existing.lines() {
        if is_dotenv_line_for(line, field) {
            if !placed {
                kept.push(replacement.clone());
                placed = true;
            }
            continue;
        }
        kept.push(line.to_string());
    }
    if !placed {
        kept.push(replacement);
    }
    let body = format!("{}\n", kept.join("\n"));
    let temporary = home.join(format!(".env.{}.tmp", std::process::id()));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|err| format!("could not write {}: {err}", temporary.display()))?;
        file.write_all(body.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|err| format!("could not write {}: {err}", temporary.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temporary, env_path).map_err(|err| {
        let _ = std::fs::remove_file(&temporary);
        format!("could not write {}: {err}", env_path.display())
    })?;
    Ok(())
}

/// Whether `line` is an uncommented `KEY=...` line, or a commented
/// placeholder the CLI's `gateway add --yes` scaffold left (`# KEY=`), for
/// exactly `field` — the shape `dotenv_keys` in the CLI recognizes.
fn is_dotenv_line_for(line: &str, field: &str) -> bool {
    let bare = line.trim().trim_start_matches('#').trim();
    let bare = bare.strip_prefix("export ").unwrap_or(bare).trim();
    bare.split_once('=')
        .is_some_and(|(key, _)| key.trim() == field)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn platform<'a>(name: &str, platforms: &'a [PlatformInfo]) -> &'a PlatformInfo {
        platforms
            .iter()
            .find(|info| info.name == name)
            .unwrap_or_else(|| panic!("platform {name} listed"))
    }

    #[test]
    fn a_missing_dotenv_lists_every_platform_unconfigured() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let platforms = list_platforms_at(&env_path, &no_env).unwrap();
        assert_eq!(platforms.len(), 28, "{platforms:?}");
        assert!(platforms.iter().all(|info| !info.configured));
        assert_eq!(
            platform("telegram", &platforms).fields,
            ["TELEGRAM_BOT_TOKEN", "TELEGRAM_API_BASE"]
        );
        let slack = platform("slack", &platforms);
        assert_eq!(
            slack.fields,
            [
                "SLACK_BOT_TOKEN",
                "SLACK_SIGNING_SECRET",
                "SLACK_API_BASE",
                "GATEWAY_WEBHOOK_BIND"
            ]
        );
        assert_eq!(
            platform("a2a", &platforms).fields,
            ["A2A_TOKEN", "GATEWAY_WEBHOOK_BIND"]
        );
    }

    #[test]
    fn a_set_credential_round_trips_through_the_dotenv_file() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        set_credential_at(&env_path, "telegram", "TELEGRAM_BOT_TOKEN", "  tok-1  ").unwrap();
        let raw = std::fs::read_to_string(&env_path).unwrap();
        assert_eq!(raw, "TELEGRAM_BOT_TOKEN=tok-1\n");
        assert_eq!(
            parse_dotenv(&raw)
                .get("TELEGRAM_BOT_TOKEN")
                .map(String::as_str),
            Some("tok-1")
        );
        let platforms = list_platforms_at(&env_path, &no_env).unwrap();
        assert!(platform("telegram", &platforms).configured);
        assert!(!platform("discord", &platforms).configured);
    }

    #[cfg(unix)]
    #[test]
    fn a_written_dotenv_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        set_credential_at(&env_path, "discord", "DISCORD_BOT_TOKEN", "tok").unwrap();
        let mode = std::fs::metadata(&env_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn writing_replaces_in_place_and_preserves_unrelated_lines() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "# mine\nKEEP_ME=1\nTELEGRAM_BOT_TOKEN=old\n\n").unwrap();
        set_credential_at(&env_path, "Telegram", "TELEGRAM_BOT_TOKEN", "new").unwrap();
        let raw = std::fs::read_to_string(&env_path).unwrap();
        assert_eq!(raw, "# mine\nKEEP_ME=1\nTELEGRAM_BOT_TOKEN=new\n\n");
        // A second write replaces rather than duplicating the line.
        set_credential_at(&env_path, "telegram", "TELEGRAM_BOT_TOKEN", "newer").unwrap();
        let raw = std::fs::read_to_string(&env_path).unwrap();
        assert_eq!(raw.matches("TELEGRAM_BOT_TOKEN=").count(), 1, "{raw}");
        assert!(raw.contains("TELEGRAM_BOT_TOKEN=newer\n"), "{raw}");
    }

    #[test]
    fn writing_replaces_a_commented_placeholder_left_by_gateway_add() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "# telegram\n# TELEGRAM_BOT_TOKEN=\n").unwrap();
        set_credential_at(&env_path, "telegram", "TELEGRAM_BOT_TOKEN", "tok").unwrap();
        let raw = std::fs::read_to_string(&env_path).unwrap();
        assert_eq!(raw, "# telegram\nTELEGRAM_BOT_TOKEN=tok\n");
    }

    #[test]
    fn a_webhook_platform_needs_the_bind_to_count_as_configured() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        set_credential_at(&env_path, "slack", "SLACK_BOT_TOKEN", "xoxb-1").unwrap();
        set_credential_at(&env_path, "slack", "SLACK_SIGNING_SECRET", "s3cr3t").unwrap();
        let platforms = list_platforms_at(&env_path, &no_env).unwrap();
        assert!(!platform("slack", &platforms).configured);
        set_credential_at(&env_path, "slack", "GATEWAY_WEBHOOK_BIND", "127.0.0.1:8787").unwrap();
        let platforms = list_platforms_at(&env_path, &no_env).unwrap();
        assert!(platform("slack", &platforms).configured);
    }

    #[test]
    fn process_environment_counts_toward_presence_like_the_cli_env_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let with_token =
            |name: &str| (name == "TELEGRAM_BOT_TOKEN").then(|| "from-env".to_string());
        let platforms = list_platforms_at(&env_path, &with_token).unwrap();
        assert!(platform("telegram", &platforms).configured);
        // A blank environment value is not configured, matching the CLI.
        let blank = |name: &str| (name == "TELEGRAM_BOT_TOKEN").then(|| "  ".to_string());
        let platforms = list_platforms_at(&env_path, &blank).unwrap();
        assert!(!platform("telegram", &platforms).configured);
    }

    #[test]
    fn unknown_platform_or_field_is_an_error_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let err = set_credential_at(&env_path, "myspace", "MYSPACE_TOKEN", "tok").unwrap_err();
        assert!(err.contains("unknown gateway platform 'myspace'"), "{err}");
        let err = set_credential_at(&env_path, "telegram", "DISCORD_BOT_TOKEN", "tok").unwrap_err();
        assert!(err.contains("DISCORD_BOT_TOKEN"), "{err}");
        assert!(err.contains("TELEGRAM_BOT_TOKEN"), "{err}");
        // The bind variable is not accepted on a non-webhook platform.
        assert!(set_credential_at(&env_path, "telegram", "GATEWAY_WEBHOOK_BIND", "x").is_err());
        assert!(!env_path.exists());
    }

    #[test]
    fn empty_or_multiline_values_are_refused_without_touching_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "KEEP_ME=1\n").unwrap();
        assert!(set_credential_at(&env_path, "telegram", "TELEGRAM_BOT_TOKEN", "  ").is_err());
        assert!(set_credential_at(&env_path, "telegram", "TELEGRAM_BOT_TOKEN", "a\nb").is_err());
        assert_eq!(std::fs::read_to_string(&env_path).unwrap(), "KEEP_ME=1\n");
    }
}
