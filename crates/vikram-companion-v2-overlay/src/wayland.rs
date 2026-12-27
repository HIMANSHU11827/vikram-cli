//! Pure-Rust `wlr-layer-shell` full-output transparent overlay for Companion v2.
//!
//! Uses `smithay-client-toolkit` 0.20 + `calloop` 0.14 with `#![forbid(unsafe_code)]`:
//! - Full-output `Layer::Overlay` surface anchored to all 4 edges (`exclusive_zone(-1)`).
//! - Dynamic per-rect `wl_region` input shape so only interactive zones capture clicks.
//! - On-demand keyboard interactivity when the Ask Bar is open.

use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopHandle};
use smithay_client_toolkit::reexports::client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use vikram_companion_v2::render_scene;
use vikram_companion_v2::theme::{BodyForm, HitAction, HitRect, Look, MenuCmd, PlacementMode};

use crate::sse::{
    GatewayMsg, SseClient, answer_ask_user, fetch_permissions, resolve_approval, set_permission,
    submit_interrupt, submit_prompt,
};
use crate::state::{CompanionState, GatewayStatus};

pub struct LaunchSpec {
    pub mode: PlacementMode,
    pub form: BodyForm,
    pub look: Look,
    pub gateway_v2: Option<String>,
    pub token: Option<String>,
    pub exit_after: Option<Duration>,
}

pub fn run(spec: LaunchSpec) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect failed: {e}"))?;
    let (globals, event_queue) =
        registry_queue_init(&conn).map_err(|e| format!("Wayland registry failed: {e}"))?;
    let qh = event_queue.handle();

    let compositor =
        CompositorState::bind(&globals, &qh).map_err(|e| format!("wl_compositor missing: {e}"))?;
    let layer_shell =
        LayerShell::bind(&globals, &qh).map_err(|e| format!("zwlr_layer_shell_v1 missing: {e}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm missing: {e}"))?;

    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(
        &qh,
        surface,
        Layer::Overlay,
        Some("vikram-companion-v2"),
        None,
    );
    layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.commit();

    let (sse_tx, sse_rx) = mpsc::channel();
    let _sse = spec
        .gateway_v2
        .clone()
        .map(|url| SseClient::spawn(url, spec.token.clone(), sse_tx.clone()));

    let (ptr_tx, ptr_rx) = mpsc::channel();
    spawn_hypr_pointer_poller(ptr_tx);

    let mut event_loop: EventLoop<App> =
        EventLoop::try_new().map_err(|e| format!("calloop init failed: {e}"))?;
    let loop_handle: LoopHandle<'static, App> = event_loop.handle();
    let wayland_source =
        smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource::new(
            conn,
            event_queue,
        );
    loop_handle
        .insert_source(wayland_source, |_, queue, app| queue.dispatch_pending(app))
        .map_err(|e| format!("insert wayland source failed: {e}"))?;

    loop_handle
        .insert_source(
            Timer::from_duration(Duration::from_millis(33)),
            |_, _, app| {
                app.on_tick();
                TimeoutAction::ToDuration(Duration::from_millis(33))
            },
        )
        .map_err(|e| format!("insert frame timer failed: {e}"))?;

    let pool =
        SlotPool::new(1920 * 1080 * 4, &shm).map_err(|e| format!("shm pool init failed: {e}"))?;

    let state = CompanionState {
        mode: spec.mode,
        form: spec.form,
        look: spec.look,
        connection_status: spec.gateway_v2.as_ref().map(|_| GatewayStatus::Connecting),
        ..CompanionState::default()
    };

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        shm,
        pool,
        layer,
        width: 1280,
        height: 720,
        configured: false,
        exit: false,
        started_at: Instant::now(),
        exit_after: spec.exit_after,
        gateway_url: spec.gateway_v2,
        gateway_token: spec.token,
        sse_tx,
        sse_rx,
        ptr_rx,
        state,
        hits: Vec::new(),
        last_pointer: [200.0, 200.0],
        last_ask_open: false,
        shift_held: false,
        pen_drawing: false,
        drag_orb: None,
        ask_drag: None,
        notch_drag: None,
        pressed_action: None,
        press_origin: [0.0, 0.0],
        dragging: false,
    };
    app.refresh_permissions();

    while !app.exit {
        event_loop
            .dispatch(Some(Duration::from_millis(33)), &mut app)
            .map_err(|e| format!("event loop error: {e}"))?;
    }
    Ok(())
}

struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    shm: Shm,
    pool: SlotPool,
    layer: LayerSurface,
    width: u32,
    height: u32,
    configured: bool,
    exit: bool,
    started_at: Instant,
    exit_after: Option<Duration>,
    gateway_url: Option<String>,
    gateway_token: Option<String>,
    sse_tx: mpsc::Sender<GatewayMsg>,
    sse_rx: Receiver<GatewayMsg>,
    ptr_rx: Receiver<[f32; 2]>,
    state: CompanionState,
    hits: Vec<HitRect>,
    last_pointer: [f32; 2],
    last_ask_open: bool,
    shift_held: bool,
    pen_drawing: bool,
    drag_orb: Option<([f32; 2], [f32; 2], bool)>,
    ask_drag: Option<([f32; 2], [f32; 2], bool)>,
    notch_drag: Option<([f32; 2], [f32; 2], bool)>,
    pressed_action: Option<HitAction>,
    press_origin: [f32; 2],
    dragging: bool,
}

impl App {
    fn on_tick(&mut self) {
        if let Some(limit) = self.exit_after
            && self.started_at.elapsed() >= limit
        {
            self.exit = true;
            return;
        }
        let now_ms = unix_ms();
        while let Ok(msg) = self.sse_rx.try_recv() {
            self.state.absorb(msg, now_ms);
        }
        while let Ok(pt) = self.ptr_rx.try_recv() {
            self.last_pointer = pt;
            self.state.cursor_pos = Some(pt);
        }
        let target = if let Some([px, py]) = self.state.pinned_orb {
            [px, py]
        } else {
            match (self.state.mode, self.state.cursor_pos) {
                (PlacementMode::Cursor, Some([cx, cy])) => [cx + 68.0, cy + 16.0],
                _ => [self.width as f32 - 76.0, self.height as f32 - 76.0],
            }
        };
        let cur = self.state.orb_pos.unwrap_or(target);
        if self.drag_orb.is_some() {
            // In unpinned Cursor mode the orb stays stationary while being dragged;
            // only a pinned orb follows the drag.
            if self.state.pinned_orb.is_some() {
                self.state.orb_pos = Some(target);
            } else {
                self.state.orb_pos = Some(cur);
            }
        } else {
            self.state.orb_pos = Some([
                cur[0] + (target[0] - cur[0]) * 0.24,
                cur[1] + (target[1] - cur[1]) * 0.24,
            ]);
        }
        let hover = self.hit_at(self.last_pointer[0], self.last_pointer[1]);
        self.state.set_hover(hover);
        self.state.tick(now_ms);
        if self.state.ask_bar_open != self.last_ask_open {
            self.last_ask_open = self.state.ask_bar_open;
            self.layer
                .set_keyboard_interactivity(if self.state.ask_bar_open {
                    KeyboardInteractivity::Exclusive
                } else {
                    KeyboardInteractivity::None
                });
            self.layer.commit();
        }
        if self.configured {
            self.draw(now_ms);
        }
    }

    fn draw(&mut self, now_ms: u64) {
        let w = self.width.max(64);
        let h = self.height.max(64);
        let t = self.started_at.elapsed().as_secs_f32();
        let scene = self.state.to_scene(w as f32, h as f32, t, now_ms);
        let frame = render_scene(&scene, w, h);
        // Keep the stored Notch position in sync with the clamped capsule rect so a drag or
        // window resize cannot leave the capsule off-screen.
        if self.notch_mode()
            && self.state.notch_pos.is_some()
            && let Some(rect) = frame
                .hits
                .iter()
                .rev()
                .find(|h| h.action == HitAction::Notch)
                .map(|h| h.rect)
        {
            self.state.notch_pos = Some([rect.x, rect.y]);
        }
        let hits_changed = frame.hits != self.hits;
        self.hits = frame.hits;

        if hits_changed && let Ok(region) = Region::new(&self.compositor) {
            for hit in &self.hits {
                let r = hit.rect.expand(4.0);
                region.add(
                    r.x.floor() as i32,
                    r.y.floor() as i32,
                    r.w.ceil().max(1.0) as i32,
                    r.h.ceil().max(1.0) as i32,
                );
            }
            self.layer
                .wl_surface()
                .set_input_region(Some(region.wl_region()));
        }

        let stride = (w * 4) as i32;
        let needed = (w * h * 4) as usize;
        if self.pool.len() < needed {
            let _ = self.pool.resize(needed);
        }
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
        else {
            return;
        };

        // tiny-skia outputs premultiplied RGBA; wl_shm Argb8888 on little-endian is BGRA.
        for (dst, src) in canvas.chunks_exact_mut(4).zip(frame.rgba.chunks_exact(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }

        let surf = self.layer.wl_surface();
        surf.damage_buffer(0, 0, w as i32, h as i32);
        let _ = buffer.attach_to(surf);
        surf.commit();
    }

    fn hit_at(&self, x: f32, y: f32) -> Option<HitAction> {
        self.hits
            .iter()
            .rev()
            .find(|h| h.rect.contains(x, y))
            .map(|h| h.action.clone())
    }

    fn redraw_now(&mut self) {
        if self.configured {
            self.draw(unix_ms());
        }
    }

    fn notch_mode(&self) -> bool {
        matches!(self.state.mode, PlacementMode::Notch | PlacementMode::Both)
    }

    fn press_pointer(&mut self, px: f32, py: f32) {
        let Some(action) = self.hit_at(px, py) else {
            if self.state.ask_bar_open {
                self.state.close_ask_bar();
                self.redraw_now();
            }
            self.state.menu_open = false;
            return;
        };
        self.pressed_action = Some(action.clone());
        self.press_origin = [px, py];
        self.dragging = false;
        self.drag_orb = None;
        self.ask_drag = None;
        self.notch_drag = None;
        self.state.press(action.clone());
        match &action {
            HitAction::AskBar => {
                self.ask_drag = Some(([px, py], self.state.ask_bar_pos, false));
            }
            HitAction::Orb => {
                let cur = self
                    .state
                    .orb_pos
                    .unwrap_or([self.width as f32 - 76.0, self.height as f32 - 76.0]);
                self.drag_orb = Some(([px, py], cur, false));
            }
            // Sidebar reuses `HitAction::Notch` for its panel, so only Notch/Both drag the capsule.
            HitAction::Notch if self.notch_mode() => {
                let start_pos = self
                    .hits
                    .iter()
                    .rev()
                    .find(|h| h.action == HitAction::Notch)
                    .map(|h| [h.rect.x, h.rect.y])
                    .unwrap_or([(self.width as f32 - 172.0) * 0.5, 10.0]);
                self.notch_drag = Some(([px, py], start_pos, false));
            }
            _ => {}
        }
        self.redraw_now();
    }

    fn release_pointer(&mut self, px: f32, py: f32) {
        let released = self.hit_at(px, py);
        let pressed = self.pressed_action.take();
        let moved = self.dragging;
        self.dragging = false;
        self.state.cancel_press();

        if let Some((_, _, true)) = self.ask_drag.take() {
            self.redraw_now();
            return;
        }
        if let Some((_, _, true)) = self.drag_orb.take() {
            self.redraw_now();
            return;
        }
        if let Some((_, _, true)) = self.notch_drag.take() {
            self.redraw_now();
            return;
        }
        self.ask_drag = None;
        self.drag_orb = None;
        self.notch_drag = None;

        let Some(action) = pressed else {
            self.redraw_now();
            return;
        };
        if !moved && released.as_ref() == Some(&action) {
            let now = unix_ms();
            self.state.activate(action.clone(), [px, py], now);
            self.perform_action(action, px, py);
        }
        self.redraw_now();
    }

    fn perform_action(&mut self, action: HitAction, x: f32, y: f32) {
        match action {
            HitAction::Orb | HitAction::Notch => {
                self.state.menu_open = false;
                self.state
                    .toggle_ask_bar([(x - 160.0).max(16.0), (y - 60.0).max(16.0)]);
            }
            HitAction::AskBar => {
                self.state.ask_bar_cursor = self.state.ask_bar_draft.chars().count();
            }
            HitAction::CloseAskBar => {
                self.state.close_ask_bar();
            }
            HitAction::DismissBubble => {
                self.state.dismiss_bubble();
            }
            HitAction::DismissNotch => {
                self.state.dismiss_notch_content();
            }
            HitAction::DismissSidebar => {
                self.state.dismiss_sidebar();
            }
            HitAction::CloseCard => {
                self.state.card_dismissed = true;
            }
            HitAction::CloseOverlayCard => {
                self.state.chart_card = None;
                self.state.map_card = None;
                self.state.live_viewport = None;
                self.state.model3d_parts.clear();
                self.state.model3d_title = None;
                self.state.ink_shapes.clear();
            }
            HitAction::Approve(req_id) => {
                self.send_approval(req_id, true);
            }
            HitAction::Deny(req_id) => {
                self.send_approval(req_id, false);
            }
            HitAction::AskQuestion => {
                if !self.state.ask_bar_open {
                    self.state.open_ask_bar(self.state.ask_bar_pos);
                }
                self.state.ask_bar_cursor = self.state.ask_bar_draft.chars().count();
            }
            HitAction::AskChoice(index) => {
                let Some(pending) = self.state.ask_user.clone() else {
                    return;
                };
                let Some(choice) = pending.choices.get(index).cloned() else {
                    return;
                };
                self.state.ask_bar_draft.clear();
                self.state.ask_bar_cursor = 0;
                self.send_answer(&pending.session_id, &pending.request_id, &choice);
                self.state.clear_pending_question();
                self.state.close_ask_bar();
            }
            HitAction::StopAgent(id) => {
                self.state.agents.retain(|a| a.id != id);
            }
            HitAction::OpenArtifact(path) => {
                let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
            }
            HitAction::MenuItem(cmd) => {
                self.state.menu_open = false;
                match cmd {
                    MenuCmd::Ask => {
                        self.state
                            .open_ask_bar([(x - 160.0).max(16.0), (y - 60.0).max(16.0)]);
                    }
                    MenuCmd::CycleMode => {
                        self.state.mode = self.state.mode.next();
                        self.state.pinned_orb = None;
                    }
                    MenuCmd::CyclePermission => {
                        if let Some(next) = self.state.next_permission_value() {
                            self.send_permission(next);
                        } else {
                            self.refresh_permissions();
                        }
                    }
                    MenuCmd::CycleForm => {
                        self.state.form = self.state.form.next();
                    }
                    MenuCmd::CycleLook => {
                        self.state.look = self.state.look.next();
                    }
                    MenuCmd::Clear => {
                        self.state.ink_shapes.clear();
                        self.state.guide_shapes.clear();
                        self.state.agent_cursor = None;
                        self.state.model3d_parts.clear();
                        self.state.model3d_title = None;
                        self.state.chart_card = None;
                        self.state.map_card = None;
                        self.state.live_viewport = None;
                        self.state.speech_text.clear();
                        self.state.card_dismissed = true;
                    }
                    MenuCmd::Quit => {
                        self.exit = true;
                    }
                }
            }
        }
    }

    fn refresh_permissions(&self) {
        let Some(url) = self.gateway_url.clone() else {
            return;
        };
        let token = self.gateway_token.clone();
        let tx = self.sse_tx.clone();
        std::thread::spawn(move || {
            let result = fetch_permissions(&url, token.as_deref());
            let _ = tx.send(GatewayMsg::Permissions(result));
        });
    }

    fn send_permission(&self, permission: String) {
        let Some(url) = self.gateway_url.clone() else {
            return;
        };
        let token = self.gateway_token.clone();
        let tx = self.sse_tx.clone();
        std::thread::spawn(move || {
            let result = set_permission(&url, token.as_deref(), &permission);
            let _ = tx.send(GatewayMsg::Permissions(result));
        });
    }

    fn send_approval(&mut self, req_id: String, allow: bool) {
        let Some(url) = self.gateway_url.clone() else {
            return;
        };
        let token = self.gateway_token.clone();
        let tx = self.sse_tx.clone();
        let session = self
            .state
            .approval_session
            .clone()
            .or_else(|| self.state.active_session.clone())
            .unwrap_or_else(|| "companion".to_owned());
        self.state.approval = None;
        std::thread::spawn(move || {
            if let Err(err) = resolve_approval(&url, token.as_deref(), &session, &req_id, allow) {
                let _ = tx.send(GatewayMsg::Disconnected(err));
            }
        });
    }

    fn send_answer(&mut self, session: &str, request_id: &str, answer: &str) {
        let Some(url) = self.gateway_url.clone() else {
            return;
        };
        let token = self.gateway_token.clone();
        let tx = self.sse_tx.clone();
        let session = session.to_owned();
        let request_id = request_id.to_owned();
        let answer = answer.to_owned();
        std::thread::spawn(move || {
            if let Err(err) =
                answer_ask_user(&url, token.as_deref(), &session, &request_id, &answer)
            {
                let _ = tx.send(GatewayMsg::Disconnected(err));
            }
        });
    }

    fn submit_ask_bar(&mut self) {
        let mut prompt = self.state.ask_bar_draft.trim().to_owned();
        self.state.ask_bar_draft.clear();
        self.state.ask_bar_cursor = 0;
        self.state.close_ask_bar();
        if prompt.is_empty() {
            return;
        }
        if let Some(pending) = self.state.ask_user.clone() {
            self.send_answer(&pending.session_id, &pending.request_id, &prompt);
            self.state.clear_pending_question();
            return;
        }
        if let Some((min_x, min_y, max_x, max_y)) = pen_bounds(&self.state.ink_shapes) {
            prompt = format!(
                "{prompt} (user marked screen region x={}, y={}, w={}, h={})",
                min_x.round() as i32,
                min_y.round() as i32,
                (max_x - min_x).max(1.0).round() as i32,
                (max_y - min_y).max(1.0).round() as i32,
            );
            self.state.ink_shapes.clear();
        }
        if let Some(url) = self.gateway_url.clone() {
            let token = self.gateway_token.clone();
            let tx = self.sse_tx.clone();
            let session = self
                .state
                .active_session
                .clone()
                .unwrap_or_else(|| "companion".to_owned());
            std::thread::spawn(move || {
                if let Err(err) = submit_prompt(&url, token.as_deref(), &session, &prompt) {
                    let _ = tx.send(GatewayMsg::Disconnected(err));
                }
            });
        }
    }

    fn handle_key_press(&mut self, event: KeyEvent) {
        if event.keysym == Keysym::Escape {
            if self.state.ask_bar_open {
                self.state.close_ask_bar();
            } else if self.state.menu_open {
                self.state.menu_open = false;
            } else if !self.state.card_dismissed && self.state.research_title.is_some() {
                self.state.card_dismissed = true;
            } else if let Some(url) = self.gateway_url.clone() {
                let token = self.gateway_token.clone();
                let tx = self.sse_tx.clone();
                let sess = self
                    .state
                    .active_session
                    .clone()
                    .unwrap_or_else(|| "companion".to_owned());
                std::thread::spawn(move || {
                    if let Err(err) = submit_interrupt(&url, token.as_deref(), &sess) {
                        let _ = tx.send(GatewayMsg::Disconnected(err));
                    }
                });
            }
            return;
        }
        if !self.state.ask_bar_open {
            return;
        }
        let len = self.state.ask_bar_draft.chars().count();
        let mut cursor = self.state.ask_bar_cursor.min(len);
        match event.keysym {
            Keysym::Return | Keysym::KP_Enter => {
                self.submit_ask_bar();
            }
            Keysym::BackSpace => {
                if cursor > 0 {
                    let start = char_to_byte(&self.state.ask_bar_draft, cursor - 1);
                    let end = char_to_byte(&self.state.ask_bar_draft, cursor);
                    self.state.ask_bar_draft.replace_range(start..end, "");
                    cursor -= 1;
                }
                self.state.ask_bar_cursor = cursor;
            }
            Keysym::Delete => {
                if cursor < len {
                    let start = char_to_byte(&self.state.ask_bar_draft, cursor);
                    let end = char_to_byte(&self.state.ask_bar_draft, cursor + 1);
                    self.state.ask_bar_draft.replace_range(start..end, "");
                }
                self.state.ask_bar_cursor = cursor;
            }
            Keysym::Left => {
                self.state.ask_bar_cursor = cursor.saturating_sub(1);
            }
            Keysym::Right => {
                self.state.ask_bar_cursor = (cursor + 1).min(len);
            }
            Keysym::Home => {
                self.state.ask_bar_cursor = 0;
            }
            Keysym::End => {
                self.state.ask_bar_cursor = len;
            }
            _ => {
                if let Some(txt) = event.utf8 {
                    for ch in txt.chars() {
                        if !ch.is_control() {
                            let byte_idx = char_to_byte(&self.state.ask_bar_draft, cursor);
                            self.state.ask_bar_draft.insert(byte_idx, ch);
                            cursor += 1;
                        }
                    }
                    self.state.ask_bar_cursor = cursor;
                }
            }
        }
    }
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn spawn_hypr_pointer_poller(tx: mpsc::Sender<[f32; 2]>) {
    let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") else {
        return;
    };
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let sock_path = format!("{runtime_dir}/hypr/{sig}/.socket.sock");
    let _ = std::thread::Builder::new()
        .name("companion-v2-ptr".into())
        .spawn(move || {
            loop {
                if let Ok(mut stream) = UnixStream::connect(&sock_path)
                    && stream.write_all(b"cursorpos").is_ok()
                {
                    let mut buf = String::new();
                    if stream.read_to_string(&mut buf).is_ok()
                        && let Some((xs, ys)) = buf.trim().split_once(',')
                        && let (Ok(x), Ok(y)) = (xs.trim().parse::<f32>(), ys.trim().parse::<f32>())
                        && tx.send([x, y]).is_err()
                    {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
}

fn pen_bounds(shapes: &[vikram_companion_v2::surfaces::InkShape]) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;
    for s in shapes {
        if let vikram_companion_v2::surfaces::InkShape::Polyline(pts) = s {
            for &[x, y] in pts {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                any = true;
            }
        }
    }
    any.then_some((min_x, min_y, max_x, max_y))
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(w) = NonZeroU32::new(configure.new_size.0) {
            self.width = w.get();
        }
        if let Some(h) = NonZeroU32::new(configure.new_size.1) {
            self.height = h.get();
        }
        self.configured = true;
        self.draw(unix_ms());
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard {
            let _ = self.seat_state.get_keyboard(qh, &seat, None);
        }
        if cap == Capability::Pointer {
            let _ = self.seat_state.get_pointer(qh, &seat);
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        _: Capability,
    ) {
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let mut changed = false;
        for ev in events {
            let (px, py) = (ev.position.0 as f32, ev.position.1 as f32);
            self.last_pointer = [px, py];
            match ev.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.state.set_hover(self.hit_at(px, py));
                    if self.pen_drawing {
                        if let Some(vikram_companion_v2::surfaces::InkShape::Polyline(pts)) =
                            self.state.ink_shapes.last_mut()
                        {
                            pts.push([px, py]);
                        }
                    } else if let Some((start_ptr, start_pos, ref mut moved)) = self.ask_drag {
                        let dx = px - start_ptr[0];
                        let dy = py - start_ptr[1];
                        if *moved || dx.hypot(dy) > 6.0 {
                            *moved = true;
                            self.dragging = true;
                            self.state.ask_bar_pos = [start_pos[0] + dx, start_pos[1] + dy];
                        }
                    } else if let Some((start_ptr, start_orb, ref mut moved)) = self.drag_orb {
                        let dx = px - start_ptr[0];
                        let dy = py - start_ptr[1];
                        if *moved || dx.hypot(dy) > 6.0 {
                            *moved = true;
                            self.dragging = true;
                            if self.state.pinned_orb.is_some() {
                                self.state.pinned_orb =
                                    Some([start_orb[0] + dx, start_orb[1] + dy]);
                                self.state.orb_pos = self.state.pinned_orb;
                            }
                        }
                    } else if let Some((start_ptr, start_pos, ref mut moved)) = self.notch_drag {
                        let dx = px - start_ptr[0];
                        let dy = py - start_ptr[1];
                        if *moved || dx.hypot(dy) > 6.0 {
                            *moved = true;
                            self.dragging = true;
                            self.state.notch_pos = Some([start_pos[0] + dx, start_pos[1] + dy]);
                        }
                    } else if let Some(origin) =
                        self.pressed_action.as_ref().map(|_| self.press_origin)
                    {
                        if (px - origin[0]).hypot(py - origin[1]) > 6.0 {
                            self.dragging = true;
                        }
                    }
                    changed = true;
                }
                PointerEventKind::Press { button: 273, .. } => {
                    self.state.cancel_press();
                    self.pressed_action = None;
                    self.dragging = false;
                    self.drag_orb = None;
                    self.ask_drag = None;
                    self.notch_drag = None;
                    self.state.menu_open = !self.state.menu_open;
                    let menu_opened = self.state.menu_open;
                    self.state.menu_pos = [px - 90.0, py - 140.0];
                    self.state.close_ask_bar();
                    if menu_opened {
                        self.refresh_permissions();
                    }
                    changed = true;
                }
                PointerEventKind::Press { button: 272, .. } => {
                    if self.shift_held {
                        self.pen_drawing = true;
                        self.state.ink_shapes.push(
                            vikram_companion_v2::surfaces::InkShape::Polyline(vec![[px, py]]),
                        );
                        self.state.ink_started_ms = unix_ms();
                        changed = true;
                    } else {
                        self.press_pointer(px, py);
                        changed = false;
                    }
                }
                PointerEventKind::Release { button: 272, .. } => {
                    if self.pen_drawing {
                        self.pen_drawing = false;
                        self.state
                            .open_ask_bar([(px - 160.0).max(16.0), (py + 16.0).max(16.0)]);
                        changed = true;
                    } else {
                        self.release_pointer(px, py);
                        changed = false;
                    }
                }
                _ => {}
            }
        }
        if changed {
            self.redraw_now();
        }
    }
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key_press(event);
        self.redraw_now();
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key_press(event);
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        mods: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.shift_held = mods.shift;
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_keyboard!(App);
delegate_pointer!(App);
delegate_layer!(App);
delegate_registry!(App);
