//! Live browser tests: these spawn the installed Chromium and drive a real page over CDP.
//!
//! They skip (return early) when no browser is installed, so a machine without one stays green;
//! on a machine with one they must actually exercise it — there is no `#[ignore]` here.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use vikram_runtime::browser::{cdp, screenshot};

const PAGE: &str = r#"<!doctype html>
<html><head><title>Vikram Browser Test</title></head>
<body>
  <h1 id="heading">hello from a real browser</h1>
  <button id="button" onclick="document.getElementById('result').textContent='clicked'; document.body.dataset.clicked='yes'">press</button>
  <input id="field" />
  <div id="result">not clicked</div>
  <div id="typed"></div>
  <select id="lang"><option value="en">English</option><option value="fr">Français</option></select>
  <input id="agree" type="checkbox" />
  <form id="form" onsubmit="event.preventDefault(); document.body.dataset.submitted='yes'">
    <input id="q" name="q" />
    <button id="send" type="submit">send</button>
  </form>
  <input id="file" type="file" />
  <script>
    document.getElementById('field').addEventListener('input', (event) => {
      document.getElementById('typed').textContent = event.target.value;
    });
  </script>
</body></html>"#;

struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let port = listener.local_addr().expect("local addr").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buffer = [0u8; 2048];
                        let _ = stream.read(&mut buffer);
                        let body = PAGE.as_bytes();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct Session(Option<String>);

impl Session {
    fn open(url: &str) -> Result<Self, String> {
        Ok(Self(Some(cdp::open(url)?)))
    }

    fn id(&self) -> &str {
        self.0.as_deref().unwrap_or_default()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            let _ = cdp::close(&id);
        }
    }
}

fn open_or_skip(url: &str) -> Option<Session> {
    match Session::open(url) {
        Ok(session) => Some(session),
        Err(err) if err.contains("no supported browser") || err.contains("VIKRAM_CHROMIUM") => {
            eprintln!("skipping live browser test: {err}");
            None
        }
        Err(err) => panic!("browser failed to open {url}: {err}"),
    }
}

#[test]
fn a_local_page_loads_and_evaluates_in_the_browser() {
    let server = Server::start();
    let Some(session) = open_or_skip(&server.url()) else {
        return;
    };
    let title = cdp::eval(session.id(), "document.title").expect("evaluate document.title");
    assert!(
        title.contains("Vikram Browser Test"),
        "unexpected title: {title}"
    );
    let heading = cdp::eval(
        session.id(),
        "document.getElementById('heading').textContent",
    )
    .expect("read heading");
    assert!(heading.contains("hello from a real browser"), "{heading}");
    let body = cdp::text(session.id()).expect("read page text");
    assert!(body.contains("hello from a real browser"), "{body}");
}

#[test]
fn a_real_click_updates_the_dom() {
    let server = Server::start();
    let Some(session) = open_or_skip(&server.url()) else {
        return;
    };
    let before = cdp::eval(
        session.id(),
        "document.getElementById('result').textContent",
    )
    .expect("read result before click");
    assert_eq!(before, "not clicked");
    cdp::click(session.id(), "#button").expect("trusted click");
    let after = cdp::eval(
        session.id(),
        "document.getElementById('result').textContent",
    )
    .expect("read result after click");
    assert_eq!(after, "clicked");
    let trusted =
        cdp::eval(session.id(), "document.body.dataset.clicked").expect("read click marker");
    assert_eq!(trusted, "yes");
}

#[test]
fn typing_reaches_the_page_as_input_events() {
    let server = Server::start();
    let Some(session) = open_or_skip(&server.url()) else {
        return;
    };
    cdp::type_text(session.id(), "#field", "vikram").expect("type into the field");
    let value = cdp::eval(session.id(), "document.getElementById('field').value")
        .expect("read input value");
    assert_eq!(value, "vikram");
    let echoed = cdp::eval(session.id(), "document.getElementById('typed').textContent")
        .expect("read input listener output");
    assert_eq!(echoed, "vikram");
}

#[test]
fn a_screenshot_is_a_real_png_with_the_requested_size() {
    let server = Server::start();
    let dir = std::env::temp_dir().join(format!(
        "vikram-browser-shot-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("page.png");
    let result = screenshot(&server.url(), &path, 800, 600);
    match result {
        Ok(path) => {
            let bytes = std::fs::read(&path).expect("read screenshot");
            assert!(
                bytes.len() > 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
                "not a PNG: {} bytes",
                bytes.len()
            );
            // IHDR width/height live at bytes 16..24, big-endian.
            let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            assert_eq!((width, height), (800, 600), "unexpected PNG size");
        }
        Err(err) if err.contains("no supported browser") => {
            eprintln!("skipping live screenshot test: {err}");
        }
        Err(err) => panic!("screenshot failed: {err}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unreachable_page_fails_instead_of_hanging() {
    // Port 1 on loopback is closed; `open` must report an error, not spin forever.
    let started = std::time::Instant::now();
    match cdp::open("http://127.0.0.1:1/") {
        Ok(session) => {
            let _ = cdp::close(&session);
            panic!("opening a closed port unexpectedly succeeded");
        }
        Err(err) => {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "failure took {:?}",
                started.elapsed()
            );
            assert!(!err.is_empty(), "empty error");
        }
    }
}

/// The page tools the fake session can only imitate: tabs, a page search, the accessibility tree,
/// a form control, an upload and a capture of the live page. One browser, one page load, so this
/// costs the same as one of the tests above rather than one launch per capability.
#[test]
fn page_tools_drive_a_real_browser() {
    let server = Server::start();
    let Some(session) = open_or_skip(&server.url()) else {
        return;
    };
    let id = session.id();

    let found = cdp::find(id, "hello").expect("find text in the page");
    assert!(found.contains("match(es)"), "{found}");
    assert!(found.contains("hello from a real browser"), "{found}");

    let tree = cdp::a11y(id).expect("read the accessibility tree");
    assert!(tree.contains("button"), "{tree}");
    assert!(tree.contains("checkbox"), "{tree}");

    let selected = cdp::select(id, "#lang", Some("fr"), None).expect("choose an option");
    assert!(selected.contains('f'), "{selected}");
    assert_eq!(
        cdp::eval(id, "document.getElementById('lang').value").expect("read the select"),
        "fr"
    );

    let toggled = cdp::select(id, "#agree", None, Some(true)).expect("check the box");
    assert!(toggled.contains("checked"), "{toggled}");
    assert_eq!(
        cdp::eval(id, "String(document.getElementById('agree').checked)")
            .expect("read the checkbox"),
        "true"
    );

    let submitted = cdp::submit(id, "#q").expect("submit the form");
    assert!(submitted.contains("submitted"), "{submitted}");
    assert_eq!(
        cdp::eval(id, "document.body.dataset.submitted || ''").expect("read the form event"),
        "yes"
    );

    let dir = tempfile::tempdir().expect("temp dir");
    let upload = dir.path().join("payload.txt");
    std::fs::write(&upload, b"hello upload").expect("write the upload");
    let uploaded = cdp::upload(id, "#file", std::slice::from_ref(&upload)).expect("set the file");
    assert!(uploaded.contains("1 file(s)"), "{uploaded}");
    assert_eq!(
        cdp::eval(id, "document.getElementById('file').files[0].name").expect("read the file name"),
        "payload.txt"
    );

    let before = cdp::tabs(id).expect("list tabs");
    assert!(before.contains("1 page(s)"), "{before}");
    let opened = cdp::tab_open(id, "about:blank").expect("open a tab");
    assert!(opened.contains("opened tab"), "{opened}");
    let after = cdp::tabs(id).expect("list tabs after opening one");
    assert!(after.contains("2 page(s)"), "{after}");
    assert_eq!(
        cdp::eval(id, "location.href").expect("read the active page"),
        "about:blank",
        "the new tab is the page later calls drive"
    );

    let live = dir.path().join("live.jpg");
    let written =
        cdp::screenshot_session(id, &live, "jpeg", true, 20_000).expect("capture the live page");
    let bytes = std::fs::read(&written).expect("read the capture");
    assert!(bytes.len() > 1_000, "{} bytes", bytes.len());
    assert_eq!(&bytes[..2], &[0xFF, 0xD8], "a JPEG starts with FFD8");

    let closed = cdp::tab_close(id, None).expect("close the active tab");
    assert!(closed.contains("1 page(s) left"), "{closed}");
    let heading = cdp::eval(id, "document.getElementById('heading').textContent")
        .expect("read the surviving page");
    assert!(
        heading.contains("hello from a real browser"),
        "the session re-attached to the surviving page: {heading}"
    );
}
