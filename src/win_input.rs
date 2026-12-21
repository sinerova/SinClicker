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

/// Number of input events one left-click down/up pair sends.
const CLICK_EVENT_COUNT: u32 = 2;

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
/// Both events are sent in a single `SendInput` call so they reach the input
/// queue together, reducing the chance of a stuck button or interleaving.
///
/// If the call does not report success for *both* events, the button may have
/// been left pressed, so a best-effort left-button **release** is sent before
/// returning `Err(WindowsError)`. Callers must not report a successful click
/// when this returns an error.
pub fn left_mouse_down_up() -> Result<(), WindowsError> {
    let buttons_swapped = unsafe {
        // SAFETY: a plain query of a system setting.
        GetSystemMetrics(SM_SWAPBUTTON)
    } != 0;
    let (down, up) = left_click_flags(buttons_swapped);
    let events = [mouse_input(down), mouse_input(up)];

    // Clear any stale thread error from earlier Win32 calls (such as pointer
    // hit-testing) so `GetLastError` below only reports an error set by
    // `SendInput` itself.
    unsafe {
        // SAFETY: `SetLastError` only writes this thread's last-error slot.
        SetLastError(NO_ERROR);
    }

    // SAFETY: `SendInput` expects a pointer to `cbsize` many `INPUT` structs;
    // we pass the whole slice, whose size equals `size_of::<INPUT>()`.
    let sent = unsafe { SendInput(&events, core::mem::size_of::<INPUT>() as i32) };

    if sent == CLICK_EVENT_COUNT {
        Ok(())
    } else {
        // Read the error *before* any best-effort release below, so the code
        // belongs to the failed click call, not to the release attempt.
        let code = unsafe {
            // SAFETY: `GetLastError` only reads the calling thread's error code.
            GetLastError()
        }
        .0;
        // `SendInput` (per the Windows docs) returns only the number of events
        // it accepted, not *which* events. When `sent == 0`, nothing reached
        // the input stream (so sending an extra `LEFTUP` would be spurious and
        // could release a physically held button). When `sent > 0` (partial),
        // the down event may have been accepted without its matching up, so
        // send a best-effort release to avoid a stuck button.
        let released = (sent > 0).then(|| release_button(up));
        Err(WindowsError {
            code,
            message: format_failure(sent, released, code),
        })
    }
}

/// Best-effort: sends the button **up** event `up` so a down that was already
/// delivered (while its matching up was not) does not leave the button
/// pressed. The result is reported best-effort; it is *not* a signal that a
/// full click succeeded.
fn release_button(up: MOUSE_EVENT_FLAGS) -> bool {
    // SAFETY: same as `left_mouse_down_up`, a single-element `INPUT` slice.
    let sent = unsafe { SendInput(&[mouse_input(up)], core::mem::size_of::<INPUT>() as i32) };
    sent == 1
}

/// Formats the user-facing error string from the accepted-event count, the
/// best-effort release outcome, and the `GetLastError` code recorded after the
/// call (0 when none). Only facts the API established are reported: the
/// number of events accepted and (if any) the last error code. `SendInput`
/// does not say *why* input was refused, so no cause (UIPI or otherwise) is
/// asserted.
fn format_failure(sent: u32, released: Option<bool>, code: u32) -> String {
    let error = if code != 0 {
        format!("last Windows error code {code}")
    } else {
        String::from("no Windows error code recorded")
    };
    let release = match released {
        Some(true) => "a best-effort left-button release was accepted",
        Some(false) => "the best-effort left-button release was not accepted",
        None => "no left-button release was needed",
    };
    format!(
        "SendInput accepted {sent} of {CLICK_EVENT_COUNT} click events ({error}); {release}. \
         The specific cause is not reported by SendInput; Windows may refuse simulated \
         input (for example into a higher-integrity window)."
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

/// A failed `SendInput` result.
#[derive(Debug)]
pub struct WindowsError {
    pub code: u32,
    pub message: String,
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
    fn failure_message_reports_sent_count_and_release_when_no_error_recorded() {
        let message = format_failure(1, Some(true), 0);
        assert!(message.contains("1 of 2"), "{message}");
        assert!(
            message.contains("no Windows error code recorded"),
            "{message}"
        );
        assert!(
            message.contains("best-effort left-button release was accepted"),
            "{message}"
        );
        // Must not assert a specific cause (e.g. UIPI) as the failure reason.
        assert!(!message.contains("UIPI"), "{message}");
    }

    #[test]
    fn failure_message_reports_when_release_not_accepted() {
        let message = format_failure(1, Some(false), 0);
        assert!(message.contains("1 of 2"), "{message}");
        assert!(message.contains("was not accepted"), "{message}");
    }

    #[test]
    fn failure_message_reports_when_zero_events_accepted() {
        let message = format_failure(0, None, 0);
        assert!(message.contains("0 of 2"), "{message}");
        assert!(
            message.contains("no left-button release was needed"),
            "{message}"
        );
    }

    #[test]
    fn failure_message_includes_error_code_when_recorded() {
        let message = format_failure(1, Some(true), 5);
        assert!(message.contains("last Windows error code 5"), "{message}");
        assert!(
            !message.contains("no Windows error code recorded"),
            "{message}"
        );
    }
}
