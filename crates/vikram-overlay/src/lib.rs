//! `vikram-overlay`: GTK + WebKit2GTK transparent desktop overlay host.

use std::process::ExitCode;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub mode: String,
    pub form: String,
    pub look: String,
    pub gateway_v2: Option<String>,
    pub token: Option<String>,
    pub exit_after: Option<Duration>,
}

pub fn run_cli<I: Iterator<Item = String>>(args: I) -> ExitCode {
    let mut mode = "cursor".to_owned();
    let mut form = "companion".to_owned();
    let mut look = String::new();
    let mut gateway_v2: Option<String> = std::env::var("VIKRAM_GATEWAY_URL").ok();
    let mut exit_after: Option<Duration> = None;

    let argv: Vec<String> = args.collect();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "vikram-overlay [--mode cursor|docked|notch|both] [--form companion|sphere|blob|cursor] [--look NAME] [--gateway-v2 URL] [--exit-after-secs N]\n  --look NAME   classic (default), jarvis, glayos, ultren, anime, sarah, adrian, rita"
                );
                return ExitCode::SUCCESS;
            }
            "--mode" => {
                i += 1;
                if let Some(v) = argv.get(i) {
                    mode = normalize_mode(v);
                }
            }
            "--form" => {
                i += 1;
                if let Some(v) = argv.get(i) {
                    form = normalize_form(v);
                }
            }
            "--look" => {
                i += 1;
                if let Some(v) = argv.get(i) {
                    look = v.clone();
                }
            }
            "--gateway-v2" => {
                if let Some(next) = argv.get(i + 1).filter(|s| !s.starts_with('-')) {
                    i += 1;
                    gateway_v2 = Some(next.clone());
                } else {
                    gateway_v2 = Some("http://127.0.0.1:4096/v2/events".to_owned());
                }
            }
            "--exit-after-secs" => {
                i += 1;
                if let Some(secs) = argv.get(i).and_then(|s| s.parse::<f64>().ok())
                    && secs.is_finite()
                    && secs >= 0.0
                {
                    exit_after = Duration::try_from_secs_f64(secs).ok();
                }
            }
            _ => {}
        }
        i += 1;
    }

    let token = std::env::var("VIKRAM_GATEWAY_TOKEN")
        .ok()
        .or_else(|| std::env::var("VIKRAM_LINK_TOKEN").ok());

    let spec = LaunchSpec {
        mode,
        form,
        look,
        gateway_v2,
        token,
        exit_after,
    };

    #[cfg(target_os = "linux")]
    {
        match linux::run(spec) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("vikram-overlay: {err}");
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = spec;
        eprintln!("vikram-overlay requires Linux");
        ExitCode::FAILURE
    }
}

fn normalize_mode(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "docked" => "docked".to_owned(),
        "notch" => "notch".to_owned(),
        "both" | "notch+orb" | "notch orb" | "notch-only" => "both".to_owned(),
        _ => "cursor".to_owned(),
    }
}

fn normalize_form(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "companion" | "avatar" => "companion".to_owned(),
        "sphere" => "sphere".to_owned(),
        "gyro" => "gyro".to_owned(),
        "blob" => "blob".to_owned(),
        "cursor" => "cursor".to_owned(),
        _ => "companion".to_owned(),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::LaunchSpec;
    use gtk::gdk;
    use gtk::glib;
    use gtk::glib::translate::ToGlibPtr;
    use gtk::prelude::*;

    unsafe extern "C" {
        fn vikram_layer_shell_supported() -> std::os::raw::c_int;
        fn vikram_layer_shell_attach(window: *mut gtk::ffi::GtkWindow) -> *mut std::ffi::c_void;
        fn vikram_layer_shell_attach_panel(
            window: *mut gtk::ffi::GtkWindow,
            namespace: *const std::os::raw::c_char,
            width: std::os::raw::c_int,
            height: std::os::raw::c_int,
            x: std::os::raw::c_int,
            y: std::os::raw::c_int,
        ) -> *mut std::ffi::c_void;
        fn vikram_layer_shell_detach(handle: *mut std::ffi::c_void);
        fn vikram_layer_shell_set_keyboard(
            handle: *mut std::ffi::c_void,
            enabled: std::os::raw::c_int,
        );
    }
    use javascriptcore::ValueExt;
    use serde::{Deserialize, Serialize};
    use std::cell::RefCell;
    use std::io::{Read, Write};
    use std::rc::Rc;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use webkit2gtk::{
        SettingsExt, URISchemeRequestExt, UserContentInjectedFrames, UserContentManager,
        UserContentManagerExt, UserScript, UserScriptInjectionTime, WebContext, WebContextExt,
        WebView, WebViewExt,
    };

    static INK_WAIT: AtomicBool = AtomicBool::new(false);

    #[derive(Debug, Serialize)]
    struct BootConfig<'a> {
        mode: &'a str,
        form: &'a str,
        look: &'a str,
        gateway_v2: Option<&'a str>,
        token: Option<&'a str>,
        session_id: &'a str,
        trace: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum BridgeMessage {
        SetHitRects { rects: Vec<HitRect> },
        SetKeyboard { enabled: bool },
        CaptureRegion { x: i32, y: i32, w: i32, h: i32 },
        OpenLink { url: String },
        OpenSettings { settings: serde_json::Value },
        EscWatch { on: bool },
        InkWait { on: bool },
        PanelHide,
        PanelScale { dpr: f64 },
        Close,
    }

    #[derive(Debug, Clone, Deserialize)]
    struct HitRect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    }

    #[derive(Debug, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum PanelMessage {
        ApplySetting {
            key: String,
            value: serde_json::Value,
        },
        OpenLink {
            url: String,
        },
        #[serde(alias = "close")]
        PanelClose,
    }

    pub fn run(spec: LaunchSpec) -> Result<(), String> {
        let is_wayland = std::env::var("XDG_SESSION_TYPE")
            .map(|s| s.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
            || std::env::var("WAYLAND_DISPLAY")
                .map(|s| !s.is_empty())
                .unwrap_or(false);
        if is_wayland {
            // Try native Wayland first so our built-in wlr-layer-shell shim
            // can create a true Layer::Overlay surface (which Hyprland & Sway
            // honour for click-through input_shape_combine_region).
            // SAFETY: called at startup before GTK or worker threads are initialized.
            unsafe {
                std::env::set_var("GDK_BACKEND", "wayland");
            }
        }

        gtk::init().map_err(|e| format!("failed to initialize GTK: {e}"))?;

        let use_layer_shell = is_wayland && unsafe { vikram_layer_shell_supported() } != 0;
        if is_wayland && !use_layer_shell && std::env::var("DISPLAY").is_ok_and(|d| !d.is_empty()) {
            // Fallback for compositors without wlr-layer-shell (e.g. GNOME):
            // re-exec or rely on current backend.
            eprintln!(
                "vikram-overlay: wlr-layer-shell not supported by compositor, using standard window"
            );
        }

        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("vikram-overlay");
        window.set_app_paintable(true);
        window.set_decorated(false);

        let layer_shell_handle: usize = if use_layer_shell {
            unsafe { vikram_layer_shell_attach(window.to_glib_none().0) as usize }
        } else {
            window.set_type_hint(gdk::WindowTypeHint::Dock);
            window.set_keep_above(true);
            window.set_skip_taskbar_hint(true);
            window.set_skip_pager_hint(true);
            window.set_accept_focus(false);
            window.stick();
            0
        };

        if let Some(screen) = gtk::prelude::WidgetExt::screen(&window) {
            if let Some(visual) = screen.rgba_visual() {
                window.set_visual(Some(&visual));
            }
            if layer_shell_handle == 0
                && let Some(display) = gdk::Display::default()
                && let Some(monitor) = display.primary_monitor().or_else(|| display.monitor(0))
            {
                let geom = monitor.geometry();
                window.move_(geom.x(), geom.y());
                window.set_default_size(geom.width(), geom.height());
                window.resize(geom.width(), geom.height());
            }
        }

        // Prevent window managers from maximizing or tiling the overlay over panels.
        window.connect_window_state_event(|win, ev| {
            if ev.new_window_state().contains(gdk::WindowState::MAXIMIZED) {
                win.unmaximize();
            }
            glib::Propagation::Proceed
        });

        let ucm = UserContentManager::new();
        ucm.register_script_message_handler("vikram");

        let boot_json = serde_json::to_string(&BootConfig {
            mode: &spec.mode,
            form: &spec.form,
            look: &spec.look,
            gateway_v2: spec.gateway_v2.as_deref(),
            token: spec.token.as_deref(),
            session_id: "companion",
            trace: std::env::var_os("VIKRAM_OVERLAY_TRACE").is_some(),
        })
        .map_err(|e| format!("failed to serialize boot config: {e}"))?;
        let boot_script_src = format!(
            "window.ROAMIE_LINUX = 'wayland'; window.ROAMIE_ONLY = ['sidekick']; window.ROAMIE_AUTOSOUND = true; window.ROAMIE_UNIT = 400; window.__VIKRAM_BOOT__ = {boot_json};"
        );
        let panel_boot_json = boot_json.clone();
        let boot_script = UserScript::new(
            &boot_script_src,
            UserContentInjectedFrames::TopFrame,
            UserScriptInjectionTime::Start,
            &[],
            &[],
        );
        ucm.add_script(&boot_script);

        let web_context = WebContext::default()
            .ok_or_else(|| "failed to obtain default WebContext".to_owned())?;
        register_vikram_scheme(&web_context);

        let webview = WebView::builder()
            .user_content_manager(&ucm)
            .web_context(&web_context)
            .build();
        webview.set_background_color(&gdk::RGBA::new(0.0, 0.0, 0.0, 0.0));
        let wv_click = webview.clone();
        webview.connect_button_press_event(move |_, ev| {
            if INK_WAIT.load(Ordering::Relaxed) {
                let (x, y) = ev.position();
                let js = format!("window.__roamieClick && window.__roamieClick({x:.1}, {y:.1});");
                wv_click.run_javascript(&js, gtk::gio::Cancellable::NONE, |_| {});
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        if let Some(settings) = WebViewExt::settings(&webview) {
            settings.set_enable_developer_extras(true);
            settings.set_allow_file_access_from_file_urls(true);
            settings.set_allow_universal_access_from_file_urls(true);
            settings.set_enable_webaudio(false);
        }

        let latest_rects: Arc<Mutex<Vec<HitRect>>> = Arc::new(Mutex::new(Vec::new()));
        let (area_tx, area_rx) = std::sync::mpsc::channel::<String>();
        let window_for_msg = window.clone();
        let webview_for_msg = webview.clone();
        let rects_for_msg = Arc::clone(&latest_rects);
        let settings_slot: Rc<RefCell<Option<gtk::Window>>> = Rc::new(RefCell::new(None));
        ucm.connect_script_message_received(Some("vikram"), move |_ucm, js_result| {
            let Some(js_val) = js_result.js_value() else {
                return;
            };
            let raw = js_val.to_str();
            if std::env::var_os("VIKRAM_OVERLAY_TRACE").is_some() {
                eprintln!("vikram-overlay bridge msg: {raw}");
            }
            let Ok(msg) = serde_json::from_str::<BridgeMessage>(&raw) else {
                if std::env::var_os("VIKRAM_OVERLAY_TRACE").is_some() {
                    eprintln!("vikram-overlay bridge parse failed: {raw}");
                }
                return;
            };
            match msg {
                BridgeMessage::SetHitRects { rects } => {
                    let apply = if INK_WAIT.load(Ordering::Relaxed) {
                        vec![HitRect {
                            x: 0.0,
                            y: 0.0,
                            w: 100_000.0,
                            h: 100_000.0,
                        }]
                    } else {
                        rects.clone()
                    };
                    apply_hit_rects(&window_for_msg, &webview_for_msg, &apply);
                    if let Ok(mut guard) = rects_for_msg.lock() {
                        *guard = rects;
                    }
                }
                BridgeMessage::SetKeyboard { enabled } => {
                    if layer_shell_handle != 0 {
                        unsafe {
                            vikram_layer_shell_set_keyboard(
                                layer_shell_handle as *mut std::ffi::c_void,
                                if enabled { 1 } else { 0 },
                            );
                        }
                    } else {
                        window_for_msg.set_accept_focus(enabled);
                        if enabled {
                            window_for_msg.present();
                            if let Some(gdk_win) = window_for_msg.window() {
                                gdk_win.focus(gdk::ffi::GDK_CURRENT_TIME as u32);
                            }
                        }
                    }
                }
                BridgeMessage::CaptureRegion { x, y, w, h } => {
                    static AREA_SEQ: AtomicU64 = AtomicU64::new(1);
                    let seq = AREA_SEQ.fetch_add(1, Ordering::Relaxed);
                    let tx = area_tx.clone();
                    std::thread::spawn(move || {
                        let rw = w.max(8);
                        let rh = h.max(8);
                        let rx = x.max(0);
                        let ry = y.max(0);
                        let geom = format!("{rx},{ry} {rw}x{rh}");
                        let x11_geom = format!("{rw}x{rh}+{rx}+{ry}");
                        let path = std::env::temp_dir()
                            .join(format!("vikram-area-{}-{seq}.png", std::process::id()))
                            .to_string_lossy()
                            .into_owned();
                        let ok = std::process::Command::new("grim")
                            .args(["-g", &geom, "-t", "png", &path])
                            .status()
                            .is_ok_and(|s| s.success())
                            || std::process::Command::new("maim")
                                .args(["-g", &x11_geom, &path])
                                .status()
                                .is_ok_and(|s| s.success())
                            || std::process::Command::new("import")
                                .args(["-window", "root", "-crop", &x11_geom, &path])
                                .status()
                                .is_ok_and(|s| s.success());
                        let js = if ok {
                            let path_json = serde_json::to_string(&path).unwrap_or_else(|_| "\"\"".to_owned());
                            format!(
                                "window.__vikramAreaCaptured && window.__vikramAreaCaptured({path_json}, {rx}, {ry}, {rw}, {rh});"
                            )
                        } else {
                            "window.__vikramAreaCaptured && window.__vikramAreaCaptured(null);".to_owned()
                        };
                        let _ = tx.send(js);
                    });
                }
                BridgeMessage::OpenLink { url } => {
                    if url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("mailto:")
                    {
                        let win = window_for_msg.clone();
                        glib::idle_add_local_once(move || {
                            let _ = gtk::show_uri_on_window(
                                Some(&win),
                                &url,
                                gdk::ffi::GDK_CURRENT_TIME as u32,
                            );
                        });
                    }
                }
                BridgeMessage::OpenSettings { settings } => {
                    open_settings_window(
                        &window_for_msg,
                        &webview_for_msg,
                        &settings,
                        &panel_boot_json,
                        Rc::clone(&settings_slot),
                    );
                }
                BridgeMessage::EscWatch { on } => {
                    let _ = on;
                }
                BridgeMessage::InkWait { on } => {
                    INK_WAIT.store(on, Ordering::Relaxed);
                    if on {
                        apply_hit_rects(
                            &window_for_msg,
                            &webview_for_msg,
                            &[HitRect {
                                x: 0.0,
                                y: 0.0,
                                w: 100_000.0,
                                h: 100_000.0,
                            }],
                        );
                    } else if let Ok(guard) = rects_for_msg.lock() {
                        apply_hit_rects(&window_for_msg, &webview_for_msg, &guard);
                    }
                }
                BridgeMessage::PanelHide => {}
                BridgeMessage::PanelScale { dpr } => {
                    let _ = dpr;
                }
                BridgeMessage::Close => {
                    gtk::main_quit();
                }
            }
        });

        window.connect_delete_event(|_, _| {
            gtk::main_quit();
            glib::Propagation::Proceed
        });

        window.add(&webview);
        window.realize();
        if layer_shell_handle == 0
            && !is_wayland
            && let Some(gdk_win) = window.window()
        {
            gdk_win.set_override_redirect(true);
        }
        let screen_geom = gdk::Display::default()
            .and_then(|display| display.primary_monitor().or_else(|| display.monitor(0)))
            .map(|monitor| monitor.geometry());
        window.show_all();
        if layer_shell_handle == 0
            && let Some(geom) = screen_geom.as_ref()
        {
            window.move_(geom.x(), geom.y());
            window.resize(geom.width(), geom.height());
        }
        let monitor_origin: Arc<Mutex<(i32, i32)>> = Arc::new(Mutex::new(
            screen_geom.map(|g| (g.x(), g.y())).unwrap_or((0, 0)),
        ));
        let safe_js = match screen_geom {
            Some(g) => format!(
                "window.__roamieSafe && window.__roamieSafe({{top:0,left:0,bottom:0,right:0,ox:{},oy:{},notch:null}});",
                g.x(),
                g.y()
            ),
            None => "window.__roamieSafe && window.__roamieSafe({top:0,left:0,bottom:0,right:0,ox:0,oy:0,notch:null});".to_owned(),
        };

        // Start click-through by default until UI reports active hit rects.
        apply_hit_rects(&window, &webview, &[]);
        let wv_for_map = webview.clone();
        let rects_for_map = Arc::clone(&latest_rects);
        window.connect_map_event(move |win, _| {
            if let Ok(guard) = rects_for_map.lock() {
                apply_hit_rects(win, &wv_for_map, &guard);
            }
            glib::Propagation::Proceed
        });

        let wv_for_load = webview.clone();
        let safe_for_load = safe_js.clone();
        webview.connect_load_changed(move |_, event| {
            if event == webkit2gtk::LoadEvent::Finished {
                wv_for_load.run_javascript(&safe_for_load, gtk::gio::Cancellable::NONE, |_| {});
                if std::env::var_os("VIKRAM_OVERLAY_OPEN_PANEL").is_some() {
                    let js = "setTimeout(() => window.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true })), 800);";
                    wv_for_load.run_javascript(js, gtk::gio::Cancellable::NONE, |_| {});
                }
            }
        });

        if let Some(ui_uri) = resolve_ui_uri() {
            webview.load_uri(&ui_uri);
        } else {
            webview.load_uri("vikram://app/index.html");
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let latest_cursor: Arc<Mutex<Option<(i32, i32, f64)>>> = Arc::new(Mutex::new(None));
        let cursor_thread =
            spawn_hyprland_cursor_poller(Arc::clone(&latest_cursor), Arc::clone(&stop_flag));

        let wv_cursor = webview.clone();
        let origin_for_cursor = Arc::clone(&monitor_origin);
        glib::timeout_add_local(Duration::from_millis(12), move || {
            let sample = latest_cursor.lock().ok().and_then(|mut guard| guard.take());
            if let Some((gx, gy, t_ms)) = sample {
                let (ox, oy) = origin_for_cursor.lock().map(|g| *g).unwrap_or((0, 0));
                let x = gx - ox;
                let y = gy - oy;
                let js = format!(
                    "window.__vikramPtr && window.__vikramPtr({gx}, {gy}, {t_ms:.2}); window.__roamiePtr && window.__roamiePtr({x}, {y}, {t_ms:.2});"
                );
                wv_cursor.run_javascript(&js, gtk::gio::Cancellable::NONE, |_| {});
            }
            while let Ok(js) = area_rx.try_recv() {
                wv_cursor.run_javascript(&js, gtk::gio::Cancellable::NONE, |_| {});
            }
            glib::ControlFlow::Continue
        });

        if let Some(duration) = spec.exit_after {
            glib::timeout_add_local_once(duration, || {
                gtk::main_quit();
            });
        }

        gtk::main();

        stop_flag.store(true, Ordering::Relaxed);
        let _ = cursor_thread.join();
        Ok(())
    }

    fn apply_hit_rects(window: &gtk::Window, webview: &WebView, rects: &[HitRect]) {
        let region = gtk::cairo::Region::create();
        for rect in rects {
            if !rect.x.is_finite()
                || !rect.y.is_finite()
                || !rect.w.is_finite()
                || !rect.h.is_finite()
            {
                continue;
            }
            let w = rect.w.ceil() as i32;
            let h = rect.h.ceil() as i32;
            if w <= 0 || h <= 0 {
                continue;
            }
            let cairo_rect =
                gtk::cairo::RectangleInt::new(rect.x.floor() as i32, rect.y.floor() as i32, w, h);
            let _ = region.union_rectangle(&cairo_rect);
        }
        window.input_shape_combine_region(Some(&region));
        webview.input_shape_combine_region(Some(&region));
        if let Some(gdk_win) = window.window() {
            gdk_win.input_shape_combine_region(&region, 0, 0);
            gdk_win.set_child_input_shapes();
        }
        if let Some(wv_win) = webview.window() {
            wv_win.input_shape_combine_region(&region, 0, 0);
        }
        window.queue_draw();
        webview.queue_draw();
    }

    fn open_settings_window(
        _parent: &gtk::Window,
        overlay: &WebView,
        _initial: &serde_json::Value,
        panel_boot_json: &str,
        slot: Rc<RefCell<Option<gtk::Window>>>,
    ) {
        if let Some(existing) = slot.borrow().as_ref() {
            existing.present();
            return;
        }
        let Some(uri) = resolve_panel_uri() else {
            eprintln!("vikram-overlay: panel UI not found");
            return;
        };
        let win = gtk::Window::new(gtk::WindowType::Toplevel);
        win.set_title("Vikram Companion");
        win.set_decorated(false);
        win.set_app_paintable(true);
        let (panel_w, panel_h, panel_x, panel_y) = panel_geometry();
        win.set_default_size(panel_w, panel_h);
        let panel_handle = unsafe {
            vikram_layer_shell_attach_panel(
                win.to_glib_none().0,
                c"vikram-panel".as_ptr(),
                panel_w,
                panel_h,
                panel_x,
                panel_y,
            )
        };
        let panel_layer = Rc::new(RefCell::new(panel_handle as usize));
        if panel_handle.is_null() {
            win.set_type_hint(gdk::WindowTypeHint::Dialog);
            win.set_keep_above(true);
            win.set_skip_taskbar_hint(true);
            win.set_skip_pager_hint(true);
        } else {
            let layer_for_delete = Rc::clone(&panel_layer);
            win.connect_delete_event(move |_, _| {
                detach_panel_layer(&layer_for_delete);
                glib::Propagation::Proceed
            });
        }

        let ucm = UserContentManager::new();
        ucm.register_script_message_handler("vikram");
        let boot_src = format!(
            "window.__VIKRAM_PANEL__ = true; window.__VIKRAM_BOOT__ = {panel_boot_json};"
        );
        let boot_script = UserScript::new(
            &boot_src,
            UserContentInjectedFrames::TopFrame,
            UserScriptInjectionTime::Start,
            &[],
            &[],
        );
        ucm.add_script(&boot_script);

        let wv = WebView::builder().user_content_manager(&ucm).build();
        wv.set_background_color(&gdk::RGBA::new(0.02, 0.06, 0.06, 1.0));
        if let Some(settings) = WebViewExt::settings(&wv) {
            settings.set_enable_developer_extras(true);
            settings.set_allow_file_access_from_file_urls(true);
            settings.set_allow_universal_access_from_file_urls(true);
            settings.set_enable_webaudio(false);
        }

        let overlay_for_msg = overlay.clone();
        let win_for_msg = win.clone();
        let panel_layer_for_msg = Rc::clone(&panel_layer);
        let trace = std::env::var_os("VIKRAM_OVERLAY_TRACE").is_some();
        ucm.connect_script_message_received(Some("vikram"), move |_ucm, js_result| {
            let Some(js_val) = js_result.js_value() else {
                return;
            };
            let raw = js_val.to_str();
            if trace {
                eprintln!("vikram-panel bridge msg: {raw}");
            }
            let Ok(msg) = serde_json::from_str::<PanelMessage>(&raw) else {
                if trace {
                    eprintln!("vikram-panel bridge parse failed: {raw}");
                }
                return;
            };
            match msg {
                PanelMessage::ApplySetting { key, value } => {
                    let key_json = serde_json::to_string(&key).unwrap_or_else(|_| "\"\"".to_owned());
                    let value_json =
                        serde_json::to_string(&value).unwrap_or_else(|_| "null".to_owned());
                    let js = format!(
                        "window.VikramBridge && window.VikramBridge.applySetting({key_json}, {value_json});"
                    );
                    overlay_for_msg.run_javascript(&js, gtk::gio::Cancellable::NONE, |_| {});
                }
                PanelMessage::OpenLink { url } => {
                    if url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("mailto:")
                    {
                        let w = win_for_msg.clone();
                        glib::idle_add_local_once(move || {
                            let _ = gtk::show_uri_on_window(
                                Some(&w),
                                &url,
                                gdk::ffi::GDK_CURRENT_TIME as u32,
                            );
                        });
                    }
                }
                PanelMessage::PanelClose => {
                    detach_panel_layer(&panel_layer_for_msg);
                    win_for_msg.close();
                }
            }
        });

        wv.load_uri(&uri);
        win.add(&wv);
        let slot_destroy = Rc::clone(&slot);
        win.connect_destroy(move |_| {
            *slot_destroy.borrow_mut() = None;
        });
        *slot.borrow_mut() = Some(win.clone());
        win.show_all();
        if let Some(ms) = std::env::var("VIKRAM_OVERLAY_CLOSE_PANEL_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            let slot_timer = Rc::clone(&slot);
            glib::timeout_add_local_once(Duration::from_millis(ms), move || {
                if let Some(active) = slot_timer.borrow().as_ref() {
                    active.close();
                }
            });
        }
    }

    fn detach_panel_layer(slot: &Rc<RefCell<usize>>) {
        let mut handle = slot.borrow_mut();
        if *handle != 0 {
            unsafe {
                vikram_layer_shell_detach(*handle as *mut std::ffi::c_void);
            }
            *handle = 0;
        }
    }

    fn panel_geometry() -> (i32, i32, i32, i32) {
        const PREFERRED_W: i32 = 520;
        const PREFERRED_H: i32 = 460;
        if let Some(display) = gdk::Display::default()
            && let Some(monitor) = display.primary_monitor().or_else(|| display.monitor(0))
        {
            let geom = monitor.geometry();
            let w = PREFERRED_W.min((geom.width() - 80).max(360));
            let h = PREFERRED_H.min((geom.height() - 80).max(300));
            let x = ((geom.width() - w) / 2).max(0);
            let y = ((geom.height() - h) / 2).max(0);
            return (w, h, x, y);
        }
        (PREFERRED_W, PREFERRED_H, 0, 0)
    }

    fn resolve_panel_uri() -> Option<String> {
        let ui_dir = find_ui_dir()?;
        let abs = std::fs::canonicalize(ui_dir.join("panel").join("index.html")).ok()?;
        glib::filename_to_uri(&abs, None).ok().map(|s| s.to_string())
    }

    fn register_vikram_scheme(context: &WebContext) {
        context.register_uri_scheme("vikram", |request| {
            let uri = request.uri().unwrap_or_default();
            let rel = uri
                .strip_prefix("vikram://app/")
                .or_else(|| uri.strip_prefix("vikram://"))
                .unwrap_or("index.html");
            let rel_clean = rel.split(['?', '#']).next().unwrap_or("index.html");
            let rel_clean = if rel_clean.is_empty() {
                "index.html"
            } else {
                rel_clean
            };

            if let Some(ui_dir) = find_ui_dir() {
                let candidate = ui_dir.join(rel_clean);
                if candidate.is_file()
                    && let Ok(bytes) = std::fs::read(&candidate)
                {
                    let mime = mime_for_path(rel_clean);
                    let len = bytes.len() as i64;
                    let stream = gtk::gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(bytes));
                    request.finish(&stream, len, Some(mime));
                    return;
                }
            }

            let fallback = b"<!doctype html><html><body style='margin:0;background:transparent;'></body></html>".to_vec();
            let len = fallback.len() as i64;
            let stream = gtk::gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(fallback));
            request.finish(&stream, len, Some("text/html"));
        });
    }

    fn mime_for_path(path: &str) -> &'static str {
        if path.ends_with(".html") {
            "text/html"
        } else if path.ends_with(".js") || path.ends_with(".mjs") {
            "application/javascript"
        } else if path.ends_with(".css") {
            "text/css"
        } else if path.ends_with(".svg") {
            "image/svg+xml"
        } else if path.ends_with(".png") {
            "image/png"
        } else if path.ends_with(".woff2") {
            "font/woff2"
        } else if path.ends_with(".woff") {
            "font/woff"
        } else if path.ends_with(".ttf") {
            "font/ttf"
        } else if path.ends_with(".json") {
            "application/json"
        } else {
            "application/octet-stream"
        }
    }

    fn find_ui_dir() -> Option<PathBuf> {
        let cwd_ui = PathBuf::from("crates/vikram-overlay/ui");
        if cwd_ui.join("index.html").is_file() {
            return Some(cwd_ui);
        }
        let manifest_ui = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui");
        if manifest_ui.join("index.html").is_file() {
            return Some(manifest_ui);
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let exe_ui = dir.join("ui");
            if exe_ui.join("index.html").is_file() {
                return Some(exe_ui);
            }
        }
        None
    }

    fn resolve_ui_uri() -> Option<String> {
        let ui_dir = find_ui_dir()?;
        let abs = std::fs::canonicalize(ui_dir.join("index.html")).ok()?;
        glib::filename_to_uri(&abs, None)
            .ok()
            .map(|s| s.to_string())
    }

    fn spawn_hyprland_cursor_poller(
        latest_cursor: Arc<Mutex<Option<(i32, i32, f64)>>>,
        stop_flag: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") else {
                return;
            };
            let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") else {
                return;
            };
            let sock_path = PathBuf::from(runtime_dir)
                .join("hypr")
                .join(sig)
                .join(".socket.sock");
            let start = Instant::now();

            while !stop_flag.load(Ordering::Relaxed) {
                if let Some((x, y)) = query_hyprland_cursor(&sock_path) {
                    let t_ms = start.elapsed().as_secs_f64() * 1000.0;
                    if let Ok(mut guard) = latest_cursor.lock() {
                        *guard = Some((x, y, t_ms));
                    }
                }
                std::thread::sleep(Duration::from_millis(12));
            }
        })
    }

    fn query_hyprland_cursor(sock_path: &PathBuf) -> Option<(i32, i32)> {
        let mut stream = UnixStream::connect(sock_path).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(20)));
        stream.write_all(b"cursorpos").ok()?;
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).ok()?;
        let text = std::str::from_utf8(&buf[..n]).ok()?.trim();
        let (xs, ys) = text.split_once(',')?;
        let x = xs.trim().parse::<i32>().ok()?;
        let y = ys.trim().parse::<i32>().ok()?;
        Some((x, y))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn mime_types_cover_roamies_assets() {
            assert_eq!(mime_for_path("roamies/core.js"), "application/javascript");
            assert_eq!(mime_for_path("onboarding/fonts/doto.woff2"), "font/woff2");
            assert_eq!(mime_for_path("panel/panel.css"), "text/css");
            assert_eq!(mime_for_path("index.html"), "text/html");
            assert_eq!(mime_for_path("world_countries.json"), "application/json");
        }

        #[test]
        fn boot_config_serializes_trace_and_session() {
            let cfg = BootConfig {
                mode: "notch",
                form: "sphere",
                look: "jarvis",
                gateway_v2: Some("http://127.0.0.1:4096/v2/events"),
                token: Some("t"),
                session_id: "companion",
                trace: true,
            };
            let json = serde_json::to_value(&cfg).unwrap();
            assert_eq!(json["session_id"], "companion");
            assert_eq!(json["trace"], true);
            assert_eq!(json["look"], "jarvis");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_modes_normalize() {
        assert_eq!(normalize_mode("docked"), "docked");
        assert_eq!(normalize_mode("notch"), "notch");
        assert_eq!(normalize_mode("both"), "both");
        assert_eq!(normalize_mode("unknown"), "cursor");
    }

    #[test]
    fn companion_forms_normalize() {
        assert_eq!(normalize_form("sphere"), "sphere");
        assert_eq!(normalize_form("gyro"), "gyro");
        assert_eq!(normalize_form("blob"), "blob");
        assert_eq!(normalize_form("cursor"), "cursor");
        assert_eq!(normalize_form("avatar"), "companion");
    }
}
