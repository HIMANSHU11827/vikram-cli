//! "Talk to Vikram" resolves to the recorded presence session (docs/always-on.md §4.1).
//!
//! Interactive surfaces — `vikram chat --interactive`, inbound gateway DMs — ask [`Presence`]
//! for the one designated conversation per identity scope. `None` from [`Presence::open`] or
//! [`Presence::session`] means "behave exactly as before": presence routing degrades, it never
//! fails a turn. CLI one-shots never consult it at all.

use std::path::PathBuf;

use vikram_contracts::SessionId;
use vikram_runtime::config::database_path;
use vikram_runtime::types::now_ms;
use vikram_store::{ActiveIdentity, Store};

/// The presence session for the active identity, resolved through the store's durable
/// `presence_sessions` binding. `cwd` and `model` only matter on the creating call; a recorded
/// session is returned exactly as stored.
pub struct Presence {
    store: Store,
    identity: ActiveIdentity,
    cwd: PathBuf,
    model: Option<String>,
}

/// Which session a surface opens, in precedence order. [`SessionChoice::Usual`] hands the
/// choice back to the surface's own rule — most-recent-or-fresh for the CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionChoice {
    /// An explicit `--session` id: it wins outright, and a missing one is an error, not a
    /// fallback to some other conversation.
    Explicit(SessionId),
    /// The resolved presence session; a surface that cannot open it falls back to `Usual`.
    Presence(SessionId),
    Usual,
}

/// Explicit id first, then the presence session, then the surface's own rule. `presence` is
/// `None` for one-shots and whenever `presence.enabled` is false — which is what keeps
/// one-shots one-shots (docs/always-on.md §4.1).
pub fn choose(explicit: Option<SessionId>, presence: Option<SessionId>) -> SessionChoice {
    if let Some(id) = explicit {
        SessionChoice::Explicit(id)
    } else if let Some(id) = presence {
        SessionChoice::Presence(id)
    } else {
        SessionChoice::Usual
    }
}

impl Presence {
    /// Open the runtime's own store and read the identity the binding is keyed by. `None` when
    /// the store cannot be opened — the surface then behaves as if presence were disabled.
    pub fn open(cwd: PathBuf, model: Option<String>) -> Option<Self> {
        let store = Store::open(&database_path()).ok()?;
        Some(Self::with_store(store, cwd, model))
    }

    /// A resolver over an already-open store. The identity is read once, here, so a later
    /// identity switch cannot move an in-flight surface's conversation mid-run.
    pub fn with_store(store: Store, cwd: PathBuf, model: Option<String>) -> Self {
        let identity = store.get_active_identity().unwrap_or_default();
        Self {
            store,
            identity,
            cwd,
            model,
        }
    }

    /// The recorded presence `SessionId`, created and bound on first use. `None` on any store
    /// failure: the caller falls back to its usual session rule rather than failing the turn.
    pub fn session(&self) -> Option<SessionId> {
        self.store
            .presence_session(&self.identity, &self.cwd, self.model.as_deref(), now_ms())
            .ok()
            .map(|row| row.id)
    }

    /// Like [`Presence::session`], but `None` unless the resolved row is still in the store.
    /// Surfaces that hand the id to a path where a named session is *explicit* — a missing one
    /// is an error there, not a fallback — resolve through this so a binding that outlived its
    /// row degrades to the usual rule instead of failing the turn.
    pub fn stored_session(&self) -> Option<SessionId> {
        let id = self.session()?;
        self.store.get_session(&id).ok().flatten().map(|_| id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence(store: Store) -> Presence {
        Presence::with_store(store, PathBuf::from("/work"), Some("test-model".to_owned()))
    }

    #[test]
    fn an_explicit_id_wins_over_presence_and_presence_wins_over_usual() {
        let explicit = SessionId::new("ses-explicit");
        let bound = SessionId::new("ses-presence");
        assert_eq!(
            choose(Some(explicit.clone()), Some(bound.clone())),
            SessionChoice::Explicit(explicit),
            "an operator-named session is never second-guessed"
        );
        assert_eq!(
            choose(None, Some(bound.clone())),
            SessionChoice::Presence(bound)
        );
        assert_eq!(choose(None, None), SessionChoice::Usual);
        assert_eq!(
            choose(Some(SessionId::new("ses-x")), None),
            SessionChoice::Explicit(SessionId::new("ses-x"))
        );
    }

    #[test]
    fn the_presence_session_is_created_once_and_stays_bound() {
        let store = Store::open_in_memory().unwrap();
        let presence = presence(store);
        let first = presence.session().expect("the first resolution creates it");
        let second = presence
            .session()
            .expect("the second resolves the same row");
        assert_eq!(
            first, second,
            "one presence conversation per identity scope"
        );
        assert!(
            presence.store.is_presence_session(&first).unwrap(),
            "the binding is what marks it, not the title"
        );
    }

    #[test]
    fn an_unopenable_store_means_no_presence_not_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        // VIKRAM_HOME pointing at a regular file: `database_path`'s parent cannot be created,
        // so `Store::open` fails and `Presence::open` degrades to `None`.
        let home = tmp.path().join("home");
        std::fs::write(&home, "not a directory").unwrap();
        let _guard = vikram_runtime::config::lock_security_env();
        // SAFETY: the guard serialises this test against every other test that moves VIKRAM_HOME.
        unsafe { std::env::set_var("VIKRAM_HOME", &home) };
        assert!(Presence::open(PathBuf::from("."), None).is_none());
        unsafe { std::env::remove_var("VIKRAM_HOME") };
    }
}
