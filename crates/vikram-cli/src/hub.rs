//! The local hub from the CLI's side: long-lived surfaces host it, short-lived ones attach.
//!
//! Hosting never fails a surface: a hub that cannot start is one sentence on stderr and the
//! surface runs its own runtime exactly as before. `VIKRAM_HUB=0` (or `false`/`off`/`no`) turns
//! both hosting and attaching off, for a launch that must not publish a discovery file.

use vikram_link::local::{Client, Hosted, Hub};
use vikram_runtime::RuntimeHandle;

fn hub_value_disabled(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

pub fn hub_disabled() -> bool {
    hub_value_disabled(std::env::var("VIKRAM_HUB").ok().as_deref())
}

/// A started hub, held for the host surface's lifetime. Dropping it removes the discovery file,
/// which is the whole of its job here — hence the field is never read.
#[allow(dead_code)]
pub struct HubGuard {
    hub: Option<Hub>,
}

impl HubGuard {
    fn none() -> Self {
        Self { hub: None }
    }
}

/// Serve `handle` as this machine's hub, unless one is already live or `VIKRAM_HUB=0`.
pub fn host(handle: RuntimeHandle, tokio: tokio::runtime::Handle, surface: &str) -> HubGuard {
    if hub_disabled() {
        return HubGuard::none();
    }
    match Hub::start(handle, tokio, surface) {
        Ok(Hosted::Started(hub)) => {
            eprintln!("[vikram] hub: this runtime is live at {}", hub.url());
            HubGuard { hub: Some(hub) }
        }
        Ok(Hosted::AlreadyLive(file)) => {
            eprintln!(
                "[vikram] hub: {} is already serving this machine",
                file.surface
            );
            HubGuard::none()
        }
        Err(err) => {
            eprintln!("[vikram] hub: {err}; this surface runs its own runtime without one");
            HubGuard::none()
        }
    }
}

/// The live hub on this machine, if there is one and the hub is not turned off.
pub fn attach() -> Option<Client> {
    if hub_disabled() {
        return None;
    }
    Client::discover()
}

#[cfg(test)]
mod tests {
    use super::hub_value_disabled;

    #[test]
    fn only_the_spelled_off_values_disable_the_hub() {
        for value in ["0", "false", "off", "no", " OFF "] {
            assert!(hub_value_disabled(Some(value)), "`{value}` disables");
        }
        for value in [None, Some(""), Some("1"), Some("yes"), Some("tui")] {
            assert!(!hub_value_disabled(value), "{value:?} keeps the hub");
        }
    }
}
