//! GTK4 + WebKitGTK 6.0 + gtk4-layer-shell host.
//!
//! One transparent `Layer::Overlay` surface sized to the web page's widget cluster. The page
//! (HTML/CSS/JS, embedded below) draws the Roamies-style orb and HUD; it posts JSON messages
//! through `window.webkit.messageHandlers.loom`, and the host pushes state snapshots back with
//! `window.Loom.update(state)`.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4 as gtk;
use gtk4::gdk;
use gtk4::glib::{self, ControlFlow};
use gtk4::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use webkit6::prelude::*;

use crate::bridge::{self, BridgeAction};
use crate::cli::RunConfig;
use crate::gateway::worker::{ActionRequest, GatewayHandle};
use crate::host::placement::placement_for;
use crate::host::{HostError, LAYER_SHELL_MISSING_MESSAGE};
use crate::model::{Mode, UiState};
use crate::reducer::{self, Command, Input};

const PAGE_TEMPLATE: &str = include_str!("../../ui/index.html");
const STYLES: &str = include_str!("../../ui/styles.css");
const APP_JS: &str = include_str!("../../ui/app.js");
const ORBS_JS: &str = concat!(
    include_str!("../../ui/orbs/_kit.js"), "\n",
    include_str!("../../ui/orbs/01-pixel-reactor.js"), "\n",
    include_str!("../../ui/orbs/02-holographic-globe.js"), "\n",
    include_str!("../../ui/orbs/03-particle-ring-core.js"), "\n",
    include_str!("../../ui/orbs/04-pixel-particle-sphere.js"), "\n",
    include_str!("../../ui/orbs/05-digital-shard-orb.js"), "\n",
    include_str!("../../ui/orbs/06-wave-pixel-core.js"), "\n",
    include_str!("../../ui/orbs/07-orbit-pixel-system.js"), "\n",
    include_str!("../../ui/orbs/08-mesh-pixel-sphere.js"), "\n",
    include_str!("../../ui/orbs/09-ai-crystal.js"), "\n",
    include_str!("../../ui/orbs/10-hybrid-core.js"), "\n",
);
const INITIAL_SIZE: (f64, f64) = (210.0, 196.0);
const TICK_MS: u64 = 33;

/// Inlines the stylesheet, orb modules and app script into the page template.
fn build_page() -> String {
    PAGE_TEMPLATE
        .replace("/*__LOOM_STYLES__*/", STYLES)
        .replace("/*__LOOM_ORBS__*/", ORBS_JS)
        .replace("/*__LOOM_APP__*/", APP_JS)
}

struct AppCtx {
    state: UiState,
    gateway: Option<GatewayHandle>,
    app: gtk::Application,
    window: gtk::Window,
    webview: webkit6::WebView,
    started_at: Instant,
    last_sent: String,
    ready: bool,
    running: bool,
    size: (f64, f64),
    float_margin: (f64, f64),
    monitor: (f64, f64),
    dragging: bool,
}

fn now_ms(started_at: Instant) -> u64 {
    started_at.elapsed().as_millis() as u64
}

fn logical_monitor(display: &gdk::Display) -> Option<(gdk::Monitor, (f64, f64))> {
    let monitors = display.monitors();
    let monitor = monitors.item(0)?.downcast::<gdk::Monitor>().ok()?;
    // GDK4 monitor geometry is already in application (logical) pixels; the
    // integer scale factor is a buffer scale and must not be divided out again.
    let geom = monitor.geometry();
    let logical = (geom.width() as f64, geom.height() as f64);
    Some((monitor, logical))
}

impl AppCtx {
    fn apply_placement(&self) {
        let p = placement_for(self.state.mode, self.size, self.monitor, self.float_margin);
        self.window.set_anchor(Edge::Top, p.anchor_top);
        self.window.set_anchor(Edge::Bottom, p.anchor_bottom);
        self.window.set_anchor(Edge::Left, p.anchor_left);
        self.window.set_anchor(Edge::Right, p.anchor_right);
        self.window.set_margin(Edge::Top, p.margin_top);
        self.window.set_margin(Edge::Right, p.margin_right);
        self.window.set_margin(Edge::Bottom, p.margin_bottom);
        self.window.set_margin(Edge::Left, p.margin_left);
    }

    fn set_size(&mut self, w: f64, h: f64) {
        let chrome = if self.state.mode == Mode::Rail { 24.0 } else { 44.0 };
        let max_w = (self.monitor.0 - 16.0).clamp(120.0, 2000.0);
        let max_h = (self.monitor.1 - chrome).clamp(120.0, 1600.0);
        let w = w.clamp(1.0, max_w).round();
        let h = h.clamp(1.0, max_h).round();
        if (w - self.size.0).abs() < 0.5 && (h - self.size.1).abs() < 0.5 {
            return;
        }
        self.size = (w, h);
        let (wi, hi) = (w as i32, h as i32);
        self.webview.set_size_request(wi, hi);
        self.window.set_default_size(wi, hi);
        self.apply_placement();
    }

    fn drag_by(&mut self, dx: f64, dy: f64) {
        if self.state.mode != Mode::Float {
            return;
        }
        self.float_margin.0 -= dx;
        self.float_margin.1 -= dy;
        let max_right = (self.monitor.0 - self.size.0).max(0.0);
        let max_bottom = (self.monitor.1 - self.size.1).max(0.0);
        self.float_margin.0 = self.float_margin.0.clamp(0.0, max_right);
        self.float_margin.1 = self.float_margin.1.clamp(0.0, max_bottom);
        self.apply_placement();
    }

    fn commands(&mut self, cmds: Vec<Command>) {
        for cmd in cmds {
            match cmd {
                Command::Quit => {
                    self.running = false;
                    self.app.quit();
                }
                Command::RetryGateway => {
                    if let Some(gateway) = &self.gateway {
                        gateway.retry();
                    }
                }
                Command::FetchPermissions { action_id } => {
                    self.send_action(action_id, ActionRequest::FetchPermissions);
                }
                Command::Submit {
                    action_id,
                    submission_id,
                    session_id,
                    text,
                } => self.send_action(
                    action_id,
                    ActionRequest::Submit {
                        submission_id,
                        session_id,
                        text,
                    },
                ),
                Command::Interrupt {
                    action_id,
                    submission_id,
                    session_id,
                } => self.send_action(
                    action_id,
                    ActionRequest::Interrupt {
                        submission_id,
                        session_id,
                    },
                ),
                Command::ResolveApproval {
                    action_id,
                    submission_id,
                    session_id,
                    request_id,
                    allow_once,
                } => self.send_action(
                    action_id,
                    ActionRequest::ResolveApproval {
                        submission_id,
                        session_id,
                        request_id,
                        allow_once,
                    },
                ),
                Command::AnswerAsk {
                    action_id,
                    submission_id,
                    session_id,
                    request_id,
                    answer,
                } => self.send_action(
                    action_id,
                    ActionRequest::AnswerAsk {
                        submission_id,
                        session_id,
                        request_id,
                        answer,
                    },
                ),
                Command::SetPermission {
                    action_id,
                    permission,
                } => self.send_action(action_id, ActionRequest::SetPermission { permission }),
            }
        }
    }

    fn send_action(&self, action_id: u64, request: ActionRequest) {
        if let Some(gateway) = &self.gateway {
            gateway.execute(action_id, request);
        }
    }

    fn flush(&mut self) {
        if !self.ready {
            return;
        }
        let mut snapshot = bridge::snapshot(&self.state);
        snapshot["viewport"] = serde_json::json!({
            "w": self.monitor.0,
            "h": self.monitor.1,
        });
        let json = snapshot.to_string();
        if json == self.last_sent {
            return;
        }
        let script = format!("window.Loom&&window.Loom.update({json});");
        self.webview
            .evaluate_javascript(&script, None, None, None::<&gtk::gio::Cancellable>, |_| {});
        self.last_sent = json;
    }

    fn pump(&mut self, now: u64, tick: bool) {
        let updates = self
            .gateway
            .as_ref()
            .map(GatewayHandle::drain)
            .unwrap_or_default();
        for update in updates {
            let cmds = reducer::reduce(&mut self.state, Input::Gateway(update), now);
            self.commands(cmds);
        }
        if tick {
            let cmds = reducer::reduce(&mut self.state, Input::Tick, now);
            self.commands(cmds);
        }
        self.flush();
    }
}

fn handle_page_message(slot: &Rc<RefCell<Option<AppCtx>>>, raw: &str) {
    let action = match bridge::parse_message(raw) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("vikram-companion-ui: bridge: {err}");
            return;
        }
    };
    let mut borrow = slot.borrow_mut();
    let Some(ctx) = borrow.as_mut() else {
        return;
    };
    match action {
        BridgeAction::Ready => {
            ctx.ready = true;
            ctx.last_sent.clear();
            let now = now_ms(ctx.started_at);
            ctx.pump(now, false);
        }
        BridgeAction::Size { w, h } => ctx.set_size(w, h),
        BridgeAction::DragStart => {
            ctx.dragging = true;
        }
        BridgeAction::DragMove { dx, dy } => {
            if ctx.dragging {
                ctx.drag_by(dx, dy);
            }
        }
        BridgeAction::DragEnd => {
            ctx.dragging = false;
        }
        other => {
            let now = now_ms(ctx.started_at);
            let cmds = bridge::apply_action(&mut ctx.state, other, now);
            ctx.commands(cmds);
            ctx.apply_placement();
            ctx.flush();
        }
    }
}

pub fn run(config: &RunConfig) -> Result<(), HostError> {
    if let Err(err) = gtk::init() {
        return Err(HostError::new(1, format!("GTK init failed: {err}")));
    }
    if !gtk4_layer_shell::is_supported() {
        return Err(HostError::new(2, LAYER_SHELL_MISSING_MESSAGE));
    }

    let app = gtk::Application::builder()
        .application_id("ai.vikram.companion-ui")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let config_for_activate = config.clone();
    let slot: Rc<RefCell<Option<AppCtx>>> = Rc::new(RefCell::new(None));
    let failure: Rc<RefCell<Option<HostError>>> = Rc::new(RefCell::new(None));

    {
        let slot = Rc::clone(&slot);
        let failure = Rc::clone(&failure);
        app.connect_activate(move |app| {
            if let Err(err) = activate(app, &config_for_activate, &slot) {
                *failure.borrow_mut() = Some(err);
                app.quit();
            }
        });
    }

    // Never hand our own CLI flags to GApplication's option parser.
    let _ = app.run_with_args(&["vikram-companion-ui"]);
    if let Some(err) = failure.borrow_mut().take() {
        return Err(err);
    }
    Ok(())
}

fn activate(
    app: &gtk::Application,
    config: &RunConfig,
    slot: &Rc<RefCell<Option<AppCtx>>>,
) -> Result<(), HostError> {
    let started_at = Instant::now();
    let display = gdk::Display::default()
        .ok_or_else(|| HostError::new(1, "no display available".to_owned()))?;
    let (monitor, monitor_size) = logical_monitor(&display)
        .ok_or_else(|| HostError::new(1, "no monitor available".to_owned()))?;

    // Transparent window + webview background.
    let provider = gtk::CssProvider::new();
    provider.load_from_string(
        "window.loom-window, window.loom-window webkitwebview, window.loom-window > * { background-color: transparent; background-image: none; box-shadow: none; }",
    );
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let window = gtk::Window::new();
    window.add_css_class("loom-window");
    window.set_decorated(false);
    window.set_resizable(false);
    window.init_layer_shell();
    window.set_namespace(Some("vikram-companion-ui"));
    window.set_layer(Layer::Overlay);
    window.set_exclusive_zone(-1);
    window.set_keyboard_mode(KeyboardMode::OnDemand);
    window.set_monitor(Some(&monitor));

    let ucm = webkit6::UserContentManager::new();
    if !ucm.register_script_message_handler("loom", None) {
        return Err(HostError::new(
            1,
            "WebKit script message handler registration failed",
        ));
    }
    {
        let slot = Rc::clone(slot);
        ucm.connect_script_message_received(Some("loom"), move |_, value| {
            if !value.is_string() {
                return;
            }
            let raw = value.to_str();
            handle_page_message(&slot, raw.as_str());
        });
    }

    let webview = webkit6::WebView::builder()
        .user_content_manager(&ucm)
        .build();
    webview.set_background_color(&gdk::RGBA::new(0.0, 0.0, 0.0, 0.0));
    webview.set_vexpand(true);
    webview.set_hexpand(true);
    webview.set_size_request(INITIAL_SIZE.0 as i32, INITIAL_SIZE.1 as i32);

    window.set_child(Some(&webview));
    window.set_default_size(INITIAL_SIZE.0 as i32, INITIAL_SIZE.1 as i32);
    app.add_window(&window);

    let mut state = UiState::new(
        config.mode,
        config.form,
        config.look,
        config.gateway.is_some(),
    );
    state.avatar = config.avatar;
    let gateway = config
        .gateway
        .as_ref()
        .map(|g| GatewayHandle::spawn(&g.url, g.token.clone()));

    let ctx = AppCtx {
        state,
        gateway,
        app: app.clone(),
        window: window.clone(),
        webview: webview.clone(),
        started_at,
        last_sent: String::new(),
        ready: false,
        running: true,
        size: INITIAL_SIZE,
        float_margin: (20.0, 20.0),
        monitor: monitor_size,
        dragging: false,
    };
    {
        let mut guard = slot.borrow_mut();
        *guard = Some(ctx);
        if let Some(ctx) = guard.as_mut() {
            ctx.apply_placement();
        }
    }

    // Frame/update tick: drain gateway updates, advance ticks, push snapshots.
    {
        let slot = Rc::clone(slot);
        glib::timeout_add_local(Duration::from_millis(TICK_MS), move || {
            let mut borrow = slot.borrow_mut();
            let Some(ctx) = borrow.as_mut() else {
                return ControlFlow::Break;
            };
            if !ctx.running {
                return ControlFlow::Break;
            }
            let now = now_ms(ctx.started_at);
            ctx.pump(now, true);
            ControlFlow::Continue
        });
    }

    // Exit-after-secs smoke timer.
    if let Some(secs) = config.exit_after_secs {
        let slot = Rc::clone(slot);
        glib::timeout_add_local_once(Duration::from_secs(secs), move || {
            let mut borrow = slot.borrow_mut();
            if let Some(ctx) = borrow.as_mut() {
                ctx.running = false;
                ctx.app.quit();
            }
        });
    }

    window.present();
    let page = build_page();
    webview.load_html(&page, Some("vikram://loom/"));
    Ok(())
}
