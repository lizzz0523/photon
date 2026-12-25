use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::warn;

use crate::engine::download::{DownloadConfig, compute_file_sha256, download_file};
use crate::engine::overlay::OverlayRuntime;
use crate::engine::{read_toml_file, unique_staging_path, write_toml_file};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::prefix::snapshot::{allocate_auto_snapshot_id, create_snapshot};
use crate::prefix::{HEADLESS_DLL_OVERRIDES, PREFIX_MANIFEST, PrefixMetadata, kill_wineserver};
use crate::recipe::{PrefixArch, validate_dep_name, validate_game_id};

pub(crate) const WINETRICKS_VERSION: &str = "20260125";
const WINETRICKS_URL: &str =
    "https://raw.githubusercontent.com/Winetricks/winetricks/20260125/src/winetricks";
pub(crate) const WINETRICKS_SHA256: &str =
    "431f82fc74000e6c864409f1d8fb495d696c03928808e3e8acffc45179312a7b";

#[derive(Debug, Clone)]
pub(crate) struct DepsOptions {
    pub(crate) auto_snapshot: bool,
    pub(crate) winetricks_url: Option<String>,
    pub(crate) winetricks_sha256: Option<String>,
    pub(crate) use_proxy: bool,
    pub(crate) timeout_secs: u64,
}

impl Default for DepsOptions {
    fn default() -> Self {
        Self {
            auto_snapshot: true,
            winetricks_url: None,
            winetricks_sha256: None,
            use_proxy: true,
            timeout_secs: 300,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DepsInstallResult {
    pub(crate) installed_now: Vec<String>,
    pub(crate) already_installed: Vec<String>,
    pub(crate) snapshot_id: Option<String>,
}

pub fn ensure_winetricks(
    paths: &PhotonPaths,
    url_override: Option<&str>,
    sha256_override: Option<&str>,
    use_proxy: bool,
) -> Result<PathBuf> {
    let effective_sha256 = match sha256_override {
        Some(h) => Some(h),
        None if url_override.is_none() => Some(WINETRICKS_SHA256),
        None => None,
    };
    let effective_url = url_override.unwrap_or(WINETRICKS_URL);

    let dest = paths.winetricks_bin();
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            return Err(PhotonError::UnsafePath(format!(
                "refusing to execute or chmod symlinked winetricks path: {}",
                dest.display()
            )));
        }
        if meta.is_file() && meta.len() > 0 {
            let hash_ok = match effective_sha256 {
                Some(expected) => compute_file_sha256(&dest)?
                    .eq_ignore_ascii_case(expected.trim()),
                None => true,
            };
            if hash_ok {
                ensure_executable(&dest)?;
                return Ok(dest);
            }
            warn!(
                path = %dest.display(),
                "cached winetricks failed SHA256 verification; re-downloading"
            );
        }
    }

    if url_override.is_some() && sha256_override.is_none() {
        warn!(
            url = effective_url,
            "downloading custom winetricks URL without --winetricks-sha256 checksum pinning"
        );
    }

    let tools_dir = paths.tools_dir();
    fs::create_dir_all(&tools_dir).map_err(|source| PhotonError::Io {
        path: tools_dir,
        source,
    })?;

    let mut cfg = DownloadConfig::new(effective_url.to_string(), dest.clone());
    cfg.expected_sha256 = effective_sha256.map(str::to_string);
    cfg.workers = 1;
    cfg.use_proxy = use_proxy;

    let outcome = download_file(&cfg)?;
    ensure_executable(&outcome.path)?;
    Ok(outcome.path)
}

#[cfg(unix)]
fn ensure_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(path).map_err(|source| PhotonError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(PhotonError::UnsafePath(format!(
            "refusing to chmod symlink: {}",
            path.display()
        )));
    }
    let perms = fs::Permissions::from_mode(0o755);
    fs::set_permissions(path, perms).map_err(|source| PhotonError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(not(unix))]
fn ensure_executable(_path: &Path) -> Result<()> {
    Ok(())
}

/// Compute ordered, deduplicated dependencies not yet recorded in `installed` (case-insensitive).
fn pending_deps(desired: &[String], installed: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = installed
        .iter()
        .map(|d| d.trim().to_ascii_lowercase())
        .collect();
    let mut pending = Vec::new();
    for dep in desired {
        let trimmed = dep.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !lower.is_empty() && seen.insert(lower) {
            pending.push(trimmed.to_string());
        }
    }
    pending
}

/// Pure-std check for an executable on `$PATH` (zero subprocess spawn).
pub(crate) fn check_host_tool(name: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if fs::metadata(&candidate)
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
                {
                    return true;
                }
            }
            #[cfg(not(unix))]
            {
                return true;
            }
        }
    }
    false
}

fn winetricks_env(
    paths: &PhotonPaths,
    overlay: &OverlayRuntime,
    prefix_dir: &Path,
    arch: PrefixArch,
) -> Vec<(String, String)> {
    let mut envs = vec![
        ("WINE".to_string(), overlay.wine_bin.display().to_string()),
        (
            "WINESERVER".to_string(),
            overlay.wineserver_bin.display().to_string(),
        ),
        ("WINEPREFIX".to_string(), prefix_dir.display().to_string()),
        ("TMPDIR".to_string(), paths.tmp_dir().display().to_string()),
        (
            "XDG_CONFIG_HOME".to_string(),
            paths.config_dir.display().to_string(),
        ),
        (
            "XDG_DATA_HOME".to_string(),
            paths.data_dir.display().to_string(),
        ),
        (
            "XDG_CACHE_HOME".to_string(),
            paths.cache_dir.display().to_string(),
        ),
        (
            "WINETRICKS_CACHE".to_string(),
            paths
                .downloads_dir()
                .join("winetricks-cache")
                .display()
                .to_string(),
        ),
        (
            "WINEDLLOVERRIDES".to_string(),
            HEADLESS_DLL_OVERRIDES.to_string(),
        ),
        ("WINEDEBUG".to_string(), "-all".to_string()),
    ];
    if arch == PrefixArch::Win64 {
        envs.push(("WINEARCH".to_string(), "win64".to_string()));
    }
    envs
}

fn winetricks_env_remove(arch: PrefixArch) -> Vec<String> {
    let mut remove: Vec<String> = vec![
        "WINELOADER".to_string(),
        "WINEDLLPATH".to_string(),
        "WINEMSYNC".to_string(),
        "WINEESYNC".to_string(),
    ];
    if arch == PrefixArch::Wow64 {
        remove.push("WINEARCH".to_string());
    }
    // Strip any inherited host WINETRICKS_* overrides (our WINETRICKS_CACHE is re-applied after).
    for (k, _) in env::vars_os() {
        if let Some(name) = k.to_str()
            && name.starts_with("WINETRICKS_")
            && name != "WINETRICKS_CACHE"
        {
            remove.push(name.to_string());
        }
    }
    remove
}

fn run_dep_with_log(
    wt_str: &str,
    dep: &str,
    wineserver_bin: &Path,
    envs: &[(String, String)],
    env_remove: &[String],
    log_path: &Path,
    timeout: Duration,
) -> Result<()> {
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent).map_err(|source| PhotonError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let log_file = File::create(log_path).map_err(|source| PhotonError::Io {
        path: log_path.to_path_buf(),
        source,
    })?;
    let stderr_file = log_file.try_clone().map_err(|source| PhotonError::Io {
        path: log_path.to_path_buf(),
        source,
    })?;

    let mut cmd = Command::new("/bin/sh");
    cmd.args([wt_str, "-q", "-f", dep])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(stderr_file));
    for k in env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|source| PhotonError::Io {
        path: PathBuf::from("/bin/sh"),
        source,
    })?;

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                kill_wineserver(wineserver_bin, envs, env_remove);
                let tail = crate::prefix::read_tail_lossy(log_path, 2048);
                let details = if tail.is_empty() {
                    format!("{status} (log: {})", log_path.display())
                } else {
                    format!("{status} (log: {}); output: {tail}", log_path.display())
                };
                return Err(PhotonError::CommandFailed {
                    cmd: format!("winetricks {dep}"),
                    details,
                });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    kill_wineserver(wineserver_bin, envs, env_remove);
                    return Err(PhotonError::CommandFailed {
                        cmd: format!("winetricks {dep}"),
                        details: format!(
                            "timed out after {}s (log: {})",
                            timeout.as_secs(),
                            log_path.display()
                        ),
                    });
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                kill_wineserver(wineserver_bin, envs, env_remove);
                return Err(PhotonError::Io {
                    path: PathBuf::from("/bin/sh"),
                    source,
                });
            }
        }
    }
}

pub(crate) fn install_deps(
    paths: &PhotonPaths,
    overlay: &OverlayRuntime,
    game_id: &str,
    desired_deps: &[String],
    opts: DepsOptions,
) -> Result<DepsInstallResult> {
    validate_game_id(game_id)?;
    for dep in desired_deps {
        validate_dep_name(dep)?;
    }

    let game_dir = paths.game_prefix_dir(game_id);
    let pfx_dir = game_dir.join("pfx");
    let manifest_path = game_dir.join(PREFIX_MANIFEST);
    if !pfx_dir.is_dir() || !manifest_path.is_file() {
        return Err(PhotonError::PrefixNotFound(game_id.to_string()));
    }

    let mut meta: PrefixMetadata = read_toml_file(&manifest_path)?;
    let pending = pending_deps(desired_deps, &meta.installed_deps);
    let already_installed: Vec<String> = desired_deps
        .iter()
        .filter(|d| !pending.iter().any(|p| p.eq_ignore_ascii_case(d)))
        .cloned()
        .collect();

    if pending.is_empty() {
        return Ok(DepsInstallResult {
            installed_now: Vec::new(),
            already_installed,
            snapshot_id: None,
        });
    }

    let winetricks_path = ensure_winetricks(
        paths,
        opts.winetricks_url.as_deref(),
        opts.winetricks_sha256.as_deref(),
        opts.use_proxy,
    )?;

    let snapshot_id = if opts.auto_snapshot {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let name = allocate_auto_snapshot_id(
            paths,
            game_id,
            "pre-deps",
            dur.as_secs(),
            dur.as_millis(),
        );
        let note = format!("auto snapshot before installing deps: {}", pending.join(", "));
        let snap = create_snapshot(paths, game_id, Some(&name), Some(&note))?;
        Some(snap.id)
    } else {
        None
    };

    let wt_cache = paths.downloads_dir().join("winetricks-cache");
    fs::create_dir_all(&wt_cache).map_err(|source| PhotonError::Io {
        path: wt_cache,
        source,
    })?;

    let wt_str = winetricks_path.display().to_string();
    let envs = winetricks_env(paths, overlay, &pfx_dir, meta.arch);
    let env_remove = winetricks_env_remove(meta.arch);
    let timeout = Duration::from_secs(opts.timeout_secs);
    let mut installed_now = Vec::new();

    for dep in &pending {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let log_path = paths
            .logs_dir()
            .join(format!("deps-{game_id}-{dep}-{unix_ms}.log"));
        let res = run_dep_with_log(
            &wt_str,
            dep,
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            &log_path,
            timeout,
        );

        match res {
            Ok(()) => {
                meta.installed_deps.push(dep.clone());
                installed_now.push(dep.clone());
                let staged = unique_staging_path(&game_dir, "prefix-toml-deps");
                write_toml_file(&staged, &meta)?;
                fs::rename(&staged, &manifest_path).map_err(|source| {
                    let _ = fs::remove_file(&staged);
                    PhotonError::Io {
                        path: manifest_path.clone(),
                        source,
                    }
                })?;
            }
            Err(err) => {
                let rollback_hint = match snapshot_id.as_deref() {
                    Some(sid) => format!(
                        "; rollback with: photon prefix snapshot restore {game_id} {sid}"
                    ),
                    None => String::new(),
                };
                return Err(PhotonError::CommandFailed {
                    cmd: format!("winetricks {dep}"),
                    details: format!("{err}{rollback_hint}"),
                });
            }
        }
    }

    Ok(DepsInstallResult {
        installed_now,
        already_installed,
        snapshot_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefix::snapshot::list_snapshots;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    #[test]
    fn pending_deps_preserves_order_and_dedups_case_insensitively() {
        let desired = vec![
            "vcrun2019".to_string(),
            "d3dcompiler_47".to_string(),
            "VCRUN2019".to_string(),
            "corefonts".to_string(),
        ];
        let installed = vec!["D3DCompiler_47".to_string()];
        assert_eq!(
            pending_deps(&desired, &installed),
            vec!["vcrun2019".to_string(), "corefonts".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_deps_creates_snapshot_isolates_env_is_idempotent_and_reports_rollback() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        let game_dir = paths.game_prefix_dir("deps-game");
        let pfx = game_dir.join("pfx");
        fs::create_dir_all(&pfx).unwrap();
        let meta = PrefixMetadata {
            game_id: "deps-game".to_string(),
            wine_id: "mock-wine".to_string(),
            backend: "builtin".to_string(),
            backend_version: None,
            arch: PrefixArch::Wow64,
            headless_safe: true,
            managed_app_defaults: BTreeMap::new(),
            managed_global_dll_overrides: Vec::new(),
            installed_deps: Vec::new(),
        };
        write_toml_file(&game_dir.join(PREFIX_MANIFEST), &meta).unwrap();

        let env_log = tmp.path().join("wt_env.log");
        let mock_wt = paths.winetricks_bin();
        fs::create_dir_all(paths.tools_dir()).unwrap();
        fs::write(
            &mock_wt,
            format!(
                "#!/bin/sh\n\
                 dep=\"$3\"\n\
                 printf 'DEP=%s WINEARCH=%s WINEDLLPATH=%s WINEPREFIX=%s WINETRICKS_CACHE=%s WINE=%s WINESERVER=%s OVERRIDES=%s\\n' \
                   \"$dep\" \"$WINEARCH\" \"$WINEDLLPATH\" \"$WINEPREFIX\" \"$WINETRICKS_CACHE\" \"$WINE\" \"$WINESERVER\" \"$WINEDLLOVERRIDES\" >> '{}'\n\
                 if [ \"$dep\" = \"fail_verb\" ]; then echo boom >&2; exit 2; fi\n\
                 exit 0\n",
                env_log.display()
            ),
        )
        .unwrap();
        ensure_executable(&mock_wt).unwrap();
        let mock_wt_sha = compute_file_sha256(&mock_wt).unwrap();

        let overlay = OverlayRuntime {
            overlay_dir: tmp.path().join("overlay"),
            wine_root: tmp.path().join("overlay"),
            wine_bin: tmp.path().join("overlay/bin/wine"),
            wineserver_bin: tmp.path().join("overlay/bin/wineserver"),
        };

        // Verify env_remove strips WINEARCH for wow64 and WINEDLLPATH
        let remove = winetricks_env_remove(PrefixArch::Wow64);
        assert!(remove.contains(&"WINEARCH".to_string()));
        assert!(remove.contains(&"WINEDLLPATH".to_string()));

        // First run: installs dep_a, fails on fail_verb, persists dep_a and prints rollback hint
        let err = install_deps(
            &paths,
            &overlay,
            "deps-game",
            &["dep_a".to_string(), "fail_verb".to_string()],
            DepsOptions {
                auto_snapshot: true,
                winetricks_sha256: Some(mock_wt_sha),
                timeout_secs: 15,
                ..Default::default()
            },
        )
        .expect_err("fail_verb should fail");

        let msg = err.to_string();
        assert!(msg.contains("fail_verb"), "msg: {msg}");
        assert!(
            msg.contains("photon prefix snapshot restore deps-game pre-deps-"),
            "msg: {msg}"
        );

        let snaps = list_snapshots(&paths, "deps-game").unwrap();
        assert_eq!(snaps.len(), 1);
        assert!(snaps[0].id.starts_with("pre-deps-"));

        // Per-dep log files written under cache/logs/
        let dep_logs: Vec<_> = fs::read_dir(paths.logs_dir())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("deps-deps-game-"))
            .collect();
        assert_eq!(dep_logs.len(), 2);

        let saved_meta: PrefixMetadata = read_toml_file(&game_dir.join(PREFIX_MANIFEST)).unwrap();
        assert_eq!(saved_meta.installed_deps, vec!["dep_a".to_string()]);

        let logged = fs::read_to_string(&env_log).unwrap();
        assert!(logged.contains("WINEARCH= "), "logged: {logged}");
        assert!(logged.contains("WINEDLLPATH= "), "logged: {logged}");
        assert!(logged.contains(&format!("WINEPREFIX={}", pfx.display())));
        assert!(logged.contains(&format!(
            "WINETRICKS_CACHE={}",
            paths.downloads_dir().join("winetricks-cache").display()
        )));
        assert!(logged.contains(&format!("WINE={}", overlay.wine_bin.display())));
        assert!(logged.contains(&format!("WINESERVER={}", overlay.wineserver_bin.display())));
        assert!(logged.contains("OVERRIDES=mscoree,mshtml,winemenubuilder.exe=d"));

        // Second run with auto_snapshot: false skips already-installed dep cleanly
        let log_len_before = fs::read_to_string(&env_log).unwrap().len();
        let noop = install_deps(
            &paths,
            &overlay,
            "deps-game",
            &["DEP_A".to_string()],
            DepsOptions {
                auto_snapshot: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(noop.installed_now.is_empty());
        assert_eq!(noop.already_installed, vec!["DEP_A".to_string()]);
        assert_eq!(noop.snapshot_id, None);
        assert_eq!(fs::read_to_string(&env_log).unwrap().len(), log_len_before);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_winetricks_refuses_symlink() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        let ext = tmp.path().join("external_script");
        fs::write(&ext, b"#!/bin/sh\n").unwrap();
        fs::create_dir_all(paths.tools_dir()).unwrap();
        std::os::unix::fs::symlink(&ext, paths.winetricks_bin()).unwrap();

        let err = ensure_winetricks(&paths, None, None, false).expect_err("symlink refused");
        assert!(matches!(err, PhotonError::UnsafePath(ref m) if m.contains("symlink")));
    }

    #[test]
    fn winetricks_constants_are_pinned_to_release_tag() {
        assert!(!WINETRICKS_URL.contains("/master/"));
        assert!(WINETRICKS_URL.contains(WINETRICKS_VERSION));
        assert_eq!(WINETRICKS_SHA256.len(), 64);
        assert!(
            WINETRICKS_SHA256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    #[test]
    fn ensure_winetricks_detects_tampered_cache_and_redownloads() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        fs::create_dir_all(paths.tools_dir()).unwrap();
        fs::write(paths.winetricks_bin(), b"tampered-bytes").unwrap();

        // Pointing at an unreachable URL proves ensure_winetricks refused to reuse tampered bytes
        // and attempted re-download instead.
        let err = ensure_winetricks(
            &paths,
            Some("http://127.0.0.1:1/winetricks"),
            Some(WINETRICKS_SHA256),
            false,
        )
        .expect_err("tampered cache must trigger re-download");
        assert!(matches!(err, PhotonError::DownloadFailed { .. }), "got {err:?}");
    }
}
