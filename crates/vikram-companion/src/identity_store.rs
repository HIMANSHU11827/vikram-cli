//! On-disk companion identity: `<vikram_home>/companion/identity.json`.
//!
//! Loaded once at coordinator build to render the persona block into the
//! stable prefix; written atomically (tmp + fsync + rename) with owner-only
//! permissions so a user's edits can never leave a half-written file.

use crate::personality::Persona;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub fn identity_path(home: &Path) -> PathBuf {
    home.join("companion").join("identity.json")
}

/// Read the saved persona, or `None` when no identity file exists yet (or it
/// cannot be parsed — a broken file falls back to the default persona rather
/// than breaking coordinator startup).
pub fn load_identity(home: &Path) -> Option<Persona> {
    let raw = fs::read_to_string(identity_path(home)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Write the persona atomically: same-directory temp file, 0600 on unix,
/// fsync, then rename over the target.
pub fn save_identity(home: &Path, persona: &Persona) -> io::Result<()> {
    let path = identity_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(persona)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        use std::io::Write;
        let mut file = opts.open(&tmp)?;
        file.write_all(&json)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::default_persona;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vikram-identity-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_identity_returns_none() {
        let home = temp_home("missing");
        assert!(load_identity(&home).is_none());
    }

    #[test]
    fn save_then_load_round_trips_persona() {
        let home = temp_home("roundtrip");
        let mut p = default_persona();
        p.name = "Momo".into();
        p.appearance.skin = "cat".into();
        p.greeting = "Meow, I'm Momo.".into();
        save_identity(&home, &p).unwrap();
        let loaded = load_identity(&home).expect("identity loads");
        assert_eq!(loaded.name, "Momo");
        assert_eq!(loaded.appearance.skin, "cat");
        assert_eq!(loaded.hello(), "Meow, I'm Momo.");
        let raw = fs::read_to_string(home.join("companion/identity.json")).unwrap();
        assert!(raw.contains("\"Momo\""));
    }

    #[test]
    fn corrupt_identity_falls_back_to_none() {
        let home = temp_home("corrupt");
        fs::create_dir_all(home.join("companion")).unwrap();
        fs::write(identity_path(&home), "{not json").unwrap();
        assert!(load_identity(&home).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn saved_identity_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("perms");
        save_identity(&home, &default_persona()).unwrap();
        let mode = fs::metadata(identity_path(&home))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}
