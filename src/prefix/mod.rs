pub(crate) mod appdefaults;
pub(crate) mod deps;
mod registry;
pub(crate) mod snapshot;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{error, warn};

use crate::backend::resolve_backend;
use crate::engine::overlay::{OverlayRuntime, ensure_runtime_overlay};
use crate::engine::{
    cow_clone_dir, load_wine_engine, make_writable_no_follow, read_toml_file, remove_dir_force,
    set_readonly_no_follow, unique_staging_path, validate_engine_id, write_toml_file,
};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::prefix::registry::ensure_crash_dialog_disabled;
use crate::prefix::snapshot::{SNAPSHOT_MANIFEST, SnapshotMetadata};
use crate::recipe::{PrefixArch, Recipe, validate_game_id, validate_id};

pub(crate) const PREFIX_MANIFEST: &str = "prefix.toml";
const BASE_READY_MARKER: &str = ".photon-base-ready";
const HEADLESS_DLL_OVERRIDES: &str = "mscoree,mshtml,winemenubuilder.exe=d";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct PrefixMetadata {
    pub(crate) game_id: String,
    pub(crate) wine_id: String,
    pub(crate) backend: String,
    pub(crate) backend_version: Option<String>,
    pub(crate) arch: PrefixArch,
    pub(crate) headless_safe: bool,
    #[serde(default)]
    pub(crate) managed_app_defaults: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub(crate) managed_global_dll_overrides: Vec<String>,
    #[serde(default)]
    pub(crate) installed_deps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InitSummary {
    pub(crate) game_id: String,
    pub(crate) wine_id: String,
    pub(crate) backend: String,
    pub(crate) overlay_dir: PathBuf,
    pub(crate) base_prefix_dir: PathBuf,
    pub(crate) prefix_dir: PathBuf,
}

fn isolated_wine_env_for_arch(
    paths: &PhotonPaths,
    prefix_dir: &Path,
    dll_overrides: &str,
    arch: PrefixArch,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("WINEPREFIX".to_string(), prefix_dir.display().to_string()),
        ("WINEDLLOVERRIDES".to_string(), dll_overrides.to_string()),
        ("WINEDEBUG".to_string(), "err+all".to_string()),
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
    ];
    if arch == PrefixArch::Win64 {
        env.push(("WINEARCH".to_string(), "win64".to_string()));
    }
    env
}

fn isolated_wine_env_remove_for_arch(arch: PrefixArch) -> Vec<String> {
    let mut remove = vec![
        "WINEMSYNC".to_string(),
        "WINEESYNC".to_string(),
        "WINELOADER".to_string(),
        "WINESERVER".to_string(),
        "WINE".to_string(),
    ];
    if arch == PrefixArch::Wow64 {
        remove.push("WINEARCH".to_string());
    }
    remove
}

fn read_tail_lossy(path: &Path, max_bytes: usize) -> String {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return String::new(),
    };
    let len = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => return String::new(),
    };
    let start = len.saturating_sub(max_bytes as u64);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).trim().to_string()
}

fn create_private_temp_file(dir: &Path, label: &str) -> Result<(PathBuf, File)> {
    for _ in 0..16 {
        let candidate = unique_staging_path(dir, label);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(PhotonError::Io {
                    path: candidate,
                    source,
                });
            }
        }
    }
    Err(PhotonError::Io {
        path: dir.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique private temp file",
        ),
    })
}

/// Pure-std bounded-timeout Wine runner. Captures stderr to a private temp file for failure
/// diagnostics, polls `try_wait()` until completion or timeout, and kills child + `wineserver -k`
/// on timeout.
fn run_wine_with_timeout(
    bin: &Path,
    args: &[&str],
    wineserver_bin: &Path,
    envs: &[(String, String)],
    env_remove: &[String],
    timeout: Duration,
) -> Result<()> {
    let (stderr_path, stderr_file) = create_private_temp_file(&std::env::temp_dir(), "wine-stderr")?;
    let stderr_stdio = Stdio::from(stderr_file);

    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_stdio);
    for k in env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(source) => {
            let _ = fs::remove_file(&stderr_path);
            return Err(PhotonError::Io {
                path: bin.to_path_buf(),
                source,
            });
        }
    };

    let start = Instant::now();
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    break Ok(());
                }
                let tail = read_tail_lossy(&stderr_path, 2048);
                let details = if tail.is_empty() {
                    format!("{status}")
                } else {
                    format!("{status}; stderr: {tail}")
                };
                break Err(PhotonError::CommandFailed {
                    cmd: format!("{} {}", bin.display(), args.join(" ")),
                    details,
                });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    kill_wineserver(wineserver_bin, envs, env_remove);
                    let tail = read_tail_lossy(&stderr_path, 2048);
                    let details = if tail.is_empty() {
                        format!("timed out after {}s", timeout.as_secs())
                    } else {
                        format!("timed out after {}s; stderr: {tail}", timeout.as_secs())
                    };
                    break Err(PhotonError::CommandFailed {
                        cmd: format!("{} {}", bin.display(), args.join(" ")),
                        details,
                    });
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                kill_wineserver(wineserver_bin, envs, env_remove);
                break Err(PhotonError::Io {
                    path: bin.to_path_buf(),
                    source,
                });
            }
        }
    };

    let _ = fs::remove_file(&stderr_path);
    result
}

pub(crate) fn kill_wineserver(
    wineserver_bin: &Path,
    envs: &[(String, String)],
    env_remove: &[String],
) {
    let mut cmd = Command::new(wineserver_bin);
    cmd.arg("-k")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for k in env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if let Ok(mut child) = cmd.spawn() {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WineserverWaitOutcome {
    /// `wineserver -w` exited with status 0 (all processes in the prefix have exited).
    Exited,
    /// `interrupt` became true while waiting; only the waiter process was killed, wineserver left running.
    Interrupted,
    /// Bounded `timeout` expired while waiting; only the waiter process was killed, wineserver left running.
    TimedOut,
}

/// Wait for `wineserver -w`, optionally bounded by `timeout` and/or cancellable via `interrupt`.
/// If `notice` is `Some((delay, callback))` and `wineserver -w` is still running after `delay`,
/// `callback` is invoked once (never invoked if exited, interrupted, or timed out first).
/// On timeout or interrupt, kills ONLY the waiter process and NEVER invokes `wineserver -k`.
pub(crate) fn wait_wineserver(
    wineserver_bin: &Path,
    envs: &[(String, String)],
    env_remove: &[String],
    timeout: Option<Duration>,
    interrupt: Option<&AtomicBool>,
    notice: Option<(Duration, &dyn Fn())>,
) -> Result<WineserverWaitOutcome> {
    if interrupt.is_some_and(|f| f.load(Ordering::SeqCst)) {
        return Ok(WineserverWaitOutcome::Interrupted);
    }
    if timeout == Some(Duration::ZERO) {
        return Ok(WineserverWaitOutcome::TimedOut);
    }

    let mut cmd = Command::new(wineserver_bin);
    cmd.arg("-w")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for k in env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }

    struct WaiterGuard {
        child: Child,
        reaped: bool,
    }
    impl Drop for WaiterGuard {
        fn drop(&mut self) {
            if !self.reaped {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    let child = cmd.spawn().map_err(|source| PhotonError::Io {
        path: wineserver_bin.to_path_buf(),
        source,
    })?;
    let mut guard = WaiterGuard {
        child,
        reaped: false,
    };

    let start = Instant::now();
    let mut notice_emitted = false;
    loop {
        match guard.child.try_wait() {
            Ok(Some(status)) => {
                guard.reaped = true;
                if status.success() {
                    return Ok(WineserverWaitOutcome::Exited);
                }
                return Err(PhotonError::CommandFailed {
                    cmd: format!("{} -w", wineserver_bin.display()),
                    details: format!("{status}"),
                });
            }
            Ok(None) => {
                if interrupt.is_some_and(|f| f.load(Ordering::SeqCst)) {
                    return Ok(WineserverWaitOutcome::Interrupted);
                }
                if timeout.is_some_and(|limit| start.elapsed() >= limit) {
                    return Ok(WineserverWaitOutcome::TimedOut);
                }
                if !notice_emitted
                    && let Some((delay, cb)) = notice
                    && start.elapsed() >= delay
                {
                    notice_emitted = true;
                    cb();
                    continue;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(source) => {
                return Err(PhotonError::Io {
                    path: wineserver_bin.to_path_buf(),
                    source,
                });
            }
        }
    }
}

fn base_prefix_is_ready(base_dir: &Path, require_headless_safe: bool) -> bool {
    let marker = base_dir.join(BASE_READY_MARKER);
    if !marker.is_file() || !base_dir.join("system.reg").is_file() {
        return false;
    }
    if !require_headless_safe {
        return true;
    }
    fs::read_to_string(marker)
        .map(|content| content.contains("headless_safe=true"))
        .unwrap_or(false)
}

fn ensure_base_prefix(
    paths: &PhotonPaths,
    overlay: &OverlayRuntime,
    wine_id: &str,
    headless_safe: bool,
) -> Result<PathBuf> {
    paths.ensure_dirs()?;

    let bases_dir = paths.base_prefixes_dir();
    let target_dir = bases_dir.join(wine_id);
    if base_prefix_is_ready(&target_dir, headless_safe) {
        return Ok(target_dir);
    }

    let staging_dir = unique_staging_path(&bases_dir, wine_id);
    fs::create_dir_all(&staging_dir).map_err(|source| PhotonError::Io {
        path: staging_dir.clone(),
        source,
    })?;

    let envs = isolated_wine_env_for_arch(
        paths,
        &staging_dir,
        HEADLESS_DLL_OVERRIDES,
        PrefixArch::Win64,
    );
    let env_remove = isolated_wine_env_remove_for_arch(PrefixArch::Win64);

    let result = (|| -> Result<()> {
        run_wine_with_timeout(
            &overlay.wine_bin,
            &["wineboot", "-u"],
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            Duration::from_secs(60),
        )?;

        if let Err(err) = run_wine_with_timeout(
            &overlay.wineserver_bin,
            &["-w"],
            &overlay.wineserver_bin,
            &envs,
            &env_remove,
            Duration::from_secs(30),
        ) {
            warn!(wine = %wine_id, error = %err, "wineserver -w timed out after wineboot");
        }

        if headless_safe {
            ensure_crash_dialog_disabled(overlay, &staging_dir, paths, PrefixArch::Win64)?;
        }

        #[cfg(target_os = "macos")]
        match registry::ensure_macos_cjk_font_replacements(
            overlay,
            &staging_dir,
            paths,
            PrefixArch::Win64,
        ) {
            Ok(_) => {}
            Err(err @ PhotonError::UnsafePath(_)) => return Err(err),
            Err(err) => {
                warn!(error = %err, "failed to configure macOS CJK font replacements in base prefix");
            }
        }

        kill_wineserver(&overlay.wineserver_bin, &envs, &env_remove);

        let marker_content = format!("wine_id={wine_id}\nheadless_safe={headless_safe}\n");
        fs::write(staging_dir.join(BASE_READY_MARKER), marker_content).map_err(|source| {
            PhotonError::Io {
                path: staging_dir.join(BASE_READY_MARKER),
                source,
            }
        })?;
        set_readonly_no_follow(&staging_dir)?;
        Ok(())
    })();

    if let Err(err) = result {
        kill_wineserver(&overlay.wineserver_bin, &envs, &env_remove);
        let _ = remove_dir_force(&staging_dir);
        return Err(err);
    }

    let backup_dir = if fs::symlink_metadata(&target_dir).is_ok() {
        let bak = unique_staging_path(&bases_dir, &format!("{wine_id}.old"));
        fs::rename(&target_dir, &bak).map_err(|source| {
            let _ = remove_dir_force(&staging_dir);
            PhotonError::Io {
                path: target_dir.clone(),
                source,
            }
        })?;
        Some(bak)
    } else {
        None
    };

    if let Err(source) = fs::rename(&staging_dir, &target_dir) {
        if let Some(bak) = backup_dir {
            let _ = fs::rename(&bak, &target_dir);
        }
        let _ = remove_dir_force(&staging_dir);
        return Err(PhotonError::Io {
            path: target_dir,
            source,
        });
    }

    if let Some(bak) = backup_dir {
        let _ = remove_dir_force(&bak);
    }

    Ok(target_dir)
}

fn check_prefix_metadata_match(existing: &PrefixMetadata, recipe: &Recipe) -> Result<()> {
    let expected_backend = recipe.graphics.backend.as_str();

    let mut diffs = Vec::new();
    if existing.wine_id != recipe.engine.wine {
        diffs.push(format!(
            "wine ({} != {})",
            existing.wine_id, recipe.engine.wine
        ));
    }
    if existing.backend != expected_backend {
        diffs.push(format!(
            "backend ({} != {})",
            existing.backend, expected_backend
        ));
    }
    if existing.backend_version != recipe.graphics.version {
        let have = existing.backend_version.as_deref().unwrap_or("(none)");
        let want = recipe.graphics.version.as_deref().unwrap_or("(none)");
        diffs.push(format!("backend_version ({have} != {want})"));
    }
    if existing.arch != recipe.prefix.arch {
        diffs.push(format!(
            "arch ({} != {})",
            existing.arch.as_str(),
            recipe.prefix.arch.as_str()
        ));
    }

    if diffs.is_empty() {
        Ok(())
    } else {
        Err(PhotonError::PrefixMismatch(format!(
            "existing prefix '{}' differs from recipe on [{}]; run `photon init {} --recreate` to rebuild from the updated recipe (preserves snapshots/) or `photon prefix rm {}` to remove it",
            recipe.game.id,
            diffs.join(", "),
            recipe.game.id,
            recipe.game.id
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrefixCloneSource {
    pub(crate) game_id: String,
    pub(crate) snapshot_id: Option<String>,
}

impl PrefixCloneSource {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty() {
            return Err(PhotonError::InvalidInput(
                "prefix clone source must not be empty".to_string(),
            ));
        }
        let mut parts = raw.split(':');
        let game = parts.next().unwrap_or_default();
        let snapshot = parts.next();
        if parts.next().is_some() {
            return Err(PhotonError::InvalidInput(format!(
                "invalid prefix clone source '{raw}': expected GAME or GAME:SNAPSHOT"
            )));
        }
        if game.is_empty() {
            return Err(PhotonError::InvalidInput(format!(
                "invalid prefix clone source '{raw}': game id must not be empty"
            )));
        }
        validate_game_id(game)?;
        let snapshot_id = match snapshot {
            None => None,
            Some("") => {
                return Err(PhotonError::InvalidInput(format!(
                    "invalid prefix clone source '{raw}': snapshot id must not be empty"
                )));
            }
            Some(snap) => {
                if !validate_id(snap) {
                    return Err(PhotonError::InvalidSnapshotId(snap.to_string()));
                }
                Some(snap.to_string())
            }
        };
        Ok(Self {
            game_id: game.to_string(),
            snapshot_id,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct InitOptions {
    pub(crate) skip_deps: bool,
    pub(crate) recreate: bool,
    pub(crate) from_prefix: Option<PrefixCloneSource>,
}

pub(crate) fn init_recipe_prefix(paths: &PhotonPaths, recipe: &Recipe) -> Result<InitSummary> {
    init_recipe_prefix_with_options(
        paths,
        recipe,
        InitOptions {
            skip_deps: true,
            recreate: false,
            from_prefix: None,
        },
    )
}

pub(crate) fn init_recipe_prefix_with_deps(
    paths: &PhotonPaths,
    recipe: &Recipe,
    skip_deps: bool,
) -> Result<InitSummary> {
    init_recipe_prefix_with_options(
        paths,
        recipe,
        InitOptions {
            skip_deps,
            recreate: false,
            from_prefix: None,
        },
    )
}

fn ensure_not_symlink(path: &Path, label: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(PhotonError::UnsafePath(format!(
            "refusing to use symlinked {label}: {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(PhotonError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn resolve_prefix_clone_source(
    paths: &PhotonPaths,
    src: &PrefixCloneSource,
) -> Result<(PathBuf, PrefixMetadata)> {
    validate_game_id(&src.game_id)?;
    if let Some(snap_id) = src.snapshot_id.as_deref()
        && !validate_id(snap_id)
    {
        return Err(PhotonError::InvalidSnapshotId(snap_id.to_string()));
    }
    match &src.snapshot_id {
        None => {
            let src_game_dir = paths.game_prefix_dir(&src.game_id);
            ensure_not_symlink(&src_game_dir, "source prefix directory")?;
            let src_pfx = src_game_dir.join("pfx");
            ensure_not_symlink(&src_pfx, "source prefix pfx directory")?;
            if !src_pfx.is_dir() {
                return Err(PhotonError::PrefixNotFound(src.game_id.clone()));
            }
            let manifest_path = src_game_dir.join(PREFIX_MANIFEST);
            ensure_not_symlink(&manifest_path, "source prefix manifest")?;
            if !manifest_path.is_file() {
                return Err(PhotonError::CorruptManifest(format!(
                    "source prefix '{}' is missing {}",
                    src.game_id, PREFIX_MANIFEST
                )));
            }
            let meta: PrefixMetadata = read_toml_file(&manifest_path)?;
            Ok((src_pfx, meta))
        }
        Some(snap_id) => {
            let src_game_dir = paths.game_prefix_dir(&src.game_id);
            ensure_not_symlink(&src_game_dir, "source prefix directory")?;
            let snapshots_dir = paths.game_snapshots_dir(&src.game_id);
            ensure_not_symlink(&snapshots_dir, "source snapshots directory")?;
            let snap_dir = paths.game_snapshot_dir(&src.game_id, snap_id);
            ensure_not_symlink(&snap_dir, "source snapshot directory")?;
            let snap_pfx = snap_dir.join("pfx");
            ensure_not_symlink(&snap_pfx, "source snapshot pfx directory")?;
            if !snap_dir.is_dir() || !snap_pfx.is_dir() {
                return Err(PhotonError::SnapshotNotFound {
                    game_id: src.game_id.clone(),
                    snapshot_id: snap_id.clone(),
                });
            }
            let manifest_path = snap_dir.join(SNAPSHOT_MANIFEST);
            ensure_not_symlink(&manifest_path, "source snapshot manifest")?;
            if !manifest_path.is_file() {
                return Err(PhotonError::CorruptManifest(format!(
                    "source snapshot '{}/{}' is missing {}",
                    src.game_id, snap_id, SNAPSHOT_MANIFEST
                )));
            }
            let meta: SnapshotMetadata = read_toml_file(&manifest_path)?;
            if meta.game_id != src.game_id || meta.id != *snap_id || meta.prefix.game_id != src.game_id {
                return Err(PhotonError::CorruptManifest(format!(
                    "snapshot '{}/{}' metadata mismatch (game_id='{}', id='{}', prefix.game_id='{}')",
                    src.game_id, snap_id, meta.game_id, meta.id, meta.prefix.game_id
                )));
            }
            Ok((snap_pfx, meta.prefix))
        }
    }
}

fn check_prefix_clone_compatibility(src_meta: &PrefixMetadata, recipe: &Recipe) -> Result<()> {
    let mut diffs = Vec::new();
    if src_meta.wine_id != recipe.engine.wine {
        diffs.push(format!(
            "wine ({} != {})",
            src_meta.wine_id, recipe.engine.wine
        ));
    }
    if src_meta.arch != recipe.prefix.arch {
        diffs.push(format!(
            "arch ({} != {})",
            src_meta.arch.as_str(),
            recipe.prefix.arch.as_str()
        ));
    }
    if src_meta.headless_safe != recipe.prefix.headless_safe {
        diffs.push(format!(
            "headless_safe ({} != {})",
            src_meta.headless_safe, recipe.prefix.headless_safe
        ));
    }
    if diffs.is_empty() {
        Ok(())
    } else {
        Err(PhotonError::PrefixMismatch(format!(
            "source prefix differs from recipe '{}' on [{}]",
            recipe.game.id,
            diffs.join(", ")
        )))
    }
}

fn checked_component_path(root: &Path, rel: &[&str]) -> Result<Option<PathBuf>> {
    let mut cur = root.to_path_buf();
    match fs::symlink_metadata(&cur) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(PhotonError::UnsafePath(format!(
                "refusing to operate on symlinked path component: {}",
                cur.display()
            )));
        }
        Ok(_) => {}
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(PhotonError::Io {
                path: cur,
                source,
            });
        }
    }
    for component in rel {
        cur.push(component);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(PhotonError::UnsafePath(format!(
                    "refusing to operate on symlinked path component: {}",
                    cur.display()
                )));
            }
            Ok(_) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(PhotonError::Io {
                    path: cur,
                    source,
                });
            }
        }
    }
    Ok(Some(cur))
}

fn remove_prefix_file_or_link(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(PhotonError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if meta.file_type().is_symlink() {
        fs::remove_file(path).map_err(|source| PhotonError::Io {
            path: path.to_path_buf(),
            source,
        })
    } else if meta.is_file() {
        make_writable_no_follow(path)?;
        fs::remove_file(path).map_err(|source| PhotonError::Io {
            path: path.to_path_buf(),
            source,
        })
    } else if meta.is_dir() {
        remove_dir_force(path)
    } else {
        Ok(())
    }
}

const BACKEND_MANAGED_DLLS: [&str; 10] = [
    "d3d12.dll",
    "d3d11.dll",
    "d3d10.dll",
    "d3d10core.dll",
    "dxgi.dll",
    "nvapi64.dll",
    "atidxx64.dll",
    "winemetal.dll",
    "nvngx.dll",
    "nvngx-on-metalfx.dll",
];

fn restore_dir_backend_backups(dir: &Path, src_backend: &str) -> Result<()> {
    let entries = fs::read_dir(dir).map_err(|source| PhotonError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut backups = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| PhotonError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.len() <= 4 || !name_str.to_ascii_lowercase().ends_with(".dll.bak") {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path()).map_err(|source| PhotonError::Io {
            path: entry.path(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(PhotonError::UnsafePath(format!(
                "refusing to process symlinked backup file: {}",
                entry.path().display()
            )));
        }
        if !meta.is_file() {
            continue;
        }
        let target_name = &name_str[..name_str.len() - ".bak".len()];
        backups.push((entry.path(), target_name.to_string()));
    }

    let mut restored_lower = std::collections::BTreeSet::new();
    for (bak_path, target_name) in backups {
        let target_path = dir.join(&target_name);
        remove_prefix_file_or_link(&target_path)?;
        fs::rename(&bak_path, &target_path).map_err(|source| PhotonError::Io {
            path: target_path,
            source,
        })?;
        restored_lower.insert(target_name.to_ascii_lowercase());
    }

    let entries = fs::read_dir(dir).map_err(|source| PhotonError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let mut current_entries = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| PhotonError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let lower = name_str.to_ascii_lowercase();
        current_entries.push((entry.path(), lower));
    }

    for (path, lower) in current_entries {
        if !BACKEND_MANAGED_DLLS.contains(&lower.as_str()) {
            continue;
        }
        if restored_lower.contains(&lower) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|source| PhotonError::Io {
            path: path.clone(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            fs::remove_file(&path).map_err(|source| PhotonError::Io {
                path: path.clone(),
                source,
            })?;
        } else if meta.is_file()
            && src_backend == "dxmt"
            && matches!(lower.as_str(), "winemetal.dll" | "nvngx.dll")
        {
            make_writable_no_follow(&path)?;
            fs::remove_file(&path).map_err(|source| PhotonError::Io {
                path: path.clone(),
                source,
            })?;
        }
    }
    Ok(())
}

/// Restore stock Wine backend DLLs from `.bak` backups and remove backend-only DLLs that have no
/// stock Wine backup. Rejects any symlinked staging path component.
fn restore_prefix_backend_backups(staging_pfx: &Path, src_backend: &str) -> Result<()> {
    for dir_name in ["system32", "syswow64"] {
        let Some(dir) =
            checked_component_path(staging_pfx, &["drive_c", "windows", dir_name])?
        else {
            continue;
        };
        let meta = fs::symlink_metadata(&dir).map_err(|source| PhotonError::Io {
            path: dir.clone(),
            source,
        })?;
        if !meta.is_dir() {
            continue;
        }
        restore_dir_backend_backups(&dir, src_backend)?;
    }
    Ok(())
}

pub(crate) fn init_recipe_prefix_with_options(
    paths: &PhotonPaths,
    recipe: &Recipe,
    opts: InitOptions,
) -> Result<InitSummary> {
    recipe.validate()?;
    paths.ensure_dirs()?;

    let wine = load_wine_engine(paths, &recipe.engine.wine)?;
    let backend = resolve_backend(paths, recipe)?;
    backend.check_wine_compatibility(&wine)?;

    let overlay = ensure_runtime_overlay(paths, &wine, backend.as_ref())?;

    let game_dir = paths.game_prefix_dir(&recipe.game.id);
    let pfx_dir = game_dir.join("pfx");
    let manifest_path = game_dir.join(PREFIX_MANIFEST);
    ensure_not_symlink(&game_dir, "target prefix directory")?;
    ensure_not_symlink(&pfx_dir, "target prefix pfx directory")?;
    ensure_not_symlink(&manifest_path, "target prefix manifest")?;

    if pfx_dir.is_dir() && !opts.recreate && opts.from_prefix.is_some() {
        return Err(PhotonError::InvalidInput(format!(
            "prefix '{}' already exists; pass --recreate alongside --from-prefix to replace it (preserves snapshots/)",
            recipe.game.id
        )));
    }

    let clone_resolved = if pfx_dir.is_dir() && !opts.recreate {
        None
    } else if let Some(src) = opts.from_prefix.as_ref() {
        if src.snapshot_id.is_none() && src.game_id == recipe.game.id {
            return Err(PhotonError::InvalidInput(format!(
                "cannot clone prefix '{}' onto itself without a snapshot; use '{}:<snapshot>' or a different game id",
                src.game_id, src.game_id
            )));
        }
        let (src_pfx, src_meta) = resolve_prefix_clone_source(paths, src)?;
        check_prefix_clone_compatibility(&src_meta, recipe)?;
        Some((src_pfx, src_meta))
    } else {
        None
    };

    let base_prefix = if opts.from_prefix.is_none() {
        Some(ensure_base_prefix(
            paths,
            &overlay,
            &wine.id,
            recipe.prefix.headless_safe,
        )?)
    } else {
        None
    };

    let effective_base_prefix = match (&clone_resolved, &base_prefix) {
        (Some((src_pfx, _)), _) => src_pfx.clone(),
        (None, Some(base)) => base.clone(),
        (None, None) => {
            return Err(PhotonError::InvalidInput(
                "missing prefix clone source".to_string(),
            ));
        }
    };

    fs::create_dir_all(&game_dir).map_err(|source| PhotonError::Io {
        path: game_dir.clone(),
        source,
    })?;

    let mut meta = if pfx_dir.is_dir() && !opts.recreate {
        if !manifest_path.is_file() {
            return Err(PhotonError::CorruptManifest(format!(
                "existing prefix '{}' is missing {}; run `photon init {} --recreate` to rebuild from the recipe or `photon prefix rm {}` to clean it up",
                recipe.game.id, PREFIX_MANIFEST, recipe.game.id, recipe.game.id
            )));
        }
        let existing: PrefixMetadata = read_toml_file(&manifest_path)?;
        check_prefix_metadata_match(&existing, recipe)?;
        backend.install_to_prefix(&pfx_dir, recipe.prefix.arch)?;
        existing
    } else {
        let staging_pfx = unique_staging_path(&game_dir, "pfx-init");
        let staging_manifest = unique_staging_path(&game_dir, "prefix-toml-init");
        cow_clone_dir(&effective_base_prefix, &staging_pfx)?;

        let source_meta = clone_resolved.as_ref().map(|(_, meta)| meta);
        let new_meta = PrefixMetadata {
            game_id: recipe.game.id.clone(),
            wine_id: wine.id.clone(),
            backend: backend.id().to_string(),
            backend_version: recipe.graphics.version.clone(),
            arch: recipe.prefix.arch,
            headless_safe: recipe.prefix.headless_safe,
            managed_app_defaults: source_meta
                .map(|meta| meta.managed_app_defaults.clone())
                .unwrap_or_default(),
            managed_global_dll_overrides: source_meta
                .map(|meta| meta.managed_global_dll_overrides.clone())
                .unwrap_or_default(),
            installed_deps: source_meta
                .map(|meta| meta.installed_deps.clone())
                .unwrap_or_default(),
        };

        let init_res = (|| -> Result<()> {
            make_writable_no_follow(&staging_pfx)?;
            registry::ensure_reg_files_not_symlinks(&staging_pfx)?;
            if let Some((_, src_meta)) = clone_resolved.as_ref() {
                restore_prefix_backend_backups(&staging_pfx, src_meta.backend.as_str())?;
            }
            backend.install_to_prefix(&staging_pfx, recipe.prefix.arch)?;
            write_toml_file(&staging_manifest, &new_meta)?;
            Ok(())
        })();

        if let Err(err) = init_res {
            let _ = remove_dir_force(&staging_pfx);
            let _ = fs::remove_file(&staging_manifest);
            return Err(err);
        }

        let backup_dir = if fs::symlink_metadata(&pfx_dir).is_ok() {
            let bak = unique_staging_path(&game_dir, "pfx-old");
            fs::rename(&pfx_dir, &bak).map_err(|source| {
                let _ = remove_dir_force(&staging_pfx);
                let _ = fs::remove_file(&staging_manifest);
                PhotonError::Io {
                    path: pfx_dir.clone(),
                    source,
                }
            })?;
            Some(bak)
        } else {
            None
        };

        if let Err(source) = fs::rename(&staging_pfx, &pfx_dir) {
            if let Some(ref bak) = backup_dir
                && let Err(rb_err) = fs::rename(bak, &pfx_dir)
            {
                error!(backup = %bak.display(), error = %rb_err, "failed to roll back prefix backup after init rename failure");
            }
            let _ = remove_dir_force(&staging_pfx);
            let _ = fs::remove_file(&staging_manifest);
            return Err(PhotonError::Io {
                path: pfx_dir,
                source,
            });
        }

        if let Err(source) = fs::rename(&staging_manifest, &manifest_path) {
            let failed = unique_staging_path(&game_dir, "pfx-init-failed");
            let _ = fs::rename(&pfx_dir, &failed);
            if let Some(ref bak) = backup_dir
                && let Err(rb_err) = fs::rename(bak, &pfx_dir)
            {
                error!(backup = %bak.display(), error = %rb_err, "failed to roll back prefix backup after init manifest rename failure");
            }
            let _ = remove_dir_force(&failed);
            let _ = fs::remove_file(&staging_manifest);
            return Err(PhotonError::Io {
                path: manifest_path,
                source,
            });
        }

        if let Some(bak) = backup_dir {
            let _ = remove_dir_force(&bak);
        }
        new_meta
    };

    #[cfg(target_os = "macos")]
    match registry::ensure_macos_cjk_font_replacements(
        &overlay,
        &pfx_dir,
        paths,
        recipe.prefix.arch,
    ) {
        Ok(_) => {}
        Err(err @ PhotonError::UnsafePath(_)) => return Err(err),
        Err(err) => {
            warn!(
                game = %recipe.game.id,
                error = %err,
                "failed to configure macOS CJK font replacements in prefix"
            );
        }
    }

    if !recipe.process_overrides.dll_overrides.is_empty()
        || !meta.managed_app_defaults.is_empty()
        || !meta.managed_global_dll_overrides.is_empty()
    {
        let sync_res = appdefaults::sync_app_defaults(
            appdefaults::AppDefaultsTarget {
                overlay: &overlay,
                prefix_dir: &pfx_dir,
                paths,
                arch: recipe.prefix.arch,
            },
            &recipe.process_overrides.dll_overrides,
            &meta.managed_app_defaults,
            &backend.dll_overrides(),
            &meta.managed_global_dll_overrides,
        )?;
        if sync_res.managed_app_defaults != meta.managed_app_defaults
            || sync_res.managed_global_dll_overrides != meta.managed_global_dll_overrides
        {
            meta.managed_app_defaults = sync_res.managed_app_defaults;
            meta.managed_global_dll_overrides = sync_res.managed_global_dll_overrides;
            write_toml_file(&manifest_path, &meta)?;
        }
    }

    if !opts.skip_deps && !recipe.prefix.deps.is_empty() {
        deps::install_deps(
            paths,
            &overlay,
            &recipe.game.id,
            &recipe.prefix.deps,
            deps::DepsOptions::default(),
        )?;
    }

    Ok(InitSummary {
        game_id: recipe.game.id.clone(),
        wine_id: wine.id,
        backend: backend.cache_key(),
        overlay_dir: overlay.overlay_dir,
        base_prefix_dir: effective_base_prefix,
        prefix_dir: pfx_dir,
    })
}

pub(crate) fn remove_prefix(paths: &PhotonPaths, game_id: &str) -> Result<()> {
    validate_game_id(game_id)?;
    let game_dir = paths.game_prefix_dir(game_id);
    if fs::symlink_metadata(&game_dir).is_err() {
        return Err(PhotonError::PrefixNotFound(game_id.to_string()));
    }
    remove_dir_force(&game_dir)
}

pub(crate) fn reset_prefix(paths: &PhotonPaths, game_id: &str) -> Result<PathBuf> {
    validate_game_id(game_id)?;
    let game_dir = paths.game_prefix_dir(game_id);
    let manifest_path = game_dir.join(PREFIX_MANIFEST);
    if !manifest_path.is_file() {
        if game_dir.join("pfx").is_dir() {
            return Err(PhotonError::CorruptManifest(format!(
                "existing prefix '{game_id}' is missing {PREFIX_MANIFEST}; run `photon init {game_id} --recreate` to rebuild or `photon prefix rm {game_id}` to clean it up"
            )));
        }
        return Err(PhotonError::PrefixNotFound(game_id.to_string()));
    }

    let meta: PrefixMetadata = read_toml_file(&manifest_path)?;
    validate_engine_id(&meta.wine_id)?;
    let base_prefix = paths.base_prefixes_dir().join(&meta.wine_id);
    if !base_prefix_is_ready(&base_prefix, meta.headless_safe) {
        return Err(PhotonError::BasePrefixNotReady {
            wine_id: meta.wine_id,
        });
    }

    let wine = load_wine_engine(paths, &meta.wine_id)?;
    let backend: Box<dyn crate::backend::GraphicsBackend> = match meta.backend.as_str() {
        "builtin" => Box::new(crate::backend::builtin::BuiltinBackend),
        "dxmt" => {
            let ver = meta.backend_version.as_deref().ok_or_else(|| {
                PhotonError::CorruptManifest(format!(
                    "prefix '{game_id}' specifies backend=dxmt without backend_version"
                ))
            })?;
            let dxmt_engine = crate::engine::load_dxmt_engine(paths, ver)?;
            Box::new(crate::backend::dxmt::DxmtBackend::new(
                dxmt_engine.id.clone(),
                dxmt_engine.root_path(paths),
            ))
        }
        "d3dmetal" => {
            let ver = meta.backend_version.as_deref().ok_or_else(|| {
                PhotonError::CorruptManifest(format!(
                    "prefix '{game_id}' specifies backend=d3dmetal without backend_version"
                ))
            })?;
            let d3dmetal_engine = crate::engine::load_d3dmetal_engine(paths, ver)?;
            Box::new(crate::backend::d3dmetal::D3dMetalBackend::new(
                d3dmetal_engine,
            ))
        }
        other => {
            return Err(PhotonError::CorruptManifest(format!(
                "unknown backend '{other}' in prefix manifest for '{game_id}'"
            )));
        }
    };
    backend.check_wine_compatibility(&wine)?;

    // Stage and populate the replacement prefix AND reset metadata BEFORE touching existing pfx/.
    let pfx_dir = game_dir.join("pfx");
    let staging_pfx = unique_staging_path(&game_dir, "pfx-reset");
    let staging_manifest = unique_staging_path(&game_dir, "prefix-toml-reset");
    cow_clone_dir(&base_prefix, &staging_pfx)?;

    let mut reset_meta = meta.clone();
    reset_meta.installed_deps.clear();
    reset_meta.managed_app_defaults.clear();
    reset_meta.managed_global_dll_overrides.clear();

    let prep_res = (|| -> Result<()> {
        make_writable_no_follow(&staging_pfx)?;
        backend.install_to_prefix(&staging_pfx, meta.arch)?;
        write_toml_file(&staging_manifest, &reset_meta)?;
        Ok(())
    })();

    if let Err(err) = prep_res {
        let _ = remove_dir_force(&staging_pfx);
        let _ = fs::remove_file(&staging_manifest);
        return Err(err);
    }

    let backup_dir = if fs::symlink_metadata(&pfx_dir).is_ok() {
        let bak = unique_staging_path(&game_dir, "pfx-old");
        fs::rename(&pfx_dir, &bak).map_err(|source| {
            let _ = remove_dir_force(&staging_pfx);
            let _ = fs::remove_file(&staging_manifest);
            PhotonError::Io {
                path: pfx_dir.clone(),
                source,
            }
        })?;
        Some(bak)
    } else {
        None
    };

    if let Err(source) = fs::rename(&staging_pfx, &pfx_dir) {
        if let Some(ref bak) = backup_dir
            && let Err(rb_err) = fs::rename(bak, &pfx_dir)
        {
            error!(backup = %bak.display(), error = %rb_err, "failed to roll back prefix backup after reset rename failure");
        }
        let _ = remove_dir_force(&staging_pfx);
        let _ = fs::remove_file(&staging_manifest);
        return Err(PhotonError::Io {
            path: pfx_dir,
            source,
        });
    }

    if let Err(source) = fs::rename(&staging_manifest, &manifest_path) {
        let failed = unique_staging_path(&game_dir, "pfx-reset-failed");
        let _ = fs::rename(&pfx_dir, &failed);
        if let Some(ref bak) = backup_dir
            && let Err(rb_err) = fs::rename(bak, &pfx_dir)
        {
            error!(backup = %bak.display(), error = %rb_err, "failed to roll back prefix backup after reset manifest rename failure");
        }
        let _ = remove_dir_force(&failed);
        let _ = fs::remove_file(&staging_manifest);
        return Err(PhotonError::Io {
            path: manifest_path,
            source,
        });
    }

    if let Some(bak) = backup_dir {
        let _ = remove_dir_force(&bak);
    }

    Ok(pfx_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ENGINE_MANIFEST, EngineKind, WineEngine};
    use crate::recipe::{
        EngineConfig, GameConfig, GraphicsBackendKind, GraphicsConfig, PrefixConfig, PrefixMode,
        SCHEMA_VERSION, SyncMode,
    };
    use tempfile::TempDir;

    fn seed_wine_and_base(paths: &PhotonPaths, id: &str, supports_dxmt: bool) {
        let wine_dir = paths.engines_wine_dir().join(id);
        fs::create_dir_all(wine_dir.join("bin")).expect("mkdir bin");
        fs::write(wine_dir.join("bin/wine"), b"").expect("wine");
        fs::write(wine_dir.join("bin/wineserver"), b"").expect("wineserver");
        let wine_meta = WineEngine {
            id: id.to_string(),
            kind: EngineKind::Wine,
            version: "1.0".to_string(),
            root: ".".to_string(),
            wine_bin: "bin/wine".to_string(),
            wineserver_bin: "bin/wineserver".to_string(),
            supports_msync: false,
            supports_esync: false,
            supports_dxmt_metal_view: supports_dxmt,
            supports_wow64: true,
            sha256: None,
        };
        write_toml_file(&wine_dir.join(ENGINE_MANIFEST), &wine_meta).expect("write wine manifest");

        let base_dir = paths.base_prefixes_dir().join(id);
        fs::create_dir_all(base_dir.join("dosdevices")).expect("mkdir base");
        fs::write(base_dir.join("system.reg"), b"clean-base").expect("system.reg");
        fs::write(
            base_dir.join(BASE_READY_MARKER),
            format!("wine_id={id}\nheadless_safe=true\n"),
        )
        .expect("ready");
        #[cfg(unix)]
        std::os::unix::fs::symlink(Path::new("/"), base_dir.join("dosdevices/z:")).expect("symlink");
    }

    fn seed_recipe(id: &str, wine: &str, backend: GraphicsBackendKind, version: Option<&str>, arch: PrefixArch) -> Recipe {
        Recipe {
            schema_version: SCHEMA_VERSION,
            game: GameConfig {
                id: id.to_string(),
                name: None,
                exe: "game.exe".to_string(),
                args: Vec::new(),
                workdir: None,
            },
            engine: EngineConfig {
                wine: wine.to_string(),
                sync: SyncMode::Auto,
            },
            graphics: GraphicsConfig {
                backend,
                version: version.map(str::to_string),
                hud: false,
            },
            prefix: PrefixConfig {
                arch,
                mode: PrefixMode::Exclusive,
                wait: crate::recipe::PrefixWaitMode::Session,
                headless_safe: true,
                deps: Vec::new(),
            },
            env: Default::default(),
            process_overrides: Default::default(),
        }
    }

    #[test]
    fn prefix_reset_and_remove_preserve_symlink_and_reclone() {
        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None)
            .expect("resolve paths");
        paths.ensure_dirs().expect("ensure dirs");
        seed_wine_and_base(&paths, "mock-wine", true);

        let game_dir = paths.game_prefix_dir("demo");
        let pfx = game_dir.join("pfx");
        fs::create_dir_all(&pfx).expect("mkdir pfx");
        fs::write(pfx.join("system.reg"), b"dirty-game").expect("dirty");

        let meta = PrefixMetadata {
            game_id: "demo".to_string(),
            wine_id: "mock-wine".to_string(),
            backend: "builtin".to_string(),
            backend_version: None,
            arch: PrefixArch::Win64,
            headless_safe: true,
            managed_app_defaults: BTreeMap::new(),
            managed_global_dll_overrides: Vec::new(),
            installed_deps: Vec::new(),
        };
        write_toml_file(&game_dir.join(PREFIX_MANIFEST), &meta).expect("write manifest");

        let reset_pfx = reset_prefix(&paths, "demo").expect("reset prefix");
        assert_eq!(
            fs::read(reset_pfx.join("system.reg")).unwrap(),
            b"clean-base"
        );
        #[cfg(unix)]
        assert_eq!(fs::read_link(reset_pfx.join("dosdevices/z:")).unwrap(), Path::new("/"));

        remove_prefix(&paths, "demo").expect("remove prefix");
        assert!(!game_dir.exists());

        let err = remove_prefix(&paths, "demo").expect_err("missing prefix");
        assert!(matches!(err, PhotonError::PrefixNotFound(_)));
    }

    #[test]
    fn reset_prefix_errors_without_destroying_existing_pfx_on_dxmt_failure() {
        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", true);

        let game_dir = paths.game_prefix_dir("dxmt-demo");
        let pfx = game_dir.join("pfx");
        fs::create_dir_all(&pfx).unwrap();
        fs::write(pfx.join("save.dat"), b"keep-me").unwrap();

        // Missing backend_version must fail without wiping pfx/
        let bad_meta = PrefixMetadata {
            game_id: "dxmt-demo".to_string(),
            wine_id: "mock-wine".to_string(),
            backend: "dxmt".to_string(),
            backend_version: None,
            arch: PrefixArch::Win64,
            headless_safe: true,
            managed_app_defaults: BTreeMap::new(),
            managed_global_dll_overrides: Vec::new(),
            installed_deps: Vec::new(),
        };
        write_toml_file(&game_dir.join(PREFIX_MANIFEST), &bad_meta).unwrap();

        let err = reset_prefix(&paths, "dxmt-demo").expect_err("missing backend_version");
        assert!(matches!(err, PhotonError::CorruptManifest(_)));
        assert_eq!(fs::read(pfx.join("save.dat")).unwrap(), b"keep-me");
    }

    #[test]
    fn init_recipe_prefix_is_idempotent_and_rejects_metadata_drift() {
        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None)
            .expect("resolve paths");
        paths.ensure_dirs().expect("ensure dirs");
        seed_wine_and_base(&paths, "mock-wine", false);
        seed_wine_and_base(&paths, "other-wine", false);

        let recipe = seed_recipe(
            "save-test",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );

        let first = init_recipe_prefix(&paths, &recipe).expect("first init");
        let save_marker = first.prefix_dir.join("savegame.dat");
        fs::write(&save_marker, b"player-progress-123").expect("write save marker");

        let second = init_recipe_prefix(&paths, &recipe).expect("second init");
        assert_eq!(first.prefix_dir, second.prefix_dir);
        assert_eq!(fs::read(&save_marker).unwrap(), b"player-progress-123");

        // Changing wine_id or arch must fail with PrefixMismatch instructing init --recreate
        let drifted_wine = seed_recipe(
            "save-test",
            "other-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let err = init_recipe_prefix(&paths, &drifted_wine).expect_err("wine drift");
        assert!(matches!(err, PhotonError::PrefixMismatch(ref m) if m.contains("photon init save-test --recreate")));

        let drifted_arch = seed_recipe(
            "save-test",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Wow64,
        );
        let err = init_recipe_prefix(&paths, &drifted_arch).expect_err("arch drift");
        assert!(matches!(err, PhotonError::PrefixMismatch(ref m) if m.contains("photon init save-test --recreate")));

        // Backend & backend_version drift detection via check_prefix_metadata_match
        let existing_meta: PrefixMetadata =
            read_toml_file(&paths.game_prefix_dir("save-test").join(PREFIX_MANIFEST)).unwrap();
        let drifted_backend = seed_recipe(
            "save-test",
            "mock-wine",
            GraphicsBackendKind::Dxmt,
            Some("v0.81"),
            PrefixArch::Win64,
        );
        let err = check_prefix_metadata_match(&existing_meta, &drifted_backend)
            .expect_err("backend drift");
        assert!(matches!(err, PhotonError::PrefixMismatch(ref m) if m.contains("backend")));

        let dxmt_meta = PrefixMetadata {
            backend: "dxmt".to_string(),
            backend_version: Some("v0.80".to_string()),
            ..existing_meta.clone()
        };
        let err = check_prefix_metadata_match(&dxmt_meta, &drifted_backend)
            .expect_err("backend_version drift");
        assert!(matches!(err, PhotonError::PrefixMismatch(ref m) if m.contains("backend_version")));

        // Seed snapshot + installed_deps, verify recreate: true rebuilds & preserves snapshots/
        let snap_marker = paths
            .game_snapshots_dir("save-test")
            .join("clean/snapshot.toml");
        fs::create_dir_all(snap_marker.parent().unwrap()).unwrap();
        fs::write(&snap_marker, b"keep-snapshot").unwrap();
        let mut with_deps = existing_meta.clone();
        with_deps.installed_deps.push("vcrun2019".to_string());
        write_toml_file(&paths.game_prefix_dir("save-test").join(PREFIX_MANIFEST), &with_deps).unwrap();

        let recreated = init_recipe_prefix_with_options(
            &paths,
            &drifted_wine,
            InitOptions {
                skip_deps: true,
                recreate: true,
                from_prefix: None,
            },
        )
        .expect("recreate should succeed");
        assert_eq!(recreated.wine_id, "other-wine");
        assert!(!save_marker.exists(), "recreated prefix must be fresh from base");
        assert_eq!(fs::read(&snap_marker).unwrap(), b"keep-snapshot");
        let after_meta: PrefixMetadata =
            read_toml_file(&paths.game_prefix_dir("save-test").join(PREFIX_MANIFEST)).unwrap();
        assert_eq!(after_meta.wine_id, "other-wine");
        assert!(after_meta.installed_deps.is_empty());

        // Failed backend install during recreate: true leaves existing pfx & prefix.toml intact
        fs::write(&save_marker, b"must-survive").unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &drifted_backend,
            InitOptions {
                skip_deps: true,
                recreate: true,
                from_prefix: None,
            },
        )
        .expect_err("missing dxmt must fail recreate");
        assert!(matches!(err, PhotonError::EngineNotFound { .. }));
        assert_eq!(fs::read(&save_marker).unwrap(), b"must-survive");
        let intact_meta: PrefixMetadata =
            read_toml_file(&paths.game_prefix_dir("save-test").join(PREFIX_MANIFEST)).unwrap();
        assert_eq!(intact_meta.wine_id, "other-wine");

        // Missing prefix.toml on existing pfx dir must error cleanly with CorruptManifest
        fs::remove_file(paths.game_prefix_dir("save-test").join(PREFIX_MANIFEST)).unwrap();
        let err = init_recipe_prefix(&paths, &drifted_wine).expect_err("missing prefix.toml");
        assert!(matches!(err, PhotonError::CorruptManifest(ref m) if m.contains("photon init save-test --recreate")));
        // reset_prefix on missing prefix.toml with existing pfx/ also returns CorruptManifest
        let reset_err = reset_prefix(&paths, "save-test").expect_err("reset missing prefix.toml");
        assert!(matches!(reset_err, PhotonError::CorruptManifest(ref m) if m.contains("photon init save-test --recreate")));
    }

    #[test]
    fn base_prefix_readiness_requires_headless_safe_when_requested() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join("base");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("system.reg"), b"reg").unwrap();
        fs::write(
            base.join(BASE_READY_MARKER),
            b"wine_id=test\nheadless_safe=false\n",
        )
        .unwrap();

        assert!(base_prefix_is_ready(&base, false));
        assert!(!base_prefix_is_ready(&base, true));
    }

    #[test]
    fn isolated_wine_env_respects_prefix_arch() {
        let tmp = TempDir::new().expect("tempdir");
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None)
            .expect("resolve paths");
        let pfx = tmp.path().join("pfx");

        let win64_env =
            isolated_wine_env_for_arch(&paths, &pfx, HEADLESS_DLL_OVERRIDES, PrefixArch::Win64);
        assert!(win64_env.contains(&("WINEARCH".to_string(), "win64".to_string())));
        let win64_remove = isolated_wine_env_remove_for_arch(PrefixArch::Win64);
        assert!(!win64_remove.contains(&"WINEARCH".to_string()));

        let wow64_env =
            isolated_wine_env_for_arch(&paths, &pfx, HEADLESS_DLL_OVERRIDES, PrefixArch::Wow64);
        assert!(!wow64_env.iter().any(|(k, _)| k == "WINEARCH"));
        let wow64_remove = isolated_wine_env_remove_for_arch(PrefixArch::Wow64);
        assert!(wow64_remove.contains(&"WINEARCH".to_string()));
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn ensure_base_prefix_invokes_cjk_font_replacements_non_fatally() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        let calls_log = tmp.path().join("base_wine_calls.log");
        let fake_wine = tmp.path().join("mock_wine.sh");
        let fake_srv = tmp.path().join("mock_srv.sh");
        // Succeeds on `wineboot -u` (writing system.reg with STHeiti), fails on `reg add` for CJK fonts.
        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$1\" = \"wineboot\" ]; then\n\
                   printf 'WINE REGISTRY Version 2\\n[Software\\\\\\\\Microsoft\\\\\\\\Windows NT\\\\\\\\CurrentVersion\\\\\\\\Fonts]\\n\"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\\n' > \"$WINEPREFIX/system.reg\"\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$1\" = \"reg\" ]; then\n\
                   exit 1\n\
                 fi\n\
                 exit 0\n",
                calls_log.display()
            ),
        )
        .unwrap();
        fs::write(&fake_srv, "#!/bin/sh\nexit 0\n").unwrap();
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

        let base = ensure_base_prefix(&paths, &overlay, "cjk-mock", false)
            .expect("CJK font replacement failure must be non-fatal in ensure_base_prefix");
        assert!(base_prefix_is_ready(&base, false));
        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(
            calls.contains(r"reg add HKCU\Software\Wine\Fonts\Replacements /v "),
            "expected ensure_base_prefix to invoke CJK font replacements, calls:\n{calls}"
        );

        // Symlinked user.reg or system.reg created in staging MUST fail closed with UnsafePath.
        let ext_reg = tmp.path().join("external.reg");
        fs::write(&ext_reg, "EXTERNAL\n").unwrap();
        for (wine_id, link_name) in [
            ("cjk-sym-user", "user.reg"),
            ("cjk-sym-sys", "system.reg"),
        ] {
            let sym_log = tmp.path().join(format!("{wine_id}.log"));
            let sym_wine = tmp.path().join(format!("{wine_id}.sh"));
            fs::write(
                &sym_wine,
                format!(
                    "#!/bin/sh\n\
                     printf '%s\\n' \"$*\" >> {log}\n\
                     if [ \"$1\" = \"wineboot\" ]; then\n\
                       ln -s {ext} \"$WINEPREFIX/{link_name}\"\n\
                       exit 0\n\
                     fi\n\
                     exit 0\n",
                    log = sh_single_quote(&sym_log),
                    ext = sh_single_quote(&ext_reg),
                ),
            )
            .unwrap();
            let mut perms = fs::metadata(&sym_wine).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&sym_wine, perms).unwrap();
            let sym_overlay = OverlayRuntime {
                wine_bin: sym_wine,
                ..overlay.clone()
            };
            let err = ensure_base_prefix(&paths, &sym_overlay, wine_id, false)
                .expect_err("ensure_base_prefix must propagate UnsafePath for symlinked reg file");
            assert!(matches!(err, PhotonError::UnsafePath(_)), "{wine_id}: {err}");
            assert!(!base_prefix_is_ready(&paths.base_prefixes_dir().join(wine_id), false));
            let sym_calls = fs::read_to_string(&sym_log).unwrap();
            assert!(!sym_calls.contains("reg add"), "{wine_id}: {sym_calls}");
        }
        assert_eq!(fs::read_to_string(&ext_reg).unwrap(), "EXTERNAL\n");
    }

    fn seed_prefix_meta(
        game_id: &str,
        wine_id: &str,
        backend: &str,
        arch: PrefixArch,
        headless_safe: bool,
    ) -> PrefixMetadata {
        PrefixMetadata {
            game_id: game_id.to_string(),
            wine_id: wine_id.to_string(),
            backend: backend.to_string(),
            backend_version: None,
            arch,
            headless_safe,
            managed_app_defaults: BTreeMap::new(),
            managed_global_dll_overrides: Vec::new(),
            installed_deps: Vec::new(),
        }
    }

    fn seed_prefix_with_meta(
        paths: &PhotonPaths,
        game_id: &str,
        meta: &PrefixMetadata,
    ) -> PathBuf {
        let game_dir = paths.game_prefix_dir(game_id);
        let pfx = game_dir.join("pfx");
        fs::create_dir_all(&pfx).expect("mkdir pfx");
        write_toml_file(&game_dir.join(PREFIX_MANIFEST), meta).expect("write prefix manifest");
        pfx
    }

    fn seed_dxmt_engine(paths: &PhotonPaths, id: &str, dlls: &[(&str, &[u8])]) {
        let dir = paths.engines_dxmt_dir().join(id);
        fs::create_dir_all(dir.join("x86_64-unix")).expect("mkdir dxmt unix");
        fs::create_dir_all(dir.join("x86_64-windows")).expect("mkdir dxmt windows");
        fs::write(dir.join("x86_64-unix/winemetal.so"), b"dxmt-so").expect("write dxmt so");
        for (name, bytes) in dlls {
            fs::write(dir.join("x86_64-windows").join(name), bytes).expect("write dxmt dll");
        }
        let meta = crate::engine::DxmtEngine {
            id: id.to_string(),
            kind: EngineKind::Dxmt,
            version: id.to_string(),
            root: ".".to_string(),
            supports_64bit: true,
            supports_32bit: false,
            sha256: None,
        };
        write_toml_file(&dir.join(ENGINE_MANIFEST), &meta).expect("write dxmt manifest");
    }

    fn seed_d3dmetal_engine(
        paths: &PhotonPaths,
        id: &str,
        root: &Path,
        dlls: &[&str],
    ) -> crate::engine::D3dMetalEngine {
        let ext = root.join("redist/lib/external");
        let win64 = root.join("redist/lib/wine/x86_64-windows");
        fs::create_dir_all(ext.join("D3DMetal.framework")).expect("mkdir framework");
        fs::write(ext.join("libd3dshared.dylib"), b"d3dshared").expect("write dylib");
        fs::create_dir_all(&win64).expect("mkdir d3dmetal wine64");
        for dll in dlls {
            fs::write(win64.join(dll), format!("d3dmetal-{dll}")).expect("write d3dmetal dll");
        }
        let engine = crate::engine::D3dMetalEngine {
            id: id.to_string(),
            kind: EngineKind::D3dmetal,
            version: id.to_string(),
            source_path: root.to_path_buf(),
            external_dir: ext,
            wine_x64_dir: win64,
            dll_files: dlls.iter().map(|dll| (*dll).to_string()).collect(),
        };
        let dir = paths.engines_d3dmetal_dir().join(id);
        fs::create_dir_all(&dir).expect("mkdir d3dmetal engine dir");
        write_toml_file(&dir.join(ENGINE_MANIFEST), &engine).expect("write d3dmetal manifest");
        engine
    }

    fn seed_metal_view_wine_dirs(paths: &PhotonPaths, wine_id: &str) {
        let wine_dir = paths.engines_wine_dir().join(wine_id);
        fs::create_dir_all(wine_dir.join("lib/wine/x86_64-unix")).expect("mkdir wine unix");
        fs::create_dir_all(wine_dir.join("lib/wine/x86_64-windows")).expect("mkdir wine win64");
    }

    #[test]
    fn prefix_clone_source_parse_valid_and_invalid() {
        let plain = PrefixCloneSource::parse("steam").expect("parse plain");
        assert_eq!(
            plain,
            PrefixCloneSource {
                game_id: "steam".to_string(),
                snapshot_id: None,
            }
        );

        let snap = PrefixCloneSource::parse("steam:installed").expect("parse snapshot");
        assert_eq!(
            snap,
            PrefixCloneSource {
                game_id: "steam".to_string(),
                snapshot_id: Some("installed".to_string()),
            }
        );

        for bad in ["", ":snap", "steam:", "a:b:c"] {
            assert!(
                matches!(PrefixCloneSource::parse(bad), Err(PhotonError::InvalidInput(_))),
                "expected InvalidInput for {bad:?}"
            );
        }
        assert!(matches!(
            PrefixCloneSource::parse("../evil"),
            Err(PhotonError::InvalidGameId(_))
        ));
        assert!(matches!(
            PrefixCloneSource::parse("steam:../bad"),
            Err(PhotonError::InvalidSnapshotId(_))
        ));
    }

    #[test]
    fn init_from_prefix_clones_user_files_without_touching_source() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", false);

        let src_meta = seed_prefix_meta("steam", "mock-wine", "builtin", PrefixArch::Win64, true);
        let src_pfx = seed_prefix_with_meta(&paths, "steam", &src_meta);
        let steam_dir = src_pfx.join("drive_c/Program Files (x86)/Steam");
        fs::create_dir_all(&steam_dir).unwrap();
        let steam_exe = steam_dir.join("steam.exe");
        fs::write(&steam_exe, b"steam-binary-from-prefix").unwrap();
        let source_manifest_before =
            fs::read_to_string(paths.game_prefix_dir("steam").join(PREFIX_MANIFEST)).unwrap();

        let recipe = seed_recipe(
            "steam-alt",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let summary = init_recipe_prefix_with_options(
            &paths,
            &recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .expect("clone from prefix");

        assert_eq!(summary.base_prefix_dir, src_pfx);
        let dst_exe = summary.prefix_dir.join("drive_c/Program Files (x86)/Steam/steam.exe");
        assert_eq!(fs::read(&dst_exe).unwrap(), b"steam-binary-from-prefix");

        // Target writes must not leak back into the source prefix.
        fs::write(&dst_exe, b"mutated-target-only").unwrap();
        assert_eq!(fs::read(&steam_exe).unwrap(), b"steam-binary-from-prefix");
        assert_eq!(
            fs::read_to_string(paths.game_prefix_dir("steam").join(PREFIX_MANIFEST)).unwrap(),
            source_manifest_before
        );
        let dst_meta: PrefixMetadata =
            read_toml_file(&paths.game_prefix_dir("steam-alt").join(PREFIX_MANIFEST)).unwrap();
        assert_eq!(dst_meta.game_id, "steam-alt");
    }

    #[test]
    fn init_from_snapshot_uses_snapshot_contents_and_leaves_source_untouched() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", false);

        let src_meta = seed_prefix_meta("steam", "mock-wine", "builtin", PrefixArch::Win64, true);
        let src_pfx = seed_prefix_with_meta(&paths, "steam", &src_meta);
        let steam_dir = src_pfx.join("drive_c/Program Files (x86)/Steam");
        fs::create_dir_all(&steam_dir).unwrap();
        let src_exe = steam_dir.join("steam.exe");
        fs::write(&src_exe, b"snapshot-steam").unwrap();

        let snap = crate::prefix::snapshot::create_snapshot(
            &paths,
            "steam",
            Some("installed"),
            Some("with steam"),
        )
        .expect("create snapshot");
        assert_eq!(snap.id, "installed");
        fs::write(&src_exe, b"live-source-after-snapshot").unwrap();

        let recipe = seed_recipe(
            "steam-snap-alt",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let summary = init_recipe_prefix_with_options(
            &paths,
            &recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: Some("installed".to_string()),
                }),
            },
        )
        .expect("clone from snapshot");

        let snap_pfx = paths.game_snapshot_dir("steam", "installed").join("pfx");
        assert_eq!(summary.base_prefix_dir, snap_pfx);
        assert_eq!(
            fs::read(summary.prefix_dir.join("drive_c/Program Files (x86)/Steam/steam.exe")).unwrap(),
            b"snapshot-steam"
        );
        assert_eq!(fs::read(&src_exe).unwrap(), b"live-source-after-snapshot");
        assert_eq!(
            fs::read(snap_pfx.join("drive_c/Program Files (x86)/Steam/steam.exe")).unwrap(),
            b"snapshot-steam"
        );
    }

    #[cfg(unix)]
    #[test]
    fn init_from_prefix_dxmt_to_builtin_restores_stock_dlls_and_removes_winemetal() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", true);
        seed_metal_view_wine_dirs(&paths, "mock-wine");

        let base = paths.base_prefixes_dir().join("mock-wine");
        fs::create_dir_all(base.join("drive_c/windows/system32")).unwrap();
        fs::create_dir_all(base.join("drive_c/windows/syswow64")).unwrap();
        fs::write(
            base.join("drive_c/windows/system32/d3d11.dll"),
            b"stock-d3d11",
        )
        .unwrap();
        fs::write(base.join("drive_c/windows/system32/dxgi.dll"), b"stock-dxgi").unwrap();
        fs::write(
            base.join("drive_c/windows/syswow64/d3d11.dll"),
            b"stock-d3d11-32",
        )
        .unwrap();

        seed_dxmt_engine(
            &paths,
            "v0.81",
            &[
                ("d3d11.dll", b"dxmt-d3d11"),
                ("dxgi.dll", b"dxmt-dxgi"),
                ("winemetal.dll", b"dxmt-winemetal"),
            ],
        );
        let src_recipe = seed_recipe(
            "dxmt-src",
            "mock-wine",
            GraphicsBackendKind::Dxmt,
            Some("v0.81"),
            PrefixArch::Win64,
        );
        let src_summary = init_recipe_prefix(&paths, &src_recipe).expect("init dxmt source");
        let src_sys32 = src_summary.prefix_dir.join("drive_c/windows/system32");
        assert_eq!(fs::read(src_sys32.join("d3d11.dll")).unwrap(), b"dxmt-d3d11");
        assert_eq!(
            fs::read(src_sys32.join("d3d11.dll.bak")).unwrap(),
            b"stock-d3d11"
        );
        assert!(src_sys32.join("winemetal.dll").is_file());

        let outside = home.path().join("outside-winemetal.dll");
        fs::write(&outside, b"outside-dll").unwrap();
        let src_syswow = src_summary.prefix_dir.join("drive_c/windows/syswow64");
        std::os::unix::fs::symlink(&outside, src_syswow.join("winemetal.dll")).unwrap();

        let dst_recipe = seed_recipe(
            "builtin-dst",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let dst_summary = init_recipe_prefix_with_options(
            &paths,
            &dst_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "dxmt-src".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .expect("clone dxmt -> builtin");

        let dst_sys32 = dst_summary.prefix_dir.join("drive_c/windows/system32");
        assert_eq!(fs::read(dst_sys32.join("d3d11.dll")).unwrap(), b"stock-d3d11");
        assert_eq!(fs::read(dst_sys32.join("dxgi.dll")).unwrap(), b"stock-dxgi");
        assert!(fs::symlink_metadata(dst_sys32.join("d3d11.dll.bak")).is_err());
        assert!(fs::symlink_metadata(dst_sys32.join("dxgi.dll.bak")).is_err());
        assert!(fs::symlink_metadata(dst_sys32.join("winemetal.dll")).is_err());
        let dst_syswow = dst_summary.prefix_dir.join("drive_c/windows/syswow64");
        assert!(fs::symlink_metadata(dst_syswow.join("winemetal.dll")).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"outside-dll");

        // Source dxmt prefix remains intact.
        assert_eq!(fs::read(src_sys32.join("d3d11.dll")).unwrap(), b"dxmt-d3d11");
        assert_eq!(
            fs::read(src_sys32.join("d3d11.dll.bak")).unwrap(),
            b"stock-d3d11"
        );
        assert!(src_sys32.join("winemetal.dll").is_file());
        assert!(
            fs::symlink_metadata(src_syswow.join("winemetal.dll"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn init_from_prefix_d3dmetal_to_dxmt_removes_symlinks_restores_bak_and_installs_dxmt() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", true);
        seed_metal_view_wine_dirs(&paths, "mock-wine");

        let base = paths.base_prefixes_dir().join("mock-wine");
        fs::create_dir_all(base.join("drive_c/windows/system32")).unwrap();
        fs::create_dir_all(base.join("drive_c/windows/syswow64")).unwrap();
        fs::write(
            base.join("drive_c/windows/system32/d3d11.dll"),
            b"stock-d3d11",
        )
        .unwrap();
        fs::write(base.join("drive_c/windows/system32/dxgi.dll"), b"stock-dxgi").unwrap();

        let gptk_root = home.path().join("gptk");
        let d3d_engine = seed_d3dmetal_engine(
            &paths,
            "gptk2",
            &gptk_root,
            &["d3d12.dll", "d3d11.dll", "dxgi.dll"],
        );
        let src_recipe = seed_recipe(
            "metal-src",
            "mock-wine",
            GraphicsBackendKind::D3dmetal,
            Some("gptk2"),
            PrefixArch::Win64,
        );
        let src_summary = init_recipe_prefix(&paths, &src_recipe).expect("init d3dmetal source");
        let src_sys32 = src_summary.prefix_dir.join("drive_c/windows/system32");
        assert!(
            fs::symlink_metadata(src_sys32.join("d3d12.dll"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(fs::symlink_metadata(src_sys32.join("d3d12.dll.bak")).is_err());
        assert_eq!(
            fs::read_link(src_sys32.join("d3d12.dll")).unwrap(),
            d3d_engine.wine_x64_dir.join("d3d12.dll")
        );
        assert_eq!(
            fs::read(src_sys32.join("d3d11.dll.bak")).unwrap(),
            b"stock-d3d11"
        );
        assert_eq!(fs::read(src_sys32.join("dxgi.dll.bak")).unwrap(), b"stock-dxgi");

        seed_dxmt_engine(
            &paths,
            "v0.81",
            &[
                ("d3d11.dll", b"dxmt-d3d11"),
                ("dxgi.dll", b"dxmt-dxgi"),
                ("winemetal.dll", b"dxmt-winemetal"),
            ],
        );
        let dst_recipe = seed_recipe(
            "dxmt-dst",
            "mock-wine",
            GraphicsBackendKind::Dxmt,
            Some("v0.81"),
            PrefixArch::Win64,
        );
        let dst_summary = init_recipe_prefix_with_options(
            &paths,
            &dst_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "metal-src".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .expect("clone d3dmetal -> dxmt");

        let dst_sys32 = dst_summary.prefix_dir.join("drive_c/windows/system32");
        assert!(fs::symlink_metadata(dst_sys32.join("d3d12.dll")).is_err());
        assert_eq!(fs::read(dst_sys32.join("d3d11.dll")).unwrap(), b"dxmt-d3d11");
        assert_eq!(fs::read(dst_sys32.join("dxgi.dll")).unwrap(), b"dxmt-dxgi");
        assert_eq!(
            fs::read(dst_sys32.join("d3d11.dll.bak")).unwrap(),
            b"stock-d3d11"
        );
        assert_eq!(
            fs::read(dst_sys32.join("dxgi.dll.bak")).unwrap(),
            b"stock-dxgi"
        );
        assert_eq!(
            fs::read(dst_sys32.join("winemetal.dll")).unwrap(),
            b"dxmt-winemetal"
        );

        // Source D3DMetal prefix remains intact.
        assert!(
            fs::symlink_metadata(src_sys32.join("d3d12.dll"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(src_sys32.join("d3d11.dll")).unwrap(),
            d3d_engine.wine_x64_dir.join("d3d11.dll")
        );
        assert_eq!(
            fs::read(src_sys32.join("d3d11.dll.bak")).unwrap(),
            b"stock-d3d11"
        );
        assert_eq!(
            fs::read(d3d_engine.wine_x64_dir.join("d3d12.dll")).unwrap(),
            b"d3dmetal-d3d12.dll"
        );
    }

    #[test]
    fn restore_prefix_backend_backups_handles_case_insensitive_names() {
        let tmp = TempDir::new().unwrap();
        let pfx = tmp.path().join("pfx");
        let sys32 = pfx.join("drive_c/windows/system32");
        fs::create_dir_all(&sys32).unwrap();
        fs::write(sys32.join("D3D11.DLL"), b"dxmt-current").unwrap();
        fs::write(sys32.join("D3D11.DLL.BAK"), b"stock-original").unwrap();
        fs::write(sys32.join("WINEMETAL.DLL"), b"dxmt-only").unwrap();
        fs::write(sys32.join("D3D10.DLL"), b"active-keep").unwrap();

        restore_prefix_backend_backups(&pfx, "dxmt").expect("restore backups");

        assert_eq!(fs::read(sys32.join("D3D11.DLL")).unwrap(), b"stock-original");
        assert!(fs::symlink_metadata(sys32.join("D3D11.DLL.BAK")).is_err());
        assert!(fs::symlink_metadata(sys32.join("WINEMETAL.DLL")).is_err());
        assert_eq!(fs::read(sys32.join("D3D10.DLL")).unwrap(), b"active-keep");
    }

    #[cfg(unix)]
    #[test]
    fn restore_prefix_backend_backups_rejects_symlinked_bak_without_modifying_target() {
        let tmp = TempDir::new().unwrap();
        let pfx = tmp.path().join("pfx");
        let sys32 = pfx.join("drive_c/windows/system32");
        fs::create_dir_all(&sys32).unwrap();
        fs::write(sys32.join("D3D10.DLL"), b"active-keep").unwrap();

        let outside = tmp.path().join("outside.dll");
        fs::write(&outside, b"do-not-touch").unwrap();
        std::os::unix::fs::symlink(&outside, sys32.join("D3D10.DLL.BAK")).unwrap();

        let err = restore_prefix_backend_backups(&pfx, "dxmt").expect_err("symlink bak must fail");
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");
        assert_eq!(fs::read(&outside).unwrap(), b"do-not-touch");
        assert_eq!(fs::read(sys32.join("D3D10.DLL")).unwrap(), b"active-keep");
        assert!(
            fs::symlink_metadata(sys32.join("D3D10.DLL.BAK"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn init_from_prefix_seeds_managed_state_and_cleans_stale_overrides() {
        use std::os::unix::fs::PermissionsExt;

        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        let wine_dir = paths.engines_wine_dir().join("mock-wine");
        fs::create_dir_all(wine_dir.join("bin")).unwrap();
        let calls_log = home.path().join("reg_calls.log");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n\
             reg_file=\"$WINEPREFIX/user.reg\"\n\
             touch \"$reg_file\"\n\
             sec=$(printf '%s' \"$3\" | sed 's/^HKCU\\\\//; s/\\\\/\\\\\\\\/g')\n\
             if [ \"$2\" = \"add\" ]; then\n\
               printf '[%s]\\n\"%s\"=\"%s\"\\n' \"$sec\" \"$5\" \"$9\" >> \"$reg_file\"\n\
             elif [ \"$2\" = \"delete\" ]; then\n\
               grep -v \"\\\"$5\\\"=\" \"$reg_file\" > \"$reg_file.tmp\" || true\n\
               mv \"$reg_file.tmp\" \"$reg_file\"\n\
             fi\n",
            calls_log.display()
        );
        fs::write(wine_dir.join("bin/wine"), script).unwrap();
        fs::write(wine_dir.join("bin/wineserver"), "#!/bin/sh\nexit 0\n").unwrap();
        for s in [wine_dir.join("bin/wine"), wine_dir.join("bin/wineserver")] {
            let mut perms = fs::metadata(&s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&s, perms).unwrap();
        }
        let wine_meta = WineEngine {
            id: "mock-wine".to_string(),
            kind: EngineKind::Wine,
            version: "1.0".to_string(),
            root: ".".to_string(),
            wine_bin: "bin/wine".to_string(),
            wineserver_bin: "bin/wineserver".to_string(),
            supports_msync: false,
            supports_esync: false,
            supports_dxmt_metal_view: false,
            supports_wow64: true,
            sha256: None,
        };
        write_toml_file(&wine_dir.join(ENGINE_MANIFEST), &wine_meta).unwrap();

        let mut src_meta = seed_prefix_meta("steam", "mock-wine", "builtin", PrefixArch::Win64, true);
        src_meta
            .managed_app_defaults
            .insert("Old.exe".to_string(), vec!["dxgi".to_string()]);
        src_meta.managed_global_dll_overrides = vec!["dxgi".to_string()];
        src_meta.installed_deps = vec!["vcrun2019".to_string()];
        let src_pfx = seed_prefix_with_meta(&paths, "steam", &src_meta);
        fs::write(
            src_pfx.join("user.reg"),
            "[Software\\\\Wine\\\\AppDefaults\\\\Old.exe\\\\DllOverrides]\n\"dxgi\"=\"builtin\"\n[Software\\\\Wine\\\\DllOverrides]\n\"dxgi\"=\"native,builtin\"\n",
        )
        .unwrap();

        let mut recipe = seed_recipe(
            "target",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        recipe
            .process_overrides
            .dll_overrides
            .insert("Launcher.exe".to_string(), "d3d11=b".to_string());
        let summary = init_recipe_prefix_with_options(
            &paths,
            &recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .expect("clone with managed state");

        let meta_after: PrefixMetadata =
            read_toml_file(&paths.game_prefix_dir("target").join(PREFIX_MANIFEST)).unwrap();
        assert_eq!(meta_after.installed_deps, vec!["vcrun2019".to_string()]);
        assert_eq!(
            meta_after.managed_app_defaults.get("Launcher.exe"),
            Some(&vec!["d3d11".to_string()])
        );
        assert!(!meta_after.managed_app_defaults.contains_key("Old.exe"));
        assert!(meta_after.managed_global_dll_overrides.is_empty());
        assert!(
            appdefaults::user_reg_has_appdefault(
                &summary.prefix_dir,
                "Launcher.exe",
                "d3d11",
                "builtin"
            )
            .unwrap()
        );
        assert!(
            !appdefaults::user_reg_has_appdefault(
                &summary.prefix_dir,
                "Old.exe",
                "dxgi",
                "builtin"
            )
            .unwrap()
        );
        assert!(
            !appdefaults::user_reg_has_global_dll_override(
                &summary.prefix_dir,
                "dxgi",
                "native,builtin"
            )
            .unwrap()
        );
        let log_txt = fs::read_to_string(&calls_log).unwrap();
        assert!(log_txt.contains(
            "reg delete HKCU\\Software\\Wine\\AppDefaults\\Old.exe\\DllOverrides /v dxgi /f"
        ));
        assert!(log_txt.contains("reg delete HKCU\\Software\\Wine\\DllOverrides /v dxgi /f"));
        assert!(log_txt.contains(
            "reg add HKCU\\Software\\Wine\\AppDefaults\\Launcher.exe\\DllOverrides /v d3d11 /t REG_SZ /d builtin /f"
        ));

        let src_meta_after: PrefixMetadata =
            read_toml_file(&paths.game_prefix_dir("steam").join(PREFIX_MANIFEST)).unwrap();
        assert_eq!(src_meta_after, src_meta);
        let src_reg = fs::read_to_string(src_pfx.join("user.reg")).unwrap();
        assert!(src_reg.contains("\"dxgi\""));
        assert!(!src_reg.contains("Launcher.exe"));
    }

    #[test]
    fn init_from_prefix_rejects_existing_self_clone_mismatch_and_missing_sources() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", false);

        let src_meta = seed_prefix_meta("steam", "mock-wine", "builtin", PrefixArch::Win64, true);
        seed_prefix_with_meta(&paths, "steam", &src_meta);

        // Target already exists without --recreate.
        let existing_recipe = seed_recipe(
            "target",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let target_pfx = seed_prefix_with_meta(
            &paths,
            "target",
            &seed_prefix_meta("target", "mock-wine", "builtin", PrefixArch::Win64, true),
        );
        fs::write(target_pfx.join("keep.txt"), b"keep-target").unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &existing_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PhotonError::InvalidInput(ref m)
                if m.contains("already exists") && m.contains("--recreate")
        ));
        assert_eq!(fs::read(target_pfx.join("keep.txt")).unwrap(), b"keep-target");

        // Self-clone without a snapshot.
        let self_recipe = seed_recipe(
            "selfclone",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let err = init_recipe_prefix_with_options(
            &paths,
            &self_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "selfclone".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PhotonError::InvalidInput(ref m) if m.contains("itself")
        ));

        // Wine, arch, and headless_safe mismatches are all listed.
        seed_wine_and_base(&paths, "other-wine", false);
        let mut mismatch_recipe = seed_recipe(
            "mismatch",
            "other-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Wow64,
        );
        mismatch_recipe.prefix.headless_safe = false;
        let err = init_recipe_prefix_with_options(
            &paths,
            &mismatch_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PhotonError::PrefixMismatch(ref m)
                if m.contains("wine (") && m.contains("arch (") && m.contains("headless_safe (")
        ));

        // Missing source prefix.
        let missing_recipe = seed_recipe(
            "missing-target",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let err = init_recipe_prefix_with_options(
            &paths,
            &missing_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "no-such".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::PrefixNotFound(ref id) if id == "no-such"));

        // Missing source snapshot.
        let missing_snap_recipe = seed_recipe(
            "missing-snap-target",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let err = init_recipe_prefix_with_options(
            &paths,
            &missing_snap_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: Some("nope".to_string()),
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PhotonError::SnapshotNotFound { ref game_id, ref snapshot_id }
                if game_id == "steam" && snapshot_id == "nope"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn init_from_prefix_rejects_symlinked_sources_and_system32() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", false);

        let outside = home.path().join("outside");
        fs::create_dir_all(outside.join("pfx/drive_c/windows")).unwrap();
        fs::write(outside.join("pfx/outside.txt"), b"outside").unwrap();

        let make_recipe = |id: &str| {
            seed_recipe(
                id,
                "mock-wine",
                GraphicsBackendKind::Builtin,
                None,
                PrefixArch::Win64,
            )
        };
        let clone_opts = |game: &str, snap: Option<&str>| InitOptions {
            skip_deps: true,
            recreate: false,
            from_prefix: Some(PrefixCloneSource {
                game_id: game.to_string(),
                snapshot_id: snap.map(str::to_string),
            }),
        };

        // 1. Symlinked source prefix directory.
        let link_prefix_dir = paths.game_prefix_dir("link-prefix");
        fs::create_dir_all(link_prefix_dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link_prefix_dir).unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("t1"),
            clone_opts("link-prefix", None),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");

        // 2. Symlinked source pfx directory.
        let pfx_link_game = paths.game_prefix_dir("link-pfx");
        fs::create_dir_all(&pfx_link_game).unwrap();
        write_toml_file(
            &pfx_link_game.join(PREFIX_MANIFEST),
            &seed_prefix_meta("link-pfx", "mock-wine", "builtin", PrefixArch::Win64, true),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.join("pfx"), pfx_link_game.join("pfx")).unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("t2"),
            clone_opts("link-pfx", None),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");

        // 3. Symlinked snapshot directory.
        let snap_src_meta =
            seed_prefix_meta("snap-link-src", "mock-wine", "builtin", PrefixArch::Win64, true);
        let _snap_src_pfx = seed_prefix_with_meta(&paths, "snap-link-src", &snap_src_meta);
        let snapshots_dir = paths.game_snapshots_dir("snap-link-src");
        fs::create_dir_all(&snapshots_dir).unwrap();
        std::os::unix::fs::symlink(&outside, snapshots_dir.join("linked")).unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("t3"),
            clone_opts("snap-link-src", Some("linked")),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");

        // 4. Symlinked snapshot pfx directory.
        let snap_pfx_dir = paths.game_snapshot_dir("snap-link-src", "pfxlink");
        fs::create_dir_all(&snap_pfx_dir).unwrap();
        std::os::unix::fs::symlink(outside.join("pfx"), snap_pfx_dir.join("pfx")).unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("t4"),
            clone_opts("snap-link-src", Some("pfxlink")),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");

        // 5. Symlinked system32 inside source prefix pfx.
        let sys32_src_meta =
            seed_prefix_meta("sys32-link", "mock-wine", "builtin", PrefixArch::Win64, true);
        let sys32_pfx = seed_prefix_with_meta(&paths, "sys32-link", &sys32_src_meta);
        fs::create_dir_all(sys32_pfx.join("drive_c/windows")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("pfx/drive_c/windows"),
            sys32_pfx.join("drive_c/windows/system32"),
        )
        .unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("t5"),
            clone_opts("sys32-link", None),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");
        assert!(!paths.game_prefix_dir("t5").join("pfx").exists());
    }

    #[cfg(unix)]
    #[test]
    fn init_from_prefix_dxmt_to_builtin_preserves_restored_stock_winemetal() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", true);
        seed_metal_view_wine_dirs(&paths, "mock-wine");

        let base = paths.base_prefixes_dir().join("mock-wine");
        fs::create_dir_all(base.join("drive_c/windows/system32")).unwrap();
        fs::create_dir_all(base.join("drive_c/windows/syswow64")).unwrap();
        fs::write(
            base.join("drive_c/windows/system32/winemetal.dll"),
            b"stock-winemetal",
        )
        .unwrap();

        seed_dxmt_engine(
            &paths,
            "v0.81",
            &[
                ("d3d11.dll", b"dxmt-d3d11"),
                ("dxgi.dll", b"dxmt-dxgi"),
                ("winemetal.dll", b"dxmt-winemetal"),
            ],
        );
        let src_recipe = seed_recipe(
            "dxmt-src",
            "mock-wine",
            GraphicsBackendKind::Dxmt,
            Some("v0.81"),
            PrefixArch::Win64,
        );
        let src_summary = init_recipe_prefix(&paths, &src_recipe).expect("init dxmt source");
        let src_sys32 = src_summary.prefix_dir.join("drive_c/windows/system32");
        assert_eq!(
            fs::read(src_sys32.join("winemetal.dll")).unwrap(),
            b"dxmt-winemetal"
        );
        assert_eq!(
            fs::read(src_sys32.join("winemetal.dll.bak")).unwrap(),
            b"stock-winemetal"
        );

        let dst_recipe = seed_recipe(
            "builtin-dst",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let dst_summary = init_recipe_prefix_with_options(
            &paths,
            &dst_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "dxmt-src".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .expect("clone dxmt -> builtin");

        let dst_sys32 = dst_summary.prefix_dir.join("drive_c/windows/system32");
        assert_eq!(
            fs::read(dst_sys32.join("winemetal.dll")).unwrap(),
            b"stock-winemetal"
        );
        assert!(fs::symlink_metadata(dst_sys32.join("winemetal.dll.bak")).is_err());

        // Source DXMT prefix remains untouched.
        assert_eq!(
            fs::read(src_sys32.join("winemetal.dll")).unwrap(),
            b"dxmt-winemetal"
        );
        assert_eq!(
            fs::read(src_sys32.join("winemetal.dll.bak")).unwrap(),
            b"stock-winemetal"
        );
    }

    #[cfg(unix)]
    #[test]
    fn init_from_prefix_d3dmetal_to_builtin_preserves_stock_winemetal_and_removes_metalfx_link()
    {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", true);
        seed_metal_view_wine_dirs(&paths, "mock-wine");

        let base = paths.base_prefixes_dir().join("mock-wine");
        fs::create_dir_all(base.join("drive_c/windows/system32")).unwrap();
        fs::create_dir_all(base.join("drive_c/windows/syswow64")).unwrap();
        fs::write(
            base.join("drive_c/windows/system32/winemetal.dll"),
            b"stock-winemetal-regular",
        )
        .unwrap();

        let gptk_root = home.path().join("gptk");
        let d3d_engine = seed_d3dmetal_engine(
            &paths,
            "gptk3",
            &gptk_root,
            &[
                "d3d12.dll",
                "d3d11.dll",
                "dxgi.dll",
                "nvngx-on-metalfx.dll",
            ],
        );
        let src_recipe = seed_recipe(
            "metal-src",
            "mock-wine",
            GraphicsBackendKind::D3dmetal,
            Some("gptk3"),
            PrefixArch::Win64,
        );
        let src_summary = init_recipe_prefix(&paths, &src_recipe).expect("init d3dmetal source");
        let src_sys32 = src_summary.prefix_dir.join("drive_c/windows/system32");
        let src_winemetal_meta = fs::symlink_metadata(src_sys32.join("winemetal.dll")).unwrap();
        assert!(src_winemetal_meta.is_file());
        assert!(!src_winemetal_meta.file_type().is_symlink());
        assert_eq!(
            fs::read(src_sys32.join("winemetal.dll")).unwrap(),
            b"stock-winemetal-regular"
        );
        assert!(fs::symlink_metadata(src_sys32.join("winemetal.dll.bak")).is_err());
        assert_eq!(
            fs::read_link(src_sys32.join("nvngx-on-metalfx.dll")).unwrap(),
            d3d_engine.wine_x64_dir.join("nvngx-on-metalfx.dll")
        );

        let dst_recipe = seed_recipe(
            "builtin-dst",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let dst_summary = init_recipe_prefix_with_options(
            &paths,
            &dst_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "metal-src".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .expect("clone d3dmetal -> builtin");

        let dst_sys32 = dst_summary.prefix_dir.join("drive_c/windows/system32");
        let dst_winemetal_meta = fs::symlink_metadata(dst_sys32.join("winemetal.dll")).unwrap();
        assert!(dst_winemetal_meta.is_file());
        assert!(!dst_winemetal_meta.file_type().is_symlink());
        assert_eq!(
            fs::read(dst_sys32.join("winemetal.dll")).unwrap(),
            b"stock-winemetal-regular"
        );
        assert!(fs::symlink_metadata(dst_sys32.join("nvngx-on-metalfx.dll")).is_err());

        // Source D3DMetal prefix remains untouched.
        assert_eq!(
            fs::read(src_sys32.join("winemetal.dll")).unwrap(),
            b"stock-winemetal-regular"
        );
        assert!(
            fs::symlink_metadata(src_sys32.join("nvngx-on-metalfx.dll"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn init_from_prefix_dxmt_to_builtin_removes_dxmt_only_regular_files() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", true);
        seed_metal_view_wine_dirs(&paths, "mock-wine");

        let base = paths.base_prefixes_dir().join("mock-wine");
        fs::create_dir_all(base.join("drive_c/windows/system32")).unwrap();
        fs::create_dir_all(base.join("drive_c/windows/syswow64")).unwrap();
        fs::write(
            base.join("drive_c/windows/system32/d3d11.dll"),
            b"stock-d3d11",
        )
        .unwrap();
        fs::write(base.join("drive_c/windows/system32/dxgi.dll"), b"stock-dxgi").unwrap();

        seed_dxmt_engine(
            &paths,
            "v0.81",
            &[
                ("d3d11.dll", b"dxmt-d3d11"),
                ("dxgi.dll", b"dxmt-dxgi"),
                ("winemetal.dll", b"dxmt-winemetal"),
                ("nvngx.dll", b"dxmt-nvngx"),
            ],
        );
        let src_recipe = seed_recipe(
            "dxmt-src",
            "mock-wine",
            GraphicsBackendKind::Dxmt,
            Some("v0.81"),
            PrefixArch::Win64,
        );
        let src_summary = init_recipe_prefix(&paths, &src_recipe).expect("init dxmt source");
        let src_sys32 = src_summary.prefix_dir.join("drive_c/windows/system32");
        for (name, bytes) in [
            ("winemetal.dll", b"dxmt-winemetal".as_slice()),
            ("nvngx.dll", b"dxmt-nvngx".as_slice()),
        ] {
            let meta = fs::symlink_metadata(src_sys32.join(name)).unwrap();
            assert!(meta.is_file());
            assert!(!meta.file_type().is_symlink());
            assert_eq!(fs::read(src_sys32.join(name)).unwrap(), bytes);
            assert!(fs::symlink_metadata(src_sys32.join(format!("{name}.bak"))).is_err());
        }

        let dst_recipe = seed_recipe(
            "builtin-dst",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let dst_summary = init_recipe_prefix_with_options(
            &paths,
            &dst_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "dxmt-src".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .expect("clone dxmt -> builtin");

        let dst_sys32 = dst_summary.prefix_dir.join("drive_c/windows/system32");
        assert!(fs::symlink_metadata(dst_sys32.join("winemetal.dll")).is_err());
        assert!(fs::symlink_metadata(dst_sys32.join("nvngx.dll")).is_err());

        // Source DXMT prefix remains untouched.
        assert_eq!(
            fs::read(src_sys32.join("winemetal.dll")).unwrap(),
            b"dxmt-winemetal"
        );
        assert_eq!(fs::read(src_sys32.join("nvngx.dll")).unwrap(), b"dxmt-nvngx");
    }

    #[cfg(unix)]
    #[test]
    fn init_from_snapshot_rejects_symlinked_prefix_and_snapshots_ancestors() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", false);

        let make_recipe = |id: &str| {
            seed_recipe(
                id,
                "mock-wine",
                GraphicsBackendKind::Builtin,
                None,
                PrefixArch::Win64,
            )
        };
        let clone_opts = |game: &str, snap: &str| InitOptions {
            skip_deps: true,
            recreate: false,
            from_prefix: Some(PrefixCloneSource {
                game_id: game.to_string(),
                snapshot_id: Some(snap.to_string()),
            }),
        };

        // Symlinked `prefixes/<game>` ancestor with a valid snapshot behind it.
        let outside_game = home.path().join("outside-game");
        let outside_snap = outside_game.join("snapshots/installed");
        fs::create_dir_all(outside_snap.join("pfx/drive_c/windows/system32")).unwrap();
        write_toml_file(
            &outside_snap.join(SNAPSHOT_MANIFEST),
            &SnapshotMetadata {
                id: "installed".to_string(),
                game_id: "ancestor-link".to_string(),
                created_at_unix: 0,
                note: None,
                prefix: seed_prefix_meta(
                    "ancestor-link",
                    "mock-wine",
                    "builtin",
                    PrefixArch::Win64,
                    true,
                ),
            },
        )
        .unwrap();
        std::os::unix::fs::symlink(
            &outside_game,
            paths.game_prefix_dir("ancestor-link"),
        )
        .unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("snap-ancestor-target"),
            clone_opts("ancestor-link", "installed"),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");
        assert!(
            !paths
                .game_prefix_dir("snap-ancestor-target")
                .join("pfx")
                .exists()
        );

        // Symlinked `prefixes/<game>/snapshots` ancestor with a valid snapshot behind it.
        let game_dir = paths.game_prefix_dir("snapdir-link");
        fs::create_dir_all(&game_dir).unwrap();
        let outside_snapshots = home.path().join("outside-snapshots");
        let outside_snap = outside_snapshots.join("installed");
        fs::create_dir_all(outside_snap.join("pfx/drive_c/windows/system32")).unwrap();
        write_toml_file(
            &outside_snap.join(SNAPSHOT_MANIFEST),
            &SnapshotMetadata {
                id: "installed".to_string(),
                game_id: "snapdir-link".to_string(),
                created_at_unix: 0,
                note: None,
                prefix: seed_prefix_meta(
                    "snapdir-link",
                    "mock-wine",
                    "builtin",
                    PrefixArch::Win64,
                    true,
                ),
            },
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_snapshots, game_dir.join("snapshots")).unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("snapdir-target"),
            clone_opts("snapdir-link", "installed"),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");
        assert!(!paths.game_prefix_dir("snapdir-target").join("pfx").exists());
    }

    #[test]
    fn init_from_prefix_validates_clone_source_fields_and_snapshot_prefix_game_id() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", false);

        let make_recipe = |id: &str| {
            seed_recipe(
                id,
                "mock-wine",
                GraphicsBackendKind::Builtin,
                None,
                PrefixArch::Win64,
            )
        };

        // Invalid game_id passed in directly (bypassing PrefixCloneSource::parse).
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("validate-game"),
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "../evil".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::InvalidGameId(_)), "{err}");

        // Invalid snapshot_id passed in directly.
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("validate-snap"),
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: Some("../bad".to_string()),
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::InvalidSnapshotId(_)), "{err}");

        // Snapshot whose embedded prefix metadata belongs to a different game.
        let snap_dir = paths.game_snapshot_dir("steam", "badmeta");
        fs::create_dir_all(snap_dir.join("pfx/drive_c/windows/system32")).unwrap();
        write_toml_file(
            &snap_dir.join(SNAPSHOT_MANIFEST),
            &SnapshotMetadata {
                id: "badmeta".to_string(),
                game_id: "steam".to_string(),
                created_at_unix: 0,
                note: None,
                prefix: seed_prefix_meta(
                    "other-game",
                    "mock-wine",
                    "builtin",
                    PrefixArch::Win64,
                    true,
                ),
            },
        )
        .unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("validate-snap-meta"),
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: Some("badmeta".to_string()),
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::CorruptManifest(_)), "{err}");
        assert!(!paths.game_prefix_dir("validate-snap-meta").join("pfx").exists());
    }

    #[cfg(unix)]
    #[test]
    fn init_from_prefix_rejects_symlinked_user_reg() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", false);

        let src_meta = seed_prefix_meta("steam", "mock-wine", "builtin", PrefixArch::Win64, true);
        let src_pfx = seed_prefix_with_meta(&paths, "steam", &src_meta);
        let external = home.path().join("external-user.reg");
        fs::write(&external, b"EXTERNAL-USER-REG").unwrap();
        std::os::unix::fs::symlink(&external, src_pfx.join("user.reg")).unwrap();

        let recipe = seed_recipe(
            "symlink-userreg-target",
            "mock-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        let err = init_recipe_prefix_with_options(
            &paths,
            &recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");
        assert!(
            !paths
                .game_prefix_dir("symlink-userreg-target")
                .join("pfx")
                .exists()
        );
        assert_eq!(fs::read(&external).unwrap(), b"EXTERNAL-USER-REG");
    }

    #[cfg(unix)]
    #[test]
    fn init_rejects_symlinked_target_prefix_and_pfx() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        seed_wine_and_base(&paths, "mock-wine", false);

        let make_recipe = |id: &str| {
            seed_recipe(
                id,
                "mock-wine",
                GraphicsBackendKind::Builtin,
                None,
                PrefixArch::Win64,
            )
        };
        let init_opts = || InitOptions {
            skip_deps: true,
            recreate: false,
            from_prefix: None,
        };

        // Symlinked target `prefixes/<target>` pointing at a valid existing prefix.
        let outside_target = home.path().join("outside-target");
        fs::create_dir_all(outside_target.join("pfx/drive_c/windows/system32")).unwrap();
        write_toml_file(
            &outside_target.join(PREFIX_MANIFEST),
            &seed_prefix_meta(
                "target-link",
                "mock-wine",
                "builtin",
                PrefixArch::Win64,
                true,
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_target, paths.game_prefix_dir("target-link"))
            .unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("target-link"),
            init_opts(),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");

        // Symlinked target `prefixes/<target>/pfx` pointing at a valid existing prefix.
        let target_dir = paths.game_prefix_dir("target-pfx-link");
        fs::create_dir_all(&target_dir).unwrap();
        write_toml_file(
            &target_dir.join(PREFIX_MANIFEST),
            &seed_prefix_meta(
                "target-pfx-link",
                "mock-wine",
                "builtin",
                PrefixArch::Win64,
                true,
            ),
        )
        .unwrap();
        let outside_pfx = home.path().join("outside-pfx");
        fs::create_dir_all(outside_pfx.join("drive_c/windows/system32")).unwrap();
        std::os::unix::fs::symlink(&outside_pfx, target_dir.join("pfx")).unwrap();
        let err = init_recipe_prefix_with_options(
            &paths,
            &make_recipe("target-pfx-link"),
            init_opts(),
        )
        .unwrap_err();
        assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");
    }

    #[cfg(all(unix, target_os = "macos"))]
    fn sh_single_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    #[cfg(all(unix, target_os = "macos"))]
    fn seed_mock_reg_wine_engine(
        paths: &PhotonPaths,
        id: &str,
        wine_log: &Path,
        srv_log: &Path,
        reg_exit_code: i32,
    ) {
        use std::os::unix::fs::PermissionsExt;

        let wine_dir = paths.engines_wine_dir().join(id);
        fs::create_dir_all(wine_dir.join("bin")).expect("mkdir bin");
        let fake_wine = wine_dir.join("bin/wine");
        let fake_srv = wine_dir.join("bin/wineserver");
        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\n\
                 printf 'WINEARCH=%s WINEPREFIX=%s %s\\n' \"${{WINEARCH-__UNSET__}}\" \"${{WINEPREFIX-__UNSET__}}\" \"$*\" >> {wine_log}\n\
                 if [ \"$1\" = \"reg\" ]; then\n\
                   if [ {reg_exit_code} -ne 0 ]; then\n\
                     exit {reg_exit_code}\n\
                   fi\n\
                   if [ \"$2\" = \"add\" ] && [ \"$3\" = 'HKCU\\Software\\Wine\\Fonts\\Replacements' ] && [ \"$4\" = \"/v\" ] && [ \"$6\" = \"/t\" ] && [ \"$7\" = \"REG_SZ\" ] && [ \"$8\" = \"/d\" ] && [ \"${{10}}\" = \"/f\" ]; then\n\
                     sec=$(printf '%s' \"$3\" | sed 's/^HKCU\\\\//; s/\\\\/\\\\\\\\/g')\n\
                     printf '\\n[%s]\\n\"%s\"=\"%s\"\\n' \"$sec\" \"$5\" \"$9\" >> \"$WINEPREFIX/user.reg\"\n\
                     exit 0\n\
                   fi\n\
                   exit 99\n\
                 fi\n\
                 exit 0\n",
                wine_log = sh_single_quote(wine_log),
            ),
        )
        .expect("write fake wine");
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\n\
                 printf 'WINEARCH=%s WINEPREFIX=%s %s\\n' \"${{WINEARCH-__UNSET__}}\" \"${{WINEPREFIX-__UNSET__}}\" \"$*\" >> {srv_log}\n\
                 exit 0\n",
                srv_log = sh_single_quote(srv_log),
            ),
        )
        .expect("write fake wineserver");
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).expect("stat mock").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).expect("chmod mock");
        }
        let wine_meta = WineEngine {
            id: id.to_string(),
            kind: EngineKind::Wine,
            version: "1.0".to_string(),
            root: ".".to_string(),
            wine_bin: "bin/wine".to_string(),
            wineserver_bin: "bin/wineserver".to_string(),
            supports_msync: false,
            supports_esync: false,
            supports_dxmt_metal_view: false,
            supports_wow64: true,
            sha256: None,
        };
        write_toml_file(&wine_dir.join(ENGINE_MANIFEST), &wine_meta).expect("write wine manifest");

        let base_dir = paths.base_prefixes_dir().join(id);
        fs::create_dir_all(&base_dir).expect("mkdir base");
        fs::write(base_dir.join("system.reg"), b"WINE REGISTRY Version 2\n")
            .expect("write base system.reg");
        fs::write(
            base_dir.join(BASE_READY_MARKER),
            format!("wine_id={id}\nheadless_safe=true\n"),
        )
        .expect("write ready marker");
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn init_recipe_prefix_heals_legacy_wow64_prefix_cjk_fonts_idempotently() {
        const TARGETS: &[&str] = &[
            "SimSun",
            "NSimSun",
            "SimHei",
            "Microsoft YaHei",
            "Microsoft YaHei UI",
        ];

        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None)
            .expect("resolve paths");
        paths.ensure_dirs().expect("ensure dirs");

        let wine_log = home.path().join("wine.log");
        let srv_log = home.path().join("srv.log");
        seed_mock_reg_wine_engine(&paths, "cjk-wow64-wine", &wine_log, &srv_log, 0);

        let meta = seed_prefix_meta(
            "legacy-wow64",
            "cjk-wow64-wine",
            "builtin",
            PrefixArch::Wow64,
            true,
        );
        let pfx = seed_prefix_with_meta(&paths, "legacy-wow64", &meta);
        fs::write(
            pfx.join("system.reg"),
            "WINE REGISTRY Version 2\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\
             \"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .expect("write system.reg");
        fs::write(pfx.join("user.reg"), "WINE REGISTRY Version 2\n").expect("write user.reg");

        let recipe = seed_recipe(
            "legacy-wow64",
            "cjk-wow64-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Wow64,
        );
        assert!(recipe.process_overrides.dll_overrides.is_empty());

        init_recipe_prefix(&paths, &recipe).expect("first init heals legacy wow64 prefix");

        let wine_calls = fs::read_to_string(&wine_log).expect("read wine log");
        let actual_lines: Vec<&str> = wine_calls.lines().collect();
        let expected_lines: Vec<String> = TARGETS
            .iter()
            .map(|t| {
                format!(
                    r"WINEARCH=__UNSET__ WINEPREFIX={} reg add HKCU\Software\Wine\Fonts\Replacements /v {t} /t REG_SZ /d STHeiti /f",
                    pfx.display()
                )
            })
            .collect();
        assert_eq!(
            actual_lines,
            expected_lines.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(
            fs::read_to_string(&srv_log)
                .expect("read srv log")
                .lines()
                .collect::<Vec<_>>(),
            vec![format!("WINEARCH=__UNSET__ WINEPREFIX={} -w", pfx.display())]
        );

        for target in TARGETS {
            assert_eq!(
                registry::read_reg_value(&pfx, r"Software\Wine\Fonts\Replacements", target)
                    .expect("read reg value")
                    .as_deref(),
                Some("\"STHeiti\""),
                "missing replacement for {target}"
            );
        }

        // Second run must be truly idempotent: zero wine/wineserver calls.
        fs::remove_file(&wine_log).expect("clear wine log");
        fs::remove_file(&srv_log).expect("clear srv log");
        init_recipe_prefix(&paths, &recipe).expect("second init must succeed");
        assert!(!wine_log.exists(), "expected zero wine calls on second run");
        assert!(
            !srv_log.exists(),
            "expected zero wineserver calls on second run"
        );
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn init_from_prefix_heals_cloned_cjk_fonts_without_mutating_source() {
        const TARGETS: &[&str] = &[
            "SimSun",
            "NSimSun",
            "SimHei",
            "Microsoft YaHei",
            "Microsoft YaHei UI",
        ];

        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None)
            .expect("resolve paths");
        paths.ensure_dirs().expect("ensure dirs");

        let wine_log = home.path().join("clone_wine.log");
        let srv_log = home.path().join("clone_srv.log");
        seed_mock_reg_wine_engine(&paths, "cjk-clone-wine", &wine_log, &srv_log, 0);

        let src_meta = seed_prefix_meta(
            "steam-legacy",
            "cjk-clone-wine",
            "builtin",
            PrefixArch::Wow64,
            true,
        );
        let src_pfx = seed_prefix_with_meta(&paths, "steam-legacy", &src_meta);
        fs::write(
            src_pfx.join("system.reg"),
            "WINE REGISTRY Version 2\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\
             \"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .expect("write source system.reg");
        let src_user_reg_before = "WINE REGISTRY Version 2\n\
                                   [Software\\\\Valve\\\\Steam]\n\
                                   \"AutoLoginUser\"=\"player\"\n";
        fs::write(src_pfx.join("user.reg"), src_user_reg_before)
            .expect("write source user.reg");
        let src_manifest_before =
            fs::read_to_string(paths.game_prefix_dir("steam-legacy").join(PREFIX_MANIFEST))
                .expect("read source manifest");

        let recipe = seed_recipe(
            "steam-cloned",
            "cjk-clone-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Wow64,
        );
        let summary = init_recipe_prefix_with_options(
            &paths,
            &recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam-legacy".to_string(),
                    snapshot_id: None,
                }),
            },
        )
        .expect("clone from legacy prefix");

        let expected_clone_calls: Vec<String> = TARGETS
            .iter()
            .map(|t| {
                format!(
                    r"WINEARCH=__UNSET__ WINEPREFIX={} reg add HKCU\Software\Wine\Fonts\Replacements /v {t} /t REG_SZ /d STHeiti /f",
                    summary.prefix_dir.display()
                )
            })
            .collect();
        let clone_wine_calls = fs::read_to_string(&wine_log).expect("read clone wine log");
        assert_eq!(
            clone_wine_calls.lines().collect::<Vec<_>>(),
            expected_clone_calls
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert!(!clone_wine_calls.contains(&src_pfx.display().to_string()));
        assert_eq!(
            fs::read_to_string(&srv_log)
                .expect("read clone srv log")
                .lines()
                .collect::<Vec<_>>(),
            vec![format!(
                "WINEARCH=__UNSET__ WINEPREFIX={} -w",
                summary.prefix_dir.display()
            )]
        );

        for target in TARGETS {
            assert_eq!(
                registry::read_reg_value(
                    &summary.prefix_dir,
                    r"Software\Wine\Fonts\Replacements",
                    target,
                )
                .expect("read target reg value")
                .as_deref(),
                Some("\"STHeiti\""),
                "cloned target missing replacement for {target}"
            );
            assert_eq!(
                registry::read_reg_value(&src_pfx, r"Software\Wine\Fonts\Replacements", target)
                    .expect("read source reg value"),
                None,
                "source prefix must not be mutated for {target}"
            );
        }
        assert_eq!(
            fs::read_to_string(src_pfx.join("user.reg")).expect("read source user.reg"),
            src_user_reg_before
        );
        assert_eq!(
            fs::read_to_string(paths.game_prefix_dir("steam-legacy").join(PREFIX_MANIFEST))
                .expect("read source manifest after"),
            src_manifest_before
        );

        // Sub-case: `--from-prefix <game>:<snapshot>` healing without mutating snapshot.
        let snap = crate::prefix::snapshot::create_snapshot(
            &paths,
            "steam-legacy",
            Some("legacy-snap"),
            Some("missing CJK fonts"),
        )
        .expect("create legacy snapshot");
        let snap_pfx = paths.game_snapshot_dir("steam-legacy", &snap.id).join("pfx");
        fs::remove_file(&wine_log).expect("clear wine log");
        fs::remove_file(&srv_log).expect("clear srv log");

        let snap_recipe = seed_recipe(
            "steam-snap-cloned",
            "cjk-clone-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Wow64,
        );
        let snap_summary = init_recipe_prefix_with_options(
            &paths,
            &snap_recipe,
            InitOptions {
                skip_deps: true,
                recreate: false,
                from_prefix: Some(PrefixCloneSource {
                    game_id: "steam-legacy".to_string(),
                    snapshot_id: Some(snap.id.clone()),
                }),
            },
        )
        .expect("clone from legacy snapshot");

        let expected_snap_calls: Vec<String> = TARGETS
            .iter()
            .map(|t| {
                format!(
                    r"WINEARCH=__UNSET__ WINEPREFIX={} reg add HKCU\Software\Wine\Fonts\Replacements /v {t} /t REG_SZ /d STHeiti /f",
                    snap_summary.prefix_dir.display()
                )
            })
            .collect();
        let snap_wine_calls = fs::read_to_string(&wine_log).expect("read snap wine log");
        assert_eq!(
            snap_wine_calls.lines().collect::<Vec<_>>(),
            expected_snap_calls
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert!(!snap_wine_calls.contains(&snap_pfx.display().to_string()));
        assert_eq!(
            fs::read_to_string(&srv_log)
                .expect("read snap srv log")
                .lines()
                .collect::<Vec<_>>(),
            vec![format!(
                "WINEARCH=__UNSET__ WINEPREFIX={} -w",
                snap_summary.prefix_dir.display()
            )]
        );
        for target in TARGETS {
            assert_eq!(
                registry::read_reg_value(
                    &snap_summary.prefix_dir,
                    r"Software\Wine\Fonts\Replacements",
                    target,
                )
                .expect("read snap target reg value")
                .as_deref(),
                Some("\"STHeiti\"")
            );
            assert_eq!(
                registry::read_reg_value(&snap_pfx, r"Software\Wine\Fonts\Replacements", target)
                    .expect("read snapshot source reg value"),
                None
            );
        }
        assert_eq!(
            fs::read_to_string(snap_pfx.join("user.reg")).expect("read snapshot user.reg"),
            src_user_reg_before
        );
    }

    #[cfg(all(unix, target_os = "macos"))]
    #[test]
    fn init_recipe_prefix_cjk_fonts_fails_closed_on_symlinks_and_is_non_fatal_on_reg_failure() {
        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None)
            .expect("resolve paths");
        paths.ensure_dirs().expect("ensure dirs");

        let wine_log = home.path().join("sec_wine.log");
        let srv_log = home.path().join("sec_srv.log");
        seed_mock_reg_wine_engine(&paths, "cjk-sec-wine", &wine_log, &srv_log, 0);

        let external = TempDir::new().expect("external");
        let ext_user = external.path().join("user.reg");
        let ext_sys = external.path().join("system.reg");
        fs::write(&ext_user, "EXTERNAL-USER-REG\n").expect("write ext user.reg");
        fs::write(
            &ext_sys,
            "WINE REGISTRY Version 2\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\
             \"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .expect("write ext system.reg");

        // 1. Symlinked user.reg -> Err(UnsafePath), 0 reg calls, external untouched.
        let sym_user_meta = seed_prefix_meta(
            "sym-user",
            "cjk-sec-wine",
            "builtin",
            PrefixArch::Win64,
            true,
        );
        let sym_user_pfx = seed_prefix_with_meta(&paths, "sym-user", &sym_user_meta);
        fs::write(
            sym_user_pfx.join("system.reg"),
            "WINE REGISTRY Version 2\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\
             \"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .expect("write system.reg");
        std::os::unix::fs::symlink(&ext_user, sym_user_pfx.join("user.reg"))
            .expect("symlink user.reg");
        let sym_user_recipe = seed_recipe(
            "sym-user",
            "cjk-sec-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        assert!(sym_user_recipe.process_overrides.dll_overrides.is_empty());
        let err = init_recipe_prefix(&paths, &sym_user_recipe)
            .expect_err("symlinked user.reg must fail closed");
        assert!(matches!(err, PhotonError::UnsafePath(_)), "err: {err}");
        assert!(!wine_log.exists());
        assert!(!srv_log.exists());
        assert_eq!(
            fs::read_to_string(&ext_user).expect("read ext user.reg"),
            "EXTERNAL-USER-REG\n"
        );

        // 2. Symlinked system.reg -> Err(UnsafePath), 0 reg/srv calls.
        let sym_sys_meta = seed_prefix_meta(
            "sym-sys",
            "cjk-sec-wine",
            "builtin",
            PrefixArch::Win64,
            true,
        );
        let sym_sys_pfx = seed_prefix_with_meta(&paths, "sym-sys", &sym_sys_meta);
        fs::write(sym_sys_pfx.join("user.reg"), "WINE REGISTRY Version 2\n")
            .expect("write user.reg");
        std::os::unix::fs::symlink(&ext_sys, sym_sys_pfx.join("system.reg"))
            .expect("symlink system.reg");
        let sym_sys_recipe = seed_recipe(
            "sym-sys",
            "cjk-sec-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        assert!(sym_sys_recipe.process_overrides.dll_overrides.is_empty());
        let err = init_recipe_prefix(&paths, &sym_sys_recipe)
            .expect_err("symlinked system.reg must fail closed");
        assert!(matches!(err, PhotonError::UnsafePath(_)), "err: {err}");
        assert!(!wine_log.exists());
        assert!(!srv_log.exists());

        // 3. Dangling symlinks for user.reg and system.reg -> Err(UnsafePath), 0 reg/srv calls.
        let missing_reg = external.path().join("does-not-exist.reg");
        for (game_id, link_name) in [
            ("dangling-user", "user.reg"),
            ("dangling-sys", "system.reg"),
        ] {
            let meta = seed_prefix_meta(
                game_id,
                "cjk-sec-wine",
                "builtin",
                PrefixArch::Win64,
                true,
            );
            let pfx = seed_prefix_with_meta(&paths, game_id, &meta);
            std::os::unix::fs::symlink(&missing_reg, pfx.join(link_name))
                .expect("create dangling symlink");
            let recipe = seed_recipe(
                game_id,
                "cjk-sec-wine",
                GraphicsBackendKind::Builtin,
                None,
                PrefixArch::Win64,
            );
            assert!(recipe.process_overrides.dll_overrides.is_empty());
            let err = init_recipe_prefix(&paths, &recipe)
                .expect_err("dangling reg symlink must fail closed");
            assert!(matches!(err, PhotonError::UnsafePath(_)), "{game_id}: {err}");
            assert!(!wine_log.exists(), "{game_id}: must not invoke wine");
            assert!(!srv_log.exists(), "{game_id}: must not invoke wineserver");
        }

        // 4. Transient `wine reg` failure (exit 1) remains non-fatal while still invoking `reg add`.
        let fail_log = home.path().join("fail_wine.log");
        let fail_srv_log = home.path().join("fail_srv.log");
        seed_mock_reg_wine_engine(&paths, "cjk-fail-wine", &fail_log, &fail_srv_log, 1);
        let fail_meta = seed_prefix_meta(
            "reg-fail",
            "cjk-fail-wine",
            "builtin",
            PrefixArch::Win64,
            true,
        );
        let fail_pfx = seed_prefix_with_meta(&paths, "reg-fail", &fail_meta);
        fs::write(
            fail_pfx.join("system.reg"),
            "WINE REGISTRY Version 2\n\
             [Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts]\n\
             \"STHeiti (TrueType)\"=\"STXIHEI.ttf\"\n",
        )
        .expect("write system.reg");
        fs::write(fail_pfx.join("user.reg"), "WINE REGISTRY Version 2\n").expect("write user.reg");
        let fail_recipe = seed_recipe(
            "reg-fail",
            "cjk-fail-wine",
            GraphicsBackendKind::Builtin,
            None,
            PrefixArch::Win64,
        );
        init_recipe_prefix(&paths, &fail_recipe)
            .expect("transient wine reg failure must remain non-fatal");
        let calls = fs::read_to_string(&fail_log).expect("read fail wine log");
        let expected_fail_call = format!(
            r"WINEARCH=win64 WINEPREFIX={} reg add HKCU\Software\Wine\Fonts\Replacements /v SimSun /t REG_SZ /d STHeiti /f",
            fail_pfx.display()
        );
        assert!(
            calls.contains(&expected_fail_call),
            "expected reg add call even on non-fatal failure, log:\n{calls}"
        );
    }

    #[cfg(unix)]
    struct KillPidFileGuard(PathBuf);

    #[cfg(unix)]
    impl Drop for KillPidFileGuard {
        fn drop(&mut self) {
            if let Ok(raw) = fs::read_to_string(&self.0) {
                let pid = raw.trim();
                if !pid.is_empty() {
                    let _ = Command::new("/bin/kill")
                        .args(["-9", pid])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).expect("write script");
        let mut perms = fs::metadata(path).expect("stat script").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod script");
    }

    #[cfg(unix)]
    fn wait_for_file(path: &Path, limit: Duration) -> String {
        let start = Instant::now();
        while start.elapsed() < limit {
            if let Ok(content) = fs::read_to_string(path)
                && !content.trim().is_empty()
            {
                return content;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for non-empty file {}", path.display());
    }

    #[cfg(unix)]
    #[test]
    fn wait_wineserver_exited_and_nonzero_exit() {
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().expect("tempdir");
        let srv_ok = tmp.path().join("srv_ok.sh");
        let srv_fail = tmp.path().join("srv_fail.sh");
        let calls_log = tmp.path().join("calls.log");
        write_executable(
            &srv_ok,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nexit 0\n",
                calls_log.display()
            ),
        );
        write_executable(
            &srv_fail,
            "#!/bin/sh\nexit 2\n",
        );

        let notices = AtomicUsize::new(0);
        let cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
        };
        let outcome = wait_wineserver(
            &srv_ok,
            &[],
            &[],
            Some(Duration::from_secs(15)),
            None,
            Some((Duration::from_secs(15), &cb)),
        )
        .expect("exit 0 should succeed");
        assert_eq!(outcome, WineserverWaitOutcome::Exited);
        assert_eq!(notices.load(Ordering::SeqCst), 0);
        let calls = fs::read_to_string(&calls_log).expect("read calls");
        assert_eq!(calls.lines().collect::<Vec<_>>(), vec!["-w"]);

        let err = wait_wineserver(&srv_fail, &[], &[], Some(Duration::from_secs(5)), None, None)
            .expect_err("non-zero exit should return CommandFailed");
        assert!(
            matches!(err, PhotonError::CommandFailed { .. }),
            "unexpected error: {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_wineserver_short_circuits_without_spawning() {
        let tmp = TempDir::new().expect("tempdir");
        let srv = tmp.path().join("srv_never.sh");
        let calls_log = tmp.path().join("calls.log");
        write_executable(
            &srv,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nexit 0\n",
                calls_log.display()
            ),
        );

        let pre_interrupt = AtomicBool::new(true);
        let outcome = wait_wineserver(
            &srv,
            &[],
            &[],
            Some(Duration::from_secs(5)),
            Some(&pre_interrupt),
            None,
        )
        .expect("pre-set interrupt");
        assert_eq!(outcome, WineserverWaitOutcome::Interrupted);
        assert!(!calls_log.exists(), "must not spawn wineserver when already interrupted");

        let outcome = wait_wineserver(&srv, &[], &[], Some(Duration::ZERO), None, None)
            .expect("zero timeout");
        assert_eq!(outcome, WineserverWaitOutcome::TimedOut);
        assert!(!calls_log.exists(), "must not spawn wineserver when timeout is zero");

        // When both interrupt and zero timeout are set, interrupt takes precedence (still no spawn).
        let outcome = wait_wineserver(
            &srv,
            &[],
            &[],
            Some(Duration::ZERO),
            Some(&pre_interrupt),
            None,
        )
        .expect("interrupt takes precedence over zero timeout");
        assert_eq!(outcome, WineserverWaitOutcome::Interrupted);
        assert!(!calls_log.exists(), "must not spawn wineserver when both are pre-set");
    }

    #[cfg(unix)]
    #[test]
    fn wait_wineserver_mid_wait_interrupt_kills_waiter_without_k_or_notice() {
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().expect("tempdir");
        let srv = tmp.path().join("srv_block.sh");
        let calls_log = tmp.path().join("calls.log");
        let ready_pid = tmp.path().join("waiter.pid");
        let _guard = KillPidFileGuard(ready_pid.clone());
        write_executable(
            &srv,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then\n  echo $$ > '{}'\n  exec sleep 30\nfi\nexit 0\n",
                calls_log.display(),
                ready_pid.display()
            ),
        );

        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let trigger_flag = std::sync::Arc::clone(&flag);
        let trigger_pid = ready_pid.clone();
        let trigger = thread::spawn(move || {
            let pid = wait_for_file(&trigger_pid, Duration::from_secs(5));
            trigger_flag.store(true, Ordering::SeqCst);
            pid.trim().to_string()
        });

        let notices = AtomicUsize::new(0);
        let cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
        };
        let start = Instant::now();
        let outcome = wait_wineserver(
            &srv,
            &[],
            &[],
            None,
            Some(flag.as_ref()),
            Some((Duration::from_secs(10), &cb)),
        )
        .expect("mid-wait interrupt");
        let elapsed = start.elapsed();
        let waiter_pid = trigger.join().expect("join trigger");

        assert_eq!(outcome, WineserverWaitOutcome::Interrupted);
        assert_eq!(notices.load(Ordering::SeqCst), 0);
        assert!(elapsed < Duration::from_secs(5), "interrupt took too long: {elapsed:?}");

        let alive = Command::new("/bin/kill")
            .args(["-0", &waiter_pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "waiter pid {waiter_pid} should have been killed");

        let calls = fs::read_to_string(&calls_log).expect("read calls");
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "must never invoke -k: {calls}");
    }

    #[cfg(unix)]
    #[test]
    fn wait_wineserver_mid_wait_timeout_notice_and_never_calls_k() {
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().expect("tempdir");
        let srv = tmp.path().join("srv_hang.sh");
        let calls_log = tmp.path().join("calls.log");
        let ready_pid = tmp.path().join("waiter.pid");
        let late_pid = tmp.path().join("late_waiter.pid");
        let _guard1 = KillPidFileGuard(ready_pid.clone());
        let _guard2 = KillPidFileGuard(late_pid.clone());
        write_executable(
            &srv,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then\n  echo $$ > \"$WAIT_PID_FILE\"\n  exec sleep 30\nfi\nexit 0\n",
                calls_log.display()
            ),
        );

        let is_dead = |pid: &str| {
            !Command::new("/bin/kill")
                .args(["-0", pid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };

        let notices = AtomicUsize::new(0);
        let cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
        };
        let env1 = vec![("WAIT_PID_FILE".to_string(), ready_pid.display().to_string())];
        let start = Instant::now();
        let outcome = wait_wineserver(
            &srv,
            &env1,
            &[],
            Some(Duration::from_secs(3)),
            None,
            Some((Duration::from_millis(400), &cb)),
        )
        .expect("mid-wait timeout");
        let elapsed = start.elapsed();

        assert_eq!(outcome, WineserverWaitOutcome::TimedOut);
        assert_eq!(notices.load(Ordering::SeqCst), 1);
        assert!(elapsed < Duration::from_secs(10), "timeout took too long: {elapsed:?}");

        let waiter_pid = wait_for_file(&ready_pid, Duration::from_secs(1))
            .trim()
            .to_string();
        assert!(is_dead(&waiter_pid), "waiter pid {waiter_pid} should have been killed");

        // When notice delay exceeds timeout, callback must not fire and waiter must be killed.
        let late_notices = AtomicUsize::new(0);
        let late_cb = || {
            late_notices.fetch_add(1, Ordering::SeqCst);
        };
        let env2 = vec![("WAIT_PID_FILE".to_string(), late_pid.display().to_string())];
        let late_outcome = wait_wineserver(
            &srv,
            &env2,
            &[],
            Some(Duration::from_secs(2)),
            None,
            Some((Duration::from_secs(15), &late_cb)),
        )
        .expect("timeout before notice");
        assert_eq!(late_outcome, WineserverWaitOutcome::TimedOut);
        assert_eq!(late_notices.load(Ordering::SeqCst), 0);
        let late_waiter_pid = wait_for_file(&late_pid, Duration::from_secs(1))
            .trim()
            .to_string();
        assert!(
            is_dead(&late_waiter_pid),
            "late waiter pid {late_waiter_pid} should have been killed"
        );

        let calls = fs::read_to_string(&calls_log).expect("read calls");
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "must never invoke -k: {calls}");
    }

    #[cfg(unix)]
    #[test]
    fn wait_wineserver_reaps_waiter_on_notice_panic() {
        let tmp = TempDir::new().expect("tempdir");
        let srv = tmp.path().join("srv_panic.sh");
        let calls_log = tmp.path().join("calls.log");
        let pid_file = tmp.path().join("panic_waiter.pid");
        let _guard = KillPidFileGuard(pid_file.clone());
        write_executable(
            &srv,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then\n  echo $$ > '{}'\n  exec sleep 30\nfi\nexit 0\n",
                calls_log.display(),
                pid_file.display()
            ),
        );

        let pid_for_cb = pid_file.clone();
        let panic_cb = || {
            let _ = wait_for_file(&pid_for_cb, Duration::from_secs(5));
            panic!("boom from notice callback");
        };

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_wineserver(
                &srv,
                &[],
                &[],
                None,
                None,
                Some((Duration::from_millis(50), &panic_cb)),
            )
        }));
        assert!(result.is_err(), "expected notice callback panic to propagate");

        let waiter_pid = wait_for_file(&pid_file, Duration::from_secs(1))
            .trim()
            .to_string();
        let alive = Command::new("/bin/kill")
            .args(["-0", &waiter_pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "waiter pid {waiter_pid} should have been reaped by WaiterGuard");

        let calls = fs::read_to_string(&calls_log).expect("read calls");
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "must never invoke -k: {calls}");
    }
}
