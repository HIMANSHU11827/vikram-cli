//! Fail-closed shell command AST/lexer security analyzer.
//!
//! Splits shell command strings using a POSIX-aware quote/escape/operator lexer
//! and rejects dangerous constructs, obfuscations, protected paths, workspace
//! escapes, and exit-code masking tricks fail-closed.

use std::path::{Component, Path, PathBuf};
use vikram_kernel::CapabilityLease;

/// Security verdict produced by [`analyze_command`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BashVerdict {
    ReadOnly,
    WorkspaceMutation { paths: Vec<PathBuf> },
    Deny { reason: String },
    RequireApproval { reason: String },
}

impl BashVerdict {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::ReadOnly | Self::WorkspaceMutation { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SepOp {
    None,
    Pipe,
    And,
    Or,
    Semi,
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Redirection {
    is_write: bool,
    target: String,
    is_fd_dup: bool,
    has_param_expansion: bool,
    has_glob_in_cmd: bool,
}

#[derive(Debug, Clone)]
struct WordToken {
    text: String,
    has_param_expansion: bool,
    has_glob_in_cmd: bool,
}

#[derive(Debug, Clone)]
struct SimpleCommand {
    preceding_op: SepOp,
    assignments: Vec<(String, String)>,
    words: Vec<WordToken>,
    redirections: Vec<Redirection>,
}

enum LexOutcome {
    Commands(Vec<SimpleCommand>),
    Deny(String),
    RequireApproval(String),
}

pub const PROTECTED_SUBPATHS: &[&str] = &[
    ".git/hooks",
    ".git/config",
    ".git/config.worktree",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".vikram",
];

/// Returns `true` if `path` contains `.env`, `.env.*`, or any protected subpath.
pub fn is_protected_path(path: &Path) -> bool {
    has_protected_subpath(&path.to_string_lossy())
}

const FORBIDDEN_ENV_VARS: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "PATH",
    "IFS",
    "BASH_ENV",
    "ENV",
    "CDPATH",
];

const DENIED_COMMANDS: &[&str] = &[
    "eval", "exec", "source", ".", "sudo", "su", "doas", "pkexec", "chroot", "nsenter", "unshare",
    "mount", "umount", "mkfs", "fdisk", "parted", "dd", "shutdown", "reboot", "halt", "poweroff",
    "iptables", "nft", "sysctl", "modprobe", "insmod", "rmmod", "crontab", "sh", "bash", "zsh",
    "dash", "ksh", "fish",
];

const READ_ONLY_COMMANDS: &[&str] = &[
    "ls", "dir", "cat", "head", "tail", "wc", "nl", "tac", "rev", "sort", "uniq", "cut", "tr",
    "grep", "egrep", "fgrep", "rg", "ag", "ack", "fd", "fdfind", "tree", "file", "stat",
    "readlink", "realpath", "basename", "dirname", "pwd", "which", "whereis", "type", "echo",
    "printf", "true", "false", "test", "[", "sleep", "diff", "cmp", "comm",
];

/// Analyzes a shell command fail-closed against `workspace_root` and `lease`.
pub fn analyze_command(cmd: &str, workspace_root: &Path, lease: &CapabilityLease) -> BashVerdict {
    if cmd.trim().is_empty() {
        return BashVerdict::Deny {
            reason: "empty command".to_owned(),
        };
    }

    let commands = match lex_commands(cmd) {
        LexOutcome::Commands(cmds) => cmds,
        LexOutcome::Deny(reason) => return BashVerdict::Deny { reason },
        LexOutcome::RequireApproval(reason) => return BashVerdict::RequireApproval { reason },
    };

    if commands.is_empty() {
        return BashVerdict::Deny {
            reason: "empty command".to_owned(),
        };
    }

    let mut mutated_paths: Vec<PathBuf> = Vec::new();
    let mut is_mutation = false;
    let mut needs_approval: Option<String> = None;

    for sc in &commands {
        if sc.preceding_op == SepOp::Background {
            return BashVerdict::Deny {
                reason: "background operator `&` is not allowed".to_owned(),
            };
        }

        // Check environment assignments.
        for (key, val) in &sc.assignments {
            if FORBIDDEN_ENV_VARS.contains(&key.as_str()) {
                return BashVerdict::Deny {
                    reason: format!("overriding environment variable `{key}` is forbidden"),
                };
            }
            if let Some(reason) = check_token_path_safety(val, workspace_root, false, lease) {
                return BashVerdict::Deny { reason };
            }
        }

        // Check redirections.
        for redir in &sc.redirections {
            if redir.is_fd_dup {
                continue;
            }
            if is_dev_null(&redir.target) {
                continue;
            }
            if redir.has_param_expansion || redir.has_glob_in_cmd {
                return BashVerdict::Deny {
                    reason: format!(
                        "parameter expansion or globbing in redirection target `{}` is forbidden",
                        redir.target
                    ),
                };
            }
            if let Some(reason) =
                check_token_path_safety(&redir.target, workspace_root, redir.is_write, lease)
            {
                return BashVerdict::Deny { reason };
            }
            if redir.is_write {
                let resolved = resolve_against_workspace(&redir.target, workspace_root);
                if !lease_allows_write(lease, &resolved) {
                    return BashVerdict::Deny {
                        reason: format!(
                            "redirection target `{}` is outside lease writable roots",
                            redir.target
                        ),
                    };
                }
                is_mutation = true;
                push_unique_path(&mut mutated_paths, resolved);
            }
        }

        if sc.words.is_empty() {
            if sc.assignments.is_empty() && sc.redirections.is_empty() {
                return BashVerdict::Deny {
                    reason: "empty command segment".to_owned(),
                };
            }
            continue;
        }

        let cmd_word = &sc.words[0];
        if cmd_word.has_param_expansion || cmd_word.has_glob_in_cmd {
            return BashVerdict::Deny {
                reason: "parameter expansion or globbing in command name is forbidden".to_owned(),
            };
        }

        let cmd_name = cmd_base_name(&cmd_word.text);
        if cmd_word.text.contains('/')
            && let Some(reason) =
                check_token_path_safety(&cmd_word.text, workspace_root, false, lease)
        {
            return BashVerdict::Deny { reason };
        }

        // Detect exit-code masking tricks (`|| true`, `; true`, `|| :`, `; :`).
        if matches!(sc.preceding_op, SepOp::Or | SepOp::Semi)
            && matches!(cmd_name, "true" | ":")
            && sc.words.len() == 1
        {
            return BashVerdict::Deny {
                reason: "exit-code masking (`|| true` / `; true`) is not allowed".to_owned(),
            };
        }

        // Reject denied commands immediately.
        if DENIED_COMMANDS.contains(&cmd_name) || cmd_name == ":" {
            return BashVerdict::Deny {
                reason: format!("command `{cmd_name}` is forbidden"),
            };
        }

        // Check all argument words for protected paths, escapes, and expansions.
        for arg in &sc.words[1..] {
            if arg.has_param_expansion {
                needs_approval.get_or_insert_with(|| {
                    format!("parameter expansion `{}` requires approval", arg.text)
                });
            }
            if let Some(reason) = check_arg_safety(&arg.text, workspace_root, false, lease) {
                return BashVerdict::Deny { reason };
            }
        }

        let args: Vec<&str> = sc.words[1..].iter().map(|w| w.text.as_str()).collect();
        match classify_command(cmd_name, &args, workspace_root, lease) {
            SegmentClass::ReadOnly => {}
            SegmentClass::Mutation(paths) => {
                is_mutation = true;
                for p in paths {
                    if !lease_allows_write(lease, &p) {
                        return BashVerdict::Deny {
                            reason: format!(
                                "mutating path `{}` is outside lease writable roots",
                                p.display()
                            ),
                        };
                    }
                    push_unique_path(&mut mutated_paths, p);
                }
            }
            SegmentClass::Deny(reason) => return BashVerdict::Deny { reason },
            SegmentClass::RequireApproval(reason) => {
                needs_approval.get_or_insert(reason);
            }
        }
    }

    if let Some(reason) = needs_approval {
        return BashVerdict::RequireApproval { reason };
    }

    if is_mutation {
        BashVerdict::WorkspaceMutation {
            paths: mutated_paths,
        }
    } else {
        BashVerdict::ReadOnly
    }
}

/// Returns `true` only for clean, unmasked test commands that exited with `0`.
pub fn looks_like_passing_test_command(cmd: &str, exit_code: i32) -> bool {
    if exit_code != 0 || cmd.trim().is_empty() {
        return false;
    }

    let Ok(commands) = lex_clean_for_test(cmd) else {
        return false;
    };
    if commands.is_empty() {
        return false;
    }

    // Disallow pipes, ORs, semicolons, background operators that can mask exit codes.
    for sc in &commands {
        if !matches!(sc.preceding_op, SepOp::None | SepOp::And) {
            return false;
        }
        if sc.words.is_empty() {
            return false;
        }
        let name = cmd_base_name(&sc.words[0].text);
        if matches!(name, "true" | ":" | "eval" | "exec" | "source" | ".") {
            return false;
        }
        if sc.words.iter().any(|w| w.has_param_expansion) {
            return false;
        }
    }

    // Check that the last command in the `&&` chain is a recognized test command.
    let Some(last) = commands.last() else {
        return false;
    };
    is_test_runner_invocation(&last.words)
}

/// Fast lexical check used by `ShellRunTool::effect_class` when workspace context is not available.
pub(crate) fn is_read_only_syntax(cmd: &str) -> bool {
    let LexOutcome::Commands(commands) = lex_commands(cmd) else {
        return false;
    };
    if commands.is_empty() {
        return false;
    }
    for sc in &commands {
        if sc.preceding_op == SepOp::Background {
            return false;
        }
        if sc
            .redirections
            .iter()
            .any(|r| r.has_param_expansion || r.has_glob_in_cmd)
        {
            return false;
        }
        if sc
            .redirections
            .iter()
            .any(|r| r.is_write && !r.is_fd_dup && !is_dev_null(&r.target))
        {
            return false;
        }
        let Some(first) = sc.words.first() else {
            return false;
        };
        let name = cmd_base_name(&first.text);
        let args: Vec<&str> = sc.words[1..].iter().map(|w| w.text.as_str()).collect();
        if !matches!(
            classify_command_syntax_only(name, &args),
            SyntaxClass::ReadOnly
        ) {
            return false;
        }
    }
    true
}

fn lex_clean_for_test(cmd: &str) -> Result<Vec<SimpleCommand>, ()> {
    match lex_commands(cmd) {
        LexOutcome::Commands(cmds) => Ok(cmds),
        LexOutcome::Deny(_) | LexOutcome::RequireApproval(_) => Err(()),
    }
}

fn is_test_runner_invocation(words: &[WordToken]) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    let name = cmd_base_name(&first.text);
    let rest: Vec<&str> = words[1..].iter().map(|w| w.text.as_str()).collect();

    match name {
        "pytest" | "py.test" | "vitest" | "jest" | "mocha" | "ctest" => true,
        "cargo" => matches!(first_non_flag(&rest), Some("test" | "nextest")),
        "go" => matches!(first_non_flag(&rest), Some("test")),
        "npm" | "pnpm" | "yarn" | "bun" => match first_non_flag(&rest) {
            Some("test") => true,
            Some("run") => {
                let mut iter = rest.iter().copied().filter(|a| !a.starts_with('-'));
                let _ = iter.next(); // "run"
                matches!(iter.next(), Some("test"))
            }
            _ => false,
        },
        "python" | "python3" => rest
            .windows(2)
            .any(|w| w[0] == "-m" && matches!(w[1], "pytest" | "unittest")),
        _ => false,
    }
}

enum SegmentClass {
    ReadOnly,
    Mutation(Vec<PathBuf>),
    Deny(String),
    RequireApproval(String),
}

enum SyntaxClass {
    ReadOnly,
    Other,
}

fn dangerous_readonly_flag(cmd_name: &str, args: &[&str]) -> Option<String> {
    let flag = match cmd_name {
        "fd" | "fdfind" => args.iter().find(|a| {
            **a == "--exec"
                || **a == "--exec-batch"
                || a.starts_with("--exec=")
                || a.starts_with("--exec-batch=")
                || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains(['x', 'X']))
        }),
        "rg" => args
            .iter()
            .find(|a| **a == "--pre" || a.starts_with("--pre=")),
        "sort" | "tree" => args.iter().find(|a| {
            let a = **a;
            a == "-o"
                || a.starts_with("-o") && !a.starts_with("--")
                || a.starts_with("--out")
                || a.starts_with("--comp")
                || a.starts_with('-') && !a.starts_with("--") && a[1..].contains('o')
        }),
        _ => return None,
    }?;
    Some(format!(
        "`{cmd_name} {flag}` can execute commands or write files and requires approval"
    ))
}

fn is_find_dangerous_flag(arg: &str) -> bool {
    matches!(
        arg,
        "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fls"
    ) || arg.starts_with("-fprint")
        || arg.starts_with("-fprintf")
}

/// `git grep` options that launch an arbitrary pager/program.
fn git_grep_pager_flag(args: &[&str]) -> Option<String> {
    args.iter()
        .find(|a| {
            **a == "-O"
                || a.starts_with("-O")
                || **a == "--open-files-in-pager"
                || a.starts_with("--open-files-in-pager=")
        })
        .map(|flag| (*flag).to_owned())
}

/// `git branch` is read-only only for pure inspection flags; any operand or
/// unknown flag is treated as a workspace mutation (fail closed).
fn git_branch_is_readonly(args: &[&str]) -> bool {
    args.iter().filter(|a| **a != "branch").all(|a| {
        matches!(
            *a,
            "-a" | "-r"
                | "-v"
                | "-vv"
                | "--all"
                | "--remotes"
                | "--verbose"
                | "--list"
                | "--show-current"
                | "--contains"
                | "--no-contains"
                | "--merged"
                | "--no-merged"
                | "--omit-empty"
                | "--color"
                | "--no-color"
        ) || a.starts_with("--format=")
            || a.starts_with("--sort=")
            || a.starts_with("--contains=")
            || a.starts_with("--merged=")
            || a.starts_with("--no-merged=")
            || a.starts_with("--points-at=")
    })
}

fn classify_command_syntax_only(cmd_name: &str, args: &[&str]) -> SyntaxClass {
    if dangerous_readonly_flag(cmd_name, args).is_some() {
        return SyntaxClass::Other;
    }
    if READ_ONLY_COMMANDS.contains(&cmd_name) {
        return SyntaxClass::ReadOnly;
    }
    match cmd_name {
        "find" => {
            if args.iter().any(|a| is_find_dangerous_flag(a)) {
                SyntaxClass::Other
            } else {
                SyntaxClass::ReadOnly
            }
        }
        // GNU sed scripts can execute commands (`e`) and write files (`w`/`W`),
        // and `--in-place=SUFFIX` edits files; treat all sed as non-read-only.
        "sed" => SyntaxClass::Other,
        "git" => match first_non_flag(args) {
            Some("grep") => {
                if args
                    .iter()
                    .any(|a| *a == "--output" || a.starts_with("--output="))
                    || git_grep_pager_flag(args).is_some()
                {
                    SyntaxClass::Other
                } else {
                    SyntaxClass::ReadOnly
                }
            }
            Some(
                "status" | "log" | "diff" | "show" | "fetch" | "rev-parse" | "ls-files" | "ls-tree"
                | "blame" | "shortlog" | "describe",
            ) => {
                if args
                    .iter()
                    .any(|a| *a == "--output" || a.starts_with("--output="))
                {
                    SyntaxClass::Other
                } else {
                    SyntaxClass::ReadOnly
                }
            }
            Some("branch") => {
                if git_branch_is_readonly(args) {
                    SyntaxClass::ReadOnly
                } else {
                    SyntaxClass::Other
                }
            }
            _ => SyntaxClass::Other,
        },
        "cargo" => match first_non_flag(args) {
            Some("metadata" | "tree" | "verify-project" | "version" | "help") => {
                SyntaxClass::ReadOnly
            }
            _ => SyntaxClass::Other,
        },
        "go" => match first_non_flag(args) {
            Some("vet" | "list" | "version" | "doc" | "env") => SyntaxClass::ReadOnly,
            _ => SyntaxClass::Other,
        },
        "npm" | "pnpm" | "yarn" | "bun" => match first_non_flag(args) {
            Some("list" | "ls" | "view" | "info" | "outdated") => SyntaxClass::ReadOnly,
            _ => SyntaxClass::Other,
        },
        _ => SyntaxClass::Other,
    }
}

fn classify_command(
    cmd_name: &str,
    args: &[&str],
    workspace_root: &Path,
    lease: &CapabilityLease,
) -> SegmentClass {
    if let Some(reason) = dangerous_readonly_flag(cmd_name, args) {
        return SegmentClass::RequireApproval(reason);
    }
    if READ_ONLY_COMMANDS.contains(&cmd_name) {
        return SegmentClass::ReadOnly;
    }

    match cmd_name {
        "find" => {
            if let Some(flag) = args.iter().find(|a| is_find_dangerous_flag(a)) {
                return SegmentClass::RequireApproval(format!(
                    "`find {flag}` can mutate or execute arbitrary commands"
                ));
            }
            SegmentClass::ReadOnly
        }
        // GNU sed can execute arbitrary commands (`e`) and write files (`w`/`W`),
        // including under `-i`/`--in-place=SUFFIX`; require approval for every sed.
        "sed" => SegmentClass::RequireApproval("`sed` requires approval".to_owned()),
        "git" => classify_git(args, workspace_root),
        "cargo" => classify_cargo(args, workspace_root),
        "go" => match first_non_flag(args) {
            Some("test" | "build" | "fmt" | "generate" | "mod") => {
                SegmentClass::Mutation(vec![canonical_or_lexical(workspace_root)])
            }
            Some("vet" | "list" | "version" | "doc" | "env") => SegmentClass::ReadOnly,
            Some(sub) => SegmentClass::RequireApproval(format!("`go {sub}` requires approval")),
            None => SegmentClass::ReadOnly,
        },
        "npm" | "pnpm" | "yarn" | "bun" => classify_node_pm(cmd_name, args, workspace_root),
        "rustc" | "pytest" | "py.test" | "vitest" | "jest" | "mocha" | "ctest" | "make" => {
            SegmentClass::Mutation(vec![canonical_or_lexical(workspace_root)])
        }
        "python" | "python3" => {
            if args
                .windows(2)
                .any(|w| w[0] == "-m" && matches!(w[1], "pytest" | "unittest"))
            {
                SegmentClass::Mutation(vec![canonical_or_lexical(workspace_root)])
            } else if args.contains(&"-c") {
                SegmentClass::RequireApproval(format!("`{cmd_name} -c` executes inline code"))
            } else {
                SegmentClass::RequireApproval(format!("`{cmd_name}` requires approval"))
            }
        }
        "touch" | "mkdir" | "rmdir" | "cp" | "mv" | "ln" | "tee" | "truncate" | "chmod" => {
            let paths = collect_path_args(args, workspace_root);
            if paths.is_empty() {
                return SegmentClass::RequireApproval(format!(
                    "`{cmd_name}` without target paths requires approval"
                ));
            }
            for p in &paths {
                if !lease_allows_write(lease, p) {
                    return SegmentClass::Deny(format!(
                        "`{cmd_name}` target `{}` is outside writable roots",
                        p.display()
                    ));
                }
            }
            SegmentClass::Mutation(paths)
        }
        "rm" => {
            let paths = collect_path_args(args, workspace_root);
            if paths.is_empty() {
                return SegmentClass::Deny("`rm` without explicit workspace path".to_owned());
            }
            let ws_canon = canonical_or_lexical(workspace_root);
            for p in &paths {
                if *p == Path::new("/") || *p == ws_canon {
                    return SegmentClass::Deny(format!(
                        "refusing destructive `rm` on `{}`",
                        p.display()
                    ));
                }
                if !lease_allows_write(lease, p) {
                    return SegmentClass::Deny(format!(
                        "`rm` target `{}` is outside writable roots",
                        p.display()
                    ));
                }
            }
            if has_recursive_rm_flag(args) {
                return SegmentClass::RequireApproval(
                    "recursive `rm` requires explicit approval".to_owned(),
                );
            }
            SegmentClass::Mutation(paths)
        }
        _ => SegmentClass::RequireApproval(format!(
            "unrecognized command `{cmd_name}` requires approval"
        )),
    }
}

fn has_recursive_rm_flag(args: &[&str]) -> bool {
    for arg in args {
        if *arg == "--" {
            break;
        }
        if *arg == "--recursive" {
            return true;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains(['r', 'R']) {
            return true;
        }
    }
    false
}

fn git_has_output_flag(args: &[&str]) -> bool {
    args.iter()
        .any(|a| *a == "--output" || a.starts_with("--output="))
}

fn classify_git(args: &[&str], workspace_root: &Path) -> SegmentClass {
    let ws_canon = canonical_or_lexical(workspace_root);
    match first_non_flag(args) {
        Some("grep") => {
            if let Some(flag) = git_grep_pager_flag(args) {
                SegmentClass::RequireApproval(format!(
                    "`git grep {flag}` can execute arbitrary programs and requires approval"
                ))
            } else if git_has_output_flag(args) {
                SegmentClass::RequireApproval(
                    "`git ... --output` can write files and requires approval".to_owned(),
                )
            } else {
                SegmentClass::ReadOnly
            }
        }
        Some(
            "status" | "log" | "diff" | "show" | "fetch" | "rev-parse" | "ls-files" | "ls-tree"
            | "blame" | "shortlog" | "describe",
        ) => {
            if git_has_output_flag(args) {
                SegmentClass::RequireApproval(
                    "`git ... --output` can write files and requires approval".to_owned(),
                )
            } else {
                SegmentClass::ReadOnly
            }
        }
        Some("branch") => {
            if git_branch_is_readonly(args) {
                SegmentClass::ReadOnly
            } else {
                SegmentClass::Mutation(vec![ws_canon])
            }
        }
        Some("reset") => {
            if args.contains(&"--hard") {
                SegmentClass::RequireApproval(
                    "`git reset --hard` discards uncommitted changes and requires approval"
                        .to_owned(),
                )
            } else {
                SegmentClass::Mutation(vec![ws_canon])
            }
        }
        Some("checkout") => {
            if args.contains(&"--") {
                SegmentClass::RequireApproval(
                    "`git checkout --` discards working tree changes and requires approval"
                        .to_owned(),
                )
            } else {
                SegmentClass::Mutation(vec![ws_canon])
            }
        }
        Some("clean") => {
            if args.iter().any(|a| {
                *a == "--force" || (a.starts_with('-') && !a.starts_with("--") && a.contains('f'))
            }) {
                SegmentClass::RequireApproval(
                    "`git clean` deletes untracked files and requires approval".to_owned(),
                )
            } else {
                SegmentClass::RequireApproval("`git clean` requires approval".to_owned())
            }
        }
        Some(
            "add" | "commit" | "switch" | "restore" | "rm" | "mv" | "stash" | "merge" | "rebase"
            | "cherry-pick" | "init",
        ) => SegmentClass::Mutation(vec![ws_canon]),
        Some("config") => {
            SegmentClass::RequireApproval("`git config` requires approval".to_owned())
        }
        Some(sub) => SegmentClass::RequireApproval(format!("`git {sub}` requires approval")),
        None => SegmentClass::ReadOnly,
    }
}

fn classify_cargo(args: &[&str], workspace_root: &Path) -> SegmentClass {
    match first_non_flag(args) {
        Some(
            "test" | "nextest" | "check" | "clippy" | "doc" | "build" | "fmt" | "fix" | "bench"
            | "clean" | "generate-lockfile" | "update",
        ) => SegmentClass::Mutation(vec![canonical_or_lexical(workspace_root)]),
        Some("metadata" | "tree" | "verify-project" | "version" | "help") | None => {
            SegmentClass::ReadOnly
        }
        Some(sub) => SegmentClass::RequireApproval(format!("`cargo {sub}` requires approval")),
    }
}

fn classify_node_pm(pm: &str, args: &[&str], workspace_root: &Path) -> SegmentClass {
    let ws_canon = canonical_or_lexical(workspace_root);
    match first_non_flag(args) {
        Some("list" | "ls" | "view" | "info" | "outdated") => SegmentClass::ReadOnly,
        Some("test") => SegmentClass::Mutation(vec![ws_canon]),
        Some("run") => {
            let mut non_flags = args.iter().copied().filter(|a| !a.starts_with('-'));
            let _ = non_flags.next(); // "run"
            match non_flags.next() {
                Some("test" | "lint" | "check" | "typecheck" | "build" | "fmt" | "format") => {
                    SegmentClass::Mutation(vec![ws_canon])
                }
                Some(script) => {
                    SegmentClass::RequireApproval(format!("`{pm} run {script}` requires approval"))
                }
                None => SegmentClass::ReadOnly,
            }
        }
        Some("build" | "fmt") => SegmentClass::Mutation(vec![ws_canon]),
        Some(sub) => SegmentClass::RequireApproval(format!("`{pm} {sub}` requires approval")),
        None => SegmentClass::ReadOnly,
    }
}

fn first_non_flag<'a>(args: &'a [&'a str]) -> Option<&'a str> {
    args.iter().copied().find(|a| !a.starts_with('-'))
}

fn collect_path_args(args: &[&str], workspace_root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut after_double_dash = false;
    for arg in args {
        if *arg == "--" && !after_double_dash {
            after_double_dash = true;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            continue;
        }
        out.push(resolve_against_workspace(arg, workspace_root));
    }
    out
}

fn push_unique_path(paths: &mut Vec<PathBuf>, p: PathBuf) {
    if !paths.contains(&p) {
        paths.push(p);
    }
}

fn cmd_base_name(cmd: &str) -> &str {
    Path::new(cmd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd)
}

fn is_dev_null(target: &str) -> bool {
    target == "/dev/null"
}

fn check_arg_safety(
    arg: &str,
    workspace_root: &Path,
    for_write: bool,
    lease: &CapabilityLease,
) -> Option<String> {
    if let Some((_, rhs)) = arg.split_once('=')
        && arg.starts_with('-')
    {
        return check_token_path_safety(rhs, workspace_root, for_write, lease);
    }
    check_token_path_safety(arg, workspace_root, for_write, lease)
}

fn check_token_path_safety(
    token: &str,
    workspace_root: &Path,
    for_write: bool,
    lease: &CapabilityLease,
) -> Option<String> {
    if token.is_empty() || is_dev_null(token) {
        return None;
    }

    if token.starts_with('~') {
        return Some(format!(
            "home-directory path reference `{token}` is forbidden"
        ));
    }

    if has_protected_subpath(token) {
        return Some(format!("access to protected path `{token}` is forbidden"));
    }

    let ws_norm = canonical_or_lexical(workspace_root);
    let resolved = resolve_against_workspace(token, &ws_norm);
    if !resolved.starts_with(&ws_norm) {
        return Some(format!(
            "path `{token}` escapes workspace root `{}`",
            workspace_root.display()
        ));
    }

    let rel = resolved.strip_prefix(&ws_norm).unwrap_or(&resolved);
    if is_protected_path(rel) {
        return Some(format!("access to protected path `{token}` is forbidden"));
    }

    if for_write && !lease_allows_write(lease, &resolved) {
        return Some(format!(
            "write target `{token}` is outside lease writable roots"
        ));
    }

    None
}

fn lease_allows_write(lease: &CapabilityLease, path: &Path) -> bool {
    if lease.writable_roots.is_empty() {
        return false;
    }
    let resolved = resolve_path_preserving_tail(path);
    lease
        .writable_roots
        .iter()
        .any(|root| resolved.starts_with(canonical_or_lexical(root)))
}

const PROTECTED_DIR_NAMES: &[&str] = &[".git", ".ssh", ".aws", ".gnupg", ".kube", ".vikram"];

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

fn shell_glob_matches(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    glob_match_from(&pat, 0, &txt, 0)
}

fn glob_match_from(pat: &[char], pi: usize, txt: &[char], ti: usize) -> bool {
    if pi == pat.len() {
        return ti == txt.len();
    }
    match pat[pi] {
        '*' => {
            let mut next = pi + 1;
            while next < pat.len() && pat[next] == '*' {
                next += 1;
            }
            if next == pat.len() {
                return true;
            }
            (ti..=txt.len()).any(|k| glob_match_from(pat, next, txt, k))
        }
        '?' => ti < txt.len() && glob_match_from(pat, pi + 1, txt, ti + 1),
        '[' => match parse_glob_class(pat, pi) {
            Some((end, matched)) => {
                ti < txt.len() && matched(txt[ti]) && glob_match_from(pat, end, txt, ti + 1)
            }
            None => ti < txt.len() && txt[ti] == '[' && glob_match_from(pat, pi + 1, txt, ti + 1),
        },
        c => ti < txt.len() && txt[ti] == c && glob_match_from(pat, pi + 1, txt, ti + 1),
    }
}

type GlobClassMatcher = Box<dyn Fn(char) -> bool>;

fn parse_glob_class(pat: &[char], start: usize) -> Option<(usize, GlobClassMatcher)> {
    let mut i = start + 1;
    let mut negate = false;
    if i < pat.len() && (pat[i] == '!' || pat[i] == '^') {
        negate = true;
        i += 1;
    }
    let class_start = i;
    let mut ranges: Vec<(char, char)> = Vec::new();
    let mut literals: Vec<char> = Vec::new();
    if i < pat.len() && pat[i] == ']' {
        literals.push(']');
        i += 1;
    }
    while i < pat.len() && pat[i] != ']' {
        if i + 2 < pat.len() && pat[i + 1] == '-' && pat[i + 2] != ']' {
            ranges.push((pat[i], pat[i + 2]));
            i += 3;
        } else {
            literals.push(pat[i]);
            i += 1;
        }
    }
    if i >= pat.len() || i == class_start {
        return None;
    }
    let end = i + 1;
    Some((
        end,
        Box::new(move |c: char| {
            let hit = literals.contains(&c) || ranges.iter().any(|(a, b)| c >= *a && c <= *b);
            hit != negate
        }),
    ))
}

fn component_matches_pattern(pattern: &str, candidate: &str) -> bool {
    if has_glob_meta(pattern) {
        shell_glob_matches(pattern, candidate)
    } else {
        pattern == candidate
    }
}

fn has_protected_subpath(token: &str) -> bool {
    let normalized = token.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();

    for part in &parts {
        if *part == ".env" || part.starts_with(".env.") {
            return true;
        }
        // Glob components that can match protected names are treated as protected.
        // We only apply this to dot-prefixed or dot-hiding glob forms to avoid
        // false positives on broad wildcards like `*` / `*.rs` while still
        // catching `.env*`, `.e?v`, `[.]env`, `.?env`, `.git/hook*`, etc.
        if has_glob_meta(part)
            && (part.starts_with('.')
                || part.starts_with('[')
                || part.starts_with('?')
                || part.starts_with("\\."))
            && (shell_glob_matches(part, ".env")
                || PROTECTED_DIR_NAMES
                    .iter()
                    .any(|name| shell_glob_matches(part, name)))
        {
            return true;
        }
    }

    for protected in PROTECTED_SUBPATHS {
        let prot_parts: Vec<&str> = protected.split('/').collect();
        if parts.len() >= prot_parts.len()
            && parts.windows(prot_parts.len()).any(|w| {
                w.iter()
                    .zip(prot_parts.iter())
                    .all(|(part, prot)| component_matches_pattern(part, prot))
            })
        {
            return true;
        }
    }

    false
}

const MAX_SYMLINK_DEPTH: usize = 40;

fn resolve_against_workspace(token: &str, workspace_root: &Path) -> PathBuf {
    let ws_canon = canonical_or_lexical(workspace_root);
    let raw = Path::new(token);
    let base = if raw.is_absolute() {
        PathBuf::new()
    } else {
        ws_canon
    };
    resolve_components_following_symlinks(base, raw, 0)
        .unwrap_or_else(|| PathBuf::from("/__symlink_loop__"))
}

fn resolve_path_preserving_tail(path: &Path) -> PathBuf {
    if path.is_absolute() {
        resolve_components_following_symlinks(PathBuf::new(), path, 0)
            .unwrap_or_else(|| lexical_normalize(path))
    } else {
        canonical_or_lexical(path)
    }
}

fn resolve_components_following_symlinks(
    mut cur: PathBuf,
    path: &Path,
    depth: usize,
) -> Option<PathBuf> {
    if depth > MAX_SYMLINK_DEPTH {
        return None;
    }
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur = PathBuf::from(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !cur.pop() && !cur.is_absolute() {
                    cur.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(name) => {
                cur.push(name);
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        if let Ok(target) = std::fs::read_link(&cur) {
                            let next_base = if target.is_absolute() {
                                PathBuf::new()
                            } else {
                                cur.pop();
                                cur
                            };
                            cur = resolve_components_following_symlinks(
                                next_base,
                                &target,
                                depth + 1,
                            )?;
                        }
                    } else if let Ok(canon) = std::fs::canonicalize(&cur) {
                        cur = canon;
                    }
                }
            }
        }
    }
    Some(lexical_normalize(&cur))
}

fn canonical_or_lexical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn lex_commands(input: &str) -> LexOutcome {
    if input.contains('\0') {
        return LexOutcome::Deny("NUL byte in command is forbidden".to_owned());
    }

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut commands = Vec::new();
    let mut current = SimpleCommand {
        preceding_op: SepOp::None,
        assignments: Vec::new(),
        words: Vec::new(),
        redirections: Vec::new(),
    };
    let mut pending_redir: Option<(bool, bool)> = None; // (is_write, is_fd_dup_candidate)

    while i < len {
        // Skip horizontal whitespace.
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= len {
            break;
        }

        let b = bytes[i];

        // Comments: `#` at start of token.
        if b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Newline acts as `;` statement separator.
        if b == b'\n' || b == b'\r' {
            i += 1;
            if pending_redir.is_some() {
                return LexOutcome::Deny("missing redirection target before newline".to_owned());
            }
            if !current.words.is_empty()
                || !current.assignments.is_empty()
                || !current.redirections.is_empty()
            {
                commands.push(current);
                current = SimpleCommand {
                    preceding_op: SepOp::Semi,
                    assignments: Vec::new(),
                    words: Vec::new(),
                    redirections: Vec::new(),
                };
            }
            continue;
        }

        // Subshells, process substitution, brace groups.
        if b == b'(' {
            return LexOutcome::Deny("subshell `(...)` is not allowed".to_owned());
        }
        if b == b')' {
            return LexOutcome::Deny("unexpected `)` in command".to_owned());
        }
        if b == b'{' && (i + 1 >= len || bytes[i + 1].is_ascii_whitespace()) {
            return LexOutcome::Deny("brace group `{ ... }` is not allowed".to_owned());
        }

        // Process substitutions `<(...)` / `>(...)` and heredocs `<<`.
        if (b == b'<' || b == b'>') && i + 1 < len && bytes[i + 1] == b'(' {
            return LexOutcome::Deny(
                "process substitution `<(...)` / `>(...)` is not allowed".to_owned(),
            );
        }

        // Command separator operators: `&&`, `||`, `|&`, `|`, `;`, `&`.
        if b == b';' {
            if i + 1 < len && bytes[i + 1] == b';' {
                return LexOutcome::Deny("case clause `;;` is not allowed".to_owned());
            }
            if pending_redir.is_some() {
                return LexOutcome::Deny("missing redirection target before `;`".to_owned());
            }
            if current.words.is_empty()
                && current.assignments.is_empty()
                && current.redirections.is_empty()
            {
                return LexOutcome::Deny("empty command before `;`".to_owned());
            }
            commands.push(current);
            current = SimpleCommand {
                preceding_op: SepOp::Semi,
                assignments: Vec::new(),
                words: Vec::new(),
                redirections: Vec::new(),
            };
            i += 1;
            continue;
        }

        if b == b'|' {
            if pending_redir.is_some() {
                return LexOutcome::Deny("missing redirection target before `|`".to_owned());
            }
            if current.words.is_empty()
                && current.assignments.is_empty()
                && current.redirections.is_empty()
            {
                return LexOutcome::Deny("empty command before `|`".to_owned());
            }
            let op = if i + 1 < len && bytes[i + 1] == b'|' {
                i += 2;
                SepOp::Or
            } else if i + 1 < len && bytes[i + 1] == b'&' {
                i += 2;
                SepOp::Pipe
            } else {
                i += 1;
                SepOp::Pipe
            };
            commands.push(current);
            current = SimpleCommand {
                preceding_op: op,
                assignments: Vec::new(),
                words: Vec::new(),
                redirections: Vec::new(),
            };
            continue;
        }

        if b == b'&' {
            if i + 1 < len && bytes[i + 1] == b'&' {
                if pending_redir.is_some() {
                    return LexOutcome::Deny("missing redirection target before `&&`".to_owned());
                }
                if current.words.is_empty()
                    && current.assignments.is_empty()
                    && current.redirections.is_empty()
                {
                    return LexOutcome::Deny("empty command before `&&`".to_owned());
                }
                commands.push(current);
                current = SimpleCommand {
                    preceding_op: SepOp::And,
                    assignments: Vec::new(),
                    words: Vec::new(),
                    redirections: Vec::new(),
                };
                i += 2;
                continue;
            }
            if i + 1 < len && bytes[i + 1] == b'>' {
                // `&>` or `&>>`
                if pending_redir.is_some() {
                    return LexOutcome::Deny("unexpected nested redirection".to_owned());
                }
                i += 2;
                if i < len && bytes[i] == b'>' {
                    i += 1;
                }
                pending_redir = Some((true, false));
                continue;
            }
            return LexOutcome::Deny("background operator `&` is not allowed".to_owned());
        }

        // Redirections: `<`, `>`, `>>`, `>|`, `1>`, `2>`, `2>>`, `<>`, `>&`, `<&`, `<<`, `<<<`.
        if let Some((consumed, is_write, is_fd_dup, heredoc)) = try_parse_redir_op(bytes, i) {
            if heredoc {
                return LexOutcome::RequireApproval(
                    "heredoc/herestring `<<` / `<<<` requires approval".to_owned(),
                );
            }
            if pending_redir.is_some() {
                return LexOutcome::Deny("unexpected consecutive redirection operator".to_owned());
            }
            i += consumed;
            pending_redir = Some((is_write, is_fd_dup));
            continue;
        }

        // Parse a shell word (handling quotes, escapes, substitutions).
        let (word, next_i) = match parse_word(input, i) {
            Ok(res) => res,
            Err(outcome) => return outcome,
        };
        i = next_i;

        if let Some((is_write, can_be_fd_dup)) = pending_redir.take() {
            let is_fd_dup = can_be_fd_dup && is_fd_spec(&word.text);
            current.redirections.push(Redirection {
                is_write,
                has_param_expansion: word.has_param_expansion,
                has_glob_in_cmd: word.has_glob_in_cmd,
                target: word.text,
                is_fd_dup,
            });
            continue;
        }

        if current.words.is_empty()
            && !word.has_param_expansion
            && let Some((key, val)) = parse_env_assignment(&word.text)
        {
            current.assignments.push((key, val));
            continue;
        }

        current.words.push(word);
    }

    if pending_redir.is_some() {
        return LexOutcome::Deny("trailing redirection without target".to_owned());
    }

    if !current.words.is_empty()
        || !current.assignments.is_empty()
        || !current.redirections.is_empty()
    {
        commands.push(current);
    } else if current.preceding_op != SepOp::None {
        return LexOutcome::Deny("trailing operator without following command".to_owned());
    }

    LexOutcome::Commands(commands)
}

fn try_parse_redir_op(bytes: &[u8], i: usize) -> Option<(usize, bool, bool, bool)> {
    let len = bytes.len();
    let mut pos = i;
    // Optional single-digit fd prefix (0/1/2) immediately preceding `<` or `>`.
    if pos < len
        && bytes[pos].is_ascii_digit()
        && pos + 1 < len
        && matches!(bytes[pos + 1], b'<' | b'>')
    {
        pos += 1;
    } else if pos < len && !matches!(bytes[pos], b'<' | b'>') {
        return None;
    }
    if pos >= len {
        return None;
    }

    match bytes[pos] {
        b'>' => {
            pos += 1;
            if pos < len && matches!(bytes[pos], b'>' | b'|') {
                pos += 1;
                Some((pos - i, true, false, false))
            } else if pos < len && bytes[pos] == b'&' {
                pos += 1;
                Some((pos - i, true, true, false))
            } else {
                Some((pos - i, true, false, false))
            }
        }
        b'<' => {
            pos += 1;
            if pos < len && bytes[pos] == b'<' {
                Some((pos + 1 - i, false, false, true))
            } else if pos < len && bytes[pos] == b'>' {
                pos += 1;
                Some((pos - i, true, false, false))
            } else if pos < len && bytes[pos] == b'&' {
                pos += 1;
                Some((pos - i, false, true, false))
            } else {
                Some((pos - i, false, false, false))
            }
        }
        _ => None,
    }
}

fn is_fd_spec(s: &str) -> bool {
    s == "-" || (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_env_assignment(word: &str) -> Option<(String, String)> {
    let (key, val) = word.split_once('=')?;
    if key.is_empty() {
        return None;
    }
    let mut chars = key.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((key.to_owned(), val.to_owned()))
}

fn parse_word(input: &str, start: usize) -> Result<(WordToken, usize), LexOutcome> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut text = String::new();
    let mut has_param_expansion = false;
    let mut has_glob_in_cmd = false;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() || matches!(b, b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')') {
            break;
        }

        match b {
            b'\'' => {
                i += 1;
                let quote_start = i;
                while i < len && bytes[i] != b'\'' {
                    i += 1;
                }
                if i >= len {
                    return Err(LexOutcome::Deny("unclosed single quote".to_owned()));
                }
                text.push_str(&input[quote_start..i]);
                i += 1;
            }
            b'"' => {
                i += 1;
                while i < len && bytes[i] != b'"' {
                    match bytes[i] {
                        b'\\' => {
                            i += 1;
                            if i >= len {
                                return Err(LexOutcome::Deny(
                                    "trailing backslash inside double quote".to_owned(),
                                ));
                            }
                            let ch = input[i..].chars().next().unwrap_or('\\');
                            text.push(ch);
                            i += ch.len_utf8();
                        }
                        b'`' => {
                            return Err(LexOutcome::Deny(
                                "backtick command substitution is not allowed".to_owned(),
                            ));
                        }
                        b'$' => {
                            if i + 1 < len && bytes[i + 1] == b'(' {
                                return Err(LexOutcome::Deny(
                                    "command substitution `$(...)` is not allowed".to_owned(),
                                ));
                            }
                            if i + 1 < len && bytes[i + 1] == b'{' {
                                return Err(LexOutcome::Deny(
                                    "braced parameter expansion `${...}` is not allowed".to_owned(),
                                ));
                            }
                            has_param_expansion = true;
                            text.push('$');
                            i += 1;
                        }
                        _ => {
                            let ch = input[i..].chars().next().unwrap_or(' ');
                            text.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                }
                if i >= len {
                    return Err(LexOutcome::Deny("unclosed double quote".to_owned()));
                }
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= len {
                    return Err(LexOutcome::Deny("trailing escape backslash".to_owned()));
                }
                let ch = input[i..].chars().next().unwrap_or('\\');
                text.push(ch);
                i += ch.len_utf8();
            }
            b'`' => {
                return Err(LexOutcome::Deny(
                    "backtick command substitution is not allowed".to_owned(),
                ));
            }
            b'$' => {
                if i + 1 < len && bytes[i + 1] == b'(' {
                    return Err(LexOutcome::Deny(
                        "command substitution `$(...)` is not allowed".to_owned(),
                    ));
                }
                if i + 1 < len && bytes[i + 1] == b'{' {
                    return Err(LexOutcome::Deny(
                        "braced parameter expansion `${...}` is not allowed".to_owned(),
                    ));
                }
                if i + 1 < len && matches!(bytes[i + 1], b'\'' | b'"') {
                    return Err(LexOutcome::Deny(
                        "ANSI-C / localized quoting `$'...'` is not allowed".to_owned(),
                    ));
                }
                has_param_expansion = true;
                text.push('$');
                i += 1;
            }
            b'*' | b'?' | b'[' => {
                has_glob_in_cmd = true;
                text.push(b as char);
                i += 1;
            }
            _ => {
                let ch = input[i..].chars().next().unwrap_or(' ');
                text.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    Ok((
        WordToken {
            text,
            has_param_expansion,
            has_glob_in_cmd,
        },
        i,
    ))
}
