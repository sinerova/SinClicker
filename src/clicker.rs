//! The click scheduler: pure, testable click cadence (deadlines) plus the worker
//! thread that actually sends clicks and services commands.
//!
//! The timing here is *pure* — no Windows, no I/O — so it can be unit-tested
//! without ever sending input. The Windows wake mechanism (the thing that blocks
//! until a deadline or a command) lives in [`crate::win_scheduler::WakeSource`]
//! and is driven by the worker.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use crate::settings::HotkeyChoice;
use crate::win_event::Event;
use crate::win_hotkey::hotkey_is_held;
use crate::win_input::{left_mouse_down_up, pointer_is_over_own_window, WindowsError};
use crate::win_scheduler::{Wake, WakeSource, IDLE_WAIT_MICROS};

pub const MIN_CPS: i32 = 1;
pub const MAX_CPS: i32 = 500;
pub const DEFAULT_CPS: i32 = 10;

/// How often the worker checks whether the hotkey that started clicking has
/// been released. Windows reports a hotkey press but not its release.
const RELEASE_CHECK_MICROS: u64 = 5_000;

/// Clamps an arbitrary CPS value into the supported 1..=500 range.
///
/// This enforces the spec range in Rust even though the UI SpinBox already
/// restricts it.
pub fn validate_cps(cps: i32) -> i32 {
    // MIN_CPS (1) < MAX_CPS (500), so clamp cannot panic.
    cps.clamp(MIN_CPS, MAX_CPS)
}

/// Microsecond interval between clicks for a CPS value (clamped into range):
/// 1 CPS waits 1 s, 500 CPS waits 2 ms. The deadline math works in whole
/// microseconds, so `cps * interval` equals one second within integer
/// rounding.
pub fn click_interval_micros(cps: i32) -> u64 {
    1_000_000 / validate_cps(cps) as u64
}

/// The target interval per click for a CPS value, as a display string in
/// milliseconds: `1000/CPS`, clamped into the supported range and rounded to
/// one decimal place (`3 CPS` -> `333.3 ms`, `16 CPS` -> `62.5 ms`,
/// `160 CPS` -> `6.3 ms`). Values that round to a whole number of
/// milliseconds are shown without a decimal point (`500 CPS` -> `2 ms`,
/// `167 CPS` -> `6 ms`).
pub fn target_interval_display(cps: i32) -> String {
    let cps = validate_cps(cps) as u64;
    // The interval in tenths of a millisecond, rounded half-up:
    // `round(10000/cps) = (20000 + cps) / (2 * cps)` in integer math.
    let tenths = (20_000 + cps) / (2 * cps);
    if tenths.is_multiple_of(10) {
        format!("{} ms", tenths / 10)
    } else {
        format!("{}.{} ms", tenths / 10, tenths % 10)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Start,
    Stop,
    /// The global hotkey was pressed: stop when running, otherwise start once
    /// the hotkey is released.
    Toggle(HotkeyChoice),
    SetCps(i32),
    Quit,
}

/// State reports emitted by the worker back toward the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    Started,
    Stopped,
    Error(String),
}

/// A cheap, cloneable command sender for the click-scheduler worker.
///
/// Command sending is intentionally fire-and-forget: if the worker has already
/// exited (the application is shutting down) the send fails silently. Each send
/// also signals the worker's command event so the worker wakes promptly,
/// even if it is blocked in a long wait.
#[derive(Clone)]
pub struct WorkerHandle {
    tx: Sender<Command>,
    command_event: Arc<Event>,
}

impl WorkerHandle {
    fn send(&self, command: Command) {
        if self.tx.send(command).is_err() {
            // The worker thread is gone (the application is shutting down).
            return;
        }
        // Wake the worker promptly; the channel only carries the payload.
        self.command_event.signal();
    }

    /// Starts clicking. Starting while already running is ignored.
    pub fn start(&self) {
        self.send(Command::Start);
    }

    /// Stops clicking. Stopping while already stopped is ignored.
    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    /// Toggles clicking on/off for a press of the global `hotkey`. The running
    /// state lives on the worker thread, so the toggle is authoritative there;
    /// the UI is synced from the `Started`/`Stopped` reports the worker emits
    /// as a result.
    ///
    /// When this starts clicking, the first click waits until `hotkey` is
    /// released, so that applications do not see Ctrl+Alt+click.
    pub fn toggle(&self, hotkey: HotkeyChoice) {
        self.send(Command::Toggle(hotkey));
    }

    /// Updates the click rate. Takes effect on the next scheduled click when
    /// the worker is running; otherwise it is stored for the next start.
    pub fn set_cps(&self, cps: i32) {
        self.send(Command::SetCps(validate_cps(cps)));
    }

    /// Asks the worker to stop and terminate. Every later command is ignored.
    pub fn quit(&self) {
        self.send(Command::Quit);
    }
}

/// Owns the click-scheduler worker thread.
///
/// The worker runs on its own thread and sends left-click down/up pairs with
/// `SendInput` at the current pointer position. It blocks (never busy-waits)
/// on a waitable timer until the next click deadline, and a command event wakes
/// it promptly for `Start`/`Stop`/`SetCps`/`Quit`. State changes are reported
/// through the `report` closure given to [`Worker::spawn`].
pub struct Worker {
    handle: WorkerHandle,
    thread: JoinHandle<()>,
}

impl Worker {
    /// Spawns the worker with `default_cps` (clamped into range). The
    /// `report` closure is invoked on the worker thread whenever a state
    /// change occurs (`Started`, `Stopped`, or `Error`). It is `Send +
    /// 'static` because it moves to the worker thread.
    pub fn spawn(default_cps: i32, report: impl Fn(WorkerEvent) + Send + 'static) -> Worker {
        let (tx, rx) = channel();
        // The wake backend is created here (kernel objects have no thread
        // affinity) and moved into the worker thread, which owns it from then
        // on. The handle shares its command event to wake the worker.
        let source = WakeSource::new();
        let handle = WorkerHandle {
            tx,
            command_event: source.command_event(),
        };
        let thread = std::thread::Builder::new()
            .name("sinclicker-worker".to_owned())
            .spawn(move || worker_loop(source, rx, report, default_cps, send_click, hotkey_is_held))
            .expect("failed to spawn the click-scheduler worker thread");
        Worker { handle, thread }
    }

    pub fn handle(&self) -> &WorkerHandle {
        &self.handle
    }

    /// Stops clicking, requests termination, and joins the worker thread.
    /// Joining is the practical way to guarantee the worker fully stops before
    /// the application exits. Consuming `self` is intentional: the worker is
    /// never restarted.
    pub fn shutdown(self) {
        self.handle.quit();
        if let Err(error) = self.thread.join() {
            eprintln!("failed to join the click worker thread: {error:?}");
        }
    }
}

/// The production click: one left click at the pointer, unless the pointer is
/// over SinClicker's own window (see [`pointer_is_over_own_window`]), in which
/// case the click is skipped and the schedule simply moves on.
fn send_click() -> Result<(), WindowsError> {
    if pointer_is_over_own_window() {
        return Ok(());
    }
    left_mouse_down_up()
}

/// Runs on the worker thread: clicks at the current CPS when running and
/// services `Start`/`Stop`/`Toggle`/`SetCps`/`Quit` commands.
///
/// Each cycle either fires a due click and then blocks, or blocks directly.
/// Blocking uses the wake backend ([`WakeSource`]), which returns on the click
/// deadline, on a command signal (Stop/Toggle/SetCps/Quit always arrive with a
/// signal, so they wake promptly), or on a wait error. Commands are drained
/// (non-blocking, fully) after every wake, so no command is ever lost even
/// though the auto-reset event may coalesce signals.
fn worker_loop(
    mut wake: WakeSource,
    command_rx: Receiver<Command>,
    report: impl Fn(WorkerEvent),
    default_cps: i32,
    mut send_click: impl FnMut() -> Result<(), WindowsError>,
    is_held: impl Fn(HotkeyChoice) -> bool,
) {
    let mut scheduler = ClickScheduler::new(default_cps);
    // The hotkey that started clicking, until it has been released.
    let mut held_hotkey: Option<HotkeyChoice> = None;

    loop {
        // Always drain pending commands before firing a due click or blocking,
        // so Stop/Toggle/SetCps/Quit are never starved even if `send_click()`
        // takes longer than the click interval.
        let now = wake.now_micros();
        if drain_commands(&command_rx, &mut scheduler, &mut held_hotkey, now, &report) {
            break;
        }

        if !scheduler.is_running() {
            // Stopped: block on the command event alone so the worker does not
            // wake periodically while idle.
            if let Wake::Failed(error) = wake.wait_idle() {
                report(WorkerEvent::Error(error));
                break;
            }
            continue;
        }

        // The first click stays due while the hotkey is held, so it fires as
        // soon as the hotkey is released.
        held_hotkey = held_hotkey.filter(|hotkey| is_held(*hotkey));
        let wait = match held_hotkey {
            Some(_) => RELEASE_CHECK_MICROS,
            None => scheduler.wait_us(now),
        };
        if wait == 0 {
            // A click is due now.
            if let Err(error) = send_click() {
                // Never report a failed click: stop clicking and surface the
                // failure. The worker stays alive so a later Start works once
                // input is accepted again, instead of being silently ignored.
                scheduler.stop();
                report(WorkerEvent::Error(error.message));
                continue;
            }
            // Advance against the post-click clock: when `send_click()` stays
            // within the interval, the deadline remains anchored to the
            // schedule (drift-free); if it overran the interval, the next
            // deadline rolls forward one interval instead of bursting.
            scheduler.advance(wake.now_micros());
            continue;
        }

        // Not due yet: block until the next deadline or a command.
        if let Wake::Failed(error) = wake.wait_for(wait) {
            // A wait failure ends the worker with a report; it must not spin
            // trying to recover.
            report(WorkerEvent::Error(error));
            break;
        }
    }
}

/// Drains the command channel, applying each command. Returns `true` when a
/// `Quit` was among them (the worker should exit), `false` otherwise.
fn drain_commands(
    command_rx: &Receiver<Command>,
    scheduler: &mut ClickScheduler,
    held_hotkey: &mut Option<HotkeyChoice>,
    now: u64,
    report: &impl Fn(WorkerEvent),
) -> bool {
    while let Ok(command) = command_rx.try_recv() {
        let (run, hotkey) = match command {
            Command::Start => (true, None),
            Command::Stop => (false, None),
            Command::Toggle(hotkey) => (!scheduler.is_running(), Some(hotkey)),
            Command::SetCps(value) => {
                scheduler.set_cps(value, now);
                continue;
            }
            Command::Quit => {
                scheduler.stop();
                return true;
            }
        };
        // Starting while running (or stopping while stopped) is ignored.
        if run != scheduler.is_running() {
            if run {
                scheduler.start(now);
                *held_hotkey = hotkey;
                report(WorkerEvent::Started);
            } else {
                scheduler.stop();
                report(WorkerEvent::Stopped);
            }
        }
    }
    false
}

/// The pure, testable cadence core.
///
/// It keeps an absolute rolling deadline (in monotonic microseconds) so that:
/// - the click rate does not drift from re-anchoring on jittery "now" values,
/// - a missed deadline (e.g. the machine was suspended) is not replayed as a
///   burst of catch-up clicks,
/// - a CPS change applies from the next click without a restart, moving a
///   pending deadline earlier when the new interval is shorter.
///
/// It is running exactly when a deadline is armed.
#[derive(Debug, Clone)]
pub struct ClickScheduler {
    interval_us: u64,
    next_deadline_us: Option<u64>,
}

impl ClickScheduler {
    /// Builds a scheduler for `cps` (clamped into range). Nothing is running
    /// until [`start`](Self::start) arms the first deadline.
    pub fn new(cps: i32) -> Self {
        ClickScheduler {
            interval_us: click_interval_micros(cps),
            next_deadline_us: None,
        }
    }

    /// Whether clicking is on.
    pub fn is_running(&self) -> bool {
        self.next_deadline_us.is_some()
    }

    /// The armed next-click deadline, in monotonic microseconds (`None` when
    /// not running).
    pub fn next_deadline_us(&self) -> Option<u64> {
        self.next_deadline_us
    }

    /// Arms the first deadline for a start/transition to running. The deadline
    /// is exactly `now`, so the next [`wait_us`](Self::wait_us) is `0`: the
    /// first click fires immediately on start.
    pub fn start(&mut self, now: u64) {
        self.next_deadline_us = Some(now);
    }

    /// Clears the deadline on a transition to stopped.
    pub fn stop(&mut self) {
        self.next_deadline_us = None;
    }

    /// Updates the interval for `cps` (clamped). When running, the pending
    /// deadline is pulled forward to `now + new interval` only when that is
    /// earlier than the deadline already armed, so a rate increase applies
    /// within one new interval; a rate decrease (or a change that would
    /// *delay* the next click) keeps the pending deadline and the new interval
    /// then applies from [`advance`](Self::advance) onward. A click that is
    /// already due stays due.
    pub fn set_cps(&mut self, cps: i32, now: u64) {
        let interval = click_interval_micros(cps);
        self.interval_us = interval;
        if let Some(pending) = self.next_deadline_us.as_mut() {
            *pending = (*pending).min(now.saturating_add(interval));
        }
    }

    /// True when running and a click deadline has already arrived.
    pub fn is_due(&self, now: u64) -> bool {
        matches!(self.next_deadline_us, Some(d) if now >= d)
    }

    /// How long, in microseconds, to wait before the next click: `0` when a
    /// click is due immediately, the remaining time to the deadline otherwise,
    /// and the idle wait when not running.
    pub fn wait_us(&self, now: u64) -> u64 {
        match self.next_deadline_us {
            None => IDLE_WAIT_MICROS,
            Some(d) if now >= d => 0,
            Some(d) => d.saturating_sub(now),
        }
    }

    /// Advances the deadline after a click fired at `now`. When the schedule is
    /// kept (this machine was not suspended), the next deadline is exactly one
    /// interval after the *scheduled* deadline — the schedule is not reset to
    /// `now`, so per-click jitter does not accumulate into drift. When the
    /// scheduled next deadline already lies in the past (a missed window), it
    /// is set one interval after `now`: one catch-up click at most, never a
    /// burst.
    pub fn advance(&mut self, now: u64) {
        let d = self.next_deadline_us.take().unwrap_or(now);
        let scheduled = d.saturating_add(self.interval_us);
        let next = if scheduled > now {
            scheduled
        } else {
            now.saturating_add(self.interval_us)
        };
        self.next_deadline_us = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::DEFAULT_HOTKEY;
    use std::time::Duration;

    /// The hotkey is released by the time the worker looks.
    fn released(_: HotkeyChoice) -> bool {
        false
    }

    #[test]
    fn cps_range_and_clamping() {
        assert_eq!(MIN_CPS, 1);
        assert_eq!(MAX_CPS, 500);
        assert_eq!(DEFAULT_CPS, 10);

        for cps in [1, 2, 10, 50, 99, 100, 250, 499, 500] {
            assert_eq!(validate_cps(cps), cps);
        }
        for low in [i32::MIN, -7, -1, 0] {
            assert_eq!(validate_cps(low), MIN_CPS);
            assert_eq!(click_interval_micros(low), click_interval_micros(MIN_CPS));
        }
        for high in [501, 10_000, i32::MAX] {
            assert_eq!(validate_cps(high), MAX_CPS);
            assert_eq!(click_interval_micros(high), click_interval_micros(MAX_CPS));
        }
        assert_eq!(click_interval_micros(DEFAULT_CPS), 100_000);
    }

    #[test]
    fn interval_microseconds_are_inverse_of_cps() {
        // `click_interval_micros` floors `1_000_000 / cps`, so the product
        // `micro * cps` is within `cps - 1` of one second (never above it).
        for cps in 1..=500i32 {
            let micro = click_interval_micros(cps);
            let under_one_second = micro * cps as u64 <= 1_000_000;
            assert!(
                under_one_second && micro * cps as u64 >= 1_000_000 - (cps as u64 - 1),
                "cps {cps}: {micro} µs is not ~1s"
            );
        }
        assert_eq!(click_interval_micros(500), 2_000);
        assert_eq!(click_interval_micros(100), 10_000);
        assert_eq!(click_interval_micros(1), 1_000_000);
        assert_eq!(click_interval_micros(3), 333_333); // floor, never up
    }

    #[test]
    fn target_interval_display_shows_milliseconds_per_click() {
        assert_eq!(target_interval_display(1), "1000 ms");
        assert_eq!(target_interval_display(3), "333.3 ms");
        assert_eq!(target_interval_display(7), "142.9 ms");
        assert_eq!(target_interval_display(10), "100 ms");
        assert_eq!(target_interval_display(16), "62.5 ms");
        assert_eq!(target_interval_display(25), "40 ms");
        assert_eq!(target_interval_display(30), "33.3 ms");
        assert_eq!(target_interval_display(100), "10 ms");
        assert_eq!(target_interval_display(160), "6.3 ms"); // exact half, rounded up
        assert_eq!(target_interval_display(167), "6 ms"); // rounds to a whole ms
        assert_eq!(target_interval_display(250), "4 ms");
        assert_eq!(target_interval_display(500), "2 ms");
    }

    #[test]
    fn target_interval_display_clamps_out_of_range_cps() {
        assert_eq!(target_interval_display(0), target_interval_display(1));
        assert_eq!(target_interval_display(-5), "1000 ms");
        assert_eq!(target_interval_display(501), target_interval_display(500));
        assert_eq!(target_interval_display(10_000), "2 ms");
    }

    #[test]
    fn target_interval_display_matches_the_true_interval_for_every_cps() {
        // The display must equal the true 1000/cps value rounded to one
        // decimal place. The reference is computed independently with IEEE
        // doubles: the only exact halves (where `10000/cps = k + 1/2`) are
        // exactly representable, and no other value lies close enough to a
        // rounding boundary for double error to matter at cps <= 500.
        for cps in 1..=500i32 {
            let tenths = (10_000.0 / cps as f64).round() as u64;
            let expected = if tenths.is_multiple_of(10) {
                format!("{} ms", tenths / 10)
            } else {
                format!("{}.{} ms", tenths / 10, tenths % 10)
            };
            assert_eq!(target_interval_display(cps), expected, "for cps {cps}");
        }
    }

    fn simulate(cps: i32, duration_us: u64) -> usize {
        // A faithful but click-free simulation of the worker loop: it wakes the
        // same way the worker does (immediately when a click is due, otherwise
        // at the next deadline) and counts clicks, without ever calling
        // `SendInput`.
        let mut sched = ClickScheduler::new(cps);
        sched.start(0);
        let mut t = 0;
        let mut clicks = 0usize;
        loop {
            let wait = sched.wait_us(t);
            if wait == 0 {
                clicks += 1;
                sched.advance(t);
                if t >= duration_us {
                    break;
                }
            } else {
                t = t.saturating_add(wait);
                if t >= duration_us {
                    break;
                }
            }
        }
        clicks
    }

    #[test]
    fn scheduler_holds_target_rate_across_cps_range() {
        assert_eq!(simulate(1, 3_500_000), 4);
        assert_eq!(simulate(100, 1_000_000), 100);
        assert_eq!(simulate(500, 1_000_000), 500);
    }

    #[test]
    fn missed_deadlines_do_not_burst() {
        let mut sched = ClickScheduler::new(100);
        sched.start(0);
        assert_eq!(sched.wait_us(0), 0);
        sched.advance(0);
        // The machine goes away for 200 ms: the 10 ms deadline is long past.
        // Exactly one click fires at the return, and no catch-up burst.
        assert_eq!(sched.wait_us(200_000), 0, "the overdue click is due");
        sched.advance(200_000);
        assert_eq!(
            sched.next_deadline_us(),
            Some(200_000 + 10_000),
            "the deadline rolls to now+interval, not the old schedule"
        );
        assert_ne!(sched.wait_us(200_000 + 5_000), 0);
    }

    #[test]
    fn cps_increase_applies_within_one_new_interval() {
        let mut sched = ClickScheduler::new(10); // 100 ms interval
        sched.start(0);
        sched.advance(0); // click at 0, next deadline 100_000
        assert_eq!(sched.next_deadline_us(), Some(100_000));
        // The user bumps to 100 CPS at t = 20 ms (mid-old-interval). The next
        // wait must be the new 10 ms, not the stale ~80 ms.
        sched.set_cps(100, 20_000);
        assert_eq!(sched.next_deadline_us(), Some(30_000));
        assert_eq!(sched.wait_us(20_000), 10_000);
        // Clicking resumes at 100 CPS from there: the next click at 30 ms is
        // within one new (10 ms) interval of the change at 20 ms.
        sched.advance(30_000);
        assert_eq!(sched.next_deadline_us(), Some(40_000));
    }

    #[test]
    fn cps_decrease_keeps_the_pending_deadline_then_uses_the_new_interval() {
        let mut sched = ClickScheduler::new(100); // 10 ms interval
        sched.start(0);
        sched.advance(0); // next deadline 10_000
                          // Slow down to 1 CPS at t = 2 ms: the pending 8 ms click is kept (a
                          // slower rate must not be delayed further), then 1 s applies.
        sched.set_cps(1, 2_000);
        assert_eq!(sched.next_deadline_us(), Some(10_000));
        assert_eq!(sched.wait_us(2_000), 8_000);
        // After that click at t = 10_000, the interval is one second.
        sched.advance(10_000);
        assert_eq!(sched.next_deadline_us(), Some(10_000 + 1_000_000));
    }

    #[test]
    fn a_cps_change_does_not_postpone_a_click_that_is_already_due() {
        let mut sched = ClickScheduler::new(1);
        sched.start(0);
        sched.advance(0); // next deadline 1_000_000
        sched.set_cps(2, 1_000_000);
        assert_eq!(sched.wait_us(1_000_000), 0);
        // Still a single click, then the new interval: no burst.
        sched.advance(1_000_000);
        assert_eq!(sched.next_deadline_us(), Some(1_500_000));
    }

    #[test]
    fn stopping_clears_the_deadline_and_restarting_clicks_immediately() {
        let mut sched = ClickScheduler::new(100);
        sched.start(0);
        sched.advance(0);
        assert_ne!(sched.next_deadline_us(), None);
        sched.stop();
        assert_eq!(sched.next_deadline_us(), None);
        assert_eq!(sched.wait_us(5_000), IDLE_WAIT_MICROS);
        // A CPS change while stopped must not arm a deadline.
        sched.set_cps(50, 5_000);
        assert_eq!(sched.next_deadline_us(), None);
        // Restart: click immediately, then the (1 s / 50 = 20 ms) interval.
        sched.start(5_000);
        assert!(sched.is_due(5_000));
        assert_eq!(sched.wait_us(5_000), 0);
        sched.advance(5_000);
        assert_eq!(sched.next_deadline_us(), Some(5_000 + 20_000));
    }

    #[test]
    fn the_schedule_does_not_drift_over_many_cycles() {
        // With zero jitter, the k-th click is exactly at k intervals.
        let mut sched = ClickScheduler::new(100);
        sched.start(0);
        let mut t = 0u64;
        for k in 1..=1000 {
            assert_eq!(sched.wait_us(t), 0, "click {k} due at t={t}");
            sched.advance(t);
            let expected = (k as u64) * 10_000;
            assert_eq!(
                sched.next_deadline_us(),
                Some(expected),
                "click {k}: schedule drifted (deadline {:?}, expected {expected})",
                sched.next_deadline_us()
            );
            t = expected;
        }
    }

    #[test]
    fn a_small_constant_jitter_does_not_accumulate() {
        // Every wake is 300 µs late (constant jitter). The deadline stays
        // anchored to the schedule, so after many cycles the accumulated error
        // is bounded (one jitter), not k*jitter.
        let mut sched = ClickScheduler::new(100);
        sched.start(0);
        let jitter = 300u64;
        let mut last_click_t = 0u64;
        for k in 1..=500 {
            // Woke 300 µs after the scheduled deadline.
            let t = (k as u64 - 1) * 10_000 + jitter;
            assert!(sched.is_due(t));
            sched.advance(t);
            last_click_t = t;
        }
        // The final deadline must be within one interval of the ideal
        // position, not off by 499*jitter.
        let ideal = 500 * 10_000;
        let deadline = sched.next_deadline_us().expect("armed deadline");
        assert!(
            deadline.abs_diff(ideal) <= 10_000,
            "deadline {deadline} drifted from ideal {ideal}"
        );
        assert!(last_click_t < ideal + 10_000);
    }

    #[test]
    fn a_failed_click_stops_clicking_but_the_worker_accepts_a_later_start() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::{Arc, Mutex};

        let source = WakeSource::new();
        let (tx, rx) = channel();
        let handle = WorkerHandle {
            tx,
            command_event: source.command_event(),
        };
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls = Arc::new(AtomicU32::new(0));
        let thread = {
            let events = events.clone();
            let calls = calls.clone();
            std::thread::spawn(move || {
                worker_loop(
                    source,
                    rx,
                    move |e| events.lock().unwrap().push(format!("{e:?}")),
                    1,
                    // Mock sender: the first click fails, later ones succeed.
                    // No real input is ever sent.
                    move || {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            Err(WindowsError {
                                code: 5,
                                message: "mock failure".to_owned(),
                            })
                        } else {
                            Ok(())
                        }
                    },
                    released,
                )
            })
        };
        let wait_for = |needle: &str, count: usize| {
            for _ in 0..200 {
                if events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.contains(needle))
                    .count()
                    >= count
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!(
                "timed out waiting for {needle}: {:?}",
                events.lock().unwrap()
            );
        };
        handle.start();
        wait_for("Error", 1);
        // Still alive: a second Start is honoured (first click is immediate).
        handle.start();
        wait_for("Started", 2);
        assert!(calls.load(Ordering::SeqCst) >= 2);
        handle.stop();
        handle.quit();
        thread.join().unwrap();
    }

    #[test]
    fn slow_clicks_do_not_starve_stop_or_quit() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let source = WakeSource::new();
        let (tx, rx) = channel();
        let handle = WorkerHandle {
            tx,
            command_event: source.command_event(),
        };
        let calls = Arc::new(AtomicU32::new(0));
        let thread = {
            let calls = calls.clone();
            std::thread::spawn(move || {
                worker_loop(
                    source,
                    rx,
                    |_| {},
                    MAX_CPS, // 2 ms interval
                    // Each click takes 10 ms (> 2 ms interval); commands must
                    // still be serviced rather than starved.
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(10));
                        Ok(())
                    },
                    released,
                )
            })
        };
        handle.start();
        for _ in 0..100 {
            if calls.load(Ordering::SeqCst) >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(calls.load(Ordering::SeqCst) >= 2);
        let quit_at = std::time::Instant::now();
        handle.quit();
        thread.join().unwrap();
        assert!(
            quit_at.elapsed() < Duration::from_millis(500),
            "Quit must not be starved by slow clicks"
        );
    }

    #[test]
    fn drain_commands_handles_transitions_idempotency_cps_and_quit() {
        use std::cell::RefCell;

        let (tx, rx) = channel();
        let mut sched = ClickScheduler::new(10); // 100 ms interval
        let mut held = None;
        let events = RefCell::new(Vec::<WorkerEvent>::new());
        let report = |event: WorkerEvent| events.borrow_mut().push(event);

        // Stop while already stopped is a no-op; Start transitions once; a
        // duplicate Start while running emits nothing extra.
        tx.send(Command::Stop).unwrap();
        tx.send(Command::Start).unwrap();
        tx.send(Command::Start).unwrap();
        assert!(!drain_commands(&rx, &mut sched, &mut held, 1_000, &report));
        assert!(sched.is_running());
        assert_eq!(sched.next_deadline_us(), Some(1_000));
        assert_eq!(*events.borrow(), [WorkerEvent::Started]);

        // SetCps while running pulls a long pending deadline earlier.
        sched.advance(1_000); // next deadline 101_000
        tx.send(Command::SetCps(100)).unwrap(); // 10 ms interval
        assert!(!drain_commands(&rx, &mut sched, &mut held, 11_000, &report));
        assert_eq!(sched.next_deadline_us(), Some(21_000));

        // Toggle flips running -> stopped (duplicate Stop ignored) -> started.
        tx.send(Command::Toggle(DEFAULT_HOTKEY)).unwrap();
        tx.send(Command::Stop).unwrap();
        assert!(!drain_commands(&rx, &mut sched, &mut held, 24_000, &report));
        assert_eq!(held, None);
        tx.send(Command::Toggle(DEFAULT_HOTKEY)).unwrap();
        assert!(!drain_commands(&rx, &mut sched, &mut held, 25_000, &report));
        assert!(sched.is_running());
        assert_eq!(
            *events.borrow(),
            [
                WorkerEvent::Started,
                WorkerEvent::Stopped,
                WorkerEvent::Started,
            ]
        );

        // Quit stops clicking, signals exit, and skips any trailing commands.
        tx.send(Command::Quit).unwrap();
        tx.send(Command::Start).unwrap();
        assert!(drain_commands(&rx, &mut sched, &mut held, 30_000, &report));
        assert!(!sched.is_running());
        assert_eq!(events.borrow().len(), 3);
    }

    #[test]
    fn worker_handles_toggle_idempotent_commands_and_live_cps_updates() {
        let source = WakeSource::new();
        let (cmd_tx, cmd_rx) = channel();
        let handle = WorkerHandle {
            tx: cmd_tx,
            command_event: source.command_event(),
        };
        let (event_tx, event_rx) = channel();
        let (click_tx, click_rx) = channel();
        let thread = std::thread::spawn(move || {
            worker_loop(
                source,
                cmd_rx,
                move |e| {
                    let _ = event_tx.send(e);
                },
                1, // 1 s interval so live SetCps speedup is unambiguous
                move || {
                    let _ = click_tx.send(());
                    Ok(())
                },
                released,
            )
        });

        let timeout = Duration::from_secs(2);

        // Toggle starts clicking and fires the first click immediately.
        handle.toggle(DEFAULT_HOTKEY);
        assert_eq!(event_rx.recv_timeout(timeout), Ok(WorkerEvent::Started));
        assert_eq!(click_rx.recv_timeout(timeout), Ok(()));

        // Redundant Start must not emit a duplicate Started event; bumping CPS
        // from 1 to MAX_CPS while waiting on the 1 s deadline must wake
        // promptly and fire another click well under 1 s.
        handle.start();
        let bumped_at = std::time::Instant::now();
        handle.set_cps(MAX_CPS);
        assert_eq!(click_rx.recv_timeout(timeout), Ok(()));
        assert!(
            bumped_at.elapsed() < Duration::from_millis(500),
            "live SetCps increase should wake a 1 s wait promptly"
        );

        // Toggle stops clicking (the very next event is Stopped, proving the
        // redundant Start above emitted nothing).
        handle.toggle(DEFAULT_HOTKEY);
        assert_eq!(event_rx.recv_timeout(timeout), Ok(WorkerEvent::Stopped));

        // Redundant Stop while stopped emits nothing; Quit exits cleanly.
        handle.stop();
        handle.quit();
        thread.join().unwrap();
        assert!(
            event_rx.try_recv().is_err(),
            "no stray events should follow Stopped + Quit"
        );

        // Sending after worker exit is a silent no-op.
        handle.start();
        handle.toggle(DEFAULT_HOTKEY);
    }

    #[test]
    fn a_hotkey_start_clicks_only_once_the_hotkey_is_released() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let source = WakeSource::new();
        let (tx, rx) = channel();
        let handle = WorkerHandle {
            tx,
            command_event: source.command_event(),
        };
        let held = Arc::new(AtomicBool::new(true));
        let (event_tx, event_rx) = channel();
        let (click_tx, click_rx) = channel();
        let thread = {
            let held = Arc::clone(&held);
            std::thread::spawn(move || {
                worker_loop(
                    source,
                    rx,
                    move |e| event_tx.send(e).unwrap(),
                    1, // a skipped first click would only be retried after 1 s
                    move || {
                        click_tx.send(()).unwrap();
                        Ok(())
                    },
                    move |_| held.load(Ordering::SeqCst),
                )
            })
        };
        let timeout = Duration::from_secs(2);
        let settle = Duration::from_millis(60);

        // Held: running, but nothing is clicked. Pressing it again stops.
        handle.toggle(DEFAULT_HOTKEY);
        assert_eq!(event_rx.recv_timeout(timeout), Ok(WorkerEvent::Started));
        assert!(click_rx.recv_timeout(settle).is_err());
        handle.toggle(DEFAULT_HOTKEY);
        assert_eq!(event_rx.recv_timeout(timeout), Ok(WorkerEvent::Stopped));

        // Released: the first click follows promptly, not one interval later.
        handle.toggle(DEFAULT_HOTKEY);
        assert!(click_rx.recv_timeout(settle).is_err());
        held.store(false, Ordering::SeqCst);
        assert_eq!(click_rx.recv_timeout(Duration::from_millis(500)), Ok(()));
        handle.stop();

        // The Start button does not wait for any key.
        held.store(true, Ordering::SeqCst);
        handle.start();
        assert_eq!(click_rx.recv_timeout(Duration::from_millis(500)), Ok(()));
        handle.quit();
        thread.join().unwrap();
    }
}
