use std::fs;
use std::path::Path;
use std::time::Duration;

use tracing::warn;

use crate::engine::overlay::OverlayRuntime;
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::prefix::{
    HEADLESS_DLL_OVERRIDES, isolated_wine_env, isolated_wine_env_remove, run_wine_with_timeout,
};

fn decode_reg_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let mut units = Vec::with_capacity(rest.len() / 2);
        for chunk in rest.as_chunks::<2>().0 {
            units.push(u16::from_le_bytes(*chunk));
        }
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn is_winedbg_section(header: &str) -> bool {
    // Strip optional Wine timestamp after ']' (e.g. `[Software\\Wine\\WineDbg] 1700000000`)
    let inner = match header.strip_prefix('[').and_then(|s| s.split(']').next()) {
        Some(s) => s.trim(),
        None => return false,
    };
    let normalized = inner.replace("\\\\", "\\").to_ascii_lowercase();
    normalized == r"software\wine\winedbg"
}

pub fn user_reg_has_crash_dialog_disabled(prefix_dir: &Path) -> Result<bool> {
    let reg_path = prefix_dir.join("user.reg");
    if !reg_path.is_file() {
        return Ok(false);
    }

    let bytes = fs::read(&reg_path).map_err(|source| PhotonError::Io {
        path: reg_path,
        source,
    })?;
    let text = decode_reg_bytes(&bytes);

    let mut in_winedbg = false;
    for raw_line in text.lines() {
        let line = raw_line.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{FFFD}');
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            in_winedbg = is_winedbg_section(line);
            continue;
        }
        if !in_winedbg {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let k = key.trim().to_ascii_lowercase();
            let v = val.trim().to_ascii_lowercase();
            if k == "\"showcrashdialog\"" && v == "dword:00000000" {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

pub fn ensure_crash_dialog_disabled(
    overlay: &OverlayRuntime,
    prefix_dir: &Path,
    paths: &PhotonPaths,
) -> Result<()> {
    if user_reg_has_crash_dialog_disabled(prefix_dir)? {
        return Ok(());
    }

    let envs = isolated_wine_env(paths, prefix_dir, HEADLESS_DLL_OVERRIDES);
    let env_remove = isolated_wine_env_remove();
    run_wine_with_timeout(
        &overlay.wine_bin,
        &[
            "reg",
            "add",
            r"HKCU\Software\Wine\WineDbg",
            "/v",
            "ShowCrashDialog",
            "/t",
            "REG_DWORD",
            "/d",
            "0",
            "/f",
        ],
        &overlay.wineserver_bin,
        &envs,
        &env_remove,
        Duration::from_secs(30),
    )?;

    if let Err(err) = run_wine_with_timeout(
        &overlay.wineserver_bin,
        &["-w"],
        &overlay.wineserver_bin,
        &envs,
        &env_remove,
        Duration::from_secs(30),
    ) {
        warn!(error = %err, "wineserver -w failed while flushing ShowCrashDialog registry edit");
    }

    if !user_reg_has_crash_dialog_disabled(prefix_dir)? {
        return Err(PhotonError::CommandFailed {
            cmd: "ensure_crash_dialog_disabled".to_string(),
            details: format!(
                "ShowCrashDialog=0 was not found in {}",
                prefix_dir.join("user.reg").display()
            ),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn detects_crash_dialog_flag_in_winedbg_section_only() {
        let tmp = TempDir::new().expect("tempdir");
        let reg = tmp.path().join("user.reg");

        // Missing file -> false
        assert!(!user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        // Matching section with NUL/non-UTF-8 bytes, whitespace, and mixed case -> true
        fs::write(
            &reg,
            b"WINE REGISTRY Version 2\n\0\xff[Software\\\\Wine\\\\WineDbg] 1700000000\n\"ShowCrashDialog\" = DWORD:00000000\n\0",
        )
        .expect("write user.reg");
        assert!(user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        // Wrong section -> false
        fs::write(
            &reg,
            b"WINE REGISTRY Version 2\n[Software\\\\Other\\\\Section]\n\"ShowCrashDialog\"=dword:00000000\n",
        )
        .expect("write user.reg");
        assert!(!user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        // Enabled value -> false
        fs::write(
            &reg,
            b"WINE REGISTRY Version 2\n[Software\\\\Wine\\\\WineDbg]\n\"ShowCrashDialog\"=dword:00000001\n",
        )
        .expect("write user.reg");
        assert!(!user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        // UTF-16LE with BOM -> true
        let utf16_text = "Windows Registry Editor Version 5.00\r\n[Software\\Wine\\WineDbg]\r\n\"ShowCrashDialog\"=dword:00000000\r\n";
        let mut utf16_bytes = vec![0xFF, 0xFE];
        for unit in utf16_text.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&reg, utf16_bytes).expect("write utf16 reg");
        assert!(user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());
    }
}
