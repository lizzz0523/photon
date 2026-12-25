use std::fs;
use std::path::Path;
use std::time::Duration;

use tracing::warn;

use crate::engine::overlay::OverlayRuntime;
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::prefix::{
    HEADLESS_DLL_OVERRIDES, isolated_wine_env_for_arch, isolated_wine_env_remove_for_arch,
    run_wine_with_timeout,
};
use crate::recipe::PrefixArch;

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

fn normalize_reg_path(path: &str) -> String {
    path.trim().replace("\\\\", "\\").to_ascii_lowercase()
}

fn section_matches(header: &str, target_section: &str) -> bool {
    // Strip optional Wine timestamp after the final ']' (handles exe names containing ']').
    let inner = match header.strip_prefix('[').and_then(|s| s.rsplit_once(']')) {
        Some((inner, _)) => inner,
        None => return false,
    };
    normalize_reg_path(inner) == normalize_reg_path(target_section)
}

#[cfg(any(target_os = "macos", test))]
const MACOS_CJK_FONT_CANDIDATES: &[&str] = &[
    "STHeiti",
    "STSong",
    "PingFang SC",
    "Hiragino Sans GB",
    "Arial Unicode MS",
];

#[cfg(any(target_os = "macos", test))]
const CJK_REPLACEMENT_TARGETS: &[&str] = &[
    "SimSun",
    "NSimSun",
    "SimHei",
    "Microsoft YaHei",
    "Microsoft YaHei UI",
];

#[cfg(any(target_os = "macos", test))]
const SYSTEM_FONTS_SECTION: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Fonts";
#[cfg(any(target_os = "macos", test))]
const WINE_FONT_REPLACEMENTS_SECTION: &str = r"Software\Wine\Fonts\Replacements";

fn read_reg_file_value(
    reg_path: &Path,
    section: &str,
    value_name: &str,
) -> Result<Option<String>> {
    if !fs::symlink_metadata(reg_path).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }

    let bytes = fs::read(reg_path).map_err(|source| PhotonError::Io {
        path: reg_path.to_path_buf(),
        source,
    })?;
    let text = decode_reg_bytes(&bytes);
    let target_key = format!("\"{}\"", value_name.trim().to_ascii_lowercase());

    let mut in_section = false;
    let mut last_match: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{FFFD}');
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            in_section = section_matches(line, section);
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((key, val)) = line.split_once('=')
            && key.trim().to_ascii_lowercase() == target_key
        {
            last_match = Some(val.trim().to_string());
        }
    }

    Ok(last_match)
}

/// Read a raw value from `<prefix_dir>/user.reg` within a specific registry section.
/// Matches both section path (normalizing `\\` vs `\`) and quoted value name case-insensitively.
/// Uses last-writer-wins semantics when duplicate keys appear in a section.
pub(super) fn read_reg_value(
    prefix_dir: &Path,
    section: &str,
    value_name: &str,
) -> Result<Option<String>> {
    read_reg_file_value(&prefix_dir.join("user.reg"), section, value_name)
}

pub(super) fn ensure_reg_files_not_symlinks(prefix_dir: &Path) -> Result<()> {
    super::ensure_not_symlink(&prefix_dir.join("user.reg"), "prefix user.reg")?;
    super::ensure_not_symlink(&prefix_dir.join("system.reg"), "prefix system.reg")?;
    Ok(())
}

/// Detect the first available macOS CJK font registered in `<prefix_dir>/system.reg`.
/// Ignores `@`-prefixed vertical font keys and prefers ASCII CoreText family names.
#[cfg(any(target_os = "macos", test))]
fn detect_macos_cjk_font(prefix_dir: &Path) -> Result<Option<&'static str>> {
    const TT_SUFFIX: &[u8] = b" (truetype)";
    let reg_path = prefix_dir.join("system.reg");
    if !fs::symlink_metadata(&reg_path).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }

    let bytes = fs::read(&reg_path).map_err(|source| PhotonError::Io {
        path: reg_path,
        source,
    })?;
    let text = decode_reg_bytes(&bytes);

    let mut found = [false; MACOS_CJK_FONT_CANDIDATES.len()];
    let mut in_section = false;
    for raw_line in text.lines() {
        let line = raw_line.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{FFFD}');
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            in_section = section_matches(line, SYSTEM_FONTS_SECTION);
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((raw_key, _)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().trim_matches('"');
        if key.starts_with('@') {
            continue;
        }
        let base = if key.len() >= TT_SUFFIX.len()
            && key.as_bytes()[key.len() - TT_SUFFIX.len()..].eq_ignore_ascii_case(TT_SUFFIX)
        {
            &key[..key.len() - TT_SUFFIX.len()]
        } else {
            key
        };
        for (idx, candidate) in MACOS_CJK_FONT_CANDIDATES.iter().enumerate() {
            if candidate.eq_ignore_ascii_case(base) {
                found[idx] = true;
            }
        }
    }

    for (idx, &present) in found.iter().enumerate() {
        if present {
            return Ok(Some(MACOS_CJK_FONT_CANDIDATES[idx]));
        }
    }
    Ok(None)
}

#[cfg(any(target_os = "macos", test))]
fn has_non_empty_reg_value(prefix_dir: &Path, section: &str, value_name: &str) -> Result<bool> {
    let existing = read_reg_value(prefix_dir, section, value_name)?;
    Ok(existing
        .as_deref()
        .map(|v| v.trim().trim_matches('"').trim())
        .is_some_and(|v| !v.is_empty()))
}

/// Ensure Wine `HKCU\Software\Wine\Fonts\Replacements` maps common Windows Simplified Chinese
/// fonts to an available macOS CJK font from `system.reg`.
/// Respects any existing non-empty user override and makes zero `wine reg` calls when all
/// targets are already configured or no candidate font is present.
#[cfg(any(target_os = "macos", test))]
pub(super) fn ensure_macos_cjk_font_replacements(
    overlay: &OverlayRuntime,
    prefix_dir: &Path,
    paths: &PhotonPaths,
    arch: PrefixArch,
) -> Result<Option<&'static str>> {
    ensure_reg_files_not_symlinks(prefix_dir)?;

    let Some(font) = detect_macos_cjk_font(prefix_dir)? else {
        return Ok(None);
    };

    let mut missing = Vec::new();
    for &target in CJK_REPLACEMENT_TARGETS {
        if !has_non_empty_reg_value(prefix_dir, WINE_FONT_REPLACEMENTS_SECTION, target)? {
            missing.push(target);
        }
    }

    if missing.is_empty() {
        return Ok(Some(font));
    }

    let envs = isolated_wine_env_for_arch(paths, prefix_dir, HEADLESS_DLL_OVERRIDES, arch);
    let env_remove = isolated_wine_env_remove_for_arch(arch);
    for &target in &missing {
        run_wine_with_timeout(
            &overlay.wine_bin,
            &[
                "reg",
                "add",
                r"HKCU\Software\Wine\Fonts\Replacements",
                "/v",
                target,
                "/t",
                "REG_SZ",
                "/d",
                font,
                "/f",
            ],
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            Duration::from_secs(30),
        )?;
    }

    if let Err(err) = run_wine_with_timeout(
        &overlay.wineserver_bin,
        &["-w"],
        &overlay.wineserver_bin,
        &envs,
        &env_remove,
        Duration::from_secs(30),
    ) {
        warn!(error = %err, "wineserver -w failed while flushing macOS CJK font replacements");
    }

    for &target in &missing {
        if !has_non_empty_reg_value(prefix_dir, WINE_FONT_REPLACEMENTS_SECTION, target)? {
            return Err(PhotonError::CommandFailed {
                cmd: "ensure_macos_cjk_font_replacements".to_string(),
                details: format!(
                    "font replacement '{target}' was not found in {}",
                    prefix_dir.join("user.reg").display()
                ),
            });
        }
    }

    Ok(Some(font))
}

fn user_reg_has_crash_dialog_disabled(prefix_dir: &Path) -> Result<bool> {
    Ok(
        read_reg_value(prefix_dir, r"Software\Wine\WineDbg", "ShowCrashDialog")?
            .is_some_and(|v| v.eq_ignore_ascii_case("dword:00000000")),
    )
}

pub(super) fn ensure_crash_dialog_disabled(
    overlay: &OverlayRuntime,
    prefix_dir: &Path,
    paths: &PhotonPaths,
    arch: PrefixArch,
) -> Result<()> {
    ensure_reg_files_not_symlinks(prefix_dir)?;
    if user_reg_has_crash_dialog_disabled(prefix_dir)? {
        return Ok(());
    }

    let envs = isolated_wine_env_for_arch(paths, prefix_dir, HEADLESS_DLL_OVERRIDES, arch);
    let env_remove = isolated_wine_env_remove_for_arch(arch);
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
    fn read_reg_value_handles_sections_escaping_case_and_utf16le() {
        let tmp = TempDir::new().expect("tempdir");
        let reg = tmp.path().join("user.reg");

        assert_eq!(
            read_reg_value(tmp.path(), r"Software\Wine\WineDbg", "ShowCrashDialog").unwrap(),
            None
        );

        let content = b"WINE REGISTRY Version 2\n[Software\\\\Wine\\\\AppDefaults\\\\Launcher.exe\\\\DllOverrides] 1700000000\n\"d3d11\" = \"builtin\"\n[Software\\\\Wine\\\\WineDbg]\n\"ShowCrashDialog\" = DWORD:00000000\n";
        fs::write(&reg, content).unwrap();

        assert_eq!(
            read_reg_value(
                tmp.path(),
                r"software\wine\appdefaults\launcher.exe\dlloverrides",
                "D3D11"
            )
            .unwrap()
            .as_deref(),
            Some("\"builtin\"")
        );
        assert_eq!(
            read_reg_value(tmp.path(), r"Software\\Wine\\WineDbg", "showcrashdialog")
                .unwrap()
                .as_deref(),
            Some("DWORD:00000000")
        );
        assert_eq!(
            read_reg_value(tmp.path(), r"Software\Other", "d3d11").unwrap(),
            None
        );

        // Exe name containing ']' + last-writer-wins duplicate key + UTF-16LE
        let utf16_text = "Windows Registry Editor Version 5.00\r\n\
            [Software\\Wine\\AppDefaults\\Game[1].exe\\DllOverrides] 1700000000\r\n\
            \"d3d11\"=\"native\"\r\n\
            \"d3d11\"=\"builtin\"\r\n";
        let mut utf16_bytes = vec![0xFF, 0xFE];
        for unit in utf16_text.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&reg, utf16_bytes).unwrap();
        assert_eq!(
            read_reg_value(
                tmp.path(),
                r"Software\Wine\AppDefaults\Game[1].exe\DllOverrides",
                "d3d11"
            )
            .unwrap()
            .as_deref(),
            Some("\"builtin\"")
        );
    }

    #[test]
    fn detects_crash_dialog_flag_in_winedbg_section_only() {
        let tmp = TempDir::new().expect("tempdir");
        let reg = tmp.path().join("user.reg");

        assert!(!user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        fs::write(
            &reg,
            b"WINE REGISTRY Version 2\n\0\xff[Software\\\\Wine\\\\WineDbg] 1700000000\n\"ShowCrashDialog\" = DWORD:00000000\n\0",
        )
        .expect("write user.reg");
        assert!(user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        fs::write(
            &reg,
            b"WINE REGISTRY Version 2\n[Software\\\\Other\\\\Section]\n\"ShowCrashDialog\"=dword:00000000\n",
        )
        .expect("write user.reg");
        assert!(!user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        fs::write(
            &reg,
            b"WINE REGISTRY Version 2\n[Software\\\\Wine\\\\WineDbg]\n\"ShowCrashDialog\"=dword:00000001\n",
        )
        .expect("write user.reg");
        assert!(!user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());

        let utf16_text = "Windows Registry Editor Version 5.00\r\n[Software\\Wine\\WineDbg]\r\n\"ShowCrashDialog\"=dword:00000000\r\n";
        let mut utf16_bytes = vec![0xFF, 0xFE];
        for unit in utf16_text.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&reg, utf16_bytes).expect("write utf16 reg");
        assert!(user_reg_has_crash_dialog_disabled(tmp.path()).unwrap());
    }

    #[cfg(unix)]
    fn sh_single_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    #[test]
    fn detect_macos_cjk_font_prefers_ascii_coretext_families_and_ignores_vertical_at_entries() {
        let tmp = TempDir::new().expect("tempdir");
        let sys_reg = tmp.path().join("system.reg");

        // Missing system.reg -> None
        assert_eq!(detect_macos_cjk_font(tmp.path()).unwrap(), None);

        // Candidate present only in another section, with '@' vertical prefix, or ';'-commented -> None
        fs::write(
            &sys_reg,
            "WINE REGISTRY Version 2\n\
             [Software\\\\Other\\\\Fonts]\n\
             \"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\
             \"@STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n\
             ;\"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .unwrap();
        assert_eq!(detect_macos_cjk_font(tmp.path()).unwrap(), None);

        // Lowercase key matches STHeiti
        fs::write(
            &sys_reg,
            "WINE REGISTRY Version 2\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts] 1700000000\n\
             \"stheiti (truetype)\"=\"STXIHEI.ttf\"\n",
        )
        .unwrap();
        assert_eq!(detect_macos_cjk_font(tmp.path()).unwrap(), Some("STHeiti"));

        // Verify exact priority order: STHeiti > STSong > PingFang SC > Hiragino Sans GB > Arial Unicode MS
        for (i, &expected) in MACOS_CJK_FONT_CANDIDATES.iter().enumerate() {
            let mut body = String::from(
                "WINE REGISTRY Version 2\n\
                 [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n",
            );
            for cand in MACOS_CJK_FONT_CANDIDATES.iter().skip(i).rev() {
                body.push_str(&format!("\"{cand} (TrueType)\"=\"mock.ttf\"\n"));
            }
            fs::write(&sys_reg, body).unwrap();
            assert_eq!(detect_macos_cjk_font(tmp.path()).unwrap(), Some(expected));
        }

        // UTF-16LE fallback to STSong when STHeiti absent
        let utf16_text = "Windows Registry Editor Version 5.00\r\n\
             [Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts]\r\n\
             \"PingFang SC (TrueType)\"=\"PingFang.ttc\"\r\n\
             \"STSong (TrueType)\"=\"STSONG.ttf\"\r\n";
        let mut utf16_bytes = vec![0xFF, 0xFE];
        for unit in utf16_text.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&sys_reg, utf16_bytes).unwrap();
        assert_eq!(detect_macos_cjk_font(tmp.path()).unwrap(), Some("STSong"));
    }

    #[cfg(unix)]
    fn write_strict_reg_mocks(
        dir: &Path,
        wine_log: &Path,
        srv_log: &Path,
    ) -> OverlayRuntime {
        use std::os::unix::fs::PermissionsExt;

        let fake_wine = dir.join("fake_wine.sh");
        let fake_srv = dir.join("fake_wineserver.sh");
        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\n\
                 printf 'WINEARCH=%s %s\\n' \"${{WINEARCH-__UNSET__}}\" \"$*\" >> {wine_log}\n\
                 if [ \"$1\" = \"reg\" ] && [ \"$2\" = \"add\" ] && [ \"$3\" = 'HKCU\\Software\\Wine\\Fonts\\Replacements' ] && [ \"$4\" = \"/v\" ] && [ \"$6\" = \"/t\" ] && [ \"$7\" = \"REG_SZ\" ] && [ \"$8\" = \"/d\" ] && [ \"${{10}}\" = \"/f\" ]; then\n\
                   sec=$(printf '%s' \"$3\" | sed 's/^HKCU\\\\//; s/\\\\/\\\\\\\\/g')\n\
                   printf '\\n[%s]\\n\"%s\"=\"%s\"\\n' \"$sec\" \"$5\" \"$9\" >> \"$WINEPREFIX/user.reg\"\n\
                   exit 0\n\
                 fi\n\
                 exit 99\n",
                wine_log = sh_single_quote(wine_log),
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf 'WINEARCH=%s %s\\n' \"${{WINEARCH-__UNSET__}}\" \"$*\" >> {srv_log}\nexit 0\n",
                srv_log = sh_single_quote(srv_log),
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }
        OverlayRuntime {
            overlay_dir: dir.to_path_buf(),
            wine_root: dir.to_path_buf(),
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_macos_cjk_font_replacements_writes_missing_entries_and_is_idempotent() {
        let tmp = TempDir::new().expect("tempdir");
        let paths = PhotonPaths::resolve_from_env(
            Some(tmp.path().join("home").as_path()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        paths.ensure_dirs().unwrap();

        let pfx = tmp.path().join("pfx");
        fs::create_dir_all(&pfx).unwrap();
        fs::write(
            pfx.join("system.reg"),
            "WINE REGISTRY Version 2\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\
             \"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .unwrap();
        // Pre-populate:
        // - SimSun with a custom non-empty override (MUST be preserved)
        // - NSimSun with whitespace-only and SimHei with empty string (MUST be overwritten)
        // - A second section [Software\\Other] AFTER Fonts\Replacements
        fs::write(
            pfx.join("user.reg"),
            "WINE REGISTRY Version 2\n\
             [Software\\\\Wine\\\\Fonts\\\\Replacements]\n\
             \"SimSun\"=\"CustomUserFont\"\n\
             \"NSimSun\"=\"   \"\n\
             \"SimHei\"=\"\"\n\
             [Software\\\\Other]\n\
             \"Foo\"=\"Bar\"\n",
        )
        .unwrap();

        let calls_log = tmp.path().join("reg_calls.log");
        let srv_log = tmp.path().join("srv_calls.log");
        let overlay = write_strict_reg_mocks(tmp.path(), &calls_log, &srv_log);

        let first =
            ensure_macos_cjk_font_replacements(&overlay, &pfx, &paths, PrefixArch::Win64).unwrap();
        assert_eq!(first, Some("STHeiti"));
        let calls = fs::read_to_string(&calls_log).unwrap();
        let expected_targets = ["NSimSun", "SimHei", "Microsoft YaHei", "Microsoft YaHei UI"];
        let expected_lines: Vec<String> = expected_targets
            .iter()
            .map(|t| {
                format!(
                    r"WINEARCH=win64 reg add HKCU\Software\Wine\Fonts\Replacements /v {t} /t REG_SZ /d STHeiti /f"
                )
            })
            .collect();
        let actual_lines: Vec<&str> = calls.lines().collect();
        assert_eq!(actual_lines, expected_lines.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(
            fs::read_to_string(&srv_log).unwrap().lines().collect::<Vec<_>>(),
            vec!["WINEARCH=win64 -w"],
            "wineserver -w must be called exactly once with WINEARCH=win64"
        );
        assert_eq!(
            read_reg_value(&pfx, WINE_FONT_REPLACEMENTS_SECTION, "SimSun")
                .unwrap()
                .as_deref(),
            Some("\"CustomUserFont\"")
        );
        for target in expected_targets {
            assert_eq!(
                read_reg_value(&pfx, WINE_FONT_REPLACEMENTS_SECTION, target)
                    .unwrap()
                    .as_deref(),
                Some("\"STHeiti\""),
                "missing replacement for {target}"
            );
        }

        // Second run: makes 0 additional wine calls and 0 additional wineserver calls
        let second =
            ensure_macos_cjk_font_replacements(&overlay, &pfx, &paths, PrefixArch::Win64).unwrap();
        assert_eq!(second, Some("STHeiti"));
        assert_eq!(fs::read_to_string(&calls_log).unwrap().lines().count(), 4);
        assert_eq!(fs::read_to_string(&srv_log).unwrap().lines().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn macos_cjk_font_helpers_ignore_symlinks_handle_fresh_prefix_and_verify_writes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().expect("tempdir");
        let paths = PhotonPaths::resolve_from_env(
            Some(tmp.path().join("home").as_path()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        paths.ensure_dirs().unwrap();

        let calls_log = tmp.path().join("calls.log");
        let srv_log = tmp.path().join("srv_calls.log");
        let overlay = write_strict_reg_mocks(tmp.path(), &calls_log, &srv_log);

        // 1a. Symlinked system.reg -> Err(UnsafePath), 0 wine calls, 0 wineserver calls
        let ext = TempDir::new().unwrap();
        let ext_sys = ext.path().join("system.reg");
        let ext_usr = ext.path().join("user.reg");
        fs::write(
            &ext_sys,
            "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .unwrap();
        fs::write(&ext_usr, "DO-NOT-TOUCH\n").unwrap();
        let sym_sys_pfx = tmp.path().join("sym-sys-pfx");
        fs::create_dir_all(&sym_sys_pfx).unwrap();
        std::os::unix::fs::symlink(&ext_sys, sym_sys_pfx.join("system.reg")).unwrap();
        let err = ensure_macos_cjk_font_replacements(
            &overlay,
            &sym_sys_pfx,
            &paths,
            PrefixArch::Win64,
        )
        .expect_err("symlinked system.reg must be rejected");
        assert!(matches!(err, PhotonError::UnsafePath(_)), "err: {err}");
        assert!(!calls_log.exists());
        assert!(!srv_log.exists());

        // 1b. Normal system.reg + symlinked user.reg -> Err(UnsafePath), 0 wine/srv calls, external untouched
        let sym_usr_pfx = tmp.path().join("sym-usr-pfx");
        fs::create_dir_all(&sym_usr_pfx).unwrap();
        fs::write(
            sym_usr_pfx.join("system.reg"),
            "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&ext_usr, sym_usr_pfx.join("user.reg")).unwrap();
        let err = ensure_macos_cjk_font_replacements(
            &overlay,
            &sym_usr_pfx,
            &paths,
            PrefixArch::Win64,
        )
        .expect_err("symlinked user.reg must be rejected");
        assert!(matches!(err, PhotonError::UnsafePath(_)), "err: {err}");
        assert!(!calls_log.exists());
        assert!(!srv_log.exists());
        assert_eq!(fs::read_to_string(&ext_usr).unwrap(), "DO-NOT-TOUCH\n");

        // 1c. Dangling symlinks for user.reg and system.reg -> Err(UnsafePath), 0 wine/srv calls
        let missing_target = ext.path().join("does-not-exist.reg");
        let dangling_usr_pfx = tmp.path().join("dangling-usr-pfx");
        fs::create_dir_all(&dangling_usr_pfx).unwrap();
        std::os::unix::fs::symlink(&missing_target, dangling_usr_pfx.join("user.reg")).unwrap();
        let err = ensure_macos_cjk_font_replacements(
            &overlay,
            &dangling_usr_pfx,
            &paths,
            PrefixArch::Win64,
        )
        .expect_err("dangling user.reg symlink must be rejected");
        assert!(matches!(err, PhotonError::UnsafePath(_)), "err: {err}");
        assert!(!calls_log.exists());
        assert!(!srv_log.exists());

        let dangling_sys_pfx = tmp.path().join("dangling-sys-pfx");
        fs::create_dir_all(&dangling_sys_pfx).unwrap();
        std::os::unix::fs::symlink(&missing_target, dangling_sys_pfx.join("system.reg")).unwrap();
        let err = ensure_macos_cjk_font_replacements(
            &overlay,
            &dangling_sys_pfx,
            &paths,
            PrefixArch::Win64,
        )
        .expect_err("dangling system.reg symlink must be rejected");
        assert!(matches!(err, PhotonError::UnsafePath(_)), "err: {err}");
        assert!(!calls_log.exists());
        assert!(!srv_log.exists());

        // 2. system.reg with no CJK candidate returns Ok(None) and makes 0 wine/srv calls
        let empty_pfx = tmp.path().join("empty-pfx");
        fs::create_dir_all(&empty_pfx).unwrap();
        fs::write(
            empty_pfx.join("system.reg"),
            "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\"Arial (TrueType)\"=\"arial.ttf\"\n",
        )
        .unwrap();
        assert_eq!(
            ensure_macos_cjk_font_replacements(&overlay, &empty_pfx, &paths, PrefixArch::Win64)
                .unwrap(),
            None
        );
        assert!(!calls_log.exists());
        assert!(!srv_log.exists());

        // 3. Fresh wow64 prefix with NO user.reg writes all 5 exact entries with WINEARCH unset + 1 wineserver -w; second run is 0 calls
        let fresh_pfx = tmp.path().join("fresh-pfx");
        fs::create_dir_all(&fresh_pfx).unwrap();
        fs::write(
            fresh_pfx.join("system.reg"),
            "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .unwrap();
        assert_eq!(
            ensure_macos_cjk_font_replacements(&overlay, &fresh_pfx, &paths, PrefixArch::Wow64)
                .unwrap(),
            Some("STHeiti")
        );
        let expected_fresh: Vec<String> = CJK_REPLACEMENT_TARGETS
            .iter()
            .map(|t| {
                format!(
                    r"WINEARCH=__UNSET__ reg add HKCU\Software\Wine\Fonts\Replacements /v {t} /t REG_SZ /d STHeiti /f"
                )
            })
            .collect();
        assert_eq!(
            fs::read_to_string(&calls_log).unwrap().lines().collect::<Vec<_>>(),
            expected_fresh.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(
            fs::read_to_string(&srv_log).unwrap().lines().collect::<Vec<_>>(),
            vec!["WINEARCH=__UNSET__ -w"]
        );
        for target in CJK_REPLACEMENT_TARGETS {
            assert_eq!(
                read_reg_value(&fresh_pfx, WINE_FONT_REPLACEMENTS_SECTION, target)
                    .unwrap()
                    .as_deref(),
                Some("\"STHeiti\"")
            );
        }
        assert_eq!(
            ensure_macos_cjk_font_replacements(&overlay, &fresh_pfx, &paths, PrefixArch::Wow64)
                .unwrap(),
            Some("STHeiti")
        );
        assert_eq!(fs::read_to_string(&calls_log).unwrap().lines().count(), 5);
        assert_eq!(fs::read_to_string(&srv_log).unwrap().lines().count(), 1);

        // 4. Silent no-op mock wine flushes with wineserver -w then fails verification with CommandFailed
        let noop_wine = tmp.path().join("noop_wine.sh");
        let noop_srv_log = tmp.path().join("noop_srv.log");
        let noop_srv = tmp.path().join("noop_srv.sh");
        fs::write(&noop_wine, "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(
            &noop_srv,
            format!(
                "#!/bin/sh\nprintf 'WINEARCH=%s %s\\n' \"${{WINEARCH-__UNSET__}}\" \"$*\" >> {}\nexit 0\n",
                sh_single_quote(&noop_srv_log)
            ),
        )
        .unwrap();
        for s in [&noop_wine, &noop_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }
        let unapplied_pfx = tmp.path().join("unapplied-pfx");
        fs::create_dir_all(&unapplied_pfx).unwrap();
        fs::write(
            unapplied_pfx.join("system.reg"),
            "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .unwrap();
        let noop_overlay = OverlayRuntime {
            overlay_dir: tmp.path().to_path_buf(),
            wine_root: tmp.path().to_path_buf(),
            wine_bin: noop_wine,
            wineserver_bin: noop_srv,
        };
        let err = ensure_macos_cjk_font_replacements(
            &noop_overlay,
            &unapplied_pfx,
            &paths,
            PrefixArch::Win64,
        )
        .expect_err("silent no-op wine must fail verification");
        assert!(
            matches!(err, PhotonError::CommandFailed { ref cmd, .. } if cmd == "ensure_macos_cjk_font_replacements"),
            "unexpected error: {err}"
        );
        assert_eq!(
            fs::read_to_string(&noop_srv_log).unwrap().lines().collect::<Vec<_>>(),
            vec!["WINEARCH=win64 -w"]
        );
    }
}
