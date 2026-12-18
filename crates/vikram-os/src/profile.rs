//! Named local profiles: `--profile <name>` selects an isolated `VIKRAM_HOME`.
//!
//! A profile only relocates the Vikram home (config, `.env`, skills, commands, plugins, MCP
//! config). The kernel state directory (`--data-dir`, default `<workspace>/.vikram`) is
//! unaffected; combine with `--data-dir` for full isolation.

use std::ffi::OsStr;
use std::path::PathBuf;

const MAX_PROFILE_NAME_LEN: usize = 32;

const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validates a profile name: 1–32 ASCII letters, digits, `-`, or `_`, starting with a letter or
/// digit, and not a reserved Windows device name.
pub fn validate_profile_name(raw: &str) -> Result<&str, String> {
    let invalid = || {
        format!(
            "invalid profile name `{raw}`: use 1-{MAX_PROFILE_NAME_LEN} ASCII letters, digits, \
             `-`, or `_`, starting with a letter or digit"
        )
    };
    if raw.is_empty() || raw.len() > MAX_PROFILE_NAME_LEN {
        return Err(invalid());
    }
    let mut chars = raw.chars();
    let Some(first) = chars.next() else {
        return Err(invalid());
    };
    if !first.is_ascii_alphanumeric() {
        return Err(invalid());
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(invalid());
    }
    if RESERVED_NAMES
        .iter()
        .any(|reserved| raw.eq_ignore_ascii_case(reserved))
    {
        return Err(invalid());
    }
    Ok(raw)
}

/// Resolves the isolated home for `--profile <name>` to `<HOME>/.vikram-<name>`.
///
/// Fails closed when the name is invalid, when an explicit `VIKRAM_HOME` is already set, or
/// when no user home directory can be determined.
pub fn resolve_profile_home(
    raw: &str,
    vikram_home_env: Option<&OsStr>,
    user_home_env: Option<&OsStr>,
) -> Result<PathBuf, String> {
    let name = validate_profile_name(raw)?;
    if let Some(existing) = vikram_home_env
        && !existing.is_empty()
    {
        return Err(format!(
            "--profile `{name}` cannot be combined with VIKRAM_HOME; unset VIKRAM_HOME or drop \
             --profile"
        ));
    }
    let user_home = user_home_env
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            format!("cannot determine HOME directory for --profile `{name}`; set HOME")
        })?;
    Ok(PathBuf::from(user_home).join(format!(".vikram-{name}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_names_are_validated_strictly() {
        for ok in ["work", "team-1", "dev_2", "A", "0", "a-b_c9"] {
            assert_eq!(validate_profile_name(ok).unwrap(), ok);
        }
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "-leading",
            "_leading",
            "a/b",
            "a\\b",
            "a b",
            "a:b",
            "café",
            "NUL",
            "com1",
            &"a".repeat(33),
        ] {
            let err = validate_profile_name(bad).unwrap_err();
            assert!(err.contains("invalid profile name"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn profile_home_resolves_below_user_home() {
        let home = resolve_profile_home("work", None, Some(OsStr::new("/Users/alice")))
            .expect("profile home");
        assert_eq!(home, PathBuf::from("/Users/alice/.vikram-work"));
    }

    #[test]
    fn profile_home_rejects_explicit_vikram_home() {
        let err = resolve_profile_home(
            "work",
            Some(OsStr::new("/tmp/custom")),
            Some(OsStr::new("/Users/alice")),
        )
        .unwrap_err();
        assert!(err.contains("--profile"), "{err}");
        assert!(err.contains("VIKRAM_HOME"), "{err}");
    }

    #[test]
    fn profile_home_requires_user_home() {
        let err = resolve_profile_home("work", None, None).unwrap_err();
        assert!(err.contains("HOME"), "{err}");
        let err =
            resolve_profile_home("work", Some(OsStr::new("")), Some(OsStr::new(""))).unwrap_err();
        assert!(err.contains("HOME"), "{err}");
    }

    #[test]
    fn profile_home_validates_name_before_env_conflict() {
        let err = resolve_profile_home(
            "../escape",
            Some(OsStr::new("/tmp/custom")),
            Some(OsStr::new("/Users/alice")),
        )
        .unwrap_err();
        assert!(err.contains("invalid profile name"), "{err}");
    }
}
