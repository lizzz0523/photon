use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use tracing::warn;

use crate::engine::overlay::OverlayRuntime;
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::prefix::registry::{ensure_reg_files_not_symlinks, read_reg_value};
use crate::prefix::{
    HEADLESS_DLL_OVERRIDES, isolated_wine_env_for_arch, isolated_wine_env_remove_for_arch,
    run_wine_with_timeout,
};
use crate::recipe::{PrefixArch, dll_override_to_registry_value, parse_dll_override_pairs};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppDefaultEntry {
    pub(crate) exe: String,
    pub(crate) dll: String,
    pub(crate) reg_mode: String,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct AppDefaultsTarget<'a> {
    pub(super) overlay: &'a OverlayRuntime,
    pub(super) prefix_dir: &'a Path,
    pub(super) paths: &'a PhotonPaths,
    pub(super) arch: PrefixArch,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct AppDefaultsSyncResult {
    pub(super) managed_app_defaults: BTreeMap<String, Vec<String>>,
    pub(super) managed_global_dll_overrides: Vec<String>,
}

pub(crate) fn normalize_dll_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower.strip_suffix(".dll").unwrap_or(&lower).to_string()
}

fn unquote_reg_sz(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        inner.to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn expand_app_defaults(overrides: &BTreeMap<String, String>) -> Result<Vec<AppDefaultEntry>> {
    // Deduplicate case-insensitively on (exe, dll) with deterministic sorting.
    let mut map: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    for (exe, spec) in overrides {
        for (dll, reg_mode) in parse_dll_override_pairs(spec)? {
            let norm_dll = normalize_dll_name(&dll);
            map.insert(
                (exe.to_ascii_lowercase(), norm_dll),
                (exe.clone(), reg_mode),
            );
        }
    }

    Ok(map
        .into_iter()
        .map(|((_, dll), (exe, reg_mode))| AppDefaultEntry { exe, dll, reg_mode })
        .collect())
}

pub(super) fn user_reg_has_appdefault(
    prefix_dir: &Path,
    exe: &str,
    dll: &str,
    expected_mode: &str,
) -> Result<bool> {
    let section = format!(r"Software\Wine\AppDefaults\{exe}\DllOverrides");
    let val = read_reg_value(prefix_dir, &section, &normalize_dll_name(dll))?;
    Ok(val.is_some_and(|raw| unquote_reg_sz(&raw).eq_ignore_ascii_case(expected_mode.trim())))
}

pub(super) fn user_reg_has_global_dll_override(
    prefix_dir: &Path,
    dll: &str,
    expected_mode: &str,
) -> Result<bool> {
    let val = read_reg_value(
        prefix_dir,
        r"Software\Wine\DllOverrides",
        &normalize_dll_name(dll),
    )?;
    Ok(val.is_some_and(|raw| unquote_reg_sz(&raw).eq_ignore_ascii_case(expected_mode.trim())))
}

fn stale_app_default_keys(
    previously_managed: &BTreeMap<String, Vec<String>>,
    desired: &[AppDefaultEntry],
) -> Vec<(String, String)> {
    let desired_set: BTreeSet<(String, String)> = desired
        .iter()
        .map(|e| (e.exe.to_ascii_lowercase(), e.dll.to_ascii_lowercase()))
        .collect();

    let mut stale = Vec::new();
    for (exe, dlls) in previously_managed {
        for dll in dlls {
            let key = (exe.to_ascii_lowercase(), normalize_dll_name(dll));
            if !desired_set.contains(&key) {
                stale.push((exe.clone(), normalize_dll_name(dll)));
            }
        }
    }
    stale
}

pub(super) fn sync_app_defaults(
    target: AppDefaultsTarget<'_>,
    desired_map: &BTreeMap<String, String>,
    previously_managed: &BTreeMap<String, Vec<String>>,
    backend_dll_overrides: &[(&'static str, &'static str)],
    previously_managed_global: &[String],
) -> Result<AppDefaultsSyncResult> {
    let AppDefaultsTarget {
        overlay,
        prefix_dir,
        paths,
        arch,
    } = target;
    ensure_reg_files_not_symlinks(prefix_dir)?;
    let desired = expand_app_defaults(desired_map)?;
    let stale = stale_app_default_keys(previously_managed, &desired);

    // For any DLL that is BOTH in backend.dll_overrides() AND overridden by at least one
    // AppDefaults entry, write the backend default into HKCU\Software\Wine\DllOverrides
    // so non-overridden executables (like the game itself) still use the backend when
    // runner omits that DLL from the higher-precedence WINEDLLOVERRIDES env var.
    let overridden_dlls: BTreeSet<String> = desired.iter().map(|e| e.dll.clone()).collect();
    let mut desired_global: BTreeMap<String, String> = BTreeMap::new();
    for (dll, mode) in backend_dll_overrides {
        let norm = normalize_dll_name(dll);
        if overridden_dlls.contains(&norm) {
            let reg_mode = dll_override_to_registry_value(mode)?;
            desired_global.insert(norm, reg_mode.to_string());
        }
    }

    let stale_global: Vec<String> = previously_managed_global
        .iter()
        .map(|d| normalize_dll_name(d))
        .filter(|d| !desired_global.contains_key(d))
        .collect();

    let envs = isolated_wine_env_for_arch(paths, prefix_dir, HEADLESS_DLL_OVERRIDES, arch);
    let env_remove = isolated_wine_env_remove_for_arch(arch);
    let mut mutated = false;

    for (exe, dll) in &stale {
        let key_path = format!(r"HKCU\Software\Wine\AppDefaults\{exe}\DllOverrides");
        let res = run_wine_with_timeout(
            &overlay.wine_bin,
            &["reg", "delete", &key_path, "/v", dll, "/f"],
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            Duration::from_secs(30),
        );
        if let Err(err) = res {
            warn!(exe = %exe, dll = %dll, error = %err, "reg delete for stale AppDefaults key returned non-zero (may already be absent)");
        }
        mutated = true;
    }

    for dll in &stale_global {
        let res = run_wine_with_timeout(
            &overlay.wine_bin,
            &[
                "reg",
                "delete",
                r"HKCU\Software\Wine\DllOverrides",
                "/v",
                dll,
                "/f",
            ],
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            Duration::from_secs(30),
        );
        if let Err(err) = res {
            warn!(dll = %dll, error = %err, "reg delete for stale global DllOverrides key returned non-zero (may already be absent)");
        }
        mutated = true;
    }

    for (dll, reg_mode) in &desired_global {
        if user_reg_has_global_dll_override(prefix_dir, dll, reg_mode)? {
            continue;
        }
        run_wine_with_timeout(
            &overlay.wine_bin,
            &[
                "reg",
                "add",
                r"HKCU\Software\Wine\DllOverrides",
                "/v",
                dll,
                "/t",
                "REG_SZ",
                "/d",
                reg_mode,
                "/f",
            ],
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            Duration::from_secs(30),
        )?;
        mutated = true;
    }

    for entry in &desired {
        if user_reg_has_appdefault(prefix_dir, &entry.exe, &entry.dll, &entry.reg_mode)? {
            continue;
        }
        let key_path = format!(r"HKCU\Software\Wine\AppDefaults\{}\DllOverrides", entry.exe);
        run_wine_with_timeout(
            &overlay.wine_bin,
            &[
                "reg",
                "add",
                &key_path,
                "/v",
                &entry.dll,
                "/t",
                "REG_SZ",
                "/d",
                &entry.reg_mode,
                "/f",
            ],
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            Duration::from_secs(30),
        )?;
        mutated = true;
    }

    let mut new_managed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in &desired {
        new_managed
            .entry(entry.exe.clone())
            .or_default()
            .push(entry.dll.clone());
    }
    let mut new_managed_global: BTreeSet<String> = desired_global.keys().cloned().collect();

    if mutated {
        if let Err(err) = run_wine_with_timeout(
            &overlay.wineserver_bin,
            &["-w"],
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            Duration::from_secs(30),
        ) {
            warn!(error = %err, "wineserver -w failed while flushing AppDefaults registry edits");
        }

        // Verify stale keys were actually deleted from user.reg; retain any that remain.
        for (exe, dll) in &stale {
            let section = format!(r"Software\Wine\AppDefaults\{exe}\DllOverrides");
            if read_reg_value(prefix_dir, &section, dll)?.is_some() {
                warn!(
                    exe = %exe,
                    dll = %dll,
                    "stale AppDefaults key still present in user.reg after reg delete; retaining as managed"
                );
                let list = new_managed.entry(exe.clone()).or_default();
                if !list.iter().any(|existing| existing.eq_ignore_ascii_case(dll)) {
                    list.push(dll.clone());
                }
            }
        }
        for dll in &stale_global {
            if read_reg_value(prefix_dir, r"Software\Wine\DllOverrides", dll)?.is_some() {
                warn!(
                    dll = %dll,
                    "stale global DllOverrides key still present in user.reg after reg delete; retaining as managed"
                );
                new_managed_global.insert(dll.clone());
            }
        }

        for (dll, reg_mode) in &desired_global {
            if !user_reg_has_global_dll_override(prefix_dir, dll, reg_mode)? {
                return Err(PhotonError::CommandFailed {
                    cmd: "sync_app_defaults".to_string(),
                    details: format!(
                        "global DllOverrides entry {dll}={reg_mode} not found in {}",
                        prefix_dir.join("user.reg").display()
                    ),
                });
            }
        }
        for entry in &desired {
            if !user_reg_has_appdefault(prefix_dir, &entry.exe, &entry.dll, &entry.reg_mode)? {
                return Err(PhotonError::CommandFailed {
                    cmd: "sync_app_defaults".to_string(),
                    details: format!(
                        "AppDefaults entry {}\\{}={} not found in {}",
                        entry.exe,
                        entry.dll,
                        entry.reg_mode,
                        prefix_dir.join("user.reg").display()
                    ),
                });
            }
        }
    }

    Ok(AppDefaultsSyncResult {
        managed_app_defaults: new_managed,
        managed_global_dll_overrides: new_managed_global.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn expand_app_defaults_splits_commas_strips_dll_and_dedups_case_insensitively() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "Launcher.exe".to_string(),
            "DXGI.DLL,d3d11=b; winmm=d".to_string(),
        );

        let entries = expand_app_defaults(&overrides).unwrap();
        assert_eq!(
            entries,
            vec![
                AppDefaultEntry {
                    exe: "Launcher.exe".to_string(),
                    dll: "d3d11".to_string(),
                    reg_mode: "builtin".to_string(),
                },
                AppDefaultEntry {
                    exe: "Launcher.exe".to_string(),
                    dll: "dxgi".to_string(),
                    reg_mode: "builtin".to_string(),
                },
                AppDefaultEntry {
                    exe: "Launcher.exe".to_string(),
                    dll: "winmm".to_string(),
                    reg_mode: "".to_string(),
                },
            ]
        );
    }

    #[test]
    fn user_reg_has_appdefault_checks_section_utf16_and_empty_mode() {
        let tmp = TempDir::new().unwrap();
        let reg = tmp.path().join("user.reg");

        fs::write(
            &reg,
            b"[Software\\\\Wine\\\\AppDefaults\\\\Other.exe\\\\DllOverrides]\n\"d3d11\"=\"builtin\"\n",
        )
        .unwrap();
        assert!(!user_reg_has_appdefault(tmp.path(), "Launcher.exe", "d3d11", "builtin").unwrap());

        let text = "Windows Registry Editor Version 5.00\r\n[Software\\Wine\\AppDefaults\\Launcher.exe\\DllOverrides]\r\n\"d3d11\"=\"builtin\"\r\n\"winmm\"=\"\"\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        for u in text.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(&reg, bytes).unwrap();
        assert!(user_reg_has_appdefault(tmp.path(), "Launcher.exe", "D3D11.dll", "builtin").unwrap());
        assert!(user_reg_has_appdefault(tmp.path(), "launcher.exe", "winmm", "").unwrap());
        assert!(!user_reg_has_appdefault(tmp.path(), "Launcher.exe", "d3d11", "native").unwrap());
    }

    #[test]
    fn stale_app_default_keys_computes_removed_entries() {
        let mut prev = BTreeMap::new();
        prev.insert(
            "Launcher.exe".to_string(),
            vec!["d3d11".to_string(), "dxgi".to_string()],
        );
        prev.insert("Old.exe".to_string(), vec!["d3d9".to_string()]);

        let desired = vec![AppDefaultEntry {
            exe: "Launcher.exe".to_string(),
            dll: "d3d11".to_string(),
            reg_mode: "builtin".to_string(),
        }];

        let stale = stale_app_default_keys(&prev, &desired);
        assert_eq!(
            stale,
            vec![
                ("Launcher.exe".to_string(), "dxgi".to_string()),
                ("Old.exe".to_string(), "d3d9".to_string()),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn sync_app_defaults_writes_global_backend_defaults_and_deletes_stale() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        let pfx = tmp.path().join("pfx");
        fs::create_dir_all(&pfx).unwrap();

        let cmd_log = tmp.path().join("reg_cmds.log");
        let srv_log = tmp.path().join("srv_cmds.log");
        let fake_wine = tmp.path().join("fake_wine.sh");
        let fake_srv = tmp.path().join("fake_srv.sh");

        // Mock wine script that logs every `reg` invocation with WINEARCH, parses exe name from $3,
        // adds keys into matching section, and actually removes lines on `reg delete`.
        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\nprintf 'WINEARCH=%s %s\\n' \"${{WINEARCH-__UNSET__}}\" \"$*\" >> '{}'\n\
                 reg_file=\"$WINEPREFIX/user.reg\"\n\
                 touch \"$reg_file\"\n\
                 sec=$(printf '%s' \"$3\" | sed 's/^HKCU\\\\//; s/\\\\/\\\\\\\\/g')\n\
                 if [ \"$2\" = \"add\" ]; then\n\
                   printf '[%s]\\n\"%s\"=\"%s\"\\n' \"$sec\" \"$5\" \"$9\" >> \"$reg_file\"\n\
                 elif [ \"$2\" = \"delete\" ]; then\n\
                   if [ \"${{PHOTON_MOCK_KEEP_STALE:-0}}\" != \"1\" ]; then\n\
                     grep -v \"\\\"$5\\\"=\" \"$reg_file\" > \"$reg_file.tmp\" || true\n\
                     mv \"$reg_file.tmp\" \"$reg_file\"\n\
                   fi\n\
                 fi\n",
                cmd_log.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf 'WINEARCH=%s %s\\n' \"${{WINEARCH-__UNSET__}}\" \"$*\" >> '{}'\nexit 0\n",
                srv_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let overlay = OverlayRuntime {
            overlay_dir: tmp.path().to_path_buf(),
            wine_root: tmp.path().to_path_buf(),
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
        };

        let mut desired = BTreeMap::new();
        desired.insert("Launcher.exe".to_string(), "d3d11=b;winmm=d".to_string());
        let mut prev = BTreeMap::new();
        prev.insert("Old.exe".to_string(), vec!["dxgi".to_string()]);
        let prev_global = vec!["dxgi".to_string()];

        // Seed stale entries in user.reg so we actually test deletion
        fs::write(
            pfx.join("user.reg"),
            "[Software\\\\Wine\\\\AppDefaults\\\\Old.exe\\\\DllOverrides]\n\"dxgi\"=\"builtin\"\n[Software\\\\Wine\\\\DllOverrides]\n\"dxgi\"=\"native,builtin\"\n",
        )
        .unwrap();

        let result = sync_app_defaults(
            AppDefaultsTarget {
                overlay: &overlay,
                prefix_dir: &pfx,
                paths: &paths,
                arch: PrefixArch::Win64,
            },
            &desired,
            &prev,
            &[("d3d11", "n,b"), ("dxgi", "n,b")],
            &prev_global,
        )
        .expect("sync should succeed");

        assert_eq!(result.managed_global_dll_overrides, vec!["d3d11".to_string()]);
        assert_eq!(
            result.managed_app_defaults.get("Launcher.exe"),
            Some(&vec!["d3d11".to_string(), "winmm".to_string()])
        );
        assert!(user_reg_has_appdefault(&pfx, "Launcher.exe", "winmm", "").unwrap());
        assert!(!user_reg_has_appdefault(&pfx, "Old.exe", "dxgi", "builtin").unwrap());
        assert!(!user_reg_has_global_dll_override(&pfx, "dxgi", "native,builtin").unwrap());
        let log_txt = fs::read_to_string(&cmd_log).unwrap();
        assert!(log_txt.contains("WINEARCH=win64 reg delete HKCU\\Software\\Wine\\AppDefaults\\Old.exe\\DllOverrides /v dxgi /f"));
        assert!(log_txt.contains("WINEARCH=win64 reg delete HKCU\\Software\\Wine\\DllOverrides /v dxgi /f"));
        assert!(log_txt.contains("WINEARCH=win64 reg add HKCU\\Software\\Wine\\DllOverrides /v d3d11 /t REG_SZ /d native,builtin /f"));
        assert!(log_txt.contains("WINEARCH=win64 reg add HKCU\\Software\\Wine\\AppDefaults\\Launcher.exe\\DllOverrides /v d3d11 /t REG_SZ /d builtin /f"));
        assert_eq!(
            fs::read_to_string(&srv_log).unwrap().lines().collect::<Vec<_>>(),
            vec!["WINEARCH=win64 -w"]
        );

        // Second identical run must be a pure idempotent skip (zero new reg commands)
        let len_before = fs::read_to_string(&cmd_log).unwrap().len();
        let second = sync_app_defaults(
            AppDefaultsTarget {
                overlay: &overlay,
                prefix_dir: &pfx,
                paths: &paths,
                arch: PrefixArch::Win64,
            },
            &desired,
            &result.managed_app_defaults,
            &[("d3d11", "n,b"), ("dxgi", "n,b")],
            &result.managed_global_dll_overrides,
        )
        .expect("idempotent sync");
        assert_eq!(second, result);
        assert_eq!(fs::read_to_string(&cmd_log).unwrap().len(), len_before);

        // Wow64 run leaves WINEARCH unset for both wine and wineserver
        fs::remove_file(&cmd_log).unwrap();
        fs::remove_file(&srv_log).unwrap();
        let mut wow64_desired = desired.clone();
        wow64_desired.insert("Helper.exe".to_string(), "dxgi=b".to_string());
        let wow64_res = sync_app_defaults(
            AppDefaultsTarget {
                overlay: &overlay,
                prefix_dir: &pfx,
                paths: &paths,
                arch: PrefixArch::Wow64,
            },
            &wow64_desired,
            &result.managed_app_defaults,
            &[("d3d11", "n,b"), ("dxgi", "n,b")],
            &result.managed_global_dll_overrides,
        )
        .expect("wow64 sync should succeed");
        let wow64_log = fs::read_to_string(&cmd_log).unwrap();
        assert!(
            wow64_log.contains("WINEARCH=__UNSET__ reg add HKCU\\Software\\Wine\\AppDefaults\\Helper.exe\\DllOverrides /v dxgi /t REG_SZ /d builtin /f"),
            "unexpected wow64 wine log:\n{wow64_log}"
        );
        assert!(
            !wow64_log.contains("WINEARCH=win64"),
            "wow64 must not force WINEARCH=win64:\n{wow64_log}"
        );
        assert_eq!(
            fs::read_to_string(&srv_log).unwrap().lines().collect::<Vec<_>>(),
            vec!["WINEARCH=__UNSET__ -w"]
        );

        // If a stale key fails to delete from user.reg, it must be retained as managed
        let fail_del_wine = tmp.path().join("fail_del_wine.sh");
        fs::write(&fail_del_wine, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(&fail_del_wine).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fail_del_wine, perms).unwrap();
        let fail_overlay = OverlayRuntime {
            wine_bin: fail_del_wine,
            ..overlay.clone()
        };
        let retained = sync_app_defaults(
            AppDefaultsTarget {
                overlay: &fail_overlay,
                prefix_dir: &pfx,
                paths: &paths,
                arch: PrefixArch::Wow64,
            },
            &BTreeMap::new(),
            &wow64_res.managed_app_defaults,
            &[("d3d11", "n,b")],
            &wow64_res.managed_global_dll_overrides,
        )
        .expect("sync with stuck stale key");
        assert!(retained.managed_app_defaults.contains_key("Launcher.exe"));
        assert!(retained.managed_global_dll_overrides.contains(&"d3d11".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn sync_app_defaults_rejects_symlinked_and_dangling_reg_files() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        let wine_log = tmp.path().join("wine.log");
        let srv_log = tmp.path().join("srv.log");
        let fake_wine = tmp.path().join("fake_wine.sh");
        let fake_srv = tmp.path().join("fake_srv.sh");
        fs::write(
            &fake_wine,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 0\n", wine_log.display()),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 0\n", srv_log.display()),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }
        let overlay = OverlayRuntime {
            overlay_dir: tmp.path().to_path_buf(),
            wine_root: tmp.path().to_path_buf(),
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
        };

        let ext = tmp.path().join("external.reg");
        fs::write(&ext, "DO-NOT-TOUCH\n").unwrap();
        let missing = tmp.path().join("missing.reg");
        let mut desired = BTreeMap::new();
        desired.insert("Launcher.exe".to_string(), "d3d11=b".to_string());

        for (name, file, target) in [
            ("sym-user", "user.reg", &ext),
            ("sym-sys", "system.reg", &ext),
            ("dangling-user", "user.reg", &missing),
            ("dangling-sys", "system.reg", &missing),
        ] {
            let pfx = tmp.path().join(name);
            fs::create_dir_all(&pfx).unwrap();
            std::os::unix::fs::symlink(target, pfx.join(file)).unwrap();
            let err = sync_app_defaults(
                AppDefaultsTarget {
                    overlay: &overlay,
                    prefix_dir: &pfx,
                    paths: &paths,
                    arch: PrefixArch::Wow64,
                },
                &desired,
                &BTreeMap::new(),
                &[],
                &[],
            )
            .expect_err("symlinked/dangling reg file must fail closed");
            assert!(matches!(err, PhotonError::UnsafePath(_)), "{name}: {err}");
            assert!(!wine_log.exists(), "{name}: must not invoke wine");
            assert!(!srv_log.exists(), "{name}: must not invoke wineserver");
        }
        assert_eq!(fs::read_to_string(&ext).unwrap(), "DO-NOT-TOUCH\n");
    }
}
