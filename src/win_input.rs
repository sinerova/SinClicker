//! Simulated mouse input (`SendInput`) and the pointer check that keeps
//! clicks out of SinClicker's own window.
#![allow(unsafe_code)]

use windows::Win32::Foundation::{GetLastError, SetLastError, NO_ERROR, POINT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, GetWindowThreadProcessId, WindowFromPoint, SM_SWAPBUTTON,
};

/// Returns `true` when the mouse pointer is over a window that belongs to this
/// process.
///
/// A click sent there would press SinClicker's own controls: right after the
/// Start button is clicked with the mouse, the first simulated click would
/// land on that same button (now "Stop") and switch clicking straight off
/// again, and a pointer resting on the CPS arrows would change the rate. The
/// worker skips clicks while this holds. If the position cannot be read (for
/// example while the secure desktop is shown), this returns `false` and the
/// click is attempted, so `SendInput` reports any failure as usual.
pub fn pointer_is_over_own_window() -> bool {
    let mut point = POINT::default();
    if unsafe {
        // SAFETY: writes the cursor position into a local `POINT`.
        GetCursorPos(&mut point)
    }
    .is_err()
    {
        return false;
    }
    let hwnd = unsafe {
        // SAFETY: plain query returning the window under `point`, or null.
        WindowFromPoint(point)
    };
    if hwnd.is_invalid() {
        return false;
    }
    let mut process_id = 0u32;
    unsafe {
        // SAFETY: `hwnd` is non-null and `process_id` is a valid local output.
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));
    }
    process_id == std::process::id()
}

/// The `SendInput` down/up flags that applications receive as a left click.
///
/// The flags name physical buttons. When the user has swapped the mouse
/// buttons in Windows, the physical left button is a right click, so the
/// physical right button has to be sent instead.
fn left_click_flags(buttons_swapped: bool) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    if buttons_swapped {
        (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
    } else {
        (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
    }
}

/// Sends one left click (down + up) at the current pointer position.
///
/// Both events go into a single `SendInput` call so that no other input can
/// come between them. On failure a message for the UI is returned.
pub fn left_mouse_down_up() -> Result<(), String> {
    let buttons_swapped = unsafe {
        // SAFETY: a plain query of a system setting.
        GetSystemMetrics(SM_SWAPBUTTON)
    } != 0;
    let (down, up) = left_click_flags(buttons_swapped);

    unsafe {
        // SAFETY: only writes this thread's last-error slot, so that a stale
        // error from an earlier call is not reported below.
        SetLastError(NO_ERROR);
    }
    let sent = send_input(&[mouse_input(down), mouse_input(up)]);
    if sent == 2 {
        return Ok(());
    }
    let code = unsafe {
        // SAFETY: only reads this thread's last-error slot.
        GetLastError()
    }
    .0;
    if sent == 1 {
        // The press went through without its release: do not leave the button
        // stuck. With nothing sent, a release could end the user's own drag.
        send_input(&[mouse_input(up)]);
    }
    Err(failure_message(sent, code))
}

/// Sends `events` and returns how many Windows accepted.
fn send_input(events: &[INPUT]) -> u32 {
    unsafe {
        // SAFETY: `events` are initialized `INPUT` structs of the given size.
        SendInput(events, core::mem::size_of::<INPUT>() as i32)
    }
}

/// `SendInput` does not say why it refused input, so no cause is asserted.
fn failure_message(sent: u32, code: u32) -> String {
    let error = match code {
        0 => "no error code".to_owned(),
        code => format!("error code {code}"),
    };
    format!(
        "Windows accepted {sent} of 2 click events ({error}). It can refuse simulated input, \
         for example into an app running as administrator."
    )
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swapped_mouse_buttons_still_produce_a_left_click() {
        assert_eq!(
            left_click_flags(false),
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        );
        assert_eq!(
            left_click_flags(true),
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        );
    }

    #[test]
    fn the_failure_message_states_only_what_windows_reported() {
        let denied = failure_message(0, 5);
        assert!(denied.contains("0 of 2"), "{denied}");
        assert!(denied.contains("(error code 5)"), "{denied}");
        let unexplained = failure_message(1, 0);
        assert!(unexplained.contains("1 of 2"), "{unexplained}");
        assert!(unexplained.contains("(no error code)"), "{unexplained}");
    }
}
