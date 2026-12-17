//! Playback: a request to hear something is a request to play it, not a request for an apology.
//!
//! `media.play` takes the operator's words (`query`) or a link (`url`). A query is resolved to a
//! real video with `yt-dlp ytsearch1:<query> --get-id`, which needs no API key, and the video is
//! played audio-only by `mpv`. The player is spawned detached in its own process group with its
//! output going to a log file — never to the agent's stdio — and the child is kept in this module's
//! registry so `media.stop` can end it and `media.status` can say what is playing.
//!
//! Every call goes through the same gate `shell.run` does: `permission` declares `Execute` with
//! `SideEffect::ExternalChange`, so the operator's mode, saved allow rules and approval prompt
//! decide whether it runs, and the host journals the call. The one thing deliberately not reused is
//! the OS sandbox: its `--unshare-net`, `--clearenv` and `--die-with-parent` mean a player that
//! cannot reach YouTube, cannot find the audio socket, and dies with the agent — a muted player
//! that only reports success. A tool that cannot play must say so rather than stage a performance.

use serde_json::{Value, json};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

/// How long resolution may take before the query is called unresolved. A search that has not
/// answered in this long is a network problem, and the operator is told that instead of waiting.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(25);

/// How long a freshly spawned player gets to die before it is called playing. `mpv` exits at once
/// on a bad URL, a missing audio device or a killed sink; without this window the tool would report
/// a track that never made a sound.
const PLAY_GRACE: Duration = Duration::from_millis(800);

/// How long a stopped player gets to honour SIGTERM before its process group is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

const MPV_HINT: &str =
    "install it with `sudo pacman -S mpv` (Arch) or `sudo apt install mpv` (Debian/Ubuntu)";
const YT_DLP_HINT: &str =
    "install it with `sudo pacman -S yt-dlp` (Arch) or `sudo apt install yt-dlp` (Debian/Ubuntu)";

/// Where the words came from: a link is played as it is, a query has to be resolved first.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    Url(String),
    Query(String),
}

/// The track as the registry remembers it, so `media.status` can name it without asking the player.
struct Track {
    /// What the operator asked for, in their own words.
    label: String,
    /// What was actually opened.
    url: String,
    pid: u32,
    started: Instant,
}

struct Playing {
    track: Track,
    child: Child,
}

fn playing() -> &'static Mutex<Option<Playing>> {
    static PLAYING: OnceLock<Mutex<Option<Playing>>> = OnceLock::new();
    PLAYING.get_or_init(|| Mutex::new(None))
}

fn lock_playing() -> std::sync::MutexGuard<'static, Option<Playing>> {
    playing()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the operator asked for, read off the arguments alone.
///
/// Empty or whitespace is refused here rather than at the player: "nothing" is not a query, and
/// letting it through would search for the empty string and report whatever came back first.
fn source_from_args(args: &Value) -> Result<Source, String> {
    if let Some(url) = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return http_url(url).map(Source::Url);
    }
    match args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(query) => Ok(Source::Query(query.to_owned())),
        None => Err(
            "media.play needs `query` (what to play) or `url` (a link to play), and neither was \
             given"
                .to_owned(),
        ),
    }
}

/// A playable link is an http(s) URL. A scheme the player would treat as a local path (`file://`)
/// or a leading `-` that the player would read as an option is refused before anything spawns.
fn http_url(url: &str) -> Result<String, String> {
    let lower = url.to_ascii_lowercase();
    let scheme_ok = lower.starts_with("http://") || lower.starts_with("https://");
    if !scheme_ok || url.starts_with('-') || url.chars().any(char::is_whitespace) {
        return Err(format!(
            "`{url}` is not a playable link: media.play opens http(s) URLs only"
        ));
    }
    Ok(url.to_owned())
}

/// The argv `yt-dlp` gets. `ytsearch1:` asks YouTube's own search for the top hit; `--get-id`
/// prints that video's id and nothing else, which is the one thing worth parsing.
fn yt_dlp_argv(query: &str) -> Vec<String> {
    vec![
        format!("ytsearch1:{query}"),
        "--get-id".to_owned(),
        "--no-warnings".to_owned(),
    ]
}

/// The argv `mpv` gets: audio only, no window, no terminal control (its output goes to a log), and
/// the link last so nothing in it can be read as an option.
fn mpv_argv(url: &str) -> Vec<String> {
    vec![
        "--no-video".to_owned(),
        "--force-window=no".to_owned(),
        "--no-terminal".to_owned(),
        "--really-quiet".to_owned(),
        url.to_owned(),
    ]
}

fn watch_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

fn search_url(query: &str) -> String {
    format!(
        "https://www.youtube.com/results?search_query={}",
        encode_query(query)
    )
}

/// `application/x-www-form-urlencoded` escaping, written out so a query costs no dependency.
fn encode_query(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for byte in query.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// The video id in `yt-dlp`'s output, or nothing. The output is empty on a failed search and can
/// carry a warning line on a throttled one; a YouTube id is eleven characters of `[A-Za-z0-9_-]`,
/// so anything else is refused instead of being pasted into a watch URL.
fn video_id_from_output(stdout: &str) -> Option<String> {
    let id = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let shaped = id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    shaped.then(|| id.to_owned())
}

/// A program on `PATH`. `path` is the one to search, or `None` for the agent's own: the test that
/// proves the honest refusal injects a path that has neither binary, so it never depends on what
/// this machine happens to have installed.
fn locate(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let path = match path {
        Some(path) => path.to_os_string(),
        None => std::env::var_os("PATH")?,
    };
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

fn require(program: &str, hint: &str, path: Option<&OsStr>) -> Result<PathBuf, String> {
    locate(program, path)
        .ok_or_else(|| format!("`{program}` is not installed, so nothing can be played — {hint}"))
}

/// Resolve a query to a video URL with `yt-dlp`. The wait is the one `shell.run` uses: own process
/// group, piped output, a deadline that kills the tree, and cancellation honoured.
fn resolve_video(yt_dlp: &Path, query: &str, ctx: &ToolContext) -> Result<String, String> {
    let mut cmd = Command::new(yt_dlp);
    cmd.args(yt_dlp_argv(query));
    ctx.sandbox
        .wrap_command_enforced(&mut cmd, &ctx.workspace_root)
        .map_err(|e| format!("`yt-dlp` refused by sandbox: {e}"))?;
    let output = match crate::verification::wait_with_timeout(
        &mut cmd,
        RESOLVE_TIMEOUT,
        ctx.cancel.as_ref(),
    ) {
        Ok(crate::verification::WaitOutcome::Finished(output)) => output,
        Ok(crate::verification::WaitOutcome::TimedOut(_)) => {
            return Err(format!(
                "the YouTube search did not answer within {}s",
                RESOLVE_TIMEOUT.as_secs()
            ));
        }
        Err(error) => return Err(format!("could not run `yt-dlp`: {error}")),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("no reason given");
        return Err(format!(
            "`yt-dlp` exited {}: {reason}",
            output.status.code().unwrap_or(-1)
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    video_id_from_output(&stdout)
        .map(|id| watch_url(&id))
        .ok_or_else(|| "`yt-dlp` returned no video for that search".to_owned())
}

fn media_log() -> Result<std::fs::File, String> {
    let home = crate::config::vikram_home();
    std::fs::create_dir_all(&home)
        .map_err(|e| format!("cannot create `{}`: {e}", home.display()))?;
    let path = home.join("media.log");
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("cannot write `{}`: {e}", path.display()))
}

fn log_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let text = text.trim();
    if text.is_empty() {
        return "the log is empty".to_owned();
    }
    let start = text.len().saturating_sub(400);
    let start = (start..text.len())
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(text.len());
    text[start..].to_owned()
}

/// Spawn the player detached in its own process group, with every stream attached to the log and
/// never to the agent's terminal. The output is kept so a player that died has a reason to quote.
fn spawn_player(mpv: &Path, url: &str, ctx: &ToolContext) -> Result<(Child, PathBuf), String> {
    // mpv renders audio/video on the host session; sandbox profiles cannot bind display/audio sockets.
    vikram_sandbox::session_sockets_needed("mpv needs the host display and audio session");
    let log = media_log()?;
    let log_path = crate::config::vikram_home().join("media.log");
    let stderr = log
        .try_clone()
        .map_err(|e| format!("cannot open the media log twice: {e}"))?;
    let mut cmd = Command::new(mpv);
    cmd.args(mpv_argv(url));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own group, so `media.stop` can signal the player and not the agent that launched it.
        cmd.process_group(0);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    if ctx.workspace_root.is_dir() {
        cmd.current_dir(&ctx.workspace_root);
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("cannot start `{}`: {e}", mpv.display()))?;
    Ok((child, log_path))
}

/// Wait out the grace window and report a player that died inside it. A process that is still
/// running after it is what "playing" means.
fn confirm_alive(playing: Playing, log_path: &Path) -> Result<Playing, String> {
    let deadline = Instant::now() + PLAY_GRACE;
    let mut playing = playing;
    loop {
        match playing.child.try_wait() {
            Ok(Some(status)) => {
                let code = status.code().unwrap_or(-1);
                return Err(format!(
                    "`mpv` exited immediately (exit {code}) instead of playing: {}",
                    log_tail(log_path)
                ));
            }
            Ok(None) if Instant::now() >= deadline => return Ok(playing),
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(error) => return Err(format!("cannot tell whether the player is alive: {error}")),
        }
    }
}

/// End the player: SIGTERM its group first so it can close the sink, then SIGKILL after the grace.
fn terminate(playing: &mut Playing) {
    #[cfg(unix)]
    {
        // The child leads its own group, so the pid is the pgid and a negative pid reaches every
        // process it started (mpv's demuxers and its audio thread).
        let pid = playing.track.pid as i32;
        // SAFETY: kill(2) is always safe to call; a stale pgid just returns ESRCH.
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = playing.child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    #[cfg(unix)]
    {
        let pid = playing.track.pid as i32;
        // SAFETY: as above; this is the bounded escalation SIGTERM did not earn.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = playing.child.kill();
    let _ = playing.child.wait();
}

/// Stop whatever is playing and say what was stopped, or that there was nothing to stop.
fn stop_playback() -> String {
    let Some(mut playing) = lock_playing().take() else {
        return "nothing is playing (`media.status`: idle) — there is nothing to stop".to_owned();
    };
    let label = playing.track.label.clone();
    terminate(&mut playing);
    format!("stopped `{label}`")
}

/// What `media.status` says. Pure so the wording can be pinned without starting a player.
fn status_text(track: Option<&Track>) -> String {
    match track {
        None => "nothing is playing (`media.status`: idle)".to_owned(),
        Some(track) => format!(
            "playing `{}` from {} (pid {}, up {}s)",
            track.label,
            track.url,
            track.pid,
            track.started.elapsed().as_secs()
        ),
    }
}

/// Open the YouTube search page when no video could be resolved. This is said out loud as a
/// fallback, never dressed up as playback.
fn open_search(query: &str, path: Option<&OsStr>) -> Result<String, String> {
    let url = search_url(query);
    let opener = locate("xdg-open", path)
        .ok_or_else(|| format!("`xdg-open` is not installed either; the search page is {url}"))?;
    // Opening a browser is an operator UI action, not agent code execution.
    vikram_sandbox::host_ui("opening a browser search page is an operator UI action");
    Command::new(opener)
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not open a browser for {url}: {e}"))?;
    Ok(url)
}

pub(crate) struct MediaPlay;

impl MediaPlay {
    /// The body of `media.play`, with the PATH it resolves its programs from made explicit so the
    /// missing-binary refusal is testable without touching this machine's PATH.
    fn play(
        &self,
        args: &Value,
        ctx: &ToolContext,
        path: Option<&OsStr>,
    ) -> Result<ToolOutput, VikramError> {
        let source = match source_from_args(args) {
            Ok(source) => source,
            Err(refusal) => {
                return Ok(ToolOutput {
                    content: refusal,
                    ok: false,
                });
            }
        };
        let mpv = match require("mpv", MPV_HINT, path) {
            Ok(found) => found,
            Err(refusal) => {
                return Ok(ToolOutput {
                    content: refusal,
                    ok: false,
                });
            }
        };
        let (label, url) = match &source {
            Source::Url(url) => (url.clone(), url.clone()),
            Source::Query(query) => {
                let yt_dlp = match require("yt-dlp", YT_DLP_HINT, path) {
                    Ok(found) => found,
                    Err(refusal) => {
                        return Ok(ToolOutput {
                            content: refusal,
                            ok: false,
                        });
                    }
                };
                match resolve_video(&yt_dlp, query, ctx) {
                    Ok(url) => (query.clone(), url),
                    Err(reason) => {
                        // The search page is the honest fallback: the operator gets the results,
                        // and the answer says plainly that nothing is playing.
                        let opened = match open_search(query, path) {
                            Ok(url) => format!(
                                "opened the YouTube search page ({url}) in your browser instead"
                            ),
                            Err(why) => why,
                        };
                        return Ok(ToolOutput {
                            content: format!(
                                "could not resolve `{query}` to a video ({reason}) — {opened}. \
                                 Nothing is playing."
                            ),
                            ok: false,
                        });
                    }
                }
            }
        };
        // The current track is only *set aside*, not ended: the registry entry is bookkeeping,
        // so the player keeps running while the replacement spawns. A missing program or a
        // refused spawn then costs nothing — the old track is simply put back.
        let previous = lock_playing().take();
        let (child, log_path) = match spawn_player(&mpv, &url, ctx) {
            Ok(spawned) => spawned,
            Err(refusal) => {
                *lock_playing() = previous;
                return Ok(ToolOutput {
                    content: refusal,
                    ok: false,
                });
            }
        };
        let track = Track {
            label: label.clone(),
            url: url.clone(),
            pid: child.id(),
            started: Instant::now(),
        };
        match confirm_alive(Playing { track, child }, &log_path) {
            Ok(playing) => {
                // The replacement is alive, so the old track can finally end. Two players may
                // overlap for the beat between spawn and this point; that is the price of never
                // losing the operator's music to a failed spawn.
                let note = previous.map(|mut previous| {
                    let label = previous.track.label.clone();
                    terminate(&mut previous);
                    format!(" (replaced `{label}`)")
                });
                let note = note.unwrap_or_default();
                let content = format!(
                    "playing `{label}` — {url} (pid {}){note}. `media.stop` ends it, \
                     `media.status` reports it.",
                    playing.track.pid
                );
                *lock_playing() = Some(playing);
                Ok(ToolOutput { content, ok: true })
            }
            Err(reason) => {
                // The replacement never came up; the old track was never touched, so it goes
                // back in the registry still playing.
                *lock_playing() = previous;
                Ok(ToolOutput {
                    content: reason,
                    ok: false,
                })
            }
        }
    }
}

impl Tool for MediaPlay {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "media.play".into(),
            description:
                "Play music or a video: a search query (resolved on YouTube) or a direct http(s) link."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "what to play, searched on YouTube"},
                    "url": {"type": "string", "description": "a direct http(s) link to play"}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let resource = match source_from_args(args) {
            Ok(Source::Url(url)) => url,
            Ok(Source::Query(query)) => query,
            Err(refusal) => return Err(VikramError::ProviderRejected(refusal)),
        };
        // The same tier as `shell.run`: playback starts a program and reads the network, so
        // `Auto` must not auto-run it and a saved allow rule can still cover it.
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "media.play",
            resource,
            SideEffect::ExternalChange,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        self.play(args, ctx, None)
    }
}

pub(crate) struct MediaStop;

impl Tool for MediaStop {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "media.stop".into(),
            description: "Stop the track media.play started, if one is playing.".into(),
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        // Ending the player this runtime started is a local mutation of the agent's own state, not
        // a destructive act on the operator's data.
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "media.stop",
            "the current track",
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        Ok(ToolOutput {
            content: stop_playback(),
            ok: true,
        })
    }
}

pub(crate) struct MediaStatus;

impl Tool for MediaStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "media.status".into(),
            description: "Report what is playing and whether the player is still alive.".into(),
            schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "media.status",
            "the current track",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let mut registry = lock_playing();
        let content = match registry.as_mut() {
            None => status_text(None),
            Some(playing) => match playing.child.try_wait() {
                Ok(None) => status_text(Some(&playing.track)),
                Ok(Some(_)) | Err(_) => {
                    // A finished track is cleared here rather than reported as playing: the pid in
                    // the registry is stale the moment the child is reaped.
                    let label = playing.track.label.clone();
                    *registry = None;
                    format!("`{label}` has ended; nothing is playing")
                }
            },
        };
        Ok(ToolOutput { content, ok: true })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn nowhere() -> Option<&'static OsStr> {
        Some(OsStr::new("/vikram-test-path-with-no-binaries"))
    }

    fn ctx() -> ToolContext {
        ToolContext::default()
    }

    #[test]
    fn media_tools_are_registered() {
        let registry = ToolRegistry::with_builtins();
        let names = registry.names();
        for name in ["media.play", "media.stop", "media.status"] {
            assert!(
                names.contains(&name.to_owned()),
                "`{name}` is not registered"
            );
        }
        assert_eq!(
            registry.get("media.play").unwrap().spec().schema["properties"]["query"]["type"],
            "string"
        );
    }

    #[test]
    fn media_tools_declare_the_gate_shell_run_uses() {
        let registry = ToolRegistry::with_builtins();
        let play = registry
            .get("media.play")
            .unwrap()
            .permission(&json!({"query": "lofi beats"}))
            .unwrap();
        assert_eq!(play.action, ActionKind::Execute);
        assert_eq!(play.side_effect, SideEffect::ExternalChange);
        assert_eq!(play.resource, "lofi beats");

        let stop = registry
            .get("media.stop")
            .unwrap()
            .permission(&json!({}))
            .unwrap();
        assert_eq!(stop.action, ActionKind::Execute);
        assert_eq!(stop.side_effect, SideEffect::LocalMutation);

        let status = registry
            .get("media.status")
            .unwrap()
            .permission(&json!({}))
            .unwrap();
        assert_eq!(status.action, ActionKind::Read);
        assert_eq!(status.side_effect, SideEffect::None);
    }

    #[test]
    fn a_query_is_played_and_a_link_is_taken_as_it_is() {
        assert_eq!(
            source_from_args(&json!({"query": "  lofi beats "})).unwrap(),
            Source::Query("lofi beats".to_owned())
        );
        assert_eq!(
            source_from_args(&json!({"url": "https://example.com/a.mp3"})).unwrap(),
            Source::Url("https://example.com/a.mp3".to_owned())
        );
        // A link wins over a query when both are present: it is the more specific request.
        assert_eq!(
            source_from_args(&json!({"query": "x", "url": "https://example.com/a.mp3"})).unwrap(),
            Source::Url("https://example.com/a.mp3".to_owned())
        );
    }

    #[test]
    fn an_empty_request_is_refused_in_words() {
        for args in [json!({}), json!({"query": "   "}), json!({"url": ""})] {
            let refusal = source_from_args(&args).unwrap_err();
            assert!(refusal.contains("media.play needs `query`"), "{refusal}");
        }
    }

    #[test]
    fn a_link_that_is_not_http_is_refused() {
        for url in [
            "file:///etc/passwd",
            "-o /tmp/x",
            "javascript:alert(1)",
            "https://example.com/with space",
        ] {
            let refusal = source_from_args(&json!({"url": url})).unwrap_err();
            assert!(refusal.contains("not a playable link"), "{refusal}");
        }
    }

    #[test]
    fn the_resolution_argv_asks_for_one_search_hit_and_prints_its_id() {
        assert_eq!(
            yt_dlp_argv("lofi beats"),
            vec![
                "ytsearch1:lofi beats".to_owned(),
                "--get-id".to_owned(),
                "--no-warnings".to_owned(),
            ]
        );
    }

    #[test]
    fn the_player_argv_is_audio_only_and_puts_the_link_last() {
        let argv = mpv_argv("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(
            argv,
            vec![
                "--no-video".to_owned(),
                "--force-window=no".to_owned(),
                "--no-terminal".to_owned(),
                "--really-quiet".to_owned(),
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_owned(),
            ]
        );
        assert_eq!(
            argv.last().unwrap().as_str(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }

    #[test]
    fn only_a_shaped_video_id_becomes_a_watch_url() {
        assert_eq!(
            video_id_from_output("dQw4w9WgXcQ\n"),
            Some("dQw4w9WgXcQ".to_owned())
        );
        assert_eq!(video_id_from_output("\n  \n"), None);
        assert_eq!(video_id_from_output("[youtube] Extracting URL"), None);
        assert_eq!(
            video_id_from_output("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(
            watch_url("dQw4w9WgXcQ"),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }

    #[test]
    fn a_search_page_url_escapes_the_operators_words() {
        assert_eq!(
            search_url("lofi beats & rain"),
            "https://www.youtube.com/results?search_query=lofi+beats+%26+rain"
        );
        assert_eq!(encode_query("a/b?c=d"), "a%2Fb%3Fc%3Dd");
    }

    #[test]
    fn a_missing_player_is_refused_with_the_install_hint() {
        let out = MediaPlay
            .play(&json!({"query": "lofi beats"}), &ctx(), nowhere())
            .unwrap();
        assert!(!out.ok);
        assert!(
            out.content.contains("`mpv` is not installed"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("sudo pacman -S mpv"),
            "{}",
            out.content
        );
        assert!(
            !out.content.contains("playing"),
            "a refusal must not read as playback: {}",
            out.content
        );
    }

    #[test]
    fn a_missing_resolver_is_refused_only_when_a_query_needs_it() {
        let refusal = require("yt-dlp", YT_DLP_HINT, nowhere()).unwrap_err();
        assert!(refusal.contains("`yt-dlp` is not installed"), "{refusal}");
        assert!(refusal.contains("sudo apt install yt-dlp"), "{refusal}");
    }

    #[test]
    fn stop_with_nothing_playing_is_a_no_op_that_says_so() {
        // The registry starts empty and this suite never spawns a player, so this is the idle path.
        let content = stop_playback();
        assert!(content.contains("nothing is playing"), "{content}");
        assert!(content.contains("nothing to stop"), "{content}");
    }

    #[test]
    fn status_names_the_track_or_says_idle() {
        let track = Track {
            label: "lofi beats".to_owned(),
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_owned(),
            pid: 4242,
            started: Instant::now(),
        };
        let playing = status_text(Some(&track));
        assert!(playing.contains("`lofi beats`"), "{playing}");
        assert!(playing.contains("dQw4w9WgXcQ"), "{playing}");
        assert!(playing.contains("pid 4242"), "{playing}");

        let idle = status_text(None);
        assert!(idle.contains("nothing is playing"), "{idle}");
        assert!(idle.contains("idle"), "{idle}");
    }

    #[test]
    fn status_with_an_empty_registry_reports_idle() {
        let out = MediaStatus.run(&json!({}), &ctx()).unwrap();
        assert!(out.ok);
        assert!(
            out.content.contains("nothing is playing"),
            "{}",
            out.content
        );
    }
}
