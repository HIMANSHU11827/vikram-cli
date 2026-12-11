//! What rides one request but never becomes transcript: screenshots, image artifacts, and
//! one-turn instructions. Each is handed over exactly once, so an old picture or a spent nudge
//! cannot answer a later question.

use super::*;

/// The line a media-producing tool ends its output with to name the artifact file it wrote. The
/// host reads it back off the committed tool result; the model only ever sees it as text.
pub(super) const IMAGE_ARTIFACT_PREFIX: &str = "IMAGE:";

/// Tools whose `IMAGE:` lines name real files a reply may carry. Anything else — a fetched page,
/// a file's contents — can print the marker but is never honored.
pub(super) const IMAGE_ARTIFACT_TOOLS: &[&str] = &[
    "browser.screenshot",
    "computer.screenshot",
    "computer.read_screen",
];

/// One reply carries at most this many artifacts, each at most this many bytes. A skipped image
/// loses delivery, not the artifact: the file stays in the workspace either way.
const MAX_IMAGE_ARTIFACTS: usize = 4;
pub(super) const MAX_IMAGE_ARTIFACT_BYTES: u64 = 4 * 1024 * 1024;

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// The images the tool results committed since the last assistant message asked the reply to
/// carry. Scanning stops at the previous assistant or user message, so each artifact attaches to
/// exactly one reply and a turn whose commit was refused cannot leak its artifacts into the next.
pub(super) fn pending_image_artifacts(
    inner: &Arc<RuntimeInner>,
    session: &Arc<SessionRuntime>,
) -> Vec<ImageSource> {
    let messages = session.messages();
    let mut names: HashMap<&ToolCallId, &str> = HashMap::new();
    for message in &messages {
        for block in &message.blocks {
            if let Block::ToolCall { call } = block {
                names.insert(&call.id, call.name.as_str());
            }
        }
    }
    let mut artifacts = Vec::new();
    let mut claimed = std::collections::HashSet::new();
    'scan: for message in messages.iter().rev() {
        if matches!(message.role, Role::Assistant | Role::User | Role::System) {
            break;
        }
        for block in &message.blocks {
            let Block::ToolResult {
                call, content, ok, ..
            } = block
            else {
                continue;
            };
            if !*ok
                || !names
                    .get(call)
                    .is_some_and(|name| IMAGE_ARTIFACT_TOOLS.contains(name))
            {
                continue;
            }
            for line in content.lines() {
                let Some(raw) = line.strip_prefix(IMAGE_ARTIFACT_PREFIX) else {
                    continue;
                };
                if let Some(source) = image_artifact(inner, raw.trim(), &mut claimed) {
                    artifacts.push(source);
                    if artifacts.len() >= MAX_IMAGE_ARTIFACTS {
                        break 'scan;
                    }
                }
            }
        }
    }
    artifacts.reverse();
    artifacts
}

/// One `IMAGE:` path as inline image bytes, or `None` when the file is not a real, reasonably
/// sized PNG inside the workspace. The signature check is what keeps a forged marker from
/// turning the reply into a file reader.
fn image_artifact(
    inner: &Arc<RuntimeInner>,
    raw: &str,
    claimed: &mut std::collections::HashSet<std::path::PathBuf>,
) -> Option<ImageSource> {
    let resolved = crate::config::resolve_within(&inner.workspace_root, std::path::Path::new(raw))?;
    if !claimed.insert(resolved.clone()) {
        return None;
    }
    let size = std::fs::metadata(&resolved).ok()?.len();
    if size > MAX_IMAGE_ARTIFACT_BYTES {
        inner.emit(RuntimeEvent::Notice {
            level: NoticeLevel::Warn,
            text: format!(
                "image artifact `{}` is {} bytes, over the {} byte cap; not attached",
                resolved.display(),
                size,
                MAX_IMAGE_ARTIFACT_BYTES
            ),
        });
        return None;
    }
    let bytes = std::fs::read(&resolved).ok()?;
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..PNG_SIGNATURE.len()] != *PNG_SIGNATURE {
        return None;
    }
    Some(ImageSource::data("image/png", base64_encode(&bytes)))
}

/// A screenshot the previous step captured, waiting for the next request to carry it. One per
/// session: the next request answers "what do you see?", it is not a gallery of everything ever
/// shown. `turns_left` bounds how long an undelivered image may linger — a screenshot from three
/// turns ago no longer describes the present.
pub(super) struct PendingScreenshot {
    turn: TurnId,
    pub(super) text: String,
    pub(super) source: ImageSource,
    turns_left: u8,
}

/// An undelivered screenshot expires this many turns after capture. Delivery normally happens on
/// the very next request, so this is the guard against a screenshot that never got one.
const SCREENSHOT_TURNS: u8 = 3;

/// Pixels are the most expensive thing a request can carry, so a screenshot reaches the model only
/// when it is small enough to be read rather than transferred.
pub(super) const MAX_REQUEST_IMAGE_BYTES: u64 = 1_536 * 1024;

fn pending_screenshots() -> &'static Mutex<HashMap<SessionId, PendingScreenshot>> {
    static SHOTS: OnceLock<Mutex<HashMap<SessionId, PendingScreenshot>>> = OnceLock::new();
    SHOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Keep the most recent screenshot a successful allowlisted tool produced, replacing whatever the
/// session was holding: only the newest picture describes the screen the model is being asked
/// about. Bytes over the request cap are never read.
pub(super) fn remember_screenshot(
    inner: &Arc<RuntimeInner>,
    session: &SessionRuntime,
    turn: &TurnId,
    name: &str,
    raw: &str,
) {
    let Some(resolved) =
        crate::config::resolve_within(&inner.workspace_root, std::path::Path::new(raw))
    else {
        return;
    };
    let Some(size) = std::fs::metadata(&resolved).map(|meta| meta.len()).ok() else {
        return;
    };
    if size > MAX_REQUEST_IMAGE_BYTES {
        inner.emit(RuntimeEvent::Notice {
            level: NoticeLevel::Warn,
            text: format!(
                "screenshot `{}` is {} bytes, over the {} byte request cap; not attached as an image",
                resolved.display(),
                size,
                MAX_REQUEST_IMAGE_BYTES
            ),
        });
        return;
    }
    let Some(source) = image_artifact(inner, raw, &mut std::collections::HashSet::new()) else {
        return;
    };
    let text = format!(
        "Screenshot captured by `{name}` on the previous step: {}",
        resolved.display()
    );
    pending_screenshots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            session.id.clone(),
            PendingScreenshot {
                turn: turn.clone(),
                text,
                source,
                turns_left: SCREENSHOT_TURNS,
            },
        );
}

/// Take a session's pending screenshot, if any. The image is handed over exactly once: an old
/// picture must not keep answering questions about the present.
pub(super) fn take_pending_screenshot(
    session: &SessionId,
    turn: &TurnId,
) -> Option<PendingScreenshot> {
    let mut shots = pending_screenshots()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let expired = {
        let pending = shots.get_mut(session)?;
        if &pending.turn != turn {
            pending.turns_left = pending.turns_left.saturating_sub(1);
            pending.turn = turn.clone();
        }
        pending.turns_left == 0
    };
    let pending = shots.remove(session)?;
    (!expired).then_some(pending)
}

/// An instruction the host wants the model to read on exactly one request and then forget. It is
/// deliberately *not* pushed into the session transcript: a persisted `Role::System` message is
/// replayed into every later request — on Anthropic it is hoisted into the top-level `system`
/// field — so a one-turn instruction would become permanent system context. Queued instructions
/// ride the next `CompletionRequest` only; the turn journals a status record of the nudge, which
/// transcript replay ignores, keeping the instruction ephemeral without losing the audit trail.
struct PendingInstructions {
    turn: TurnId,
    messages: Vec<Message>,
}

fn pending_instructions() -> &'static Mutex<HashMap<SessionId, PendingInstructions>> {
    static PENDING: OnceLock<Mutex<HashMap<SessionId, PendingInstructions>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn queue_instruction(session: &SessionId, turn: &TurnId, message: Message) {
    let mut pending = pending_instructions()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = pending
        .entry(session.clone())
        .or_insert_with(|| PendingInstructions {
            turn: turn.clone(),
            messages: Vec::new(),
        });
    // A queue left behind by an earlier turn is stale: its forcing round is gone, so the new
    // instruction replaces it rather than answering a question nobody is still asking.
    if entry.turn != *turn {
        entry.turn = turn.clone();
        entry.messages.clear();
    }
    entry.messages.push(message);
}

/// Take a session's queued instructions for this turn. They are handed over exactly once; an entry
/// stamped by a different turn belonged to a turn that is over, so it is dropped with them.
pub(super) fn take_instructions(session: &SessionId, turn: &TurnId) -> Vec<Message> {
    let mut pending = pending_instructions()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match pending.remove(session) {
        Some(entry) if entry.turn == *turn => entry.messages,
        _ => Vec::new(),
    }
}

/// Model families documented to accept image input. Deliberately a positive list: a model not
/// named here is assumed blind, because bytes sent to a text-only endpoint fail the whole turn
/// while a sentence about the screenshot costs one line. Matched like
/// [`crate::context_engine::ModelLimits::lookup`], by the last `/`-segment and as a prefix.
pub(super) fn model_sees_images(model: &str) -> bool {
    const VISION: &[&str] = &[
        "gpt-4o",
        "gpt-4.1",
        "gpt-4-turbo",
        "gpt-4-vision",
        "gpt-5",
        "o3",
        "o4-mini",
        "claude-3",
        "claude-4",
        "claude-opus",
        "claude-sonnet",
        "claude-haiku",
        "gemini-",
        "llama-3.2",
        "llama-4",
        "gemma-3",
    ];
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_lowercase();
    VISION.iter().any(|prefix| name.starts_with(prefix))
}

pub(super) fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = ((chunk[0] as u32) << 16)
            | ((*chunk.get(1).unwrap_or(&0) as u32) << 8)
            | (*chunk.get(2).unwrap_or(&0) as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_sees_images_recognizes_modern_vision_families() {
        for model in [
            "o3",
            "openai/o3-pro",
            "o4-mini",
            "openai/o4-mini-2025-04-16",
            "gpt-5",
            "gpt-5-mini",
            "claude-4-sonnet",
            "anthropic/claude-opus-4-6",
            "gemini-2.5-pro",
            "google/gemini-3-flash",
        ] {
            assert!(
                model_sees_images(model),
                "{model} should be recognized as vision-capable"
            );
        }
        for model in ["deepseek-chat", "qwen3", "o1-mini"] {
            assert!(
                !model_sees_images(model),
                "{model} should not be recognized as vision-capable"
            );
        }
    }
}
