//! How the sphere is placed: it follows the pointer, or it sits in a corner.

use std::fmt;
use std::str::FromStr;

/// Where the sphere lives on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Floats beside the pointer.
    Cursor,
    /// Pinned to one corner of the output.
    Docked,
}

impl Mode {
    /// The mode used when `--mode` is not given.
    pub const DEFAULT: Mode = Mode::Cursor;

    /// Every name `--mode` accepts, in the order the usage text lists them.
    pub const NAMES: [&'static str; 2] = ["cursor", "docked"];

    /// The command-line spelling of this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Cursor => "cursor",
            Mode::Docked => "docked",
        }
    }

    /// Parse one of [`Mode::NAMES`], ignoring surrounding whitespace and case.
    pub fn parse(text: &str) -> Option<Mode> {
        let text = text.trim();
        Mode::NAMES
            .iter()
            .zip([Mode::Cursor, Mode::Docked])
            .find(|(name, _)| name.eq_ignore_ascii_case(text))
            .map(|(_, mode)| mode)
    }
}

impl Default for Mode {
    fn default() -> Self {
        Mode::DEFAULT
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The text is not one of the two modes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownMode(pub String);

impl fmt::Display for UnknownMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown mode {:?}; expected one of {}",
            self.0,
            Mode::NAMES.join(", ")
        )
    }
}

impl std::error::Error for UnknownMode {}

impl FromStr for Mode {
    type Err = UnknownMode;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Mode::parse(text).ok_or_else(|| UnknownMode(text.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_mode_is_cursor() {
        assert_eq!(Mode::default(), Mode::Cursor);
    }

    #[test]
    fn both_modes_round_trip_through_their_names() {
        for mode in [Mode::Cursor, Mode::Docked] {
            assert_eq!(Mode::parse(mode.as_str()), Some(mode));
        }
    }

    #[test]
    fn an_unknown_mode_names_both_valid_ones() {
        let error = "float".parse::<Mode>().unwrap_err();
        assert_eq!(
            error.to_string(),
            "unknown mode \"float\"; expected one of cursor, docked"
        );
    }

    #[test]
    fn the_mode_name_ignores_case_and_padding() {
        assert_eq!(Mode::parse("  Docked\n"), Some(Mode::Docked));
    }
}
