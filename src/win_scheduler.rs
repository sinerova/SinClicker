//! Windows wait backend for the click scheduler: blocks the worker until the
//! next click deadline or a command, without busy-waiting and without changing
//! the system-wide timer resolution.
//!
//! Click *timing* is pure and lives in [`crate::clicker`]; this module only
//! decides when control returns to the worker. The worker never relies on *why*
//! it woke: after every wait it drains the command channel and checks its
//! deadline against [`WakeSource::now_micros`]. A coalesced signal or an early
//! wake can therefore neither drop a command nor cause an early click.
#![allow(unsafe_code)]

use std::sync::Arc;
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForMultipleObjects,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

use crate::win_event::Event;

/// Owns the high-resolution waitable timer and the command event the worker
/// waits on. An ordinary timed wait is quantized to the system timer tick and
/// tops out near 60 clicks per second.
pub struct WakeSource {
    command_event: Arc<Event>,
    timer: HANDLE,
    /// Epoch of the monotonic deadline clock (see [`Self::now_micros`]).
    epoch: Instant,
}

// SAFETY: the only non-`Send` field is the timer `HANDLE`, a kernel object
// with no thread affinity. It is created on the UI thread and moved into the
// worker thread, which is then the only thread that uses or closes it.
unsafe impl Send for WakeSource {}

impl WakeSource {
    /// Panics when Windows cannot create the timer: every supported Windows
    /// version has it, so that is an allocation failure at startup.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let timer = unsafe {
            // SAFETY: null attributes and a null name create a plain,
            // anonymous, non-inheritable, auto-reset timer.
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .unwrap_or_else(|error| panic!("failed to create the click timer: {error:?}"));
        WakeSource {
            command_event: Arc::new(Event::new()),
            timer,
            epoch: Instant::now(),
        }
    }

    /// The command event, for the worker handle to signal it.
    pub fn command_event(&self) -> Arc<Event> {
        Arc::clone(&self.command_event)
    }

    /// Blocks until a command is signalled or, when given, `delay_micros` have
    /// passed.
    pub fn wait(&self, delay_micros: Option<u64>) {
        let handles = [self.command_event.raw(), self.timer];
        let handles = match delay_micros {
            Some(delay) => {
                self.arm_timer(delay);
                &handles[..]
            }
            // The timer may still be armed from an earlier wait; leaving it
            // out keeps the idle worker asleep.
            None => &handles[..1],
        };
        let status = unsafe {
            // SAFETY: both handles are owned by `self` and live for the wait.
            WaitForMultipleObjects(handles, false, INFINITE)
        };
        assert!(status != WAIT_FAILED, "the click-scheduler wait failed");
    }

    /// Arms the one-shot timer, replacing any earlier deadline and signal.
    fn arm_timer(&self, delay_micros: u64) {
        // Negative means relative, in units of 100 ns.
        let due = -(delay_micros as i64) * 10;
        unsafe {
            // SAFETY: `self.timer` is live, and `due` outlives the call; period
            // 0 means one-shot, and there is no completion routine.
            SetWaitableTimer(self.timer, &due, 0, None, None, false)
        }
        .expect("the click timer could not be set");
    }

    /// The scheduler's monotonic clock: microseconds since this backend was
    /// created. `Instant` uses `QueryPerformanceCounter`; `GetTickCount64`
    /// would only advance once per system timer tick.
    pub fn now_micros(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}

impl Drop for WakeSource {
    fn drop(&mut self) {
        let _ = unsafe {
            // SAFETY: the timer is owned by this object and closed only here.
            CloseHandle(self.timer)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_timed_wait_ends_at_its_deadline() {
        let src = WakeSource::new();
        let started = Instant::now();
        src.wait(Some(150_000));
        let elapsed = started.elapsed().as_millis();
        assert!((140..=1_000).contains(&elapsed), "took {elapsed} ms");
    }

    /// Runs `wait` on another thread, signals a command after 60 ms, and
    /// asserts that it was the signal that ended the wait.
    fn assert_ended_by_command(src: WakeSource, delay_micros: Option<u64>) {
        let command = src.command_event();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            src.wait(delay_micros);
            started.elapsed().as_millis()
        });
        std::thread::sleep(Duration::from_millis(60));
        command.signal();
        let elapsed = waiter.join().unwrap();
        assert!((55..=560).contains(&elapsed), "took {elapsed} ms");
    }

    #[test]
    fn a_command_ends_a_long_wait_promptly() {
        assert_ended_by_command(WakeSource::new(), Some(2_000_000));
    }

    #[test]
    fn an_idle_wait_ignores_a_timer_that_is_still_armed() {
        let src = WakeSource::new();
        src.command_event().signal();
        src.wait(Some(20_000)); // ends at once, leaving the 20 ms timer armed
        assert_ended_by_command(src, None);
    }

    /// Measures the real wake mechanism at the shortest supported interval,
    /// 2 ms (500 CPS), without sending any input. The 90% floor leaves room
    /// for a busy machine.
    #[test]
    fn the_wait_backend_meets_most_of_a_500cps_interval() {
        const WINDOW_US: u64 = 1_000_000;
        const INTERVAL_US: u64 = 2_000;
        let src = WakeSource::new();
        let mut next_due = 0;
        let mut cycles = 0u32;
        loop {
            let now = src.now_micros();
            if now >= WINDOW_US {
                break;
            }
            if now >= next_due {
                cycles += 1;
                // Skip lapsed deadlines instead of catching up in a burst.
                next_due = (now / INTERVAL_US + 1) * INTERVAL_US;
            } else {
                src.wait(Some(next_due - now));
            }
        }
        assert!(cycles >= 450, "only {cycles} wakes in one second");
    }
}
