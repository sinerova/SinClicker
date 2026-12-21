//! Source-level guards for the project's standing rules. These replace prose
//! that used to be prose in AGENTS.md: a violation fails `cargo test` with the rule
//! it broke, instead of relying on a reader to remember it.

use std::fs;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// `(relative path, contents)` of every `src/*.rs`.
fn sources() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(root().join("src")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            out.push((format!("src/{name}"), fs::read_to_string(&path).unwrap()));
        }
    }
    out.sort();
    out
}

/// Code without `//` comments, so rules about *calls* don't trip on prose.
fn strip_comments(text: &str) -> String {
    text.lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_absent(files: &[(String, String)], needles: &[&str], why: &str) {
    for (name, text) in files {
        let code = strip_comments(text);
        for needle in needles {
            assert!(!code.contains(needle), "{name} uses `{needle}`: {why}");
        }
    }
}

/// Modules that may hold `unsafe` (the Win32 surfaces, plus the registry code
/// in `settings` and the hotkey message pump). Anything else is a rule break.
const UNSAFE_MODULES: &[&str] = &[
    "src/hotkey.rs",
    "src/settings.rs",
    "src/win_event.rs",
    "src/win_hotkey.rs",
    "src/win_input.rs",
    "src/win_scheduler.rs",
];

#[test]
fn unsafe_is_confined_to_the_win32_modules() {
    for (name, text) in sources() {
        let allowed = UNSAFE_MODULES.contains(&name.as_str());
        let code = strip_comments(&text);
        let opts_in = code.contains("allow(unsafe_code)");
        let has_unsafe = code.contains("unsafe ");
        assert_eq!(
            opts_in, allowed,
            "{name}: `#![allow(unsafe_code)]` belongs only in {UNSAFE_MODULES:?}"
        );
        if !allowed {
            assert!(!has_unsafe, "{name}: `unsafe` outside {UNSAFE_MODULES:?}");
        }
    }
}

/// Integration tests that may use raw Win32 `unsafe` (to observe what the app
/// really stored). Anything else should go through the public `settings` API.
const UNSAFE_TESTS: &[&str] = &["settings_persistence.rs"];

#[test]
fn integration_tests_stay_off_raw_win32() {
    for entry in fs::read_dir(root().join("tests")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name == "repo_rules.rs" || path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let code = strip_comments(&fs::read_to_string(&path).unwrap());
        let raw = code.contains("allow(unsafe_code)") || code.contains("unsafe ");
        assert_eq!(
            raw,
            UNSAFE_TESTS.contains(&name.as_str()),
            "tests/{name}: raw `unsafe` Win32 calls belong only in {UNSAFE_TESTS:?}; test persistence through `settings::save_*`/`load_*`"
        );
    }
}

#[test]
fn every_module_explains_itself() {
    for (name, text) in sources() {
        assert!(
            text.trim_start().starts_with("//!") || name == "src/lib.rs" || name == "src/main.rs",
            "{name}: start the file with a `//!` summary of what the module owns"
        );
    }
}

#[test]
fn clicking_never_busy_waits_or_touches_timer_resolution() {
    let files: Vec<_> = sources()
        .into_iter()
        .map(|(n, t)| {
            // The only sleep allowed is the polling helper inside unit tests.
            let prod = t.split("#[cfg(test)]").next().unwrap().to_owned();
            (n, prod)
        })
        .collect();
    assert_absent(
        &files,
        &[
            "timeBeginPeriod",
            "timeEndPeriod",
            "NtSetTimerResolution",
            "thread::sleep",
            "spin_loop",
            "yield_now",
        ],
        "sleep until the next deadline or a command; never spin, poll, or change the system timer resolution",
    );
}

#[test]
fn input_is_only_left_button_sendinput_without_elevation_or_injection() {
    let mut files = sources();
    files.push(("build.rs".into(), read("build.rs")));
    assert_absent(
        &files,
        &[
            "mouse_event",
            "keybd_event",
            "SetCursorPos",
            "MOUSEEVENTF_MIDDLE",
            "MOUSEEVENTF_XDOWN",
            "WriteProcessMemory",
            "CreateRemoteThread",
            "SetWindowsHookEx",
            "ShellExecute",
            "requireAdministrator",
        ],
        "only SendInput left down/up, no drivers/injection/elevation",
    );
    // With swapped mouse buttons, the physical right button is the left click.
    for (name, text) in &files {
        let code = strip_comments(text);
        assert!(
            !code.contains("MOUSEEVENTF_RIGHT")
                || (name == "src/win_input.rs" && code.contains("SM_SWAPBUTTON")),
            "{name}: the right button may only be sent to left-click when Windows has the buttons swapped"
        );
    }
}

#[test]
fn ui_thread_is_only_reached_through_main() {
    // Background threads must not touch Slint types; main.rs hops over with
    // `upgrade_in_event_loop`.
    for name in ["src/clicker.rs", "src/hotkey.rs"] {
        assert!(
            !read(name).contains("slint"),
            "{name}: the worker/hotkey threads stay off the UI; report via the callback"
        );
    }
    let main = read("src/main.rs");
    assert_eq!(
        main.matches("set_running(").count(),
        1,
        "the worker is the single authority on running state: set it only from the WorkerEvent callback"
    );
}

#[test]
fn shutdown_stops_the_hotkey_before_the_worker() {
    let main = read("src/main.rs");
    let hotkey = main.find("hotkey.shutdown()").expect("hotkey.shutdown()");
    let worker = main.find("worker.shutdown()").expect("worker.shutdown()");
    assert!(
        hotkey < worker,
        "shut the hotkey thread down first so no toggle can reach a stopped worker"
    );
}

#[test]
fn ui_follows_the_system_theme_with_no_continuous_animation() {
    // Reading the scheme (`==`) is fine; assigning it is not. Finite one-shot
    // state-change `animate` transitions are allowed; continuous/looping
    // animations (`iteration-count`) and `Timer`s are forbidden.
    let ui = strip_comments(&read("ui/app.slint")).replace("==", "EQ");
    assert!(
        ui.contains("Palette"),
        "system theme and accent come from Palette"
    );
    for needle in [
        "Timer",
        "iteration-count",
        "color-scheme:",
        "color-scheme =",
    ] {
        assert!(
            !ui.contains(needle),
            "ui/app.slint contains `{needle}`: no timers/continuous animations and no forced color scheme"
        );
    }
    assert!(
        read("build.rs").contains("with_style(\"fluent\""),
        "build.rs must select the fluent style explicitly"
    );
    let all = [sources(), vec![("build.rs".into(), read("build.rs"))]].concat();
    assert_absent(
        &all,
        &["RegNotifyChangeKeyValue", "AppsUseLightTheme"],
        "no theme polling or registry watchers; Slint follows the system theme",
    );
}

#[test]
fn slint_defaults_match_the_rust_cps_range() {
    use sinclicker::clicker::{DEFAULT_CPS, MAX_CPS, MIN_CPS};
    let ui = read("ui/app.slint");
    let prop = |name: &str| -> i32 {
        let key = format!("property <int> {name}:");
        let rest = ui.split(&key).nth(1).unwrap_or_else(|| panic!("{key}"));
        rest.split(';').next().unwrap().trim().parse().unwrap()
    };
    assert_eq!(prop("min-cps"), MIN_CPS);
    assert_eq!(prop("max-cps"), MAX_CPS);
    assert_eq!(prop("cps"), DEFAULT_CPS);
    let main = read("src/main.rs");
    assert!(main.contains("set_min_cps(MIN_CPS)") && main.contains("set_max_cps(MAX_CPS)"));
}

/// Parses `key = ...` names out of one `[section]` of Cargo.toml.
fn manifest_section(manifest: &str, section: &str) -> Vec<String> {
    let mut in_section = false;
    let mut keys = Vec::new();
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == format!("[{section}]");
        } else if in_section && !line.starts_with('#') {
            if let Some((key, _)) = line.split_once('=') {
                keys.push(key.trim().to_owned());
            }
        }
    }
    keys
}

#[test]
fn dependencies_stay_minimal() {
    let manifest = read("Cargo.toml");
    assert_eq!(
        manifest_section(&manifest, "dependencies"),
        ["slint", "windows"]
    );
    assert_eq!(
        manifest_section(&manifest, "build-dependencies"),
        ["slint-build"]
    );
    assert!(
        manifest_section(&manifest, "dev-dependencies").is_empty(),
        "no dev-dependencies: tests use std only"
    );
    let slint = manifest.lines().find(|l| l.starts_with("slint =")).unwrap();
    assert!(slint.contains("default-features = false"), "{slint}");
    assert!(
        slint.contains("renderer-software"),
        "software renderer only (about 22 MB vs 74 MB)"
    );
    assert!(
        !slint.contains("femtovg") && !slint.contains("skia"),
        "{slint}"
    );
}

/// `windows` crate features that exist only because another feature's
/// signatures need them, so no source path mentions them.
const TRANSITIVE_WINDOWS_FEATURES: &[&str] = &["Win32_Security"];

#[test]
fn windows_features_are_all_used() {
    let manifest = read("Cargo.toml");
    let line = manifest
        .lines()
        .find(|l| l.starts_with("windows ="))
        .unwrap();
    let features = line
        .split("features = [")
        .nth(1)
        .unwrap()
        .split(']')
        .next()
        .unwrap();
    let source: String = sources()
        .into_iter()
        .map(|(_, t)| t)
        .chain(
            fs::read_dir(root().join("tests"))
                .unwrap()
                .map(|e| fs::read_to_string(e.unwrap().path()).unwrap()),
        )
        .collect();
    for feature in features
        .split(',')
        .map(|f| f.trim().trim_matches('"'))
        .filter(|f| !f.is_empty())
    {
        if TRANSITIVE_WINDOWS_FEATURES.contains(&feature) {
            continue;
        }
        let path = feature.replace('_', "::");
        assert!(
            source.contains(&path),
            "windows feature `{feature}` is enabled but no code uses `{path}`; remove it"
        );
    }
}
