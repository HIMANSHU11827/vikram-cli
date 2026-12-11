//! "Talk to Vikram" resolves to the presence session (docs/always-on.md §4.1): the one
//! designated conversation per (user, profile) scope that every surface continues across
//! restarts. Explicit session picks — `/sessions`, a bot chat, a new tab — always win; this
//! module only answers "which session does a launch with no pick land on", and every failure
//! is `None`, which the caller reads as "keep the ordinary fresh-session behaviour".
//!
//! SEAM: the `presence` config key (default ON, `config.presence.enabled`) has landed on
//! `Config` in `vikram-runtime`. [`enabled`] reads it; `VIKRAM_PRESENCE=0` (or `false`/`off`/
//! `no`) remains an additional kill-switch for a launch where editing the config is not an
//! option. Everything else here — resolution, fallback, once-per-launch routing — is stable.

use std::path::Path;

use vikram_contracts::SessionId;
use vikram_runtime::Config;
use vikram_runtime::config::database_path;
use vikram_runtime::types::now_ms;
use vikram_store::{ActiveIdentity, Store};

/// The env-var gate [`enabled`] reads today, split out so the rule is testable without
/// mutating the process environment (tests run in parallel and env is shared).
fn enabled_value(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        None => true,
    }
}

/// Whether presence routing is on: `config.presence.enabled` (default true) with
/// `VIKRAM_PRESENCE` kept as an env-level off switch. See the module docs for the seam.
pub fn enabled(config: &Config) -> bool {
    config.presence.enabled && enabled_value(std::env::var("VIKRAM_PRESENCE").ok().as_deref())
}

/// Resolve `identity`'s presence session through `store`, or `None` on any failure. The store
/// creates and binds the session lazily on first use, so a `Some` here is durable across
/// restarts — the whole point of §4.1.
pub fn session_for(
    store: &Store,
    identity: &ActiveIdentity,
    cwd: &Path,
    model: Option<&str>,
    now: u64,
) -> Option<SessionId> {
    let row = store.presence_session(identity, cwd, model, now).ok()?;
    // A presence conversation the operator closed stays closed. Routing a launch back to it
    // would reopen it, which is exactly what closing a tab must prevent; the binding is kept,
    // so this is "not now", not "forget the conversation".
    (row.status == "active").then_some(row.id)
}

/// The presence session this TUI launch should continue, or `None` for "no routing".
///
/// `None` covers every fallback the spec allows — presence disabled, no database yet, a store
/// that will not open, a resolution error — so the caller keeps its ordinary behaviour and the
/// TUI never crashes on this path. The database file is checked before opening because
/// `Store::open` creates what it opens: a launch with no store has no presence conversation
/// to continue.
pub fn for_launch() -> Option<SessionId> {
    // `App::new` runs in every unit test in this crate; resolving here would open — and
    // lazily create a session in — whatever `VIKRAM_HOME` points at, including the
    // operator's real store. `session_for` is tested directly against an in-memory store.
    if cfg!(test) {
        return None;
    }
    let config = Config::load().unwrap_or_default();
    if !enabled(&config) {
        return None;
    }
    let path = database_path();
    if !path.is_file() {
        return None;
    }
    let store = Store::open(&path).ok()?;
    let identity = store.get_active_identity().unwrap_or_default();
    // Same inputs the CLI's interactive surface stamps a presence session with: the
    // configured workspace and model. `cwd`/`model` only matter on the creating call.
    let model = config.model.trim();
    session_for(
        &store,
        &identity,
        &config.workspace_root(),
        (!model.is_empty()).then_some(model),
        now_ms(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_is_on_unless_the_env_disables_it() {
        for off in ["0", "false", "OFF", "no", " off "] {
            assert!(!enabled_value(Some(off)), "{off} disables presence");
        }
        for on in ["1", "true", "yes", "", "anything"] {
            assert!(enabled_value(Some(on)), "{on} leaves presence on");
        }
        assert!(enabled_value(None));
    }

    #[test]
    fn the_config_key_gates_presence() {
        // `VIKRAM_PRESENCE` is unset under `cargo test`, so `enabled` answers with the config.
        let mut config = Config::default();
        assert!(config.presence.enabled && enabled(&config));
        config.presence.enabled = false;
        assert!(
            !enabled(&config),
            "presence.enabled = false restores per-surface sessions"
        );
    }

    #[test]
    fn session_for_binds_one_session_per_identity_scope() {
        let store = Store::open_in_memory().unwrap();
        let identity = ActiveIdentity::default();
        let cwd = Path::new("/tmp/vikram-presence-test");

        let first = session_for(&store, &identity, cwd, None, 1_000);
        let second = session_for(&store, &identity, cwd, None, 2_000);

        let first = first.expect("presence session resolves");
        assert_eq!(Some(first.clone()), second);
        assert!(store.is_presence_session(&first).unwrap());
        // The recorded row carries the fixed title and manual provenance, so auto-titling
        // can never rename the conversation the operator knows as Vikram.
        let row = store.get_session(&first).unwrap().unwrap();
        assert_eq!(row.title, vikram_store::PRESENCE_SESSION_TITLE);
        assert_eq!(row.title_source, vikram_store::TITLE_MANUAL);
    }

    #[test]
    fn a_closed_presence_session_is_not_routed_to_again() {
        let store = Store::open_in_memory().unwrap();
        let identity = ActiveIdentity::default();
        let cwd = Path::new("/tmp/vikram-presence-test");
        let id = session_for(&store, &identity, cwd, None, 1_000).expect("presence resolves");

        store
            .set_session_status(&id, "closed", 2_000)
            .expect("the operator closed the tab");

        assert_eq!(
            session_for(&store, &identity, cwd, None, 3_000),
            None,
            "a launch must not route back to a session the operator closed"
        );
        assert!(
            store.is_presence_session(&id).unwrap(),
            "the binding is kept: the conversation is set aside, not forgotten"
        );
        assert_eq!(
            store.presence_session_id(&identity).unwrap(),
            Some(id),
            "no fresh presence row is minted just because the last one is closed"
        );
    }

    #[test]
    fn for_launch_never_touches_a_real_store_from_a_test() {
        // `App::new` runs in every unit test; the guard keeps `cargo test` from opening —
        // and lazily writing a session into — the operator's real `vikram.db`.
        assert_eq!(for_launch(), None);
    }
}
