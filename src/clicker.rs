//! The click scheduler: pure, testable click cadence (deadlines) plus the
//! worker thread that sends clicks and services commands. The blocking itself
//! lives in [`crate::win_scheduler::WakeSource`].

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use crate::settings::HotkeyChoice;
use crate::win_event::Event;
use crate::win_hotkey::hotkey_is_held;
use crate::win_input::{left_mouse_down_up, pointer_is_over_own_window};
use crate::win_scheduler::WakeSource;

pub const MIN_CPS: i32 = 1;
pub const MAX_CPS: i32 = 500;
pub const DEFAULT_CPS: i32 = 10;

/// How often the worker checks whether the hotkey that started clicking has
/// been released. Windows reports a hotkey press but not its release.
const RELEASE_CHECK_MICROS: u64 = 5_000;

/// Clamps an arbitrary CPS value into the supported range.
pub fn validate_cps(cps: i32) -> i32 {
    cps.clamp(MIN_CPS, MAX_CPS)
}

/// Whole microseconds between clicks for a CPS value (clamped into range).
fn click_interval_micros(cps: i32) -> u64 {
    1_000_000 / validate_cps(cps) as u64
}

/// The target interval per click for a CPS value (clamped into range), in
/// milliseconds rounded to at most one decimal: `333.3 ms`, `62.5 ms`, `2 ms`.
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
enum Command {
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
    /// Clicking stopped because a click could not be sent.
    Error(String),
}

/// A cheap, cloneable command sender for the click-scheduler worker. Commands
/// sent after the worker has quit are ignored.
#[derive(Clone)]
pub struct WorkerHandle {
    tx: Sender<Command>,
    command_event: Arc<Event>,
}

impl WorkerHandle {
    fn send(&self, command: Command) {
        if self.tx.send(command).is_ok() {
            self.command_event.signal();
        }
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

    /// Updates the click rate, now and for later starts.
    pub fn set_cps(&self, cps: i32) {
        self.send(Command::SetCps(cps));
    }

    /// Asks the worker to stop and terminate. Every later command is ignored.
    pub fn quit(&self) {
        self.send(Command::Quit);
    }
}

/// Owns the click-scheduler worker thread.
pub struct Worker {
    handle: WorkerHandle,
    thread: JoinHandle<()>,
}

impl Worker {
    /// Spawns the worker with `default_cps` (clamped into range). `report` is
    /// called on the worker thread whenever the running state changes.
    pub fn spawn(default_cps: i32, report: impl Fn(WorkerEvent) + Send + 'static) -> Worker {
        let (tx, rx) = channel();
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

    /// Stops clicking and joins the worker thread.
    pub fn shutdown(self) {
        self.handle.quit();
        let _ = self.thread.join();
    }
}

/// The production click: one left click at the pointer, unless the pointer is
/// over SinClicker's own window (see [`pointer_is_over_own_window`]), in which
/// case the click is skipped and the schedule simply moves on.
fn send_click() -> Result<(), String> {
    if pointer_is_over_own_window() {
        return Ok(());
    }
    left_mouse_down_up()
}

/// Runs on the worker thread: clicks at the current CPS while running and
/// services commands until [`Command::Quit`].
fn worker_loop(
    wake: WakeSource,
    command_rx: Receiver<Command>,
    report: impl Fn(WorkerEvent),
    default_cps: i32,
    mut send_click: impl FnMut() -> Result<(), String>,
    is_held: impl Fn(HotkeyChoice) -> bool,
) {
    let mut scheduler = ClickScheduler::new(default_cps);
    // The hotkey that started clicking, until it has been released.
    let mut held_hotkey: Option<HotkeyChoice> = None;

    loop {
        // Always drain commands before a due click, so that they are never
        // starved even if `send_click` takes longer than the click interval.
        let now = wake.now_micros();
        if drain_commands(&command_rx, &mut scheduler, &mut held_hotkey, now, &report) {
            return;
        }

        // The first click stays due while the hotkey is held, so it fires as
        // soon as the hotkey is released.
        held_hotkey = held_hotkey.filter(|hotkey| is_held(*hotkey));
        let wait = match held_hotkey {
            Some(_) => Some(RELEASE_CHECK_MICROS),
            None => scheduler.wait_us(now),
        };
        if wait != Some(0) {
            wake.wait(wait);
            continue;
        }

        match send_click() {
            // Advance against the post-click clock, so that a click slower than
            // the interval delays the next one instead of causing a burst.
            Ok(()) => scheduler.advance(wake.now_micros()),
            // Stop, but stay alive so that a later start works once Windows
            // accepts input again.
            Err(message) => {
                scheduler.stop();
                report(WorkerEvent::Error(message));
            }
        }
    }
}

/// Applies all pending commands. Returns `true` on [`Command::Quit`].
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
            Command::Quit => return true,
        };
        // Starting while running (or stopping while stopped) is ignored.
        if run != scheduler.is_running() {
            if run {
                scheduler.start(now);
                *held_hotkey = hotkey;
                report(WorkerEvent::Started);
            } else {
                scheduler.stop();
                *held_hotkey = None;
                report(WorkerEvent::Stopped);
            }
        }
    }
    false
}

/// The pure, testable cadence core.
///
/// It keeps an absolute deadline in monotonic microseconds, so per-click jitter
/// does not add up to drift, and a missed deadline (for example after the
/// machine was suspended) is not made up for with a burst of clicks. It is
/// running exactly when a deadline is armed.
#[derive(Debug, Clone)]
struct ClickScheduler {
    interval_us: u64,
    next_deadline_us: Option<u64>,
}

impl ClickScheduler {
    /// Builds a stopped scheduler for `cps` (clamped into range).
    fn new(cps: i32) -> Self {
        ClickScheduler {
            interval_us: click_interval_micros(cps),
            next_deadline_us: None,
        }
    }

    fn is_running(&self) -> bool {
        self.next_deadline_us.is_some()
    }

    /// Starts with a first click that is due immediately.
    fn start(&mut self, now: u64) {
        self.next_deadline_us = Some(now);
    }

    fn stop(&mut self) {
        self.next_deadline_us = None;
    }

    /// Updates the interval for `cps` (clamped). A faster rate also pulls the
    /// pending click forward to one new interval from now; it is never
    /// postponed, so a slower rate applies after it.
    fn set_cps(&mut self, cps: i32, now: u64) {
        self.interval_us = click_interval_micros(cps);
        if let Some(pending) = self.next_deadline_us.as_mut() {
            *pending = (*pending).min(now.saturating_add(self.interval_us));
        }
    }

    /// Microseconds until the next click, `0` when it is due, or `None` when
    /// not running.
    fn wait_us(&self, now: u64) -> Option<u64> {
        self.next_deadline_us
            .map(|deadline| deadline.saturating_sub(now))
    }

    /// Schedules the click after one that fired at `now`: one interval after
    /// the *scheduled* deadline, or after `now` when that has already passed.
    fn advance(&mut self, now: u64) {
        let scheduled = self.next_deadline_us.unwrap_or(now) + self.interval_us;
        self.next_deadline_us = Some(if scheduled > now {
            scheduled
        } else {
            now + self.interval_us
        });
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
            let wait = sched.wait_us(t).expect("running");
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
        assert_eq!(sched.wait_us(0), Some(0));
        sched.advance(0);
        // The machine goes away for 200 ms: the 10 ms deadline is long past.
        // Exactly one click fires at the return, and no catch-up burst.
        assert_eq!(sched.wait_us(200_000), Some(0), "the overdue click is due");
        sched.advance(200_000);
        assert_eq!(
            sched.next_deadline_us,
            Some(200_000 + 10_000),
            "the deadline rolls to now+interval, not the old schedule"
        );
        assert_ne!(sched.wait_us(200_000 + 5_000), Some(0));
    }

    #[test]
    fn cps_increase_applies_within_one_new_interval() {
        let mut sched = ClickScheduler::new(10); // 100 ms interval
        sched.start(0);
        sched.advance(0); // click at 0, next deadline 100_000
        assert_eq!(sched.next_deadline_us, Some(100_000));
        // The user bumps to 100 CPS at t = 20 ms (mid-old-interval). The next
        // wait must be the new 10 ms, not the stale ~80 ms.
        sched.set_cps(100, 20_000);
        assert_eq!(sched.next_deadline_us, Some(30_000));
        assert_eq!(sched.wait_us(20_000), Some(10_000));
        // Clicking resumes at 100 CPS from there: the next click at 30 ms is
        // within one new (10 ms) interval of the change at 20 ms.
        sched.advance(30_000);
        assert_eq!(sched.next_deadline_us, Some(40_000));
    }

    #[test]
    fn cps_decrease_keeps_the_pending_deadline_then_uses_the_new_interval() {
        let mut sched = ClickScheduler::new(100); // 10 ms interval
        sched.start(0);
        sched.advance(0); // next deadline 10_000
                          // Slow down to 1 CPS at t = 2 ms: the pending 8 ms click is kept (a
                          // slower rate must not be delayed further), then 1 s applies.
        sched.set_cps(1, 2_000);
        assert_eq!(sched.next_deadline_us, Some(10_000));
        assert_eq!(sched.wait_us(2_000), Some(8_000));
        // After that click at t = 10_000, the interval is one second.
        sched.advance(10_000);
        assert_eq!(sched.next_deadline_us, Some(10_000 + 1_000_000));
    }

    #[test]
    fn a_cps_change_does_not_postpone_a_click_that_is_already_due() {
        let mut sched = ClickScheduler::new(1);
        sched.start(0);
        sched.advance(0); // next deadline 1_000_000
        sched.set_cps(2, 1_000_000);
        assert_eq!(sched.wait_us(1_000_000), Some(0));
        // Still a single click, then the new interval: no burst.
        sched.advance(1_000_000);
        assert_eq!(sched.next_deadline_us, Some(1_500_000));
    }

    #[test]
    fn stopping_clears_the_deadline_and_restarting_clicks_immediately() {
        let mut sched = ClickScheduler::new(100);
        sched.start(0);
        sched.advance(0);
        assert_ne!(sched.next_deadline_us, None);
        sched.stop();
        assert_eq!(sched.next_deadline_us, None);
        assert_eq!(sched.wait_us(5_000), None);
        // A CPS change while stopped must not arm a deadline.
        sched.set_cps(50, 5_000);
        assert_eq!(sched.next_deadline_us, None);
        // Restart: click immediately, then the (1 s / 50 = 20 ms) interval.
        sched.start(5_000);
        assert_eq!(sched.wait_us(5_000), Some(0));
        assert_eq!(sched.wait_us(5_000), Some(0));
        sched.advance(5_000);
        assert_eq!(sched.next_deadline_us, Some(5_000 + 20_000));
    }

    #[test]
    fn the_schedule_does_not_drift_over_many_cycles() {
        // With zero jitter, the k-th click is exactly at k intervals.
        let mut sched = ClickScheduler::new(100);
        sched.start(0);
        let mut t = 0u64;
        for k in 1..=1000 {
            assert_eq!(sched.wait_us(t), Some(0), "click {k} due at t={t}");
            sched.advance(t);
            let expected = (k as u64) * 10_000;
            assert_eq!(
                sched.next_deadline_us,
                Some(expected),
                "click {k}: schedule drifted (deadline {:?}, expected {expected})",
                sched.next_deadline_us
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
            assert_eq!(sched.wait_us(t), Some(0));
            sched.advance(t);
            last_click_t = t;
        }
        // The final deadline must be within one interval of the ideal
        // position, not off by 499*jitter.
        let ideal = 500 * 10_000;
        let deadline = sched.next_deadline_us.expect("armed deadline");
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
                            Err("mock failure".to_owned())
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
        assert_eq!(sched.next_deadline_us, Some(1_000));
        assert_eq!(*events.borrow(), [WorkerEvent::Started]);

        // SetCps while running pulls a long pending deadline earlier.
        sched.advance(1_000); // next deadline 101_000
        tx.send(Command::SetCps(100)).unwrap(); // 10 ms interval
        assert!(!drain_commands(&rx, &mut sched, &mut held, 11_000, &report));
        assert_eq!(sched.next_deadline_us, Some(21_000));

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

        // Quit signals exit and skips any trailing commands.
        tx.send(Command::Quit).unwrap();
        tx.send(Command::Start).unwrap();
        assert!(drain_commands(&rx, &mut sched, &mut held, 30_000, &report));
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
