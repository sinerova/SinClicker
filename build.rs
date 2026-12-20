use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    // Fluent is stated, not defaulted: the UI follows the system light/dark
    // theme through `Palette` (checked by tests/repo_rules.rs).
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config)
        .expect("failed to compile ui/app.slint");

    embed_windows_icon();
}

/// Embeds `ui/icon.ico` into the Windows executable's resource table without
/// extra build-dependencies or relying on `rc.exe` in PATH by emitting a
/// standard 32-bit `.res` file (which MSVC `link.exe` links directly).
fn embed_windows_icon() {
    println!("cargo:rerun-if-changed=ui/icon.ico");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let ico = fs::read("ui/icon.ico").expect("failed to read ui/icon.ico");
    let res = build_icon_res(&ico).expect("ui/icon.ico is not a valid ICO file");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("sinclicker.res");
    write_if_changed(&res_path, &res);
    println!("cargo:rustc-link-arg-bin=sinclicker={}", res_path.display());
}

fn write_if_changed(path: &Path, bytes: &[u8]) {
    if fs::read(path).ok().as_deref() != Some(bytes) {
        fs::write(path, bytes).expect("failed to write Windows resource file");
    }
}

/// Converts a Windows `.ico` payload into a 32-bit `.res` binary containing
/// one `RT_ICON` resource per frame and one `RT_GROUP_ICON` directory (ID 1).
fn build_icon_res(ico: &[u8]) -> Result<Vec<u8>, &'static str> {
    if ico.len() < 6 {
        return Err("truncated ICONDIR header");
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let kind = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    if reserved != 0 || kind != 1 || count == 0 {
        return Err("unsupported ICONDIR header");
    }
    let dir_end = 6usize
        .checked_add(usize::from(count) * 16)
        .ok_or("ICONDIR overflow")?;
    if ico.len() < dir_end {
        return Err("truncated ICONDIRENTRY table");
    }

    let mut res = Vec::with_capacity(ico.len() + 256);
    // Mandatory 32-byte empty RES header identifying 32-bit resource format.
    push_res_record(&mut res, 0, 0, 0, 0, &[]);

    let mut group = Vec::with_capacity(6 + usize::from(count) * 14);
    group.extend_from_slice(&ico[0..6]);

    for idx in 0..count {
        let off = 6 + usize::from(idx) * 16;
        let entry = &ico[off..off + 16];
        let payload_len = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let payload_off = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let payload_end = payload_off
            .checked_add(payload_len)
            .ok_or("icon payload overflow")?;
        let payload = ico
            .get(payload_off..payload_end)
            .ok_or("icon payload out of bounds")?;

        let icon_id = idx + 1;
        const RT_ICON: u16 = 3;
        const MEM_FLAGS: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE
        const LANG_EN_US: u16 = 0x0409;
        push_res_record(&mut res, RT_ICON, icon_id, MEM_FLAGS, LANG_EN_US, payload);

        // GRPICONDIRENTRY: first 12 bytes of ICONDIRENTRY + 2-byte resource ID.
        group.extend_from_slice(&entry[0..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    const RT_GROUP_ICON: u16 = 14;
    const MEM_FLAGS: u16 = 0x1030;
    const LANG_EN_US: u16 = 0x0409;
    push_res_record(&mut res, RT_GROUP_ICON, 1, MEM_FLAGS, LANG_EN_US, &group);
    Ok(res)
}

fn push_res_record(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    let data_size = u32::try_from(data.len()).expect("resource payload exceeds u32");
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Ordinal type marker
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Ordinal name marker
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    // Align next record to a 4-byte boundary.
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
