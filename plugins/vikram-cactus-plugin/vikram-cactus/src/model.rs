use std::path::{Path, PathBuf};

/// Overrides the directory weight files are searched in.
pub const DEFAULT_DIR_ENV: &str = "CACTUS_MODELS_DIR";

/// One of the three Cactus models VIKRAM can drive. All three load into the same engine binary;
/// they differ only in weights and in what they are asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModelKind {
    /// Speech to text. 16.9 MB, CPU only.
    Whistle,
    /// Screenshot to structured JSON: objects, boxes, text regions, relations.
    Mirage,
    /// Tool calling, structured extraction and embeddings. Laddered, 25M to 121M.
    Needle3,
}

impl ModelKind {
    pub const ALL: [Self; 3] = [Self::Whistle, Self::Mirage, Self::Needle3];

    /// The name the engine's own downloader uses.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Whistle => "whistle",
            Self::Mirage => "mirage",
            Self::Needle3 => "needle3",
        }
    }

    /// Points straight at this model's weight file, bypassing the directory search.
    pub fn weights_env(self) -> &'static str {
        match self {
            Self::Whistle => "CACTUS_WHISTLE_WEIGHTS",
            Self::Mirage => "CACTUS_MIRAGE_WEIGHTS",
            Self::Needle3 => "CACTUS_NEEDLE_WEIGHTS",
        }
    }

    /// The file name Cactus's downloader writes.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Whistle => "whistle.cact",
            Self::Mirage => "mirage.cact",
            Self::Needle3 => "needle3.cact",
        }
    }

    /// A file smaller than this is a truncated download, not a model. The floors sit well under
    /// the smallest published size for each model (16.9 MB, 21.6 MB, 29 MB for Needle's 4-layer
    /// rung) so a real file never trips them, while an interrupted download always does.
    pub fn min_plausible_bytes(self) -> u64 {
        match self {
            Self::Whistle => 10 * 1024 * 1024,
            Self::Mirage => 12 * 1024 * 1024,
            Self::Needle3 => 15 * 1024 * 1024,
        }
    }
}

/// A resolved model, or the reason there is none. Modelled on the voice crate's stage status:
/// callers branch on it, and the reason is always shown to a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability<T> {
    Ready(T),
    Missing(String),
}

impl<T> Availability<T> {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            Self::Missing(_) => None,
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Ready(_) => None,
            Self::Missing(reason) => Some(reason),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFile {
    pub kind: ModelKind,
    pub path: PathBuf,
}

/// Where weights live when nothing overrides it: `~/.cache/cactus/models`, matching the engine's
/// own cache layout.
pub fn models_root(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|home| home.join(".cache").join("cactus").join("models"))
}

/// The variable that overrides one model's weights location.
pub fn weights_env(kind: ModelKind) -> &'static str {
    kind.weights_env()
}

/// Resolve one model: an explicit override file wins, then the same file name in each directory
/// in order. A candidate that exists but is implausibly small is reported as truncated rather
/// than accepted — a half-downloaded weight file that loads is worse than a missing one.
pub fn resolve_model(
    kind: ModelKind,
    dirs: &[PathBuf],
    override_file: Option<&Path>,
) -> Availability<ModelFile> {
    if let Some(path) = override_file {
        return match check_file(kind, path) {
            Ok(()) => Availability::Ready(ModelFile {
                kind,
                path: path.to_path_buf(),
            }),
            Err(reason) => Availability::Missing(format!("{}: {reason}", kind.weights_env())),
        };
    }

    let mut truncated = None;
    for dir in dirs {
        let candidate = dir.join(kind.file_name());
        match check_file(kind, &candidate) {
            Ok(()) => {
                return Availability::Ready(ModelFile {
                    kind,
                    path: candidate,
                });
            }
            Err(reason) if candidate.exists() => {
                truncated.get_or_insert(format!("{}: {reason}", candidate.display()));
            }
            Err(_) => {}
        }
    }

    if let Some(reason) = truncated {
        return Availability::Missing(reason);
    }

    let searched = dirs
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let where_ = if searched.is_empty() {
        "no model directory configured".to_string()
    } else {
        format!("searched {searched}")
    };
    Availability::Missing(format!(
        "{} is not downloaded ({where_}); run `cactus download {}` or \
         `vikram voice model pull {}`, or set {}",
        kind.file_name(),
        kind.slug(),
        kind.slug(),
        kind.weights_env()
    ))
}

fn check_file(kind: ModelKind, path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|_| "not found".to_string())?;
    if !meta.is_file() {
        return Err("not a file".to_string());
    }
    let floor = kind.min_plausible_bytes();
    if meta.len() < floor {
        return Err(format!(
            "truncated: {} bytes, expected at least {floor}",
            meta.len()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_of(dir: &Path, kind: ModelKind, bytes: u64) -> PathBuf {
        let path = dir.join(kind.file_name());
        std::fs::write(&path, vec![0u8; bytes as usize]).expect("write model");
        path
    }

    #[test]
    fn a_downloaded_model_is_ready() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = model_of(dir.path(), ModelKind::Whistle, 10 * 1024 * 1024);

        let found = resolve_model(ModelKind::Whistle, &[dir.path().to_path_buf()], None);

        assert_eq!(
            found,
            Availability::Ready(ModelFile {
                kind: ModelKind::Whistle,
                path
            })
        );
    }

    #[test]
    fn the_explicit_override_wins_over_the_directory_search() {
        let dir = tempfile::tempdir().expect("tempdir");
        model_of(dir.path(), ModelKind::Mirage, 12 * 1024 * 1024);
        let other = tempfile::tempdir().expect("tempdir");
        let override_path = model_of(other.path(), ModelKind::Mirage, 13 * 1024 * 1024);

        let found = resolve_model(
            ModelKind::Mirage,
            &[dir.path().to_path_buf()],
            Some(&override_path),
        );

        assert_eq!(found.ready().expect("ready").path, override_path);
    }

    #[test]
    fn a_missing_model_names_the_download_command_and_the_variable() {
        let dir = tempfile::tempdir().expect("tempdir");

        let found = resolve_model(ModelKind::Needle3, &[dir.path().to_path_buf()], None);

        let reason = found.reason().expect("missing");
        assert!(reason.contains("cactus download needle3"), "{reason}");
        assert!(reason.contains("CACTUS_NEEDLE_WEIGHTS"), "{reason}");
    }

    #[test]
    fn a_truncated_download_is_refused_with_its_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        model_of(dir.path(), ModelKind::Whistle, 4096);

        let found = resolve_model(ModelKind::Whistle, &[dir.path().to_path_buf()], None);

        let reason = found.reason().expect("missing");
        assert!(reason.contains("truncated"), "{reason}");
        assert!(reason.contains("4096"), "{reason}");
    }

    #[test]
    fn an_override_pointing_at_nothing_reports_its_own_variable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let absent = dir.path().join("nowhere.cact");

        let found = resolve_model(ModelKind::Mirage, &[], Some(&absent));

        assert!(
            found
                .reason()
                .expect("missing")
                .contains("CACTUS_MIRAGE_WEIGHTS"),
            "the override's variable must be named"
        );
    }

    #[test]
    fn the_three_models_have_distinct_names_and_variables() {
        let slugs = ModelKind::ALL.map(ModelKind::slug);
        let vars = ModelKind::ALL.map(ModelKind::weights_env);

        assert_eq!(slugs, ["whistle", "mirage", "needle3"]);
        assert_eq!(vars.len(), 3);
        assert_ne!(vars[0], vars[1]);
        assert_ne!(vars[1], vars[2]);
    }

    #[test]
    fn the_cache_root_follows_the_engine_layout() {
        let root = models_root(Some(Path::new("/home/someone")));

        assert_eq!(
            root,
            Some(PathBuf::from("/home/someone/.cache/cactus/models"))
        );
        assert_eq!(models_root(None), None);
    }
}
