use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::engine::overlay::OverlayRuntime;
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::prefix::{HEADLESS_DLL_OVERRIDES, isolated_wine_env, run_wine_with_timeout};

pub fn user_reg_has_crash_dialog_disabled(prefix_dir: &Path) -> Result<bool> {
    let reg_path = prefix_dir.join("user.reg");
    if !reg_path.is_file() {
        return Ok(false);
    }

    let bytes = fs::read(&reg_path).map_err(|source| PhotonError::Io {
        path: reg_path,
        source,
    })?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.contains("\"ShowCrashDialog\"=dword:00000000"))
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
        Duration::from_secs(30),
    )?;

    let _ = run_wine_with_timeout(
        &overlay.wineserver_bin,
        &["-w"],
        &overlay.wineserver_bin,
        &envs,
        Duration::from_secs(30),
    );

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
    fn detects_crash_dialog_flag_with_binary_and_nul_bytes() {
        let tmp = TempDir::new().expect("tempdir");
        let reg = tmp.path().join("user.reg");

        fs::write(
            &reg,
            b"WINE REGISTRY Version 2\n\0\xff[Software\\\\Wine\\\\WineDbg]\n\"ShowCrashDialog\"=dword:00000000\n\0",
        )
        .expect("write user.reg");
        assert!(user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        fs::write(
            &reg,
            b"WINE REGISTRY Version 2\n\"ShowCrashDialog\"=dword:00000001\n",
        )
        .expect("write user.reg");
        assert!(!user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());
    }
}
