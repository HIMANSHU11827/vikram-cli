/// Whether a command string reads as a check: a test, build or compile invocation rather than
/// arbitrary shell work. Token-wise so `git checkout` cannot pass for `check`.
///
/// The whole line's exit status is what the runtime records, so only a line whose last command is
/// the check counts. `cargo test || true` and `cargo test | tail` can exit zero for reasons other
/// than the tests, and `echo hi && cargo test` lets an earlier failure be masked: those are not
/// evidence. The one joining form accepted is a `cd ... &&` prefix chain that ends in the check.
pub(super) fn command_looks_like_check(command: &str) -> bool {
    let operators = shell_control_operators(command);
    if operators.iter().any(|operator| *operator != "&&") {
        return false;
    }
    let segments = shell_segments(command);
    let Some((last, prefix)) = segments.split_last() else {
        return false;
    };
    if prefix.is_empty() {
        return segment_looks_like_check(last);
    }
    prefix.iter().all(|segment| segment_is_cd(segment)) && segment_looks_like_check(last)
}

/// Whether a command string reads as a tree edit: a known file-writing program (`tee`, `cp`,
/// `mv`, `install`, `dd`, `patch`), an in-place `sed`/`perl`, `git apply`, or an unquoted
/// `>`/`>>` redirect to an ordinary file. Conservative by design — a missed edit only loses a
/// nudge, while a false positive would nag over read-only shell work. Redirects to `/dev/null`,
/// `/dev/stderr` and `/dev/stdout` write no file, and a redirect operator inside quotes is text.
pub(super) fn command_looks_like_edit(command: &str) -> bool {
    shell_segments(command)
        .iter()
        .any(|segment| segment_looks_like_edit(segment))
}

fn segment_looks_like_edit(segment: &str) -> bool {
    if segment_has_file_redirect(segment) {
        return true;
    }
    let owned = shell_words(segment);
    let words: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut index = 0;
    loop {
        while index < words.len() && looks_like_env_assignment(words[index]) {
            index += 1;
        }
        let Some(word) = words.get(index) else {
            return false;
        };
        if matches!(
            basename(word),
            "time" | "nohup" | "command" | "exec" | "env" | "sudo"
        ) {
            index += 1;
            continue;
        }
        break;
    }
    let program = basename(words[index]);
    let args = &words[index + 1..];
    match program {
        "tee" | "cp" | "mv" | "install" | "dd" | "patch" => true,
        "sed" | "perl" => args.iter().any(|arg| {
            *arg == "--in-place"
                || (arg.starts_with('-')
                    && !arg.starts_with("--")
                    && arg[1..].chars().any(|c| c == 'i'))
        }),
        "git" => {
            let mut arg_index = 0;
            loop {
                match args.get(arg_index) {
                    Some(arg) if *arg == "-C" || *arg == "-c" => arg_index += 2,
                    Some(arg) if arg.starts_with('-') => arg_index += 1,
                    _ => break,
                }
            }
            args.get(arg_index).is_some_and(|arg| *arg == "apply")
        }
        _ => false,
    }
}

/// Whether a segment redirects output to an ordinary file, honouring quotes so a `>` inside a
/// message argument is not a redirect.
fn segment_has_file_redirect(segment: &str) -> bool {
    let chars: Vec<char> = segment.chars().collect();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '>' => {
                let mut target_index = index + 1;
                if chars.get(target_index) == Some(&'>') {
                    target_index += 1;
                }
                while chars.get(target_index).is_some_and(|c| c.is_whitespace()) {
                    target_index += 1;
                }
                let mut target = String::new();
                if let Some(&q) = chars
                    .get(target_index)
                    .filter(|c| **c == '\'' || **c == '"')
                {
                    target_index += 1;
                    while let Some(&c) = chars.get(target_index) {
                        if c == q {
                            break;
                        }
                        target.push(c);
                        target_index += 1;
                    }
                } else {
                    while let Some(&c) = chars.get(target_index) {
                        if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>') {
                            break;
                        }
                        target.push(c);
                        target_index += 1;
                    }
                }
                if redirect_target_is_file(&target) {
                    return true;
                }
                index = target_index;
                continue;
            }
            None => {}
        }
        index += 1;
    }
    false
}

fn redirect_target_is_file(target: &str) -> bool {
    let target = target.trim();
    if target.is_empty() || target.starts_with('&') || target.starts_with('(') {
        return false;
    }
    let lower = target.to_lowercase();
    !matches!(
        lower.as_str(),
        "/dev/null" | "/dev/stderr" | "/dev/stdout" | "nul"
    ) && !lower.starts_with("/dev/fd/")
}

/// Whether one segment is just a directory change, the only prefix a check may be joined behind.
fn segment_is_cd(segment: &str) -> bool {
    let owned = shell_words(segment);
    let words: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut index = 0;
    while index < words.len() && looks_like_env_assignment(words[index]) {
        index += 1;
    }
    words.get(index).is_some_and(|word| basename(word) == "cd")
}

/// The shell control operators in a command line, with quotes honoured so an operator inside a
/// message argument is not mistaken for a join.
fn shell_control_operators(command: &str) -> Vec<&'static str> {
    let mut operators = Vec::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == ';' || c == '\n' => operators.push(";"),
            None if c == '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                    operators.push("||");
                } else {
                    operators.push("|");
                }
            }
            None if c == '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                    operators.push("&&");
                } else {
                    operators.push("&");
                }
            }
            None => {}
        }
    }
    operators
}

/// Shell control operators split a command line, but only when they are not quoted. A naive
/// split broke `RUSTFLAGS='-D warnings' cargo clippy` into two commands and hid the real program.
fn shell_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                current.push(c);
                if c == q {
                    quote = None;
                }
            }
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                current.push(c);
            }
            None if matches!(c, ';' | '\n' | '&' | '|') => {
                // `&&` and `||` are operators too; consume the second character so the next
                // segment does not start with a stray one.
                if matches!(c, '&' | '|') && chars.peek() == Some(&c) {
                    chars.next();
                }
                segments.push(std::mem::take(&mut current));
            }
            None => current.push(c),
        }
    }
    segments.push(current);
    segments
}

fn segment_looks_like_check(segment: &str) -> bool {
    // Split on whitespace outside quotes, so `RUSTFLAGS='-D warnings'` is one assignment.
    let owned = shell_words(segment);
    let words: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut index = 0;
    // Skip env assignments and transparent wrappers: `RUSTFLAGS=… cargo test`,
    // `env FOO=1 cargo test`, `time cargo test`, `nohup ./gradlew test`.
    loop {
        while index < words.len() && looks_like_env_assignment(words[index]) {
            index += 1;
        }
        let Some(word) = words.get(index) else {
            return false;
        };
        if matches!(
            basename(word),
            "time" | "nohup" | "command" | "exec" | "env"
        ) {
            index += 1;
            continue;
        }
        break;
    }
    let program = basename(words[index]);
    let args = &words[index + 1..];
    let mentions = |names: &[&str]| args.iter().any(|arg| names.contains(arg));
    match program {
        // A test runner is a check by itself.
        "pytest" | "py.test" | "jest" | "vitest" | "mocha" | "rspec" | "phpunit" | "ctest"
        | "nextest" | "tox" | "nox" => true,
        // Bare `make`/`ninja`/`just` build by default; with a target, the target
        // has to name the check.
        "make" | "ninja" | "just" | "task" => {
            args.is_empty()
                || mentions(&[
                    "test", "tests", "check", "lint", "build", "all", "ci", "verify",
                ])
        }
        "cargo" | "go" | "dotnet" | "swift" | "zig" | "mix" | "stack" | "cabal" | "mvn"
        | "gradle" | "gradlew" | "bazel" | "buck" => mentions(&[
            "test", "tests", "check", "clippy", "build", "lint", "verify", "vet", "fmt",
        ]),
        "npm" | "yarn" | "pnpm" | "bun" => mentions(&[
            "test",
            "tests",
            "build",
            "lint",
            "check",
            "typecheck",
            "verify",
        ]),
        "tsc" | "eslint" | "ruff" | "mypy" | "clippy-driver" => true,
        _ => false,
    }
}

/// Split one command segment into words the way a shell would, honouring single and double
/// quotes so an env value with spaces stays attached to its assignment.
fn shell_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in segment.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn looks_like_env_assignment(word: &str) -> bool {
    !word.starts_with('-')
        && word
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && !name.contains('/'))
}
