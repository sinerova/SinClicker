// Release builds are windowed (no console); debug builds keep the console so
// `cargo run` logs stay visible.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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

    show_hotkey(&window, initial_hotkey);
    window.set_min_cps(MIN_CPS);
    window.set_max_cps(MAX_CPS);
    // Plain property sets do not fire the SpinBox's `edited` callback, so no
    // redundant worker update or save happens here.
    window.set_cps(initial_cps);
    window.set_target_interval(target_interval_display(initial_cps).into());

    let errors = Arc::new(Mutex::new(UiErrors::default()));

    let worker = Worker::spawn(initial_cps, {
        let weak = weak.clone();
        let errors = Arc::clone(&errors);
        // Runs on the worker thread: hop onto the UI thread to update it.
        move |event| {
            let errors = Arc::clone(&errors);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let (running, clicker_error) = match event {
                    WorkerEvent::Started => (true, None),
                    WorkerEvent::Stopped => (false, None),
                    WorkerEvent::Error(message) => {
                        (false, Some(format!("Clicking stopped: {message}")))
                    }
                };
                window.set_running(running);
                update_errors(&errors, &window, |e| e.clicker = clicker_error);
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
        let errors = Arc::clone(&errors);
        // Runs on the hotkey thread. A press is routed through the worker so
        // the worker stays the single authority on the running state.
        move |event| match event {
            HotkeyEvent::Activated(_)
                if recording
                    .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok() =>
            {
                let _ = weak.upgrade_in_event_loop(|window| window.set_hotkey_recording(false));
            }
            HotkeyEvent::Activated(hotkey) => worker.toggle(hotkey),
            HotkeyEvent::RegistrationFailed(message) => {
                let log_message = message.clone();
                let errors = Arc::clone(&errors);
                if let Err(error) = weak.upgrade_in_event_loop(move |window| {
                    clear_hotkey(&window);
                    update_errors(&errors, &window, |e| e.hotkey = Some(message));
                }) {
                    eprintln!("hotkey registration failed and the UI could not be notified ({error}): {log_message}");
                }
            }
        }
    });

    // Track the live and last-persisted CPS values on the UI thread so rapid
    // SpinBox edits (typing, scrolling, holding arrows) update the worker
    // immediately without issuing a synchronous registry write on every tick.
    let current_cps = Rc::new(Cell::new(initial_cps));
    let saved_cps = Rc::new(Cell::new(initial_cps));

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

    window.on_toggle_clicking({
        let weak = weak.clone();
        let worker = worker.handle().clone();
        let current_cps = Rc::clone(&current_cps);
        let saved_cps = Rc::clone(&saved_cps);
        let errors = Arc::clone(&errors);
        move || {
            let Some(window) = weak.upgrade() else { return };
            // Ask for what the button says rather than for a toggle: if the
            // worker has just stopped on an error, Stop must not start it.
            if window.get_running() {
                worker.stop();
            } else {
                worker.start();
            }
            flush_cps(&window, &current_cps, &saved_cps, &errors);
        }
    });

    window.on_cps_changed({
        let weak = weak.clone();
        let worker = worker.handle().clone();
        let current_cps = Rc::clone(&current_cps);
        move |value| {
            let Some(window) = weak.upgrade() else { return };
            // The same clamped value reaches the worker, the display and the
            // registry.
            let cps = validate_cps(value);
            if cps == current_cps.get() {
                return;
            }
            current_cps.set(cps);
            worker.set_cps(cps);
            window.set_target_interval(target_interval_display(cps).into());
        }
    });

    window.on_cps_committed({
        let weak = weak.clone();
        let current_cps = Rc::clone(&current_cps);
        let saved_cps = Rc::clone(&saved_cps);
        let errors = Arc::clone(&errors);
        move || {
            let Some(window) = weak.upgrade() else { return };
            flush_cps(&window, &current_cps, &saved_cps, &errors);
        }
    });

    window.on_hotkey_recording_changed({
        let recording = Arc::clone(&recording);
        move |value| recording.store(value, Ordering::Release)
    });

    window.on_hotkey_captured({
        let weak = weak.clone();
        let hotkey = hotkey.handle();
        let recording = Arc::clone(&recording);
        let errors = Arc::clone(&errors);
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
            // Clear `recording` synchronously before registering the new
            // binding so Slint's deferred `changed` handler cannot leave a
            // window where the new binding is misclassified as still recording.
            recording.store(false, Ordering::Release);
            window.set_hotkey_recording(false);
            match hotkey.set_binding(choice) {
                Ok(()) => {
                    // The new binding is active: show it, clear any earlier
                    // hotkey error, then persist it (a failed save is only
                    // reported).
                    show_hotkey(&window, choice);
                    let hotkey_error = match settings::save_hotkey_display(&choice.display()) {
                        Ok(()) => None,
                        Err(error) => Some(format!("The hotkey could not be saved: {error}")),
                    };
                    update_errors(&errors, &window, |e| e.hotkey = hotkey_error);
                }
                Err(report) => {
                    // The previous binding (if any) is still the active one;
                    // report why the new one could not be registered and sync
                    // the field with what is actually registered.
                    update_errors(&errors, &window, |e| e.hotkey = Some(report.message));
                    match report.active {
                        Some(active) => show_hotkey(&window, active),
                        None => clear_hotkey(&window),
                    }
                }
            }
        }
    });

    let run_result = window.run();

    // Persist any uncommitted CPS change (e.g. from SpinBox arrows or scroll
    // wheel without a focus change) before shutting down.
    if current_cps.get() != saved_cps.get() {
        if let Err(error) = settings::save_cps(current_cps.get()) {
            eprintln!("the click rate could not be saved on exit: {error}");
        }
    }

    // Orderly shutdown once the window is closed: first the hotkey thread
    // (unregisters the hotkey, so no more toggles can reach the worker), then
    // the click worker.
    hotkey.shutdown();
    worker.shutdown();

    run_result
}

/// Independent error sources surfaced in the single status banner so clearing
/// one (for example, starting or stopping clicking) never hides an unrelated
/// hotkey or persistence failure.
#[derive(Default)]
struct UiErrors {
    clicker: Option<String>,
    hotkey: Option<String>,
    cps_save: Option<String>,
}

impl UiErrors {
    fn combined(&self) -> String {
        [
            self.clicker.as_deref(),
            self.hotkey.as_deref(),
            self.cps_save.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
    }
}

fn update_errors(
    errors: &Arc<Mutex<UiErrors>>,
    window: &MainWindow,
    update: impl FnOnce(&mut UiErrors),
) {
    let mut guard = errors.lock().unwrap_or_else(|e| e.into_inner());
    update(&mut guard);
    window.set_input_error(guard.combined().into());
}

fn flush_cps(
    window: &MainWindow,
    current_cps: &Cell<i32>,
    saved_cps: &Cell<i32>,
    errors: &Arc<Mutex<UiErrors>>,
) {
    let cps = current_cps.get();
    if cps == saved_cps.get() {
        return;
    }
    // A failed save must not break clicking; report it and clear on recovery.
    let save_error = match settings::save_cps(cps) {
        Ok(()) => {
            saved_cps.set(cps);
            None
        }
        Err(error) => Some(format!("The click rate could not be saved: {error}")),
    };
    update_errors(errors, window, |e| e.cps_save = save_error);
}

/// Shows `choice` in the shortcut field.
fn show_hotkey(window: &MainWindow, choice: HotkeyChoice) {
    let keys: Vec<SharedString> = choice.parts().into_iter().map(Into::into).collect();
    window.set_hotkey_keys(VecModel::from_slice(&keys));
    window.set_hotkey_display(choice.display().into());
}

/// Shows that no global hotkey is currently registered.
fn clear_hotkey(window: &MainWindow) {
    window.set_hotkey_keys(VecModel::from_slice(&[]));
    window.set_hotkey_display("None".into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_errors_combines_independent_sources_in_order() {
        let mut errors = UiErrors::default();
        assert_eq!(errors.combined(), "");

        errors.hotkey = Some("Hotkey conflict".to_owned());
        assert_eq!(errors.combined(), "Hotkey conflict");

        errors.clicker = Some("Clicking stopped: denied".to_owned());
        errors.cps_save = Some("The click rate could not be saved: err".to_owned());
        assert_eq!(
            errors.combined(),
            "Clicking stopped: denied\nHotkey conflict\nThe click rate could not be saved: err"
        );

        // Clearing one source never hides unrelated active errors.
        errors.clicker = None;
        assert_eq!(
            errors.combined(),
            "Hotkey conflict\nThe click rate could not be saved: err"
        );

        errors.hotkey = None;
        assert_eq!(errors.combined(), "The click rate could not be saved: err");

        errors.cps_save = None;
        assert_eq!(errors.combined(), "");
    }
}
