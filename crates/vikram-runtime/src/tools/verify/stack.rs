//! What this directory actually builds and tests with, and how narrowly that can run.
//!
//! Detection is by marker file in a fixed order (`Cargo.toml`, `package.json`, Python markers,
//! `go.mod`, a `Makefile` with a `test` target), so an ambiguous tree gets a predictable answer
//! instead of a cargo error. The command is then scoped to the changed files when they are known:
//! `cargo test --workspace` on a one-crate change is the whole tree for no reason.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::verification::{PlanStep, VerificationPlan};

const T_BUILD: Duration = Duration::from_secs(600);
const T_TEST: Duration = Duration::from_secs(600);

/// More changed paths than this is not a scope, it is a rewrite; the whole tree is faster than
/// arguing about it.
const MAX_SCOPE: usize = 8;

/// Shown instead of running anything when no marker file says what to run.
pub(crate) const NO_STACK: &str = "no verification command detected for this directory; checked for \
                                   Cargo.toml, package.json, pyproject.toml, go.mod";

const PYTHON_MARKERS: &[&str] = &[
    "pyproject.toml",
    "setup.py",
    "requirements.txt",
    "pytest.ini",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeManager {
    Pnpm,
    Yarn,
    Bun,
    Npm,
}

impl NodeManager {
    fn binary(self) -> &'static str {
        match self {
            NodeManager::Pnpm => "pnpm",
            NodeManager::Yarn => "yarn",
            NodeManager::Bun => "bun",
            NodeManager::Npm => "npm",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stack {
    Cargo,
    Node(NodeManager),
    Python,
    Go,
    Make,
}

impl Stack {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Stack::Cargo => "cargo",
            Stack::Node(manager) => manager.binary(),
            Stack::Python => "python",
            Stack::Go => "go",
            Stack::Make => "make",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DetectedPlan {
    pub(crate) stack: Stack,
    pub(crate) plan: VerificationPlan,
}

/// The plan for `root`, scoped to `changed` (workspace-relative paths) when they name a narrow
/// enough set. `None` means no marker file identified a stack, so nothing can honestly be run.
pub(crate) fn plan(root: &Path, changed: &[String]) -> Option<DetectedPlan> {
    let stack = detect(root)?;
    let scope = scoped(changed);
    let paths = scope.as_deref().unwrap_or(&[]);
    let plan = match stack {
        Stack::Cargo => cargo_plan(root, paths),
        Stack::Node(manager) => node_plan(root, manager, paths)?,
        Stack::Python => python_plan(root, paths),
        Stack::Go => go_plan(paths),
        Stack::Make => VerificationPlan {
            steps: vec![PlanStep::new("test", "make test", T_TEST)],
        },
    };
    Some(DetectedPlan { stack, plan })
}

fn detect(root: &Path) -> Option<Stack> {
    if root.join("Cargo.toml").is_file() {
        return Some(Stack::Cargo);
    }
    if root.join("package.json").is_file() {
        return Some(Stack::Node(node_manager(root)));
    }
    if PYTHON_MARKERS
        .iter()
        .any(|marker| root.join(marker).is_file())
    {
        return Some(Stack::Python);
    }
    if root.join("go.mod").is_file() {
        return Some(Stack::Go);
    }
    if makefile_has_test_target(root) {
        return Some(Stack::Make);
    }
    None
}

fn node_manager(root: &Path) -> NodeManager {
    if root.join("pnpm-lock.yaml").is_file() {
        NodeManager::Pnpm
    } else if root.join("yarn.lock").is_file() {
        NodeManager::Yarn
    } else if root.join("bun.lockb").is_file() || root.join("bun.lock").is_file() {
        NodeManager::Bun
    } else {
        NodeManager::Npm
    }
}

/// A `Makefile` is only a verification target when it has a target to run. A recipe line indented
/// under `all:` that happens to contain `test:` is not one.
fn makefile_has_test_target(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("Makefile")) else {
        return false;
    };
    text.lines().any(|line| {
        let target = line.trim_start_matches(|c: char| c.is_ascii_whitespace());
        target.len() == line.len() && target.starts_with("test:")
    })
}

fn cargo_plan(root: &Path, scope: &[String]) -> VerificationPlan {
    match cargo_packages(root, scope) {
        Some(packages) => VerificationPlan {
            steps: vec![
                PlanStep::new("build", format!("cargo build {packages}"), T_BUILD),
                PlanStep::new("test", format!("cargo test {packages}"), T_TEST),
            ],
        },
        // The unscoped answer stays the plan this crate has always used.
        None => VerificationPlan::cargo(),
    }
}

/// `-p <package>` for the crates the changed paths belong to, or `None` when that cannot be known:
/// a path outside every crate, a manifest whose name cannot be read, or more packages than
/// `MAX_SCOPE`. Guessing a package name would turn a scoped run into a false failure.
fn cargo_packages(root: &Path, scope: &[String]) -> Option<String> {
    let mut packages: Vec<String> = Vec::new();
    for path in scope {
        let Some(dir) = crate_dir(root, path) else {
            continue;
        };
        let Some(name) = package_name(&dir) else {
            continue;
        };
        if !packages.contains(&name) {
            packages.push(name);
        }
    }
    if packages.is_empty() || packages.len() > MAX_SCOPE {
        return None;
    }
    packages.sort();
    Some(
        packages
            .iter()
            .map(|package| format!("-p {}", quote(package)))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// The nearest directory at or above `relative` that holds a `Cargo.toml`, never above `root`.
fn crate_dir(root: &Path, relative: &str) -> Option<PathBuf> {
    let full = root.join(relative);
    let mut dir = if full.is_dir() {
        full
    } else {
        full.parent()?.to_path_buf()
    };
    loop {
        if dir.join("Cargo.toml").is_file() {
            return Some(dir);
        }
        if dir == root || !dir.starts_with(root) {
            return None;
        }
        dir = dir.parent()?.to_path_buf();
    }
}

/// The `[package] name` of a manifest. Only that table is read: a `[[bin]] name` further down is
/// not the package.
fn package_name(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "name" {
            continue;
        }
        let name = value.trim().trim_matches('"');
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        return valid.then(|| name.to_owned());
    }
    None
}

/// Only the scripts the manifest declares: `npm run build` in a package with no build script is a
/// failure this tool would report as the model's.
fn node_plan(root: &Path, manager: NodeManager, scope: &[String]) -> Option<VerificationPlan> {
    let manifest = std::fs::read_to_string(root.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    let declared = |script: &str| {
        manifest
            .get("scripts")
            .and_then(|s| s.get(script))
            .is_some()
    };
    let binary = manager.binary();
    let mut steps = Vec::new();
    if declared("build") {
        steps.push(PlanStep::new(
            "build",
            format!("{binary} run build"),
            T_BUILD,
        ));
    }
    if declared("test") {
        let mut command = format!("{binary} test");
        if let Some(paths) = node_test_targets(root, scope) {
            command.push_str(" -- ");
            command.push_str(&paths);
        }
        steps.push(PlanStep::new("test", command, T_TEST));
    }
    (!steps.is_empty()).then_some(VerificationPlan { steps })
}

fn python_plan(root: &Path, scope: &[String]) -> VerificationPlan {
    let compile_paths = scoped_words(scope);
    let test_paths = python_test_targets(root, scope);
    let configured = pytest_configured(root);
    let mut steps = Vec::new();
    if !configured {
        steps.push(PlanStep::new(
            "build",
            with_paths(
                "python -m compileall -q",
                compile_paths.as_deref().unwrap_or("."),
            ),
            T_BUILD,
        ));
    }
    if configured || tests_exist(root) {
        steps.push(PlanStep::new(
            "test",
            with_paths("pytest -q", test_paths.as_deref().unwrap_or("")),
            T_TEST,
        ));
    }
    VerificationPlan { steps }
}

const NODE_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];

fn node_extension(path: &str) -> Option<&str> {
    let ext = path.rsplit_once('.')?.1;
    NODE_EXTENSIONS.contains(&ext).then_some(ext)
}

fn is_node_test_file(path: &str) -> bool {
    if node_extension(path).is_none() {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.contains(".test.") || name.contains(".spec.") {
        return true;
    }
    path.split('/').any(|part| part == "__tests__")
}

fn find_node_test_for(root: &Path, path: &str) -> Option<String> {
    let ext = node_extension(path)?;
    let (parent, name) = match path.rsplit_once('/') {
        Some((dir, file)) => (dir, file),
        None => ("", path),
    };
    let stem = name.strip_suffix(&format!(".{ext}"))?;

    for marker in ["tests", "test"] {
        let test_dir = if parent == marker || parent.starts_with(&format!("{marker}/")) {
            Some(marker.to_owned())
        } else if let Some((prefix, _)) = parent.split_once(&format!("/{marker}/")) {
            Some(format!("{prefix}/{marker}"))
        } else if parent.ends_with(&format!("/{marker}")) {
            Some(parent.to_owned())
        } else {
            None
        };
        if let Some(dir) = test_dir {
            return root.join(&dir).is_dir().then(|| usable(&dir)).flatten();
        }
    }

    let mut exts = vec![ext];
    for candidate_ext in NODE_EXTENSIONS {
        if *candidate_ext != ext {
            exts.push(candidate_ext);
        }
    }

    let stripped = parent
        .strip_prefix("src/")
        .or_else(|| (parent == "src").then_some(""))
        .or_else(|| parent.strip_prefix("lib/"))
        .or_else(|| (parent == "lib").then_some(""))
        .unwrap_or(parent);

    let mut dirs: Vec<String> = Vec::new();
    if parent.is_empty() {
        dirs.push(String::new());
        dirs.push("__tests__".to_owned());
    } else {
        dirs.push(parent.to_owned());
        dirs.push(format!("{parent}/__tests__"));
    }
    for test_root in ["__tests__", "tests", "test"] {
        if !stripped.is_empty() {
            dirs.push(format!("{test_root}/{stripped}"));
        }
        dirs.push(test_root.to_owned());
    }

    for dir in &dirs {
        for candidate_ext in &exts {
            for suffix in ["test", "spec"] {
                let candidate = if dir.is_empty() {
                    format!("{stem}.{suffix}.{candidate_ext}")
                } else {
                    format!("{dir}/{stem}.{suffix}.{candidate_ext}")
                };
                if root.join(&candidate).is_file() {
                    return usable(&candidate);
                }
            }
            if dir == "__tests__" || dir.ends_with("/__tests__") {
                let candidate = format!("{dir}/{stem}.{candidate_ext}");
                if root.join(&candidate).is_file() {
                    return usable(&candidate);
                }
            }
        }
    }

    if !parent.is_empty() {
        let sibling_tests = format!("{parent}/__tests__");
        if root.join(&sibling_tests).is_dir() {
            return usable(&sibling_tests);
        }
    }
    None
}

fn node_test_targets(root: &Path, scope: &[String]) -> Option<String> {
    let words = scoped(scope)?;
    let mut targets: Vec<String> = Vec::new();
    for path in &words {
        if is_node_test_file(path) {
            if !targets.contains(path) {
                targets.push(path.clone());
            }
            continue;
        }
        if node_extension(path).is_none() {
            continue;
        }
        let mapped = find_node_test_for(root, path)?;
        if !targets.contains(&mapped) {
            targets.push(mapped);
        }
    }
    if targets.is_empty() || targets.len() > MAX_SCOPE {
        return None;
    }
    Some(
        targets
            .iter()
            .map(|word| quote(word))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn is_python_test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
}

fn find_python_test_for(root: &Path, path: &str) -> Option<String> {
    let (parent, name) = match path.rsplit_once('/') {
        Some((dir, file)) => (dir, file),
        None => ("", path),
    };
    let stem = name.strip_suffix(".py")?;

    if parent == "tests"
        || parent.starts_with("tests/")
        || parent.ends_with("/tests")
        || parent.contains("/tests/")
    {
        let test_dir = if parent == "tests" || parent.starts_with("tests/") {
            "tests".to_owned()
        } else if let Some((prefix, _)) = parent.split_once("/tests/") {
            format!("{prefix}/tests")
        } else {
            parent.to_owned()
        };
        return root
            .join(&test_dir)
            .is_dir()
            .then(|| usable(&test_dir))
            .flatten();
    }

    let mut candidates: Vec<String> = Vec::new();
    if parent.is_empty() {
        candidates.push(format!("test_{stem}.py"));
        candidates.push(format!("{stem}_test.py"));
    } else {
        candidates.push(format!("{parent}/test_{stem}.py"));
        candidates.push(format!("{parent}/{stem}_test.py"));
        candidates.push(format!("{parent}/tests/test_{stem}.py"));
        candidates.push(format!("{parent}/tests/{stem}_test.py"));
    }

    let stripped = parent
        .strip_prefix("src/")
        .or_else(|| (parent == "src").then_some(""))
        .or_else(|| parent.strip_prefix("lib/"))
        .or_else(|| (parent == "lib").then_some(""))
        .unwrap_or(parent);
    if !stripped.is_empty() {
        candidates.push(format!("tests/{stripped}/test_{stem}.py"));
        candidates.push(format!("tests/{stripped}/{stem}_test.py"));
    }
    candidates.push(format!("tests/test_{stem}.py"));
    candidates.push(format!("tests/{stem}_test.py"));

    for candidate in candidates {
        if root.join(&candidate).is_file() {
            return usable(&candidate);
        }
    }

    if !parent.is_empty() {
        let sibling_tests = format!("{parent}/tests");
        if root.join(&sibling_tests).is_dir() {
            return usable(&sibling_tests);
        }
        if let Some((pkg_root, _)) = parent.rsplit_once("/src") {
            let pkg_tests = format!("{pkg_root}/tests");
            if root.join(&pkg_tests).is_dir() {
                return usable(&pkg_tests);
            }
        }
    }
    None
}

fn python_test_targets(root: &Path, scope: &[String]) -> Option<String> {
    let words = scoped(scope)?;
    let mut targets: Vec<String> = Vec::new();
    for path in &words {
        if is_python_test_file(path) {
            if !targets.contains(path) {
                targets.push(path.clone());
            }
            continue;
        }
        if !path.ends_with(".py") {
            continue;
        }
        let mapped = find_python_test_for(root, path)?;
        if !targets.contains(&mapped) {
            targets.push(mapped);
        }
    }
    if targets.is_empty() || targets.len() > MAX_SCOPE {
        return None;
    }
    Some(
        targets
            .iter()
            .map(|word| quote(word))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// A configured pytest is the project saying which runner it uses; there is nothing to add to it.
fn pytest_configured(root: &Path) -> bool {
    if root.join("pytest.ini").is_file() {
        return true;
    }
    [
        ("setup.cfg", "[tool:pytest]"),
        ("tox.ini", "[pytest]"),
        ("pyproject.toml", "[tool.pytest"),
    ]
    .iter()
    .any(|(file, marker)| read_contains(&root.join(file), marker))
}

fn tests_exist(root: &Path) -> bool {
    if root.join("tests").is_dir() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_string();
        name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
    })
}

fn read_contains(path: &Path, marker: &str) -> bool {
    std::fs::read_to_string(path)
        .map(|text| text.contains(marker))
        .unwrap_or(false)
}

fn go_plan(scope: &[String]) -> VerificationPlan {
    let (build, test) = match go_packages(scope) {
        Some(packages) => (
            format!("go build {packages}"),
            format!("go test {packages}"),
        ),
        None => ("go build ./...".to_owned(), "go test ./...".to_owned()),
    };
    VerificationPlan {
        steps: vec![
            PlanStep::new("build", build, T_BUILD),
            PlanStep::new("test", test, T_TEST),
        ],
    }
}

/// `./dir` for each directory holding a changed `.go` file; `.` for the module root.
fn go_packages(scope: &[String]) -> Option<String> {
    let mut dirs: Vec<String> = Vec::new();
    for path in scope.iter().filter(|path| path.ends_with(".go")) {
        let target = match path.rsplit_once('/') {
            Some((dir, _)) if !dir.is_empty() => format!("./{dir}"),
            _ => ".".to_owned(),
        };
        if !dirs.contains(&target) {
            dirs.push(target);
        }
    }
    if dirs.is_empty() || dirs.len() > MAX_SCOPE {
        return None;
    }
    dirs.sort();
    Some(
        dirs.iter()
            .map(|dir| quote(dir))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// The changed paths as shell words, or `None` when none survive the safety filter.
fn scoped_words(scope: &[String]) -> Option<String> {
    let words = scoped(scope)?;
    Some(
        words
            .iter()
            .map(|word| quote(word))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// The usable subset of `changed`: relative, inside the tree, no control characters, deduplicated.
/// `None` when that subset is empty or too wide to be a scope.
fn scoped(changed: &[String]) -> Option<Vec<String>> {
    let mut paths: Vec<String> = Vec::new();
    for path in changed {
        let Some(clean) = usable(path) else {
            continue;
        };
        if !paths.contains(&clean) {
            paths.push(clean);
        }
    }
    if paths.is_empty() || paths.len() > MAX_SCOPE {
        return None;
    }
    Some(paths)
}

/// A path safe to put in a command: workspace-relative, no `..`, no control bytes, and no
/// component that a shell's tool would read as an option.
fn usable(path: &str) -> Option<String> {
    let mut clean = path.trim().replace('\\', "/");
    while let Some(rest) = clean.strip_prefix("./") {
        clean = rest.to_owned();
    }
    let unsafe_part =
        |part: &str| part.is_empty() || part == ".." || part == "." || part.starts_with('-');
    let escapes = clean.starts_with('/') || clean.split('/').any(unsafe_part);
    if clean.is_empty() || escapes || clean.chars().any(char::is_control) {
        return None;
    }
    Some(clean)
}

fn with_paths(base: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        base.to_owned()
    } else {
        format!("{base} {suffix}")
    }
}

/// One shell word. Words the shell reads literally stay bare; anything else is single-quoted with
/// every embedded quote escaped, so a file name can never become a second command.
fn quote(word: &str) -> String {
    let bare = !word.is_empty()
        && word.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '@' | '+' | ':' | '=')
        });
    if bare {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    fn commands(detected: &DetectedPlan) -> Vec<&str> {
        detected
            .plan
            .steps
            .iter()
            .map(|step| step.command.as_str())
            .collect()
    }

    fn node_project(lockfile: Option<&str>) -> tempfile::TempDir {
        let mut files: Vec<(&str, &str)> = vec![(
            "package.json",
            r#"{"scripts":{"build":"tsc -p .","test":"vitest run"}}"#,
        )];
        if let Some(lockfile) = lockfile {
            files.push((lockfile, ""));
        }
        dir_with(&files)
    }

    fn cargo_workspace() -> tempfile::TempDir {
        dir_with(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\"]\n",
            ),
            (
                "crates/alpha/Cargo.toml",
                "[package]\nname = \"alpha-crate\"\nversion = \"0.1.0\"\n\n[[bin]]\nname = \"alpha\"\n",
            ),
            (
                "crates/beta/Cargo.toml",
                "[package]\nname = \"beta-crate\"\nversion = \"0.1.0\"\n",
            ),
            ("crates/alpha/src/lib.rs", ""),
            ("crates/beta/src/lib.rs", ""),
        ])
    }

    #[test]
    fn cargo_toml_selects_the_cargo_plan() {
        let dir = dir_with(&[("Cargo.toml", "[package]\nname = \"app\"\n")]);
        let detected = plan(dir.path(), &[]).expect("Cargo.toml is a stack");
        assert_eq!(detected.stack, Stack::Cargo);
        assert_eq!(
            commands(&detected),
            vec!["cargo build --workspace", "cargo test --workspace"]
        );
    }

    #[test]
    fn a_pnpm_lockfile_selects_pnpm() {
        let dir = node_project(Some("pnpm-lock.yaml"));
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(detected.stack, Stack::Node(NodeManager::Pnpm));
        assert_eq!(commands(&detected), vec!["pnpm run build", "pnpm test"]);
    }

    #[test]
    fn a_yarn_lockfile_selects_yarn() {
        let dir = node_project(Some("yarn.lock"));
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(detected.stack, Stack::Node(NodeManager::Yarn));
        assert!(commands(&detected).contains(&"yarn test"), "{detected:?}");
    }

    #[test]
    fn a_bun_lockfile_selects_bun() {
        let dir = node_project(Some("bun.lockb"));
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(detected.stack, Stack::Node(NodeManager::Bun));
        assert!(commands(&detected).contains(&"bun test"), "{detected:?}");
    }

    #[test]
    fn package_json_without_a_lockfile_uses_npm() {
        let dir = node_project(None);
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(detected.stack, Stack::Node(NodeManager::Npm));
        assert_eq!(commands(&detected), vec!["npm run build", "npm test"]);
    }

    #[test]
    fn a_package_json_without_scripts_is_not_a_stack() {
        let dir = dir_with(&[("package.json", r#"{"name":"app"}"#)]);
        assert!(
            plan(dir.path(), &[]).is_none(),
            "{:?}",
            plan(dir.path(), &[])
        );
    }

    #[test]
    fn cargo_wins_over_package_json() {
        let dir = dir_with(&[
            ("Cargo.toml", "[package]\nname = \"app\"\n"),
            ("package.json", r#"{"scripts":{"test":"vitest"}}"#),
        ]);
        assert_eq!(plan(dir.path(), &[]).unwrap().stack, Stack::Cargo);
    }

    #[test]
    fn package_json_wins_over_a_makefile() {
        let dir = dir_with(&[
            ("package.json", r#"{"scripts":{"test":"vitest"}}"#),
            ("Makefile", "test:\n\tcargo test\n"),
        ]);
        assert_eq!(
            plan(dir.path(), &[]).unwrap().stack,
            Stack::Node(NodeManager::Npm)
        );
    }

    #[test]
    fn a_pytest_ini_alone_is_a_python_project() {
        let dir = dir_with(&[
            ("pytest.ini", "[pytest]\n"),
            ("tests/test_app.py", "def test_ok():\n    assert True\n"),
        ]);
        assert_eq!(plan(dir.path(), &[]).unwrap().stack, Stack::Python);
    }

    #[test]
    fn requirements_txt_alone_is_python() {
        let dir = dir_with(&[("requirements.txt", "requests\n")]);
        assert_eq!(plan(dir.path(), &[]).unwrap().stack, Stack::Python);
    }

    #[test]
    fn a_configured_pytest_runs_pytest_only() {
        let dir = dir_with(&[
            (
                "pyproject.toml",
                "[tool.pytest.ini_options]\naddopts = \"-q\"\n",
            ),
            ("tests/test_app.py", "def test_ok():\n    assert True\n"),
        ]);
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(detected.stack, Stack::Python);
        assert_eq!(commands(&detected), vec!["pytest -q"]);
    }

    #[test]
    fn python_with_tests_but_no_pytest_config_compiles_then_tests() {
        let dir = dir_with(&[
            ("setup.py", "from setuptools import setup\n"),
            ("tests/test_app.py", "def test_ok():\n    assert True\n"),
        ]);
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(
            commands(&detected),
            vec!["python -m compileall -q .", "pytest -q"]
        );
    }

    #[test]
    fn python_without_tests_still_checks_that_it_compiles() {
        let dir = dir_with(&[("pyproject.toml", "[project]\nname = \"app\"\n")]);
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(commands(&detected), vec!["python -m compileall -q ."]);
    }

    #[test]
    fn go_mod_selects_go() {
        let dir = dir_with(&[("go.mod", "module example.com/app\n")]);
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(detected.stack, Stack::Go);
        assert_eq!(commands(&detected), vec!["go build ./...", "go test ./..."]);
    }

    #[test]
    fn a_makefile_with_a_test_target_runs_make_test() {
        let dir = dir_with(&[("Makefile", "build:\n\ttrue\n\ntest:\n\ttrue\n")]);
        let detected = plan(dir.path(), &[]).unwrap();
        assert_eq!(detected.stack, Stack::Make);
        assert_eq!(commands(&detected), vec!["make test"]);
    }

    #[test]
    fn a_makefile_without_a_test_target_is_not_a_stack() {
        let dir = dir_with(&[("Makefile", "build:\n\ttrue\n")]);
        assert!(plan(dir.path(), &[]).is_none());
    }

    #[test]
    fn a_makefile_recipe_named_test_does_not_count_as_a_target() {
        let dir = dir_with(&[("Makefile", "all:\n\techo test:\n")]);
        assert!(plan(dir.path(), &[]).is_none());
    }

    #[test]
    fn an_empty_directory_has_no_stack_and_says_what_was_checked() {
        let dir = dir_with(&[]);
        assert!(plan(dir.path(), &[]).is_none());
        assert!(NO_STACK.contains("no verification command detected"));
        for marker in ["Cargo.toml", "package.json", "pyproject.toml", "go.mod"] {
            assert!(NO_STACK.contains(marker), "the message names {marker}");
        }
    }

    #[test]
    fn changed_files_scope_cargo_to_their_packages() {
        let dir = cargo_workspace();
        let detected = plan(dir.path(), &["crates/alpha/src/lib.rs".to_owned()]).unwrap();
        assert_eq!(
            commands(&detected),
            vec!["cargo build -p alpha-crate", "cargo test -p alpha-crate"],
            "the manifest name is used, not the directory name"
        );
    }

    #[test]
    fn two_changed_crates_share_one_scoped_command() {
        let dir = cargo_workspace();
        let detected = plan(
            dir.path(),
            &[
                "crates/beta/src/lib.rs".to_owned(),
                "crates/alpha/src/lib.rs".to_owned(),
                "crates/alpha/src/lib.rs".to_owned(),
            ],
        )
        .unwrap();
        assert_eq!(
            commands(&detected),
            vec![
                "cargo build -p alpha-crate -p beta-crate",
                "cargo test -p alpha-crate -p beta-crate"
            ]
        );
    }

    #[test]
    fn a_path_outside_any_crate_falls_back_to_the_whole_workspace() {
        let dir = cargo_workspace();
        let detected = plan(dir.path(), &["README.md".to_owned()]).unwrap();
        assert_eq!(
            commands(&detected)[1],
            "cargo test --workspace",
            "an unknown scope must not guess a crate"
        );
    }

    #[test]
    fn a_scope_that_escapes_the_workspace_is_ignored() {
        let dir = cargo_workspace();
        let detected = plan(
            dir.path(),
            &["../elsewhere/crates/alpha/src/lib.rs".to_owned()],
        )
        .unwrap();
        assert_eq!(commands(&detected)[1], "cargo test --workspace");
    }

    #[test]
    fn a_crate_at_the_workspace_root_is_scoped_by_its_manifest() {
        let dir = dir_with(&[
            ("Cargo.toml", "[package]\nname = \"solo\"\n"),
            ("src/main.rs", ""),
        ]);
        let detected = plan(dir.path(), &["src/main.rs".to_owned()]).unwrap();
        assert_eq!(commands(&detected)[1], "cargo test -p solo");
    }

    #[test]
    fn scoped_node_tests_pass_the_changed_paths_after_a_double_dash() {
        let dir = node_project(None);
        let detected = plan(dir.path(), &["src/a.test.ts".to_owned()]).unwrap();
        assert_eq!(
            commands(&detected),
            vec!["npm run build", "npm test -- src/a.test.ts"]
        );
    }

    #[test]
    fn scoped_python_tests_name_the_changed_files() {
        let dir = dir_with(&[
            ("pytest.ini", "[pytest]\n"),
            ("tests/test_app.py", "def test_ok():\n    assert True\n"),
        ]);
        let detected = plan(dir.path(), &["tests/test_app.py".to_owned()]).unwrap();
        assert_eq!(commands(&detected), vec!["pytest -q tests/test_app.py"]);
    }

    #[test]
    fn scoped_python_compilation_names_the_changed_files() {
        let dir = dir_with(&[("pyproject.toml", "[project]\nname = \"app\"\n")]);
        let detected = plan(dir.path(), &["src/app.py".to_owned()]).unwrap();
        assert_eq!(
            commands(&detected),
            vec!["python -m compileall -q src/app.py"]
        );
    }

    #[test]
    fn scoped_go_commands_use_the_changed_package_dirs() {
        let dir = dir_with(&[("go.mod", "module example.com/app\n")]);
        let detected = plan(
            dir.path(),
            &[
                "pkg/store/store.go".to_owned(),
                "pkg/store/store_test.go".to_owned(),
            ],
        )
        .unwrap();
        assert_eq!(
            commands(&detected),
            vec!["go build ./pkg/store", "go test ./pkg/store"]
        );
    }

    #[test]
    fn a_go_file_at_the_module_root_is_the_current_package() {
        let dir = dir_with(&[("go.mod", "module example.com/app\n")]);
        let detected = plan(dir.path(), &["main.go".to_owned()]).unwrap();
        assert_eq!(commands(&detected), vec!["go build .", "go test ."]);
    }

    #[test]
    fn a_path_with_a_space_is_quoted_not_split() {
        let dir = node_project(None);
        let detected = plan(dir.path(), &["src/my file.test.ts".to_owned()]).unwrap();
        assert_eq!(commands(&detected)[1], "npm test -- 'src/my file.test.ts'");
    }

    #[test]
    fn a_path_with_a_quote_cannot_break_out_of_its_word() {
        assert_eq!(quote("src/a'b.test.ts"), "'src/a'\\''b.test.ts'");
    }

    #[test]
    fn a_path_that_looks_like_a_flag_is_never_scoped() {
        let dir = node_project(None);
        for path in ["-rf", "src/--watch.test.ts", "../outside.ts"] {
            let detected = plan(dir.path(), &[path.to_owned()]).unwrap();
            assert_eq!(
                commands(&detected)[1],
                "npm test",
                "{path} must not reach the command line"
            );
        }
    }

    #[test]
    fn a_scope_too_wide_to_help_falls_back_to_the_whole_tree() {
        let dir = cargo_workspace();
        let scope: Vec<String> = (0..MAX_SCOPE + 1)
            .map(|i| format!("crates/alpha/src/f{i}.rs"))
            .collect();
        let detected = plan(dir.path(), &scope).unwrap();
        assert_eq!(
            commands(&detected)[1],
            "cargo test --workspace",
            "scoping to more packages than the cap is slower than the whole tree"
        );
    }

    #[test]
    fn the_plan_keeps_the_cargo_timeouts_for_other_stacks() {
        let dir = node_project(None);
        let detected = plan(dir.path(), &[]).unwrap();
        assert!(
            detected.plan.steps.iter().all(|s| s.timeout >= T_TEST),
            "{:?}",
            detected.plan
        );
    }

    #[test]
    fn python_non_test_source_maps_to_matching_test_or_falls_back_to_suite() {
        let dir_with_match = dir_with(&[
            ("pytest.ini", "[pytest]\n"),
            ("src/auth.py", "def login():\n    return True\n"),
            ("tests/test_auth.py", "def test_login():\n    assert True\n"),
        ]);
        let detected = plan(dir_with_match.path(), &["src/auth.py".to_owned()]).unwrap();
        assert_eq!(commands(&detected), vec!["pytest -q tests/test_auth.py"]);

        let dir_without_match = dir_with(&[
            ("pytest.ini", "[pytest]\n"),
            ("src/auth.py", "def login():\n    return True\n"),
            ("tests/test_other.py", "def test_other():\n    assert True\n"),
        ]);
        let detected = plan(dir_without_match.path(), &["src/auth.py".to_owned()]).unwrap();
        assert_eq!(commands(&detected), vec!["pytest -q"]);
    }

    #[test]
    fn python_helper_in_tests_dir_scopes_to_tests_dir() {
        let dir = dir_with(&[
            ("pytest.ini", "[pytest]\n"),
            ("tests/conftest.py", ""),
            ("tests/test_app.py", "def test_ok():\n    assert True\n"),
        ]);
        let detected = plan(dir.path(), &["tests/conftest.py".to_owned()]).unwrap();
        assert_eq!(commands(&detected), vec!["pytest -q tests"]);
    }

    #[test]
    fn node_non_test_source_maps_to_matching_test_or_falls_back_to_suite() {
        let dir_with_match = dir_with(&[
            (
                "package.json",
                r#"{"scripts":{"build":"tsc -p .","test":"vitest run"}}"#,
            ),
            ("src/app.ts", "export const x = 1;\n"),
            ("src/app.test.ts", "test('x', () => {});\n"),
        ]);
        let detected = plan(dir_with_match.path(), &["src/app.ts".to_owned()]).unwrap();
        assert_eq!(
            commands(&detected),
            vec!["npm run build", "npm test -- src/app.test.ts"]
        );

        let dir_with_dunder = dir_with(&[
            (
                "package.json",
                r#"{"scripts":{"test":"jest"}}"#,
            ),
            ("src/app.ts", "export const x = 1;\n"),
            ("src/__tests__/app.spec.ts", "test('x', () => {});\n"),
        ]);
        let detected = plan(dir_with_dunder.path(), &["src/app.ts".to_owned()]).unwrap();
        assert_eq!(
            commands(&detected),
            vec!["npm test -- src/__tests__/app.spec.ts"]
        );

        let dir_without_match = dir_with(&[
            (
                "package.json",
                r#"{"scripts":{"build":"tsc -p .","test":"vitest run"}}"#,
            ),
            ("src/app.ts", "export const x = 1;\n"),
        ]);
        let detected = plan(dir_without_match.path(), &["src/app.ts".to_owned()]).unwrap();
        assert_eq!(commands(&detected), vec!["npm run build", "npm test"]);
    }

    #[test]
    fn node_dunder_tests_file_is_passed_directly() {
        let dir = node_project(None);
        let detected = plan(dir.path(), &["src/__tests__/auth.ts".to_owned()]).unwrap();
        assert_eq!(
            commands(&detected),
            vec!["npm run build", "npm test -- src/__tests__/auth.ts"]
        );
    }
}
