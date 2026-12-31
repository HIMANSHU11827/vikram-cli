use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};

use tempfile::TempDir;
use vikram_os::skills_service::SkillService;
use vikram_runtime::config_layers::set_project_config_trusted;
use vikram_tools::WasmPluginHost;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    key: &'static str,
    old: Option<OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &Path) -> Self {
        let old = std::env::var_os(key);
        // SAFETY: the test holds ENV_LOCK for the whole test.
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: restored while ENV_LOCK is still held.
        unsafe {
            match &self.old {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn write_skill(dir: &Path, name: &str, description: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{description} body"),
    )
    .unwrap();
}

fn names(service: &SkillService) -> Vec<String> {
    service
        .discover()
        .into_iter()
        .map(|entry| entry.name)
        .collect()
}

#[test]
fn configured_local_sources_load_from_layered_config_and_failures_are_non_fatal() {
    let _lock = ENV_LOCK.lock().unwrap();
    let root = TempDir::new().unwrap();
    let home = root.path().join("vikram-home");
    let workspace = root.path().join("workspace");
    let extra_abs = root.path().join("absolute-skills");
    let _env = EnvGuard::set("VIKRAM_HOME", &home);

    write_skill(
        &workspace.join("skills").join("alpha"),
        "alpha",
        "workspace alpha",
    );
    write_skill(&home.join("skills").join("beta"), "beta", "home beta");
    write_skill(
        &workspace.join("extra-skills").join("gamma"),
        "gamma",
        "configured gamma",
    );
    write_skill(&extra_abs.join("delta"), "delta", "absolute delta");
    std::fs::create_dir_all(workspace.join(".vikram")).unwrap();
    set_project_config_trusted(&workspace, &home, true).unwrap();

    let config_path = workspace.join(".vikram").join("config.json");
    std::fs::write(
        &config_path,
        serde_json::json!({
            "skills": ["extra-skills", extra_abs.to_string_lossy()]
        })
        .to_string(),
    )
    .unwrap();

    let host = Arc::new(WasmPluginHost::new());
    let service = SkillService::new(workspace.clone(), Some(home.clone()), host.clone());
    let entries = service.discover();
    let by_name: std::collections::BTreeMap<&str, &str> = entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.source.as_str()))
        .collect();
    assert_eq!(by_name.get("alpha"), Some(&"workspace"));
    assert_eq!(by_name.get("beta"), Some(&"home"));
    assert_eq!(by_name.get("gamma"), Some(&"configured"));
    assert_eq!(by_name.get("delta"), Some(&"configured"));
    assert_eq!(by_name.len(), 4);

    // A malformed config must not break existing discovery.
    std::fs::write(&config_path, "{not json").unwrap();
    let after_bad_config = names(&service);
    assert!(after_bad_config.contains(&"alpha".to_owned()));
    assert!(after_bad_config.contains(&"beta".to_owned()));
    assert!(!after_bad_config.contains(&"gamma".to_owned()));

    // Missing configured paths are ignored without affecting other sources.
    std::fs::write(
        &config_path,
        serde_json::json!({"skills": ["does-not-exist"]}).to_string(),
    )
    .unwrap();
    let after_missing = names(&service);
    assert!(after_missing.contains(&"alpha".to_owned()));
    assert!(after_missing.contains(&"beta".to_owned()));
    assert!(!after_missing.contains(&"gamma".to_owned()));

    // A fresh service also tolerates an unreadable config without panicking.
    std::fs::write(&config_path, "[]").unwrap();
    let fresh = SkillService::new(workspace, Some(home), host);
    let fresh_names = names(&fresh);
    assert!(fresh_names.contains(&"alpha".to_owned()));
    assert!(fresh_names.contains(&"beta".to_owned()));
}
