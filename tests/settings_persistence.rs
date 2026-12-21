//! End-to-end persistence of the CPS and hotkey settings through real registry
//! calls. Windows redirects `HKEY_CURRENT_USER` to a scratch key for this
//! process, so the user's own settings are never touched, not even when the
//! test is interrupted. One test function, because the redirection is
//! process-wide.

#![allow(unsafe_code)] // raw registry calls, for the redirection and to plant bad values

use sinclicker::clicker::{DEFAULT_CPS, MAX_CPS, MIN_CPS};
use sinclicker::settings::{
    load_cps, load_hotkey_display, resolve_startup_cps, resolve_startup_hotkey, save_cps,
    save_hotkey_display, DEFAULT_HOTKEY,
};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW,
    RegOverridePredefKey, RegSetKeyValueW, HKEY, HKEY_CURRENT_USER, KEY_ALL_ACCESS, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_DWORD,
};

const SUBKEY: PCWSTR = w!("Software\\SinClicker");
const CPS_VALUE: PCWSTR = w!("Cps");
const HOTKEY_VALUE: PCWSTR = w!("Hotkey");

/// Redirects `HKEY_CURRENT_USER` to an empty scratch key until dropped.
struct ScratchRegistry {
    key: HKEY,
    path: HSTRING,
}

impl ScratchRegistry {
    fn new() -> Self {
        let path = HSTRING::from(format!("Software\\SinClickerTest-{}", std::process::id()));
        let mut key = HKEY::default();
        // SAFETY: `path` is a live NUL-terminated string and `key` receives
        // the opened key.
        let created = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &path,
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_ALL_ACCESS,
                None,
                &mut key,
                None,
            )
        };
        assert_eq!(created.0, 0, "could not create the scratch key");
        let scratch = ScratchRegistry { key, path };
        // SAFETY: `key` is open until `drop`, which ends the redirection.
        let redirected = unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, Some(key)) };
        assert_eq!(redirected.0, 0, "could not redirect HKEY_CURRENT_USER");
        scratch
    }

    /// The CPS value as stored under the scratch key itself.
    fn stored_cps(&self) -> Option<u32> {
        let (mut value, mut size) = (0u32, 4u32);
        // SAFETY: `value` is writable for the `size` bytes stated.
        let status = unsafe {
            RegGetValueW(
                self.key,
                SUBKEY,
                CPS_VALUE,
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast()),
                Some(&mut size),
            )
        };
        (status.0 == 0).then_some(value)
    }
}

impl Drop for ScratchRegistry {
    fn drop(&mut self) {
        // SAFETY: ends the redirection first, so that `path` names the scratch
        // key again; `key` is closed only here.
        unsafe {
            let _ = RegOverridePredefKey(HKEY_CURRENT_USER, None);
            let _ = RegCloseKey(self.key);
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &self.path);
        }
    }
}

fn delete_value(name: PCWSTR) {
    // SAFETY: both names are static NUL-terminated strings.
    let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, SUBKEY, name) };
    assert_eq!(status.0, 0, "could not delete a value");
}

fn set_raw_value(name: PCWSTR, kind: REG_VALUE_TYPE, bytes: &[u8]) {
    // SAFETY: both names are static NUL-terminated strings, and `bytes` is
    // readable for the length stated.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            SUBKEY,
            name,
            kind.0,
            Some(bytes.as_ptr().cast()),
            bytes.len() as u32,
        )
    };
    assert_eq!(status.0, 0, "could not write a raw value");
}

#[test]
fn settings_persist_and_fall_back() {
    let scratch = ScratchRegistry::new();

    // ---- First launch: nothing stored
    assert_eq!(load_cps(), None);
    assert_eq!(resolve_startup_cps(load_cps()), DEFAULT_CPS);
    assert_eq!(load_hotkey_display(), None);
    assert_eq!(resolve_startup_hotkey(None), DEFAULT_HOTKEY);

    // ---- CPS: in-range values round-trip, through the scratch key
    for cps in [MIN_CPS, DEFAULT_CPS, MAX_CPS, 250] {
        save_cps(cps).expect("save_cps must succeed");
        assert_eq!(scratch.stored_cps(), Some(cps as u32), "not redirected");
        assert_eq!(load_cps(), Some(cps));
        assert_eq!(resolve_startup_cps(load_cps()), cps);
    }

    // ---- CPS: a missing value, the wrong type and out-of-range numbers fall
    // back to the default
    delete_value(CPS_VALUE);
    assert_eq!(load_cps(), None);
    set_raw_value(CPS_VALUE, REG_SZ, &[b'1', 0, b'0', 0, 0, 0]);
    assert_eq!(load_cps(), None, "REG_SZ in Cps must be rejected");
    for bad in [0, 501, 999] {
        save_cps(bad).expect("save_cps accepts any i32");
        assert_eq!(load_cps(), Some(bad));
        assert_eq!(resolve_startup_cps(load_cps()), DEFAULT_CPS);
    }

    // ---- Hotkey: valid bindings round-trip
    for display in ["Ctrl+Alt+F6", "F8", "Ctrl+Shift+Alt+F9", "Ctrl+Num5"] {
        save_hotkey_display(display).expect("save_hotkey_display must succeed");
        assert_eq!(load_hotkey_display().as_deref(), Some(display));
        assert_eq!(
            resolve_startup_hotkey(load_hotkey_display().as_deref()).display(),
            display
        );
    }

    // ---- Hotkey: missing, empty, oversized and wrong-typed values are ignored
    delete_value(HOTKEY_VALUE);
    assert_eq!(load_hotkey_display(), None);
    for unusable in ["", &"A".repeat(80)] {
        save_hotkey_display(unusable).expect("save_hotkey_display accepts any string");
        assert_eq!(load_hotkey_display(), None);
    }
    set_raw_value(HOTKEY_VALUE, REG_DWORD, &42u32.to_le_bytes());
    assert_eq!(load_hotkey_display(), None, "REG_DWORD must be rejected");

    // ---- Hotkey: readable but invalid bindings resolve to the default
    for invalid in ["Ctrl+Alt+Delete", "garbage"] {
        save_hotkey_display(invalid).expect("save_hotkey_display accepts any string");
        assert_eq!(load_hotkey_display().as_deref(), Some(invalid));
        assert_eq!(
            resolve_startup_hotkey(load_hotkey_display().as_deref()),
            DEFAULT_HOTKEY
        );
    }
}
