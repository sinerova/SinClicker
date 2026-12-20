//! End-to-end persistence of CPS and hotkey settings against the real per-user
//! registry (`HKCU\Software\SinClicker`). One sequential test function, because
//! both values share that registry key: every mutation is followed by a read
//! through the real `save_*`/`load_*`/`resolve_startup_*` code paths, and a
//! drop-guard restores the user's prior values (type + bytes) or removes them
//! (and the key itself if it did not exist before the test).

#![allow(unsafe_code)] // raw registry reads/writes, to snapshot/restore and verify storage

use sinclicker::clicker::{DEFAULT_CPS, MAX_CPS, MIN_CPS};
use sinclicker::settings::{
    load_cps, load_hotkey_display, resolve_startup_cps, resolve_startup_hotkey, save_cps,
    save_hotkey_display, DEFAULT_HOTKEY,
};

use windows::core::HSTRING;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};

const SUBKEY: &str = "Software\\SinClicker";
const CPS_VALUE: &str = "Cps";
const HOTKEY_VALUE: &str = "Hotkey";

struct WideString(Vec<u16>);

impl WideString {
    fn new(s: &str) -> Self {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        WideString(v)
    }
    fn ptr(&mut self) -> windows::core::PWSTR {
        windows::core::PWSTR(self.0.as_mut_ptr())
    }
}

/// Owned registry key handle closed automatically on drop, even on panic.
struct OwnedKey(HKEY);

impl Drop for OwnedKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened by `open_key_for_write`; this is its sole
        // close site.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

/// Opens (creating) the settings key for writing.
fn open_key_for_write() -> OwnedKey {
    let mut subkey = WideString::new(SUBKEY);
    // SAFETY: HKEY is a plain handle value; zero means "no key" until a Reg* call fills it.
    let mut hkey: HKEY = unsafe { core::mem::zeroed() };
    // SAFETY: `subkey` is a live NUL-terminated UTF-16 string; `RegCreateKeyExW`
    // writes its result into `hkey`; null class/security attributes are valid
    // per the Win32 contract. `WIN32_ERROR(0)` means success.
    let code = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.ptr(),
            Some(0),
            windows::core::PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    assert_eq!(code.0, 0, "could not open the settings key");
    OwnedKey(hkey)
}

/// Queries a raw stored value (type + payload bytes), or `None` when absent.
fn query_raw(hkey: HKEY, name: &str) -> Option<(u32, Vec<u8>)> {
    let mut value = WideString::new(name);
    let mut size: u32 = 0;
    // SAFETY: a null data buffer with a size out-param asks only for the
    // stored value's size.
    if unsafe { RegQueryValueExW(hkey, value.ptr(), None, None, None, Some(&mut size)) }.0 != 0 {
        return None;
    }
    let mut data_type: REG_VALUE_TYPE = REG_VALUE_TYPE(0);
    let mut buf = vec![0u8; size as usize];
    // SAFETY: `buf` is exactly `size` bytes and outlives the query;
    // `data_type` outlives the query too.
    if unsafe {
        RegQueryValueExW(
            hkey,
            value.ptr(),
            None,
            Some(&mut data_type),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    }
    .0 != 0
    {
        return None;
    }
    buf.truncate(size as usize);
    Some((data_type.0, buf))
}

fn delete_value(hkey: HKEY, name: &str) {
    let mut value = WideString::new(name);
    // SAFETY: `value` is a live NUL-terminated UTF-16 string; the removal is
    // best-effort (the value may already be absent).
    let _ = unsafe { RegDeleteValueW(hkey, value.ptr()) };
}

fn set_raw_value(hkey: HKEY, name: &str, kind: REG_VALUE_TYPE, bytes: &[u8]) {
    let value_name = HSTRING::from(name);
    // SAFETY: `hkey` is open for `KEY_SET_VALUE`, `value_name` is a live
    // UTF-16 string, and `bytes` outlives the call.
    let code = unsafe { RegSetValueExW(hkey, &value_name, None, kind, Some(bytes)) };
    assert_eq!(code.0, 0, "could not write registry value {name}");
}

/// Restores a single value to its prior raw payload or deletes it when absent.
fn restore_value(name: &str, prior: &Option<(u32, Vec<u8>)>) {
    let value_name = HSTRING::from(name);
    let mut subkey = WideString::new(SUBKEY);
    if let Some((typ, bytes)) = prior {
        // SAFETY: HKEY is a plain handle value; zero means "no key" until a Reg* call fills it.
        let mut hkey: HKEY = unsafe { core::mem::zeroed() };
        // SAFETY: `subkey` is a live NUL-terminated UTF-16 string;
        // `RegCreateKeyExW` writes its result into `hkey`.
        let code = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.ptr(),
                Some(0),
                windows::core::PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        };
        assert_eq!(code.0, 0, "could not open the settings key for restore");
        // SAFETY: `(typ, bytes)` came straight back from `RegQueryValueExW`,
        // so it is a consistent registry payload that outlives the call.
        let code =
            unsafe { RegSetValueExW(hkey, &value_name, None, REG_VALUE_TYPE(*typ), Some(bytes)) };
        // SAFETY: `hkey` was opened above; this is its last use.
        let _ = unsafe { RegCloseKey(hkey) };
        assert_eq!(code.0, 0, "could not restore the prior {name} value");
    } else {
        // SAFETY: HKEY is a plain handle value; zero means "no key" until a Reg* call fills it.
        let mut hkey: HKEY = unsafe { core::mem::zeroed() };
        // SAFETY: `subkey` is a live NUL-terminated UTF-16 string; the key may be absent.
        let code = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.ptr(),
                Some(0),
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if code.0 == 0 {
            // SAFETY: `value_name` is a valid value name; best-effort removal.
            let _ = unsafe { RegDeleteValueW(hkey, &value_name) };
            // SAFETY: `hkey` was opened above; this is its last use.
            let _ = unsafe { RegCloseKey(hkey) };
        }
    }
}

#[cfg(target_os = "windows")]
#[test]
fn settings_persist_and_fall_back() {
    // ---- snapshot the user's prior CPS and Hotkey values; restore on drop
    let mut subkey = WideString::new(SUBKEY);
    // SAFETY: HKEY is a plain handle value; zero means "no key" until a Reg* call fills it.
    let mut hkey: HKEY = unsafe { core::mem::zeroed() };
    // SAFETY: `subkey` is a live NUL-terminated UTF-16 string; `RegOpenKeyExW`
    // writes its result into `hkey`. The key may be absent (first launch).
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.ptr(),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    assert!(open.0 == 0 || open.0 == 2, "RegOpenKeyExW: {}", open.0);

    let key_existed = open.0 == 0;
    let (prior_cps, prior_hotkey) = if key_existed {
        let cps = query_raw(hkey, CPS_VALUE);
        let hotkey = query_raw(hkey, HOTKEY_VALUE);
        // SAFETY: `hkey` was opened above; close it before any write or restore.
        let _ = unsafe { RegCloseKey(hkey) };
        (cps, hotkey)
    } else {
        (None, None)
    };

    struct Restorer {
        key_existed: bool,
        prior_cps: Option<(u32, Vec<u8>)>,
        prior_hotkey: Option<(u32, Vec<u8>)>,
    }
    impl Drop for Restorer {
        fn drop(&mut self) {
            restore_value(CPS_VALUE, &self.prior_cps);
            restore_value(HOTKEY_VALUE, &self.prior_hotkey);
            if !self.key_existed {
                let mut subkey = WideString::new(SUBKEY);
                // SAFETY: `subkey` is a live NUL-terminated UTF-16 string; remove
                // the empty key we created so the test leaves no registry trace.
                let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, subkey.ptr()) };
            }
        }
    }

    let _guard = Restorer {
        key_existed,
        prior_cps,
        prior_hotkey,
    };

    // Declared after `_guard` so Rust drops (and closes) `write_key` before
    // `_guard` runs restoration, even if an assertion panics.
    let write_key = open_key_for_write();

    // ---- CPS: in-range round-trips
    for cps in [MIN_CPS, DEFAULT_CPS, MAX_CPS, 250] {
        save_cps(cps).expect("save_cps must succeed");
        assert_eq!(load_cps(), Some(cps), "load_cps after save_cps({cps})");
        assert_eq!(
            resolve_startup_cps(load_cps()),
            cps,
            "resolve_startup_cps after save_cps({cps})"
        );
    }

    // ---- CPS: absent value and wrong type fall back to default
    delete_value(write_key.0, CPS_VALUE);
    assert_eq!(load_cps(), None, "absent CPS value must read as None");
    assert_eq!(resolve_startup_cps(load_cps()), DEFAULT_CPS);

    let wrong_str: Vec<u8> = "10"
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    set_raw_value(write_key.0, CPS_VALUE, REG_SZ, &wrong_str);
    assert_eq!(load_cps(), None, "REG_SZ in Cps value must be rejected");
    assert_eq!(resolve_startup_cps(load_cps()), DEFAULT_CPS);

    // ---- CPS: out-of-range stored values read back verbatim, resolve to default
    for bad in [0i32, 501, 999] {
        save_cps(bad).expect("save_cps accepts any i32");
        assert_eq!(load_cps(), Some(bad), "store of {bad} must be readable");
        assert_eq!(
            resolve_startup_cps(load_cps()),
            DEFAULT_CPS,
            "stored {bad} must resolve to the default"
        );
    }

    // ---- Hotkey: valid round-trips
    for display in ["Ctrl+Alt+F6", "F8", "Ctrl+Shift+Alt+F9", "Ctrl+A"] {
        save_hotkey_display(display).expect("save_hotkey_display must succeed");
        assert_eq!(
            load_hotkey_display().as_deref(),
            Some(display),
            "load_hotkey_display after save_hotkey_display({display:?})"
        );
        assert_eq!(
            resolve_startup_hotkey(load_hotkey_display().as_deref()).display(),
            display
        );
    }

    // ---- Hotkey: absent, empty, oversized, and wrong-typed values read as None
    delete_value(write_key.0, HOTKEY_VALUE);
    assert_eq!(load_hotkey_display(), None);
    assert_eq!(
        resolve_startup_hotkey(load_hotkey_display().as_deref()),
        DEFAULT_HOTKEY
    );

    save_hotkey_display("").expect("saving empty string succeeds");
    assert_eq!(
        load_hotkey_display(),
        None,
        "empty string must read as None"
    );

    // Longer than MAX_STORED_DISPLAY_UNITS (64): exercises the heap-fallback
    // write path in `save_hotkey_display` and the size limit in `load_hotkey_display`.
    let oversized = "A".repeat(80);
    save_hotkey_display(&oversized).expect("saving oversized string succeeds");
    assert_eq!(
        load_hotkey_display(),
        None,
        "oversized hotkey string must be ignored on load"
    );
    assert_eq!(
        resolve_startup_hotkey(load_hotkey_display().as_deref()),
        DEFAULT_HOTKEY
    );

    set_raw_value(write_key.0, HOTKEY_VALUE, REG_DWORD, &42u32.to_le_bytes());
    assert_eq!(
        load_hotkey_display(),
        None,
        "REG_DWORD in Hotkey value must be rejected"
    );

    // ---- Hotkey: invalid/reserved strings read back, resolve to default
    for invalid in ["Ctrl+Alt+Delete", "garbage"] {
        save_hotkey_display(invalid).expect("save_hotkey_display accepts arbitrary strings");
        assert_eq!(load_hotkey_display().as_deref(), Some(invalid));
        assert_eq!(
            resolve_startup_hotkey(load_hotkey_display().as_deref()),
            DEFAULT_HOTKEY
        );
    }
}
