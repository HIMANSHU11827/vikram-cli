mod app;
mod bridge;
mod cactus_models;
mod companion_proc;
mod cron;
mod gateway_config;
mod icons;
mod input;
mod markdown;
mod palette;
mod terminal_output;
mod text_input;
mod theme;

use std::sync::{Arc, Mutex};

use gpui::prelude::*;
use gpui::{App, Bounds, Focusable, WindowBounds, WindowOptions, px, size};
use gpui_platform::application;

use app::{ActiveSession, DesktopApp, NewlineComposer, SubmitComposer};
use bridge::{DesktopCommand, SharedCompanion, spawn_bridge};
use vikram_link::{Client, Hub};

/// Everything the boot started, held for the process lifetime. Dropping the
/// `Hub` stops its server (`impl Drop for Hub`), so the surface must keep it
/// — the same discipline as the CLI's `HubGuard`.
struct BootHold {
    _hub: Option<Hub>,
    _runtime: Option<vikram_runtime::Runtime>,
    _tokio: Option<tokio::runtime::Runtime>,
}

/// Stop the companion this app owns on the normal return path. Only the child
/// the bridge spawned is touched; a sphere started elsewhere is left alone.
struct CompanionGuard(SharedCompanion);

impl Drop for CompanionGuard {
    fn drop(&mut self) {
        let mut slot = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(process) = slot.take() {
            process.stop();
        }
    }
}

/// Boot the Vikram runtime (or attach to the live hub) and return a client
/// plus the handles that must outlive the GPUI loop.
///
/// Mirrors `vikram companion`'s standalone path: a tokio runtime of its own
/// hosts the runtime; `Hub::start` reports an already-live hub instead of
/// starting a second one.
fn boot_client() -> Result<(Client, BootHold), String> {
    if let Some(client) = Client::discover() {
        return Ok((
            client,
            BootHold {
                _hub: None,
                _runtime: None,
                _tokio: None,
            },
        ));
    }
    let config = vikram_runtime::config::Config::load().map_err(|error| error.to_string())?;
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the async runtime: {error}"))?;
    let runtime = tokio
        .block_on(vikram_runtime::Runtime::start(config))
        .map_err(|error| error.to_string())?;
    let (client, hub) = match Hub::start(runtime.handle(), tokio.handle().clone(), "desktop") {
        Ok(vikram_link::Hosted::Started(hub)) => {
            let client = hub.client();
            (client, Some(hub))
        }
        Ok(vikram_link::Hosted::AlreadyLive(file)) => (Client::from_file(file), None),
        Err(error) => return Err(error),
    };
    Ok((
        client,
        BootHold {
            _hub: hub,
            _runtime: Some(runtime),
            _tokio: Some(tokio),
        },
    ))
}

fn main() {
    let (client, _hold) = match boot_client() {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("vikram-desktop: cannot reach or start Vikram: {error}");
            std::process::exit(1);
        }
    };

    let bridge = spawn_bridge(client);
    let commands = bridge.commands.clone();
    let events = bridge.events.clone();
    let _companion_guard = CompanionGuard(bridge.companion.clone());
    let active_shared: ActiveSession = Arc::new(Mutex::new(None));

    // Bring back the companion the operator left on, unless a sphere is already
    // on screen: the overlay's single-sphere rule would kill that one, and this
    // app does not own it. Every outcome is reported through CompanionStatus.
    if let Ok(saved) = companion_proc::load_saved()
        && saved.mode.is_on()
        && companion_proc::sphere_running_elsewhere().is_none()
    {
        let _ = commands.send(DesktopCommand::StartCompanion {
            mode: saved.mode.as_str().to_owned(),
            form: saved.form.as_str().to_owned(),
            small: saved.small,
        });
    }

    application().run(move |cx: &mut App| {
        cx.bind_keys([
            gpui::KeyBinding::new("backspace", text_input::Backspace, Some("ImeInput")),
            gpui::KeyBinding::new("delete", text_input::Delete, Some("ImeInput")),
            gpui::KeyBinding::new("left", text_input::Left, Some("ImeInput")),
            gpui::KeyBinding::new("right", text_input::Right, Some("ImeInput")),
            gpui::KeyBinding::new("shift-left", text_input::SelectLeft, Some("ImeInput")),
            gpui::KeyBinding::new("shift-right", text_input::SelectRight, Some("ImeInput")),
            gpui::KeyBinding::new("home", text_input::Home, Some("ImeInput")),
            gpui::KeyBinding::new("end", text_input::End, Some("ImeInput")),
            gpui::KeyBinding::new("ctrl-a", text_input::SelectAll, Some("ImeInput")),
            gpui::KeyBinding::new("cmd-a", text_input::SelectAll, Some("ImeInput")),
            gpui::KeyBinding::new("ctrl-v", text_input::Paste, Some("ImeInput")),
            gpui::KeyBinding::new("cmd-v", text_input::Paste, Some("ImeInput")),
            gpui::KeyBinding::new("ctrl-c", text_input::Copy, Some("ImeInput")),
            gpui::KeyBinding::new("cmd-c", text_input::Copy, Some("ImeInput")),
            gpui::KeyBinding::new("ctrl-x", text_input::Cut, Some("ImeInput")),
            gpui::KeyBinding::new("cmd-x", text_input::Cut, Some("ImeInput")),
            gpui::KeyBinding::new("enter", SubmitComposer, Some("ImeInput")),
            gpui::KeyBinding::new("shift-enter", NewlineComposer, Some("ImeInput")),
        ]);
        let bounds = Bounds::centered(None, size(px(1280.0), px(800.0)), cx);
        let window_commands = commands.clone();
        let window_active = active_shared.clone();
        let opening = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("Vikram".into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                ..Default::default()
            },
            move |_, cx| cx.new(|cx| DesktopApp::new(window_commands, window_active, cx)),
        );

        // Wire the composer's submit callback, then pump bridge events into
        // the app entity for the process lifetime.

        cx.spawn(async move |cx| {
            let window = opening.await?;
            let weak: gpui::WeakEntity<DesktopApp> = cx.update(|cx| {
                let app = window.update(cx, |_, _, cx| cx.entity())?;
                let weak = app.downgrade();

                // Submit is handled by DesktopApp's root keydown (Enter) and
                // the Send button; the IME input itself has no submit hook.

                window.update(cx, |view, window, cx| {
                    let handle = view.composer_entity().read(cx).focus_handle(cx);
                    window.focus(&handle, cx);
                })?;
                anyhow::Ok(weak)
            })?;

            while let Ok(event) = events.recv().await {
                let updated = cx.update(|cx| match weak.upgrade() {
                    Some(app) => {
                        app.update(cx, |view, cx| view.handle_event(event, cx));
                        true
                    }
                    None => false,
                });
                if !updated {
                    break;
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
