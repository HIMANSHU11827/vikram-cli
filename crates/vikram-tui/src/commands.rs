//! The one table of slash commands.
//!
//! Every surface that lists commands reads this table: the `/` popup, the command palette, `/help`,
//! and the dispatcher that decides what Enter does. There used to be three lists that disagreed,
//! which is how `/model` could be offered by the type-ahead and answered with "unknown command".
//!
//! A command says *what kind of thing it is*, not how to print it:
//!
//! - [`Outcome::Picker`] — the command cannot be answered in one word, so it opens the chooser for
//!   that kind and the chosen row is the instruction. A read-only answer is a picker too: there
//!   is nothing to choose, so inventing a list of options here would be a lie.
//! - [`Outcome::Action`] — it does exactly one thing and closes.
//!
//! Nothing in this file performs an action or reads the runtime; the host does that. That keeps the
//! table assertable in a test without a terminal.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::widgets::PickerKind;

/// What pressing Enter on a command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Picker(PickerKind),
    Action,
}

/// One command. `aliases` are matched exactly and never shown, so a command that was renamed keeps
/// working without appearing twice in the palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub description: &'static str,
    pub outcome: Outcome,
}

/// Presentation order, most used first — not alphabetical. The palette shows this order, so the
/// order is the ranking.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "model",
        aliases: &["models"],
        description: "Choose a model from every provider you added (/models)",
        outcome: Outcome::Picker(PickerKind::Model),
    },
    Command {
        name: "permissions",
        aliases: &[],
        description: "Permission method, policy and saved rules",
        outcome: Outcome::Picker(PickerKind::Permissions),
    },
    Command {
        name: "allow",
        aliases: &[],
        description: "Saved allow-list rules",
        outcome: Outcome::Picker(PickerKind::Allow),
    },
    Command {
        name: "provider",
        aliases: &[],
        description: "Add, remove or activate providers; models are chosen with /models",
        outcome: Outcome::Picker(PickerKind::Provider),
    },
    Command {
        name: "sessions",
        aliases: &["resume", "switch"],
        description: "Switch to another conversation",
        outcome: Outcome::Picker(PickerKind::Session),
    },
    Command {
        name: "rename",
        aliases: &[],
        description: "Rename this conversation",
        outcome: Outcome::Action,
    },
    Command {
        name: "close",
        aliases: &[],
        description: "Close this conversation",
        outcome: Outcome::Action,
    },
    Command {
        name: "history",
        aliases: &["transcript"],
        description: "Read this conversation's full stored transcript",
        outcome: Outcome::Action,
    },
    Command {
        name: "tasks",
        aliases: &[],
        description: "Background tasks; choosing one stops it",
        outcome: Outcome::Picker(PickerKind::Task),
    },
    Command {
        name: "queue",
        aliases: &["pending"],
        description: "Pending steer/queue messages: edit, delete, reorder, flip",
        outcome: Outcome::Picker(PickerKind::Pending),
    },
    Command {
        name: "approvals",
        aliases: &[],
        description: "What is waiting for your answer",
        outcome: Outcome::Picker(PickerKind::Approvals),
    },
    Command {
        name: "memory",
        aliases: &[],
        description: "What the model has remembered",
        outcome: Outcome::Picker(PickerKind::Memory),
    },
    Command {
        name: "bot",
        aliases: &["bots", "agents", "agent"],
        description: "Bots in this session",
        outcome: Outcome::Picker(PickerKind::Bot),
    },
    Command {
        name: "hive",
        aliases: &["hives", "team", "teams"],
        description: "HIVE chats and their members",
        outcome: Outcome::Picker(PickerKind::HiveRoster),
    },
    Command {
        name: "workers",
        aliases: &[],
        description: "Delegated workers, including the ones the last run left unfinished",
        outcome: Outcome::Action,
    },
    Command {
        name: "skills",
        aliases: &[],
        description: "Skills discovered on this machine",
        outcome: Outcome::Picker(PickerKind::Skill),
    },
    Command {
        name: "tools",
        aliases: &[],
        description: "Tools this runtime can call",
        outcome: Outcome::Picker(PickerKind::Tools),
    },
    Command {
        name: "plugins",
        aliases: &[],
        description: "Plugins installed and loaded",
        outcome: Outcome::Picker(PickerKind::Plugins),
    },
    Command {
        name: "mcp",
        aliases: &[],
        description: "MCP servers; choosing one flips its visibility",
        outcome: Outcome::Picker(PickerKind::Mcp),
    },
    Command {
        name: "files",
        aliases: &[],
        description: "Reference a workspace file",
        outcome: Outcome::Picker(PickerKind::File),
    },
    Command {
        name: "status",
        aliases: &[],
        description: "Runtime and session status",
        outcome: Outcome::Picker(PickerKind::Status),
    },
    Command {
        name: "usage",
        aliases: &[],
        description: "Token usage for this session",
        outcome: Outcome::Picker(PickerKind::Usage),
    },
    Command {
        name: "context",
        aliases: &[],
        description: "How much of the context window is in use",
        outcome: Outcome::Picker(PickerKind::Context),
    },
    Command {
        name: "compact",
        aliases: &["summarise", "summarize"],
        description: "Fold this conversation's older turns into a summary now",
        outcome: Outcome::Action,
    },
    Command {
        name: "retry",
        aliases: &["again"],
        description: "Send the last user message again as a new turn",
        outcome: Outcome::Action,
    },
    Command {
        name: "commands",
        aliases: &["custom"],
        description: "List custom commands from .vikram/commands",
        outcome: Outcome::Action,
    },
    Command {
        name: "export",
        aliases: &["save"],
        description: "Write this session as Markdown under $VIKRAM_HOME/exports",
        outcome: Outcome::Action,
    },
    Command {
        name: "layout",
        aliases: &["screen"],
        description: "Switch or save a screen layout (classic, focus, left, minimal, zen, compact)",
        outcome: Outcome::Action,
    },
    Command {
        name: "theme",
        aliases: &["colours", "colors"],
        description: "Switch the colour theme (vikram, midnight, forest, mono, neon, ocean, rose, solar)",
        outcome: Outcome::Action,
    },
    Command {
        name: "feedback",
        aliases: &[],
        description: "Tell the runtime what was wrong or right about the last turn",
        outcome: Outcome::Action,
    },
    Command {
        name: "settings",
        aliases: &["prefs", "preferences"],
        description: "Turn features on and off, and change the values behind them",
        outcome: Outcome::Picker(PickerKind::Setting),
    },
    Command {
        name: "keys",
        aliases: &["keymap", "shortcuts"],
        description: "Every key this interface listens for",
        outcome: Outcome::Picker(PickerKind::Keys),
    },
    Command {
        name: "doctor",
        aliases: &[],
        description: "Check local prerequisites",
        outcome: Outcome::Picker(PickerKind::Doctor),
    },
    Command {
        name: "diff",
        aliases: &[],
        description: "Run git diff in the workspace",
        outcome: Outcome::Action,
    },
    Command {
        name: "test",
        aliases: &[],
        description: "Run the test suite",
        outcome: Outcome::Action,
    },
    Command {
        name: "build",
        aliases: &[],
        description: "Build the workspace",
        outcome: Outcome::Action,
    },
    Command {
        name: "presence",
        aliases: &["liveness"],
        description: "Whether the assistant is awake, dozing or asleep",
        outcome: Outcome::Action,
    },
    Command {
        name: "sleep",
        aliases: &[],
        description: "Start no new work and hold back routine reports",
        outcome: Outcome::Action,
    },
    Command {
        name: "doze",
        aliases: &[],
        description: "Keep working but only speak up for what matters",
        outcome: Outcome::Action,
    },
    Command {
        name: "wake",
        aliases: &[],
        description: "Work and speak normally again",
        outcome: Outcome::Action,
    },
    Command {
        name: "clear",
        aliases: &[],
        description: "Clear this conversation",
        outcome: Outcome::Action,
    },
    Command {
        name: "new",
        aliases: &[],
        description: "Start a new session",
        outcome: Outcome::Action,
    },
    Command {
        name: "version",
        aliases: &[],
        description: "Which build this is",
        outcome: Outcome::Picker(PickerKind::Version),
    },
    Command {
        name: "help",
        aliases: &["?"],
        description: "Browse every command",
        outcome: Outcome::Picker(PickerKind::Command),
    },
    Command {
        name: "exit",
        aliases: &["quit"],
        description: "Quit VIKRAM",
        outcome: Outcome::Action,
    },
    Command {
        name: "schedule",
        aliases: &["cron"],
        description: "Scheduled jobs and the daemon that runs them",
        outcome: Outcome::Picker(PickerKind::Background),
    },
    Command {
        name: "copy",
        aliases: &["copy-last", "copylast"],
        description: "Copy the last assistant reply to the clipboard",
        outcome: Outcome::Action,
    },
    Command {
        name: "copy-code",
        aliases: &["code"],
        description: "Copy the last fenced code block from the assistant's reply",
        outcome: Outcome::Action,
    },
    Command {
        name: "voice",
        aliases: &["dictate", "mic"],
        description: "Talk hands-free: speak, hear the answer (Ctrl+G dictates once)",
        outcome: Outcome::Action,
    },
    Command {
        name: "companion",
        aliases: &["sphere"],
        description: "Desktop companion (+ voice stack): on, off, docked or beside the pointer",
        outcome: Outcome::Action,
    },
];

/// A command as one of the listing surfaces shows it: a built-in from [`COMMANDS`] or a custom
/// command file. Keeping `custom` on the entry lets a surface label it and choose what selecting it
/// means without asking the runtime again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandEntry {
    pub name: String,
    pub description: String,
    pub custom: bool,
}

/// The full command list: built-ins in table order, then custom commands in the order the runtime
/// discovered them. A word the built-in table already answers — a name or an alias — wins, so a
/// command file can never shadow a command this runtime actually implements. Duplicate custom
/// names keep the first one.
pub fn entries(custom: &[(String, String)]) -> Vec<CommandEntry> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<CommandEntry> = Vec::with_capacity(COMMANDS.len() + custom.len());
    for command in COMMANDS {
        seen.insert(command.name.to_owned());
        for alias in command.aliases {
            seen.insert((*alias).to_owned());
        }
        out.push(CommandEntry {
            name: command.name.to_owned(),
            description: command.description.to_owned(),
            custom: false,
        });
    }
    for (name, description) in custom {
        let name = name.trim().trim_start_matches('/').trim();
        let key = name.to_ascii_lowercase();
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        out.push(CommandEntry {
            name: name.to_owned(),
            description: description.trim().to_owned(),
            custom: true,
        });
    }
    out
}

/// The entries whose name starts with `prefix`, in the same order as [`entries`]. Used by the
/// inline `/` popup, which has to offer custom names beside the table's.
pub fn starting_with_any(prefix: &str, custom: &[(String, String)]) -> Vec<CommandEntry> {
    let prefix = prefix.trim().trim_start_matches('/').to_lowercase();
    entries(custom)
        .into_iter()
        .filter(|entry| entry.name.to_lowercase().starts_with(&prefix))
        .collect()
}

/// Look a command up by the word typed after `/`. Aliases resolve to the command they name.
pub fn find(word: &str) -> Option<&'static Command> {
    let word = word.trim().trim_start_matches('/').to_lowercase();
    COMMANDS
        .iter()
        .find(|command| command.name == word || command.aliases.contains(&word.as_str()))
}

/// The command the operator most likely meant when the word they typed is not one. A singular for a
/// plural it knows, or a prefix of one: `/session` finds `/sessions`, `/ski` finds `/skills`.
pub fn nearest(word: &str) -> Option<&'static Command> {
    let word = word.trim().trim_start_matches('/').to_lowercase();
    if word.is_empty() {
        return None;
    }
    COMMANDS
        .iter()
        .find(|command| command.name.starts_with(&word) || word.starts_with(command.name))
}

/// The commands whose name starts with `prefix`, in table order. Used by the inline `/` popup.
pub fn starting_with(prefix: &str) -> Vec<&'static Command> {
    let prefix = prefix.trim().trim_start_matches('/').to_lowercase();
    COMMANDS
        .iter()
        .filter(|command| command.name.starts_with(&prefix))
        .collect()
}

/// Shell commands offered after `!`. They are only suggestions: the `!` panel also runs whatever is
/// typed, because the operator's own command line is not limited to this list.
pub const SHELL_COMMANDS: &[&str] = &[
    "git status",
    "git diff",
    "git diff --stat",
    "git log --oneline -20",
    "git branch --show-current",
    "cargo build",
    "cargo test",
    "cargo clippy --all-targets",
    "cargo fmt --check",
    "ls",
];

/// Files under `root`, relative and `/`-separated, skipping the directories that are never worth a
/// mention. `.git` and `target` are the two that make a naive walk useless in a Rust project.
pub fn workspace_files(root: &Path, cap: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if out.len() >= cap || depth > 3 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if matches!(
                name.as_str(),
                ".git" | "target" | "node_modules" | "dist" | "build" | ".venv" | "__pycache__"
            ) {
                continue;
            }
            if path.is_dir() {
                stack.push((path, depth + 1));
            } else if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_command_resolves_to_itself_and_its_aliases() {
        for command in COMMANDS {
            assert_eq!(find(command.name).map(|c| c.name), Some(command.name));
            for alias in command.aliases {
                assert_eq!(
                    find(alias).map(|c| c.name),
                    Some(command.name),
                    "`/{alias}` has to reach /{}",
                    command.name
                );
            }
        }
    }

    #[test]
    fn no_command_is_listed_twice_and_no_alias_shadows_a_name() {
        let mut names = std::collections::HashSet::new();
        for command in COMMANDS {
            assert!(
                names.insert(command.name),
                "/{} is listed twice",
                command.name
            );
        }
        for command in COMMANDS {
            for alias in command.aliases {
                assert!(
                    !names.contains(*alias),
                    "alias `{alias}` shadows a command with that name"
                );
            }
        }
    }

    #[test]
    fn a_command_that_was_never_declared_is_not_offered_anywhere() {
        assert!(find("nonsense").is_none());
        assert!(starting_with("nonsense").is_empty());
    }

    #[test]
    fn models_is_the_plural_spelling_of_the_model_command() {
        assert_eq!(find("models").map(|c| c.name), Some("model"));
        assert_eq!(find("/models").map(|c| c.name), Some("model"));
    }

    #[test]
    fn the_desktop_companion_is_reachable_by_name_and_by_its_other_word() {
        let companion = find("companion").expect("/companion is in the table");
        assert_eq!(companion.outcome, Outcome::Action);
        assert_eq!(find("/sphere").map(|c| c.name), Some("companion"));
    }

    #[test]
    fn the_popup_prefix_matches_names_and_never_aliases() {
        let mo: Vec<&str> = starting_with("/mo").into_iter().map(|c| c.name).collect();
        assert_eq!(
            mo,
            vec!["model"],
            "the renamed command no longer widens the popup"
        );
        assert!(
            starting_with("bots").is_empty(),
            "an alias is matched exactly, so it cannot also widen the popup"
        );
        assert!(
            find("/mode").is_none(),
            "the old spelling is gone, not aliased"
        );
    }

    #[test]
    fn every_command_says_what_kind_of_thing_it_is_and_no_description_is_empty() {
        for command in COMMANDS {
            assert!(!command.description.trim().is_empty(), "{}", command.name);
            assert!(
                !command.description.starts_with("Show"),
                "`{}` describes an outcome, not a verb: {}",
                command.name,
                command.description
            );
        }
        let pickers = COMMANDS
            .iter()
            .filter(|c| matches!(c.outcome, Outcome::Picker(_)))
            .count();
        assert!(pickers >= 6, "the choosers are the point of the table");
    }

    #[test]
    fn custom_commands_follow_the_table_in_order_and_a_builtin_wins_a_name_clash() {
        let custom = vec![
            ("model".to_owned(), "shadowed by /model".to_owned()),
            (
                "resume".to_owned(),
                "shadowed by the /sessions alias".to_owned(),
            ),
            ("deploy".to_owned(), "ship the build".to_owned()),
            (
                "deploy".to_owned(),
                "a duplicate that must not appear".to_owned(),
            ),
            ("review".to_owned(), "review a change".to_owned()),
        ];
        let entries = entries(&custom);

        assert_eq!(entries.len(), COMMANDS.len() + 2);
        for (index, command) in COMMANDS.iter().enumerate() {
            assert_eq!(entries[index].name, command.name);
            assert!(!entries[index].custom, "built-ins keep their order");
        }
        let names: Vec<&str> = entries[COMMANDS.len()..]
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, vec!["deploy", "review"]);
        assert_eq!(entries[COMMANDS.len()].description, "ship the build");
        assert!(entries[COMMANDS.len()..].iter().all(|entry| entry.custom));
    }

    #[test]
    fn the_popup_prefix_reaches_custom_names_and_still_never_an_alias() {
        let custom = vec![
            ("deploy".to_owned(), "ship the build".to_owned()),
            ("draft".to_owned(), "write a draft".to_owned()),
        ];
        let found = starting_with_any("/de", &custom);
        let names: Vec<&str> = found.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["deploy"]);

        let all = starting_with_any("", &custom);
        assert!(
            all.iter()
                .any(|entry| entry.name == "deploy" && entry.custom)
        );
        assert!(
            starting_with_any("resume", &custom).is_empty(),
            "a built-in alias is not also offered as a custom prefix"
        );
    }
}
