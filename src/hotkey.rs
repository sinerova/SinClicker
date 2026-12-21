//! Global hotkey subsystem: a dedicated thread owns the whole lifecycle
//! (registration, message pumping, unregistration), so the Slint UI thread is
//! never involved in Win32 hotkey handling.
#![allow(unsafe_code)]

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::Win32::Foundation::WAIT_FAILED;
use windows::Win32::System::Threading::INFINITE;
use windows::Win32::UI::WindowsAndMessaging::{
    MsgWaitForMultipleObjectsEx, PeekMessageW, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
    WM_HOTKEY,
};

use crate::settings::HotkeyChoice;
use crate::win_event::Event;
use crate::win_hotkey::{
    describe_registration_failure, register_hotkey, unregister_hotkey, HOTKEY_ID_MAX, HOTKEY_ID_MIN,
};

/// Events emitted toward the UI thread by the hotkey subsystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyEvent {
    /// This global hotkey was pressed; the caller should toggle clicking.
    Activated(HotkeyChoice),
    /// The initial registration at startup failed, so no global hotkey is
    /// active. (A failed *re*-registration is reported to the caller of
    /// [`HotkeyHandle::set_binding`] instead.)
    RegistrationFailed(String),
}

/// A failed (re-)registration: the user-facing message plus the binding that
/// is still active (`None` when nothing is registered).
#[derive(Debug, Clone)]
pub struct RegistrationReport {
    pub message: String,
    pub active: Option<HotkeyChoice>,
}

enum HotkeyCommand {
    /// Make `choice` the active binding and report the outcome.
    Register {
        choice: HotkeyChoice,
        response: Sender<Result<(), RegistrationReport>>,
    },
    /// Unregister the active binding and end the thread.
    Shutdown,
}

/// A cheap, cloneable handle for changing the active hotkey binding.
#[derive(Clone)]
pub struct HotkeyHandle {
    command_tx: Sender<HotkeyCommand>,
    wake_event: Arc<Event>,
}

impl HotkeyHandle {
    fn send(&self, command: HotkeyCommand) {
        // Sending fails only when the hotkey thread has already ended.
        if self.command_tx.send(command).is_ok() {
            self.wake_event.signal();
        }
    }

    /// Replaces the global hotkey with `choice`, blocking for the moment the
    /// hotkey thread needs to register it.
    ///
    /// On `Err` the previous binding (if any) is still registered; the report
    /// names it.
    pub fn set_binding(&self, choice: HotkeyChoice) -> Result<(), RegistrationReport> {
        let (response, outcome) = channel();
        self.send(HotkeyCommand::Register { choice, response });
        // If the hotkey thread is gone, `response` was dropped with the
        // command, so this fails at once instead of blocking.
        outcome.recv().unwrap_or_else(|_| {
            Err(RegistrationReport {
                message: "The hotkey service is no longer running.".to_owned(),
                active: None,
            })
        })
    }
}

/// Owns the background thread that registers and services the global hotkey.
///
/// Windows delivers a hotkey to the thread that registered it, and only that
/// thread can unregister it, so both happen there.
pub struct Hotkey {
    thread: JoinHandle<()>,
    handle: HotkeyHandle,
}

impl Hotkey {
    /// Spawns the hotkey thread, which registers `initial` on itself and calls
    /// `on_event` from there.
    pub fn spawn(initial: HotkeyChoice, on_event: impl Fn(HotkeyEvent) + Send + 'static) -> Hotkey {
        let wake_event = Arc::new(Event::new());
        let (command_tx, command_rx) = channel();
        let thread = std::thread::Builder::new()
            .name("sinclicker-hotkey".to_owned())
            .spawn({
                let wake_event = Arc::clone(&wake_event);
                move || hotkey_loop(initial, &wake_event, command_rx, on_event)
            })
            .expect("failed to spawn the hotkey thread");
        Hotkey {
            thread,
            handle: HotkeyHandle {
                command_tx,
                wake_event,
            },
        }
    }

    pub fn handle(&self) -> &HotkeyHandle {
        &self.handle
    }

    /// Unregisters the active hotkey and joins the thread.
    pub fn shutdown(self) {
        self.handle.send(HotkeyCommand::Shutdown);
        let _ = self.thread.join();
    }
}

/// The binding currently registered on the hotkey thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CurrentBinding {
    choice: HotkeyChoice,
    id: i32,
}

/// Runs on the hotkey thread: registers `initial`, then services hotkey presses
/// and commands until [`HotkeyCommand::Shutdown`].
fn hotkey_loop(
    initial: HotkeyChoice,
    wake_event: &Event,
    command_rx: Receiver<HotkeyCommand>,
    on_event: impl Fn(HotkeyEvent),
) {
    // Every registration gets a fresh id, so a press still queued for a
    // superseded binding is recognized by its old id and ignored.
    let mut ids = (HOTKEY_ID_MIN..=HOTKEY_ID_MAX).cycle();
    let mut next_id = move || ids.next().expect("a cycled non-empty range never ends");
    let mut current = None;
    if let Err(report) = apply_register(
        &mut current,
        initial,
        &mut next_id,
        register_hotkey,
        unregister_hotkey,
    ) {
        on_event(HotkeyEvent::RegistrationFailed(report.message));
    }

    loop {
        // `MWMO_INPUTAVAILABLE` also wakes for messages that were already
        // queued before the wait.
        let status = unsafe {
            // SAFETY: the event outlives the loop.
            MsgWaitForMultipleObjectsEx(
                Some(&[wake_event.raw()]),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        assert!(status != WAIT_FAILED, "the hotkey wait failed");

        let mut msg = MSG::default();
        while unsafe {
            // SAFETY: `PeekMessageW` fills the caller-allocated `MSG`.
            PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE)
        }
        .as_bool()
        {
            if let Some(current) = current {
                if is_toggle_hotkey(msg.message, msg.wParam.0, current.id) {
                    on_event(HotkeyEvent::Activated(current.choice));
                }
            }
        }

        while let Ok(command) = command_rx.try_recv() {
            match command {
                HotkeyCommand::Register { choice, response } => {
                    let _ = response.send(apply_register(
                        &mut current,
                        choice,
                        &mut next_id,
                        register_hotkey,
                        unregister_hotkey,
                    ));
                }
                HotkeyCommand::Shutdown => {
                    if let Some(current) = current {
                        unregister_hotkey(current.id);
                    }
                    return;
                }
            }
        }
    }
}

/// Makes `choice` the current binding:
/// - Requesting the active binding again is a no-op (`RegisterHotKey` would
///   reject it as already taken).
/// - The previous binding is retired only after the new one is registered, so
///   a failure leaves it active.
fn apply_register(
    current: &mut Option<CurrentBinding>,
    choice: HotkeyChoice,
    next_id: &mut impl FnMut() -> i32,
    register: impl FnOnce(HotkeyChoice, i32) -> Result<(), i32>,
    unregister: impl FnOnce(i32),
) -> Result<(), RegistrationReport> {
    if current.map(|binding| binding.choice) == Some(choice) {
        return Ok(());
    }
    let id = next_id();
    match register(choice, id) {
        Ok(()) => {
            if let Some(previous) = current.replace(CurrentBinding { choice, id }) {
                unregister(previous.id);
            }
            Ok(())
        }
        Err(code) => Err(RegistrationReport {
            message: describe_registration_failure(&choice.display(), code, current.is_some()),
            active: current.map(|binding| binding.choice),
        }),
    }
}

/// Returns `true` when the message is the hotkey pressed for the binding
/// registered under `id`.
fn is_toggle_hotkey(message: u32, wparam: usize, id: i32) -> bool {
    message == WM_HOTKEY && usize::try_from(id).is_ok_and(|expected| wparam == expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::DEFAULT_HOTKEY;
    use crate::win_hotkey::HOTKEY_ALREADY_REGISTERED;
    use std::cell::RefCell;

    #[test]
    fn recognizes_only_the_matching_hotkey_message_and_id() {
        assert!(is_toggle_hotkey(WM_HOTKEY, 7usize, 7));
        assert!(!is_toggle_hotkey(WM_HOTKEY, 8usize, 7)); // stale id is ignored
        assert!(!is_toggle_hotkey(0, 7usize, 7));
    }

    #[test]
    fn re_registering_same_binding_is_a_noop() {
        let mut current = Some(CurrentBinding {
            choice: DEFAULT_HOTKEY,
            id: 1,
        });
        let mut next_id = || -> i32 { panic!("must not allocate an id for a no-op") };
        let result = apply_register(
            &mut current,
            DEFAULT_HOTKEY,
            &mut next_id,
            |_, _| panic!("must not call RegisterHotKey for the active binding"),
            |_| panic!("must not call UnregisterHotKey for a no-op"),
        );
        assert!(result.is_ok());
        assert_eq!(
            current,
            Some(CurrentBinding {
                choice: DEFAULT_HOTKEY,
                id: 1,
            })
        );
    }

    #[test]
    fn re_registration_registers_new_before_retiring_old() {
        let f8 = HotkeyChoice::parse("F8").unwrap();
        let mut current = Some(CurrentBinding {
            choice: DEFAULT_HOTKEY,
            id: 1,
        });
        let mut ids = 2..;
        let mut next_id = || ids.next().unwrap();
        let log = RefCell::new(Vec::<String>::new());

        let result = apply_register(
            &mut current,
            f8,
            &mut next_id,
            |choice, id| {
                log.borrow_mut()
                    .push(format!("reg:{}:{id}", choice.display()));
                Ok(())
            },
            |old_id| log.borrow_mut().push(format!("unreg:{old_id}")),
        );
        assert!(result.is_ok());
        assert_eq!(current, Some(CurrentBinding { choice: f8, id: 2 }));
        assert_eq!(*log.borrow(), ["reg:F8:2", "unreg:1"]);
        // Any WM_HOTKEY still queued for the superseded id is ignored.
        assert!(!is_toggle_hotkey(WM_HOTKEY, 1, current.unwrap().id));
        assert!(is_toggle_hotkey(WM_HOTKEY, 2, current.unwrap().id));
    }

    #[test]
    fn registering_from_none_activates_without_unregistering() {
        let f8 = HotkeyChoice::parse("F8").unwrap();
        let mut current = None;
        let mut next_id = || 5;

        let result = apply_register(
            &mut current,
            f8,
            &mut next_id,
            |_, _| Ok(()),
            |_| panic!("nothing to unregister when no previous binding existed"),
        );
        assert!(result.is_ok());
        assert_eq!(current, Some(CurrentBinding { choice: f8, id: 5 }));
    }

    #[test]
    fn failed_re_registration_keeps_previous_binding_active() {
        let f8 = HotkeyChoice::parse("F8").unwrap();
        let mut current = Some(CurrentBinding {
            choice: DEFAULT_HOTKEY,
            id: 3,
        });
        let mut next_id = || 4;

        let report = apply_register(
            &mut current,
            f8,
            &mut next_id,
            |_, _| Err(HOTKEY_ALREADY_REGISTERED),
            |_| panic!("previous binding must stay registered on failure"),
        )
        .unwrap_err();
        assert_eq!(report.active, Some(DEFAULT_HOTKEY));
        assert!(
            report.message.contains("already in use"),
            "{}",
            report.message
        );
        assert!(
            report.message.contains("previous binding stays active"),
            "{}",
            report.message
        );
        assert_eq!(
            current,
            Some(CurrentBinding {
                choice: DEFAULT_HOTKEY,
                id: 3,
            })
        );
    }

    #[test]
    fn failed_registration_from_none_reports_no_active_hotkey() {
        let f8 = HotkeyChoice::parse("F8").unwrap();
        let mut current = None;
        let mut next_id = || 1;

        let report = apply_register(
            &mut current,
            f8,
            &mut next_id,
            |_, _| Err(HOTKEY_ALREADY_REGISTERED),
            |_| panic!("nothing to unregister"),
        )
        .unwrap_err();
        assert_eq!(report.active, None);
        assert!(
            report.message.contains("No global hotkey is active"),
            "{}",
            report.message
        );
        assert_eq!(current, None);
    }

    #[test]
    fn set_binding_after_shutdown_returns_error_without_blocking() {
        let (command_tx, command_rx) = channel();
        drop(command_rx);
        let handle = HotkeyHandle {
            command_tx,
            wake_event: Arc::new(Event::new()),
        };
        let report = handle.set_binding(DEFAULT_HOTKEY).unwrap_err();
        assert_eq!(report.active, None);
        assert!(
            report.message.contains("no longer running"),
            "{}",
            report.message
        );
    }
}
