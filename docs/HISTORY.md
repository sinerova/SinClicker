# History

Append-only milestone log, oldest first. Each entry records what changed, the
checks that ran, and what was left unverified. Earlier "Status" sections
describe the state at the time they were written.

## Milestone 1 — done (window scaffold)

- Scaffold: `Cargo.toml`, `build.rs`, `ui/app.slint`, `src/main.rs`, `.gitignore`, `Cargo.lock` (generated).
- Toolchain: `stable-x86_64-pc-windows-msvc` (rustc 1.99.0).
- Versions: `slint 1.18.1`, `slint-build 1.18.1` (only dependencies).
- No style suffix set: default `fluent` style, which per 1.18.1 sources follows the
  system light/dark setting at window creation and on winit `ThemeChanged` events
  (i-slint-backend-winit `winitwindowadapter.rs`).
- `Cargo.lock` kept.
- Checks: `cargo check`, `cargo test`, `cargo clippy --all-targets -- -D warnings`,
  `cargo build --release` all pass (see session report 2026-10-05).
- Smoke-tested: app launches and stays alive (system was in dark mode).
- UI is static: Start/Stop button is a no-op, CPS is a SpinBox (1–100, default 10)
  bound two-way to the `cps` window property, hotkey shown as text (Ctrl+Alt+F6).

## Notes / decisions

- The "latest" Slint docs (next release) do not match 1.18.1's API: use
  `VerticalBox`/`HorizontalBox` (not `*Layout`), `wrap: word-wrap` (not
  `wrap-mode`), `FontWeight.semi-bold`, SpinBox `minimum`/`maximum`/`step-size`,
  `horizontal-stretch: 1`, `slint::PlatformError` (not `slint::Result`).
  Verified against the v1.18.1 crate sources in the cargo registry.
- `cps` is typed `int` in the UI (SpinBox `value` is `int`).
- `main.rs` returns `slint::PlatformError`.

## Milestone 2 — done (click-state + scheduler)

- What changed:
  - `Cargo.toml`: added `windows = "0.62.2"` (features `Win32_Foundation`,
    `Win32_UI_Input_KeyboardAndMouse` only).
  - `src/lib.rs` (new): crate root exposing `clicker` and `win_input` so the
    unit tests + integration test can import the pure logic; the binary
    (`main.rs`) uses the lib.
  - `src/win_input.rs` (new): one function `left_mouse_down_up()` sends a left
    down+up pair in a single `SendInput` call at the current pointer position
    (zero coords, no move flags). Returns `Err(WindowsError{code,message})`
    when `SendInput` reports fewer sent events than asked; the caller must not
    claim a click succeeded in that case.
  - `src/clicker.rs` (new): `Worker` (worker thread + `WorkerHandle`).
    - `command_rx.recv_timeout(interval)` — sleeps between clicks; blocks
      (no busy-wait / high-frequency polling). Stopped state waits a very long
      `recv_timeout` so a `Stop`/`Toggle`/`Quit` wakes it immediately.
    - `validate_cps` clamps to 1..=100 (Rust-side enforcement even though the
      SpinBox already restricts it). `click_interval(cps)=1/cps` seconds.
    - Commands `Start`/`Stop`/`Toggle`/`SetCps`/`Quit`; `SetCps` takes effect on
      the next scheduled click without a restart.
    - On `SendInput` failure it sets `running=false` and emits
      `WorkerEvent::Error` — clicking stops and a message is shown.
    - `WorkerEvent::{Started,Stopped,Error}` reported through the `report`
      closure; `worker.shutdown()` stops, quits and joins the thread.
  - `src/main.rs`: wires `on_toggle_clicking`->`handle.toggle()`,
    `on_cps_changed`->`handle.set_cps`, and the worker's events into the UI via
    `slint::invoke_from_event_loop` + a weak window ref (the supported
    cross-thread mechanism; strong ref only on the UI thread). After
    `window.run()` returns (window closed) it calls `worker.shutdown()`.
  - `ui/app.slint`: added `in input-error` string + `visible` error text;
    callbacks `toggle-clicking()` (Button) and `cps-changed(value)` (SpinBox
    `edited`). `running` + status text + button label are driven only from
    Rust via worker reports, so status and label stay in sync.
- Design/API decisions:
  - The running state lives on the worker thread (authoritative); the UI never
    toggles it directly — it only mirrors `Started`/`Stopped`/`Error`, so the
    Start/Stop button and status can't drift out of sync.
  - Cross-thread UI updates use `slint::invoke_from_event_loop` with
    `window.as_weak().clone()` captured per event; `Weak::upgrade()` returns
    `None` off the UI thread so the upgrade is done inside the invocation.
  - `windows` 0.62.2 `SendInput(&[INPUT], cbsize) -> u32` returns the number of
    events sent; we compare against 2 and map `GetLastError` to a message.
- Tests: `src/clicker.rs` (unit: range clamps, interval = 1/cps, default 10)
  and `tests/rate_validation.rs` (range, full 1..=100 interval inverse,
  bounds). 8 pass. No test performs real mouse clicks.
- Checks (all pass): `cargo fmt --check`, `cargo check --all-targets`,
  `cargo test`, `cargo clippy --all-targets -- -D warnings`,
  `cargo build --release`. Smoke: app launches/stays alive.
- Limitations / not yet done: global hotkey (Ctrl+Alt+F6) is still display-only
  text; the in-window Start/Stop is the only way to toggle for now. `SendInput`
  into higher-integrity apps can be blocked by UIPI (documented in SPEC.md).

## Milestone 3 — done (global hotkey)

- What changed (built on the previous session's in-flight edits, which were
  inspected rather than redone):
  - `src/hotkey.rs`: dedicated `sinclicker-hotkey` thread owns the whole
    hotkey lifecycle. Registers Ctrl+Alt+F6 (`RegisterHotKey(None, id,
    MOD_CONTROL|MOD_ALT|MOD_NOREPEAT, VK_F6)`) **on that thread**, pumps the
    per-thread message queue with `MsgWaitForMultipleObjectsEx` (1 event,
    `QS_HOTKEY | QS_ALLINPUT`, `MWMO_NONE`) + non-blocking `PeekMessageW`
    drain — it blocks, never polls. `Activated` only reports; the caller
    (`main.rs`) routes it to the worker's `Toggle` command so the worker stays
    authoritative. `UnregisterHotKey` runs on the same thread before exit.
    Registration failures become `RegistrationFailed(message)`: conflict
    (Win32 1409) is reported as "in use by another application", other codes
    are reported by code only — no cause is asserted (matches the SendInput
    posture). Clicking stays stopped because no `Start` is ever sent.
  - Shutdown event handle: small `EventHandle(HANDLE)` wrapper with a
    documented `unsafe impl Send` (kernel object, no thread affinity; single
    logical owner; `CloseHandle` only in `Hotkey::shutdown` after
    `thread.join()`). No polling to wake the wait — the event is the wake-up.
  - `src/main.rs`: after `window.run()` returns, `hotkey.shutdown()` first
    (set event → join → unregister done in-thread → close handle), then
    `worker.shutdown()`, so no hotkey message can reach the worker during
    teardown and nothing outlives the window close. The hotkey closure gets a
    **cloned** `WorkerHandle` (the worker handle is moved into the button
    callback). The registration-failure delivery to the UI went from
    silently-ignored `let _ =` to an `eprintln!` on `Err`, since before
    `window.run()` a failed delivery would otherwise be invisible.
  - `src/win_input.rs` (Milestone-2 recheck): `GetLastError` was read after
    the best-effort release, so the reported code could have belonged to the
    release call. It is now captured immediately after the failed
    `SendInput`; the best-effort left-up release still runs before returning
    `Err`, and no success is ever claimed when `sent != 2`. No UIPI or other
    cause is asserted in the message.
- Design/API decisions (all verified against the checked-out crate sources,
  not docs of a different version):
  - `windows` 0.62.2: `Win32_System_Threading::CreateEventW`'s signature
    names `Win32_Security::SECURITY_ATTRIBUTES`, so the `Win32_Security`
    feature is required (kept). `SendInput(&[INPUT], cbsize) -> u32`
    (sent count), `RegisterHotKey/UnregisterHotKey(Option<HWND>, i32, ...) ->
    Result<()>`, `MsgWaitForMultipleObjectsEx(Option<&[HANDLE]>, ...)`,
    `PeekMessageW(*mut MSG, Option<HWND>, 0, 0, PM_REMOVE)`, `WM_HOTKEY = 786`
    confirmed in `Win32_UI_WindowsAndMessaging`.
  - `slint::invoke_from_event_loop` is valid **before** `window.run()` on the
    winit backend: the backend (and winit's `EventLoop`/`EventLoopProxy`) is
    created when the global context first builds the platform — i.e. during
    `MainWindow::new()` — and the proxy is installed in `set_platform`
    (verified in `i-slint-backend-winit` `build()`/`new_event_loop_proxy` and
    `i-slint-core` `platform.rs`), so events queued pre-`run()` are delivered
    by the loop once it starts. The remaining `Err` (loop already terminated)
    is now logged, so no important startup failure is lost silently.
  - `Weak<Window>` `Send` is provided by Slint itself; the hotkey thread
    never holds a strong window reference.
- Tests: 15 pass (12 lib unit incl. 4 pure hotkey-logic tests: hotkey
  message/id matcher, conflict message, no-code message, other-code message;
  3 integration rate tests). No test registers a real hotkey or sends real
  mouse input. Two stale `win_input` test assertions (expected substrings
  missing the word "code") were fixed to match the actual, intended message
  text — pre-existing, surfaced only now because they had never been run
  green in this session.
- Smoke checks: release binary stays alive 6s (hotkey thread live, no stderr).
  Two concurrent instances: both stay up, no stderr — the second's
  `RegisterHotKey` conflict is handled (its message routed to the UI, no
  crash/silent drop). Note: this machine state proves the path runs; the
  in-window conflict text was not captured in a screenshot.
- Checks (all pass, 2026-10-05): `cargo fmt --check`,
  `cargo check --all-targets`, `cargo test`,
  `cargo clippy --all-targets -- -D warnings`, `cargo build --release`.
- Limitations: no real-toggle smoke performed (would move the cursor and
  click); hotkey conflict in-window text visually unverified; `SendInput`
  into higher-integrity apps can still be blocked by UIPI (documented in
  error text and SPEC.md; the app never asserts the cause).

## Milestone 4 — done (hotkey customization + persistence)

- `src/settings.rs` (new): the supported-binding catalog — 23 Ctrl+Alt-based
  choices (F6–F16 minus F12, Insert/Delete/Home/End/PageUp/PageDown, three
  Ctrl+Shift+Alt variants, Space, Backspace, Period, A), canonical display
  parse/format, and persistence of the chosen display string under
  `HKCU\Software\SinClicker\Hotkey` (REG_SZ). Unknown/stale stored values fall
  back to the default rather than crashing.
- `src/win_hotkey.rs` (split out of `hotkey.rs`): the thin Windows surface —
  `RegisterHotKey`/`UnregisterHotKey` on the calling thread, a monotonically
  increasing hotkey-id pool (each registration gets a fresh id, so a
  `WM_HOTKEY` queued by a superseded binding is ignored instead of acting as a
  stray toggle), `MOD_NOREPEAT`, and failure messages that report only what the
  API establishes (1409 → conflict; anything else by code).
- `src/hotkey.rs`: the thread now services `Register` commands:
  register-new-then-retire-old, so a failed re-registration leaves the previous
  binding active (it is never retired before the new one is confirmed). A
  same-binding request is a no-op fast-path — the combination is still held
  process-wide, and re-registering it would fail Win32 1409 and surface as a
  false "already in use" error. `set_binding` blocks (bounded) for the outcome
  and returns the authoritative still-active binding in its report.
- `src/main.rs`: the persisted choice is loaded at startup (fallback:
  default), the hotkey is a ComboBox (model = the catalog itself, so the UI and
  Rust never drift apart), and `on_hotkey_changed` validates the display, calls
  `set_binding`, persists on `Ok`, and on `Err` shows the failure text and
  restores the selection to the binding that is really active.
- `ui/app.slint`: text hotkey label replaced by the ComboBox.
- `SPEC.md`: reconciled with what shipped — "hotkey customization is out of
  scope" replaced by "switchable among a supported list of Ctrl+Alt
  combinations (arbitrary combinations rejected), choice persists across
  launches"; "hotkey rebinding" in the out-of-scope list is qualified to
  rebinding outside the supported list.
- Tests: 22 lib unit + 3 integration (settings catalog/parse/format and
  win_hotkey messages added). No test registers a real hotkey or sends real
  input.
- Checks (all pass, 2026-10-05): `cargo fmt --check`,
  `cargo check --all-targets`, `cargo test`,
  `cargo clippy --all-targets -- -D warnings`, `cargo build --release`.

## Milestone 5 — done (end-to-end manual verification)

- A disposable UIA-driven smoke harness (outside the repo, C# / .NET 4.0 x64
  `csc`, under `%TEMP%`) drives the release binary: real hotkey presses via
  `SendInput`, real click counting with a `WH_MOUSE_LL` hook, registry reads
  via P/Invoke, and a parameterized `holder.exe` that takes a hotkey to create
  known conflicts. Full run, 2026-10-05: **45/45 checks pass**. Coverage:
  - Launch: no console, window found; exit code 0 on close.
  - Start/Stop: 22 down/up pairs in 2.5 s at 10 CPS (balanced), status and
    button label track the state, no clicks after Stop.
  - Hotkey `Ctrl+Alt+F6` toggles ON and OFF globally.
  - Change to a free binding (F9): persisted, old binding retired (its key no
    longer toggles), new key works both directions.
  - Change to a taken binding (holder holds F8): error names the taken binding
    and says the previous binding stays active; selection rolls back to the
    still-active F9; the taken binding is not persisted; the holder's key does
    nothing; F9 keeps working; the error clears on the next Start/Stop.
  - Same-value re-selection (arrow key clamped at a model edge still fires
    Slint's `selected()`): the no-op fast-path absorbs it — no false 1409
    "already in use", combo and registry unchanged.
  - Orderly close: registry choice survives; a fresh holder can then register
    the same key (proves the app unregistered on exit).
  - Relaunch: persisted binding is loaded, clicking not auto-started.
  - Launch with the persisted binding held: app starts Stopped, shows the
    conflict naming the held binding plus "No global hotkey is active", and
    keeps the persisted choice displayed.
- Not run (reasons): UIPI input into a higher-integrity application —
  exercising it safely needs an elevated target process, which the harness is
  deliberately not (the behavior is documented in-app and in SPEC.md instead);
  live toggling of the Windows light/dark setting while the app is open —
  follow-behavior was verified against the 1.18.1 backend source in Milestone
  1, not by live re-toggle in this pass.
- Checks (all pass, re-run this session after the harness work): `cargo fmt
  --check`, `cargo check --all-targets`, `cargo test` (25 pass), `cargo
  clippy --all-targets -- -D warnings`, `cargo build --release`.

## Milestone 6 — done (wake-based scheduler: hit the real 100 CPS)

- What changed:
  - `src/win_scheduler.rs` (new): all Windows interop for the *wake* is isolated
    here. `WakeSource` blocks the worker until the next click deadline *or* a
    command, using a waitable timer so the old `recv_timeout` tick-quantization
    (which capped a 10 ms / 100 CPS interval at ~60–65/s in measurement) is
    gone. A strategy ladder picks the best available wait at startup and logs a
    note when a reduced strategy is used, so a lowered rate is never silently
    promised: (1) high-resolution waitable timer (wins, sub-ms wake), (2)
    standard waitable timer (deadline wake at system resolution), (3) plain
    bounded wait on the command event (the pre-timer behaviour; a note names
    the limit). A separate auto-reset **command event** is the wake hint on
    every `Start`/`Stop`/`Toggle`/`SetCps`/`Quit`; the `mpsc` channel becomes a
    payload pipe the worker fully drains after every wake, so a coalesced
    signal or spurious early wake can never drop a command or fire an early
    click (the worker re-checks its own deadline against the monotonic clock).
    The wait bound always extends past the deadline, so even a missed timer
    signal cannot hold the worker past it.
  - Deadline clock: `WakeSource::now_micros()` is `std::time::Instant`
    (QPC-backed, monotonic). `GetTickCount64` is quantized to the system timer
    resolution, so a deadline clock on it would cap 100 CPS at ~60–65/s even
    with a precise timer; `Instant` removes that quantization and is the same
    basis the wait uses, so clock and wake are coherent.
  - `src/clicker.rs`: the *timing* math is factored into a pure, testable
    `ClickScheduler` (monotonic-microsecond absolute rolling deadline): no
    drift (anchored, not re-anchored on jittery "now"), no catch-up burst
    (a lapsed deadline rolls to now+interval, one catch-up click max), and a CPS
    change applies from the next click (pulling a pending deadline earlier when
    the new interval is shorter, keeping it when slower). `WorkerHandle::send`
    now also signals the command event so a blocked worker wakes promptly. No
    `SendInput`, no Windows. `worker_loop` is now: compute wait -> fire due
    click -> block on `WakeSource` -> drain commands -> repeat. `Wake::Failed`
    ends the worker with a report (no spin).
  - `src/lib.rs`: adds `pub mod win_scheduler;`.
- Invariants preserved (unchanged): no catch-up burst; no command dropped
  (event = wake hint, channel = payload, full drain after every wake, stale
  wake harmless); a click is never reported as sent unless `SendInput` accepts
  both events; shutdown remains orderly (Stop -> Quit -> join; hotkey retired
  before the worker).
- Tests: 30 lib unit + 3 integration rate tests. New coverage:
  - `win_scheduler`: a bounded, hang-proof exercise of the real wait path
    (a 150 ms wait returns in-bound; a command signal wakes a 2 s wait
    promptly); the backend selects a real waitable timer here; the command
    signal is independent of the deadline (5 trials); and a 1-second probe at
    a 10 ms target that measures the real wake mechanism end to end without
    sending input — it asserts >= 90 wake/s (a high-res timer should be near
    100/s; a standard timer, if selected, is the documented, logged
    limitation). This machine selects **HighResolution** and measures
    **100.0 wake/s** (stable across 3 runs).
  - `clicker`: `click_interval_micros` inverse of CPS (floored, never above
    1 s); pure click-count simulations for 100 CPS / 1 CPS; a suspend does not
    burst; a CPS increase applies within one new interval; a CPS decrease keeps
    the pending deadline then uses the new interval; stop/restart clicks
    immediately; no drift over 1000 cycles; a constant 300 µs jitter does not
    accumulate.
- Checks (all pass, 2026-10-06): `cargo fmt --check`,
  `cargo check --all-targets`, `cargo test` (30 lib + 3 integration),
  `cargo clippy --all-targets -- -D warnings`, `cargo build --release`.
- End-to-end (Milestone 5's UIA harness) and this session's note:
  - The in-process rate probe (the scheduler's own wake, no input) confirms
    the full 10 CPS / 100 CPS cadence the old scheduler could not reach.
  - The harness's cross-process click *count* and some hotkey toggles read 0 in
    the current interactive session. This is **not** a scheduler regression:
    an A/B against the committed v1.0 `recv_timeout` build (the exact binary
    that produced 22 clicks in Milestone 5) also reads **0** in this same
    session, while the app itself reports "Clicking", flips the button to
    Stop, and shows no `SendInput` error — i.e. the app side is intact on both
    builds. An in-process `dispprobe` (a correctly-pumping `WH_MOUSE_LL` + a
    well-formed 40-byte x64 `SendInput`) confirms the session *does* dispatch
    injected input. The 0-count is therefore an artifact of this particular
    interactive session's delivery/observation of cross-process simulated
    input (a locked/background console, or a redirected input target), not of
    either scheduler. The 45/45 harness result from Milestone 5 (a fresh,
    interactive console) remains the authoritative end-to-end pass; the
    scheduler change does not alter the click path (`left_mouse_down_up` is
    unchanged) or the hotkey path, and is independently validated by the probe
    and the full unit/integration suite.
- Remaining: re-run the Milestone-5 UIA harness in a fresh, fully-interactive
  console to reconfirm the 22-click end-to-end figure against the new build
  (the current session cannot reliably observe cross-process injected input).
  Nothing in the code path that produced the Milestone-5 45/45 changed in a way
  that would alter that count.

## Milestone 7 — done (CPS range 1–500 + CPS persistence)

Branch `feature/cps-500-persist` (work in progress; not committed).

- What changed (all in the working tree, 8 modified + 1 new file):
  - `src/clicker.rs`: `MAX_CPS` 100 → **500**; `validate_cps` clamps to 1..=500;
    unit tests updated (2 ms at 500 CPS, full inverse over 1..=500, exact
    500-click one-second simulation, top-of-range CPS change applies within one
    new interval). `DEFAULT_CPS` stays 10.
  - `src/settings.rs`: new CPS persistence on top of the existing hotkey
    persistence — `save_cps(i32)` writes `HKCU\Software\SinClicker\Cps` as a
    **REG_DWORD** (the same per-user key, so no elevation), `load_cps()` reads
    it back and returns `None` for a missing value, a wrong type, a wrong size
    (not exactly 4 bytes), or a registry error; and pure
    `resolve_startup_cps(Option<i32> -> i32)` maps stored → start value
    (in range kept, `None`/out-of-range → `DEFAULT_CPS`). Unit tests for
    `resolve_startup_cps` cover in-range and every fallback class
    (including `i32::MIN`/`i32::MAX`).
  - `src/main.rs`: startup wiring — `resolve_startup_cps(load_cps())` is
    computed once before `MainWindow::new()`, and that single value is used to
    both initialize the UI (`window.set_cps`) and the worker
    (`Worker::spawn`), so UI and scheduler cannot drift at startup. A plain
    SpinBox property set does not fire `edited`, so showing the restored value
    causes no redundant `set_cps`/save. `on_cps_changed` now also
    `save_cps` and surfaces the Win32 error in the existing input-error line
    when a save fails (the app keeps running; the in-session rate still
    applies).
  - `ui/app.slint`: SpinBox `maximum: 100` → `500`; `cps` default 10.
  - `src/win_scheduler.rs`: new bounded test — a 25 ms probe at the 2 ms /
    500 CPS target on the real wake backend; on this machine (which selects
    the high-resolution timer) it asserts the wake path stays within a
    generous bound, mirroring the existing 100 CPS wake probe.
  - `tests/rate_validation.rs`: range tests updated to 1–500 (bounds,
    clamp-down at 501, 2 ms interval).
  - `tests/cps_persistence.rs` (new): one sequential integration test against
    the **real** per-user registry, with a drop-guard that restores the user's
    prior value (type + payload bytes, or absence) on the way out, even if an
    assert panics. Covers: in-range round-trips (1, 10, 500, 250) through the
    real `save_cps`/`load_cps`/`resolve_startup_cps` path; absent value →
    `None` → default; out-of-range stored values (0, 501, 999) are stored
    verbatim by the public API but resolve to the default.
  - `README.md` / `SPEC.md`: range documented as 1–500; persistence stated as
    "the hotkey choice and the CPS value"; the 500 CPS figure carries the
    honest caveat that the 2 ms request depends on Windows scheduling and the
    target's own input handling (SPEC "Safety" section: the app reports only
    what `SendInput` accepted, and never claims more).
- Storage contract: `HKCU\Software\SinClicker`, value `Cps`, type `REG_DWORD`
  (exactly 4 bytes, little-endian i32). Any deviation (missing value,
  `REG_SZ`, `REG_QWORD`, 8-byte payload, out-of-range number) is read as
  unusable and the app starts at 10 CPS. The hotkey value (`Hotkey`, REG_SZ)
  is untouched.
- Verification — UI-level, against the freshly built release binary:
  a throwaway C# / .NET 4.0 x64 helper (under `%TEMP%`, outside the repo)
  uses the legacy UIA client API on the winit/Slint window: Slint 1.18.1's
  default features include `accessibility`, so the SpinBox is exposed as a
  UIA `Spinner` with a Value pattern (`accessible-action-set-value` → the
  Slint SpinBox `update-value`, which fires `edited` inside the 1–500 range —
  i.e. a UIA value set goes through the app's real change path, including its
  save). The app is launched, its window is found by title, the Spinner is
  located in the tree, and its value is read or set; the app is then closed
  with the UIA `WindowPattern.Close()` (graceful) and the process reaped.
  The scenario matrix, 9/9 PASS (2026-10-06):
  - stored 200 → starts at 200 (read back via UIA);
  - UIA set 200 → 250: registry becomes `Cps = 250` REG_DWORD, relaunch → UIA
    reads 250 (full save + restore round-trip through the UI);
  - UIA set 250 → 500: same round-trip at the range top;
  - stored value absent → starts at 10;
  - stored 0, 501, 999 (REG_DWORD) → start at 10;
  - stored `REG_SZ` "250" → starts at 10;
  - stored `REG_QWORD` 250 → starts at 10.
  Each launch exited cleanly (WindowPattern close, no forced kills), and the
  user's original value (`Cps = 200` REG_DWORD, no `Hotkey` value) was
  restored after the matrix.
  The UIA harness launches the real app, which registers its persisted global
  hotkey (default `Ctrl+Alt+F6`) — accepted as the app-under-test's own
  behaviour; the harness never presses the hotkey and the app starts stopped,
  so no clicks are sent.
- Checks (all pass, 2026-10-06): `cargo fmt --check`,
  `cargo check --all-targets`, `cargo test` (39 lib unit + 4 integration,
  including the new `cps_persistence` test and the 500 CPS wake probe),
  `cargo clippy --all-targets -- -D warnings`, `cargo build --release`.
- Not run here (carried from earlier milestones, unchanged by this work):
  re-running the Milestone-5 45/45 harness in a fresh fully-interactive
  console; UIPI input into a higher-integrity target (needs elevation the
  harness avoids); live light/dark re-toggle.
- Environment note: the working tree contains a pre-existing nested clone at
  `SinClicker\` (its own `.git`, remote `sinerova/SinClicker`, tracked files
  only `.gitattributes` + `README.md`; it does not appear in `git status`,
  and no deletion was performed). It is unrelated to this milestone.

## Milestone 8 — done (conservative final optimization pass)

Branch `maintenance/final-optimization`, based on `main` @ `c1da89d` (the
stable production merge; `v1.0`/`v1.0.1` are earlier pre-feature tags). The
working tree was clean and the baseline unambiguous before any edit.

- Audit (no speculative micro-optimizations; everything below verified
  against the code, not assumed):
  - Idle CPU / wakeups: the worker blocks in `WaitForMultipleObjects` (2 s idle
    bound, auto-reset command event wakes it on any command) and the hotkey
    thread blocks in `MsgWaitForMultipleObjectsEx(INFINITE)`. No timers, no
    polling, no animations, no background threads beyond the two required.
    Nothing to improve.
  - Timing accuracy: the pure `ClickScheduler` (anchored rolling deadline, one
    catch-up click max, CPS change applies within one interval) is covered by
    simulation unit tests plus two live 1 s wake probes on the real backend.
    Measured on this machine (release build): 100.0 wake/s at the 10 ms
    target, 500.0 wake/s at the 2 ms target (`HighResolution` strategy). No
    change needed.
  - Allocations / dependencies: no per-cycle heap allocations; all six
    `windows` features are used by the code. No avoidable dependency found.
    `WindowsError.code` is public-but-unused; kept (it is intentional error
    payload, and removing it would be a visible API change for zero gain).
  - Error paths / cleanup: single close site per kernel handle, small `unsafe`
    with co-located SAFETY comments, `GetLastError` captured before the
    best-effort release, hotkey retired before the worker on shutdown. No
    change.
  - Build configuration: `Cargo.toml` had no release profile. This is the one
    justified change: `[profile.release] strip = true` for a smaller
    distributable artifact (the SPEC permits a size-favoring release profile).
    No runtime behavior, dependency, or feature-set change.
- Changed files: `Cargo.toml` only (+3 lines). No production code, no feature,
  no hotkey/settings behavior, no CPS range, no release subsystem attribute
  (`#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`
  in `main.rs` untouched).
- Before/after (measured, same machine, interleaved):
  - Release exe size: 14,566,400 B -> 14,565,888 B (-512 B, -0.0035%). The
    MSVC link does not embed the PDB into the exe (`target\release\
    sinclicker.pdb` is still emitted, ~5.2 MB), so stripping only removes the
    PE symbol table; post-mortem symbols remain available. Tiny but real.
  - Idle CPU (app stopped, 8 x 2 s `Get-Counter` samples after an 8 s warm-up,
    2 interleaved rounds per build): baseline 0.0% / 0.0%; strip 0.097% (a
    single 0.776 transient sample) / 0.0%. No systematic difference; both
    builds sit fully in kernel waits when idle.
  - Scheduler wake (release-compiled probes, after the change): 100.0 wake/s
    at 10 ms, 499.9 wake/s at 2 ms — unchanged in behavior.
- Validation (all pass, 2026-10-06): `cargo fmt --check`,
  `cargo check --all-targets`, `cargo test` (39 lib unit + 4 integration),
  `cargo clippy --all-targets -- -D warnings`, `cargo build --release`.
- Not run: the Milestone-5 UIA click harness (it sends real clicks; the
  scheduler/click path is byte-identical in this branch, so its 45/45 result
  stands); UIPI into an elevated target; live light/dark re-toggle.
- Conclusion: the production code was already in its conservative end state;
  the only measurable, zero-risk improvement was the release-profile strip.
  The branch is ready to merge when the maintainer wants to fold it in
  (uncommitted, per instruction).

## Milestone 9 — done (target-interval display)

Branch `feature/target-interval` from `main` @ `3c39d1b`; the working tree was
clean when the branch was created.

- What changed:
  - `src/clicker.rs`: new pure `target_interval_display(cps) -> String` —
    `1000/CPS` milliseconds, clamped by `validate_cps`, computed in integer
    math as the true value rounded half-up to one decimal (tenths of a
    millisecond: `(20000 + cps) / (2 * cps)`). Values that land on a whole
    millisecond are shown without a decimal point.
  - `ui/app.slint`: the nominal interval is shown **inline in the CPS row** —
    the unchanged `SpinBox` (all bounds, callbacks, range untouched) fills an
    otherwise-transparent `Rectangle` that is the row's stretch cell, and a
    non-interactive `Text` (`" (" + target-interval + ")"`, 12px) is anchored
    inside the same control, right of the value, 6px clear of the chevrons
    (`x: parent.width - 68px - self.width`; the fluent SpinBox's right
    interior padding is `12px + 28px + 4px + 28px + 2px = 62px`). A plain
    `Text` has no `TouchArea` and takes no focus, so the SpinBox's editing,
    keyboard up/down, buttons, and UIA value pattern are unaffected. An
    earlier iteration used a separate "Target interval" row; on request it was
    folded into the control itself (the `target-interval` property and the
    Rust wiring are unchanged by that switch).
  - `src/main.rs`: the property is initialized at startup from the same
    resolved value that initializes the UI SpinBox and the worker
    (`resolve_startup_cps(load_cps())`), so it always matches the rate the
    worker starts with; `on_cps_changed` updates it from the same clamped value
    sent to the worker and saved (direct property set — the callback runs on
    the UI thread, so no event-loop hop is needed).
  - `screenshots/screenshot.png`: regenerated for the final inline layout
    (captured from the release binary with the then-stored CPS value of 150,
    so the CPS row reads `150 (6.7 ms)`).
  - `SPEC.md` / `README.md`: the UI list and the one-paragraph description now
    mention the target-interval display.
- Calculation/formatting decision: the parenthetical is the *nominal*
  interval, never presented as a measurement — Windows scheduling and the
  target application's input handling determine the observed rate (already
  documented in SPEC "Click rate"; the SPEC/README copy spells out the
  target-vs-actual distinction, since the inline label is just the number
  with its "ms" unit). Precision: one decimal place, the only amount that
  distinguishes neighbouring CPS values anywhere in 1–500 (167 CPS ->
  `6 ms` rather than a misleading `6.0 ms`/`6.1 ms`; 3 CPS -> `333.3 ms`;
  160 CPS -> the exact half, `6.25`, rounds to `6.3 ms`; 166 CPS -> `6.02..`
  rounds to `6 ms`). Whole-millisecond results (1, 2, 4, 5, 10, 20, 25, 50,
  100, 200, 250, 500 CPS and the rounding cases) omit the decimal point. The
  longest value the parenthetical can take is `(333.3 ms)` at low CPS, where
  the value field is also widest; it is 12px against 16 digits and clears the
  left-aligned value text at every CPS in 1–500 (verified by the range test
  and the UIA pass).
- Tests (all pure; no mouse input, no hotkeys): 3 new unit tests in
  `src/clicker.rs` — exact display values incl. the edge and half-rounding
  cases; out-of-range CPS clamps to the range-end display; and a whole-range
  loop over 1..=500 comparing the display against an independently computed
  round-half-up of the true `1000/CPS` value (f64 reference — the only exact
  halves are exactly representable, and no other value sits close enough to a
  rounding boundary at cps <= 500 for double error to matter).
- Checks (all pass, 2026-10-08): `cargo fmt --check`,
  `cargo check --all-targets`, `cargo test` (42 lib unit + 4 integration),
  `cargo clippy --all-targets -- -D warnings`, `cargo build --release`.
- UI-level verification against the release binary (UIA, throwaway script
  under `%TEMP%`), both layout iterations: (1) separate row — the displayed
  interval at startup matched the persisted CPS (stored 150 -> `6.7 ms`);
  a UIA value-set of the SpinBox to 3 updated it to `333.3 ms` and to 500 to
  `2 ms`. (2) Inline (final) layout — the parenthetical text appears in the
  same row as the spinner (UIA tree shows ` (6.7 ms)` directly after the
  Spinner at startup with the stored 150) and tracks the SpinBox value
  through the app's own `cps-changed` path: set 3 -> ` (333.3 ms) `, set 500
  -> ` (2 ms) `; the separate row is gone from the tree; the window still
  closes cleanly via UIA `WindowPattern.Close()` (exit code 0). The user's
  stored `Cps` value was backed up before and restored after each run.
- Limitations: the `PostMessage(WM_CLOSE)` the throwaway capture script
  sends does not reliably reach this window (two of its runs needed a forced
  kill); UIA `WindowPattern.Close()` works and is the supported close path
  (Milestone 5 and the final-layout check both got exit code 0 through it).
  The inline text is a display of the value the worker already knew — no
  click, scheduling, or hotkey code path changed. The overlay geometry
  (68px from the right edge) is computed from the fluent SpinBox's internal
  paddings/chevron sizes; a Slint version bump that restyles the SpinBox
  would need the offset rechecked (the value text is left-aligned and at
  most 3 digits, so there is slack on both sides).

## Milestone 10 — done (senior-level audit + conservative optimization)

Branch `maintenance/senior-audit` from `main` @ `cf82807` (the released
production state: `v1.0.2.1` + the target-interval display, i.e. all of
SPEC.md v1 scope plus hotkey customization, CPS 1–500 persistence, and the
inline target-interval display are merged). `main` was clean when the branch
was cut; no tags or other branches were touched.

- Audit scope: CPS bounds/default/persistence and the inline interval display;
  scheduler timing, idle CPU, command responsiveness, late-wake behavior,
  shutdown; hotkey registration/customization/persistence/conflict handling/
  thread ownership/unregistration; `SendInput` partial-failure handling and
  error honesty; Windows API usage, unsafe boundaries and their comments,
  handle/event ownership, races, cleanup; Slint UI clarity and separation;
  module structure, naming, duplication, allocations, dependencies; build
  config, release subsystem, docs.
- Verified against the code (not assumed): every `windows` 0.62.2 signature
  used in the crate was checked in the checked-out registry sources; the
  six enabled `windows` features are all load-bearing (e.g.
  `Win32_Security` is required by the 0.62.2 `CreateEventW`/timer
  signatures); no unused dependency; no per-cycle heap allocation in the
  click path; all unsafe blocks carry co-located SAFETY comments; kernel
  handles (scheduler timer/event, hotkey events) each have exactly one close
  site; the hotkey thread is joined before the worker and its events are
  closed only after the join, so no hotkey message can reach the worker
  during teardown.
- Fixed (one defect):
  - `src/settings.rs` `load_hotkey_display`: the stored REG_SZ payload was
    decoded with `core::slice::from_raw_parts(buf.as_ptr() as *const u16, ..)`
    — a `&[u16]` formed over a `Vec<u8>`. The buffer is not guaranteed 2-byte
    aligned (a misaligned pointer is UB even when the length is zero), and a
    `&[u16]` requires the base pointer to be `u16`-aligned for the full
    lifetime. The SAFETY comment claimed the alignment guarantee the code
    could not provide. Replaced with an obviously-safe per-code-unit
    little-endian decode (each unit read into its own `u16` from the byte
    buffer; decoding stops at the first NUL code unit, matching the old
    behavior; odd-length payloads ignore the final trailing byte; lone
    surrogate units become U+FFFD exactly as `from_utf16_lossy` did). This
    is the hotkey-persistence read path used at startup and on selection
    restore; the stored format, the fallback-to-default behavior, and every
    other function in the file are unchanged, and no click/hotkey/scheduler
    code path was touched.
- Intentionally unchanged (sound as-is): the pure `ClickScheduler` deadline
  math (drift-free anchored rolling deadline, at most one catch-up click,
  CPS change within one new interval), the `WakeSource` strategy ladder and
  its bound/`WAIT_EVENT` handling, the worker's drain-after-every-wake
  invariant, `EventHandle`/`CommandEvent` ownership (`unsafe impl Send` is
  justified by single-owner lifetime), `SendInput`'s partial-failure release
  (best-effort, `GetLastError` captured before the release, success never
  claimed), the hotkey register-new-then-retire-old flow and same-binding
  no-op fast-path, the registry write paths (fresh, aligned `WideString`
  buffers; `KEY_SET_VALUE` rights; per-value `RegCreateKeyExW`), the UI
  (all spec'd elements present, nominal interval honestly labeled, no theme
  polling, default fluent style), and the release configuration
  (`windows_subsystem = "windows"` in release, `[profile.release] strip`).
- Unresolved / maintainer decision (not changed):
  - `SinClicker` is tracked as a gitlink (mode 160000) with no
    `.gitmodules` entry — a nested clone of the same repository that was
    committed by mistake (documented as pre-existing in Milestone 7).
    `git clone` leaves it as an empty directory. Removing it is a history
    decision (e.g. `git rm --cached SinClicker` as its own reviewed commit),
    not an audit change; it was left exactly as found.
  - `target/` is gitignored and untracked (the `target` directory visible in
    the working tree holds only build artifacts). No action needed.
- Validation (all run on this branch, 2026-10-10): `cargo fmt --check`
  pass; `cargo check --all-targets` pass; `cargo test` — 42 lib unit +
  4 integration pass (incl. the 100 CPS and 500 CPS wake probes);
  `cargo clippy --all-targets -- -D warnings` pass (clean, no warnings);
  `cargo build --release` pass. Release PE subsystem verified from the built
  binary's headers: `SUBSYSTEM:02 = GUI` (Windows GUI, no console), machine
  x64. No check required a skipped manual test: the launch/click/hotkey
  behaviors that the Milestone-5 UIA harness covers were not re-run here
  (they send real input), but the only code touched is the hotkey
  *read* path, whose behavior is unchanged for any stored value the app
  itself writes (ASCII REG_SZ, always correctly aligned in the new decode,
  which returns the identical string).
- Not run (deliberate, consistent with earlier milestones): the Milestone-5
  UIA harness (real clicks/hotkey presses); UIPI into an elevated target;
  live light/dark re-toggle.

## Milestone 11 — done (dependency review + update, audit 2026-11-12)

Branch `maintenance/dependency-review` from `main` @ `ae0fd3d` (clean tree at
branch time; single worktree; no tags touched). Focused maintenance: dependency
review only, no production code changes.

- Baseline: direct deps already at latest stable — `slint 1.18.1`,
  `slint-build 1.18.1` (build-dep), `windows 0.62.2` (features
  `Win32_Foundation`, `Win32_UI_Input_KeyboardAndMouse`,
  `Win32_UI_WindowsAndMessaging`, `Win32_System_Threading`,
  `Win32_System_Registry`, `Win32_Security`). Verified against the crates.io
  API (max_stable per crate) and the yank list (no yanked version in the tree;
  yanked `windows` releases are 0.15–0.61, not locked). `Cargo.toml` unchanged.
- Updated: `cargo update` (the full compatible patch/minor set, 561 crates
  scanned; e.g. `icu_* 2.3.0→2.4.0`, `wgpu* 30.0.1→30.0.2`,
  `tokio 1.53.2→1.54.1`, `zerocopy 0.8.59→0.8.63`,
  `cc 1.6.0→1.11.1`; dedupe of duplicate `objc2`/`windows-sys`/
  `windows-targets` plumbing). Only `Cargo.lock` changed
  (+299/−344 lines; all changed versions are compatible minor/patch); no
  direct-dependency version moved.
- Vulnerability check: `cargo audit v0.23.0` (installed for this task, with the
  maintainer's approval), freshly fetched RustSec advisory DB (1490 advisories,
  2026-11-12), network available. Result: **0 confirmed vulnerabilities**.
  6 "unmaintained" warnings, all transitive, all "no fixed upgrade available":
  `pin-utils 0.1.1` (via `spin_on` → `slint-build`/`slint-macros`,
  build-time only), `ttf-parser 0.25.1` (via `fontique` → `slint-build`,
  build-time only), and `bincode 2.0.1`, `zbus_names 4.3.5`, `zvariant 5.15.1`,
  `zvariant_derive 5.15.1` (slint's Linux D-Bus stack — not compiled for the
  x86_64-pc-windows-msvc target per `cargo tree -i`). No runtime exposure on
  the supported Windows x64 target; nothing suppressed or dismissed.
- Validation (all pass, 2026-11-12, x86_64-pc-windows-msvc host = the supported
  target): `cargo fmt --check`, `cargo check --all-targets`, `cargo test`
  (42 lib unit + 4 integration, incl. the 100/500 CPS wake probes),
  `cargo clippy --all-targets -- -D warnings`, `cargo build --release`,
  `cargo audit`. No production code touched, so the Milestone-5 UIA harness
  (real clicks/hotkeys) was not re-run — consistent with earlier milestones.
- Not committed (per instruction).

## Milestone 12 - done (production-readiness audit, 2026-11-15)

Branch `maintenance/production-readiness` from `main` @ `b08934b` (clean tree).

- Fixed: a failed `SendInput` click ended the worker thread (`break`). The UI
  showed the error and Stopped, but every later Start/hotkey press was silently
  ignored until the app was restarted (e.g. after a transient refusal such as a
  secure desktop/locked screen). The worker now stops clicking, reports the
  error, and stays alive so a later Start works. The click sender is injected
  into `worker_loop` (production passes `left_mouse_down_up`), with a mocked
  regression test (`a_failed_click_stops_clicking_but_the_worker_accepts_a_later_start`);
  no real input is sent. A wait failure in the wake backend still ends the worker.
- Doc fix: `hotkey::EventHandle::new` comment said manual-reset; the event is auto-reset.
- Re-reviewed, unchanged: CPS bounds/persistence, scheduler math, wake backend,
  hotkey lifecycle/shutdown order, unsafe boundaries, registry code, release GUI subsystem.
- Checks: see session report; the Milestone-5 UIA harness (real clicks) was not re-run.

## Status

All of SPEC.md v1 scope is merged on `main` (released as `v1.0.2.1` +
target-interval): window, clicker (CPS 1–500 with persistence), global
hotkey with supported-list customization and persistence, and the inline
nominal target-interval display. The click scheduler runs the wake-based
backend (waitable timer + command-event wake, QPC `Instant` deadline clock):
full 100 CPS in the in-process wake probe (100.0 wake/s) and a bounded 500
CPS (2 ms) wake probe. Milestone 10 was a senior-level audit of `main`; it
found and fixed one unsafe-boundary defect in the hotkey read path
(misaligned UTF-16 slice) and confirmed everything else unchanged. Its
branch is uncommitted, per instruction.

## Audit (2026-11-26) — branch `maintenance/audit-fixes`

- Fixed: clicks are skipped while the pointer is over SinClicker's own window
  (`win_input::pointer_is_over_own_window`). Before, starting with the mouse
  made the first simulated click land on the Start/Stop button and toggle
  clicking straight back off; a pointer on the CPS arrows changed the rate.
  Earlier verification used UIA Invoke, which never exposed this.
- Fixed: removed Ctrl+Alt+Delete from the catalog (the secure attention
  sequence never reaches an app hotkey). A stored value falls back to the default.
- Fixed: hotkey ids now cycle within `1..=0xBFFF` (the old global counter
  could leave the range) and are owned by the hotkey thread.
- Fixed: a successful hotkey change now clears a stale error banner.
- Refactor: one owned `win_event::Event` (`Arc`, closes on `Drop`) replaces
  the two hand-closed copyable event wrappers; `ClickScheduler` is the single
  source of truth for running state; registry I/O uses `RegGetValueW` /
  `RegSetKeyValueW`; catalog uses `windows` crate `MOD_*`/`VK_*` constants;
  removed unused `parse_display`/`format_display`/`click_interval`; UI-thread
  callbacks no longer hop through `invoke_from_event_loop`; CPS range is
  passed to the UI from Rust.
- Checks: `cargo clippy --all-targets -- -D warnings`, `cargo test`,
  `cargo build --release` pass; release binary launches and closes with exit 0.
- Slint now builds with the software renderer only (default-features off):
  release working set ~74 MB -> ~22 MB, private memory ~80 MB -> ~4.5 MB.
- Not verified by hand: real mouse Start with the pointer over the window.

## Custom hotkey (2026-11-26) — PR #11

- The predefined hotkey list is replaced by a recorder: click the hotkey field
  and press a combination. `settings::HotkeyChoice` is a validated
  modifiers + virtual-key pair with canonical text (`Ctrl+Alt+F6`), so
  bindings saved by earlier versions still parse. Keys other than F1–F24 need
  Ctrl or Alt. F12, Windows-key combinations, Ctrl+Alt+Delete, Escape and Tab
  are refused. `win_hotkey::vk_from_key_text` maps Slint key text to virtual
  keys (`VkKeyScanW` for characters).
- Pressing the current hotkey while recording ends recording instead of
  toggling clicking.
- Checks: fmt, clippy, `cargo test` (42 pass). Release build driven by hand:
  record, refuse, register + persist, Esc, same-hotkey path.
- Screenshot refreshed in the reorganization PR.

## Repository reorganization (2026-11-26)

- `.agent/AGENTS.md` (greenfield "build the app" prompt for OpenCode) is now
  a root `AGENTS.md` maintenance guide: module map, validation commands,
  invariants, known pitfalls. `CLAUDE.md` imports it, so Claude Code loads it
  automatically.
- `.agent/SPEC.md` -> `docs/SPEC.md`, updated for custom hotkeys, with its
  stale layout section replaced by a pointer to `AGENTS.md`.
  `.agent/PROGRESS.md` -> `docs/HISTORY.md`. `.agent/VALIDATION.md` was
  merged into `AGENTS.md`.
- No code changes.

## README rewrite (2026-12-01)

- README.md restructured after the layout of the fivefilters-full-text-rss-docker README: centered header with badges and screenshot, features, quick start, usage, limitations, build from source, contributing, license.
- Docs only; no code changes, so no cargo checks were run. The release/download badges and the `sinclicker.exe` release asset link were not checked in a browser.


## Release profile: smaller binary (2026-12-02)

- Asked for "100x faster, half the code gone". Neither is available: the
  scheduler already hits the CPS cap (see Milestone 10 audit) and every module
  is a stated requirement. Did the safe part: a size-favoring release profile.
- `Cargo.toml` only: `lto = "fat"`, `codegen-units = 1`, `opt-level = "s"`.
  `panic` left at unwind so join failures are still logged, not aborted.
- Release exe (same machine): 13,050,880 B -> 11,327,488 (LTO+cgu1) ->
  9,526,272 (+`s`, chosen) / 8,806,912 (`z`, rejected: -0.7 MB more, worst for
  the software renderer). Net -27%.
- Working set 23.5 -> 22.7 MB, private 5.3 -> 5.4 MB (3 launches each, 4 s
  after start). Release build takes ~1 min instead of ~19 s.
- Checks: `cargo fmt --check`, `clippy -D warnings`, `cargo test` and
  `cargo test --release` (39 unit + integration, incl. live wake probes),
  release launched, responded, closed cleanly.
- Not verified: real clicks (the Milestone-5 UIA harness); the UI was not
  inspected visually, only launched and closed.
- No code removed: clippy/tests found no dead code; `WindowsError.code` stays.
