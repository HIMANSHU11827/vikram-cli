use super::*;

/// How long one CDP round trip may wait for its reply before the call is abandoned.
pub const CALL_TIMEOUT_MS: u64 = 20_000;

/// How long [`open`] waits for the browser to publish its debugger port.
const START_TIMEOUT: Duration = Duration::from_secs(20);

/// How long [`open`] waits for the first page to finish loading.
const LOAD_TIMEOUT_MS: u64 = 15_000;

/// Poll interval while waiting for the port file or for `document.readyState`.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The file Chromium writes its chosen port and browser endpoint into, inside the profile dir.
const DEVTOOLS_FILE: &str = "DevToolsActivePort";

/// Where the browser's noise is captured, so a failure can quote it.
const STDERR_FILE: &str = "chromium-stderr.log";

/// How many bytes of that log are read back when something goes wrong.
const STDERR_BYTES: u64 = 8 * 1024;

/// Longest a single reply may be before the call fails. A `document.body.innerText`
/// dump is the only thing that gets near it.
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

/// The most one `browser.type` call may insert, mirroring `computer.type`'s limit.
const MAX_TYPED_CHARS: usize = 10_000;

/// One budget for the whole char-by-char typing fallback, rather than `CALL_TIMEOUT_MS` per key.
const TYPE_CHARACTERS_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest the debugger's HTTP reply may be. `/json/list` for a browser with many tabs is a few
/// kilobytes; this only stops a wedged endpoint from filling memory.
const MAX_HTTP_BYTES: usize = 4 * 1024 * 1024;

/// The most pages one `browser.tabs` answer lists. A browser with more is a curiosity, and a wall
/// of target ids would crowd out the one line that says which page is active.
const MAX_TABS: usize = 50;

/// The most matches one `browser.find` call reports. The count is always the real one, so a page
/// that mentions a word four hundred times still says so after the list is cut.
const MAX_FIND_MATCHES: usize = 50;

/// Characters of context kept on each side of a match, so a snippet reads as a sentence rather
/// than as a word floating on its own.
const FIND_CONTEXT_CHARS: usize = 60;

/// The most accessibility nodes one `browser.a11y` answer lists. A full tree of a real page runs
/// to thousands of nodes; past this the shape has stopped telling the caller anything new.
const MAX_AX_NODES: usize = 200;

/// The most files one `browser.upload` call may set on a file input.
pub const MAX_UPLOAD_FILES: usize = 10;

/// The largest total size of the files one `browser.upload` call may set. Reading a directory by
/// accident is a different failure; this only stops a call from handing the page a whole disk.
pub const MAX_UPLOAD_BYTES: u64 = 25 * 1024 * 1024;

/// The scope every session belongs to when the caller carries no entity identity — the
/// operator's own pages. `crate::tools` maps a turn with no bot and no agent here, so the
/// main agent keeps one shared set of sessions exactly as before.
pub const DEFAULT_SCOPE: &str = "main";

/// One live page, kept in the process-global registry under its owner's scope.
struct Session {
    /// The last URL this session navigated to.
    url: String,
    /// The DevTools WebSocket endpoint, for diagnostics.
    endpoint: String,
    child: Child,
    socket: WebSocket<TcpStream>,
    /// Monotonic CDP request id; every reply is matched against it.
    next_id: u64,
    /// The throwaway profile Chromium is running with, removed when the session ends.
    profile: PathBuf,
    /// The page target this session is driving, once `Target.getTargetInfo` has named it. `None`
    /// means "ask the browser", which is what a session opened before tabs existed knows.
    target: Option<String>,
    /// The flattened CDP session attached to [`Session::target`]; `None` drives the socket's own
    /// page. A flattened id is what lets one socket reach a page other than the one it connected
    /// to, so opening or switching a tab costs an attach rather than a second WebSocket.
    child_session: Option<String>,
}

impl Session {
    /// Send one CDP request and wait for the reply that carries its id.
    ///
    /// Events and replies to other ids are discarded rather than buffered: nothing here
    /// subscribes to events, and a buffer would only grow.
    fn call(&mut self, method: &str, params: Value, deadline: Instant) -> Result<Value, Failure> {
        self.call_attached(method, params, None, deadline)
    }

    /// [`call`] against the page this session currently drives, rather than the socket's own.
    ///
    /// `Target.*` goes through [`call`] (it is a browser-level domain), while everything that acts
    /// on a document — `Runtime`, `Input`, `DOM`, `Accessibility`, `Page.captureScreenshot` — goes
    /// through here, so the same socket follows a tab switch without reconnecting.
    fn call_page(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, Failure> {
        let child = self.child_session.clone();
        self.call_attached(method, params, child.as_deref(), deadline)
    }

    /// One request, optionally addressed to an attached target session.
    fn call_attached(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
        deadline: Instant,
    ) -> Result<Value, Failure> {
        self.next_id += 1;
        let id = self.next_id;
        let mut request = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        let text = serde_json::to_string(&request)
            .map_err(|e| Failure::Transport(format!("cannot encode `{method}`: {e}")))?;
        self.socket
            .send(tungstenite::Message::text(text))
            .map_err(|e| Failure::Transport(format!("cannot send `{method}`: {e}")))?;
        loop {
            if Instant::now() >= deadline {
                return Err(Failure::Transport(format!(
                    "`{method}` got no reply within {} ms",
                    CALL_TIMEOUT_MS
                )));
            }
            let message = self.socket.read().map_err(|e| {
                Failure::Transport(format!("the connection failed during `{method}`: {e}"))
            })?;
            let text = match message {
                tungstenite::Message::Text(text) => text.to_string(),
                tungstenite::Message::Binary(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                tungstenite::Message::Close(_) => {
                    return Err(Failure::Transport(format!(
                        "the browser closed the connection during `{method}`"
                    )));
                }
                _ => continue,
            };
            if text.len() > MAX_REPLY_BYTES {
                // The browser answered; the answer was just unusable. A protocol failure keeps
                // the session alive — a transport failure would kill the browser over one page.
                return Err(Failure::Protocol(format!(
                    "`{method}` reply exceeded {MAX_REPLY_BYTES} bytes"
                )));
            }
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(Failure::Protocol(format!(
                    "{method} was rejected: {}",
                    describe_cdp_error(error)
                )));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// `Runtime.evaluate`, returning the reply's `result` object.
    fn evaluate(&mut self, js: &str, deadline: Instant) -> Result<Value, Failure> {
        let result = self.call_page(
            "Runtime.evaluate",
            json!({
                "expression": js,
                "returnByValue": true,
                "awaitPromise": true,
                "userGesture": true
            }),
            deadline,
        )?;
        if result.get("exceptionDetails").is_some() {
            return Err(Failure::Protocol(format!(
                "the page threw: {}",
                describe_exception(&result)
            )));
        }
        Ok(result)
    }

    /// Say goodbye on the wire, then let [`Drop`] stop the process.
    fn shutdown(mut self) {
        let _ = self.socket.close(None);
        let _ = self.socket.flush();
    }
}

/// A session that goes out of scope — closed, failed, or discarded by a poisoned registry —
/// must not leave a browser process or a profile directory behind.
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_profile(&self.profile);
    }
}

/// Why a CDP call did not produce a value.
///
/// The distinction matters: a transport failure means the socket is unusable and the session
/// must die, while a protocol failure means the browser answered and simply refused the request
/// (a bad selector, a throwing script), so the session is still perfectly good.
#[derive(Debug)]
enum Failure {
    Transport(String),
    Protocol(String),
}

impl Failure {
    fn into_message(self) -> String {
        match self {
            Failure::Transport(message) | Failure::Protocol(message) => message,
        }
    }
}

/// Sessions are keyed by `(owner, id)`: the owner is the entity that opened the page, so a
/// guessed `browser-N` resolves only for callers inside that entity's scope.
fn registry() -> &'static Mutex<HashMap<(String, String), Session>> {
    static REGISTRY: OnceLock<Mutex<HashMap<(String, String), Session>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn counter() -> &'static AtomicU64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    &COUNTER
}

/// The id handed out for the `n`-th session of this process.
fn session_id(n: u64) -> String {
    format!("browser-{n}")
}

// --- public surface ------------------------------------------------------------------------

/// Open `url` in a fresh headless browser and return the session id.
///
/// The session stays alive until [`close`] or until the process ends, so the caller can click,
/// type and read across several tool calls. Chromium is spawned with `--remote-debugging-port=0`
/// and a throwaway profile, so it cannot collide with — or write to — a browser the user is
/// already running.
pub fn open(url: &str) -> Result<String, String> {
    open_for(DEFAULT_SCOPE, url)
}

/// [`open`] under a named owner scope: the returned id resolves only for callers in the
/// same scope, so one entity can never name another entity's page.
pub fn open_for(owner: &str, url: &str) -> Result<String, String> {
    let bin = available().ok_or_else(|| MISSING_BROWSER.to_string())?;
    open_with_for(&bin, owner, url)
}

/// [`open`] against a named binary, so the failure paths can be exercised without a browser.
pub fn open_with(bin: &Path, url: &str) -> Result<String, String> {
    open_with_for(bin, DEFAULT_SCOPE, url)
}

/// [`open_with`] under a named owner scope.
pub fn open_with_for(bin: &Path, owner: &str, url: &str) -> Result<String, String> {
    validate_url(url)?;
    let profile = profile_dir()?;
    let mut child = match spawn(bin, &profile) {
        Ok(child) => child,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&profile);
            return Err(e);
        }
    };
    // Every step below owns the child: a failure midway leaves nothing running.
    let port = match wait_for_port(&profile, &mut child, START_TIMEOUT) {
        Ok(found) => found,
        Err(e) => return Err(abandon(child, &profile, e)),
    };
    let endpoint = match page_endpoint(port) {
        Ok(endpoint) => endpoint,
        Err(e) => return Err(abandon(child, &profile, e)),
    };
    let timeout = Duration::from_millis(CALL_TIMEOUT_MS);
    let socket = match connect(&endpoint, port, timeout) {
        Ok(socket) => socket,
        Err(e) => return Err(abandon(child, &profile, e)),
    };

    let mut session = Session {
        url: url.to_string(),
        endpoint,
        child,
        socket,
        next_id: 0,
        profile,
        target: None,
        child_session: None,
    };
    let deadline = Instant::now() + timeout;
    // `Page.enable` is optional for navigating, so a browser that refuses it is not fatal.
    let _ = session.call("Page.enable", json!({}), deadline);
    if let Err(e) = navigate_to(&mut session, url, deadline) {
        session.shutdown();
        return Err(e.into_message());
    }

    let id = session_id(counter().fetch_add(1, Ordering::Relaxed) + 1);
    let mut reg = registry()
        .lock()
        .map_err(|_| "browser session registry poisoned".to_string())?;
    reg.insert((owner.to_string(), id.clone()), session);
    Ok(id)
}

/// Send an open session to another URL, keeping its cookies, history and profile.
///
/// This is the difference from [`open`]: the page is replaced, the session is not. The landed URL
/// is what is reported, because a redirect is the page's choice and the session's page is whatever
/// the browser ended on. Both the requested and the landed URL must pass the same scheme policy
/// [`open`] applies, so an allowed page cannot hand the session to a `file:` URL.
///
/// Named `navigate_session` rather than `navigate` because [`crate::browser::navigate`] is already
/// the one-shot, throw-the-page-away path this crate has always had.
pub fn navigate_session(session: &str, url: &str) -> Result<String, String> {
    navigate_session_for(DEFAULT_SCOPE, session, url)
}

/// [`navigate_session`] resolving `session` only inside `owner`'s scope.
pub fn navigate_session_for(owner: &str, session: &str, url: &str) -> Result<String, String> {
    // The scheme is checked before the session is looked up, so a refused URL reads the same
    // whether or not the session exists.
    validate_url(url)?;
    with_session(owner, session, |s| {
        navigate_to(s, url, call_deadline())?;
        Ok(format!("navigated {session} to {}", s.url))
    })
}

/// Evaluate `js` in the session's page and return the result as a string.
///
/// A string result comes back verbatim; anything else is serialized as JSON, so a script that
/// returns an object or an array arrives as text the model can read.
pub fn eval(session: &str, js: &str) -> Result<String, String> {
    eval_for(DEFAULT_SCOPE, session, js)
}

/// [`eval`] resolving `session` only inside `owner`'s scope.
pub fn eval_for(owner: &str, session: &str, js: &str) -> Result<String, String> {
    if js.trim().is_empty() {
        return Err("nothing to evaluate: `js` is empty".to_string());
    }
    with_session(owner, session, |s| {
        let result = s.evaluate(js, call_deadline())?;
        Ok(describe_value(result.get("result")))
    })
}

/// The centre of the first element matching `selector`, in CSS pixels from the viewport's
/// top-left corner.
///
/// Script only *measures* here: no event is dispatched, so nothing observable happens to the
/// page. The measurement is the input to a trusted mouse event, which is why an element with no
/// area is an error rather than a click at a guess.
pub fn element_center(session: &str, selector: &str) -> Result<(f64, f64), String> {
    element_center_for(DEFAULT_SCOPE, session, selector)
}

/// [`element_center`] resolving `session` only inside `owner`'s scope.
pub fn element_center_for(
    owner: &str,
    session: &str,
    selector: &str,
) -> Result<(f64, f64), String> {
    require_non_empty(selector, "selector")?;
    with_session(owner, session, |s| {
        let rect = measure(s, selector)?;
        Ok((rect.x, rect.y))
    })
}

/// Click the first element matching `selector` with a real mouse press and release.
///
/// `HTMLElement.click()` synthesises an untrusted event: `event.isTrusted` is false, so a
/// handler that checks it never runs, a `<canvas>` sees nothing, and the browser's own handling
/// of the control (a `<select>` opening, a checkbox toggling) is bypassed entirely. This
/// dispatches `mousePressed` and `mouseReleased` at the element's own centre instead, which is
/// the pair the browser turns into a click.
pub fn click(session: &str, selector: &str) -> Result<String, String> {
    click_for(DEFAULT_SCOPE, session, selector)
}

/// [`click`] resolving `session` only inside `owner`'s scope.
pub fn click_for(owner: &str, session: &str, selector: &str) -> Result<String, String> {
    require_non_empty(selector, "selector")?;
    with_session(owner, session, |s| {
        // The coordinates are viewport-relative, so the element has to be on screen before it
        // can have any: scroll first, then measure what the scroll produced.
        scroll_into_view(s, selector)?;
        let rect = measure(s, selector)?;
        for kind in ["mousePressed", "mouseReleased"] {
            s.call_page(
                "Input.dispatchMouseEvent",
                mouse_params(kind, rect.x, rect.y),
                call_deadline(),
            )?;
        }
        Ok(format!("clicked {selector} at {:.0},{:.0}", rect.x, rect.y))
    })
}

/// Focus the first element matching `selector` and type `text` into it as trusted input.
///
/// Focus and the emptying of a previous value are done by script — neither is an event, so
/// neither can be observed or refused — but the characters themselves arrive through
/// `Input.insertText`, which is the path the browser's own input method uses: `beforeinput` and
/// `input` fire, `isTrusted` is true, and a framework tracking its own copy of the value (React,
/// Vue, an input mask) sees every change. A contenteditable is left as it is rather than
/// emptied, because clearing it would also throw away the caret the keystrokes need.
pub fn type_text(session: &str, selector: &str, text: &str) -> Result<String, String> {
    type_text_for(DEFAULT_SCOPE, session, selector, text)
}

/// [`type_text`] resolving `session` only inside `owner`'s scope.
pub fn type_text_for(
    owner: &str,
    session: &str,
    selector: &str,
    text: &str,
) -> Result<String, String> {
    require_non_empty(selector, "selector")?;
    let length = text.chars().count();
    if length > MAX_TYPED_CHARS {
        return Err(format!(
            "text is {length} characters; the limit for a single call is {MAX_TYPED_CHARS}"
        ));
    }
    with_session(owner, session, |s| {
        focus(s, selector)?;
        clear_value(s, selector)?;
        insert_text(s, text)?;
        Ok(format!("typed {length} characters into {selector}"))
    })
}

/// Scroll the page by `x` pixels right and `y` pixels down, and report the delta applied.
///
/// A wheel event rather than `window.scrollBy`: a page that listens for `wheel` — an infinite
/// scroller, a virtualised list, a map — scrolls itself in response and can clamp, snap or
/// refuse, all of which `scrollBy` flatly overrides.
pub fn scroll(session: &str, x: i64, y: i64) -> Result<String, String> {
    scroll_for(DEFAULT_SCOPE, session, x, y)
}

/// [`scroll`] resolving `session` only inside `owner`'s scope.
pub fn scroll_for(owner: &str, session: &str, x: i64, y: i64) -> Result<String, String> {
    with_session(owner, session, |s| {
        s.call_page(
            "Input.dispatchMouseEvent",
            wheel_params(x, y),
            call_deadline(),
        )?;
        Ok(format!("scrolled by {x},{y} pixels"))
    })
}

/// Press and release a key combination: `Enter`, `Tab`, `escape`, `ctrl+l`, `shift+tab`.
///
/// Best-effort by design. The parser understands the four modifiers and the named keys listed
/// in `named_key`, and an unrecognised multi-character name is still sent as a key of that name,
/// so a new key in a future browser costs nothing. Whether the *page* reacts is the caller's
/// business: a key nothing listens for is not an error.
pub fn key(session: &str, combo: &str) -> Result<String, String> {
    key_for(DEFAULT_SCOPE, session, combo)
}

/// [`key`] resolving `session` only inside `owner`'s scope.
pub fn key_for(owner: &str, session: &str, combo: &str) -> Result<String, String> {
    require_non_empty(combo, "combo")?;
    let stroke =
        parse_key_combo(combo).ok_or_else(|| format!("cannot parse key combo `{combo}`"))?;
    with_session(owner, session, |s| {
        s.call_page(
            "Input.dispatchKeyEvent",
            stroke.down_params(),
            call_deadline(),
        )?;
        s.call_page(
            "Input.dispatchKeyEvent",
            stroke.up_params(),
            call_deadline(),
        )?;
        Ok(format!("pressed `{combo}`"))
    })
}

// --- tabs and the active page ---------------------------------------------------------------
//
// A session owns one browser process, and a browser can own several pages. The socket a session
// opened is attached to one of them; `Target.attachToTarget` with `flatten: true` is what lets that
// same socket drive another, because the attached session id rides every page-domain request. No
// second WebSocket and no debugger-port lookup is needed to follow a tab.

/// One open page, as `Target.getTargets` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PageTarget {
    id: String,
    url: String,
    title: String,
}

/// Every page in the browser, in the order the browser lists them.
fn page_targets(session: &mut Session, deadline: Instant) -> Result<Vec<PageTarget>, Failure> {
    let result = session.call("Target.getTargets", json!({}), deadline)?;
    let empty = Vec::new();
    let infos = result
        .get("targetInfos")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let mut pages = Vec::new();
    for info in infos {
        if info.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let Some(id) = info.get("targetId").and_then(Value::as_str) else {
            continue;
        };
        pages.push(PageTarget {
            id: id.to_string(),
            url: info
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            title: info
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
    Ok(pages)
}

/// The target the session is driving. Asked once and remembered, because the answer only changes
/// when a tab is opened or switched.
fn active_target(session: &mut Session, deadline: Instant) -> Result<Option<String>, Failure> {
    if let Some(id) = &session.target {
        return Ok(Some(id.clone()));
    }
    match session.call("Target.getTargetInfo", json!({}), deadline) {
        Ok(result) => {
            let id = result
                .pointer("/targetInfo/targetId")
                .and_then(Value::as_str)
                .map(str::to_string);
            session.target = id.clone();
            Ok(id)
        }
        // A browser that will not name its own page can still list its pages; only "which one is
        // active" is lost, and the list says so rather than refusing to answer.
        Err(Failure::Protocol(_)) => Ok(None),
        Err(transport) => Err(transport),
    }
}

/// Attach the socket to `target` and make it the page every later call drives.
fn attach_target(session: &mut Session, target: &str, deadline: Instant) -> Result<(), Failure> {
    let result = session.call(
        "Target.attachToTarget",
        json!({"targetId": target, "flatten": true}),
        deadline,
    )?;
    let child = result
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| Failure::Protocol(format!("the browser did not attach to `{target}`")))?;
    session.target = Some(target.to_string());
    session.child_session = Some(child.to_string());
    // Optional for everything this module does; a page that refuses it is still drivable.
    let _ = session.call_page("Page.enable", json!({}), deadline);
    Ok(())
}

/// Re-read `location.href` so the session reports the page it is actually on.
///
/// A page in the middle of navigating can refuse the script; that is not a reason to drop the
/// session, so a protocol failure leaves the old URL in place and only a broken socket propagates.
fn refresh_url(session: &mut Session, deadline: Instant) -> Result<(), Failure> {
    match session.evaluate("location.href", deadline) {
        Ok(reply) => {
            let url = describe_value(reply.get("result"));
            if !url.is_empty() && url != "undefined" {
                session.url = url;
            }
            Ok(())
        }
        Err(Failure::Protocol(_)) => Ok(()),
        Err(transport) => Err(transport),
    }
}

/// Every page open in `session`'s browser, with the active one marked.
pub fn tabs(session: &str) -> Result<String, String> {
    tabs_for(DEFAULT_SCOPE, session)
}

/// [`tabs`] resolving `session` only inside `owner`'s scope.
pub fn tabs_for(owner: &str, session: &str) -> Result<String, String> {
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        let pages = page_targets(s, deadline)?;
        if pages.is_empty() {
            return Err(Failure::Protocol(format!(
                "session {session} reports no open pages"
            )));
        }
        let active = active_target(s, deadline)?;
        let mut body = match &active {
            Some(id) => format!(
                "{} page(s) in this browser; active target `{id}`:\n",
                pages.len()
            ),
            None => format!("{} page(s) in this browser:\n", pages.len()),
        };
        for page in pages.iter().take(MAX_TABS) {
            let marker = if Some(&page.id) == active.as_ref() {
                "*"
            } else {
                " "
            };
            let title = page.title.trim();
            let title = if title.is_empty() {
                "(untitled)"
            } else {
                title
            };
            body.push_str(&format!(
                "{marker} {}  {title} — {}\n",
                page.id,
                clip(&page.url, 120)
            ));
        }
        if pages.len() > MAX_TABS {
            body.push_str(&format!("… and {} more page(s)\n", pages.len() - MAX_TABS));
        }
        Ok(body)
    })
}

/// Open a new page in the same browser and make it the session's active page.
pub fn tab_open(session: &str, url: &str) -> Result<String, String> {
    tab_open_for(DEFAULT_SCOPE, session, url)
}

/// [`tab_open`] resolving `session` only inside `owner`'s scope.
pub fn tab_open_for(owner: &str, session: &str, url: &str) -> Result<String, String> {
    validate_url(url)?;
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        let result = s.call("Target.createTarget", json!({"url": url}), deadline)?;
        let target = result
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| Failure::Protocol("the browser created no page".to_string()))?
            .to_string();
        attach_target(s, &target, deadline)?;
        refresh_url(s, deadline)?;
        let url = s.url.clone();
        let pages = page_targets(s, deadline)?.len();
        Ok(format!(
            "opened tab `{target}` on {url}\n{pages} page(s) open; it is the active page now"
        ))
    })
}

/// Close one page of the browser, refusing to leave it with none.
///
/// A browser with no page target has nothing for the socket to drive, and the session would be a
/// handle onto a dead endpoint. Closing the *active* page therefore re-attaches to a surviving one,
/// so the next click lands somewhere real instead of on a target that no longer exists.
pub fn tab_close(session: &str, target: Option<&str>) -> Result<String, String> {
    tab_close_for(DEFAULT_SCOPE, session, target)
}

/// [`tab_close`] resolving `session` only inside `owner`'s scope.
pub fn tab_close_for(owner: &str, session: &str, target: Option<&str>) -> Result<String, String> {
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        let pages = page_targets(s, deadline)?;
        if pages.len() <= 1 {
            return Err(Failure::Protocol(
                "this is the last page in the browser; closing it would leave nothing to drive — \
                 open another with browser.tab.open first"
                    .to_string(),
            ));
        }
        let active = active_target(s, deadline)?;
        let closing = match target.map(str::trim).filter(|id| !id.is_empty()) {
            Some(id) => id.to_string(),
            None => active
                .clone()
                .or_else(|| pages.first().map(|page| page.id.clone()))
                .ok_or_else(|| Failure::Protocol("no page to close".to_string()))?,
        };
        if !pages.iter().any(|page| page.id == closing) {
            return Err(Failure::Protocol(format!(
                "no open page with target `{closing}`"
            )));
        }
        let result = s.call("Target.closeTarget", json!({"targetId": closing}), deadline)?;
        if result.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(Failure::Protocol(format!(
                "the browser refused to close `{closing}`"
            )));
        }
        let surviving = pages
            .iter()
            .find(|page| page.id != closing)
            .map(|page| page.id.clone());
        if active.as_deref() == Some(closing.as_str())
            && let Some(next) = surviving
        {
            attach_target(s, &next, deadline)?;
            refresh_url(s, deadline)?;
        }
        let left = pages.len() - 1;
        Ok(format!(
            "closed tab `{closing}`; {left} page(s) left{}",
            if active.as_deref() == Some(closing.as_str()) {
                match &s.target {
                    Some(id) => format!(", active target `{id}`"),
                    None => String::new(),
                }
            } else {
                String::new()
            }
        ))
    })
}

/// Make an existing page the session's active page.
pub fn tab_switch(session: &str, target: &str) -> Result<String, String> {
    tab_switch_for(DEFAULT_SCOPE, session, target)
}

/// [`tab_switch`] resolving `session` only inside `owner`'s scope.
pub fn tab_switch_for(owner: &str, session: &str, target: &str) -> Result<String, String> {
    require_non_empty(target, "target")?;
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        let pages = page_targets(s, deadline)?;
        if !pages.iter().any(|page| page.id == target) {
            return Err(Failure::Protocol(format!(
                "no open page with target `{target}`"
            )));
        }
        s.call(
            "Target.activateTarget",
            json!({"targetId": target}),
            deadline,
        )?;
        attach_target(s, target, deadline)?;
        refresh_url(s, deadline)?;
        Ok(format!("switched to tab `{target}` on {}", s.url))
    })
}

// --- searching a page, and the accessibility tree -------------------------------------------

/// Find `query` in the active page's text and report each hit with a short snippet.
pub fn find(session: &str, query: &str) -> Result<String, String> {
    find_for(DEFAULT_SCOPE, session, query, None)
}

/// [`find`] resolving `session` only inside `owner`'s scope; `limit` caps the matches listed.
pub fn find_for(
    owner: &str,
    session: &str,
    query: &str,
    limit: Option<usize>,
) -> Result<String, String> {
    require_non_empty(query, "query")?;
    let limit = limit.unwrap_or(MAX_FIND_MATCHES).clamp(1, MAX_FIND_MATCHES);
    with_session(owner, session, |s| {
        let reply = s.evaluate(&js_find(query, limit, FIND_CONTEXT_CHARS), call_deadline())?;
        render_find(query, reply_value(&reply))
    })
}

/// The accessibility tree of the active page, as role/name/value lines with an index per node.
pub fn a11y(session: &str) -> Result<String, String> {
    a11y_for(DEFAULT_SCOPE, session)
}

/// [`a11y`] resolving `session` only inside `owner`'s scope.
pub fn a11y_for(owner: &str, session: &str) -> Result<String, String> {
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        // Enabling is what makes the tree available; a browser that already exposes it refuses
        // the enable with "already enabled", which is not a failure worth reporting.
        let _ = s.call_page("Accessibility.enable", json!({}), deadline);
        let result = s.call_page("Accessibility.getFullAXTree", json!({}), deadline)?;
        let empty = Vec::new();
        let nodes = result
            .get("nodes")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        Ok(render_ax_tree(nodes))
    })
}

// --- form controls --------------------------------------------------------------------------

/// Set a `<select>`'s value, or toggle a checkbox/radio, dispatching `input` and `change`.
pub fn select(
    session: &str,
    selector: &str,
    value: Option<&str>,
    checked: Option<bool>,
) -> Result<String, String> {
    select_for(DEFAULT_SCOPE, session, selector, value, checked)
}

/// [`select`] resolving `session` only inside `owner`'s scope.
pub fn select_for(
    owner: &str,
    session: &str,
    selector: &str,
    value: Option<&str>,
    checked: Option<bool>,
) -> Result<String, String> {
    require_non_empty(selector, "selector")?;
    if value.is_none() && checked.is_none() {
        return Err(
            "say what to set: `value` for a <select>, `checked` for a checkbox or radio"
                .to_string(),
        );
    }
    with_session(owner, session, |s| {
        let reply = s.evaluate(&js_select(selector, value, checked), call_deadline())?;
        let answer = reply_value(&reply)
            .cloned()
            .ok_or_else(|| no_element(selector))?;
        let status = answer
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match status {
            "selected" => Ok(format!(
                "selected `{}` in {selector}",
                answer
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            )),
            "toggled" => Ok(format!(
                "{selector} is now {}",
                if answer.get("checked").and_then(Value::as_bool) == Some(true) {
                    "checked"
                } else {
                    "unchecked"
                }
            )),
            "no-option" => Err(Failure::Protocol(format!(
                "`{}` is not an option of {selector}",
                value.unwrap_or_default()
            ))),
            "missing-value" => Err(Failure::Protocol(format!(
                "{selector} is a <select>; say which `value` to select"
            ))),
            "not-togglable" => Err(Failure::Protocol(format!(
                "{selector} is a `{}`, not a <select>, checkbox or radio",
                answer
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or("element")
            ))),
            _ => Err(Failure::Protocol(format!(
                "selector matched no element: {selector}"
            ))),
        }
    })
}

/// Submit the form containing `selector`.
pub fn submit(session: &str, selector: &str) -> Result<String, String> {
    submit_for(DEFAULT_SCOPE, session, selector)
}

/// [`submit`] resolving `session` only inside `owner`'s scope.
pub fn submit_for(owner: &str, session: &str, selector: &str) -> Result<String, String> {
    require_non_empty(selector, "selector")?;
    with_session(owner, session, |s| {
        let reply = s.evaluate(&js_submit(selector), call_deadline())?;
        let answer = reply_value(&reply)
            .cloned()
            .ok_or_else(|| no_element(selector))?;
        match answer
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "submitted" => Ok(format!(
                "submitted the form containing {selector}{}",
                match answer.get("action").and_then(Value::as_str) {
                    Some(action) if !action.is_empty() => format!(" (action {action})"),
                    _ => String::new(),
                }
            )),
            "no-form" => Err(Failure::Protocol(format!(
                "{selector} is not inside a form"
            ))),
            _ => Err(no_element(selector)),
        }
    })
}

/// Set `files` on the `<input type=file>` matching `selector`.
///
/// The paths are the caller's business (they must already be canonical and inside the workspace);
/// this only talks to the browser, so a refusal about a path reads the same whether or not the page
/// exists.
pub fn upload(session: &str, selector: &str, files: &[PathBuf]) -> Result<String, String> {
    upload_for(DEFAULT_SCOPE, session, selector, files)
}

/// [`upload`] resolving `session` only inside `owner`'s scope.
pub fn upload_for(
    owner: &str,
    session: &str,
    selector: &str,
    files: &[PathBuf],
) -> Result<String, String> {
    require_non_empty(selector, "selector")?;
    if files.is_empty() {
        return Err("no files to upload".to_string());
    }
    if files.len() > MAX_UPLOAD_FILES {
        return Err(format!(
            "{} files given; one upload may set at most {MAX_UPLOAD_FILES}",
            files.len()
        ));
    }
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        let reply = s.evaluate(&js_file_input(selector), deadline)?;
        match reply_value(&reply).and_then(Value::as_str) {
            None => return Err(no_element(selector)),
            Some("file") => {}
            Some(other) => {
                return Err(Failure::Protocol(format!(
                    "{selector} is a `{other}` input, not a file input"
                )));
            }
        }
        let document = s.call_page("DOM.getDocument", json!({"depth": 0}), deadline)?;
        let root = document
            .pointer("/root/nodeId")
            .and_then(Value::as_i64)
            .ok_or_else(|| Failure::Protocol("the browser returned no document".to_string()))?;
        let found = s.call_page(
            "DOM.querySelector",
            json!({"nodeId": root, "selector": selector}),
            deadline,
        )?;
        let node = found.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
        if node == 0 {
            return Err(no_element(selector));
        }
        let paths: Vec<String> = files
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        s.call_page(
            "DOM.setFileInputFiles",
            json!({"files": paths, "nodeId": node}),
            deadline,
        )?;
        Ok(format!("set {} file(s) on {selector}", files.len()))
    })
}

/// Capture the active page of a live session.
///
/// Unlike [`crate::browser::screenshot`], the page is already open, so what is captured is the
/// page *after* any interaction — a modal that a click opened, a scrolled-to section — and
/// `full_page` can ask for more than the viewport.
pub fn screenshot_session(
    session: &str,
    out_path: &Path,
    format: &str,
    full_page: bool,
    timeout_ms: u64,
) -> Result<String, String> {
    screenshot_session_for(
        DEFAULT_SCOPE,
        session,
        out_path,
        format,
        full_page,
        timeout_ms,
    )
}

/// [`screenshot_session`] resolving `session` only inside `owner`'s scope.
pub fn screenshot_session_for(
    owner: &str,
    session: &str,
    out_path: &Path,
    format: &str,
    full_page: bool,
    timeout_ms: u64,
) -> Result<String, String> {
    if format != "png" && format != "jpeg" {
        return Err(format!(
            "`{format}` is not a screenshot format; use png or jpeg"
        ));
    }
    with_session(owner, session, |s| {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(1_000, 120_000));
        let mut params = json!({"format": format, "captureBeyondViewport": full_page});
        if full_page {
            // Beyond the viewport is only meaningful when the capture comes from the surface
            // rather than from the compositor's current frame.
            params["fromSurface"] = json!(true);
        }
        let result = s.call_page("Page.captureScreenshot", params, deadline)?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| Failure::Protocol("the browser returned no screenshot".to_string()))?;
        let bytes = base64_decode(data).map_err(Failure::Protocol)?;
        if bytes.is_empty() {
            return Err(Failure::Protocol(
                "the browser returned an empty screenshot".to_string(),
            ));
        }
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                Failure::Protocol(format!("cannot create `{}`: {e}", parent.display()))
            })?;
        }
        std::fs::write(out_path, &bytes).map_err(|e| {
            Failure::Protocol(format!("cannot write `{}`: {e}", out_path.display()))
        })?;
        Ok(out_path.display().to_string())
    })
}

// --- rendering the answers -----------------------------------------------------------------

/// `text` cut to `limit` characters, with a marker when something was dropped.
fn clip(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// What [`js_find`] answered, as the text a model reads.
fn render_find(query: &str, value: Option<&Value>) -> Result<String, Failure> {
    let Some(value) = value else {
        return Err(Failure::Protocol(
            "the page returned no search result".to_string(),
        ));
    };
    let count = value.get("count").and_then(Value::as_u64).unwrap_or(0);
    if count == 0 {
        return Ok(format!("no matches for `{query}`"));
    }
    let empty = Vec::new();
    let matches = value
        .get("matches")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let mut body = format!("{count} match(es) for `{query}`:\n");
    for (position, item) in matches.iter().enumerate() {
        let snippet = item
            .get("snippet")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let at = item
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or(position as u64 + 1);
        body.push_str(&format!("  {at}. {snippet}\n"));
    }
    if count as usize > matches.len() {
        body.push_str(&format!(
            "… and {} more match(es) not listed\n",
            count as usize - matches.len()
        ));
    }
    Ok(body)
}

/// The `childIds` of an accessibility node.
fn ax_children(node: &Value) -> Vec<&str> {
    node.get("childIds")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect::<Vec<&str>>())
        .unwrap_or_default()
}

/// One `role`/`name`/`value` field of an accessibility node. CDP wraps each in `{type, value}`.
fn ax_field(node: &Value, name: &str) -> String {
    node.get(name)
        .and_then(|field| field.get("value"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// A full accessibility tree as indented lines, one node each, index first.
///
/// The index is the node's position in this answer — a short handle for "the third button" — and
/// the `backendDOMNodeId`, when the browser supplies one, is the durable address for a later call.
fn render_ax_tree(nodes: &[Value]) -> String {
    let mut by_id: HashMap<&str, &Value> = HashMap::new();
    for node in nodes {
        if let Some(id) = node.get("nodeId").and_then(Value::as_str) {
            by_id.insert(id, node);
        }
    }
    let mut claimed: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for node in nodes {
        for child in ax_children(node) {
            claimed.insert(child);
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0usize;
    for node in nodes {
        let Some(id) = node.get("nodeId").and_then(Value::as_str) else {
            continue;
        };
        if claimed.contains(id) {
            continue;
        }
        walk_ax(node, 0, &by_id, &mut lines, &mut total);
    }
    if total == 0 {
        return "the page exposes no accessibility nodes".to_string();
    }
    let mut body = format!("{total} accessibility node(s):\n");
    body.push_str(&lines.join("\n"));
    if total > lines.len() {
        body.push_str(&format!(
            "\n… and {} more node(s) not listed",
            total - lines.len()
        ));
    }
    body
}

/// One node and its subtree, depth-first. An `ignored` node contributes no line of its own, but
/// its children are still walked at the same depth, so nothing reachable is lost.
fn walk_ax(
    node: &Value,
    depth: usize,
    by_id: &HashMap<&str, &Value>,
    lines: &mut Vec<String>,
    total: &mut usize,
) {
    let ignored = node
        .get("ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !ignored {
        *total += 1;
        if lines.len() < MAX_AX_NODES {
            let role = ax_field(node, "role");
            let role = if role.is_empty() {
                "node".to_string()
            } else {
                role
            };
            let name = ax_field(node, "name");
            let value = ax_field(node, "value");
            let mut line = format!("[{}] {}{role}", lines.len(), "  ".repeat(depth.min(20)));
            if !name.is_empty() {
                line.push_str(&format!(" {:?}", name));
            }
            if !value.is_empty() {
                line.push_str(&format!(" = {:?}", value));
            }
            if let Some(backend) = node.get("backendDOMNodeId").and_then(Value::as_i64) {
                line.push_str(&format!(" (backend #{backend})"));
            }
            lines.push(line);
        }
    }
    let next_depth = if ignored { depth } else { depth + 1 };
    for child in ax_children(node) {
        if let Some(child) = by_id.get(child) {
            walk_ax(child, next_depth, by_id, lines, total);
        }
    }
}

/// Decode the base64 a CDP screenshot arrives in.
///
/// Hand-rolled for the same reason the HTTP GET is: one alphabet, no streaming, and no reason to
/// add a dependency for twenty lines. Whitespace is ignored and `=` ends the payload, which is
/// exactly what the debugger emits.
fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for ch in text.chars() {
        let value = match ch {
            'A'..='Z' => ch as u32 - 'A' as u32,
            'a'..='z' => ch as u32 - 'a' as u32 + 26,
            '0'..='9' => ch as u32 - '0' as u32 + 52,
            '+' => 62,
            '/' => 63,
            '=' => break,
            other if other.is_whitespace() => continue,
            other => {
                return Err(format!(
                    "the browser's screenshot was not base64: `{other}`"
                ));
            }
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

/// The rendered, visible text of the page (`document.body.innerText`).
pub fn text(session: &str) -> Result<String, String> {
    text_for(DEFAULT_SCOPE, session)
}

/// [`text`] resolving `session` only inside `owner`'s scope.
pub fn text_for(owner: &str, session: &str) -> Result<String, String> {
    eval_for(owner, session, &js_text())
}

/// Kill the browser behind `session` and forget it.
pub fn close(session: &str) -> Result<(), String> {
    close_for(DEFAULT_SCOPE, session)
}

/// [`close`] resolving `session` only inside `owner`'s scope.
pub fn close_for(owner: &str, session: &str) -> Result<(), String> {
    let dead = {
        let mut reg = registry()
            .lock()
            .map_err(|_| "browser session registry poisoned".to_string())?;
        reg.remove(&(owner.to_string(), session.to_string()))
            .ok_or_else(|| format!("unknown browser session `{session}`"))?
    };
    dead.shutdown();
    Ok(())
}

/// The ids of every live session in the default scope, sorted.
pub fn list_sessions() -> Vec<String> {
    list_sessions_for(DEFAULT_SCOPE)
}

/// The ids of every live session `owner` holds, sorted.
pub fn list_sessions_for(owner: &str) -> Vec<String> {
    let reg = match registry().lock() {
        Ok(reg) => reg,
        Err(_) => return Vec::new(),
    };
    let mut ids: Vec<String> = reg
        .keys()
        .filter(|(scope, _)| scope == owner)
        .map(|(_, id)| id.clone())
        .collect();
    ids.sort();
    ids
}

/// One line per live session in the default scope: its id, the page it is on, and the
/// debugger endpoint.
pub fn describe_sessions() -> Vec<String> {
    describe_sessions_for(DEFAULT_SCOPE)
}

/// One line per live session `owner` holds.
pub fn describe_sessions_for(owner: &str) -> Vec<String> {
    let reg = match registry().lock() {
        Ok(reg) => reg,
        Err(_) => return Vec::new(),
    };
    let mut lines: Vec<String> = reg
        .iter()
        .filter(|((scope, _), _)| scope == owner)
        .map(|((_, id), session)| format!("{id} {} ({})", session.url, session.endpoint))
        .collect();
    lines.sort();
    lines
}

/// How many sessions the default scope holds. Cheap enough to call from a status line.
pub fn count() -> usize {
    count_for(DEFAULT_SCOPE)
}

/// How many sessions `owner` holds.
pub fn count_for(owner: &str) -> usize {
    registry()
        .lock()
        .map(|reg| reg.keys().filter(|(scope, _)| scope == owner).count())
        .unwrap_or(0)
}

// --- session plumbing ----------------------------------------------------------------------

fn call_deadline() -> Instant {
    Instant::now() + Duration::from_millis(CALL_TIMEOUT_MS)
}

fn require_non_empty(value: &str, name: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("`{name}` must not be empty"));
    }
    Ok(())
}

// --- the steps a trusted interaction is built from -----------------------------------------

/// Scroll the first element matching `selector` to the middle of the viewport.
///
/// Separate from [`measure`] rather than fused with it because the measurement has to be taken
/// *after* the scroll: `getBoundingClientRect` reports where the element is now, and a click
/// dispatched at the old coordinates lands wherever the element used to be.
fn scroll_into_view(session: &mut Session, selector: &str) -> Result<(), Failure> {
    let reply = session.evaluate(&js_scroll_into_view(selector), call_deadline())?;
    match reply_value(&reply) {
        Some(Value::Bool(true)) => Ok(()),
        _ => Err(no_element(selector)),
    }
}

/// Measure the first element matching `selector`, refusing one that occupies no space.
fn measure(session: &mut Session, selector: &str) -> Result<Rect, Failure> {
    let reply = session.evaluate(&js_element_center(selector), call_deadline())?;
    let rect = parse_rect(reply.get("result")).ok_or_else(|| no_element(selector))?;
    if !rect.has_area() {
        return Err(Failure::Protocol(format!(
            "element has no size: {selector}"
        )));
    }
    Ok(rect)
}

/// Focus the first element matching `selector`, or fail when nothing matches.
fn focus(session: &mut Session, selector: &str) -> Result<(), Failure> {
    let reply = session.evaluate(&js_focus(selector), call_deadline())?;
    match reply_value(&reply) {
        Some(Value::Bool(true)) => Ok(()),
        _ => Err(no_element(selector)),
    }
}

/// Empty an `<input>`/`<textarea>` before trusted typing replaces its value.
///
/// A script assignment fires no event, which is harmless here: the characters typed next are
/// trusted input events that carry the *new* value, so whatever tracks the field catches up on
/// the first keystroke. The alternative — selecting all and pressing a key — would leave a
/// selection behind on a page that ignores the key.
fn clear_value(session: &mut Session, selector: &str) -> Result<(), Failure> {
    session.evaluate(&js_clear_value(selector), call_deadline())?;
    Ok(())
}

/// Type `text` as trusted input: one `Input.insertText`, or character events if that is refused.
fn insert_text(session: &mut Session, text: &str) -> Result<(), Failure> {
    if text.is_empty() {
        return Ok(());
    }
    match session.call("Input.insertText", json!({ "text": text }), call_deadline()) {
        Ok(_) => Ok(()),
        // An older or trimmed protocol surface may not implement `insertText`. One `char`
        // event per character produces the same `beforeinput`/`input` pair; it is slower, but
        // it is the same trusted path rather than a fallback to setting `.value`.
        Err(Failure::Protocol(_)) => type_characters(session, text),
        Err(message) => Err(message),
    }
}

/// The last resort for typing: one `char` key event per character.
///
/// Every character is its own round trip, so the loop gets one wall-clock budget for all of
/// them: `CALL_TIMEOUT_MS` per character would let a long text stall a session for hours.
fn type_characters(session: &mut Session, text: &str) -> Result<(), Failure> {
    let deadline = Instant::now() + TYPE_CHARACTERS_TIMEOUT;
    for ch in text.chars() {
        if Instant::now() >= deadline {
            return Err(Failure::Protocol(format!(
                "typing one character at a time exceeded {} s; the rest was not typed",
                TYPE_CHARACTERS_TIMEOUT.as_secs()
            )));
        }
        let mut buffer = [0u8; 4];
        let params = json!({"type": "char", "text": ch.encode_utf8(&mut buffer)});
        let per_call = (Instant::now() + Duration::from_millis(CALL_TIMEOUT_MS)).min(deadline);
        session.call("Input.dispatchKeyEvent", params, per_call)?;
    }
    Ok(())
}

/// The error a selector that matches nothing produces, naming the selector.
fn no_element(selector: &str) -> Failure {
    Failure::Protocol(format!("selector matched no element: {selector}"))
}

/// Run `f` against the session's socket without holding the registry lock.
///
/// The session is taken out of the registry for the duration of the call, so a slow page cannot
/// block [`list_sessions`], and put back if the socket survived. A transport failure means the
/// socket is broken: the browser is killed and the session disappears, which the caller sees as
/// a plain error rather than a session that fails forever.
fn with_session<T>(
    owner: &str,
    id: &str,
    f: impl FnOnce(&mut Session) -> Result<T, Failure>,
) -> Result<T, String> {
    let key = (owner.to_string(), id.to_string());
    let mut session = {
        let mut reg = registry()
            .lock()
            .map_err(|_| "browser session registry poisoned".to_string())?;
        reg.remove(&key)
            .ok_or_else(|| format!("unknown browser session `{id}`"))?
    };
    match f(&mut session) {
        Ok(value) => {
            if let Ok(mut reg) = registry().lock() {
                reg.insert(key, session);
            }
            Ok(value)
        }
        Err(Failure::Protocol(message)) => {
            if let Ok(mut reg) = registry().lock() {
                reg.insert(key, session);
            }
            Err(message)
        }
        Err(Failure::Transport(message)) => {
            session.shutdown();
            Err(message)
        }
    }
}

/// Kill a half-built session and return `message`, so a failed [`open`] leaves no process.
fn abandon(mut child: Child, profile: &Path, message: String) -> String {
    let _ = child.kill();
    let _ = child.wait();
    remove_profile(profile);
    message
}

/// Delete a profile directory, retrying briefly.
///
/// Chromium's helper processes can still be flushing into the profile after the browser
/// process is gone — they re-create `Default/Cache` and friends — so a single `remove_dir_all`
/// is followed by the directory coming back. Nothing depends on it being gone, so a persistent
/// failure is ignored rather than reported; the retries just stop the usual case from leaving
/// litter in the temporary directory.
fn remove_profile(profile: &Path) {
    for attempt in 0..6 {
        std::thread::sleep(Duration::from_millis(if attempt == 0 { 50 } else { 60 }));
        let _ = std::fs::remove_dir_all(profile);
        if !profile.exists() {
            return;
        }
    }
    let _ = std::fs::remove_dir_all(profile);
}

/// A fresh, empty profile directory. Chromium refuses `--remote-debugging-port` with the default
/// one (and would otherwise write to the user's real profile).
fn profile_dir() -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let profile = std::env::temp_dir().join(format!(
        "vikram-cdp-{}-{nanos}-{}",
        std::process::id(),
        counter().load(Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&profile)
        .map_err(|e| format!("cannot create `{}`: {e}", profile.display()))?;
    Ok(profile)
}

/// Spawn headless Chromium with the debugger on port 0 (the OS picks a free one).
fn spawn(bin: &Path, profile: &Path) -> Result<Child, String> {
    vikram_sandbox::session_sockets_needed(
        "browser cdp needs host display and dbus session sockets",
    );
    let log = std::fs::File::create(profile.join(STDERR_FILE)).map_err(|e| {
        format!(
            "cannot write `{}`: {e}",
            profile.join(STDERR_FILE).display()
        )
    })?;
    Command::new(bin)
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-networking")
        .arg("--disable-extensions")
        .arg("--disable-dev-shm-usage")
        .arg("--mute-audio")
        .arg("--hide-scrollbars")
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile.display()))
        // A page target has to exist before the debugger can be attached to one; asking for
        // `about:blank` is the cheapest way to guarantee that.
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .map_err(|e| format!("cannot start `{}`: {e}", bin.display()))
}

/// Wait for `DevToolsActivePort`, quoting the browser's log if it never appears.
fn wait_for_port(profile: &Path, child: &mut Child, timeout: Duration) -> Result<u16, String> {
    let path = profile.join(DEVTOOLS_FILE);
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Some((port, _endpoint)) = parse_devtools_port(&text)
        {
            return Ok(port);
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "the browser exited with {} before it opened a debugger port{}",
                describe_code(status.code()),
                describe_stderr(&read_log(profile))
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the browser opened no debugger port within {} ms{}",
                timeout.as_millis(),
                describe_stderr(&read_log(profile))
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// The browser's last words, so a startup failure says *why*.
fn read_log(profile: &Path) -> String {
    let Ok(mut file) = std::fs::File::open(profile.join(STDERR_FILE)) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let tail = len.saturating_sub(STDERR_BYTES);
    if tail > 0 && std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(tail)).is_err() {
        return String::new();
    }
    let mut buffer = Vec::new();
    if file.take(STDERR_BYTES).read_to_end(&mut buffer).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

/// The WebSocket URL of the browser's first page target, from the DevTools HTTP endpoint.
fn page_endpoint(port: u16) -> Result<String, String> {
    let body = http_get(port, "/json/list")?;
    let targets: Value = serde_json::from_str(&body)
        .map_err(|e| format!("the browser's target list was not JSON: {e}"))?;
    let empty = Vec::new();
    let targets = targets.as_array().unwrap_or(&empty);
    for target in targets {
        if target.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        if let Some(url) = target.get("webSocketDebuggerUrl").and_then(Value::as_str)
            && !url.is_empty()
        {
            return Ok(url.to_string());
        }
    }
    let kinds: Vec<&str> = targets
        .iter()
        .filter_map(|t| t.get("type").and_then(Value::as_str))
        .collect();
    Err(format!(
        "the browser exposes no page target (it offered: {})",
        if kinds.is_empty() {
            "nothing".to_string()
        } else {
            kinds.join(", ")
        }
    ))
}

/// A minimal HTTP/1.1 GET against the loopback DevTools endpoint.
///
/// Hand-rolled rather than routed through the crate's HTTP client: the endpoint is plain
/// `http://127.0.0.1`, and a blocking client built inside a runtime thread is a panic waiting
/// to happen. This request cannot leave the machine.
fn http_get(port: u16, path: &str) -> Result<String, String> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))
        .map_err(|e| format!("cannot reach the browser's debugger on 127.0.0.1:{port}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("cannot configure the debugger connection: {e}"))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\n\
             Connection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("cannot ask the browser for {path}: {e}"))?;
    // Chromium answers with `Content-Length` and then leaves the socket open, so the reply is
    // read until it is *complete* rather than until the peer hangs up.
    let mut raw: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&buffer[..read]);
                if raw.len() > MAX_HTTP_BYTES {
                    return Err(format!("the browser's reply to {path} was too large"));
                }
                if response_is_complete(&raw) {
                    break;
                }
            }
            Err(e) => {
                if response_is_complete(&raw) {
                    break;
                }
                return Err(format!("cannot read the browser's reply to {path}: {e}"));
            }
        }
    }
    parse_http_response(&raw)
}

/// Connect a WebSocket to a `ws://` endpoint, bounding every read and write by `timeout`.
fn connect(endpoint: &str, port: u16, timeout: Duration) -> Result<WebSocket<TcpStream>, String> {
    match parse_ws_url(endpoint) {
        Some((_host, advertised, _path)) if advertised == port => {}
        Some((_host, advertised, _path)) => {
            return Err(format!(
                "the browser advertised `{endpoint}` on port {advertised}, not {port}"
            ));
        }
        None => return Err(format!("`{endpoint}` is not a ws:// URL")),
    }
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let stream = TcpStream::connect_timeout(&address, timeout)
        .map_err(|e| format!("cannot connect to the debugger socket: {e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| format!("cannot configure the debugger socket: {e}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| format!("cannot configure the debugger socket: {e}"))?;
    tungstenite::client::client(endpoint, stream)
        .map(|(socket, _response)| socket)
        .map_err(|e| format!("the debugger handshake failed: {e}"))
}

/// Navigate an open session and give the page a chance to finish loading.
fn navigate_to(session: &mut Session, url: &str, deadline: Instant) -> Result<(), Failure> {
    validate_url(url).map_err(Failure::Protocol)?;
    let result = session.call_page("Page.navigate", json!({"url": url}), deadline)?;
    if let Some(problem) = result.get("errorText").and_then(Value::as_str) {
        return Err(Failure::Protocol(format!(
            "the browser could not load {url}: {problem}"
        )));
    }
    // Not an event subscription: `Page.navigate` resolves before subresources are done, so the
    // page is polled until it says it is complete. A page that never gets there is not an error
    // — it may be waiting on something only a later call can supply.
    let stop = Instant::now() + Duration::from_millis(LOAD_TIMEOUT_MS);
    while Instant::now() < stop {
        match session.evaluate("document.readyState", call_deadline()) {
            Ok(result) => {
                if describe_value(result.get("result")).contains("complete") {
                    break;
                }
            }
            Err(Failure::Transport(message)) => return Err(Failure::Transport(message)),
            Err(Failure::Protocol(_)) => break,
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    // A redirect is the page's choice, not the caller's: what it ended on must pass the same
    // scheme policy the requested URL did, or an allowed https:// page could land the session
    // on a file: page nobody approved. The landed URL is also what the session reports.
    let landed = session.evaluate("location.href", call_deadline())?;
    let landed = describe_value(landed.get("result"));
    validate_url(&landed).map_err(|e| {
        Failure::Protocol(format!("the page navigated somewhere policy forbids: {e}"))
    })?;
    session.url = landed;
    Ok(())
}

// --- pure helpers --------------------------------------------------------------------------

/// The port and browser endpoint from a `DevToolsActivePort` file.
///
/// The file is two lines: the port Chromium picked, then the browser's WebSocket path.
fn parse_devtools_port(text: &str) -> Option<(u16, String)> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let port = lines.next()?.parse::<u16>().ok()?;
    let path = lines.next().unwrap_or_default().to_string();
    Some((port, path))
}

/// `("127.0.0.1", 9222, "/devtools/page/…")` from `ws://127.0.0.1:9222/devtools/page/…`.
fn parse_ws_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url
        .strip_prefix("ws://")
        .or_else(|| url.strip_prefix("WS://"))?;
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()?),
        None => (authority, 80),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port, path.to_string()))
}

/// Whether `raw` already holds a whole HTTP reply.
///
/// Chromium does not close the connection after answering, so the reader has to decide for
/// itself when to stop: `Content-Length` bytes past the header, a terminating chunk, or — with
/// neither header — the peer hanging up.
fn response_is_complete(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    let Some(split) = text.find("\r\n\r\n") else {
        return false;
    };
    let head = &text[..split];
    let body = &text[split + 4..];
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return body.ends_with("0\r\n\r\n");
    }
    match content_length(head) {
        Some(length) => body.len() >= length,
        None => false,
    }
}

/// The `Content-Length` of a header block, if it names one.
fn content_length(head: &str) -> Option<usize> {
    for line in head.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            return value.trim().parse::<usize>().ok();
        }
    }
    None
}

/// The body of an HTTP/1.1 reply, or an error naming the status line.
///
/// Chromium answers these requests with `Content-Length`; chunked framing is handled anyway
/// because it costs a dozen lines and a silent truncation would be hard to diagnose. The reply
/// is decoded as bytes, not as a lossy string: a chunk's size counts raw bytes, and slicing a
/// `String` at those offsets can land mid-character — or past the end, once `U+FFFD` has
/// replaced invalid bytes and changed the lengths.
fn parse_http_response(raw: &[u8]) -> Result<String, String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "the debugger's reply had no header terminator".to_string())?;
    let (head, body) = (&raw[..split], &raw[split + 4..]);
    let head = String::from_utf8_lossy(head);
    let status = head.lines().next().unwrap_or_default();
    if !status.contains(" 200") {
        return Err(format!("the debugger refused the request: {status}"));
    }
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return dechunk(body);
    }
    Ok(String::from_utf8_lossy(body).into_owned())
}

/// Decode HTTP chunked framing.
fn dechunk(body: &[u8]) -> Result<String, String> {
    let mut out = String::with_capacity(body.len());
    let mut cursor = 0usize;
    while cursor < body.len() {
        let line_end = body[cursor..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .map(|at| at + cursor)
            .ok_or_else(|| "a chunk header was unterminated".to_string())?;
        let header = String::from_utf8_lossy(&body[cursor..line_end]);
        let size_text = header.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| format!("`{size_text}` is not a chunk size"))?;
        if size == 0 {
            return Ok(out);
        }
        let start = line_end + 2;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= body.len())
            .ok_or_else(|| "a chunk ran past the end of the reply".to_string())?;
        out.push_str(&String::from_utf8_lossy(&body[start..end]));
        cursor = end + 2;
    }
    Ok(out)
}

/// A JavaScript string literal for `text`. JSON escaping is valid JavaScript escaping.
fn js_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

/// JavaScript that measures the first element matching `selector`.
///
/// The reply is `null` when nothing matches and otherwise the centre of the element's viewport
/// box plus the box's own size: enough to aim a mouse event, and enough to notice an element
/// that is present but has no size to aim at.
pub fn js_element_center(selector: &str) -> String {
    let sel = js_string(selector);
    format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return null; \
             const r = el.getBoundingClientRect(); \
             return {{x: r.left + r.width/2, y: r.top + r.height/2, w: r.width, h: r.height}}; }})()"
    )
}

/// JavaScript that scrolls the first element matching `selector` to the middle of the viewport.
///
/// Reports whether the element existed at all, so a vanished target is an error naming the
/// selector rather than a mouse event at the origin.
pub fn js_scroll_into_view(selector: &str) -> String {
    let sel = js_string(selector);
    format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return false; \
             el.scrollIntoView({{block: 'center', inline: 'center'}}); return true; }})()"
    )
}

/// JavaScript that focuses the first element matching `selector`, reporting whether it existed.
pub fn js_focus(selector: &str) -> String {
    let sel = js_string(selector);
    format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return false; \
             el.focus(); return true; }})()"
    )
}

/// JavaScript that empties an `<input>`/`<textarea>` before trusted typing replaces its value.
///
/// Only those two elements have a `value` worth clearing. A `contentEditable` is left alone:
/// emptying its `textContent` would drop the caret the next keystrokes are inserted at, which is
/// precisely what typing into one depends on.
pub fn js_clear_value(selector: &str) -> String {
    let sel = js_string(selector);
    format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return false; \
             const tag = el.tagName; \
             if (tag === 'INPUT' || tag === 'TEXTAREA') {{ el.value = ''; }} \
             return true; }})()"
    )
}

/// JavaScript that returns the page's visible text.
pub fn js_text() -> String {
    "(() => { const body = document.body; return body ? body.innerText : ''; })()".to_string()
}

/// JavaScript that finds `query` in the page's text nodes, case-insensitively.
///
/// Text nodes rather than `document.body.innerText`, because a snippet has to know *where* a hit
/// was to cut a window around it. `count` is the true number of hits; `matches` stops at `limit`
/// so a word that appears a thousand times cannot flood the answer.
pub fn js_find(query: &str, limit: usize, context: usize) -> String {
    let query = js_string(query);
    format!(
        "(() => {{ const needle = ({query} || '').toLowerCase(); \
             if (!needle) return {{count: 0, matches: []}}; \
             const root = document.body || document.documentElement; \
             if (!root) return {{count: 0, matches: []}}; \
             const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT); \
             const matches = []; let count = 0; let node; \
             while ((node = walker.nextNode())) {{ \
               const text = node.nodeValue || ''; if (!text) continue; \
               const lower = text.toLowerCase(); let from = 0; \
               while (true) {{ \
                 const at = lower.indexOf(needle, from); if (at < 0) break; \
                 count += 1; \
                 if (matches.length < {limit}) {{ \
                   const start = Math.max(0, at - {context}); \
                   const end = Math.min(text.length, at + needle.length + {context}); \
                   const snippet = (start > 0 ? '…' : '') + text.slice(start, end).trim() + \
                     (end < text.length ? '…' : ''); \
                   matches.push({{index: count, snippet: snippet}}); \
                 }} \
                 from = at + needle.length; \
               }} \
             }} \
             return {{count: count, matches: matches}}; }})()"
    )
}

/// JavaScript that sets a `<select>`'s value or toggles a checkbox/radio.
///
/// Both paths dispatch `input` and `change` after the state is set: a framework tracking its own
/// copy of the value only learns about a script assignment from the event. A checkbox's handler for
/// `click` does not run — this sets the state and announces it, it does not press the control; use
/// `browser.click` when the page's own click handler is what matters. A `<select>` accepts an
/// option's `value`, or failing that its visible text, because that is what a caller reads off the
/// page. `null` for `value`/`checked` means "not given".
pub fn js_select(selector: &str, value: Option<&str>, checked: Option<bool>) -> String {
    let sel = js_string(selector);
    let value = match value {
        Some(value) => js_string(value),
        None => "null".to_string(),
    };
    let checked = match checked {
        Some(checked) => checked.to_string(),
        None => "null".to_string(),
    };
    format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return null; \
             const tag = el.tagName; \
             if (tag === 'SELECT') {{ \
               if ({value} === null) return {{status: 'missing-value'}}; \
               const options = Array.prototype.slice.call(el.options); \
               const chosen = options.find(o => o.value === {value}) || \
                 options.find(o => (o.text || '').trim() === {value}); \
               if (!chosen) return {{status: 'no-option'}}; \
               el.value = chosen.value; \
               el.dispatchEvent(new Event('input', {{bubbles: true}})); \
               el.dispatchEvent(new Event('change', {{bubbles: true}})); \
               return {{status: 'selected', value: el.value}}; \
             }} \
             if (tag === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) {{ \
               const next = ({checked} === null) ? !el.checked : {checked}; \
               el.checked = next; \
               el.dispatchEvent(new Event('input', {{bubbles: true}})); \
               el.dispatchEvent(new Event('change', {{bubbles: true}})); \
               return {{status: 'toggled', checked: el.checked}}; \
             }} \
             return {{status: 'not-togglable', tag: tag.toLowerCase()}}; }})()"
    )
}

/// JavaScript that submits the form containing `selector`.
///
/// `requestSubmit()` is preferred because it runs validation and fires `submit`; `form.submit()`
/// is the fallback for a page that removed it, and it is the browser's own submit path either way.
pub fn js_submit(selector: &str) -> String {
    let sel = js_string(selector);
    format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return null; \
             const form = el.tagName === 'FORM' ? el : el.form; \
             if (!form) return {{status: 'no-form'}}; \
             const action = form.getAttribute('action') || ''; \
             if (typeof form.requestSubmit === 'function') {{ form.requestSubmit(); }} \
             else {{ form.submit(); }} \
             return {{status: 'submitted', action: action}}; }})()"
    )
}

/// JavaScript that reports the `type` of the element matching `selector`, so an upload can refuse
/// an input that is not a file input before the DOM domain is asked to set files on it.
pub fn js_file_input(selector: &str) -> String {
    let sel = js_string(selector);
    format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return null; \
             return el.type || ''; }})()"
    )
}

/// The `value` inside a `Runtime.evaluate` reply, ignoring its `type` wrapper.
fn reply_value(reply: &Value) -> Option<&Value> {
    reply.get("result")?.get("value")
}

/// An element's viewport box, as [`js_element_center`] reported it.
///
/// The centre is what a mouse event needs; the size is kept because an element that measures as
/// a point — `display: none`, or inside a hidden ancestor — cannot be clicked meaningfully.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect {
    /// Centre, in CSS pixels from the viewport's left edge.
    x: f64,
    /// Centre, in CSS pixels from the viewport's top edge.
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    /// Whether the element occupies any space at all.
    fn has_area(&self) -> bool {
        self.w > 0.0 && self.h > 0.0
    }
}

/// The box in a `Runtime.evaluate` reply, or `None` when the script returned `null`.
///
/// `None` covers both halves of "no element": the reply carries `value: null`, and `value` may
/// be absent entirely when the script returned something unserializable.
fn parse_rect(result: Option<&Value>) -> Option<Rect> {
    let value = result?.get("value")?;
    let field = |name: &str| value.get(name).and_then(Value::as_f64);
    Some(Rect {
        x: field("x")?,
        y: field("y")?,
        w: field("w")?,
        h: field("h")?,
    })
}

/// The parameters of a `mousePressed`/`mouseReleased` event at `(x, y)`.
///
/// A left button and a click count of one are what turn the pair into a click; the browser fills
/// in everything else — the pointer type, the target, the event's own timestamps — itself.
fn mouse_params(kind: &str, x: f64, y: f64) -> Value {
    json!({"type": kind, "x": x, "y": y, "button": "left", "clickCount": 1})
}

/// The parameters of the wheel event that carries a scroll of `delta_x`/`delta_y`.
fn wheel_params(delta_x: i64, delta_y: i64) -> Value {
    json!({
        "type": "mouseWheel",
        "x": 0,
        "y": 0,
        "deltaX": delta_x,
        "deltaY": delta_y
    })
}

/// CDP's modifier bit for Alt/Option.
const MOD_ALT: i64 = 1;
/// CDP's modifier bit for Control.
const MOD_CTRL: i64 = 2;
/// CDP's modifier bit for Meta/Command.
const MOD_META: i64 = 4;
/// CDP's modifier bit for Shift.
const MOD_SHIFT: i64 = 8;

/// One key press, parsed from a combination like `ctrl+l` or a name like `Enter`.
#[derive(Debug, Clone, PartialEq)]
struct KeyStroke {
    /// `KeyboardEvent.key`.
    key: String,
    /// `KeyboardEvent.code`; empty when the name has no obvious code.
    code: String,
    /// The modifiers bitmask CDP expects: alt 1, ctrl 2, meta 4, shift 8.
    modifiers: i64,
    /// What the press would insert, if anything. `None` for Tab, the arrows and modified keys.
    text: Option<String>,
    /// The Windows virtual-key code, which is what makes Enter, Tab and the arrows *act*
    /// rather than merely be observed.
    vk: Option<i64>,
}

impl KeyStroke {
    /// The `Input.dispatchKeyEvent` parameters that press this key.
    fn down_params(&self) -> Value {
        let mut params = self.bare_params("keyDown");
        if let Some(text) = &self.text {
            params["text"] = json!(text);
            params["unmodifiedText"] = json!(text);
        }
        if let Some(vk) = self.vk {
            params["windowsVirtualKeyCode"] = json!(vk);
            params["nativeVirtualKeyCode"] = json!(vk);
        }
        params
    }

    /// The `Input.dispatchKeyEvent` parameters that release it.
    fn up_params(&self) -> Value {
        let mut params = self.bare_params("keyUp");
        if let Some(vk) = self.vk {
            params["windowsVirtualKeyCode"] = json!(vk);
            params["nativeVirtualKeyCode"] = json!(vk);
        }
        params
    }

    fn bare_params(&self, kind: &str) -> Value {
        json!({
            "type": kind,
            "key": self.key.as_str(),
            "code": self.code.as_str(),
            "modifiers": self.modifiers
        })
    }
}

/// Parse `combo` into one key press: `ctrl+l`, `shift+Tab`, `Meta+ArrowDown`, `Enter`, `a`.
///
/// `None` when the combination is empty or names a modifier that is not one, so `hyper+a` is
/// refused rather than sent as a key called `hyper`. A trailing `+` names the plus key itself,
/// which is the one key whose name collides with the separator — but only when the combination
/// says so twice (`ctrl++`) or is nothing but `+`, because `ctrl+` on its own is a typo rather
/// than a keystroke.
fn parse_key_combo(combo: &str) -> Option<KeyStroke> {
    let combo = combo.trim();
    if combo.is_empty() {
        return None;
    }
    let (modifier_part, key_part) = match combo.rsplit_once('+') {
        Some((head, "")) if head.is_empty() || head.ends_with('+') => {
            (head.strip_suffix('+').unwrap_or(""), "+")
        }
        Some((_, "")) => return None,
        Some((head, tail)) => (head, tail),
        None => ("", combo),
    };
    let mut modifiers = 0i64;
    for token in modifier_part.split('+').filter(|part| !part.is_empty()) {
        modifiers |= modifier_bit(token)?;
    }
    Some(key_stroke(key_part, modifiers))
}

/// The CDP bit for one modifier name, or `None` when it is not a modifier.
fn modifier_bit(token: &str) -> Option<i64> {
    match token.trim().to_ascii_lowercase().as_str() {
        "alt" | "option" => Some(MOD_ALT),
        "ctrl" | "control" => Some(MOD_CTRL),
        "meta" | "cmd" | "command" | "super" => Some(MOD_META),
        "shift" => Some(MOD_SHIFT),
        _ => None,
    }
}

/// The key called `name`, held with `modifiers`.
///
/// A name in [`named_key`] wins over the single-character reading, so `Tab` is a tab key and not
/// the letter T; anything else of one character is that character, and any other name is passed
/// through as a key of that name rather than refused.
fn key_stroke(name: &str, modifiers: i64) -> KeyStroke {
    let lower = name.to_ascii_lowercase();
    if let Some((key, code, vk, text)) = named_key(&lower) {
        return KeyStroke {
            key: key.to_string(),
            code: code.to_string(),
            modifiers,
            text: text.map(str::to_string),
            vk,
        };
    }
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        // Shift turns a letter into its upper-case self, which is what the page would see.
        let ch = if modifiers & MOD_SHIFT != 0 {
            ch.to_ascii_uppercase()
        } else {
            ch
        };
        // A chord is a shortcut, not text: `ctrl+l` must not insert an `l` into the page.
        let chorded = modifiers & (MOD_ALT | MOD_CTRL | MOD_META) != 0;
        return KeyStroke {
            key: ch.to_string(),
            code: char_code(ch),
            modifiers,
            text: (!chorded).then(|| ch.to_string()),
            vk: None,
        };
    }
    KeyStroke {
        key: name.to_string(),
        code: String::new(),
        modifiers,
        text: None,
        vk: None,
    }
}

/// The keys with a name of their own: `(key, code, virtual-key code, text)`.
///
/// The virtual-key code is what makes the browser act on the press rather than merely deliver
/// it — a `Tab` without one moves nothing. `None` stands for "no text is inserted": Enter gets
/// `\r` because that is what submits a form and confirms a dialog.
fn named_key(
    lower: &str,
) -> Option<(
    &'static str,
    &'static str,
    Option<i64>,
    Option<&'static str>,
)> {
    let entry = match lower {
        "enter" | "return" => ("Enter", "Enter", Some(13), Some("\r")),
        "tab" => ("Tab", "Tab", Some(9), None),
        "escape" | "esc" => ("Escape", "Escape", Some(27), None),
        "backspace" => ("Backspace", "Backspace", Some(8), None),
        "delete" | "del" => ("Delete", "Delete", Some(46), None),
        "space" | "spacebar" => (" ", "Space", Some(32), Some(" ")),
        "arrowup" | "up" => ("ArrowUp", "ArrowUp", Some(38), None),
        "arrowdown" | "down" => ("ArrowDown", "ArrowDown", Some(40), None),
        "arrowleft" | "left" => ("ArrowLeft", "ArrowLeft", Some(37), None),
        "arrowright" | "right" => ("ArrowRight", "ArrowRight", Some(39), None),
        "home" => ("Home", "Home", Some(36), None),
        "end" => ("End", "End", Some(35), None),
        "pageup" => ("PageUp", "PageUp", Some(33), None),
        "pagedown" => ("PageDown", "PageDown", Some(34), None),
        _ => return None,
    };
    Some(entry)
}

/// `KeyboardEvent.code` for a printable character: `l` is `KeyL`, `7` is `Digit7`.
fn char_code(ch: char) -> String {
    if ch.is_ascii_alphabetic() {
        format!("Key{}", ch.to_ascii_uppercase())
    } else if ch.is_ascii_digit() {
        format!("Digit{ch}")
    } else {
        String::new()
    }
}

/// A `Runtime.evaluate` reply's value as text: strings verbatim, everything else as JSON.
fn describe_value(result: Option<&Value>) -> String {
    let Some(result) = result else {
        return "undefined".to_string();
    };
    match result.get("value") {
        Some(Value::String(text)) => text.clone(),
        Some(value) => serde_json::to_string(value).unwrap_or_else(|_| value.to_string()),
        None => match result.get("type").and_then(Value::as_str) {
            Some(kind) if kind != "undefined" => format!("<{kind} with no serializable value>"),
            _ => "undefined".to_string(),
        },
    }
}

/// Console output and page errors, recorded inside the page.
///
/// A CDP `Log`/`Runtime` subscription hears events only while the socket is read continuously, and
/// this session sends a request and reads its reply. So a recorder is installed into the page and
/// read back on demand, and the trade is stated instead of hidden: entries logged before the
/// recorder ran are not in the list. `clear` empties the list after reading it, so the next call
/// reports only what happened since.
pub fn console(session: &str, clear: bool) -> Result<String, String> {
    console_for(DEFAULT_SCOPE, session, clear)
}

/// [`console`] resolving `session` only inside `owner`'s scope.
pub fn console_for(owner: &str, session: &str, clear: bool) -> Result<String, String> {
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        s.evaluate(CONSOLE_RECORDER, deadline)?;
        let value = s.evaluate(&js_console_read(clear), deadline)?;
        Ok(describe_value(value.get("result")))
    })
}

/// The console recorder, installed once per document.
///
/// Wrapping `console.*` keeps the original call, so the operator's own DevTools and the page see
/// exactly what they saw before; only a copy is kept. `error` and `unhandledrejection` are hooked
/// as well, because a page that fails silently is the case this tool exists for.
const CONSOLE_RECORDER: &str = r#"(() => {
  if (window.__vikramConsole) return 'already recording';
  const rec = { entries: [], limit: 500 };
  window.__vikramConsole = rec;
  const push = (level, args) => {
    try {
      const text = args.map((a) => {
        if (typeof a === 'string') return a;
        try { return JSON.stringify(a); } catch (_) { return String(a); }
      }).join(' ');
      rec.entries.push({ level: level, at: Date.now(), text: text.slice(0, 2000) });
      if (rec.entries.length > rec.limit) rec.entries.shift();
    } catch (_) {}
  };
  ['log', 'info', 'warn', 'error', 'debug'].forEach((level) => {
    const original = typeof console[level] === 'function' ? console[level].bind(console) : null;
    console[level] = (...args) => { push(level, args); if (original) original(...args); };
  });
  window.addEventListener('error', (e) => push('uncaught', [e.message + ' @ ' + (e.filename || '?') + ':' + (e.lineno || 0)]));
  window.addEventListener('unhandledrejection', (e) => push('unhandledrejection', [String(e.reason)]));
  return 'recording';
})()"#;

/// The read half of the console recorder, as one expression.
fn js_console_read(clear: bool) -> String {
    format!(
        "(() => {{ const r = window.__vikramConsole; const out = r ? r.entries.slice() : []; \
         if (r && {clear}) r.entries.length = 0; return out; }})()"
    )
}

/// Requests the page made, from two sources that answer different questions.
///
/// The recorder wraps `fetch` and `XMLHttpRequest`, which is the only way to see a request that
/// failed or a status code the page handled. `performance`'s resource entries cover everything the
/// document loaded by other means (images, stylesheets, scripts) and survive a reload the recorder
/// does not, so both are reported and labelled by `kind`.
pub fn network(session: &str, clear: bool) -> Result<String, String> {
    network_for(DEFAULT_SCOPE, session, clear)
}

/// [`network`] resolving `session` only inside `owner`'s scope.
pub fn network_for(owner: &str, session: &str, clear: bool) -> Result<String, String> {
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        s.evaluate(NETWORK_RECORDER, deadline)?;
        let value = s.evaluate(&js_network_read(clear), deadline)?;
        Ok(describe_value(value.get("result")))
    })
}

/// The network recorder, installed once per document.
const NETWORK_RECORDER: &str = r#"(() => {
  if (window.__vikramNetwork) return 'already recording';
  const rec = { entries: [], limit: 300 };
  window.__vikramNetwork = rec;
  const push = (entry) => { rec.entries.push(entry); if (rec.entries.length > rec.limit) rec.entries.shift(); };
  if (typeof window.fetch === 'function') {
    const original = window.fetch;
    window.fetch = function (input, init) {
      const started = Date.now();
      const url = (typeof input === 'string') ? input : (input && input.url) || String(input);
      const method = String((init && init.method) || (input && input.method) || 'GET').toUpperCase();
      return original.apply(this, arguments).then((response) => {
        push({ kind: 'fetch', method: method, url: String(url), status: response.status, ok: response.ok, ms: Date.now() - started });
        return response;
      }, (error) => {
        push({ kind: 'fetch', method: method, url: String(url), status: 0, ok: false, ms: Date.now() - started, error: String(error) });
        throw error;
      });
    };
  }
  const open = XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open = function (method, url) {
    this.__vikramMethod = String(method || 'GET').toUpperCase();
    this.__vikramUrl = String(url || '');
    return open.apply(this, arguments);
  };
  const send = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.send = function () {
    const started = Date.now();
    const xhr = this;
    xhr.addEventListener('loadend', () => push({
      kind: 'xhr',
      method: xhr.__vikramMethod || 'GET',
      url: String(xhr.responseURL || xhr.__vikramUrl || ''),
      status: xhr.status,
      ok: xhr.status >= 200 && xhr.status < 400,
      ms: Date.now() - started
    }));
    return send.apply(this, arguments);
  };
  return 'recording';
})()"#;

/// The read half of the network recorder, as one expression.
fn js_network_read(clear: bool) -> String {
    format!(
        "(() => {{ const r = window.__vikramNetwork; const hooked = r ? r.entries.slice() : []; \
         if (r && {clear}) r.entries.length = 0; \
         const resources = performance.getEntriesByType('resource').map((e) => \
           ({{ kind: 'resource', method: 'GET', url: e.name, status: 200, ok: true, \
              ms: Math.round(e.duration), bytes: e.transferSize }})); \
         return {{ hooked: hooked, resources: resources }}; }})()"
    )
}

/// The page's own performance counters: the numbers `Performance.getMetrics` reports for the
/// document the session is driving, plus the navigation timing that says where the load time went.
pub fn perf(session: &str) -> Result<String, String> {
    perf_for(DEFAULT_SCOPE, session)
}

/// [`perf`] resolving `session` only inside `owner`'s scope.
pub fn perf_for(owner: &str, session: &str) -> Result<String, String> {
    with_session(owner, session, |s| {
        let deadline = call_deadline();
        s.call_page("Performance.enable", json!({}), deadline)?;
        let reply = s.call_page("Performance.getMetrics", json!({}), deadline)?;
        let metrics = reply
            .get("metrics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = String::from("metric\tvalue\n");
        for metric in &metrics {
            let name = metric.get("name").and_then(Value::as_str).unwrap_or("?");
            let value = metric.get("value").and_then(Value::as_f64).unwrap_or(0.0);
            out.push_str(&format!("{name}\t{}\n", round_metric(value)));
        }
        let timing = s.evaluate(NAVIGATION_TIMING, deadline)?;
        out.push('\n');
        out.push_str(&describe_value(timing.get("result")));
        Ok(out)
    })
}

/// Whole numbers for counts and milliseconds, two decimals elsewhere: a counter printed as
/// `1234.0000000000002` is how a report loses its reader.
fn round_metric(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
    }
}

/// Navigation timing, as one JSON object the model can read.
const NAVIGATION_TIMING: &str = r#"(() => {
  const nav = performance.getEntriesByType('navigation')[0];
  if (!nav) return { note: 'no navigation timing on this document' };
  const ms = (value) => Math.round(value);
  return {
    ttfb_ms: ms(nav.responseStart),
    dom_content_loaded_ms: ms(nav.domContentLoadedEventEnd),
    load_ms: ms(nav.loadEventEnd),
    dns_ms: ms(nav.domainLookupEnd - nav.domainLookupStart),
    connect_ms: ms(nav.connectEnd - nav.connectStart),
    transfer_ms: ms(nav.responseEnd - nav.responseStart),
    resources: performance.getEntriesByType('resource').length
  };
})()"#;

/// Heap usage for the page's JavaScript, as reported by the browser.
///
/// A full heap snapshot is a stream of tens of megabytes meant for a profiler's UI, and a turn that
/// asked for "memory" wants a number, so this reports the counters instead and says so.
pub fn heap(session: &str) -> Result<String, String> {
    heap_for(DEFAULT_SCOPE, session)
}

/// [`heap`] resolving `session` only inside `owner`'s scope.
pub fn heap_for(owner: &str, session: &str) -> Result<String, String> {
    with_session(owner, session, |s| {
        let usage = s.call_page("Runtime.getHeapUsage", json!({}), call_deadline())?;
        let field = |name: &str| usage.get(name).and_then(Value::as_f64).unwrap_or(0.0);
        Ok(format!(
            "js heap used\t{}\njs heap total\t{}\nembedder heap\t{}\nbacking storage\t{}\n\n\
             a full heap snapshot is a stream the profiler reads, not a tool result",
            mib(field("usedSize")),
            mib(field("totalSize")),
            mib(field("embedderHeapUsedSize")),
            mib(field("backingStorageSize")),
        ))
    })
}

/// Bytes as mebibytes, the unit a heap figure is read in.
fn mib(bytes: f64) -> String {
    format!("{:.2} MiB ({:.0} bytes)", bytes / (1024.0 * 1024.0), bytes)
}

/// A Lighthouse audit of the page the session is driving, run by the `lighthouse` CLI.
///
/// Lighthouse is not a CDP command and nothing here reimplements it: the audit is the CLI's, run
/// against the page's own URL in a browser of its own, so the numbers are the published ones and
/// the page being inspected is not disturbed. A machine without the CLI is told so, with the
/// command that installs it, rather than being handed a score from nowhere.
pub fn lighthouse(session: &str, categories: Option<&str>) -> Result<String, String> {
    lighthouse_for(DEFAULT_SCOPE, session, categories)
}

/// [`lighthouse`] resolving `session` only inside `owner`'s scope.
pub fn lighthouse_for(
    owner: &str,
    session: &str,
    categories: Option<&str>,
) -> Result<String, String> {
    with_session(owner, session, |s| {
        refresh_url(s, call_deadline())?;
        let url = s.url.clone();
        run_lighthouse(&url, categories).map_err(Failure::Protocol)
    })
}

/// How long an audit may run before it is killed. Lighthouse's own default budget is generous, and
/// a home page on a slow link is not a hung audit.
const LIGHTHOUSE_TIMEOUT: Duration = Duration::from_secs(180);

/// Run the CLI against `url` and render its category scores.
fn run_lighthouse(url: &str, categories: Option<&str>) -> Result<String, String> {
    use std::process::{Command, Stdio};

    vikram_sandbox::session_sockets_needed(
        "lighthouse audit needs host display and dbus session sockets",
    );
    validate_url(url)?;
    let output_path = std::env::temp_dir().join(format!(
        "vikram-lighthouse-{}-{}.json",
        std::process::id(),
        counter().fetch_add(1, Ordering::Relaxed)
    ));
    let mut command = Command::new("lighthouse");
    command
        .arg(url)
        .arg("--quiet")
        .arg("--output=json")
        .arg(format!("--output-path={}", output_path.display()))
        .arg("--chrome-flags=--headless=new --no-sandbox")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(categories) = categories.map(str::trim).filter(|c| !c.is_empty()) {
        command.arg(format!("--only-categories={categories}"));
    }
    let mut child = command.spawn().map_err(|error| {
        format!("cannot run `lighthouse` ({error}); install it with `npm i -g lighthouse`")
    })?;
    let deadline = Instant::now() + LIGHTHOUSE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    remove_profile(&output_path);
                    return Err(format!("lighthouse exited with {status}"));
                }
                break;
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                remove_profile(&output_path);
                return Err(format!(
                    "lighthouse did not finish within {}s",
                    LIGHTHOUSE_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(error) => {
                remove_profile(&output_path);
                return Err(format!("cannot wait for lighthouse: {error}"));
            }
        }
    }
    let text = std::fs::read_to_string(&output_path)
        .map_err(|error| format!("lighthouse wrote no report: {error}"))?;
    remove_profile(&output_path);
    let report: Value =
        serde_json::from_str(&text).map_err(|error| format!("lighthouse report: {error}"))?;
    let mut out = String::from("category\tscore\n");
    if let Some(categories) = report.get("categories").and_then(Value::as_object) {
        for (name, category) in categories {
            let score = category.get("score").and_then(Value::as_f64).unwrap_or(0.0);
            out.push_str(&format!("{name}\t{:.0}\n", score * 100.0));
        }
    }
    let failing = report
        .get("audits")
        .and_then(Value::as_object)
        .map(|audits| {
            audits
                .iter()
                .filter(|(_, audit)| {
                    let score = audit.get("score").and_then(Value::as_f64);
                    matches!(score, Some(score) if score < 0.9)
                })
                .map(|(name, _)| name.clone())
                .take(10)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !failing.is_empty() {
        out.push_str("\naudits below 90: ");
        out.push_str(&failing.join(", "));
    }
    Ok(out)
}

/// `code: message` from a CDP `error` object.
fn describe_cdp_error(error: &Value) -> String {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("no message");
    match code {
        Some(code) => format!("{code}: {message}"),
        None => message.to_string(),
    }
}

/// The most specific explanation a `Runtime.evaluate` exception carries.
fn describe_exception(result: &Value) -> String {
    let details = result.get("exceptionDetails").unwrap_or(&Value::Null);
    if let Some(description) = details
        .get("exception")
        .and_then(|e| e.get("description"))
        .and_then(Value::as_str)
    {
        return first_line(description);
    }
    if let Some(text) = details.get("text").and_then(Value::as_str) {
        return first_line(text);
    }
    "the script failed without an explanation".to_string()
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or(text).trim().to_string()
}

/// A session whose socket is a real WebSocket loopback pair: the far end answers every CDP
/// request with a fixed string result, enough to prove which owner may reach the session.
#[cfg(test)]
fn fake_session() -> Session {
    fake_session_with(|_| json!({"result": {"type": "string", "value": "pong"}}))
}

/// [`fake_session`] whose far end builds each reply's `result` from the request, so a test can
/// script what the browser answers.
#[cfg(test)]
fn fake_session_with(answer: impl Fn(&Value) -> Value + Send + 'static) -> Session {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake browser");
    let port = listener.local_addr().expect("local addr").port();
    std::thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let Ok(mut socket) = tungstenite::accept(stream) else {
            return;
        };
        while let Ok(message) = socket.read() {
            let tungstenite::Message::Text(text) = message else {
                continue;
            };
            let Ok(request) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let id = request.get("id").and_then(Value::as_u64).unwrap_or(0);
            let reply = json!({"id": id, "result": answer(&request)});
            if socket
                .send(tungstenite::Message::text(reply.to_string()))
                .is_err()
            {
                break;
            }
        }
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to fake browser");
    let (socket, _) =
        tungstenite::client(format!("ws://127.0.0.1:{port}/"), stream).expect("ws handshake");
    Session {
        url: "about:blank".to_string(),
        endpoint: String::new(),
        child: Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("fake child"),
        socket,
        next_id: 0,
        profile: PathBuf::new(),
        target: None,
        child_session: None,
    }
}

/// Register a fake session under `owner`, so scoping tests need no real browser.
#[cfg(test)]
pub(crate) fn insert_fake_session(owner: &str, id: &str) {
    registry()
        .lock()
        .expect("registry")
        .insert((owner.to_string(), id.to_string()), fake_session());
}

/// Register a fake session whose far end answers each CDP request through `answer`, so a test can
/// exercise a whole call path — tabs, a page search, a form control — with no browser installed.
#[cfg(test)]
pub(crate) fn insert_fake_session_with(
    owner: &str,
    id: &str,
    answer: impl Fn(&Value) -> Value + Send + 'static,
) {
    registry().lock().expect("registry").insert(
        (owner.to_string(), id.to_string()),
        fake_session_with(answer),
    );
}

/// Register a fake session that reports a finished load and `location` as where it landed, so a
/// navigation through the registry can be exercised without a browser.
#[cfg(test)]
pub(crate) fn insert_fake_session_landing_on(owner: &str, id: &str, location: &str) {
    registry().lock().expect("registry").insert(
        (owner.to_string(), id.to_string()),
        fake_session_landing_on(location),
    );
}

/// A fake session that reports a finished load and `location.href` as `location`, so
/// [`navigate_to`]'s redirect check can be exercised without a browser.
#[cfg(test)]
fn fake_session_landing_on(location: &str) -> Session {
    let location = location.to_string();
    fake_session_with(move |request| {
        if request.get("method").and_then(Value::as_str) == Some("Runtime.evaluate") {
            let expression = request
                .pointer("/params/expression")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let value = if expression.contains("readyState") {
                "complete"
            } else if expression.contains("location.href") {
                location.as_str()
            } else {
                "pong"
            };
            return json!({"result": {"type": "string", "value": value}});
        }
        json!({})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- identity -------------------------------------------------------------------------

    #[test]
    fn session_ids_are_numbered_from_one() {
        assert_eq!(session_id(1), "browser-1");
        assert_eq!(session_id(42), "browser-42");
    }

    // --- the browser's handshake files ----------------------------------------------------

    #[test]
    fn the_active_port_file_is_two_lines() {
        let found = parse_devtools_port("9222\n/devtools/browser/6f1e-aa\n");
        assert_eq!(found, Some((9222, "/devtools/browser/6f1e-aa".to_string())));
    }

    #[test]
    fn the_active_port_file_may_arrive_half_written() {
        // The port alone is enough to talk HTTP to the browser; the endpoint line is a nicety.
        assert_eq!(parse_devtools_port("9222\n"), Some((9222, String::new())));
        assert_eq!(parse_devtools_port("9222"), Some((9222, String::new())));
    }

    #[test]
    fn garbage_in_the_active_port_file_is_not_a_port() {
        assert_eq!(parse_devtools_port(""), None);
        assert_eq!(parse_devtools_port("\n\n"), None);
        assert_eq!(parse_devtools_port("not-a-port\n/devtools/browser/x"), None);
        assert_eq!(parse_devtools_port("70000\n/x"), None);
    }

    #[test]
    fn ws_urls_are_split_into_host_port_and_path() {
        let parsed = parse_ws_url("ws://127.0.0.1:9222/devtools/page/ABC-1");
        assert_eq!(
            parsed,
            Some((
                "127.0.0.1".to_string(),
                9222,
                "/devtools/page/ABC-1".to_string()
            ))
        );
    }

    #[test]
    fn a_ws_url_without_a_port_or_path_still_parses() {
        assert_eq!(
            parse_ws_url("ws://127.0.0.1"),
            Some(("127.0.0.1".to_string(), 80, "/".to_string()))
        );
    }

    #[test]
    fn only_plain_ws_urls_parse() {
        assert_eq!(parse_ws_url("wss://127.0.0.1:9222/x"), None);
        assert_eq!(parse_ws_url("http://127.0.0.1:9222/x"), None);
        assert_eq!(parse_ws_url("ws://"), None);
        assert_eq!(parse_ws_url("ws://:9222/x"), None);
        assert_eq!(parse_ws_url("ws://127.0.0.1:port/x"), None);
    }

    // --- the debugger's HTTP replies -------------------------------------------------------

    #[test]
    fn an_http_reply_yields_its_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]";
        assert_eq!(parse_http_response(raw).unwrap(), "[]");
    }

    #[test]
    fn a_non_200_reply_is_an_error_naming_the_status() {
        let raw = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let err = parse_http_response(raw).unwrap_err();
        assert!(err.contains("404"), "{err}");
    }

    #[test]
    fn a_reply_without_a_header_terminator_is_an_error() {
        assert!(parse_http_response(b"HTTP/1.1 200 OK").is_err());
    }

    #[test]
    fn a_chunked_reply_is_decoded() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                       4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(raw).unwrap(), "Wikipedia");
    }

    #[test]
    fn chunk_extensions_and_short_chunks_are_handled() {
        assert_eq!(dechunk(b"3;ext=1\r\nabc\r\n0\r\n\r\n").unwrap(), "abc");
        let err = dechunk(b"14\r\nabc\r\n0\r\n\r\n").unwrap_err();
        assert!(err.contains("past the end"), "{err}");
        let err = dechunk(b"zz\r\nabc\r\n").unwrap_err();
        assert!(err.contains("not a chunk size"), "{err}");
    }

    #[test]
    fn a_chunked_reply_with_non_utf8_bytes_does_not_panic() {
        // Chunk sizes count raw bytes; decoding the whole reply as a lossy string first would
        // change those offsets and slice mid-character. Each chunk is decoded on its own.
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                       2\r\n\xff\xfe\r\n3\r\na\xe2\x82\r\n0\r\n\r\n";
        let body = parse_http_response(raw).unwrap();
        assert_eq!(body, "\u{FFFD}\u{FFFD}a\u{FFFD}");
        assert_eq!(dechunk(b"1\r\n\xc3\r\n0\r\n\r\n").unwrap(), "\u{FFFD}");
    }

    #[test]
    fn a_chunk_size_that_overflows_the_reply_is_an_error_not_a_panic() {
        // `ffffffffffffffff` parses as a valid hex usize; the bounds check must catch the
        // addition rather than wrap the slice range.
        let err = dechunk(b"ffffffffffffffff\r\n").unwrap_err();
        assert!(err.contains("past the end"), "{err}");
        let err = dechunk(b"7fffffffffffffff\r\n").unwrap_err();
        assert!(err.contains("past the end"), "{err}");
    }

    #[test]
    fn a_length_only_reply_is_complete_exactly_at_its_length() {
        // Chromium leaves the socket open after answering, so `read_to_end` would hang: the
        // reader has to stop at `Content-Length`.
        assert_eq!(
            content_length("HTTP/1.1 200 OK\r\nContent-Length:3112"),
            Some(3112)
        );
        assert_eq!(
            content_length("HTTP/1.1 200 OK\r\nContent-Length: 12"),
            Some(12)
        );
        assert_eq!(content_length("HTTP/1.1 200 OK\r\n"), None);
        let head = "HTTP/1.1 200 OK\r\nContent-Length:2\r\n\r\n";
        assert!(!response_is_complete(head.as_bytes()));
        assert!(response_is_complete(format!("{head}[]").as_bytes()));
        assert!(response_is_complete(format!("{head}[]trailing").as_bytes()));
    }

    #[test]
    fn a_reply_without_its_headers_yet_is_not_complete() {
        assert!(!response_is_complete(b"HTTP/1.1 200 OK\r\n"));
        assert!(!response_is_complete(b""));
        assert!(!response_is_complete(&[0xff, 0xfe]));
    }

    #[test]
    fn a_chunked_reply_is_complete_at_its_terminating_chunk() {
        let start = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(!response_is_complete(format!("{start}4\r\nWi").as_bytes()));
        assert!(response_is_complete(
            format!("{start}4\r\nWiki\r\n0\r\n\r\n").as_bytes()
        ));
    }

    // --- generated JavaScript -------------------------------------------------------------

    #[test]
    fn the_measurement_script_reads_the_box_of_the_matching_element() {
        let js = js_element_center("#go");
        assert!(js.contains(r##"document.querySelector("#go")"##), "{js}");
        assert!(js.contains("getBoundingClientRect()"), "{js}");
        // The centre, not the corner: a click at the top-left of a button can miss it.
        assert!(js.contains("r.left + r.width/2"), "{js}");
        assert!(js.contains("r.top + r.height/2"), "{js}");
        // A missing element is `null`, which is what the caller turns into an error.
        assert!(js.contains("if (!el) return null;"), "{js}");
    }

    #[test]
    fn scrolling_into_view_and_focusing_report_whether_the_element_existed() {
        let scroll = js_scroll_into_view("#go");
        assert!(scroll.contains("el.scrollIntoView("), "{scroll}");
        assert!(scroll.contains("block: 'center'"), "{scroll}");
        assert!(scroll.contains("if (!el) return false;"), "{scroll}");
        assert!(scroll.contains("return true;"), "{scroll}");
        let focus = js_focus("#go");
        assert!(focus.contains("el.focus()"), "{focus}");
        assert!(focus.contains("if (!el) return false;"), "{focus}");
    }

    #[test]
    fn clearing_empties_a_value_field_and_leaves_a_content_editable_alone() {
        let js = js_clear_value("#q");
        assert!(js.contains("el.value = ''"), "{js}");
        assert!(js.contains("tag === 'INPUT'"), "{js}");
        assert!(js.contains("tag === 'TEXTAREA'"), "{js}");
        // Nothing may touch `innerText`/`textContent`: that would destroy a caret.
        assert!(!js.contains("textContent"), "{js}");
        assert!(!js.contains("innerText"), "{js}");
    }

    #[test]
    fn no_generated_script_synthesises_a_click_or_dispatches_an_event() {
        // The whole point of the trusted path: script measures, scrolls and focuses, and never
        // fakes an event a page could tell apart from a real one.
        for js in [
            js_element_center("#go"),
            js_scroll_into_view("#go"),
            js_focus("#go"),
            js_clear_value("#go"),
        ] {
            assert!(!js.contains(".click()"), "{js}");
            assert!(!js.contains("dispatchEvent"), "{js}");
            assert!(!js.contains("new Event("), "{js}");
        }
    }

    #[test]
    fn a_selector_cannot_break_out_of_its_string_literal() {
        // A selector is attacker-influenced text; it must arrive as one JS string, not as code.
        let hostile = r#"a[title="x"]'); alert(1); //"#;
        for js in [
            js_element_center(hostile),
            js_scroll_into_view(hostile),
            js_focus(hostile),
            js_clear_value(hostile),
        ] {
            assert!(
                js.contains(r#"document.querySelector("a[title=\"x\"]'); alert(1); //")"#),
                "{js}"
            );
            // The would-be code is only ever inside a quoted literal: every occurrence escaped.
            assert_eq!(js.matches(r#"\""#).count() % 2, 0, "{js}");
            assert!(!js.contains("\"x\"]'); alert"), "{js}");
        }
    }

    #[test]
    fn a_selector_with_a_newline_or_a_backslash_stays_one_escaped_literal() {
        // JSON escaping is JavaScript escaping for exactly these characters, which is why the
        // selector is injected through `serde_json` rather than pasted in.
        let js = js_element_center("a[href=\"a\nb\"]\\");
        assert!(
            js.contains(r#"document.querySelector("a[href=\"a\nb\"]\\")"#),
            "{js}"
        );
        assert!(
            !js.contains("a\nb"),
            "the newline must not be a real one: {js}"
        );
        assert_eq!(js_string("a\nb"), r#""a\nb""#);
        assert_eq!(js_string(r"a\b"), r#""a\\b""#);
        assert_eq!(js_string("a\tb"), r#""a\tb""#);
    }

    // --- the box a measurement returns ----------------------------------------------------

    #[test]
    fn a_measured_box_is_read_out_of_the_reply() {
        let reply = json!({"result": {"type": "object",
                "value": {"x": 12.5, "y": 40.0, "w": 100.0, "h": 20.0}}});
        let rect = parse_rect(reply.get("result")).expect("a box");
        assert_eq!(
            rect,
            Rect {
                x: 12.5,
                y: 40.0,
                w: 100.0,
                h: 20.0
            }
        );
        assert!(rect.has_area());
    }

    #[test]
    fn a_null_reply_means_nothing_matched() {
        let reply = json!({"result": {"type": "object", "subtype": "null", "value": null}});
        assert_eq!(parse_rect(reply.get("result")), None);
        assert_eq!(parse_rect(None), None);
        // A reply with no serializable value is equally "no element".
        assert_eq!(
            parse_rect(Some(&json!({"type": "undefined"}))),
            None,
            "a missing value is not a box"
        );
    }

    #[test]
    fn a_box_with_a_missing_or_non_numeric_field_is_not_a_box() {
        for value in [
            json!({"y": 1.0, "w": 2.0, "h": 3.0}),
            json!({"x": 0.0, "w": 2.0, "h": 3.0}),
            json!({"x": 0.0, "y": 1.0, "h": 3.0}),
            json!({"x": 0.0, "y": 1.0, "w": 2.0}),
            json!({"x": "0", "y": 1.0, "w": 2.0, "h": 3.0}),
            json!("not a box"),
        ] {
            assert_eq!(parse_rect(Some(&json!({"value": value}))), None);
        }
    }

    #[test]
    fn an_element_with_no_area_is_recognised() {
        let hidden = Rect {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        };
        assert!(!hidden.has_area());
        assert!(
            !Rect {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 0.0
            }
            .has_area()
        );
        assert!(
            !Rect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 20.0
            }
            .has_area()
        );
        assert!(
            Rect {
                x: 0.0,
                y: 0.0,
                w: 0.5,
                h: 0.5
            }
            .has_area()
        );
    }

    // --- the input events built from a measurement ----------------------------------------

    #[test]
    fn a_click_is_a_left_press_and_release_at_the_same_point() {
        let down = mouse_params("mousePressed", 100.0, 200.0);
        assert_eq!(down["type"], json!("mousePressed"));
        assert_eq!(down["x"], json!(100.0));
        assert_eq!(down["y"], json!(200.0));
        assert_eq!(down["button"], json!("left"));
        assert_eq!(down["clickCount"], json!(1));
        let up = mouse_params("mouseReleased", 100.0, 200.0);
        assert_eq!(up["type"], json!("mouseReleased"));
        assert_eq!(up["button"], json!("left"));
        // The pair must land on the same pixel or the browser sees a drag, not a click.
        assert_eq!(down["x"], up["x"]);
        assert_eq!(down["y"], up["y"]);
    }

    #[test]
    fn a_scroll_is_a_wheel_event_carrying_both_deltas() {
        let wheel = wheel_params(0, 400);
        assert_eq!(wheel["type"], json!("mouseWheel"));
        assert_eq!(wheel["deltaX"], json!(0));
        assert_eq!(wheel["deltaY"], json!(400));
        assert_eq!(wheel["x"], json!(0));
        assert_eq!(wheel["y"], json!(0));
    }

    #[test]
    fn a_negative_scroll_offset_survives_into_the_event() {
        let wheel = wheel_params(-50, -25);
        assert_eq!(wheel["deltaX"], json!(-50));
        assert_eq!(wheel["deltaY"], json!(-25));
    }

    // --- the key-combination parser -------------------------------------------------------

    #[test]
    fn a_bare_key_name_parses_to_that_key() {
        let enter = parse_key_combo("Enter").expect("Enter parses");
        assert_eq!(enter.key, "Enter");
        assert_eq!(enter.code, "Enter");
        assert_eq!(enter.modifiers, 0);
        assert_eq!(enter.vk, Some(13));
        // Enter has to carry `\r`: that is what submits a form.
        assert_eq!(enter.text.as_deref(), Some("\r"));
    }

    #[test]
    fn key_names_are_case_insensitive_and_may_be_aliases() {
        assert_eq!(parse_key_combo("tab").unwrap().key, "Tab");
        assert_eq!(parse_key_combo("TAB").unwrap().key, "Tab");
        assert_eq!(parse_key_combo("esc").unwrap().key, "Escape");
        assert_eq!(parse_key_combo("return").unwrap().key, "Enter");
        assert_eq!(parse_key_combo("down").unwrap().key, "ArrowDown");
        assert_eq!(parse_key_combo("ArrowDown").unwrap().code, "ArrowDown");
        assert_eq!(parse_key_combo("ArrowDown").unwrap().vk, Some(40));
    }

    #[test]
    fn modifiers_are_packed_into_the_bitmask_the_protocol_expects() {
        // Alt 1, Ctrl 2, Meta 4, Shift 8.
        assert_eq!(parse_key_combo("ctrl+l").unwrap().modifiers, MOD_CTRL);
        assert_eq!(parse_key_combo("ctrl+l").unwrap().modifiers, 2);
        assert_eq!(parse_key_combo("shift+tab").unwrap().modifiers, 8);
        assert_eq!(parse_key_combo("alt+x").unwrap().modifiers, 1);
        assert_eq!(parse_key_combo("Meta+ArrowDown").unwrap().modifiers, 4);
        assert_eq!(
            parse_key_combo("ctrl+shift+l").unwrap().modifiers,
            MOD_CTRL | MOD_SHIFT
        );
        assert_eq!(
            parse_key_combo("ctrl+alt+meta+shift+l").unwrap().modifiers,
            15
        );
        // Spelling is not significant, and `cmd`/`super`/`option` are the same bits.
        assert_eq!(parse_key_combo("Control+L").unwrap().modifiers, MOD_CTRL);
        assert_eq!(parse_key_combo("cmd+l").unwrap().modifiers, MOD_META);
        assert_eq!(parse_key_combo("option+l").unwrap().modifiers, MOD_ALT);
    }

    #[test]
    fn a_letter_becomes_its_key_code_and_a_chord_inserts_no_text() {
        let plain = parse_key_combo("l").unwrap();
        assert_eq!(plain.key, "l");
        assert_eq!(plain.code, "KeyL");
        assert_eq!(plain.text.as_deref(), Some("l"));
        // `ctrl+l` focuses the address bar in a browser; it must not type an `l` as well.
        let chorded = parse_key_combo("ctrl+l").unwrap();
        assert_eq!(chorded.key, "l");
        assert_eq!(chorded.code, "KeyL");
        assert_eq!(chorded.text, None);
        // Shift upper-cases the letter, as the page would see it.
        let shifted = parse_key_combo("shift+a").unwrap();
        assert_eq!(shifted.key, "A");
        assert_eq!(shifted.code, "KeyA");
        assert_eq!(parse_key_combo("7").unwrap().code, "Digit7");
        assert_eq!(parse_key_combo("/").unwrap().code, "");
    }

    #[test]
    fn an_unknown_key_name_is_still_sent_rather_than_refused() {
        let stroke = parse_key_combo("F5").expect("a best-effort key");
        assert_eq!(stroke.key, "F5");
        assert_eq!(stroke.vk, None);
    }

    #[test]
    fn a_combo_that_makes_no_sense_is_refused() {
        assert_eq!(parse_key_combo(""), None);
        assert_eq!(parse_key_combo("   "), None);
        // A modifier nobody implements is an error, not a key called `hyper`.
        assert_eq!(parse_key_combo("hyper+a"), None);
        assert_eq!(parse_key_combo("ctrl+"), None);
    }

    #[test]
    fn a_trailing_plus_names_the_plus_key() {
        let stroke = parse_key_combo("ctrl++").expect("the plus key");
        assert_eq!(stroke.key, "+");
        assert_eq!(stroke.modifiers, MOD_CTRL);
        assert_eq!(parse_key_combo("+").unwrap().key, "+");
        assert_eq!(parse_key_combo("+").unwrap().modifiers, 0);
        // One `+` after a modifier is a dangling separator, not a keystroke: typing `ctrl+`
        // must not press ctrl plus by accident.
        assert_eq!(parse_key_combo("ctrl+"), None);
    }

    #[test]
    fn a_key_press_is_a_key_down_and_a_key_up_carrying_the_same_shape() {
        let stroke = parse_key_combo("ctrl+shift+k").unwrap();
        let down = stroke.down_params();
        assert_eq!(down["type"], json!("keyDown"));
        // Shift is held, so the page sees `K` — and the code names the physical key.
        assert_eq!(down["key"], json!("K"));
        assert_eq!(down["code"], json!("KeyK"));
        assert_eq!(down["modifiers"], json!(10));
        let up = stroke.up_params();
        assert_eq!(up["type"], json!("keyUp"));
        assert_eq!(up["key"], down["key"]);
        assert_eq!(up["modifiers"], down["modifiers"]);
        // A chord releases without inserting anything.
        assert!(down.get("text").is_none(), "{down}");

        // A named key carries the virtual-key code that makes it act.
        let tab = parse_key_combo("Tab").unwrap();
        assert_eq!(tab.down_params()["windowsVirtualKeyCode"], json!(9));
        assert_eq!(tab.up_params()["windowsVirtualKeyCode"], json!(9));
        assert!(
            tab.down_params().get("text").is_none(),
            "Tab inserts nothing"
        );
    }

    #[test]
    fn an_unmodified_character_carries_its_text() {
        let down = parse_key_combo("a").unwrap().down_params();
        assert_eq!(down["text"], json!("a"));
        assert_eq!(down["unmodifiedText"], json!("a"));
    }

    #[test]
    fn key_is_refused_before_the_browser_is_touched_when_the_combo_is_unusable() {
        let err = key("browser-does-not-exist", "  ").unwrap_err();
        assert!(err.contains("`combo` must not be empty"), "{err}");
        let err = key("browser-does-not-exist", "hyper+a").unwrap_err();
        assert!(err.contains("cannot parse key combo"), "{err}");
    }

    #[test]
    fn text_reads_the_body_and_survives_a_missing_one() {
        let js = js_text();
        assert!(js.contains("document.body"), "{js}");
        assert!(js.contains("body.innerText"), "{js}");
        assert!(js.contains("return body ?"), "{js}");
    }

    // --- reading replies ------------------------------------------------------------------

    #[test]
    fn a_string_result_comes_back_verbatim() {
        let result = json!({"type": "string", "value": "hello"});
        assert_eq!(describe_value(Some(&result)), "hello");
    }

    #[test]
    fn a_non_string_result_comes_back_as_json() {
        assert_eq!(
            describe_value(Some(&json!({"type": "number", "value": 7}))),
            "7"
        );
        assert_eq!(
            describe_value(Some(&json!({"type": "object", "value": {"a": 1}}))),
            r#"{"a":1}"#
        );
    }

    #[test]
    fn an_undefined_result_is_named() {
        assert_eq!(describe_value(None), "undefined");
        assert_eq!(
            describe_value(Some(&json!({"type": "undefined"}))),
            "undefined"
        );
        assert_eq!(
            describe_value(Some(&json!({"type": "function", "className": "Function"}))),
            "<function with no serializable value>"
        );
    }

    #[test]
    fn a_reply_over_the_size_cap_is_a_protocol_error_the_session_survives() {
        // The browser answered; the answer was just unusable. That must surface as an explicit
        // error — not a dropped message the caller waits on forever — and must not kill the
        // session, because the next call can still be answered.
        let huge = "x".repeat(MAX_REPLY_BYTES);
        let calls = AtomicU64::new(0);
        let mut session = fake_session_with(move |_request| {
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                json!({"result": {"type": "string", "value": huge.as_str()}})
            } else {
                json!({"result": {"type": "string", "value": "pong"}})
            }
        });
        let err = session
            .call("Runtime.evaluate", json!({}), call_deadline())
            .expect_err("an oversized reply must fail the call");
        assert!(
            matches!(&err, Failure::Protocol(_)),
            "an oversized reply is the browser's fault, not the transport's"
        );
        assert!(err.into_message().contains("exceeded"));
        // The session is still usable: the oversized reply was consumed, not left pending.
        session
            .call("Runtime.evaluate", json!({}), call_deadline())
            .map_err(Failure::into_message)
            .expect("the session survives an oversized reply");
    }

    #[test]
    fn a_cdp_error_carries_its_code() {
        let error = json!({"code": -32602, "message": "Invalid parameters"});
        assert_eq!(describe_cdp_error(&error), "-32602: Invalid parameters");
        assert_eq!(describe_cdp_error(&json!({"message": "nope"})), "nope");
        assert_eq!(describe_cdp_error(&json!({"code": -1})), "-1: no message");
    }

    #[test]
    fn an_exception_prefers_its_description_over_its_headline() {
        let result = json!({"exceptionDetails": {
            "text": "Uncaught",
            "exception": {"description": "TypeError: null is not an object\n    at <anonymous>:1:1"}
        }});
        assert_eq!(
            describe_exception(&result),
            "TypeError: null is not an object"
        );
        assert_eq!(
            describe_exception(&json!({"exceptionDetails": {"text": "Uncaught"}})),
            "Uncaught"
        );
        assert_eq!(
            describe_exception(&json!({"exceptionDetails": {}})),
            "the script failed without an explanation"
        );
    }

    // --- refusals that need no browser ----------------------------------------------------

    #[test]
    fn an_unknown_session_is_named_in_the_error() {
        let err = eval("browser-does-not-exist", "1 + 1").unwrap_err();
        assert!(err.contains("unknown browser session"), "{err}");
        assert!(err.contains("browser-does-not-exist"), "{err}");
    }

    #[test]
    fn an_empty_script_or_selector_is_refused_before_the_browser_is_touched() {
        assert!(eval("browser-1", "   ").is_err());
        let err = click("browser-1", "  ").unwrap_err();
        assert!(err.contains("`selector` must not be empty"), "{err}");
        assert!(type_text("browser-1", "", "x").is_err());
        assert!(element_center("browser-1", "").is_err());
        assert!(close("browser-does-not-exist").is_err());
    }

    /// The one test that talks to a real browser. Ignored by default: `cargo test` must pass on
    /// a machine with no Chromium, and must not leave a process running.
    ///
    ///     cargo test -p vikram-runtime --lib -- --ignored --nocapture
    #[test]
    #[ignore = "launches a real headless browser"]
    fn a_session_can_be_driven_end_to_end() {
        let page =
            std::env::temp_dir().join(format!("vikram-cdp-smoke-{}.html", std::process::id()));
        std::fs::write(
                &page,
                r#"<!doctype html><html><body style="height:4000px">
                <h1 id="head">Hello</h1>
                <button id="go" onclick="if (event.isTrusted) document.getElementById('head').textContent='Clicked'">Go</button>
                <input id="q" type="text">
                <input id="hidden" type="text" style="display:none">
                <div id="out"></div>
                <script>
                document.getElementById('q').addEventListener('input', (e) => {
                  document.getElementById('out').textContent =
                    'value:' + e.target.value + ' trusted:' + e.isTrusted;
                });
                </script>
                </body></html>"#,
            )
            .unwrap();
        let url = format!("file://{}", page.display());
        let session = match open(&url) {
            Ok(session) => session,
            Err(e) => {
                eprintln!("no browser to drive: {e}");
                let _ = std::fs::remove_file(&page);
                return;
            }
        };
        assert!(list_sessions().contains(&session));
        assert!(text(&session).unwrap().contains("Hello"));
        assert_eq!(eval(&session, "1 + 1").unwrap(), "2");
        assert_eq!(eval(&session, "({a: 1})").unwrap(), r#"{"a":1}"#);
        // The button's handler only fires for a trusted event, which is the whole point of
        // going through `Input.dispatchMouseEvent` rather than `el.click()`.
        assert!(click(&session, "#go").unwrap().contains("clicked"));
        assert_eq!(
            eval(&session, "document.getElementById('head').textContent").unwrap(),
            "Clicked"
        );
        // The measurement is a viewport point, so it must be a real positive number.
        let (x, y) = element_center(&session, "#go").expect("a clickable button");
        assert!(x > 0.0 && y > 0.0, "{x},{y}");
        assert!(
            type_text(&session, "#q", "abc")
                .unwrap()
                .contains("3 characters")
        );
        // `isTrusted` on the page's own `input` event is what proves the typing was real.
        assert_eq!(
            eval(&session, "document.getElementById('out').textContent").unwrap(),
            "value:abc trusted:true"
        );
        assert!(scroll(&session, 0, 300).unwrap().starts_with("scrolled by"));
        assert!(key(&session, "Tab").unwrap().contains("pressed"));
        let err = click(&session, "#missing").unwrap_err();
        assert!(err.contains("selector matched no element"), "{err}");
        let err = click(&session, "#hidden").unwrap_err();
        assert!(err.contains("element has no size"), "{err}");
        let err = eval(&session, "null.x").unwrap_err();
        assert!(err.contains("TypeError"), "{err}");
        assert!(
            describe_sessions()
                .iter()
                .any(|line| line.contains(&session))
        );

        close(&session).unwrap();
        assert!(!list_sessions().contains(&session));
        assert!(
            close(&session).is_err(),
            "a closed session cannot be closed twice"
        );

        // A browser that dies under an open session is reported once, and the dead session is
        // dropped rather than left to fail on every later call.
        let doomed = open(&url).unwrap();
        if let Ok(mut reg) = registry().lock() {
            let browser = reg
                .get_mut(&(DEFAULT_SCOPE.to_string(), doomed.clone()))
                .expect("session in the registry");
            browser
                .child
                .kill()
                .expect("the browser process is killable");
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let err = text(&doomed).unwrap_err();
        assert!(!err.is_empty(), "{err}");
        assert!(!list_sessions().contains(&doomed), "{:?}", list_sessions());
        let _ = std::fs::remove_file(&page);
    }

    #[test]
    fn opening_with_a_binary_that_does_not_exist_fails_without_leaking_a_session() {
        let before = count();
        let err = open_with(
            Path::new("/nonexistent/vikram-chromium"),
            "https://example.com",
        )
        .unwrap_err();
        assert!(err.contains("cannot start"), "{err}");
        assert_eq!(count(), before);
    }

    #[test]
    fn open_refuses_non_http_urls_before_spawning_a_browser() {
        let before = count();
        for url in [
            "file:///etc/passwd",
            "chrome://settings",
            "data:text/html,<p>x</p>",
            "javascript:alert(1)",
        ] {
            let err = open_with(Path::new("/nonexistent/vikram-chromium"), url).unwrap_err();
            assert!(
                err.contains("not a URL the browser may load"),
                "{url}: {err}"
            );
        }
        assert_eq!(count(), before);
    }

    #[test]
    fn a_page_that_lands_off_the_allowed_schemes_fails_the_navigation() {
        // The requested URL passed validation; the redirect target did not. The session must
        // not keep a page policy never allowed.
        let mut session = fake_session_landing_on("file:///etc/passwd");
        let err = navigate_to(&mut session, "https://example.com", call_deadline())
            .expect_err("a file: landing must be refused")
            .into_message();
        assert!(err.contains("not a URL the browser may load"), "{err}");

        let mut session = fake_session_landing_on("data:text/html,<p>x</p>");
        let err = navigate_to(&mut session, "https://example.com", call_deadline())
            .expect_err("a data: landing must be refused")
            .into_message();
        assert!(err.contains("not a URL the browser may load"), "{err}");
    }

    #[test]
    fn an_allowed_landing_is_remembered_as_the_sessions_page() {
        let mut session = fake_session_landing_on("https://example.com/final");
        navigate_to(&mut session, "http://example.com", call_deadline()).unwrap();
        assert_eq!(session.url, "https://example.com/final");

        let mut session = fake_session_landing_on("about:blank");
        navigate_to(&mut session, "https://example.com", call_deadline()).unwrap();
        assert_eq!(session.url, "about:blank");
    }

    #[test]
    fn typing_is_capped_like_computer_type() {
        // The limit is checked before the session is even looked up, so an unknown session id
        // still reports the cap rather than "unknown session".
        let huge = "a".repeat(MAX_TYPED_CHARS + 1);
        let err = type_text("browser-1", "#q", &huge).unwrap_err();
        assert!(err.contains(&MAX_TYPED_CHARS.to_string()), "{err}");
    }

    // --- owner scoping ---------------------------------------------------------------------

    #[test]
    #[cfg(unix)]
    fn a_session_is_invisible_and_unusable_outside_its_owners_scope() {
        insert_fake_session("owner-a", "browser-scoped-a");

        // Another owner can neither see nor touch it: every entry point reports the same
        // "unknown session" a never-opened id would.
        for err in [
            eval_for("owner-b", "browser-scoped-a", "1+1").unwrap_err(),
            text_for("owner-b", "browser-scoped-a").unwrap_err(),
            click_for("owner-b", "browser-scoped-a", "#go").unwrap_err(),
            type_text_for("owner-b", "browser-scoped-a", "#q", "x").unwrap_err(),
            scroll_for("owner-b", "browser-scoped-a", 0, 10).unwrap_err(),
            key_for("owner-b", "browser-scoped-a", "Enter").unwrap_err(),
            element_center_for("owner-b", "browser-scoped-a", "#go").unwrap_err(),
            close_for("owner-b", "browser-scoped-a").unwrap_err(),
        ] {
            assert!(err.contains("unknown browser session"), "{err}");
            assert!(err.contains("browser-scoped-a"), "{err}");
        }
        assert!(!list_sessions_for("owner-b").contains(&"browser-scoped-a".to_string()));
        assert!(describe_sessions_for("owner-b").is_empty());
        assert_eq!(count_for("owner-b"), 0);

        // The owner sees and drives it.
        assert_eq!(
            eval_for("owner-a", "browser-scoped-a", "1+1").unwrap(),
            "pong"
        );
        assert!(list_sessions_for("owner-a").contains(&"browser-scoped-a".to_string()));
        assert_eq!(count_for("owner-a"), 1);
        assert!(
            describe_sessions_for("owner-a")
                .iter()
                .any(|line| line.contains("browser-scoped-a"))
        );

        close_for("owner-a", "browser-scoped-a").unwrap();
        assert!(list_sessions_for("owner-a").is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn two_owners_may_hold_the_same_session_id() {
        insert_fake_session("owner-c", "browser-shared-id");
        insert_fake_session("owner-d", "browser-shared-id");

        // Closing one owner's page leaves the other's untouched.
        close_for("owner-c", "browser-shared-id").unwrap();
        assert_eq!(
            eval_for("owner-d", "browser-shared-id", "1+1").unwrap(),
            "pong"
        );
        close_for("owner-d", "browser-shared-id").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn the_default_scope_does_not_reach_a_named_owners_session() {
        insert_fake_session("bot:someone", "browser-named-owner");
        let err = eval("browser-named-owner", "1+1").unwrap_err();
        assert!(err.contains("unknown browser session"), "{err}");
        assert!(!list_sessions().contains(&"browser-named-owner".to_string()));
        close_for("bot:someone", "browser-named-owner").unwrap();
    }

    // --- navigating an existing session ----------------------------------------------------

    #[test]
    #[cfg(unix)]
    fn navigating_keeps_the_session_and_reports_where_it_landed() {
        insert_fake_session_landing_on("nav-owner", "browser-nav-1", "https://example.com/final");

        let report =
            navigate_session_for("nav-owner", "browser-nav-1", "http://example.com").unwrap();
        assert!(report.contains("https://example.com/final"), "{report}");
        // The session survives the navigation: it is still the owner's and still answers.
        assert_eq!(
            eval_for("nav-owner", "browser-nav-1", "1+1").unwrap(),
            "pong"
        );

        // Another owner cannot reach it by id, exactly like a never-opened session.
        let err = navigate_session_for("other-owner", "browser-nav-1", "https://example.com")
            .unwrap_err();
        assert!(err.contains("unknown browser session"), "{err}");

        close_for("nav-owner", "browser-nav-1").unwrap();
    }

    #[test]
    fn navigating_to_a_forbidden_scheme_is_refused_before_the_session_lookup() {
        let err = navigate_session_for("main", "browser-nope", "file:///etc/passwd").unwrap_err();
        assert!(err.contains("not a URL the browser may load"), "{err}");
        assert!(!err.contains("unknown browser session"), "{err}");
    }

    // --- tabs -----------------------------------------------------------------------------

    #[test]
    #[cfg(unix)]
    fn tabs_lists_pages_and_marks_the_active_target() {
        insert_fake_session_with("tab-owner", "browser-tabs-1", |request| {
            match request
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "Target.getTargets" => json!({"targetInfos": [
                    {"targetId": "T1", "type": "page", "url": "https://example.com/", "title": "Example"},
                    {"targetId": "T2", "type": "page", "url": "about:blank", "title": ""},
                    {"targetId": "W1", "type": "worker", "url": "https://example.com/w.js", "title": ""}
                ]}),
                "Target.getTargetInfo" => json!({"targetInfo": {"targetId": "T1"}}),
                _ => json!({}),
            }
        });

        let listing = tabs_for("tab-owner", "browser-tabs-1").unwrap();
        assert!(listing.contains("2 page(s)"), "{listing}");
        assert!(listing.contains("active target `T1`"), "{listing}");
        assert!(
            listing.contains("* T1  Example — https://example.com/"),
            "{listing}"
        );
        assert!(
            listing.contains("  T2  (untitled) — about:blank"),
            "{listing}"
        );
        assert!(!listing.contains("W1"), "a worker is not a page: {listing}");

        close_for("tab-owner", "browser-tabs-1").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn closing_the_only_page_is_refused_rather_than_emptying_the_browser() {
        insert_fake_session_with("close-owner", "browser-close-1", |_| {
            json!({"targetInfos": [
                {"targetId": "T1", "type": "page", "url": "about:blank", "title": ""}
            ]})
        });

        let err = tab_close_for("close-owner", "browser-close-1", None).unwrap_err();
        assert!(err.contains("last page"), "{err}");
        // The refusal names the way forward instead of just saying no.
        assert!(err.contains("browser.tab.open"), "{err}");

        close_for("close-owner", "browser-close-1").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn closing_or_switching_to_a_target_that_is_not_open_is_refused() {
        let two_pages = |_request: &Value| {
            json!({"targetInfos": [
                {"targetId": "T1", "type": "page", "url": "about:blank", "title": ""},
                {"targetId": "T2", "type": "page", "url": "about:blank", "title": ""}
            ]})
        };
        insert_fake_session_with("missing-owner", "browser-missing-1", two_pages);

        let err = tab_close_for("missing-owner", "browser-missing-1", Some("nope")).unwrap_err();
        assert!(err.contains("no open page with target `nope`"), "{err}");
        let err = tab_switch_for("missing-owner", "browser-missing-1", "nope").unwrap_err();
        assert!(err.contains("no open page with target `nope`"), "{err}");

        close_for("missing-owner", "browser-missing-1").unwrap();
    }

    #[test]
    fn opening_a_tab_refuses_a_forbidden_scheme_before_the_session_lookup() {
        let err = tab_open_for("main", "browser-nope", "file:///etc/passwd").unwrap_err();
        assert!(err.contains("not a URL the browser may load"), "{err}");
        assert!(!err.contains("unknown browser session"), "{err}");
    }

    #[test]
    #[cfg(unix)]
    fn the_tab_tools_resolve_a_session_only_inside_its_owners_scope() {
        insert_fake_session("tab-scope-owner", "browser-tab-scope");
        for err in [
            tabs_for("someone-else", "browser-tab-scope").unwrap_err(),
            tab_open_for("someone-else", "browser-tab-scope", "https://example.com").unwrap_err(),
            tab_close_for("someone-else", "browser-tab-scope", None).unwrap_err(),
            tab_switch_for("someone-else", "browser-tab-scope", "T1").unwrap_err(),
            find_for("someone-else", "browser-tab-scope", "x", None).unwrap_err(),
            a11y_for("someone-else", "browser-tab-scope").unwrap_err(),
            select_for("someone-else", "browser-tab-scope", "#a", Some("x"), None).unwrap_err(),
            submit_for("someone-else", "browser-tab-scope", "#a").unwrap_err(),
            upload_for(
                "someone-else",
                "browser-tab-scope",
                "#f",
                &[PathBuf::from("/tmp/x")],
            )
            .unwrap_err(),
        ] {
            assert!(err.contains("unknown browser session"), "{err}");
        }
        close_for("tab-scope-owner", "browser-tab-scope").unwrap();
    }

    // --- searching a page -----------------------------------------------------------------

    #[test]
    #[cfg(unix)]
    fn a_page_search_reports_every_hit_and_lists_a_bounded_number() {
        insert_fake_session_with("find-owner", "browser-find-1", |request| {
            if request.get("method").and_then(Value::as_str) == Some("Runtime.evaluate") {
                return json!({"result": {"type": "object", "value": {
                    "count": 3,
                    "matches": [
                        {"index": 1, "snippet": "…first needle here…"},
                        {"index": 2, "snippet": "second needle"}
                    ]
                }}});
            }
            json!({})
        });

        let report = find_for("find-owner", "browser-find-1", "needle", None).unwrap();
        assert!(report.contains("3 match(es) for `needle`"), "{report}");
        assert!(report.contains("  1. …first needle here…"), "{report}");
        assert!(report.contains("  2. second needle"), "{report}");
        assert!(
            report.contains("and 1 more match(es) not listed"),
            "the count is the page's, the list is bounded: {report}"
        );

        close_for("find-owner", "browser-find-1").unwrap();
    }

    #[test]
    fn a_page_search_needs_a_query() {
        let err = find_for("main", "browser-nope", "   ", None).unwrap_err();
        assert!(err.contains("`query` must not be empty"), "{err}");
    }

    #[test]
    fn a_page_search_with_no_hits_says_so() {
        let rendered = render_find("absent", Some(&json!({"count": 0, "matches": []}))).unwrap();
        assert_eq!(rendered, "no matches for `absent`");
    }

    // --- the accessibility tree -----------------------------------------------------------

    #[test]
    #[cfg(unix)]
    fn an_accessibility_snapshot_is_an_indented_tree_with_an_index_per_node() {
        insert_fake_session_with("ax-owner", "browser-ax-1", |request| {
            match request
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "Accessibility.getFullAXTree" => json!({"nodes": [
                    {"nodeId": "1", "ignored": false, "role": {"value": "RootWebArea"}, "name": {"value": "Example"}, "childIds": ["2", "3"]},
                    {"nodeId": "2", "ignored": false, "role": {"value": "heading"}, "name": {"value": "Hello"}, "backendDOMNodeId": 12, "childIds": []},
                    {"nodeId": "3", "ignored": true, "role": {"value": "none"}, "childIds": ["4"]},
                    {"nodeId": "4", "ignored": false, "role": {"value": "button"}, "name": {"value": "Sign in"}, "value": {"value": "on"}, "childIds": []}
                ]}),
                _ => json!({}),
            }
        });

        let tree = a11y_for("ax-owner", "browser-ax-1").unwrap();
        assert!(tree.contains("3 accessibility node(s):"), "{tree}");
        assert!(tree.contains("[0] RootWebArea \"Example\""), "{tree}");
        assert!(
            tree.contains("[1]   heading \"Hello\" (backend #12)"),
            "{tree}"
        );
        // An ignored node keeps its children one level up rather than dropping them.
        assert!(tree.contains("[2]   button \"Sign in\" = \"on\""), "{tree}");

        close_for("ax-owner", "browser-ax-1").unwrap();
    }

    #[test]
    fn an_accessibility_tree_with_nothing_in_it_says_so() {
        assert_eq!(
            render_ax_tree(&[]),
            "the page exposes no accessibility nodes"
        );
    }

    // --- form controls --------------------------------------------------------------------

    #[test]
    #[cfg(unix)]
    fn an_absent_option_is_reported_rather_than_silently_left_alone() {
        insert_fake_session_with(
            "select-owner",
            "browser-select-1",
            |_| json!({"result": {"type": "object", "value": {"status": "no-option"}}}),
        );

        let err = select_for(
            "select-owner",
            "browser-select-1",
            "#lang",
            Some("klingon"),
            None,
        )
        .unwrap_err();
        assert!(err.contains("`klingon` is not an option of #lang"), "{err}");

        close_for("select-owner", "browser-select-1").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn selecting_a_missing_element_is_refused_by_name() {
        insert_fake_session_with(
            "select-missing",
            "browser-select-2",
            |_| json!({"result": {"type": "object", "value": null}}),
        );

        let err = select_for(
            "select-missing",
            "browser-select-2",
            "#gone",
            Some("x"),
            None,
        )
        .unwrap_err();
        assert!(err.contains("selector matched no element: #gone"), "{err}");

        close_for("select-missing", "browser-select-2").unwrap();
    }

    #[test]
    fn a_select_without_a_value_or_a_checked_flag_is_refused_before_the_browser() {
        let err = select_for("main", "browser-nope", "#a", None, None).unwrap_err();
        assert!(err.contains("`value`"), "{err}");
        assert!(!err.contains("unknown browser session"), "{err}");
    }

    #[test]
    #[cfg(unix)]
    fn a_form_control_that_cannot_be_toggled_says_what_it_is() {
        insert_fake_session_with(
            "toggle-owner",
            "browser-toggle-1",
            |_| json!({"result": {"type": "object", "value": {"status": "not-togglable", "tag": "div"}}}),
        );

        let err = select_for(
            "toggle-owner",
            "browser-toggle-1",
            "#panel",
            None,
            Some(true),
        )
        .unwrap_err();
        assert!(err.contains("is a `div`"), "{err}");

        close_for("toggle-owner", "browser-toggle-1").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn submitting_an_element_outside_a_form_is_refused() {
        insert_fake_session_with(
            "submit-owner",
            "browser-submit-1",
            |_| json!({"result": {"type": "object", "value": {"status": "no-form"}}}),
        );

        let err = submit_for("submit-owner", "browser-submit-1", "#orphan").unwrap_err();
        assert!(err.contains("#orphan is not inside a form"), "{err}");

        close_for("submit-owner", "browser-submit-1").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn uploading_refuses_an_input_that_is_not_a_file_input() {
        insert_fake_session_with("upload-owner", "browser-upload-1", |request| {
            if request.get("method").and_then(Value::as_str) == Some("Runtime.evaluate") {
                return json!({"result": {"type": "string", "value": "text"}});
            }
            json!({})
        });

        let err = upload_for(
            "upload-owner",
            "browser-upload-1",
            "#note",
            &[PathBuf::from("/tmp/x")],
        )
        .unwrap_err();
        assert!(err.contains("is a `text` input, not a file input"), "{err}");

        close_for("upload-owner", "browser-upload-1").unwrap();
    }

    #[test]
    fn an_upload_with_no_files_or_too_many_is_refused_before_the_browser() {
        let err = upload_for("main", "browser-nope", "#f", &[]).unwrap_err();
        assert!(err.contains("no files to upload"), "{err}");
        let many: Vec<PathBuf> = (0..=MAX_UPLOAD_FILES)
            .map(|n| PathBuf::from(format!("/tmp/{n}")))
            .collect();
        let err = upload_for("main", "browser-nope", "#f", &many).unwrap_err();
        assert!(err.contains(&MAX_UPLOAD_FILES.to_string()), "{err}");
        assert!(!err.contains("unknown browser session"), "{err}");
    }

    // --- capturing a live page -------------------------------------------------------------

    #[test]
    fn a_session_screenshot_refuses_a_format_the_browser_does_not_write() {
        let err = screenshot_session_for(
            "main",
            "browser-nope",
            Path::new("/tmp/out.webp"),
            "webp",
            false,
            1_000,
        )
        .unwrap_err();
        assert!(err.contains("use png or jpeg"), "{err}");
        assert!(!err.contains("unknown browser session"), "{err}");
    }

    // --- the small helpers ------------------------------------------------------------------

    #[test]
    fn base64_payloads_decode_to_the_bytes_they_stand_for() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("AP+A").unwrap(), vec![0x00, 0xFF, 0x80]);
        assert!(base64_decode("aGVs bG8=\n").unwrap() == b"hello");
        assert!(base64_decode("").unwrap().is_empty());
    }

    #[test]
    fn a_payload_that_is_not_base64_is_refused_with_the_offending_character() {
        let err = base64_decode("aGV$sbG8=").unwrap_err();
        assert!(err.contains('$'), "{err}");
    }

    #[test]
    fn a_search_query_is_embedded_as_a_javascript_string() {
        let js = js_find("a'b\"c", 5, 10);
        assert!(js.contains(r#""a'b\"c""#), "{js}");
        assert!(js.contains("matches.length < 5"), "{js}");
    }

    #[test]
    fn a_select_sends_the_value_and_the_checked_flag_separately() {
        let js = js_select("#a", Some("blue"), None);
        assert!(js.contains(r#"o.value === "blue""#), "{js}");
        assert!(js.contains("(null === null) ? !el.checked : null"), "{js}");
        let js = js_select("#a", None, Some(false));
        assert!(
            js.contains("const next = (false === null) ? !el.checked : false;"),
            "{js}"
        );
    }

    #[test]
    fn long_text_is_clipped_with_a_marker() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("abcdef", 3), "abc…");
    }

    #[test]
    fn the_console_recorder_hooks_errors_and_keeps_the_original_call() {
        assert!(CONSOLE_RECORDER.contains("window.__vikramConsole"));
        assert!(CONSOLE_RECORDER.contains("unhandledrejection"));
        assert!(CONSOLE_RECORDER.contains("original(...args)"));
        // A second install is a no-op rather than a second wrapper around the first.
        assert!(CONSOLE_RECORDER.contains("if (window.__vikramConsole) return"));
    }

    #[test]
    fn the_console_read_clears_only_when_asked() {
        assert!(js_console_read(true).contains("r.entries.length = 0"));
        assert!(js_console_read(false).contains("false) r.entries.length = 0"));
    }

    #[test]
    fn the_network_recorder_covers_both_transports_and_the_resource_timing() {
        assert!(NETWORK_RECORDER.contains("window.fetch"));
        assert!(NETWORK_RECORDER.contains("XMLHttpRequest.prototype.send"));
        assert!(NETWORK_RECORDER.contains("loadend"));
        assert!(js_network_read(false).contains("getEntriesByType('resource')"));
    }
}
