//! Access-policy / authorization (module 4 of the foundation).
//!
//! Port of the decision core of hermes `gateway/authz_mixin.py`. There is exactly one layer:
//! [`authorize_source`], the central, default-deny union run by the gateway runner. Hermes'
//! second layer — a per-adapter own-policy mixin (`access_policy_mixin.py`, `*_DM_POLICY` /
//! `*_GROUP_POLICY` env surface) — was deliberately not ported: no adapter in this tree exposes
//! an intake policy of its own (the adapters that parse an allowlist, e.g. Buzz's
//! `allowed_pubkeys`, enforce it at dispatch before an event reaches the runner), so a central
//! snapshot type would be dead surface. The decision order and the deny-by-default stance
//! mirror hermes exactly (see docs/gateway-port-plan.md for the full verbatim decision list):
//!
//!    0. local owner principals (LOCAL / Desktop / TUI) are always authorized
//!    1. webhook / `trusted_inbound` → allowed (HMAC-verified upstream)
//!    2. chat-scoped grant: `*_GROUP_ALLOWED_CHATS` env, or an admitted bot via `allow_bots`
//!       mode `mentions|all`
//!    3. missing user_id → denied
//!    4. `allow_all` env truthy → allowed
//!    5. adapter-verified `role_authorized` → allowed
//!    6. operator-approved pairing code → allowed
//!    7. assembled allowlists (platform ∪ group-user ∪ global; forum/group only lists) →
//!       wildcard / principal-match verdict
//!    8. otherwise: `GATEWAY_ALLOW_ALL_USERS`, else deny
//!
//! Wire notes kept faithful to hermes: truthy envs are `{true, 1, yes}`; `*` wildcard is the
//! only wildcard marker; `_GROUP_CHAT_TYPES = {group, forum, channel}` while only
//! `{group, forum}` (never `channel`) consult the group-user / group-chat lists — the channel
//! distinction is deliberate and must not blur; Telegram's legacy `-<chat-id>` values in
//! `TELEGRAM_GROUP_ALLOWED_USERS` are honored as chat IDs (deprecated path).
//!
//! Aliases: WhatsApp principals expand to their lid/phone/jid alias set before matching;
//! Buzz/Nostr entries are normalized npub→hex; SimpleX matches the numeric contact id only.
//!
//! All env reads flow through the [`EnvLookup`] trait so every decision is testable without
//! touching process env. Pairing approval is injected through [`PairingVerdict`].

use std::collections::HashSet;

use crate::event::SessionSource;

pub const OPTIN_TRUTHY: [&str; 3] = ["true", "1", "yes"];
pub const GROUP_CHAT_TYPES: [&str; 3] = ["group", "forum", "channel"];
pub const GROUP_FORUM_TYPES: [&str; 2] = ["group", "forum"];
pub const GLOBAL_ALLOWED_ENV: &str = "GATEWAY_ALLOWED_USERS";
pub const GLOBAL_ALLOW_ALL_ENV: &str = "GATEWAY_ALLOW_ALL_USERS";
/// Only Telegram is hard-wired to a group-user sender list.
pub const GROUP_USER_ENV: [(&str, &str); 1] = [("telegram", "TELEGRAM_GROUP_ALLOWED_USERS")];

/// Read-only view over the process environment (or a test map).
pub trait EnvLookup {
    fn get(&self, key: &str) -> Option<String>;
}

impl EnvLookup for std::collections::HashMap<String, String> {
    fn get(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

/// Pairing-store projection needed by the authorizer (implemented by `pairing.rs`).
pub trait PairingVerdict {
    fn is_approved(&self, platform: &str, user_id: &str) -> bool;

    /// Record a device discriminator observed for an approved principal. Returns
    /// whether the device list changed. Default: nothing recorded, nothing changed.
    fn note_device(&self, _platform: &str, _user_id: &str, _device_id: &str) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ChatKind {
    #[default]
    Dm,
    Group,
    Forum,
    Channel,
    Unknown,
}

impl ChatKind {
    pub fn from_chat_type(ct: &str) -> Self {
        match ct.trim().to_ascii_lowercase().as_str() {
            "dm" => ChatKind::Dm,
            "group" => ChatKind::Group,
            "forum" => ChatKind::Forum,
            "channel" => ChatKind::Channel,
            _ => ChatKind::Unknown,
        }
    }
    pub fn is_group_family(&self) -> bool {
        matches!(self, ChatKind::Group | ChatKind::Forum | ChatKind::Channel)
    }
    pub fn is_forum_family(&self) -> bool {
        matches!(self, ChatKind::Group | ChatKind::Forum)
    }
}

pub fn is_truthy(raw: &str) -> bool {
    OPTIN_TRUTHY.contains(&raw.trim().to_ascii_lowercase().as_str())
}

/// Decode an allowlist value: JSON/YAML-ish list literal when it starts with `[`, else
/// comma-separated scalar. Strips surrounding quotes. Mirrors hermes `_coerce_allow_set`.
pub fn coerce_allow_set(raw: Option<&str>) -> HashSet<String> {
    let Some(raw) = raw else {
        return HashSet::new();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return HashSet::new();
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return inner
            .split(',')
            .map(|s| trim_quotes(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
    }
    trimmed
        .split(',')
        .map(|s| trim_quotes(s.trim()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn trim_quotes(s: &str) -> String {
    s.trim_matches(|c| c == '"' || c == '\'').to_string()
}

pub fn allows(allowed: &HashSet<String>, candidate: &str) -> bool {
    allowed.contains("*") || allowed.contains(candidate)
}

/// Expand WhatsApp principals to the full lid/phone/jid alias set (authorization-time).
pub(crate) fn whatsapp_auth_aliases(id: &str) -> HashSet<String> {
    let normalized = crate::routing::canonical_whatsapp_identifier(id);
    if normalized.is_empty() {
        return HashSet::new();
    }
    let mut out = HashSet::new();
    out.insert(normalized.clone());
    if !normalized.contains('@') {
        // A `:device` local part only has meaning on a `@lid`; expanding it into
        // `number:device@s.whatsapp.net` would alias a different phone principal.
        if !normalized.contains(':') {
            out.insert(format!("{normalized}@s.whatsapp.net"));
            out.insert(format!("{normalized}@lid"));
        }
    } else {
        let local = normalized.split('@').next().unwrap_or_default().to_string();
        out.insert(local);
    }
    out
}

/// Buzz/Nostr: npub bech32 → hex (decode-only, no wasm). Entries and principals are normalized
/// the same way. Non-nostr platforms return the candidate unchanged.
fn normalize_nostr(id: &str) -> String {
    let lower = id.trim();
    const ALPHABET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    const GEN: [u32; 5] = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
    fn polymod(values: &[u8]) -> u32 {
        let mut chk = 1u32;
        for &v in values {
            let top = chk >> 25;
            chk = ((chk & 0x01ffffff) << 5) ^ u32::from(v);
            for (i, g) in GEN.iter().enumerate() {
                if (top >> i) & 1 == 1 {
                    chk ^= g;
                }
            }
        }
        chk
    }
    if lower.starts_with("npub1") {
        let hrp = b"npub";
        let data = &lower.as_bytes()[5..];
        let values: Option<Vec<u8>> = data
            .iter()
            .map(|b| ALPHABET.iter().position(|a| a == b).map(|p| p as u8))
            .collect();
        if let Some(values) = values
            && values.len() >= 6
        {
            let hrp_expand: Vec<u8> = hrp
                .iter()
                .map(|c| c >> 5)
                .chain(std::iter::once(0))
                .chain(hrp.iter().map(|c| c & 31))
                .collect();
            let mut full = hrp_expand.clone();
            full.extend_from_slice(&values);
            if polymod(&full) == 1 {
                // Drop the 6-char checksum, convert 5-bit groups to bytes.
                let data = &values[..values.len() - 6];
                let mut acc = 0u32;
                let mut bits = 0u32;
                let mut out = Vec::with_capacity(32);
                for &v in data {
                    acc = (acc << 5) | u32::from(v);
                    bits += 5;
                    if bits >= 8 {
                        bits -= 8;
                        out.push(((acc >> bits) & 0xff) as u8);
                    }
                }
                if out.len() == 32 {
                    return out.iter().map(|b| format!("{b:02x}")).collect();
                }
            }
        }
    }
    lower.to_string()
}

/// What the runner knows about the platform at decision time.
#[derive(Clone, Debug, Default)]
pub struct PlatformAuthSpec {
    pub allowed_users_env: Option<String>,
    pub allow_all_env: Option<String>,
    pub group_allowed_chats_env: Option<String>,
    pub allow_bots_env: Option<String>,
    pub trusted_inbound: bool,
}

#[derive(Clone, Debug)]
pub struct AuthzInput<'a> {
    pub source: &'a SessionSource,
    /// True when the adapter verified a platform role (e.g. DISCORD_ALLOWED_ROLES).
    pub role_authorized: bool,
    pub is_bot: bool,
    pub spec: &'a PlatformAuthSpec,
    pub allow_adapter_delegation: bool,
}

/// The central authorizer. `env` is the process-environment view; `pairing` consulted only
/// after env allowlists fail (pairing ≠ access).
pub fn authorize_source(
    input: &AuthzInput,
    env: &dyn EnvLookup,
    pairing: Option<&dyn PairingVerdict>,
) -> bool {
    let source = input.source;
    let platform_value = source.platform.as_str();
    // 0. Local principals are the host owner.
    if platform_value == "local" {
        return true;
    }
    // 1. Webhook / trusted upstream.
    if platform_value == "webhook" || input.spec.trusted_inbound {
        return true;
    }
    let is_group = ChatKind::from_chat_type(&source.chat_type).is_group_family();
    let is_forum = ChatKind::from_chat_type(&source.chat_type).is_forum_family();

    // 2. Chat-scoped grant.
    if is_group
        && let Some(env_name) = &input.spec.group_allowed_chats_env
        && allows(
            &coerce_allow_set(env.get(env_name).as_deref()),
            &source.chat_id,
        )
    {
        return true;
    }
    if input.is_bot
        && let Some(env_name) = &input.spec.allow_bots_env
    {
        let mode = env
            .get(env_name)
            .unwrap_or_else(|| "none".to_string())
            .trim()
            .to_ascii_lowercase();
        if mode == "mentions" || mode == "all" {
            return true;
        }
    }

    // 3. Missing user id → deny.
    let user_id = source.user_id.as_deref().unwrap_or("");
    if user_id.is_empty() {
        return false;
    }

    // 4. allow-all env.
    if let Some(env_name) = input.spec.allow_all_env.as_deref()
        && let Some(raw) = env.get(env_name)
        && is_truthy(&raw)
    {
        return true;
    }
    // 5. Role authorization.
    if input.allow_adapter_delegation && input.role_authorized {
        return true;
    }

    // The assembled allowlists are resolved before pairing.
    let platform_allowlist = input
        .spec
        .allowed_users_env
        .as_ref()
        .and_then(|k| env.get(k));
    let group_user_allowlist = group_user_env_for(platform_value)
        .filter(|_| is_forum)
        .and_then(|k| env.get(k));
    let group_chat_allowlist = input
        .spec
        .group_allowed_chats_env
        .as_ref()
        .filter(|_| is_forum)
        .and_then(|k| env.get(k));
    let global_allowlist = env.get(GLOBAL_ALLOWED_ENV);

    // 6. Operator-approved pairing code.
    if let Some(store) = pairing
        && store.is_approved(platform_value, user_id)
    {
        // Record a new device of an already-paired human at the only point that
        // proves the principal is paired, so unpaired senders can never seed
        // device rows. The verdict stands either way — a device is attribution.
        if let Some(device) = source.device_id.as_deref().filter(|d| !d.is_empty()) {
            store.note_device(platform_value, user_id, device);
        }
        return true;
    }

    if platform_allowlist.is_none()
        && group_user_allowlist.is_none()
        && group_chat_allowlist.is_none()
        && global_allowlist.is_none()
    {
        // No env allowlists configured anywhere: the global allow-all is the last door.
        return env.get(GLOBAL_ALLOW_ALL_ENV).is_some_and(|v| is_truthy(&v));
    }

    // Group / forum chat-ID grant (forum family only — channel lists never apply).
    if is_forum {
        if let Some(raw) = group_chat_allowlist.as_deref()
            && allows(&coerce_allow_set(Some(raw)), &source.chat_id)
        {
            return true;
        }
        if platform_value == "telegram"
            && let Some(raw) = group_user_allowlist.as_deref()
            && legacy_telegram_chat_grant(raw, &source.chat_id)
        {
            return true;
        }
    }

    let mut allowed_ids = coerce_allow_set(platform_allowlist.as_deref());
    allowed_ids.extend(coerce_allow_set(group_user_allowlist.as_deref()));
    allowed_ids.extend(coerce_allow_set(global_allowlist.as_deref()));
    if allowed_ids.contains("*") {
        return true;
    }
    principal_matches(
        platform_value,
        user_id,
        source.user_id_alt.as_deref(),
        &allowed_ids,
    )
}

fn group_user_env_for(platform: &str) -> Option<&'static str> {
    GROUP_USER_ENV
        .iter()
        .find(|(p, _)| *p == platform)
        .map(|(_, e)| *e)
}

/// Telegram legacy: "-"-prefixed values in TELEGRAM_GROUP_ALLOWED_USERS mean chat IDs.
fn legacy_telegram_chat_grant(raw: &str, chat_id: &str) -> bool {
    raw.split(',')
        .map(|s| s.trim())
        .filter(|s| s.starts_with('-'))
        .any(|s| s == chat_id)
}

/// Principal-vs-allowlist match with platform-specific alias semantics.
fn principal_matches(
    platform: &str,
    user_id: &str,
    user_id_alt: Option<&str>,
    allowed_ids: &HashSet<String>,
) -> bool {
    let mut check_ids: HashSet<String> = HashSet::new();
    check_ids.insert(user_id.to_string());
    if let Some(alt) = user_id_alt {
        let a = alt.trim();
        if !a.is_empty() {
            check_ids.insert(a.to_string());
        }
    }
    let mut allowed_expanded = allowed_ids.clone();
    match platform {
        "whatsapp" | "whatsapp_cloud" => {
            check_ids.extend(whatsapp_auth_aliases(user_id));
            if let Some(alt) = user_id_alt {
                check_ids.extend(whatsapp_auth_aliases(alt));
            }
            let mut expanded = HashSet::new();
            for entry in allowed_ids {
                expanded.extend(whatsapp_auth_aliases(entry));
            }
            allowed_expanded = expanded;
            allowed_expanded.extend(allowed_ids.iter().cloned());
        }
        "buzz" => {
            let expanded: HashSet<String> =
                allowed_ids.iter().map(|e| normalize_nostr(e)).collect();
            // Keep the raw entries too, like the whatsapp arm: an entry differing only by case
            // must not silently stop matching.
            allowed_expanded = expanded;
            allowed_expanded.extend(allowed_ids.iter().cloned());
            check_ids.insert(normalize_nostr(user_id));
            if let Some(alt) = user_id_alt {
                check_ids.insert(normalize_nostr(alt));
            }
        }
        "simplex" => {
            // Only the numeric contactId is trusted; display names are attacker-controlled.
            let keep = |id: &str| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit());
            check_ids.retain(|i| keep(i));
            allowed_expanded.retain(|i| keep(i));
        }
        _ => {}
    }
    !check_ids
        .intersection(&allowed_expanded)
        .collect::<Vec<_>>()
        .is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Platform;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn spec() -> PlatformAuthSpec {
        PlatformAuthSpec {
            allowed_users_env: Some("TELEGRAM_ALLOWED_USERS".into()),
            allow_all_env: Some("TELEGRAM_ALLOW_ALL_USERS".into()),
            group_allowed_chats_env: Some("TELEGRAM_GROUP_ALLOWED_CHATS".into()),
            allow_bots_env: Some("TELEGRAM_ALLOW_BOTS".into()),
            trusted_inbound: false,
        }
    }

    fn src(platform: &str, chat_type: &str, chat_id: &str, user_id: Option<&str>) -> SessionSource {
        let mut s = SessionSource::new(Platform::new(platform).expect("valid platform"), chat_id);
        if chat_type != "dm" {
            s.chat_type = chat_type.to_string();
        }
        s.user_id = user_id.map(|u| u.to_string());
        s
    }

    #[test]
    fn local_platform_always_allowed() {
        let s = src("local", "dm", "cli", None);
        let e = env(&[]);
        assert!(authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            None,
        ));
    }

    #[test]
    fn user_id_missing_denied() {
        let s = src("telegram", "dm", "123", None);
        let e = env(&[]);
        assert!(!authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            None,
        ));
    }

    #[test]
    fn allow_all_env_admits() {
        let s = src("telegram", "dm", "123", Some("u1"));
        let e = env(&[("TELEGRAM_ALLOW_ALL_USERS", "true")]);
        assert!(authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            None,
        ));
    }

    #[test]
    fn allowlist_admits_listed_user() {
        let s = src("telegram", "dm", "123", Some("u1"));
        let e = env(&[("TELEGRAM_ALLOWED_USERS", "u1, u2")]);
        assert!(authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            None,
        ));
        assert!(!authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &env(&[("TELEGRAM_ALLOWED_USERS", "u9")]),
            None,
        ));
    }

    #[test]
    fn wildcard_admits_anyone() {
        let s = src("telegram", "dm", "123", Some("u1"));
        let e = env(&[("TELEGRAM_ALLOWED_USERS", "*")]);
        assert!(authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            None,
        ));
    }

    #[test]
    fn group_chat_env_admits_chat_even_without_user() {
        let s = src("telegram", "group", "-100123", None);
        let e = env(&[("TELEGRAM_GROUP_ALLOWED_CHATS", "-100999, -100123")]);
        assert!(authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            None,
        ));
    }

    #[test]
    fn channel_type_uses_group_chat_list_but_not_group_user_list() {
        // hermes _GROUP_CHAT_TYPES = {group, forum, channel}: chat-scoped grant applies to channels.
        let s = src("telegram", "channel", "-100123", Some("u1"));
        let e = env(&[("TELEGRAM_GROUP_ALLOWED_CHATS", "-100123")]);
        assert!(authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            None,
        ));
        // channel is NOT forum-family -> TELEGRAM_GROUP_ALLOWED_USERS (sender list) never applies.
        let s = src("telegram", "channel", "-100999", Some("u1"));
        let e = env(&[("TELEGRAM_GROUP_ALLOWED_USERS", "u1")]);
        assert!(!authorize_source(
            &AuthzInput {
                source: &s,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            None,
        ));
    }

    #[test]
    fn json_list_literal_decodes() {
        let set = coerce_allow_set(Some("[\"-1001\", 2]"));
        assert!(set.contains("-1001"));
        assert!(set.contains("2"));
        let set = coerce_allow_set(Some("a, \"b c\",'d'"));
        assert_eq!(
            set,
            ["a", "b c", "d"].into_iter().map(String::from).collect()
        );
    }

    #[test]
    fn truthy_detection() {
        assert!(is_truthy("TRUE"));
        assert!(is_truthy(" yes "));
        assert!(is_truthy("1"));
        assert!(!is_truthy("false"));
        assert!(!is_truthy(""));
    }

    #[test]
    fn napub_decodes_to_hex_shape() {
        // Not a valid npub — must pass through unchanged instead of panicking.
        assert_eq!(normalize_nostr("npub1notvalid"), "npub1notvalid");
        assert_eq!(normalize_nostr("deadbeef"), "deadbeef");
    }

    /// A pairing verdict that approves a fixed user list and records every
    /// device note it receives, so the authorize wiring is observable.
    struct RecordingPairing {
        approved: &'static [&'static str],
        notes: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingPairing {
        fn notes(&self) -> Vec<String> {
            self.notes.lock().unwrap().clone()
        }
    }

    impl PairingVerdict for RecordingPairing {
        fn is_approved(&self, platform: &str, user_id: &str) -> bool {
            platform == "telegram" && self.approved.contains(&user_id)
        }
        fn note_device(&self, platform: &str, user_id: &str, device_id: &str) -> bool {
            if let Ok(mut notes) = self.notes.lock() {
                notes.push(format!("{platform}:{user_id}:{device_id}"));
                true
            } else {
                false
            }
        }
    }

    #[test]
    fn authorize_records_a_new_device_of_a_paired_sender() {
        let e = env(&[]);
        let pairing = RecordingPairing {
            approved: &["u1"],
            notes: std::sync::Mutex::new(Vec::new()),
        };
        let device = |user: Option<&str>| {
            let mut s = src("telegram", "dm", "123", user);
            s.device_id = Some("desktop-2".to_string());
            s
        };
        // A paired sender's device is recorded at authorize time.
        assert!(authorize_source(
            &AuthzInput {
                source: &device(Some("u1")),
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            Some(&pairing),
        ));
        assert_eq!(pairing.notes(), vec!["telegram:u1:desktop-2".to_string()]);
        // An unpaired sender's device is never recorded: the deny happens first.
        assert!(!authorize_source(
            &AuthzInput {
                source: &device(Some("u2")),
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            Some(&pairing),
        ));
        assert_eq!(pairing.notes(), vec!["telegram:u1:desktop-2".to_string()]);
        // A device-less message records nothing.
        let plain = src("telegram", "dm", "123", Some("u1"));
        assert!(authorize_source(
            &AuthzInput {
                source: &plain,
                role_authorized: false,
                is_bot: false,
                spec: &spec(),
                allow_adapter_delegation: true
            },
            &e,
            Some(&pairing),
        ));
        assert_eq!(pairing.notes(), vec!["telegram:u1:desktop-2".to_string()]);
    }
}
