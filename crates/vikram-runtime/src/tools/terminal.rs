use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, ToolCall, Trust, VikramError};
use vikram_terminals::{DockerBackend, ExecResult, SshBackend, TerminalBackend, TerminalSpec};

use crate::tools::*;
use crate::types::ApprovalPreview;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 120_000;

/// A resolved backend and the target it needs. `image` belongs to docker and `host`/`user` to ssh;
/// exactly one pair is populated, so a call can never build a backend from another's fields.
struct Target {
    backend: String,
    image: Option<String>,
    host: Option<String>,
    user: Option<String>,
}

fn field(args: &Value, key: &str) -> Result<String, VikramError> {
    let value = arg_str(args, key)?;
    if value.trim().is_empty() {
        return Err(VikramError::ProviderRejected(format!(
            "`{key}` must not be empty"
        )));
    }
    Ok(value)
}

fn endpoint(value: &str, key: &str, extra: &[char]) -> Result<(), VikramError> {
    let valid = !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c));
    if valid {
        Ok(())
    } else {
        Err(VikramError::ProviderRejected(format!(
            "`{key}` is not a valid target: `{value}`"
        )))
    }
}

fn target_from(args: &Value) -> Result<Target, VikramError> {
    let backend = field(args, "backend")?;
    match backend.as_str() {
        "docker" => {
            let image = field(args, "image")?;
            endpoint(&image, "image", &['.', '_', '-', ':', '/', '@'])?;
            Ok(Target {
                backend,
                image: Some(image),
                host: None,
                user: None,
            })
        }
        "ssh" => {
            let host = field(args, "host")?;
            endpoint(&host, "host", &['.', '_', '-', ':', '_', '[', ']'])?;
            let user = match args.get("user").and_then(Value::as_str) {
                Some(raw) => {
                    let user = raw.trim();
                    if user.is_empty() {
                        return Err(VikramError::ProviderRejected(
                            "`user` must not be empty".into(),
                        ));
                    }
                    endpoint(user, "user", &['.', '_', '-'])?;
                    Some(user.to_owned())
                }
                None => None,
            };
            Ok(Target {
                backend,
                image: None,
                host: Some(host),
                user,
            })
        }
        other => Err(VikramError::ProviderRejected(format!(
            "unknown backend `{other}`; expected `docker` or `ssh`"
        ))),
    }
}

/// The one target a call runs on, named the way a rule should bind it: `docker:<image>` or
/// `ssh:[user@]<host>`.
fn target_label(target: &Target) -> String {
    match (&target.image, &target.host) {
        (Some(image), _) => format!("docker:{image}"),
        (_, Some(host)) => match &target.user {
            Some(user) => format!("ssh:{user}@{host}"),
            None => format!("ssh:{host}"),
        },
        _ => target.backend.clone(),
    }
}

static DOCKER_PROBED: OnceLock<Result<(), String>> = OnceLock::new();
static SSH_PROBED: OnceLock<Result<(), String>> = OnceLock::new();

fn block_on<F>(future: F) -> Result<F::Output, VikramError>
where
    F: std::future::Future + Send,
    F::Output: Send,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Ok(tokio::task::block_in_place(|| handle.block_on(future)))
        }
        Ok(_) => std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| VikramError::EffectFailed(e.to_string()))?;
                    Ok(runtime.block_on(future))
                })
                .join()
                .map_err(|_| VikramError::EffectFailed("terminal runtime thread panicked".into()))?
        }),
        Err(_) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| VikramError::EffectFailed(e.to_string()))?;
            Ok(runtime.block_on(future))
        }
    }
}

fn probe_backend(backend: &dyn TerminalBackend, name: &str) -> Result<(), String> {
    let spec = TerminalSpec {
        id: format!("{name}-probe"),
        backend: name.to_owned(),
        cwd: None,
        env: BTreeMap::new(),
        cols: 80,
        rows: 24,
    };
    block_on(backend.create(spec))
        .map_err(|e| format!("terminal {name} backend: {e}"))?
        .map_err(|e| format!("terminal {name} backend: {e}"))?;
    Ok(())
}

fn execute_with_probe<B: TerminalBackend>(
    backend: &B,
    cache: &OnceLock<Result<(), String>>,
    name: &str,
    command: &str,
    timeout_ms: u64,
) -> Result<ExecResult, String> {
    cache.get_or_init(|| probe_backend(backend, name)).clone()?;
    let id = format!("{name}-exec");
    block_on(backend.exec(&id, command, timeout_ms))
        .map_err(|e| format!("terminal {name} backend: {e}"))?
        .map_err(|e| format!("terminal {name} backend: {e}"))
}

fn execute(target: &Target, command: &str, timeout_ms: u64) -> Result<ExecResult, String> {
    match (&target.image, &target.host) {
        (Some(image), _) => {
            let backend = DockerBackend::new(image.clone());
            execute_with_probe(
                &backend,
                &DOCKER_PROBED,
                &target.backend,
                command,
                timeout_ms,
            )
        }
        (_, Some(host)) => {
            let backend = SshBackend::new(host.clone(), target.user.clone());
            execute_with_probe(&backend, &SSH_PROBED, &target.backend, command, timeout_ms)
        }
        _ => Err(format!(
            "`{}` backend is not configured; pass `image` for docker or `host` for ssh",
            target.backend
        )),
    }
}

fn render(result: &ExecResult) -> String {
    let mut body = result.stdout.clone();
    let stderr = &result.stderr;
    if !stderr.trim().is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str("[stderr]\n");
        body.push_str(stderr);
    }
    if body.trim().is_empty() {
        body = "(no output)".to_owned();
    }
    body.push_str(&format!("\n[exit {}]", result.exit_code.unwrap_or(-1)));
    body
}

pub(crate) struct TerminalExec;

impl Tool for TerminalExec {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "terminal.exec".into(),
            description:
                "Run one command in a container or on a remote host through the configured terminal backend."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "backend": {
                        "type": "string",
                        "enum": ["docker", "ssh"],
                        "description": "where the command runs"
                    },
                    "command": {
                        "type": "string",
                        "description": "shell command to run on that backend"
                    },
                    "image": {
                        "type": "string",
                        "description": "container image; required when backend is docker"
                    },
                    "host": {
                        "type": "string",
                        "description": "remote host; required when backend is ssh"
                    },
                    "user": {
                        "type": "string",
                        "description": "ssh user; optional, defaults to ssh's own user"
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "description": "wall-clock limit for the command"
                    }
                },
                "required": ["backend", "command"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let target = target_from(args)?;
        let command = field(args, "command")?;
        let side_effect = if looks_destructive(&command) {
            SideEffect::Destructive
        } else {
            SideEffect::ExternalChange
        };
        // The resource binds the target as well as the command — `ssh:host; id`,
        // `docker:image; id` — so a saved allow covers one host/image, not every target a
        // later call names. The `;` makes the label its own segment: a saved prefix rule
        // derives from the label word, while the policy denylist still reads the command
        // segment as the command line it is.
        let resource = format!("{}; {command}", target_label(&target));
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "terminal.exec",
            resource,
            side_effect,
            Trust::Model,
        ))
    }

    fn preview(&self, call: &ToolCall, _ctx: &ToolContext) -> Option<ApprovalPreview> {
        let args = &call.arguments;
        let backend = args.get("backend")?.as_str()?;
        let command = args.get("command")?.as_str()?;
        let target = match backend {
            "docker" => format!("image {}", args.get("image")?.as_str()?),
            "ssh" => match args.get("user").and_then(Value::as_str) {
                Some(user) => format!("{user}@{}", args.get("host")?.as_str()?),
                None => format!("host {}", args.get("host")?.as_str()?),
            },
            _ => backend.to_owned(),
        };
        Some(ApprovalPreview::Body {
            title: format!("terminal.exec ({backend}: {target})"),
            text: format!("$ {command}"),
        })
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let target = match target_from(args) {
            Ok(target) => target,
            Err(error) => {
                return Ok(ToolOutput {
                    content: error.to_string(),
                    ok: false,
                });
            }
        };
        let command = match field(args, "command") {
            Ok(command) => command,
            Err(error) => {
                return Ok(ToolOutput {
                    content: error.to_string(),
                    ok: false,
                });
            }
        };
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
        let result = execute(&target, &command, timeout_ms);
        Ok(match result {
            Ok(result) => ToolOutput {
                content: carried(render(&result), ctx),
                ok: result.exit_code == Some(0),
            },
            Err(error) => ToolOutput {
                content: carried(error, ctx),
                ok: false,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_contracts::Decision;
    use vikram_policy::{MandatoryFloor, Policy, ResourcePattern, Rule};

    fn run(args: Value) -> ToolOutput {
        TerminalExec.run(&args, &ToolContext::default()).unwrap()
    }

    #[test]
    fn unknown_backend_is_a_clean_error() {
        let args = json!({"backend": "telnet", "command": "id"});
        let error = TerminalExec.permission(&args).unwrap_err();
        assert!(
            matches!(error, VikramError::ProviderRejected(ref message) if message.contains("unknown backend")),
            "{error:?}"
        );
        let out = run(args);
        assert!(!out.ok);
        assert!(out.content.contains("unknown backend"), "{}", out.content);
    }

    #[test]
    fn ssh_without_a_host_is_a_clean_error() {
        let args = json!({"backend": "ssh", "command": "id"});
        let error = TerminalExec.permission(&args).unwrap_err();
        assert!(
            matches!(error, VikramError::ToolInput(ref message) if message.contains("host")),
            "{error:?}"
        );
        let out = run(args);
        assert!(!out.ok);
        assert!(out.content.contains("`host`"), "{}", out.content);
    }

    #[test]
    fn docker_without_an_image_is_a_clean_error() {
        let args = json!({"backend": "docker", "command": "id"});
        let error = TerminalExec.permission(&args).unwrap_err();
        assert!(
            matches!(error, VikramError::ToolInput(ref message) if message.contains("image")),
            "{error:?}"
        );
        let out = run(args);
        assert!(!out.ok);
        assert!(out.content.contains("`image`"), "{}", out.content);
    }

    #[test]
    fn a_target_cannot_smuggle_an_ssh_option() {
        let args = json!({"backend": "ssh", "host": "-oProxyCommand=evil", "command": "id"});
        assert!(TerminalExec.permission(&args).is_err());
        let out = run(args);
        assert!(!out.ok);
        assert!(
            out.content.contains("not a valid target"),
            "{}",
            out.content
        );
    }

    #[test]
    fn the_schema_states_what_each_backend_needs() {
        let spec = TerminalExec.spec();
        assert_eq!(spec.name, "terminal.exec");
        assert_eq!(spec.schema["required"], json!(["backend", "command"]));
        assert_eq!(
            spec.schema["properties"]["backend"]["enum"],
            json!(["docker", "ssh"])
        );
        let image = spec.schema["properties"]["image"]["description"]
            .as_str()
            .expect("image description");
        assert!(image.contains("docker"), "{image}");
        let host = spec.schema["properties"]["host"]["description"]
            .as_str()
            .expect("host description");
        assert!(host.contains("ssh"), "{host}");
        assert!(spec.schema["properties"]["user"].is_object());
        assert!(spec.schema["properties"]["timeout_ms"].is_object());
    }

    #[test]
    fn the_tool_goes_through_the_process_execution_permission() {
        let request = TerminalExec
            .permission(&json!({
                "backend": "docker",
                "image": "ubuntu:22.04",
                "command": "id"
            }))
            .unwrap();
        assert_eq!(request.action, ActionKind::Execute);
        assert_eq!(request.verb, "terminal.exec");
        assert_eq!(request.resource, "docker:ubuntu:22.04; id");
        assert_eq!(request.side_effect, SideEffect::ExternalChange);
        let destructive = TerminalExec
            .permission(&json!({
                "backend": "ssh",
                "host": "example.com",
                "command": "rm -rf /"
            }))
            .unwrap();
        assert_eq!(destructive.side_effect, SideEffect::Destructive);
        assert_eq!(destructive.resource, "ssh:example.com; rm -rf /");
    }

    #[test]
    fn the_resource_binds_the_target_not_just_the_command() {
        let ssh = TerminalExec
            .permission(&json!({
                "backend": "ssh",
                "host": "example.com",
                "user": "deploy",
                "command": "id"
            }))
            .unwrap();
        assert_eq!(ssh.resource, "ssh:deploy@example.com; id");

        // The amendment a prompt offers to save derives from the resource's first word, so it
        // must name this target alone — approving `id` on one image must not allow-list the
        // same command on every image or host.
        let request = TerminalExec
            .permission(&json!({
                "backend": "docker",
                "image": "ubuntu:22.04",
                "command": "id"
            }))
            .unwrap();
        let amendment = vikram_contracts::amendment_for(&request);
        assert!(
            amendment.contains("resource=docker:ubuntu:22.04; *"),
            "{amendment}"
        );
        let saved = vikram_policy::parse_amendment(&amendment).expect("amendment parses");
        assert!(saved.resource.matches(&request.resource));
        let other_image = TerminalExec
            .permission(&json!({
                "backend": "docker",
                "image": "alpine:3.19",
                "command": "id"
            }))
            .unwrap();
        assert!(
            !saved.resource.matches(&other_image.resource),
            "a rule saved for ubuntu:22.04 must not cover alpine: {}",
            other_image.resource
        );
        let other_backend = TerminalExec
            .permission(&json!({
                "backend": "ssh",
                "host": "example.com",
                "command": "id"
            }))
            .unwrap();
        assert!(!saved.resource.matches(&other_backend.resource));
    }

    #[test]
    fn a_destructive_remote_command_still_trips_the_denylist() {
        // Binding the target into the resource must not hide the command from the denylist:
        // an allow-anything policy still stops for approval on `rm -rf /`.
        let request = TerminalExec
            .permission(&json!({
                "backend": "ssh",
                "host": "example.com",
                "command": "rm -rf /"
            }))
            .unwrap();
        let allowed = Policy::new(
            vec![Rule::allow(ActionKind::Execute, ResourcePattern::Any)],
            MandatoryFloor::default(),
        );
        assert!(
            matches!(allowed.evaluate(&request), Decision::RequireApproval { .. }),
            "the denylist reads past the target label: {:?}",
            allowed.evaluate(&request)
        );
    }

    #[test]
    fn a_policy_that_denies_process_execution_refuses_the_call() {
        let request = TerminalExec
            .permission(&json!({
                "backend": "ssh",
                "host": "example.com",
                "command": "id"
            }))
            .unwrap();

        assert!(
            matches!(Policy::empty().evaluate(&request), Decision::Deny { .. }),
            "no rule permits process execution"
        );

        let allowed = Policy::new(
            vec![Rule::allow(ActionKind::Execute, ResourcePattern::Any)],
            MandatoryFloor::default(),
        );
        assert!(allowed.evaluate(&request).is_allowed());

        let denied = Policy::new(
            vec![
                Rule::allow(ActionKind::Execute, ResourcePattern::Any),
                Rule::deny(
                    ActionKind::Execute,
                    ResourcePattern::Any,
                    "remote commands are refused here",
                ),
            ],
            MandatoryFloor::default(),
        );
        assert!(matches!(
            denied.evaluate(&request),
            Decision::Deny { reason } if reason.contains("remote commands")
        ));
    }

    struct CountingBackend {
        creates: std::sync::atomic::AtomicUsize,
        execs: std::sync::atomic::AtomicUsize,
    }

    impl TerminalBackend for CountingBackend {
        fn name(&self) -> &'static str {
            "counting"
        }
        fn create<'life0, 'async_trait>(
            &'life0 self,
            spec: TerminalSpec,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = vikram_terminals::Result<String>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.creates
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(spec.id)
            })
        }
        fn exec<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _id: &'life1 str,
            command: &'life2 str,
            _timeout_ms: u64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = vikram_terminals::Result<ExecResult>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.execs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ExecResult {
                    exit_code: Some(0),
                    stdout: format!("ran: {command}"),
                    stderr: String::new(),
                })
            })
        }
        fn write_stdin<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _id: &'life1 str,
            _data: &'life2 [u8],
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = vikram_terminals::Result<()>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
        fn read_output<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _id: &'life1 str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = vikram_terminals::Result<String>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(String::new()) })
        }
        fn resize<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _id: &'life1 str,
            _cols: u16,
            _rows: u16,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = vikram_terminals::Result<()>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
        fn interrupt<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _id: &'life1 str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = vikram_terminals::Result<()>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
        fn status<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _id: &'life1 str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = vikram_terminals::Result<vikram_terminals::TerminalStatus>,
                    > + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(vikram_terminals::TerminalStatus::Exited(0)) })
        }
        fn close<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _id: &'life1 str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = vikram_terminals::Result<()>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
        fn reconnect<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _id: &'life1 str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = vikram_terminals::Result<bool>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(false) })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_on_and_cached_probe_work_inside_multithread_tokio() {
        let backend = CountingBackend {
            creates: std::sync::atomic::AtomicUsize::new(0),
            execs: std::sync::atomic::AtomicUsize::new(0),
        };
        let cache = OnceLock::new();
        let first = execute_with_probe(&backend, &cache, "counting", "echo one", 5_000)
            .expect("first call succeeds without panicking");
        let second = execute_with_probe(&backend, &cache, "counting", "echo two", 5_000)
            .expect("second call succeeds without panicking");
        assert_eq!(first.stdout, "ran: echo one");
        assert_eq!(second.stdout, "ran: echo two");
        assert_eq!(
            backend.creates.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "availability probe runs once and is cached"
        );
        assert_eq!(backend.execs.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn block_on_does_not_panic_inside_current_thread_tokio() {
        let value = block_on(async {
            tokio::task::yield_now().await;
            42usize
        })
        .expect("block_on succeeds on current_thread runtime");
        assert_eq!(value, 42);
    }
}
