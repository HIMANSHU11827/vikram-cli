//! Custom slash commands: Markdown files under a project's or the user's command directory.
//!
//! A command is a prompt with a name. `/<name> <args>` submits the file's body to the same agent
//! path a typed message uses, so it passes the same policy and lands in the same journal. The body
//! may use `$ARGUMENTS` for the whole argument string and `$1`..`$9` for individual words; without
//! `$ARGUMENTS` the arguments are appended as a final paragraph.
//!
//! Project commands (`<workspace>/.vikram/commands/*.md`) win over user commands
//! (`$VIKRAM_HOME/commands/*.md`) with the same name. Only regular Markdown files are read, the file
//! name is the command name, and an unreadable file is skipped rather than failing the interface.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One discovered command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub body: String,
    pub path: PathBuf,
}

/// Every command visible from `workspace_root` and `home`, project entries overriding user ones.
pub fn discover(workspace_root: &Path, home: &Path) -> Vec<CustomCommand> {
    let mut found: BTreeMap<String, CustomCommand> = BTreeMap::new();
    collect(&home.join("commands"), &mut found);
    collect(&workspace_root.join(".vikram").join("commands"), &mut found);
    found.into_values().collect()
}

fn collect(dir: &Path, found: &mut BTreeMap<String, CustomCommand>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let name = normalize_name(stem);
        if name.is_empty() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let (description, body) = parse(&text);
        found.insert(
            name.clone(),
            CustomCommand {
                name,
                description,
                body,
                path,
            },
        );
    }
}

/// A command name is what the operator can type: letters, digits, `_` and `-`.
fn normalize_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Optional YAML-ish frontmatter with a `description:` key. Everything after the closing `---`
/// is the prompt. A file without frontmatter uses its first non-empty line as the description.
fn parse(text: &str) -> (String, String) {
    let text = text.replace("\r\n", "\n");
    if let Some(rest) = text.strip_prefix("---\n")
        && let Some(end) = rest.find("\n---")
    {
        let (front, body) = rest.split_at(end);
        let body = body
            .strip_prefix("\n---")
            .unwrap_or(body)
            .trim_start_matches(['\n', '\r'])
            .to_owned();
        let description = front
            .lines()
            .find_map(|line| line.trim().strip_prefix("description:"))
            .map(|value| value.trim().trim_matches(['"', '\'']).to_owned())
            .unwrap_or_else(|| first_line(&body));
        return (description, body);
    }
    (first_line(&text), text)
}

fn first_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.trim_start_matches('#').trim().to_owned())
        .unwrap_or_default()
}

/// The prompt a command expands to. Arguments are substituted, then appended when the body had no
/// `$ARGUMENTS` placeholder, because a command without one still needs to receive its input.
pub fn expand(command: &CustomCommand, args: &str) -> String {
    let args = args.trim();
    let mut out = command.body.clone();
    for (index, word) in args.split_whitespace().enumerate().take(9) {
        out = out.replace(&format!("${}", index + 1), word);
    }
    if out.contains("$ARGUMENTS") {
        out = out.replace("$ARGUMENTS", args);
    } else if !args.is_empty() {
        out.push_str("\n\n");
        out.push_str(args);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) {
        let commands = dir.join(".vikram").join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join(name), body).unwrap();
    }

    #[test]
    fn project_commands_are_discovered_and_project_wins() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("commands")).unwrap();
        std::fs::write(home.path().join("commands").join("review.md"), "user body").unwrap();
        write(
            project.path(),
            "review.md",
            "---\ndescription: project\n---\nreview it",
        );
        write(project.path(), "ship.md", "ship $ARGUMENTS");

        let found = discover(project.path(), home.path());
        let names: Vec<&str> = found.iter().map(|command| command.name.as_str()).collect();
        assert_eq!(names, vec!["review", "ship"]);
        let review = found
            .iter()
            .find(|command| command.name == "review")
            .unwrap();
        assert_eq!(review.description, "project");
        assert!(review.body.contains("review it"));
    }

    #[test]
    fn arguments_replace_placeholders_and_append_when_absent() {
        let command = CustomCommand {
            name: "fix".into(),
            description: String::new(),
            body: "fix $1 in $2\nall: $ARGUMENTS".into(),
            path: PathBuf::from("/x"),
        };
        assert_eq!(
            expand(&command, "bug src/lib.rs"),
            "fix bug in src/lib.rs\nall: bug src/lib.rs"
        );

        let plain = CustomCommand {
            body: "review this".into(),
            ..command
        };
        assert_eq!(expand(&plain, "src"), "review this\n\nsrc");
    }

    #[test]
    fn a_command_name_is_restricted_to_typed_characters() {
        assert_eq!(normalize_name(" My Review! "), "myreview");
        assert_eq!(normalize_name("deploy-prod_2"), "deploy-prod_2");
    }
}
