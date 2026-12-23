pub mod appdefaults;
pub mod deps;
pub mod registry;
pub mod snapshot;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
use crate::recipe::{PrefixArch, Recipe, validate_game_id};

pub const PREFIX_MANIFEST: &str = "prefix.toml";
const BASE_READY_MARKER: &str = ".photon-base-ready";
pub const HEADLESS_DLL_OVERRIDES: &str = "mscoree,mshtml,winemenubuilder.exe=d";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PrefixMetadata {
    pub game_id: String,
    pub wine_id: String,
    pub backend: String,
    pub backend_version: Option<String>,
    pub arch: PrefixArch,
    pub headless_safe: bool,
    #[serde(default)]
    pub managed_app_defaults: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub managed_global_dll_overrides: Vec<String>,
    #[serde(default)]
    pub installed_deps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitSummary {
    pub game_id: String,
    pub wine_id: String,
    pub backend: String,
    pub overlay_dir: PathBuf,
    pub base_prefix_dir: PathBuf,
    pub prefix_dir: PathBuf,
}

pub fn isolated_wine_env(
    paths: &PhotonPaths,
    prefix_dir: &Path,
    dll_overrides: &str,
) -> Vec<(String, String)> {
    isolated_wine_env_for_arch(paths, prefix_dir, dll_overrides, PrefixArch::Win64)
}

pub fn isolated_wine_env_for_arch(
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

pub fn isolated_wine_env_remove() -> Vec<String> {
    isolated_wine_env_remove_for_arch(PrefixArch::Win64)
}

pub fn isolated_wine_env_remove_for_arch(arch: PrefixArch) -> Vec<String> {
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

pub(crate) fn read_tail_lossy(path: &Path, max_bytes: usize) -> String {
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
pub fn run_wine_with_timeout(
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

pub fn kill_wineserver(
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

/// Wait for `wineserver -w` with a bounded timeout. On timeout, kills ONLY the
/// waiter process and NEVER invokes `wineserver -k` (safe for `PrefixMode::Shared`).
pub fn wait_wineserver_with_timeout(
    wineserver_bin: &Path,
    envs: &[(String, String)],
    env_remove: &[String],
    timeout: Duration,
) -> Result<()> {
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

    let mut child = cmd.spawn().map_err(|source| PhotonError::Io {
        path: wineserver_bin.to_path_buf(),
        source,
    })?;

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(PhotonError::CommandFailed {
                    cmd: format!("{} -w", wineserver_bin.display()),
                    details: format!("{status}"),
                });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PhotonError::CommandFailed {
                        cmd: format!("{} -w", wineserver_bin.display()),
                        details: format!("timed out after {}s", timeout.as_secs()),
                    });
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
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

pub fn ensure_base_prefix(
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

    let envs = isolated_wine_env(paths, &staging_dir, HEADLESS_DLL_OVERRIDES);
    let env_remove = isolated_wine_env_remove();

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
            ensure_crash_dialog_disabled(overlay, &staging_dir, paths)?;
        }

        #[cfg(target_os = "macos")]
        if let Err(err) = registry::ensure_macos_cjk_font_replacements(overlay, &staging_dir, paths)
        {
            warn!(error = %err, "failed to configure macOS CJK font replacements in base prefix");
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

#[derive(Debug, Clone, Copy, Default)]
pub struct InitOptions {
    pub skip_deps: bool,
    pub recreate: bool,
}

pub fn init_recipe_prefix(paths: &PhotonPaths, recipe: &Recipe) -> Result<InitSummary> {
    init_recipe_prefix_with_options(
        paths,
        recipe,
        InitOptions {
            skip_deps: true,
            recreate: false,
        },
    )
}

pub fn init_recipe_prefix_with_deps(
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
        },
    )
}

pub fn init_recipe_prefix_with_options(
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
    let base_prefix = ensure_base_prefix(paths, &overlay, &wine.id, recipe.prefix.headless_safe)?;

    let game_dir = paths.game_prefix_dir(&recipe.game.id);
    let pfx_dir = game_dir.join("pfx");
    let manifest_path = game_dir.join(PREFIX_MANIFEST);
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
        cow_clone_dir(&base_prefix, &staging_pfx)?;

        let new_meta = PrefixMetadata {
            game_id: recipe.game.id.clone(),
            wine_id: wine.id.clone(),
            backend: backend.id().to_string(),
            backend_version: recipe.graphics.version.clone(),
            arch: recipe.prefix.arch,
            headless_safe: recipe.prefix.headless_safe,
            managed_app_defaults: BTreeMap::new(),
            managed_global_dll_overrides: Vec::new(),
            installed_deps: Vec::new(),
        };

        let init_res = (|| -> Result<()> {
            make_writable_no_follow(&staging_pfx)?;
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

    if !recipe.process_overrides.dll_overrides.is_empty()
        || !meta.managed_app_defaults.is_empty()
        || !meta.managed_global_dll_overrides.is_empty()
    {
        let sync_res = appdefaults::sync_app_defaults(
            &overlay,
            &pfx_dir,
            paths,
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
        base_prefix_dir: base_prefix,
        prefix_dir: pfx_dir,
    })
}

pub fn remove_prefix(paths: &PhotonPaths, game_id: &str) -> Result<()> {
    validate_game_id(game_id)?;
    let game_dir = paths.game_prefix_dir(game_id);
    if fs::symlink_metadata(&game_dir).is_err() {
        return Err(PhotonError::PrefixNotFound(game_id.to_string()));
    }
    remove_dir_force(&game_dir)
}

pub fn reset_prefix(paths: &PhotonPaths, game_id: &str) -> Result<PathBuf> {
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
    }
}
