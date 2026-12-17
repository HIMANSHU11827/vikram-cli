use serde_json::{Value, json};
use std::time::Duration;
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;
pub struct BrowserFetch;

impl Tool for BrowserFetch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.fetch".into(),
            description: "Fetch a URL and return its content.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "max_length": {"type": "integer"}
                },
                "required": ["url"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let url = arg_str(args, "url")?;
        Ok(PermissionRequest::new(
            ActionKind::Network,
            "browser.fetch",
            url,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let url = arg_str(args, "url")?;
        let max_length = args
            .get("max_length")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .filter(|&n| n > 0)
            .unwrap_or(10_000);

        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = match reqwest::blocking::Client::builder()
            .use_preconfigured_tls(crate::tls_config())
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
            .timeout(Duration::from_secs(20))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolOutput {
                    content: format!("http client error: {e}"),
                    ok: false,
                });
            }
        };

        let response = match client.get(&url).send() {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutput {
                    content: format!("http request failed: {e}"),
                    ok: false,
                });
            }
        };

        if !response.status().is_success() {
            return Ok(ToolOutput {
                content: format!("http error: {}", response.status()),
                ok: false,
            });
        }

        let body = match response.text() {
            Ok(t) => t,
            Err(e) => {
                return Ok(ToolOutput {
                    content: format!("failed to read response body: {e}"),
                    ok: false,
                });
            }
        };

        let document = scraper::Html::parse_document(&body);
        let title = document
            .select(&scraper::Selector::parse("title").unwrap())
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();

        let text = if let Ok(sel) = scraper::Selector::parse("body") {
            document
                .select(&sel)
                .next()
                .map(|e| e.text().collect::<Vec<_>>().join(" "))
                .unwrap_or_else(|| body.clone())
        } else {
            body.clone()
        };

        // Collapse whitespace.
        let mut collapsed = String::with_capacity(text.len());
        let mut prev_space = true;
        for ch in text.chars() {
            if ch.is_whitespace() {
                if !prev_space {
                    collapsed.push(' ');
                }
                prev_space = true;
            } else {
                collapsed.push(ch);
                prev_space = false;
            }
        }
        let collapsed = collapsed.trim().to_string();

        let content = if collapsed.chars().count() > max_length {
            collapsed.chars().take(max_length).collect::<String>() + "... [truncated]"
        } else {
            collapsed
        };

        let out = format!("Title: {title}\nURL: {url}\n\n{content}");
        Ok(ToolOutput {
            content: carried(out, ctx),
            ok: true,
        })
    }
}

// Alias for compatibility with alternate naming.
pub type BrowserFetchTool = BrowserFetch;

/// How long a DOM-aware browser call may take; `timeout_ms` overrides the module default.
fn browser_timeout(args: &Value) -> u64 {
    args.get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(crate::browser::DEFAULT_TIMEOUT_MS)
        .clamp(1_000, 120_000)
}

/// The approval prompt prints the resource verbatim, so it has to say what the call will do —
/// a bare session id hid the script, selector or text being sent to the page. Kept to one line
/// and roughly 120 characters.
fn resource_summary(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// The readable text of a page as the browser rendered it.
///
/// The difference from `browser.fetch` is the whole point: `--dump-dom` runs the page's scripts
/// first, so client-rendered content is visible. The readable text is a convenience; the serialized
/// DOM is kept behind `raw` so nothing is lost to the text projection.
pub struct BrowserDom;

impl Tool for BrowserDom {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.dom".into(),
            description: "Load a URL in headless Chromium and return the rendered page as text."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "raw": {"type": "boolean"},
                    "timeout_ms": {"type": "integer"}
                },
                "required": ["url"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let url = arg_str(args, "url")?;
        Ok(PermissionRequest::new(
            ActionKind::Network,
            "browser.dom",
            url,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let url = arg_str(args, "url")?;
        let raw = args.get("raw").and_then(Value::as_bool).unwrap_or(false);
        let dom = match crate::browser::capture::navigate(&url, browser_timeout(args)) {
            Ok(dom) => dom,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e,
                    ok: false,
                });
            }
        };
        if raw {
            return Ok(ToolOutput {
                content: carried(dom, ctx),
                ok: true,
            });
        }
        let text = crate::browser::extract_text(&dom);
        let links = crate::browser::extract_links(&dom).len();
        let controls = crate::browser::extract_forms(&dom).len();
        let opening = format!(
            "URL: {url}\nbrowser: {}\nDOM: {} bytes, {links} links, {controls} form controls\n",
            crate::browser::describe_available(),
            dom.len()
        );
        let closing = "\n[this is the readable text only — the full serialized DOM is available by \
                       calling browser.dom again with raw=true]";
        if text.is_empty() {
            return Ok(ToolOutput {
                content: carried(format!("{opening}\n(no readable text)\n{closing}"), ctx),
                ok: true,
            });
        }
        Ok(ToolOutput {
            content: carried(format!("{opening}\n{text}\n{closing}"), ctx),
            ok: true,
        })
    }
}

/// Every link on a page, as the browser rendered it.
pub struct BrowserLinks;

impl Tool for BrowserLinks {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.links".into(),
            description: "Load a URL in headless Chromium and list its links (text and target)."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "timeout_ms": {"type": "integer"}
                },
                "required": ["url"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let url = arg_str(args, "url")?;
        Ok(PermissionRequest::new(
            ActionKind::Network,
            "browser.links",
            url,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let url = arg_str(args, "url")?;
        let dom = match crate::browser::capture::navigate(&url, browser_timeout(args)) {
            Ok(dom) => dom,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e,
                    ok: false,
                });
            }
        };
        let links = crate::browser::extract_links(&dom);
        if links.is_empty() {
            return Ok(ToolOutput {
                content: format!("no links on {url}"),
                ok: true,
            });
        }
        let mut body = format!("URL: {url}\n{} links\n", links.len());
        for (index, (href, text)) in links.iter().enumerate() {
            if text.is_empty() {
                body.push_str(&format!("{}. {href}\n", index + 1));
            } else {
                body.push_str(&format!("{}. {text}\n   {href}\n", index + 1));
            }
        }
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

/// A PNG (or JPEG) of a page, written inside the workspace.
///
/// Two ways in, because they answer different questions. A `url` renders a page that is not open
/// yet, in a browser that exits afterwards. A `session` captures the page that *is* open, after
/// whatever a click or a keystroke did to it — and only that path can capture beyond the viewport.
pub struct BrowserScreenshot;

impl Tool for BrowserScreenshot {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.screenshot".into(),
            description: "Write a PNG or JPEG of a page inside the workspace. Pass `url` to render \
                          a fresh page, or `session` to capture the page an open browser session is \
                          on — including what interaction changed, and with `full_page` for more \
                          than the viewport."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "a page to render in a browser that is not open; not with `session`"},
                    "session": {"type": "string", "description": "an open browser session to capture; not with `url`"},
                    "path": {"type": "string", "description": "where to write the image, inside the workspace"},
                    "width": {"type": "integer", "description": "viewport width for a `url` render"},
                    "height": {"type": "integer", "description": "viewport height for a `url` render"},
                    "full_page": {"type": "boolean", "description": "capture the whole scrollable page; needs `session`"},
                    "format": {"type": "string", "enum": ["png", "jpeg"]},
                    "timeout_ms": {"type": "integer"}
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let path = arg_str(args, "path")?;
        // A fresh render fetches; a session capture only reads a page this process already opened.
        let action = match args.get("url").and_then(Value::as_str) {
            Some(url) if !url.trim().is_empty() => ActionKind::Network,
            _ => {
                arg_str(args, "session")?;
                ActionKind::Read
            }
        };
        Ok(PermissionRequest::new(
            action,
            "browser.screenshot",
            path,
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let raw_path = arg_str(args, "path")?;
        // The workspace check happens before the browser is even looked for: a refusal must not
        // depend on what is installed.
        let (path, display) = canonical_resource(&ctx.workspace_root, &raw_path)?;
        let format = args
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("png")
            .to_ascii_lowercase();
        if format != "png" && format != "jpeg" {
            return Ok(ToolOutput {
                content: format!("`{format}` is not a screenshot format; use png or jpeg"),
                ok: false,
            });
        }
        let full_page = args
            .get("full_page")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let timeout_ms = browser_timeout(args);
        let session = args
            .get("session")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let url = args
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());

        match (url, session) {
            (Some(_), Some(_)) => Ok(ToolOutput {
                content: "pass `url` for a fresh render or `session` for a page already open, not \
                          both"
                    .to_string(),
                ok: false,
            }),
            (Some(url), None) => {
                // A one-shot run is a browser that loads one page and exits: it has no scrollable
                // page to extend and no JPEG writer, and pretending otherwise would write a PNG
                // under a .jpg name.
                if full_page {
                    return Ok(ToolOutput {
                        content: "`full_page` needs a live `session`; a one-shot render can only \
                                  capture the viewport"
                            .to_string(),
                        ok: false,
                    });
                }
                if format != "png" {
                    return Ok(ToolOutput {
                        content:
                            "a one-shot render writes PNG only; pass `session` for format=jpeg"
                                .to_string(),
                        ok: false,
                    });
                }
                let width = args.get("width").and_then(Value::as_u64).unwrap_or(1280);
                let height = args.get("height").and_then(Value::as_u64).unwrap_or(800);
                let width = width.clamp(1, u64::from(crate::browser::MAX_DIMENSION)) as u32;
                let height = height.clamp(1, u64::from(crate::browser::MAX_DIMENSION)) as u32;
                let bin = match crate::browser::available() {
                    Some(bin) => bin,
                    None => {
                        return Ok(ToolOutput {
                            content: crate::browser::MISSING_BROWSER.to_string(),
                            ok: false,
                        });
                    }
                };
                match crate::browser::screenshot_with(&bin, url, &path, width, height, timeout_ms) {
                    Ok(written) => Ok(ToolOutput {
                        // The `IMAGE:` line is the host's artifact marker: the turn loop reads it
                        // back off this result and attaches the file to the assistant reply it
                        // belongs to.
                        content: format!(
                            "wrote {width}x{height} screenshot of {url} to {written}\nIMAGE:{written}"
                        ),
                        ok: true,
                    }),
                    Err(e) => Ok(ToolOutput {
                        content: format!("{e} (target was `{display}`)"),
                        ok: false,
                    }),
                }
            }
            (None, Some(session)) => match crate::browser::screenshot_session_for(
                &browser_owner(ctx),
                session,
                &path,
                &format,
                full_page,
                timeout_ms,
            ) {
                Ok(written) => Ok(ToolOutput {
                    content: format!(
                        "wrote {format} screenshot of {session}'s page to {written}\nIMAGE:{written}"
                    ),
                    ok: true,
                }),
                Err(e) => Ok(ToolOutput {
                    content: format!("{e} (target was `{display}`)"),
                    ok: false,
                }),
            },
            (None, None) => Err(VikramError::ToolInput(
                "missing required argument: pass `url` for a fresh render or `session` for a page \
                 already open"
                    .to_string(),
            )),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Interactive browser sessions
// ---------------------------------------------------------------------------------------------
//
// `browser.dom` renders a page and throws it away; these tools keep one page alive so the model can
// click a button, fill a field and read the result. Every one of them names its session, so an
// interaction can be refused when it belongs to a session policy has never seen. The resource is
// the session id rather than the selector: the session is the thing that was opened against a URL.

/// Open a live, interactive page.
pub struct BrowserOpen;

impl Tool for BrowserOpen {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.open".into(),
            description: "Open a URL in a headless Chromium session that stays alive for further \
                          interaction (browser.click, browser.type, browser.scroll, browser.text). \
                          Returns the session id the other browser.* tools take."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {"url": {"type": "string"}},
                "required": ["url"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let url = arg_str(args, "url")?;
        Ok(PermissionRequest::new(
            ActionKind::Network,
            "browser.open",
            url,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let url = arg_str(args, "url")?;
        let owner = browser_owner(ctx);
        match crate::browser::open_for(&owner, &url) {
            Ok(session) => Ok(ToolOutput {
                content: format!(
                    "session {session} opened on {url}\n{} session(s) live; close it with \
                     browser.close when the page is no longer needed",
                    crate::browser::count_for(&owner)
                ),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Send an existing session to another page.
pub struct BrowserNavigate;

impl Tool for BrowserNavigate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.navigate".into(),
            description:
                "Navigate an open browser session to a new URL, keeping the session's cookies, \
                          history and page. Only http://, https:// and about:blank are allowed. \
                          The result names the URL the browser actually landed on, so a redirect \
                          stays visible."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "url": {"type": "string"}
                },
                "required": ["session", "url"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let url = arg_str(args, "url")?;
        Ok(PermissionRequest::new(
            ActionKind::Network,
            "browser.navigate",
            resource_summary(&format!("{session}: {url}")),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let url = arg_str(args, "url")?;
        match crate::browser::navigate_session_for(&browser_owner(ctx), &session, &url) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Evaluate JavaScript in a live session.
pub struct BrowserEval;

impl Tool for BrowserEval {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.eval".into(),
            description:
                "Run JavaScript in an open browser session and return the result; objects \
                          come back as JSON."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "js": {"type": "string"}
                },
                "required": ["session", "js"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let js = arg_str(args, "js")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.eval",
            resource_summary(&format!("{session}: {js}")),
            // Arbitrary JS in an authenticated page can mutate anything the page can: it is a
            // local mutation like click/type, never a read.
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let js = arg_str(args, "js")?;
        match crate::browser::eval_for(&browser_owner(ctx), &session, &js) {
            Ok(value) => Ok(ToolOutput {
                content: carried(value, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Click an element by CSS selector.
pub struct BrowserClick;

impl Tool for BrowserClick {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.click".into(),
            description: "Click the first element matching a CSS selector in an open browser \
                          session."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "selector": {"type": "string"}
                },
                "required": ["session", "selector"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.click",
            resource_summary(&format!("{session}: {selector}")),
            // A click changes the page, and a page can submit a form: that is a local mutation.
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        match crate::browser::click_for(&browser_owner(ctx), &session, &selector) {
            Ok(report) => Ok(ToolOutput {
                content: report,
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Set the value of an input field.
pub struct BrowserType;

impl Tool for BrowserType {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.type".into(),
            description: "Focus the first element matching a CSS selector in an open browser \
                          session and set its value, dispatching input and change events."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "selector": {"type": "string"},
                    "text": {"type": "string"}
                },
                "required": ["session", "selector", "text"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        let text = arg_str(args, "text")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.type",
            resource_summary(&format!("{session}: {selector} = {text}")),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        let text = arg_str(args, "text")?;
        match crate::browser::type_text_for(&browser_owner(ctx), &session, &selector, &text) {
            Ok(report) => Ok(ToolOutput {
                content: report,
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Scroll the page.
pub struct BrowserScroll;

impl Tool for BrowserScroll {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.scroll".into(),
            description: "Scroll an open browser session's page by a number of pixels and report \
                          the new offset."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "x": {"type": "integer"},
                    "y": {"type": "integer"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
        let y = args.get("y").and_then(Value::as_i64).unwrap_or(0);
        let mut parts = Vec::new();
        if x != 0 {
            parts.push(format!(
                "{} {}px",
                if x > 0 { "right" } else { "left" },
                x.abs()
            ));
        }
        if y != 0 {
            parts.push(format!(
                "{} {}px",
                if y > 0 { "down" } else { "up" },
                y.abs()
            ));
        }
        let direction = if parts.is_empty() {
            "no movement".to_string()
        } else {
            parts.join(", ")
        };
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.scroll",
            resource_summary(&format!("{session}: scroll {direction}")),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
        let y = args.get("y").and_then(Value::as_i64).unwrap_or(0);
        if x == 0 && y == 0 {
            return Ok(ToolOutput {
                content: "nothing to do: both `x` and `y` are zero".to_string(),
                ok: false,
            });
        }
        match crate::browser::scroll_for(&browser_owner(ctx), &session, x, y) {
            Ok(report) => Ok(ToolOutput {
                content: report,
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// The visible text of a live page.
pub struct BrowserText;

impl Tool for BrowserText {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.text".into(),
            description:
                "Return the visible text of an open browser session's current page, after \
                          any interaction."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {"session": {"type": "string"}},
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.text",
            session,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        match crate::browser::text_for(&browser_owner(ctx), &session) {
            Ok(text) if text.trim().is_empty() => Ok(ToolOutput {
                content: "(the page has no visible text)".to_string(),
                ok: true,
            }),
            Ok(text) => Ok(ToolOutput {
                content: carried(text, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// End a session.
pub struct BrowserClose;

impl Tool for BrowserClose {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.close".into(),
            description: "Close an open browser session and stop its browser process.".into(),
            schema: json!({
                "type": "object",
                "properties": {"session": {"type": "string"}},
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.close",
            session,
            // The process being stopped is one this process started; nothing outside is touched.
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let owner = browser_owner(ctx);
        match crate::browser::close_for(&owner, &session) {
            Ok(()) => Ok(ToolOutput {
                content: format!(
                    "closed {session}; {} session(s) live",
                    crate::browser::count_for(&owner)
                ),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// The entity a browser session belongs to: a bot's pages are that bot's alone, an agent
/// run's are that agent's, and everything else shares the operator's scope — the same split
/// the memory scopes use, so one hive participant can never drive another's browser.
fn browser_owner(ctx: &ToolContext) -> String {
    if let Some(bot) = ctx.bot.as_deref().filter(|bot| !bot.is_empty()) {
        return format!("bot:{bot}");
    }
    if let Some(agent) = ctx.agent.as_deref().filter(|agent| !agent.is_empty()) {
        return format!("agent:{agent}");
    }
    crate::browser::DEFAULT_SCOPE.to_string()
}

/// Which sessions are live.
pub struct BrowserSessions;

impl Tool for BrowserSessions {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.sessions".into(),
            description: "List this caller's live browser sessions and the page each is on.".into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    fn permission(&self, _args: &Value) -> Result<PermissionRequest, VikramError> {
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.sessions",
            "*",
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, _args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let sessions = crate::browser::describe_sessions_for(&browser_owner(ctx));
        if sessions.is_empty() {
            return Ok(ToolOutput {
                content: format!(
                    "no browser sessions are open (browser: {})",
                    crate::browser::describe_available()
                ),
                ok: true,
            });
        }
        let mut body = format!("{} session(s):\n", sessions.len());
        for line in sessions {
            body.push_str(&format!("- {line}\n"));
        }
        Ok(ToolOutput {
            content: carried(body, ctx),
            ok: true,
        })
    }
}

/// Which pages a session's browser has open.
pub struct BrowserTabs;

impl Tool for BrowserTabs {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.tabs".into(),
            description:
                "List the pages open in an open browser session's browser, marking the one \
                          the session is driving. The target ids are what browser.tab.switch and \
                          browser.tab.close take."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.tabs",
            session,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        match crate::browser::tabs_for(&browser_owner(ctx), &session) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Open another page in the same browser.
pub struct BrowserTabOpen;

impl Tool for BrowserTabOpen {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.tab.open".into(),
            description: "Open a new page in an open session's browser and make it the page later \
                          browser.* calls drive. The session keeps its cookies and its other tabs."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "url": {"type": "string"}
                },
                "required": ["session", "url"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let url = arg_str(args, "url")?;
        Ok(PermissionRequest::new(
            ActionKind::Network,
            "browser.tab.open",
            resource_summary(&format!("{session}: {url}")),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let url = arg_str(args, "url")?;
        match crate::browser::tab_open_for(&browser_owner(ctx), &session, &url) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Close one page of a browser.
pub struct BrowserTabClose;

impl Tool for BrowserTabClose {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.tab.close".into(),
            description: "Close one page of an open session's browser, by target id or the active \
                          page when none is named. The last remaining page is refused: a browser \
                          with no page has nothing left to drive."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "target": {"type": "string"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let target = args.get("target").and_then(Value::as_str).unwrap_or("");
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.tab.close",
            resource_summary(&format!(
                "{session}: {}",
                if target.trim().is_empty() {
                    "close the active page"
                } else {
                    target
                }
            )),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let target = args
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        match crate::browser::tab_close_for(&browser_owner(ctx), &session, target) {
            Ok(report) => Ok(ToolOutput {
                content: report,
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Make another open page the session's active one.
pub struct BrowserTabSwitch;

impl Tool for BrowserTabSwitch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.tab.switch".into(),
            description: "Make an already-open page the one an open session drives, so a later \
                          click, type or text call lands on it. The target ids come from \
                          browser.tabs."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "target": {"type": "string"}
                },
                "required": ["session", "target"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let target = arg_str(args, "target")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.tab.switch",
            resource_summary(&format!("{session}: {target}")),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let target = arg_str(args, "target")?;
        match crate::browser::tab_switch_for(&browser_owner(ctx), &session, &target) {
            Ok(report) => Ok(ToolOutput {
                content: report,
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Find text in the page the session is on.
pub struct BrowserFind;

impl Tool for BrowserFind {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.find".into(),
            description: "Find a plain-text query in an open session's page, case-insensitively, \
                          and return the number of hits with a short snippet around each. Reads the \
                          page that is loaded now, after any interaction."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "query": {"type": "string"},
                    "limit": {"type": "integer"}
                },
                "required": ["session", "query"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let query = arg_str(args, "query")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.find",
            resource_summary(&format!("{session}: {query}")),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let query = arg_str(args, "query")?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        match crate::browser::find_for(&browser_owner(ctx), &session, &query, limit) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// The accessibility tree of the page the session is on.
pub struct BrowserA11y;

impl Tool for BrowserA11y {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.a11y".into(),
            description:
                "Return the accessibility tree of an open session's page as role, name and \
                          value lines, indented by depth. Each line carries an index into this \
                          answer and, when the browser supplies one, the backend node id that \
                          addresses the same element in a later call."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.a11y",
            session,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        match crate::browser::a11y_for(&browser_owner(ctx), &session) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Set a form control's value.
pub struct BrowserSelect;

impl Tool for BrowserSelect {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.select".into(),
            description:
                "Choose an option of a <select> by `value` (or by its visible text), or set \
                          a checkbox/radio with `checked` — toggling it when `checked` is left \
                          out. Input and change events are dispatched, so a framework sees the \
                          change."
                    .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "selector": {"type": "string"},
                    "value": {"type": "string"},
                    "checked": {"type": "boolean"}
                },
                "required": ["session", "selector"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        let described = match args.get("value").and_then(Value::as_str) {
            Some(value) => value.to_string(),
            None => match args.get("checked").and_then(Value::as_bool) {
                Some(checked) => checked.to_string(),
                None => "nothing".to_string(),
            },
        };
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.select",
            resource_summary(&format!("{session}: {selector} = {described}")),
            SideEffect::LocalMutation,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        let value = args.get("value").and_then(Value::as_str);
        let checked = args.get("checked").and_then(Value::as_bool);
        match crate::browser::select_for(&browser_owner(ctx), &session, &selector, value, checked) {
            Ok(report) => Ok(ToolOutput {
                content: report,
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Submit the form containing an element.
pub struct BrowserSubmit;

impl Tool for BrowserSubmit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.submit".into(),
            description: "Submit the form containing the first element matching a CSS selector, \
                          using requestSubmit() so validation and submit handlers still run. Works \
                          when the selector names the form itself or any control inside it."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "selector": {"type": "string"}
                },
                "required": ["session", "selector"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.submit",
            resource_summary(&format!("{session}: submit {selector}")),
            // Submitting sends the form's fields to the page's origin — an external change,
            // not a page-local edit.
            SideEffect::ExternalChange,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        match crate::browser::submit_for(&browser_owner(ctx), &session, &selector) {
            Ok(report) => Ok(ToolOutput {
                content: report,
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Put files into a file input.
pub struct BrowserUpload;

impl Tool for BrowserUpload {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.upload".into(),
            description: "Set the files on the <input type=file> matching a CSS selector in an open \
                          session's page. Every path must be inside the workspace; at most 10 files \
                          and 25 MB in total are accepted in one call."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "selector": {"type": "string"},
                    "files": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["session", "selector", "files"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        let count = arg_array(args, "files")?.len();
        Ok(PermissionRequest::new(
            ActionKind::Execute,
            "browser.upload",
            resource_summary(&format!("{session}: {selector} <- {count} file(s)")),
            // The files leave the workspace for the page's origin, where the form sends them:
            // staging them into a remote form is already an external change.
            SideEffect::ExternalChange,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let selector = arg_str(args, "selector")?;
        let requested = arg_array(args, "files")?;
        if requested.is_empty() {
            return Ok(ToolOutput {
                content: "no files to upload: `files` is empty".to_string(),
                ok: false,
            });
        }
        if requested.len() > crate::browser::MAX_UPLOAD_FILES {
            return Ok(ToolOutput {
                content: format!(
                    "{} files given; one upload may set at most {}",
                    requested.len(),
                    crate::browser::MAX_UPLOAD_FILES
                ),
                ok: false,
            });
        }
        // The workspace check comes first, and it is the same resolver every file tool uses: a
        // symlink out of the workspace is refused before the browser is consulted at all.
        let mut paths = Vec::with_capacity(requested.len());
        let mut total = 0u64;
        for raw in &requested {
            let Some(text) = raw.as_str() else {
                return Err(VikramError::ToolInput(
                    "argument `files` must be an array of strings".to_string(),
                ));
            };
            let (path, display) = canonical_resource(&ctx.workspace_root, text)?;
            let meta = match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(e) => {
                    return Ok(ToolOutput {
                        content: format!("cannot read `{display}`: {e}"),
                        ok: false,
                    });
                }
            };
            if !meta.is_file() {
                return Ok(ToolOutput {
                    content: format!("`{display}` is not a file"),
                    ok: false,
                });
            }
            total = total.saturating_add(meta.len());
            if total > crate::browser::MAX_UPLOAD_BYTES {
                return Ok(ToolOutput {
                    content: format!(
                        "the files total more than {} bytes; one upload may set at most that much",
                        crate::browser::MAX_UPLOAD_BYTES
                    ),
                    ok: false,
                });
            }
            paths.push(path);
        }
        match crate::browser::upload_for(&browser_owner(ctx), &session, &selector, &paths) {
            Ok(report) => Ok(ToolOutput {
                content: report,
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

pub struct CodeReview;

impl Tool for CodeReview {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "code.review".into(),
            description: "Collect git worktree diff and diffstat (`staged`, `unstaged`, or `all` \
                          against `base`, default `HEAD`) for review."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "base": {
                        "type": "string",
                        "description": "git ref to diff against (default `HEAD`); ignored when `scope` is `unstaged`"
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["staged", "unstaged", "all"],
                        "description": "which git worktree changes to include (default `all`)"
                    }
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let base = args.get("base").and_then(Value::as_str).unwrap_or("HEAD");
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "code.review",
            base,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let base = args
            .get("base")
            .and_then(Value::as_str)
            .unwrap_or("HEAD")
            .to_string();
        // `base` lands in argv verbatim: a leading `-` would hand git an option
        // instead of a revision — `--output=<path>` writes the diff to an arbitrary
        // file and `--ext-diff` runs a configured diff driver — under a permission
        // that only ever asked to read. Every git.rs verb rejects this spelling.
        if base.starts_with('-') {
            return Ok(ToolOutput {
                content: format!("`{base}` looks like an option, not a git revision"),
                ok: false,
            });
        }
        let scope = args
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("all")
            .to_string();

        let mut base_args: Vec<String> = vec!["diff".to_string()];
        match scope.as_str() {
            "staged" => {
                base_args.push("--cached".to_string());
                base_args.push(base.clone());
            }
            "unstaged" => {}
            _ => {
                base_args.push(base.clone());
            }
        }

        let mut stat_args = base_args.clone();
        stat_args.push("--stat".to_string());

        let run_git = |gargs: &[String]| -> Result<std::process::Output, String> {
            // `git diff` can run repository-configured diff drivers; the sandbox contains them.
            let mut cmd = std::process::Command::new("git");
            cmd.args(gargs).current_dir(&ctx.workspace_root);
            ctx.sandbox
                .wrap_command_enforced(&mut cmd, &ctx.workspace_root)
                .map_err(|e| format!("git diff refused by sandbox: {e}"))?;
            cmd.output().map_err(|e| format!("failed to run git: {e}"))
        };

        let stat_out = match run_git(&stat_args) {
            Ok(o) => o,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e,
                    ok: false,
                });
            }
        };
        let diff_out = match run_git(&base_args) {
            Ok(o) => o,
            Err(e) => {
                return Ok(ToolOutput {
                    content: e,
                    ok: false,
                });
            }
        };

        let stat = String::from_utf8_lossy(&stat_out.stdout).trim().to_string();
        let diff = String::from_utf8_lossy(&diff_out.stdout).trim().to_string();

        let ok = stat_out.status.success() && diff_out.status.success();

        let content = if !ok {
            let mut err = String::from_utf8_lossy(&diff_out.stderr).to_string();
            if err.trim().is_empty() {
                err = String::from_utf8_lossy(&stat_out.stderr).to_string();
            }
            format!("git diff failed: {}", err.trim())
        } else {
            format!(
                "=== Diff Stat ===\n{}\n\n=== Diff ===\n{}\n\nReview the above changes for bugs, security issues, and performance concerns.",
                stat, diff
            )
        };

        Ok(ToolOutput {
            content: carried(content, ctx),
            ok,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Inspection tools
//
// A page that looks wrong usually says why in three places: the console, the network panel and the
// numbers behind the load. These read those three, plus the CLI's own Lighthouse audit, so a failed
// browser interaction can be explained instead of guessed at. All are observations: no side effect
// is declared except Lighthouse's own, and that one runs in a browser of its own.
// ---------------------------------------------------------------------------------------------

/// Console output and page errors, recorded in the page.
pub struct BrowserConsole;

impl Tool for BrowserConsole {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.console".into(),
            description: "Read the page's console output and its page errors: `console.log`, \
                          warnings, uncaught exceptions and unhandled rejections. The recorder is \
                          installed by the first call, so entries logged before it ran are not in \
                          the list — call it once before the interaction and once after. Pass \
                          `clear` to read and empty the list in one go."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "clear": {"type": "boolean"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.console",
            session,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
        match crate::browser::console_for(&browser_owner(ctx), &session, clear) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// Requests the page made, hooked and measured.
pub struct BrowserNetwork;

impl Tool for BrowserNetwork {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.network".into(),
            description: "Read the requests the page made: hooked `fetch`/`XMLHttpRequest` calls \
                          with status and duration (a failure is recorded, not lost), and the \
                          browser's own resource timing for everything else the document loaded. \
                          The recorder starts on the first call; `clear` reads and empties it."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "clear": {"type": "boolean"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.network",
            session,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
        match crate::browser::network_for(&browser_owner(ctx), &session, clear) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// The page's performance counters and the shape of its load.
pub struct BrowserPerf;

impl Tool for BrowserPerf {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.perf".into(),
            description: "Read the page's performance counters — documents, nodes, listeners, JS \
                          heap, layout and style recalcs — and its navigation timing (TTFB, DOM \
                          ready, load, DNS, connect, transfer, resource count). Use it before and \
                          after an interaction to see what that interaction cost."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.perf",
            session,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        match crate::browser::perf_for(&browser_owner(ctx), &session) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// How much memory the page's JavaScript is holding.
pub struct BrowserHeap;

impl Tool for BrowserHeap {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.heap".into(),
            description: "Read the page's JavaScript heap usage — used, total, embedder heap and \
                          backing storage. This is the counter, not a snapshot: a full heap \
                          snapshot is a stream a profiler's UI reads, not a tool result."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "browser.heap",
            session,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        match crate::browser::heap_for(&browser_owner(ctx), &session) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

/// A Lighthouse audit of the page's URL, run by the CLI.
pub struct BrowserLighthouse;

impl Tool for BrowserLighthouse {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser.lighthouse".into(),
            description: "Audit the page the session is driving with the `lighthouse` CLI: \
                          category scores (performance, accessibility, best-practices, SEO) and \
                          the audits scoring below 90. The audit runs in a browser of its own \
                          against the page's URL; a machine without the CLI is told how to \
                          install it rather than given a score."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string"},
                    "categories": {"type": "string"}
                },
                "required": ["session"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        let session = arg_str(args, "session")?;
        Ok(PermissionRequest::new(
            ActionKind::Network,
            "browser.lighthouse",
            session,
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let session = arg_str(args, "session")?;
        let categories = args.get("categories").and_then(Value::as_str);
        match crate::browser::lighthouse_for(&browser_owner(ctx), &session, categories) {
            Ok(report) => Ok(ToolOutput {
                content: carried(report, ctx),
                ok: true,
            }),
            Err(e) => Ok(ToolOutput {
                content: e,
                ok: false,
            }),
        }
    }
}

// Alias for compatibility with alternate naming.
pub type CodeReviewTool = CodeReview;

// ---------------------------------------------------------------------------------------------
// Language server tools
//
// These are read-only queries against a real language server, so they inherit the read permission
// shape and declare no side effect. The server process itself is started and kept warm by
// [`LspPool`]; a missing server is reported as a failed observation with the install hint, never as
// a silent empty answer.
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_is_the_bot_then_the_agent_then_the_operator() {
        let mut ctx = ToolContext::default();
        assert_eq!(browser_owner(&ctx), crate::browser::DEFAULT_SCOPE);

        ctx.agent = Some("Rudra".to_owned());
        assert_eq!(browser_owner(&ctx), "agent:Rudra");

        // A bot identity is the entity boundary and wins over the agent's profile name.
        ctx.bot = Some("bot-a".to_owned());
        assert_eq!(browser_owner(&ctx), "bot:bot-a");

        // Empty identities fall through rather than producing an empty scope.
        ctx.bot = Some(String::new());
        assert_eq!(browser_owner(&ctx), "agent:Rudra");
        ctx.agent = Some(String::new());
        ctx.bot = None;
        assert_eq!(browser_owner(&ctx), crate::browser::DEFAULT_SCOPE);
    }

    #[test]
    #[cfg(unix)]
    fn browser_sessions_lists_only_the_callers_own_sessions() {
        crate::browser::cdp::insert_fake_session("bot:list-a", "browser-list-a");

        let ctx_a = ToolContext {
            bot: Some("list-a".to_owned()),
            ..ToolContext::default()
        };
        let out = BrowserSessions.run(&json!({}), &ctx_a).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("browser-list-a"), "{}", out.content);

        // Another bot sees none of them, and cannot drive the id either.
        let ctx_b = ToolContext {
            bot: Some("list-b".to_owned()),
            ..ToolContext::default()
        };
        let out = BrowserSessions.run(&json!({}), &ctx_b).unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(!out.content.contains("browser-list-a"), "{}", out.content);
        let out = BrowserEval
            .run(&json!({"session": "browser-list-a", "js": "1+1"}), &ctx_b)
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(
            out.content.contains("unknown browser session"),
            "{}",
            out.content
        );

        // The owner can.
        let out = BrowserEval
            .run(&json!({"session": "browser-list-a", "js": "1+1"}), &ctx_a)
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(out.content, "pong");

        crate::browser::close_for("bot:list-a", "browser-list-a").unwrap();
    }

    #[test]
    fn code_review_refuses_an_option_spelled_base() {
        // `base` reaches `git diff` argv verbatim; a leading `-` would turn the read-only
        // review into `git diff --output=<path>` (an arbitrary file write) or `--ext-diff`
        // (a configured driver). The refusal must come before git is even invoked.
        let out = CodeReview
            .run(
                &json!({"base": "--output=/tmp/vikram-review-should-not-exist.diff"}),
                &ToolContext::default(),
            )
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        assert!(
            out.content.contains("not a git revision"),
            "{}",
            out.content
        );
        assert!(!std::path::Path::new("/tmp/vikram-review-should-not-exist.diff").exists());
    }

    #[test]
    fn page_interactions_declare_the_effect_they_can_actually_have() {
        let eval = BrowserEval
            .permission(&json!({"session": "s1", "js": "document.title"}))
            .unwrap();
        assert_eq!(eval.action, ActionKind::Execute);
        assert_eq!(eval.side_effect, SideEffect::LocalMutation);

        // Click and type only change the page itself; submit and upload send data to the
        // page's origin.
        for (request, expected) in [
            (
                BrowserClick
                    .permission(&json!({"session": "s1", "selector": "#go"}))
                    .unwrap(),
                SideEffect::LocalMutation,
            ),
            (
                BrowserType
                    .permission(&json!({"session": "s1", "selector": "#q", "text": "hi"}))
                    .unwrap(),
                SideEffect::LocalMutation,
            ),
            (
                BrowserSubmit
                    .permission(&json!({"session": "s1", "selector": "#search"}))
                    .unwrap(),
                SideEffect::ExternalChange,
            ),
            (
                BrowserUpload
                    .permission(&json!({"session": "s1", "selector": "#f", "files": ["a.txt"]}))
                    .unwrap(),
                SideEffect::ExternalChange,
            ),
        ] {
            assert_eq!(request.side_effect, expected, "{}", request.verb);
            assert_eq!(request.action, ActionKind::Execute, "{}", request.verb);
        }
    }
}
