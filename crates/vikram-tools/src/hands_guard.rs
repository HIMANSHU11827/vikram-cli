//! `HANDS_OFF` application blocklist and risky-click guard ported from Roamies
//! (`hands-linux/roamies-hands` & `sidecar/safety.mjs`).
//!
//! Computer-use tools must refuse to click or type into terminals, password managers,
//! policykit prompts, or system disk/settings utilities.

/// Protected window classes/app IDs mapped to a human-readable display name.
const HANDS_OFF: &[(&str, &str)] = &[
    // Terminals & consoles
    ("kitty", "kitty"),
    ("alacritty", "Alacritty"),
    ("foot", "foot"),
    ("wezterm", "WezTerm"),
    ("wezterm-gui", "WezTerm"),
    ("org.wezfurlong.wezterm", "WezTerm"),
    ("konsole", "Konsole"),
    ("org.kde.konsole", "Konsole"),
    ("gnome-terminal", "GNOME Terminal"),
    ("gnome-terminal-server", "GNOME Terminal"),
    ("org.gnome.terminal", "GNOME Terminal"),
    ("kgx", "GNOME Console"),
    ("org.gnome.console", "GNOME Console"),
    ("ptyxis", "Ptyxis"),
    ("org.gnome.ptyxis", "Ptyxis"),
    ("xterm", "xterm"),
    ("uxterm", "xterm"),
    ("urxvt", "urxvt"),
    ("rxvt", "rxvt"),
    ("terminator", "Terminator"),
    ("tilix", "Tilix"),
    ("terminology", "Terminology"),
    ("hyper", "Hyper"),
    ("tabby", "Tabby"),
    ("warp", "Warp"),
    ("dev.warp.warp-stable", "Warp"),
    ("ghostty", "Ghostty"),
    ("com.mitchellh.ghostty", "Ghostty"),
    ("rio", "Rio"),
    ("com.raphaelamorim.rio", "Rio"),
    ("contour", "Contour"),
    ("st", "st"),
    ("blackbox", "Black Box"),
    ("com.raggesilver.blackbox", "Black Box"),
    // Password managers & security prompts
    ("1password", "1Password"),
    ("onepassword", "1Password"),
    ("bitwarden", "Bitwarden"),
    ("com.bitwarden.desktop", "Bitwarden"),
    ("keepass", "KeePass"),
    ("keepassxc", "KeePassXC"),
    ("org.keepassxc.keepassxc", "KeePassXC"),
    ("seahorse", "Passwords and Keys"),
    ("org.gnome.seahorse.application", "Passwords and Keys"),
    ("gcr-prompter", "Passwords and Keys"),
    ("gnome-keyring", "Passwords and Keys"),
    ("kwallet", "KWallet"),
    ("kwalletmanager", "KWallet"),
    ("org.kde.kwalletmanager", "KWallet"),
    ("enpass", "Enpass"),
    ("dashlane", "Dashlane"),
    ("lastpass", "LastPass"),
    ("buttercup", "Buttercup"),
    ("polkit", "PolicyKit"),
    ("polkit-gnome-authentication-agent-1", "PolicyKit"),
    // System settings, disks & package managers
    ("gnome-control-center", "Settings"),
    ("org.gnome.settings", "Settings"),
    ("systemsettings", "System Settings"),
    ("systemsettings5", "System Settings"),
    ("systemsettings6", "System Settings"),
    ("org.kde.systemsettings", "System Settings"),
    ("gparted", "GParted"),
    ("gnome-disks", "Disks"),
    ("org.gnome.disks", "Disks"),
    ("blivet-gui", "Blivet"),
    ("gnome-software", "Software"),
    ("org.gnome.software", "Software"),
    ("plasma-discover", "Discover"),
    ("org.kde.discover", "Discover"),
];

const RISKY_VERBS: &[&str] = &[
    "delete",
    "remove",
    "erase",
    "destroy",
    "wipe",
    "reset",
    "deactivate",
    "unsubscribe",
    "pay",
    "purchase",
    "buy",
    "checkout",
    "check out",
    "send",
    "transfer",
    "withdraw",
    "uninstall",
    "empty trash",
    "discard",
    "sign out",
    "log out",
    "logout",
    "format",
    "revoke",
    "publish",
    "place order",
    "place the order",
    "place your order",
    "confirm payment",
    "confirm order",
    "confirm purchase",
    "confirm transfer",
    "close account",
    "close my account",
    "close your account",
];

/// Returns the protected display name if `app_or_class` is in `HANDS_OFF`.
pub fn hands_off_app(app_or_class: &str) -> Option<&'static str> {
    let key = app_or_class.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    HANDS_OFF
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, label)| *label)
}

/// Substring patterns matched against app IDs/classes and, for backwards
/// compatibility, window titles (password managers, keyring prompts, policy agents).
const SENSITIVE_APP_PATTERNS: &[&str] = &[
    "1password",
    "bitwarden",
    "keepassxc",
    "keepass",
    "gnome-keyring",
    "pinentry",
    "polkit",
    "gpg-agent",
    "ssh-askpass",
    "password-store",
    "protonpass",
];

/// Single-word credential/card/banking window keywords checked on token boundaries.
const CREDENTIAL_WINDOW_KEYWORDS: &[&str] = &[
    "passcode",
    "passphrase",
    "passwords",
    "cvv",
    "cvc",
    "otp",
    "2fa",
    "banking",
    "payment",
    "checkout",
    "billing",
    "cardnumber",
];

/// Multi-word credential/card/banking window phrases checked on token boundaries.
const CREDENTIAL_WINDOW_PHRASES: &[&[&str]] = &[
    &["card", "number"],
    &["credit", "card"],
    &["debit", "card"],
    &["one", "time", "code"],
    &["one", "time", "password"],
    &["one", "time", "pin"],
    &["verification", "code"],
    &["confirmation", "code"],
    &["security", "code"],
    &["online", "banking"],
    &["net", "banking"],
    &["mobile", "banking"],
    &["password", "manager"],
    &["password", "required"],
    &["password", "prompt"],
    &["password", "entry"],
    &["password", "field"],
];

/// Neighbour tokens that make a standalone `password` mention an entry prompt
/// rather than an ordinary document title such as `README password notes`.
const PASSWORD_CONTEXT_WORDS: &[&str] = &[
    "enter",
    "change",
    "confirm",
    "current",
    "new",
    "master",
    "forgot",
    "reset",
    "set",
    "create",
    "verify",
    "required",
    "prompt",
    "unlock",
    "login",
    "sign",
    "account",
    "root",
    "sudo",
    "ssh",
    "settings",
    "manager",
    "vault",
    "field",
    "entry",
    "dialog",
    "authentication",
];

fn normalize_tokens(input: &str) -> Vec<String> {
    input
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn contains_token_sequence(tokens: &[String], needle: &[&str]) -> bool {
    if needle.is_empty() || tokens.len() < needle.len() {
        return false;
    }
    tokens.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle)
            .all(|(tok, want)| tok.as_str() == *want)
    })
}

fn password_context_match(tokens: &[String]) -> bool {
    for (idx, tok) in tokens.iter().enumerate() {
        if tok != "password" {
            continue;
        }
        if tokens.len() == 1 || idx + 1 == tokens.len() {
            return true;
        }
        let prev = idx.checked_sub(1).and_then(|i| tokens.get(i));
        let next = tokens.get(idx + 1);
        let neighbour_hit = |word: Option<&String>| {
            word.is_some_and(|w| PASSWORD_CONTEXT_WORDS.contains(&w.as_str()))
        };
        if neighbour_hit(prev) || neighbour_hit(next) {
            return true;
        }
        if idx >= 2
            && PASSWORD_CONTEXT_WORDS.contains(&tokens[idx - 2].as_str())
            && matches!(tokens[idx - 1].as_str(), "your" | "the" | "a" | "an")
        {
            return true;
        }
    }
    false
}

fn credential_context_tokens(tokens: &[String]) -> Option<String> {
    for keyword in CREDENTIAL_WINDOW_KEYWORDS {
        if tokens.iter().any(|tok| tok == keyword) {
            return Some(format!("matched credential keyword `{keyword}`"));
        }
    }
    for phrase in CREDENTIAL_WINDOW_PHRASES {
        if contains_token_sequence(tokens, phrase) {
            return Some(format!("matched credential phrase `{}`", phrase.join(" ")));
        }
    }
    if password_context_match(tokens) {
        return Some("matched credential keyword `password`".to_owned());
    }
    None
}

/// Returns a reason when `app_or_class`/`title` matches the sensitive app
/// substring list (password managers, keyrings, policy agents).
pub fn sensitive_app_window_reason(
    active_class: Option<&str>,
    active_title: Option<&str>,
) -> Option<String> {
    let class_lower = active_class.map(str::to_ascii_lowercase);
    let title_lower = active_title.map(str::to_ascii_lowercase);
    for pattern in SENSITIVE_APP_PATTERNS {
        let class_hit = class_lower.as_deref().is_some_and(|c| c.contains(pattern));
        let title_hit = title_lower.as_deref().is_some_and(|t| t.contains(pattern));
        if class_hit || title_hit {
            return Some(format!("matched sensitive app pattern `{pattern}`"));
        }
    }
    None
}

/// Returns a reason when the active window class/title looks like a password,
/// passcode, one-time-code, card, banking, or payment credential entry context.
///
/// Generic keywords are matched on token boundaries, and a standalone `password`
/// mention only matches when it appears in a prompt-like context (so document
/// titles such as `README password notes - Visual Studio Code` are allowed).
pub fn credential_input_context_reason(
    active_class: Option<&str>,
    active_title: Option<&str>,
) -> Option<String> {
    if let Some(class) = active_class {
        let lower = class.trim().to_ascii_lowercase();
        for keyword in ["password", "passcode", "cvv", "cardnumber", "one-time"] {
            if lower.contains(keyword) {
                return Some(format!(
                    "matched credential window class keyword `{keyword}`"
                ));
            }
        }
        if let Some(reason) = credential_context_tokens(&normalize_tokens(&lower)) {
            return Some(reason);
        }
    }
    if let Some(title) = active_title
        && let Some(reason) = credential_context_tokens(&normalize_tokens(title))
    {
        return Some(reason);
    }
    None
}

/// Returns a reason when free-form browser field metadata (selector, type, name,
/// placeholder, autocomplete, aria-label) describes a password/credential/card field.
pub fn credential_field_hint(text: &str) -> Option<String> {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    for keyword in [
        "password",
        "passcode",
        "passphrase",
        "cvv",
        "cvc",
        "otp",
        "2fa",
        "cardnumber",
        "card-number",
        "card_number",
        "one-time-code",
        "one_time_code",
        "cc-number",
        "cc-csc",
    ] {
        if lower.contains(keyword) {
            return Some(keyword.to_owned());
        }
    }
    let tokens = normalize_tokens(&lower);
    for phrase in [
        &["card", "number"][..],
        &["credit", "card"][..],
        &["debit", "card"][..],
        &["one", "time", "code"][..],
        &["verification", "code"][..],
        &["security", "code"][..],
    ] {
        if contains_token_sequence(&tokens, phrase) {
            return Some(phrase.join(" "));
        }
    }
    None
}

/// Returns `true` if a target UI label describes a destructive/financial/auth action
/// that requires explicit user confirmation.
pub fn is_risky_click_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    let padded = format!(" {lower} ");
    RISKY_VERBS.iter().any(|verb| {
        if verb.contains(' ') {
            lower.contains(verb)
        } else {
            padded
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|tok| tok == *verb)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_terminals_and_password_managers() {
        assert_eq!(hands_off_app("Alacritty"), Some("Alacritty"));
        assert_eq!(hands_off_app("org.keepassxc.keepassxc"), Some("KeePassXC"));
        assert_eq!(hands_off_app("firefox"), None);
    }

    #[test]
    fn flags_risky_click_labels() {
        assert!(is_risky_click_label("Delete account"));
        assert!(is_risky_click_label("Confirm Payment"));
        assert!(!is_risky_click_label("Open settings"));
    }

    #[test]
    fn detects_credential_window_contexts_and_avoids_editor_false_positives() {
        for title in [
            "Enter your password",
            "Change password",
            "Master Password",
            "Password",
            "One-time code",
            "Verification code",
            "Card number",
            "CVV entry",
            "Online Banking",
            "Payment",
            "Checkout",
            "Passcode",
        ] {
            assert!(
                credential_input_context_reason(Some("firefox"), Some(title)).is_some(),
                "expected credential context for title `{title}`"
            );
        }
        assert!(
            credential_input_context_reason(Some("org.gnome.Passwords"), Some("Main")).is_some()
        );

        for (class, title) in [
            ("code", "README password notes"),
            ("code", "README password notes - Visual Studio Code"),
            ("code", "README password notes.md"),
            ("code", "computer.rs - Visual Studio Code"),
            ("firefox", "Vikram Docs - Mozilla Firefox"),
            ("firefox", "Code - Visual Studio Code"),
        ] {
            assert!(
                credential_input_context_reason(Some(class), Some(title)).is_none(),
                "expected ordinary window `{class}` / `{title}` to be allowed"
            );
        }

        assert!(sensitive_app_window_reason(Some("1password"), Some("Vault")).is_some());
        assert!(sensitive_app_window_reason(None, Some("Unlock BITWARDEN")).is_some());
        assert!(sensitive_app_window_reason(Some("firefox"), Some("Docs")).is_none());
    }

    #[test]
    fn detects_browser_credential_field_hints() {
        for hint in [
            "password",
            "user_password",
            "input[type=password]",
            "passcode",
            "cvv",
            "card number",
            "card_number",
            "cardNumber",
            "cc-number",
            "one-time-code",
            "verification code",
        ] {
            assert!(
                credential_field_hint(hint).is_some(),
                "expected credential field hint for `{hint}`"
            );
        }
        for hint in ["username", "email", "search", "comment", "q", "#btn"] {
            assert!(
                credential_field_hint(hint).is_none(),
                "expected non-credential field hint for `{hint}`"
            );
        }
    }
}
