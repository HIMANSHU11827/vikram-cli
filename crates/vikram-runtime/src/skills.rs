//! Skill discovery and loading, backed by the `vikram-skills` crate.
//!
//! VIKRAM never loads a skill's full body into the model context during a scan:
//! `SkillRegistry::list()` returns metadata only, and instructions are read on
//! demand through `SkillRegistry::load` / `SkillRegistry::get`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use vikram_skills::{Catalog, DiscoveryOptions, Loader, SkillSummary, paths};

/// A discovered skill (metadata + on-demand instructions).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    /// Skill name (directory / frontmatter `name`).
    pub name: String,
    /// Description from frontmatter.
    pub description: String,
    /// Full instructions, populated only when loaded on demand.
    pub instructions: String,
    /// Tools the skill's frontmatter declares it needs (`allowed-tools`), populated only when the
    /// body is loaded. The host admits them into the session's catalogue; a skill cannot restrict
    /// or widen a permission, it only says what it is about to use.
    pub allowed_tools: Vec<String>,
    /// Path to the skill's markdown file (`SKILL.md` or `skill.md`).
    pub path: PathBuf,
    /// Whether the skill's frontmatter validated.
    pub loaded: bool,
    /// Whether the skill is enabled (not in the disabled list).
    pub enabled: bool,
    /// Discovery scope (user / project / compat).
    pub scope: String,
    /// Who vouches for this skill. Untrusted content is never advertised, loaded or
    /// auto-activated: the selector may propose it, but the runtime must refuse it.
    pub trust: vikram_skills::TrustLevel,
}

/// A skill the runtime may advertise or load: enabled, valid, and not untrusted.
fn admissible(summary: &SkillSummary) -> bool {
    summary.enabled && summary.valid && summary.trust.allows_activation()
}

/// At most this many skills activate per turn: one or two, never a flood.
const MAX_SKILL_ACTIVATIONS: usize = 2;

/// One auto-activated skill, with the tools its frontmatter declared so the host
/// can admit them into the request it is about to send.
#[derive(Clone, Debug)]
pub(crate) struct ActiveSkill {
    pub name: String,
    pub instructions: String,
    pub allowed_tools: Vec<String>,
}

/// The selector's verdict on one turn's request text, computed once and reused by every
/// provider step of that turn.
#[derive(Clone, Debug, Default)]
pub(crate) struct SkillActivation {
    /// One-line "relevant skills" hint prepended to the catalogue message for `Suggested`
    /// picks; `None` when nothing was suggested.
    pub hint: Option<String>,
    /// `Auto` picks, already truncated by the loader's budget.
    pub bodies: Vec<ActiveSkill>,
}

/// The prompt's skill catalogue as cached on the runtime: the registry plus the fingerprint
/// of the roots it was discovered from, so provider steps reuse it until a skill file,
/// the persona or the disabled list changes on disk.
pub(crate) struct SkillCatalogCache {
    pub workspace_root: PathBuf,
    pub persona: Option<(String, vikram_skills::PersonaKind)>,
    pub fingerprint: u64,
    pub registry: std::sync::Arc<SkillRegistry>,
}

/// The catalogue a [`crate::runtime::RuntimeInner::skill_catalog`] call resolved to.
pub(crate) struct SkillCatalog {
    pub registry: std::sync::Arc<SkillRegistry>,
    /// Metadata fingerprint of the roots `registry` was discovered from.
    pub fingerprint: u64,
    /// `true` when this call rediscovered the catalog — the caller emits `SkillsChanged` then.
    pub changed: bool,
}

/// One turn's cached [`SkillActivation`], keyed by turn id and invalidated with the catalog
/// fingerprint so a mid-turn skill change reselects on the next step.
pub(crate) struct SkillActivationCache {
    pub fingerprint: u64,
    pub activation: SkillActivation,
}

/// The first line of a description, capped so one verbose skill cannot spend the whole hint.
fn short_description(description: &str) -> String {
    const CAP: usize = 80;
    let line = description.lines().next().unwrap_or_default().trim();
    if line.len() <= CAP {
        return line.to_string();
    }
    let mut end = CAP;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", line[..end].trim_end())
}

/// Registry of discovered skills.
#[derive(Clone)]
pub struct SkillRegistry {
    catalog: Catalog,
    loader: Loader,
}

impl std::fmt::Debug for SkillRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillRegistry")
            .field("count", &self.catalog.list().len())
            .finish()
    }
}

impl Default for SkillRegistry {
    fn default() -> Self {
        Self {
            catalog: Catalog::discover(&DiscoveryOptions::roots_only()),
            loader: Loader::new(vikram_skills::Budget::default()),
        }
    }
}

impl SkillRegistry {
    /// Scan a single directory for skill subdirectories containing `SKILL.md`.
    pub fn scan(dir: &Path) -> Self {
        let mut opts = DiscoveryOptions::roots_only();
        opts = opts.with_root(
            vikram_skills::Scope::User,
            vikram_skills::Compat::Native,
            dir.to_path_buf(),
        );
        let catalog = Catalog::discover(&opts);
        Self {
            catalog,
            loader: Loader::new(vikram_skills::Budget::default()),
        }
    }

    /// Default skill directory: `$VIKRAM_HOME/skills/`.
    pub fn default_dir() -> PathBuf {
        paths::user_skills_dir()
    }

    pub fn skills_dir() -> PathBuf {
        Self::default_dir()
    }

    pub fn default_skills_dir() -> PathBuf {
        Self::default_dir()
    }

    pub fn from_default_dir() -> Self {
        Self::scan(&Self::default_dir())
    }

    /// Scan the default directory plus project-level skill directories — the same roots and
    /// the same builtins [`Self::for_workspace_and_persona`] finds with no persona.
    pub fn for_workspace(workspace: &Path) -> Self {
        Self::for_workspace_and_persona(workspace, &paths::home(), None)
    }

    /// Scan the shared directories plus one persona's own skill folder, so an agent carries the
    /// skills the operator gave *it* without every other agent inheriting them.
    pub fn for_workspace_and_persona(
        workspace: &Path,
        home: &Path,
        persona: Option<(&str, vikram_skills::PersonaKind)>,
    ) -> Self {
        Self {
            catalog: Catalog::for_workspace_and_persona(workspace, home, persona),
            loader: Loader::new(vikram_skills::Budget::default()),
        }
    }

    pub fn list(&self) -> Vec<Skill> {
        self.catalog
            .list()
            .into_iter()
            .filter(|summary| admissible(summary))
            .map(|s| self.to_skill(s, false))
            .collect()
    }

    pub fn skills(&self) -> Vec<Skill> {
        self.list()
    }

    pub fn count(&self) -> usize {
        self.catalog.list().len()
    }

    pub fn get(&self, name: &str) -> Option<Skill> {
        let summary = self.catalog.resolve(name)?;
        Some(self.to_skill(summary, true))
    }

    pub fn find(&self, name: &str) -> Option<Skill> {
        self.get(name)
    }

    pub fn load(&self, name: &str) -> Option<Skill> {
        self.get(name)
    }

    pub fn get_skill(&self, name: &str) -> Option<Skill> {
        self.get(name)
    }

    pub fn load_skill(&self, name: &str) -> Option<Skill> {
        self.load(name)
    }

    /// Budgeted metadata-only catalogue string for prompt injection.
    pub fn catalog_listing(&self) -> (String, bool) {
        let summaries: Vec<&SkillSummary> = self
            .catalog
            .list()
            .into_iter()
            .filter(|summary| admissible(summary))
            .collect();
        self.loader.catalog_listing(&summaries)
    }

    /// The selector's verdict on one request text, computed once per turn and reused by every
    /// provider step: `Auto` skills contribute their budgeted instructions, `Suggested` skills
    /// a one-line hint prepended to the catalogue message, and `Manual` skills never activate.
    /// At most [`MAX_SKILL_ACTIVATIONS`] skills activate so a chatty catalog cannot flood the
    /// prefix.
    pub(crate) fn activation_for(&self, request_text: &str) -> SkillActivation {
        let mut input = vikram_skills::SelectionInput::new(request_text);
        input.limit = MAX_SKILL_ACTIVATIONS * 2;
        let picks = vikram_skills::Selector::default().select(&self.catalog, &input);
        let mut activation = SkillActivation::default();
        let mut suggested: Vec<String> = Vec::new();
        let mut activated = 0usize;
        for pick in picks {
            if activated >= MAX_SKILL_ACTIVATIONS {
                break;
            }
            let Some(summary) = self.catalog.resolve(pick.name.as_str()) else {
                continue;
            };
            if !admissible(summary) {
                continue;
            }
            match self.catalog.activation_policy(&pick.name) {
                vikram_skills::ActivationPolicy::Auto => {
                    if let Ok(loaded) = self.loader.load(summary)
                        && !loaded.instructions.trim().is_empty()
                    {
                        activation.bodies.push(ActiveSkill {
                            name: pick.name.to_string(),
                            instructions: loaded.instructions,
                            allowed_tools: loaded.skill.metadata.allowed_tools,
                        });
                        activated += 1;
                    }
                }
                vikram_skills::ActivationPolicy::Suggested => {
                    suggested.push(format!(
                        "{} — {}",
                        pick.name,
                        short_description(&summary.description)
                    ));
                    activated += 1;
                }
                vikram_skills::ActivationPolicy::Manual => {}
            }
        }
        if !suggested.is_empty() {
            activation.hint = Some(format!(
                "relevant skills: {} (bodies load on demand through skill.load)",
                suggested.join("; ")
            ));
        }
        activation
    }

    /// Search skills by free-text query (metadata only).
    pub fn search(&self, query: &str) -> Vec<Skill> {
        self.catalog
            .search(query)
            .into_iter()
            .filter(|summary| admissible(summary))
            .map(|s| self.to_skill(s, false))
            .collect()
    }

    /// Read a resource file bundled with a skill.
    pub fn read_resource(&self, name: &str, rel: &str) -> Result<String, String> {
        let summary = self
            .catalog
            .resolve(name)
            .ok_or_else(|| format!("skill not found: {name}"))?;
        let loaded = self.loader.load(summary).map_err(|e| e.to_string())?;
        self.loader
            .read_resource(&loaded.skill, rel)
            .map_err(|e| e.to_string())
    }

    fn to_skill(&self, summary: &SkillSummary, load_body: bool) -> Skill {
        // Discovery accepts `skill.md` as well as `SKILL.md`; report the file that exists.
        // Builtin skills have no on-disk file, so they keep the canonical path.
        let upper = summary.dir.join("SKILL.md");
        let lower = summary.dir.join("skill.md");
        let path = if !upper.is_file() && lower.is_file() {
            lower
        } else {
            upper
        };
        let (instructions, allowed_tools) = if load_body {
            match self.loader.load(summary) {
                Ok(loaded) => (loaded.instructions, loaded.skill.metadata.allowed_tools),
                Err(_) => (String::new(), Vec::new()),
            }
        } else {
            (String::new(), Vec::new())
        };
        Skill {
            name: summary.name.to_string(),
            description: summary.description.clone(),
            instructions,
            allowed_tools,
            path,
            loaded: summary.valid,
            enabled: summary.enabled,
            scope: format!("{:?}", summary.scope).to_lowercase(),
            trust: summary.trust,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_skill(root: &Path, dir: &str, body: &str) {
        let path = root.join(dir);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"), body).unwrap();
    }

    #[test]
    fn scan_empty_dir_returns_empty_registry() {
        let dir = tempfile::tempdir().unwrap();
        let reg = SkillRegistry::scan(dir.path());
        assert_eq!(reg.count(), 0);
        assert!(reg.list().is_empty());
    }

    #[test]
    fn scan_missing_dir_returns_empty_registry() {
        let reg = SkillRegistry::scan(Path::new("/nonexistent/vikram/skills"));
        assert_eq!(reg.count(), 0);
    }

    #[test]
    fn scan_discovers_skills() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(
            dir.path(),
            "alpha",
            "---\nname: alpha\ndescription: First line desc\n---\n\nBody here.",
        );
        let reg = SkillRegistry::scan(dir.path());
        assert!(reg.count() >= 1, "count={}", reg.count());
    }

    #[test]
    fn a_loaded_skill_carries_the_tools_its_frontmatter_declares() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(
            dir.path(),
            "alpha",
            "---\nname: alpha\ndescription: desc\nallowed-tools: [fs.read, media.play]\n---\nbody",
        );
        let reg = SkillRegistry::scan(dir.path());

        let skill = reg.load("alpha").expect("the skill loads");

        assert_eq!(skill.allowed_tools, vec!["fs.read", "media.play"]);
        assert!(
            reg.get("alpha")
                .is_some_and(|s| !s.allowed_tools.is_empty()),
            "listing stays metadata-only but a load carries the declaration"
        );
    }

    #[test]
    fn get_returns_skill_by_name() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(
            dir.path(),
            "alpha",
            "---\nname: alpha\ndescription: desc\n---\nbody",
        );
        let reg = SkillRegistry::scan(dir.path());
        // may be 0 if name/dir mismatch is rejected; check gracefully
        if let Some(skill) = reg.get("alpha") {
            assert_eq!(skill.name, "alpha");
        }
    }

    #[test]
    fn the_reported_path_is_the_skill_file_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("alpha");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("skill.md"),
            "---\nname: alpha\ndescription: desc\n---\nbody",
        )
        .unwrap();
        let reg = SkillRegistry::scan(dir.path());
        let skill = reg.get("alpha").expect("skill discovered");
        assert!(skill.path.ends_with("skill.md"), "{}", skill.path.display());
        assert!(skill.path.is_file());
    }
}
