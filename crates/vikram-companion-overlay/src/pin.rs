//! Where the sphere was last dropped, kept in the Vikram home.
//!
//! The file is `$VIKRAM_HOME/companion/pin.json`, and `~/.vikram/companion/pin.json` when
//! `VIKRAM_HOME` is not set — the same home [`vikram_runtime::config::vikram_home`] resolves for
//! every other crate, so the overlay writes nothing outside the operator's own state directory.
//!
//! # The format
//!
//! ```json
//! { "version": 1, "x": 1847.0, "y": 1007.0 }
//! ```
//!
//! `x`/`y` are the sphere's centre in logical compositor pixels, which is what the placement
//! arithmetic works in. The coordinates may be negative: an output to the left of the primary one
//! starts at a negative x.
//!
//! # Tolerance
//!
//! A pin is a convenience, never a precondition. A missing file, a file that is not JSON, a file
//! without numbers, and a file written by a newer version are all `None`: the overlay docks at
//! the bottom-right corner and carries on. Nothing here can fail the run.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::layout::Point;

/// The pin format this build writes.
pub const VERSION: u64 = 1;

/// The directory under the Vikram home.
pub const DIR: &str = "companion";

/// The directory the previous build wrote to. Read only by [`migrate`], so a pin an operator
/// already placed survives the rename; nothing writes here.
pub const LEGACY_DIR: &str = "jarvis";

/// The file inside that directory.
pub const FILE: &str = "pin.json";

/// The pin file's path: `$VIKRAM_HOME/companion/pin.json`.
pub fn path() -> PathBuf {
    vikram_runtime::config::vikram_home().join(DIR).join(FILE)
}

/// Move a pin left in [`LEGACY_DIR`] into [`DIR`], when [`DIR`] has none yet.
///
/// Called once at startup, before [`path`] is read. A pin already in [`DIR`] always wins, so this
/// never clobbers a newer position; a missing legacy file is not an error. The format is copied
/// byte for byte, because it has not changed.
pub fn migrate() -> io::Result<()> {
    migrate_in(&vikram_runtime::config::vikram_home())
}

/// The half of [`migrate`] that takes the home, so the move can be tested on a temp directory.
pub fn migrate_in(home: &Path) -> io::Result<()> {
    let current = home.join(DIR).join(FILE);
    if current.exists() {
        return Ok(());
    }
    let legacy = home.join(LEGACY_DIR).join(FILE);
    if !legacy.exists() {
        return Ok(());
    }
    if let Some(parent) = current.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&legacy, &current)
}

/// The pin at `path`, when there is a readable one.
///
/// `None` covers every way a pin can fail to be usable: no file, unreadable file, not JSON, no
/// finite `x`/`y`, or a `version` this build does not know. A pin without a `version` is read as
/// [`VERSION`], the only format that has ever existed.
pub fn load(path: &Path) -> Option<Point> {
    let text = fs::read_to_string(path).ok()?;
    parse(&text)
}

/// Read a pin out of the file's text. The pure half of [`load`], so the tolerance rules can be
/// tested without touching a disk.
pub fn parse(text: &str) -> Option<Point> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let version = match value.get("version") {
        None => VERSION,
        Some(version) => version.as_u64()?,
    };
    if version > VERSION {
        return None;
    }
    let x = value.get("x")?.as_f64()?;
    let y = value.get("y")?.as_f64()?;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some(Point::new(x, y))
}

/// Write `centre` to `path`, creating `$VIKRAM_HOME/companion` when it is not there yet.
pub fn save(path: &Path, centre: Point) -> io::Result<()> {
    if !centre.x.is_finite() || !centre.y.is_finite() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the sphere's centre is not a number",
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = serde_json::json!({ "version": VERSION, "x": centre.x, "y": centre.y });
    let text = serde_json::to_string_pretty(&body).map_err(io::Error::other)?;
    fs::write(path, format!("{text}\n"))
}

/// Delete the pin at `path`. A pin that was never there is not an error: `--reset-pin` and the
/// double click both mean "there is no pin" afterwards.
pub fn clear(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A unique, empty directory under the system temp dir, removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = format!(
                "vikram-overlay-pin-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).expect("a temp dir");
            Self(path)
        }

        fn file(&self) -> PathBuf {
            self.0.join(DIR).join(FILE)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_pin_path_is_in_the_vikram_home() {
        let path = path();
        assert!(
            path.ends_with(Path::new(DIR).join(FILE)),
            "got {}",
            path.display()
        );
        assert!(
            path.parent().is_some_and(|dir| dir.ends_with(DIR)),
            "the pin lives in the companion directory, got {}",
            path.display()
        );
    }

    #[test]
    fn a_pin_left_in_the_legacy_directory_is_moved_into_place() {
        let temp = TempDir::new();
        let legacy = temp.0.join(LEGACY_DIR).join(FILE);
        let centre = Point::new(1847.0, 1007.0);
        save(&legacy, centre).expect("the legacy pin is written");

        migrate_in(&temp.0).expect("the pin is moved");

        assert_eq!(load(&temp.file()), Some(centre));
        assert!(!legacy.exists(), "the legacy file is gone after the move");
    }

    #[test]
    fn a_saved_pin_reads_back_as_the_same_centre() {
        let temp = TempDir::new();
        let file = temp.file();
        let centre = Point::new(1847.0, 1007.0);
        save(&file, centre).expect("the pin is written");
        assert_eq!(load(&file), Some(centre));

        let fractional = Point::new(-120.5, 0.25);
        save(&file, fractional).expect("the pin is rewritten");
        assert_eq!(load(&file), Some(fractional));
    }

    #[test]
    fn a_missing_pin_is_simply_no_pin() {
        let temp = TempDir::new();
        assert_eq!(load(&temp.file()), None);
        assert!(
            clear(&temp.file()).is_ok(),
            "clearing a pin that was never there is not an error"
        );
    }

    #[test]
    fn clear_deletes_the_pin_and_a_second_clear_is_fine() {
        let temp = TempDir::new();
        let file = temp.file();
        save(&file, Point::new(10.0, 20.0)).unwrap();
        assert!(file.exists());
        clear(&file).expect("the pin is deleted");
        assert!(!file.exists());
        assert_eq!(load(&file), None);
        clear(&file).expect("clearing again is not an error");
    }

    #[test]
    fn a_newer_version_is_ignored_rather_than_misread() {
        let newer = r#"{"version": 2, "x": 10.0, "y": 20.0}"#;
        assert_eq!(parse(newer), None);
        let current = r#"{"version": 1, "x": 10.0, "y": 20.0}"#;
        assert_eq!(parse(current), Some(Point::new(10.0, 20.0)));
        let unversioned = r#"{"x": 10.0, "y": 20.0}"#;
        assert_eq!(
            parse(unversioned),
            Some(Point::new(10.0, 20.0)),
            "a file without a version is read as the only format there has been"
        );
        let older = r#"{"version": 0, "x": 3.0, "y": 4.0}"#;
        assert_eq!(parse(older), Some(Point::new(3.0, 4.0)));
    }

    #[test]
    fn a_corrupt_pin_is_ignored() {
        for text in [
            "",
            "not json at all",
            "{\"version\": 1, \"x\": \"left\", \"y\": 20.0}",
            "{\"version\": 1, \"x\": 10.0}",
            "{\"version\": \"one\", \"x\": 10.0, \"y\": 20.0}",
            "[1, 2, 3]",
        ] {
            assert_eq!(parse(text), None, "{text:?} should not be a pin");
        }
        let temp = TempDir::new();
        let file = temp.file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "{ truncated").unwrap();
        assert_eq!(load(&file), None);
    }

    #[test]
    fn a_pin_written_by_this_build_names_its_version() {
        let temp = TempDir::new();
        let file = temp.file();
        save(&file, Point::new(5.0, 6.0)).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"version\": 1"), "got {text}");
        assert!(text.ends_with('\n'), "the file ends with a newline");
    }

    #[test]
    fn a_centre_that_is_not_a_number_is_refused_rather_than_written() {
        let temp = TempDir::new();
        let file = temp.file();
        assert!(save(&file, Point::new(f64::NAN, 0.0)).is_err());
        assert!(!file.exists());
    }
}
