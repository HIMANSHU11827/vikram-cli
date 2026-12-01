//! Webhook hook names — the contract between the link API's `POST /triggers/<name>` edge and the
//! daemon's event store.
//!
//! A fired hook becomes the subject of a `webhook` daemon event, so the name has to survive being
//! a URL path segment, an event subject and an audit subject. Both sides validate against this one
//! rule: the edge for an early 400, the store boundary again before anything is written.

/// The longest hook name accepted. A name is one path segment, so it stays short and boring.
pub const HOOK_NAME_MAX: usize = 128;

/// Whether `name` can be a webhook hook: letters, digits and `-._~` only, at most
/// [`HOOK_NAME_MAX`] bytes. Anything else — spaces, slashes, colons, non-ASCII — is refused
/// rather than escaped, because a hook name is a name, not free text.
pub fn hook_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= HOOK_NAME_MAX
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_names_are_path_segments_not_paths() {
        assert!(hook_name_ok("deploy"));
        assert!(hook_name_ok("nightly-report_v2.final~1"));
        assert!(!hook_name_ok(""));
        assert!(!hook_name_ok("has space"));
        assert!(!hook_name_ok("a/b"));
        assert!(!hook_name_ok("a:b"));
        assert!(!hook_name_ok("ünïcode"));
        assert!(!hook_name_ok(&"x".repeat(HOOK_NAME_MAX + 1)));
    }
}
