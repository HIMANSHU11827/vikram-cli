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
}
