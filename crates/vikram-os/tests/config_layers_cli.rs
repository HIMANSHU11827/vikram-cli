use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Mutex;
use tempfile::TempDir;
use vikram_os::settings;
use vikram_runtime::config_layers::{DiscoveryOptions, set_project_config_trusted};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    key: &'static str,
    old: Option<OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let old = std::env::var_os(key);
        // SAFETY: every env-mutating test holds ENV_LOCK for the whole test.
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: restored while ENV_LOCK is still held by the test.
        unsafe {
            match &self.old {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn options(
    workspace: &Path,
    home: &Path,
    user_home: &Path,
    explicit: Option<&Path>,
) -> DiscoveryOptions {
    DiscoveryOptions {
        workspace: workspace.to_path_buf(),
        home: home.to_path_buf(),
        user_home: user_home.to_path_buf(),
        explicit: explicit.map(Path::to_path_buf),
        include_system: false,
        include_opencode: false,
    }
}

#[test]
fn settings_read_supports_jsonc_substitution_and_rejects_malformed_layers() {
    let _lock = ENV_LOCK.lock().unwrap();
    let _env = EnvGuard::set("VIKRAM_SETTINGS_CLI_TEST_PROVIDER", "anthropic");

    let root = TempDir::new().unwrap();
    let home = root.path().join("home");
    let workspace = root.path().join("project");
    let user_home = root.path().join("user");
    write(
        &workspace.join(".vikram").join("model.txt"),
        "claude-from-file\n",
    );
    write(
        &workspace.join(".vikram").join("config.jsonc"),
        r#"{
            // project config supports JSONC and substitution
            "model": "{file:model.txt}",
            "provider": "{env:VIKRAM_SETTINGS_CLI_TEST_PROVIDER}",
            "instructions": ["AGENTS.md",],
            "snapshots": false,
        }"#,
    );
    set_project_config_trusted(&workspace, &home, true).unwrap();
    let opts = options(&workspace, &home, &user_home, None);
    let doc = settings::read_document_with_options(&opts).unwrap();
    assert_eq!(doc["model"], json!("claude-from-file"));
    assert_eq!(doc["provider"], json!("anthropic"));
    assert_eq!(doc["instructions"], json!(["AGENTS.md"]));
    assert_eq!(doc["snapshots"], json!(false));

    write(
        &workspace.join(".vikram").join("config.json"),
        "{\n  \"model\": \"m\"\n  \"missing_comma\": true\n}",
    );
    let err = settings::read_document_with_options(&opts).unwrap_err();
    let config_path = workspace.join(".vikram").join("config.json");
    assert!(err.contains(&config_path.display().to_string()), "{err}");
    assert!(err.contains("line 3"), "{err}");

    write(
        &workspace.join(".vikram").join("config.json"),
        r#"{"snapshots": "yes"}"#,
    );
    let err = settings::read_document_with_options(&opts).unwrap_err();
    assert!(err.contains("snapshots"), "{err}");
    assert!(err.contains("boolean"), "{err}");
}

#[test]
fn layered_read_merges_objects_and_replaces_arrays_with_explicit_layer() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("home");
    let workspace = root.path().join("project");
    let user_home = root.path().join("user");
    let explicit = root.path().join("explicit.jsonc");

    write(
        &home.join("config.json"),
        r#"{
            "model": "global-model",
            "instructions": ["global-a", "global-b"],
            "search": {"backend": "bing", "api_key_env": "GLOBAL_KEY"},
            "agents": {"build": {"description": "global-build", "hidden": false}},
        }"#,
    );
    write(
        &explicit,
        r#"{
            "model": "explicit-model",
            "search": {"api_key_env": "EXPLICIT_KEY"},
            "agents": {"build": {"steps": 5,}},
        }"#,
    );
    write(
        &workspace.join(".vikram").join("config.json"),
        r#"{
            "model": "project-model",
            "instructions": ["project-only"],
            "search": {"backend": "exa"},
            "agents": {"review": {"mode": "subagent"}},
        }"#,
    );
    set_project_config_trusted(&workspace, &home, true).unwrap();

    let opts = options(&workspace, &home, &user_home, Some(&explicit));
    let doc = settings::read_document_with_options(&opts).unwrap();
    assert_eq!(doc["model"], json!("project-model"));
    assert_eq!(doc["instructions"], json!(["project-only"]));
    assert_eq!(
        doc["search"],
        json!({"backend": "exa", "api_key_env": "EXPLICIT_KEY"})
    );
    assert_eq!(
        doc["agents"],
        json!({
            "build": {"description": "global-build", "hidden": false, "steps": 5},
            "review": {"mode": "subagent"}
        })
    );
}

#[test]
fn settings_set_writes_only_home_and_validates_structured_values() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("home");
    let workspace = root.path().join("project");
    let user_home = root.path().join("user");
    write(
        &home.join("config.json"),
        r#"{
            // home JSONC keeps foreign keys when rewritten
            "provider": "anthropic",
            "base_url": "https://home.example/v1",
            "permissions": "ask",
            "future_key": {"keep": true},
        }"#,
    );
    write(
        &workspace.join(".vikram").join("config.json"),
        r#"{
            "model": "project-model",
            "instructions": ["project-only"],
            "permissions": "plan",
            "confinement": "none",
        }"#,
    );
    set_project_config_trusted(&workspace, &home, true).unwrap();

    settings::set(&home, settings::CONFINEMENT_KEY, "sandbox").unwrap();
    settings::set(&home, "instructions", r#"["AGENTS.md"]"#).unwrap();
    settings::set(&home, "skills", r#"["./skills"]"#).unwrap();
    settings::set(
        &home,
        "permission",
        r#"[{"action":"bash","resource":"*","effect":"ask"}]"#,
    )
    .unwrap();
    settings::set(
        &home,
        "agents",
        r#"{"build":{"mode":"primary","steps":20}}"#,
    )
    .unwrap();

    let raw = std::fs::read_to_string(settings::config_path(&home)).unwrap();
    let home_doc: Value = serde_json::from_str(&raw).expect("home write is strict JSON");
    assert_eq!(home_doc["provider"], json!("anthropic"));
    assert_eq!(home_doc["base_url"], json!("https://home.example/v1"));
    assert_eq!(home_doc["future_key"], json!({"keep": true}));
    assert_eq!(home_doc["permissions"], json!("ask"));
    assert_eq!(home_doc["confinement"], json!("sandbox"));
    assert_eq!(home_doc["instructions"], json!(["AGENTS.md"]));
    assert_eq!(home_doc["skills"], json!(["./skills"]));
    assert!(home_doc.get("model").is_none());

    let opts = options(&workspace, &home, &user_home, None);
    let merged = settings::read_document_with_options(&opts).unwrap();
    assert_eq!(merged["model"], json!("project-model"));
    assert_eq!(merged["permissions"], json!("plan"));
    assert_eq!(merged["instructions"], json!(["project-only"]));
    assert_eq!(merged["confinement"], json!("none"));
    assert_eq!(merged["skills"], json!(["./skills"]));

    let before = raw;
    let err = settings::set(&home, "instructions", "not-json").unwrap_err();
    assert!(err.contains("instructions"), "{err}");
    assert!(err.contains("JSON"), "{err}");
    assert!(
        err.contains(&settings::config_path(&home).display().to_string()),
        "{err}"
    );
    let err = settings::set(&home, "snapshots", r#""yes""#).unwrap_err();
    assert!(err.contains("snapshots"), "{err}");
    assert!(err.contains("boolean"), "{err}");
    let err = settings::set(&home, "permission", r#"[{"action":"bash"}]"#).unwrap_err();
    assert!(err.contains("permission"), "{err}");
    assert_eq!(
        std::fs::read_to_string(settings::config_path(&home)).unwrap(),
        before
    );
}
