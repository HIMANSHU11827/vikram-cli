//! Messaging platform catalog mirrored from Hermes' platform registry.
//!
//! The catalog drives the desktop Messaging page: which platforms exist, what
//! credentials each needs, and whether those credentials are present. Runtime
//! adapters are not wired into gateway-v2 yet, so the catalog deliberately
//! reports config state only and never claims a live connection.

use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy)]
pub struct EnvSpec {
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub required: bool,
    pub secret: bool,
}

const fn env(name: &'static str, label: &'static str, secret: bool) -> EnvSpec {
    EnvSpec {
        name,
        label,
        description: "",
        required: true,
        secret,
    }
}

const fn optional(name: &'static str, label: &'static str, secret: bool) -> EnvSpec {
    EnvSpec {
        name,
        label,
        description: "",
        required: false,
        secret,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PlatformSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub env: &'static [EnvSpec],
}

const TELEGRAM_ENV: &[EnvSpec] = &[env("TELEGRAM_BOT_TOKEN", "Bot token", true)];
const DISCORD_ENV: &[EnvSpec] = &[env("DISCORD_BOT_TOKEN", "Bot token", true)];
const SLACK_ENV: &[EnvSpec] = &[
    env("SLACK_BOT_TOKEN", "Bot token", true),
    env("SLACK_APP_TOKEN", "App token", true),
];
const MATTERMOST_ENV: &[EnvSpec] = &[
    env("MATTERMOST_URL", "Server URL", false),
    env("MATTERMOST_TOKEN", "Bot token", true),
];
const MATRIX_ENV: &[EnvSpec] = &[
    env("MATRIX_HOMESERVER", "Homeserver URL", false),
    env("MATRIX_ACCESS_TOKEN", "Access token", true),
    env("MATRIX_USER_ID", "User ID", false),
];
const WHATSAPP_ENV: &[EnvSpec] = &[
    optional("WHATSAPP_MODE", "Mode", false),
    optional("WHATSAPP_ALLOWED_USERS", "Allowed users", false),
];
const WHATSAPP_CLOUD_ENV: &[EnvSpec] = &[
    env("WHATSAPP_CLOUD_ACCESS_TOKEN", "Access token", true),
    env("WHATSAPP_CLOUD_PHONE_NUMBER_ID", "Phone number ID", false),
    env("WHATSAPP_CLOUD_VERIFY_TOKEN", "Webhook verify token", true),
    env("WHATSAPP_CLOUD_APP_SECRET", "App secret", true),
];
const SIGNAL_ENV: &[EnvSpec] = &[
    env("SIGNAL_HTTP_URL", "Signal bridge URL", false),
    env("SIGNAL_ACCOUNT", "Account number", false),
];
const EMAIL_ENV: &[EnvSpec] = &[
    env("EMAIL_ADDRESS", "Email address", false),
    env("EMAIL_PASSWORD", "Email password", true),
    env("EMAIL_IMAP_HOST", "IMAP host", false),
    env("EMAIL_SMTP_HOST", "SMTP host", false),
];
const SMS_ENV: &[EnvSpec] = &[
    env("TWILIO_ACCOUNT_SID", "Twilio account SID", false),
    env("TWILIO_AUTH_TOKEN", "Twilio auth token", true),
    env("TWILIO_PHONE_NUMBER", "Twilio phone number", false),
];
const BLUEBUBBLES_ENV: &[EnvSpec] = &[
    env("BLUEBUBBLES_SERVER_URL", "Server URL", false),
    env("BLUEBUBBLES_PASSWORD", "Password", true),
];
const GOOGLE_CHAT_ENV: &[EnvSpec] = &[
    env("GOOGLE_CHAT_PROJECT_ID", "Project ID", false),
    optional(
        "GOOGLE_CHAT_SERVICE_ACCOUNT_JSON",
        "Service account JSON",
        true,
    ),
    optional("GOOGLE_APPLICATION_CREDENTIALS", "Credentials file", false),
];
const LINE_ENV: &[EnvSpec] = &[
    env("LINE_CHANNEL_ACCESS_TOKEN", "Channel access token", true),
    env("LINE_CHANNEL_SECRET", "Channel secret", true),
];
const IRC_ENV: &[EnvSpec] = &[
    env("IRC_SERVER", "Server", false),
    env("IRC_NICKNAME", "Nickname", false),
    optional("IRC_CHANNEL", "Channel", false),
];
const NTFY_ENV: &[EnvSpec] = &[
    env("NTFY_TOPIC", "Topic", false),
    optional("NTFY_SERVER_URL", "Server URL", false),
    optional("NTFY_TOKEN", "Token", true),
];
const SIMPLEX_ENV: &[EnvSpec] = &[env("SIMPLEX_WS_URL", "WebSocket URL", false)];
const TEAMS_ENV: &[EnvSpec] = &[
    env("TEAMS_CLIENT_ID", "Client ID", false),
    env("TEAMS_CLIENT_SECRET", "Client secret", true),
    env("TEAMS_TENANT_ID", "Tenant ID", false),
];
const PHOTON_ENV: &[EnvSpec] = &[
    env("PHOTON_PROJECT_ID", "Project ID", false),
    env("PHOTON_PROJECT_SECRET", "Project secret", true),
];
const RAFT_ENV: &[EnvSpec] = &[
    env("RAFT_CHANNEL_TOKEN", "Channel token", true),
    optional("RAFT_PROFILE", "Profile", false),
];
const A2A_ENV: &[EnvSpec] = &[
    optional("A2A_BEARER_TOKEN", "Bearer token", true),
    optional("A2A_PORT", "Port", false),
];
const BUZZ_ENV: &[EnvSpec] = &[
    optional("BUZZ_PRIVATE_KEY", "Private key", true),
    optional("BUZZ_CREDENTIALS_FILE", "Credentials file", false),
];
const API_SERVER_ENV: &[EnvSpec] = &[
    optional("API_SERVER_KEY", "API key", true),
    optional("API_SERVER_PORT", "Port", false),
];
const WEBHOOK_ENV: &[EnvSpec] = &[
    optional("WEBHOOK_SECRET", "Webhook secret", true),
    optional("WEBHOOK_PORT", "Port", false),
];
const MSGRAPH_ENV: &[EnvSpec] = &[];
const RELAY_ENV: &[EnvSpec] = &[optional("GATEWAY_RELAY_URL", "Relay URL", false)];

pub static CATALOG: &[PlatformSpec] = &[
    PlatformSpec {
        id: "telegram",
        name: "Telegram",
        description: "Telegram Bot API bot.",
        env: TELEGRAM_ENV,
    },
    PlatformSpec {
        id: "discord",
        name: "Discord",
        description: "Discord bot with slash commands and threads.",
        env: DISCORD_ENV,
    },
    PlatformSpec {
        id: "slack",
        name: "Slack",
        description: "Slack workspace app using Socket Mode.",
        env: SLACK_ENV,
    },
    PlatformSpec {
        id: "mattermost",
        name: "Mattermost",
        description: "Self-hosted Mattermost team chat.",
        env: MATTERMOST_ENV,
    },
    PlatformSpec {
        id: "matrix",
        name: "Matrix",
        description: "Matrix homeserver rooms and direct messages.",
        env: MATRIX_ENV,
    },
    PlatformSpec {
        id: "whatsapp",
        name: "WhatsApp",
        description: "WhatsApp Web bridge with QR pairing.",
        env: WHATSAPP_ENV,
    },
    PlatformSpec {
        id: "whatsapp_cloud",
        name: "WhatsApp Business (Cloud)",
        description: "Official WhatsApp Business Cloud API.",
        env: WHATSAPP_CLOUD_ENV,
    },
    PlatformSpec {
        id: "signal",
        name: "Signal",
        description: "Signal via signal-cli HTTP bridge.",
        env: SIGNAL_ENV,
    },
    PlatformSpec {
        id: "bluebubbles",
        name: "BlueBubbles (iMessage)",
        description: "iMessage through a BlueBubbles server.",
        env: BLUEBUBBLES_ENV,
    },
    PlatformSpec {
        id: "email",
        name: "Email",
        description: "IMAP/SMTP mailbox support.",
        env: EMAIL_ENV,
    },
    PlatformSpec {
        id: "sms",
        name: "SMS (Twilio)",
        description: "SMS via Twilio webhooks.",
        env: SMS_ENV,
    },
    PlatformSpec {
        id: "google_chat",
        name: "Google Chat",
        description: "Google Chat spaces and direct messages.",
        env: GOOGLE_CHAT_ENV,
    },
    PlatformSpec {
        id: "line",
        name: "LINE",
        description: "LINE Messaging API bot.",
        env: LINE_ENV,
    },
    PlatformSpec {
        id: "irc",
        name: "IRC",
        description: "Classic IRC channels and direct messages.",
        env: IRC_ENV,
    },
    PlatformSpec {
        id: "ntfy",
        name: "ntfy",
        description: "Push notifications through ntfy topics.",
        env: NTFY_ENV,
    },
    PlatformSpec {
        id: "simplex",
        name: "SimpleX Chat",
        description: "SimpleX Chat via WebSocket bridge.",
        env: SIMPLEX_ENV,
    },
    PlatformSpec {
        id: "teams",
        name: "Microsoft Teams",
        description: "Microsoft Teams bot and Graph delivery.",
        env: TEAMS_ENV,
    },
    PlatformSpec {
        id: "photon",
        name: "iMessage via Photon",
        description: "iMessage through the Photon sidecar.",
        env: PHOTON_ENV,
    },
    PlatformSpec {
        id: "raft",
        name: "Raft",
        description: "Raft channel integration.",
        env: RAFT_ENV,
    },
    PlatformSpec {
        id: "a2a",
        name: "A2A",
        description: "Agent-to-Agent protocol endpoint.",
        env: A2A_ENV,
    },
    PlatformSpec {
        id: "buzz",
        name: "Buzz",
        description: "Buzz relay transport.",
        env: BUZZ_ENV,
    },
    PlatformSpec {
        id: "api_server",
        name: "API server",
        description: "OpenAI-compatible HTTP API for external clients.",
        env: API_SERVER_ENV,
    },
    PlatformSpec {
        id: "webhook",
        name: "Webhooks",
        description: "Receive events from GitHub, GitLab, and other webhook sources.",
        env: WEBHOOK_ENV,
    },
    PlatformSpec {
        id: "msgraph_webhook",
        name: "Microsoft Graph Webhook",
        description: "Receive Microsoft Graph change notifications.",
        env: MSGRAPH_ENV,
    },
    PlatformSpec {
        id: "relay",
        name: "Relay (experimental)",
        description: "Generic relay adapter fronted by a relay connector.",
        env: RELAY_ENV,
    },
];

pub fn find(id: &str) -> Option<&'static PlatformSpec> {
    let normalized = id.trim().to_ascii_lowercase();
    CATALOG.iter().find(|p| p.id == normalized)
}

pub fn env_allowed(platform_id: &str, env_key: &str) -> bool {
    find(platform_id)
        .map(|p| p.env.iter().any(|e| e.name == env_key))
        .unwrap_or(false)
}

/// Builds the rich platform rows expected by the desktop Messaging UI.
pub fn catalog_rows(
    gateways_cfg: Option<&serde_json::Map<String, Value>>,
    present_env: &HashSet<String>,
) -> Vec<Value> {
    CATALOG
        .iter()
        .map(|spec| {
            let enabled = gateways_cfg
                .and_then(|m| m.get(spec.id))
                .and_then(Value::as_object)
                .and_then(|o| o.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let env_vars: Vec<Value> = spec
                .env
                .iter()
                .map(|e| {
                    json!({
                        // Canonical MessagingEnvVarInfo fields expected by the desktop UI.
                        "key": e.name,
                        "prompt": e.label,
                        "description": e.description,
                        "required": e.required,
                        "is_password": e.secret,
                        "advanced": !e.required && e.secret,
                        "is_set": present_env.contains(e.name),
                        "redacted_value": null,
                        "url": null,
                        "value": "",
                        // Legacy/alias fields kept for older clients.
                        "name": e.name,
                        "label": e.label,
                        "secret": e.secret,
                    })
                })
                .collect();

            let required_present = spec
                .env
                .iter()
                .filter(|e| e.required)
                .all(|e| present_env.contains(e.name));
            let has_any = spec.env.iter().any(|e| present_env.contains(e.name));
            let requires_creds = spec.env.iter().any(|e| e.required);
            let configured = if requires_creds {
                required_present
            } else {
                enabled || has_any
            };
            // Adapter runtime is not wired in gateway-v2 yet: never claim `connected`.
            // An enabled, configured platform needs a gateway restart to connect.
            let state = if !configured {
                "not_configured"
            } else if enabled {
                "pending_restart"
            } else {
                "configured"
            };
            let primary_env = spec
                .env
                .iter()
                .find(|e| e.required)
                .or_else(|| spec.env.first())
                .map(|e| e.name)
                .unwrap_or("");

            json!({
                "id": spec.id,
                "name": spec.name,
                "description": spec.description,
                "docs_url": "",
                "enabled": enabled,
                "configured": configured,
                "state": state,
                "gateway_running": true,
                "adapter_available": false,
                "env_vars": env_vars,
                "envKey": primary_env,
            })
        })
        .collect()
}
