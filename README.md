<div align="center">

# SinClicker

**A tiny, honest autoclicker for Windows. 1–500 clicks per second, one global hotkey, no installer.**

Written in Rust with a native-feeling Slint window. It follows your system light/dark theme, stays small in memory, and never asks for administrator rights.

[![Release](https://img.shields.io/github/v/release/sinerova/SinClicker?label=release)](https://github.com/sinerova/SinClicker/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/sinerova/SinClicker/total?label=downloads)](https://github.com/sinerova/SinClicker/releases)
![Platform: Windows 11](https://img.shields.io/badge/platform-Windows%2011-0078D4?logo=windows11&logoColor=white)
![Rust 1.96+](https://img.shields.io/badge/rust-1.96%2B-DEA584?logo=rust&logoColor=white)
[![License: GPL v3+](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](LICENSE)

[Quick start](#quick-start) · [Usage](#usage) · [Features](#features) · [Limitations](#limitations) · [Build from source](#build-from-source) · [Contributing](#contributing) · [License](#license)

<img src="screenshots/screenshot.png" alt="The SinClicker window: a Start button, a clicks-per-second field showing 150 (6.7 ms), and the toggle hotkey Ctrl+Alt+F6" width="460">

</div>

---

Press a hotkey, and SinClicker left-clicks wherever your pointer is, up to 500 times a second. Press it again to stop. That's the whole product, and it's built to do that one job without surprises: the clicking state is always on screen, Stop is always reachable, and closing the window stops the clicking.

## Features

- **1–500 clicks per second**, typed in, stepped, dragged on the gauge or picked from the presets. The target interval (`1000 / CPS` ms) is shown next to it. It's the nominal target, not a measurement.
- **Global hotkey**, default <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>F6</kbd>, that works from any app. Record your own by clicking the hotkey field and pressing a combination.
- **Settings are remembered.** Your click rate and hotkey are restored on the next launch.
- **Never clicks itself.** Clicks are skipped while the pointer is over SinClicker's own window, so it can't press its own buttons.
- **Honest failure handling.** If the hotkey is taken by another app, SinClicker says so and leaves clicking as it was. It never silently switches to a different key.
- **Light on resources.** The worker sleeps until the next click is due. It never busy-waits and doesn't change the system timer resolution. The only thing it polls for, every 5 ms, is the release of the hotkey that started clicking, because Windows doesn't report that. The UI uses the software renderer: about 22 MB working set, against about 74 MB with the GPU renderer.
- **Follows your theme.** Light or dark, taken from Windows. No forced colors and no continuous animation.
- **Plain user-mode input.** Only `SendInput` left clicks, which stay left clicks if you've swapped the mouse buttons in Windows. No drivers, no injection, no elevation.

## Quick start

1. Download `sinclicker.exe` from the [latest release](https://github.com/sinerova/SinClicker/releases/latest).
2. Run it. There's no installer and no setup.
3. Move the pointer over the thing you want clicked, then press <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>F6</kbd>. Clicking begins when you let go of the keys, so the target doesn't see <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+click.

You can also press **Start** in the window. Because clicks are skipped over SinClicker's own window, move the pointer to the target after pressing it.

Prefer to build it yourself? See [Build from source](#build-from-source).

## Usage

| Action | How |
| --- | --- |
| Start or stop clicking | The **Start/Stop** button, or the global hotkey |
| Change the click rate | The **Clicks per second** field, 1–500 (type, or use the arrow keys), the −/+ buttons, the gauge or a preset |
| Change the hotkey | Click the hotkey field, then press the new combination. <kbd>Esc</kbd> cancels |
| Stop in an emergency | Press the hotkey, press **Stop**, or close the window |

**Hotkey rules.** F1–F24 can be used on their own. Any other key needs <kbd>Ctrl</kbd> or <kbd>Alt</kbd>. Numpad keys are separate from the same keys on the main keyboard. A few combinations are refused with a short reason, including F12, anything with the Windows key, <kbd>Ctrl</kbd>+<kbd>Alt</kbd>+<kbd>Del</kbd>, <kbd>Esc</kbd> and <kbd>Tab</kbd>.

A registered hotkey is delivered to SinClicker, not to the focused window, so it works while another app has focus.

## Limitations

> [!NOTE]
> SinClicker is a normal user-mode program and doesn't try to get around Windows' input protections.

- **Higher-integrity apps.** Windows (UIPI) may block simulated input from reaching apps that run as administrator. SinClicker doesn't elevate itself. If you need it to click in an elevated app, start SinClicker elevated yourself.
- **Real-world rate.** 500 CPS is what SinClicker *asks for*. How many clicks actually land depends on Windows scheduling and on how the target app handles input. Apps that read input at a fixed rate may miss some clicks.
- **Anti-cheat.** Many online games forbid autoclickers. Using one there can get you banned. That's your call and your risk.
- **Left button only**, at the current pointer position. No click-location picker, no other buttons, no profiles and no tray icon. This is deliberate.

## Build from source

You need Windows 11 (x64) and a stable Rust toolchain, 1.96 or newer, with the MSVC target.

```sh
git clone https://github.com/sinerova/SinClicker.git
cd SinClicker
cargo run --release
```

The release binary is at `target/release/sinclicker.exe`.

Before sending a change, run the same checks the project uses:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

The tests cover the click-cadence math, hotkey parsing and persistence. None of them performs a real mouse click.

## How it works

| Piece | Role |
| --- | --- |
| `src/clicker.rs` | The click cadence and the worker thread. The worker is the single authority on whether clicking is running |
| `src/hotkey.rs` | A dedicated thread that registers the hotkey and pumps its messages, off the UI thread |
| `src/settings.rs` | The hotkey model and persistence of click rate and hotkey in `HKCU\Software\SinClicker` |
| `src/win_*.rs` | Thin Win32 wrappers, one per concern, each `unsafe` block with a `// SAFETY:` comment |
| `ui/app.slint` | The whole UI, compiled by `build.rs` |

Closing the window ends the click worker before the window disappears, so nothing behind it gets clicked. Then the hotkey thread unregisters the hotkey, and both threads are joined.

## Contributing

Bug reports and focused pull requests are welcome. Please open an issue first for anything that changes behavior. `cargo test` enforces the rules a change has to keep (`tests/repo_rules.rs`): `unsafe` confinement, the dependency budget, the threading and shutdown model, and the theme.

## AI assistance

Development of this project was assisted by Qwen 3.8 27B, a large language model, running locally. This is a note of AI assistance during development. The model is not the project's author.

## License

Licensed under the [GNU General Public License v3.0 or later](LICENSE) (GPL-3.0-or-later).
