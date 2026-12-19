//! Host-local access to the gateway's platform credentials and on/off
//! toggles (see `docs/hermes-desktop-phase3.md` §5a).
//!
//! The CLI owns the live surface (`crates/vikram-cli/src/gateway_config.rs`):
//! credentials resolve env-first, then `$VIKRAM_HOME/.env` (`env()`, `:395`);
//! `vikram gateway add` scaffolds `KEY=value` lines into that same file at
//! 0600 (`write_scaffold`, `:848`); per-platform on/off toggles live in
//! `$VIKRAM_HOME/gateway.json` (`GatewayConfig`, `:429-491`: shape
//! `{"platforms": {"<name>": {"enabled": bool}}}`), handled here by
//! `set_enabled` and the `enabled` field on `PlatformInfo`. That crate is a
//! binary with no library surface, so the platform table below mirrors
//! `PLATFORM_SPECS` (`:91-262`) — keep it in step when a platform is added
//! there.
//!
//! Presence only: nothing here returns a stored credential value.
//! `configured` mirrors `vikram gateway list` (`PlatformSpec::missing`,
//! `:412`): every required variable present, plus `GATEWAY_WEBHOOK_BIND`
//! for webhook platforms (without it the routes are never built). `enabled`
//! mirrors `GatewayConfig::toggle`/`is_disabled` (`:470-478`): only an
//! explicit `enabled: false` disables a platform; `enabled: true` and
//! absence (auto, follows the environment) both report `true`. Credential
//! writes go through the same mechanism as `vikram-runtime`'s `write_secret`
//! (`config.rs:1298`): the operator's `.env` with comments and unrelated
//! lines preserved, the target line rewritten in place, created 0600 via a
//! same-directory temp file swapped in by rename. Toggle writes use that
//! same atomic 0600 temp+rename, serialize pretty JSON plus a newline like
//! the CLI's `save` (`:488-490`), and preserve other platforms/keys. A
//! corrupt `gateway.json` is an error here and is never overwritten — the
//! CLI's `list`/`set_flag` also surface `load()` errors (`:505`, `:562`),
//! unlike `load_for_run`'s warn-and-treat-as-auto (`:457-464`).

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use vikram_runtime::config::{parse_dotenv, vikram_home};

/// One gateway platform for a settings page: its canonical name, whether its
/// required credentials are present, whether it is enabled, and the variable
/// names it accepts. Field *names* only — never values. `enabled` is `false`
/// only when `gateway.json` explicitly sets `enabled: false` for the
/// platform; `enabled: true` and absence (auto) both report `true`,
/// mirroring `GatewayConfig::is_disabled` (CLI `gateway_config.rs:476-478`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformInfo {
    pub name: String,
    pub configured: bool,
    pub enabled: bool,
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

/// Every environment variable name any built-in gateway platform accepts,
/// including the shared webhook listener bind, sorted and deduplicated.
pub fn env_field_names() -> Vec<String> {
    let mut names: Vec<String> = SPECS.iter().flat_map(fields_of).collect();
    names.sort();
    names.dedup();
    names
}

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

fn gateway_path_at(home: &Path) -> PathBuf {
    home.join("gateway.json")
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
/// and whether it is enabled on this machine. Discovered user/project
/// manifest platforms (`$VIKRAM_HOME/platforms/<name>/platform.json`;
/// gateway_config.rs:284) are not listed here. A corrupt `gateway.json` is
/// an error, mirroring the CLI's `list` (`load()?`, gateway_config.rs:505).
pub fn list_platforms() -> Result<Vec<PlatformInfo>, String> {
    let home = vikram_home();
    list_platforms_at(&dotenv_path_at(&home), &gateway_path_at(&home), &|name| {
        std::env::var(name).ok()
    })
}

fn list_platforms_at(
    env_path: &Path,
    gateway_path: &Path,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<PlatformInfo>, String> {
    let file_vars = read_dotenv(env_path)?;
    let gateway = read_gateway_value(gateway_path)?;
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
                enabled: platform_enabled(&gateway, spec.name),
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

/// Read `$VIKRAM_HOME/gateway.json` as generic JSON so unrelated keys
/// survive a toggle. A missing file starts fresh as `{"platforms": {}}`,
/// mirroring the CLI's `load()` default (gateway_config.rs:447-449). A
/// corrupt or shape-invalid file is an error; callers must not overwrite it.
fn read_gateway_value(path: &Path) -> Result<serde_json::Value, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::json!({"platforms": {}}));
        }
        Err(err) => return Err(format!("could not read {}: {err}", path.display())),
    };
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|err| format!("could not parse {}: {err}", path.display()))?;
    validate_gateway_value(&value, path)?;
    Ok(value)
}

/// The CLI deserializes into `GatewayConfig` (gateway_config.rs:429-437),
/// so anything that is not `{"platforms": {"<name>": {"enabled": bool}}}`
/// (extra keys aside, top-level `platforms` omittable via `serde(default)`,
/// `:430`) counts as corrupt.
fn validate_gateway_value(value: &serde_json::Value, path: &Path) -> Result<(), String> {
    let corrupt = |detail: String| format!("could not parse {}: {detail}", path.display());
    let Some(root) = value.as_object() else {
        return Err(corrupt("top level must be a JSON object".to_string()));
    };
    if let Some(platforms) = root.get("platforms") {
        let Some(platforms) = platforms.as_object() else {
            return Err(corrupt("\"platforms\" must be an object".to_string()));
        };
        for (name, toggle) in platforms {
            let Some(toggle) = toggle.as_object() else {
                return Err(corrupt(format!("platform '{name}' must be an object")));
            };
            match toggle.get("enabled") {
                Some(enabled) if enabled.is_boolean() => {}
                Some(_) => {
                    return Err(corrupt(format!(
                        "platform '{name}'.enabled must be a boolean"
                    )));
                }
                None => {
                    return Err(corrupt(format!("platform '{name}' is missing \"enabled\"")));
                }
            }
        }
    }
    Ok(())
}

/// Whether `name` is enabled in `gateway`: only an explicit
/// `enabled: false` disables it. Mirrors `GatewayConfig::toggle`
/// (gateway_config.rs:470-472) and `is_disabled` (`:476-478`,
/// `toggle(name) == Some(false)`); `Some(true)` and absence (auto) both
/// leave the platform following its environment.
fn platform_enabled(gateway: &serde_json::Value, name: &str) -> bool {
    let toggle = gateway
        .get("platforms")
        .and_then(|platforms| platforms.get(name))
        .and_then(|toggle| toggle.get("enabled"))
        .and_then(serde_json::Value::as_bool);
    toggle != Some(false)
}

/// Set `platform`'s on/off toggle in `$VIKRAM_HOME/gateway.json`, the file
/// `vikram gateway enable|disable` writes. The platform name is matched
/// trimmed and lowercased, like `set_flag` (gateway_config.rs:560-563).
/// Unknown platforms are errors and leave the file untouched. A missing
/// file starts fresh as `{"platforms": {}}`; a corrupt file is an error
/// and is never overwritten. Other platforms and keys are preserved.
pub fn set_enabled(platform: &str, enabled: bool) -> Result<(), String> {
    set_enabled_at(&gateway_path_at(&vikram_home()), platform, enabled)
}

fn set_enabled_at(gateway_path: &Path, platform: &str, enabled: bool) -> Result<(), String> {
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
    let mut value = read_gateway_value(gateway_path)?;
    let corrupt = || {
        format!(
            "could not parse {}: invalid gateway config shape",
            gateway_path.display()
        )
    };
    let Some(root) = value.as_object_mut() else {
        return Err(corrupt());
    };
    if !root.contains_key("platforms") {
        root.insert(
            "platforms".to_string(),
            serde_json::Value::Object(serde_json::Map::new()),
        );
    }
    let Some(platforms) = root
        .get_mut("platforms")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Err(corrupt());
    };
    let entry = platforms
        .entry(spec.name.to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(toggle) = entry.as_object_mut() else {
        return Err(corrupt());
    };
    toggle.insert("enabled".to_string(), serde_json::Value::Bool(enabled));
    write_gateway_value(gateway_path, &value)
}

/// Write `gateway.json` atomically at 0600 via a same-directory temp file
/// swapped in by rename — the same mechanism as `write_dotenv_value` —
/// serialized pretty plus a trailing newline like the CLI's `save`
/// (gateway_config.rs:485-491).
fn write_gateway_value(gateway_path: &Path, value: &serde_json::Value) -> Result<(), String> {
    let home = gateway_path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(home)
        .map_err(|err| format!("could not create {}: {err}", home.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("could not make {} private (0o700): {err}", home.display()))?;
    }
    let body = serde_json::to_string_pretty(value)
        .map_err(|err| format!("could not serialize {}: {err}", gateway_path.display()))?;
    let body = format!("{body}\n");
    let temporary = home.join(format!(".gateway.json.{}.tmp", std::process::id()));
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
    std::fs::rename(&temporary, gateway_path).map_err(|err| {
        let _ = std::fs::remove_file(&temporary);
        format!("could not write {}: {err}", gateway_path.display())
    })?;
    Ok(())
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
        let platforms =
            list_platforms_at(&env_path, &dir.path().join("gateway.json"), &no_env).unwrap();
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
        let platforms =
            list_platforms_at(&env_path, &dir.path().join("gateway.json"), &no_env).unwrap();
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
        let platforms =
            list_platforms_at(&env_path, &dir.path().join("gateway.json"), &no_env).unwrap();
        assert!(!platform("slack", &platforms).configured);
        set_credential_at(&env_path, "slack", "GATEWAY_WEBHOOK_BIND", "127.0.0.1:8787").unwrap();
        let platforms =
            list_platforms_at(&env_path, &dir.path().join("gateway.json"), &no_env).unwrap();
        assert!(platform("slack", &platforms).configured);
    }

    #[test]
    fn process_environment_counts_toward_presence_like_the_cli_env_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let with_token =
            |name: &str| (name == "TELEGRAM_BOT_TOKEN").then(|| "from-env".to_string());
        let platforms =
            list_platforms_at(&env_path, &dir.path().join("gateway.json"), &with_token).unwrap();
        assert!(platform("telegram", &platforms).configured);
        // A blank environment value is not configured, matching the CLI.
        let blank = |name: &str| (name == "TELEGRAM_BOT_TOKEN").then(|| "  ".to_string());
        let platforms =
            list_platforms_at(&env_path, &dir.path().join("gateway.json"), &blank).unwrap();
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

    #[test]
    fn absent_gateway_json_defaults_every_platform_to_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let gateway_path = dir.path().join("gateway.json");
        let platforms = list_platforms_at(&env_path, &gateway_path, &no_env).unwrap();
        assert_eq!(platforms.len(), 28, "{platforms:?}");
        // Absence is auto in the CLI, and auto reports enabled.
        assert!(platforms.iter().all(|info| info.enabled), "{platforms:?}");
        assert!(platforms.iter().all(|info| !info.configured));
    }

    #[test]
    fn set_enabled_round_trips_true_and_false_via_gateway_json() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let gateway_path = dir.path().join("gateway.json");
        set_enabled_at(&gateway_path, "Telegram", false).unwrap();
        let raw = std::fs::read_to_string(&gateway_path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"platforms": {"telegram": {"enabled": false}}})
        );
        let platforms = list_platforms_at(&env_path, &gateway_path, &no_env).unwrap();
        assert!(!platform("telegram", &platforms).enabled);
        // Untouched platforms stay auto, which reports enabled.
        assert!(platform("discord", &platforms).enabled);
        set_enabled_at(&gateway_path, "telegram", true).unwrap();
        let raw = std::fs::read_to_string(&gateway_path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["platforms"]["telegram"]["enabled"], true);
        let platforms = list_platforms_at(&env_path, &gateway_path, &no_env).unwrap();
        assert!(platform("telegram", &platforms).enabled);
    }

    #[cfg(unix)]
    #[test]
    fn a_written_gateway_json_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let gateway_path = dir.path().join("gateway.json");
        set_enabled_at(&gateway_path, "discord", false).unwrap();
        let mode = std::fs::metadata(&gateway_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn setting_enabled_preserves_other_platforms_and_keys() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let gateway_path = dir.path().join("gateway.json");
        std::fs::write(
            &gateway_path,
            "{\"platforms\": {\"discord\": {\"enabled\": false}, \
             \"ntfy\": {\"enabled\": true, \"note\": \"keep\"}}, \
             \"other_key\": {\"x\": 1}}\n",
        )
        .unwrap();
        set_enabled_at(&gateway_path, "telegram", false).unwrap();
        let raw = std::fs::read_to_string(&gateway_path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["platforms"]["discord"]["enabled"], false);
        assert_eq!(json["platforms"]["ntfy"]["enabled"], true);
        assert_eq!(json["platforms"]["ntfy"]["note"], "keep");
        assert_eq!(json["platforms"]["telegram"]["enabled"], false);
        assert_eq!(json["other_key"]["x"], 1);
        let platforms = list_platforms_at(&env_path, &gateway_path, &no_env).unwrap();
        assert!(!platform("discord", &platforms).enabled);
        assert!(platform("ntfy", &platforms).enabled);
        assert!(!platform("telegram", &platforms).enabled);
    }

    #[test]
    fn unknown_platform_toggle_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let gateway_path = dir.path().join("gateway.json");
        let err = set_enabled_at(&gateway_path, "myspace", false).unwrap_err();
        assert!(err.contains("unknown gateway platform 'myspace'"), "{err}");
        assert!(err.contains("telegram"), "{err}");
        assert!(!gateway_path.exists());
        std::fs::write(&gateway_path, "{\"platforms\": {}}\n").unwrap();
        assert!(set_enabled_at(&gateway_path, "myspace", true).is_err());
        assert_eq!(
            std::fs::read_to_string(&gateway_path).unwrap(),
            "{\"platforms\": {}}\n"
        );
    }

    #[test]
    fn corrupt_gateway_json_is_refused_without_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let gateway_path = dir.path().join("gateway.json");
        std::fs::write(&gateway_path, "{ not json\n").unwrap();
        let err = set_enabled_at(&gateway_path, "telegram", false).unwrap_err();
        assert!(err.contains("could not parse"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&gateway_path).unwrap(),
            "{ not json\n"
        );
        let err = list_platforms_at(&env_path, &gateway_path, &no_env).unwrap_err();
        assert!(err.contains("could not parse"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&gateway_path).unwrap(),
            "{ not json\n"
        );
        // Shape-invalid JSON (enabled is not a bool) is corrupt the same way.
        std::fs::write(
            &gateway_path,
            "{\"platforms\": {\"telegram\": {\"enabled\": \"yes\"}}}\n",
        )
        .unwrap();
        assert!(set_enabled_at(&gateway_path, "telegram", false).is_err());
        assert_eq!(
            std::fs::read_to_string(&gateway_path).unwrap(),
            "{\"platforms\": {\"telegram\": {\"enabled\": \"yes\"}}}\n"
        );
    }
}
