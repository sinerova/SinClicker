// Release builds are windowed (no console); debug builds keep the console so
// that panic messages stay visible under `cargo run`.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use slint::platform::WindowEvent;
use slint::winit_030::winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
use slint::{CloseRequestResponse, SharedString, VecModel};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT,
};

use sinclicker::clicker::{
    target_interval_display, validate_cps, Worker, WorkerEvent, MAX_CPS, MIN_CPS,
};
use sinclicker::hotkey::{Hotkey, HotkeyEvent};
use sinclicker::settings::{self, HotkeyChoice};
use sinclicker::win_hotkey::vk_of_pressed_key;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    // Request native Windows 11 rounded corners for the custom-titlebar window
    // before the winit window is created.
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attributes| {
            attributes.with_corner_preference(CornerPreference::Round)
        })
        .select()?;

    // The persisted settings when present and valid, otherwise the defaults.
    // The same values initialize the UI, the worker and the hotkey thread, so
    // they cannot disagree at startup.
    let initial_hotkey =
        settings::resolve_startup_hotkey(settings::load_hotkey_display().as_deref());
    let initial_cps = settings::resolve_startup_cps(settings::load_cps());

    let window = MainWindow::new()?;
    let weak = window.as_weak();

    show_hotkey(&window, Some(initial_hotkey));
    window.set_min_cps(MIN_CPS);
    window.set_max_cps(MAX_CPS);
    window.set_cps(initial_cps);
    window.set_target_interval(target_interval_display(initial_cps).into());

    let worker = Worker::spawn(initial_cps, {
        let weak = weak.clone();
        // Runs on the worker thread: hop onto the UI thread to update it.
        move |event| {
            let _ = weak.upgrade_in_event_loop(move |window| {
                let (running, error) = match event {
                    WorkerEvent::Started => (true, String::new()),
                    WorkerEvent::Stopped => (false, String::new()),
                    WorkerEvent::Error(message) => (false, format!("Clicking stopped: {message}")),
                };
                window.set_running(running);
                window.set_clicker_error(error.into());
            });
        }
    });

    // Mirrors the UI's `hotkey-recording` for the hotkey thread. While a new
    // shortcut is being recorded, pressing the *current* one never reaches the
    // window (Windows delivers it as the global hotkey instead), so it ends
    // recording, keeping that binding, rather than toggling clicking.
    let recording = Arc::new(AtomicBool::new(false));

    let hotkey = Hotkey::spawn(initial_hotkey, {
        let weak = weak.clone();
        let worker = worker.handle().clone();
        let recording = Arc::clone(&recording);
        // Runs on the hotkey thread. A press is routed through the worker so
        // the worker stays the single authority on the running state.
        move |event| match event {
            HotkeyEvent::Activated(hotkey) => {
                if recording.swap(false, Ordering::AcqRel) {
                    let _ = weak.upgrade_in_event_loop(|window| window.set_hotkey_recording(false));
                } else {
                    worker.toggle(hotkey);
                }
            }
            HotkeyEvent::RegistrationFailed(message) => {
                let _ = weak.upgrade_in_event_loop(move |window| {
                    show_hotkey(&window, None);
                    window.set_hotkey_error(message.into());
                });
            }
        }
    });

    // The callbacks below run on the UI thread, so they update the window
    // directly. They hold a weak reference to avoid a window -> callback ->
    // window reference cycle.
    window.on_minimize_window({
        let weak = weak.clone();
        move || {
            if let Some(window) = weak.upgrade() {
                window.window().set_minimized(true);
            }
        }
    });

    // Every way of closing the window ends the worker while the window is
    // still there. Otherwise clicks would land on whatever is behind it, as
    // the pointer is no longer over SinClicker once the window is gone.
    window.window().on_close_requested({
        let worker = worker.handle().clone();
        move || {
            worker.quit();
            CloseRequestResponse::HideWindow
        }
    });

    window.on_close_window({
        let weak = weak.clone();
        move || {
            if let Some(window) = weak.upgrade() {
                window.window().dispatch_event(WindowEvent::CloseRequested);
            }
        }
    });

    // The last persisted CPS value. Rapid edits (typing, scrolling, dragging)
    // reach the worker at once but are only written to the registry when the
    // edit is committed.
    let saved_cps = Rc::new(Cell::new(initial_cps));

    window.on_toggle_clicking({
        let weak = weak.clone();
        let worker = worker.handle().clone();
        let saved_cps = Rc::clone(&saved_cps);
        move || {
            let Some(window) = weak.upgrade() else { return };
            // Ask for what the button says rather than for a toggle: if the
            // worker has just stopped on an error, Stop must not start it.
            if window.get_running() {
                worker.stop();
            } else {
                worker.start();
            }
            save_cps_if_changed(&window, &saved_cps);
        }
    });

    window.on_cps_changed({
        let weak = weak.clone();
        let worker = worker.handle().clone();
        move |value| {
            let Some(window) = weak.upgrade() else { return };
            let cps = validate_cps(value);
            worker.set_cps(cps);
            window.set_target_interval(target_interval_display(cps).into());
        }
    });

    window.on_cps_committed({
        let weak = weak.clone();
        let saved_cps = Rc::clone(&saved_cps);
        move || {
            let Some(window) = weak.upgrade() else { return };
            save_cps_if_changed(&window, &saved_cps);
        }
    });

    window.on_hotkey_recording_changed({
        let recording = Arc::clone(&recording);
        move |value| recording.store(value, Ordering::Release)
    });

    window.on_hotkey_captured({
        let weak = weak.clone();
        let hotkey = hotkey.handle().clone();
        move |text, ctrl, alt, shift, meta| {
            let Some(window) = weak.upgrade() else { return };
            let modifiers = [(ctrl, MOD_CONTROL), (alt, MOD_ALT), (shift, MOD_SHIFT)]
                .into_iter()
                .filter(|(held, _)| *held)
                .fold(HOT_KEY_MODIFIERS(0), |all, (_, m)| all | m);
            let choice = vk_of_pressed_key(&text)
                .ok_or_else(|| "That key can't be used for the hotkey.".to_owned())
                .and_then(|vk| HotkeyChoice::new(modifiers, vk, meta));
            let choice = match choice {
                Ok(choice) => choice,
                Err(problem) => {
                    // Not a usable binding: say why and keep recording so the
                    // user can try another combination.
                    window.set_hotkey_problem(problem.into());
                    return;
                }
            };
            // End recording before registering, so that a press of the new
            // binding is never taken for one that ends recording.
            recording.store(false, Ordering::Release);
            window.set_hotkey_recording(false);
            let (active, error) = match hotkey.set_binding(choice) {
                Ok(()) => (
                    Some(choice),
                    match settings::save_hotkey_display(&choice.display()) {
                        Ok(()) => String::new(),
                        Err(error) => format!("The hotkey could not be saved: {error}"),
                    },
                ),
                // Show what is actually registered, not what was asked for.
                Err(report) => (report.active, report.message),
            };
            show_hotkey(&window, active);
            window.set_hotkey_error(error.into());
        }
    });

    let run_result = window.run();

    // A scroll or key step may not have been committed yet.
    save_cps_if_changed(&window, &saved_cps);

    hotkey.shutdown();
    worker.shutdown();

    run_result
}

/// Persists the shown CPS value unless it is already stored. A failed save is
/// reported in the window and tried again on the next commit.
fn save_cps_if_changed(window: &MainWindow, saved_cps: &Cell<i32>) {
    let cps = window.get_cps();
    if cps == saved_cps.get() {
        return;
    }
    let error = match settings::save_cps(cps) {
        Ok(()) => {
            saved_cps.set(cps);
            String::new()
        }
        Err(error) => format!("The click rate could not be saved: {error}"),
    };
    window.set_cps_error(error.into());
}

/// Shows the registered global hotkey, or that there is none.
fn show_hotkey(window: &MainWindow, hotkey: Option<HotkeyChoice>) {
    let parts = hotkey.map(HotkeyChoice::parts).unwrap_or_default();
    let keys: Vec<SharedString> = parts.into_iter().map(Into::into).collect();
    window.set_hotkey_keys(VecModel::from_slice(&keys));
    window.set_hotkey_display(hotkey.map_or("None".into(), |h| h.display().into()));
}
