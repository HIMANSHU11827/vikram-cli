//! Terminal rendering of `vikram-kernel` events for the CLI.

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vikram_kernel::{Event, EventMsg, TokenUsage, TurnOutcome};

/// Prints assistant output on stdout and diagnostics on stderr.
#[derive(Debug, Default, Clone)]
pub struct EventRenderer {
    /// When true, thinking deltas are suppressed entirely.
    pub quiet_thinking: bool,
}

impl EventRenderer {
    pub fn new(quiet_thinking: bool) -> Self {
        Self { quiet_thinking }
    }

    /// Renders one event. Returns `true` when the event terminates a turn.
    pub fn render(&self, event: &Event) -> bool {
        match &event.msg {
            EventMsg::TextDelta { text } => {
                print!("{text}");
                let _ = std::io::stdout().flush();
                false
            }
            EventMsg::ThinkingDelta { text } => {
                if !self.quiet_thinking {
                    eprint!("{}", dim("· "));
                    eprint!("{text}");
                }
                false
            }
            EventMsg::StepStarted { step } => {
                eprintln!("{}", dim(&format!("── step {step} ──")));
                false
            }
            EventMsg::ToolCallStarted {
                tool,
                effect_class,
                summary,
                ..
            } => {
                if let Some(detail) = summary.as_deref().filter(|s| !s.is_empty()) {
                    eprintln!("→ {tool} {detail} {}", dim(&format!("[{effect_class}]")));
                } else {
                    eprintln!("→ {tool} {}", dim(&format!("[{effect_class}]")));
                }
                false
            }
            EventMsg::ToolCallCompleted {
                tool,
                ok,
                duration_ms,
                artifact_uri,
                ..
            } => {
                let mark = if *ok { "✓" } else { "✗" };
                let artifact = artifact_uri
                    .as_deref()
                    .map(|uri| format!(" {}", dim(&format!("→ {uri}"))))
                    .unwrap_or_default();
                eprintln!(
                    "{mark} {tool} {} {duration_ms}ms{artifact}",
                    if *ok { "ok" } else { "failed" }
                );
                false
            }
            EventMsg::ToolCallAborted { tool, reason, .. } => {
                eprintln!("⚠ {tool} aborted: {reason}");
                false
            }
            EventMsg::ApprovalRequested { tool, preview, .. } => {
                eprintln!("🔐 approval required for {tool}: {preview}");
                false
            }
            EventMsg::AskUserRequested {
                request_id,
                question,
                choices,
            } => {
                eprintln!("❓ {question}");
                for (idx, choice) in choices.iter().enumerate() {
                    eprintln!("  {}. {choice}", idx + 1);
                }
                eprintln!(
                    "{}",
                    dim(&format!("reply with: /answer {request_id} <text>"))
                );
                false
            }
            EventMsg::AwakeableSuspended {
                awakeable_id,
                label,
            } => {
                eprintln!("⏸ suspended `{label}` (awakeable {awakeable_id})");
                false
            }
            EventMsg::AwakeableResolved { awakeable_id } => {
                eprintln!("▶ awakeable {awakeable_id} resolved");
                false
            }
            EventMsg::ContextCompacted {
                folded_messages,
                saved_chars,
                ..
            } => {
                eprintln!(
                    "{}",
                    dim(&format!(
                        "compacted {folded_messages} message(s), saved {saved_chars} chars"
                    ))
                );
                false
            }
            EventMsg::CacheBreakDetected { step, .. } => {
                eprintln!("{}", dim(&format!("⚠ prompt-cache break at step {step}")));
                false
            }
            EventMsg::StopVetoed { gate, reason } => {
                eprintln!("⛔ stop vetoed by {gate}: {reason}");
                false
            }
            EventMsg::Error { message } => {
                eprintln!("error: {message}");
                false
            }
            EventMsg::TurnFinished { outcome, usage } => {
                if matches!(outcome, TurnOutcome::Completed) {
                    println!();
                }
                eprintln!("{}", outcome_line(outcome, usage));
                true
            }
            EventMsg::UserPrompt { .. }
            | EventMsg::TurnStarted
            | EventMsg::BeliefUpdated { .. }
            | EventMsg::EntityActivity(_)
            | EventMsg::RegistryChanged { .. }
            | EventMsg::LiveViewportUpdated { .. }
            | EventMsg::LiveViewportClosed
            | EventMsg::AmbientSignalPromoted { .. }
            | EventMsg::TaskUpdated { .. }
            | EventMsg::ReminderDue { .. } => false,
        }
    }
}

fn outcome_line(outcome: &TurnOutcome, usage: &TokenUsage) -> String {
    let label = match outcome {
        TurnOutcome::Completed => "turn completed".to_owned(),
        TurnOutcome::BudgetExhausted { reason } => format!("turn budget exhausted: {reason}"),
        TurnOutcome::Cancelled => "turn cancelled".to_owned(),
        TurnOutcome::Refused => "turn refused by provider policy".to_owned(),
        TurnOutcome::Failed { error } if error.contains("no internet access") => {
            format!("turn failed: {error} (check your internet connection and try again)")
        }
        TurnOutcome::Failed { error } => format!("turn failed: {error}"),
    };
    format!(
        "── {label} | in {} out {} cache_read {} cache_write {} ──",
        usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.cache_write_tokens
    )
}

fn dim(text: &str) -> String {
    if std::io::stderr().is_terminal() {
        // ANSI dim; harmless on non-tty because of the is_terminal guard.
        format!("\u{1b}[2m{text}\u{1b}[0m")
    } else {
        text.to_owned()
    }
}

/// Long-lived background task that renders every event on the bus.
pub struct EventPump {
    pub stop: Arc<AtomicBool>,
    pub handle: Option<tokio::task::JoinHandle<()>>,
}

impl EventPump {
    /// Spawns a renderer for all sessions.
    pub fn spawn(mut rx: tokio::sync::broadcast::Receiver<Event>, renderer: EventRenderer) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_task = Arc::clone(&stop);
        let handle = tokio::spawn(async move {
            loop {
                if stop_task.load(Ordering::Relaxed) {
                    break;
                }
                match rx.recv().await {
                    Ok(event) => {
                        renderer.render(&event);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        eprintln!("warning: event stream lagged, dropped {missed} event(s)");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    /// Stops the renderer and waits for it to finish.
    pub async fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}
