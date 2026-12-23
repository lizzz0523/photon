pub mod registry;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::backend::resolve_backend;
use crate::engine::overlay::{OverlayRuntime, ensure_runtime_overlay};
use crate::engine::{
    cow_clone_dir, load_wine_engine, make_writable_no_follow, read_toml_file, write_toml_file,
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
    vec![
        (
            "WINEPREFIX".to_string(),
            prefix_dir.display().to_string(),
        ),
        (
            "WINEDLLOVERRIDES".to_string(),
            dll_overrides.to_string(),
        ),
        ("WINEDEBUG".to_string(), "-all".to_string()),
        (
            "TMPDIR".to_string(),
            paths.tmp_dir().display().to_string(),
        ),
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
    ]
}

/// Pure-std bounded-timeout Wine runner. Polls `try_wait()` until completion or timeout;
/// on timeout kills the child and invokes `wineserver -k`.
pub fn run_wine_with_timeout(
    bin: &Path,
    args: &[&str],
    wineserver_bin: &Path,
    envs: &[(String, String)],
    timeout: Duration,
) -> Result<()> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|source| PhotonError::Io {
        path: bin.to_path_buf(),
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
                    cmd: format!("{} {}", bin.display(), args.join(" ")),
                    details: format!("exit status {status}"),
                });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    kill_wineserver(wineserver_bin, envs);
                    return Err(PhotonError::CommandFailed {
                        cmd: format!("{} {}", bin.display(), args.join(" ")),
                        details: format!("timed out after {}s", timeout.as_secs()),
                    });
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PhotonError::Io {
                    path: bin.to_path_buf(),
                    source,
                });
            }
        }
    }
}

pub fn kill_wineserver(wineserver_bin: &Path, envs: &[(String, String)]) {
    let mut cmd = Command::new(wineserver_bin);
    cmd.arg("-k")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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

pub fn ensure_base_prefix(
    paths: &PhotonPaths,
    overlay: &OverlayRuntime,
    wine_id: &str,
    headless_safe: bool,
) -> Result<PathBuf> {
    paths.ensure_dirs()?;

    let target_dir = paths.base_prefixes_dir().join(wine_id);
    if target_dir.join(BASE_READY_MARKER).is_file() && target_dir.join("system.reg").is_file() {
        return Ok(target_dir);
    }

    let staging_dir = paths
        .base_prefixes_dir()
        .join(format!(".{wine_id}.staging-{}", std::process::id()));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir).map_err(|source| PhotonError::Io {
        path: staging_dir.clone(),
        source,
    })?;

    let envs = isolated_wine_env(paths, &staging_dir, HEADLESS_DLL_OVERRIDES);

    let result = (|| -> Result<()> {
        run_wine_with_timeout(
            &overlay.wine_bin,
            &["wineboot", "-u"],
            &overlay.wineserver_bin,
            &envs,
            Duration::from_secs(60),
        )?;

        let _ = run_wine_with_timeout(
            &overlay.wineserver_bin,
            &["-w"],
            &overlay.wineserver_bin,
            &envs,
            Duration::from_secs(30),
        );

        if headless_safe {
            ensure_crash_dialog_disabled(overlay, &staging_dir, paths)?;
        }

        kill_wineserver(&overlay.wineserver_bin, &envs);

        fs::write(staging_dir.join(BASE_READY_MARKER), format!("{wine_id}\n")).map_err(
            |source| PhotonError::Io {
                path: staging_dir.join(BASE_READY_MARKER),
                source,
            },
        )?;
        Ok(())
    })();

    if let Err(err) = result {
        kill_wineserver(&overlay.wineserver_bin, &envs);
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    if target_dir.exists() {
        let _ = fs::remove_dir_all(&target_dir);
    }
    fs::rename(&staging_dir, &target_dir).map_err(|source| {
        let _ = fs::remove_dir_all(&staging_dir);
        PhotonError::Io {
            path: target_dir.clone(),
            source,
        }
    })?;

    Ok(target_dir)
}

pub fn init_recipe_prefix(paths: &PhotonPaths, recipe: &Recipe) -> Result<InitSummary> {
    recipe.validate()?;
    paths.ensure_dirs()?;

    let wine = load_wine_engine(paths, &recipe.engine.wine)?;
    let backend = resolve_backend(paths, recipe)?;
    backend.check_wine_compatibility(&wine)?;

    let overlay = ensure_runtime_overlay(paths, &wine, backend.as_ref())?;
    let base_prefix = ensure_base_prefix(paths, &overlay, &wine.id, recipe.prefix.headless_safe)?;

    let game_dir = paths.game_prefix_dir(&recipe.game.id);
    let pfx_dir = game_dir.join("pfx");
    fs::create_dir_all(&game_dir).map_err(|source| PhotonError::Io {
        path: game_dir.clone(),
        source,
    })?;

    if !pfx_dir.is_dir() {
        cow_clone_dir(&base_prefix, &pfx_dir)?;
        make_writable_no_follow(&pfx_dir)?;
    }
    backend.install_to_prefix(&pfx_dir, recipe.prefix.arch)?;

    let meta = PrefixMetadata {
        game_id: recipe.game.id.clone(),
        wine_id: wine.id.clone(),
        backend: backend.id().to_string(),
        backend_version: recipe.graphics.version.clone(),
        arch: recipe.prefix.arch,
        headless_safe: recipe.prefix.headless_safe,
    };
    write_toml_file(&game_dir.join(PREFIX_MANIFEST), &meta)?;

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
    if !game_dir.exists() {
        return Err(PhotonError::PrefixNotFound(game_id.to_string()));
    }
    fs::remove_dir_all(&game_dir).map_err(|source| PhotonError::Io {
        path: game_dir,
        source,
    })
}

pub fn reset_prefix(paths: &PhotonPaths, game_id: &str) -> Result<PathBuf> {
    validate_game_id(game_id)?;
    let game_dir = paths.game_prefix_dir(game_id);
    let manifest_path = game_dir.join(PREFIX_MANIFEST);
    if !manifest_path.is_file() {
        return Err(PhotonError::PrefixNotFound(game_id.to_string()));
    }

    let meta: PrefixMetadata = read_toml_file(&manifest_path)?;
    let base_prefix = paths.base_prefixes_dir().join(&meta.wine_id);
    if !base_prefix.is_dir() {
        return Err(PhotonError::EngineNotFound {
            kind: "base_prefix".to_string(),
            id: meta.wine_id,
        });
    }

    let pfx_dir = game_dir.join("pfx");
    if pfx_dir.exists() {
        fs::remove_dir_all(&pfx_dir).map_err(|source| PhotonError::Io {
            path: pfx_dir.clone(),
            source,
        })?;
    }

    cow_clone_dir(&base_prefix, &pfx_dir)?;
    make_writable_no_follow(&pfx_dir)?;

    let backend_kind = meta.backend.as_str();
    if backend_kind == "dxmt"
        && let Some(ver) = meta.backend_version.as_deref()
    {
        let dxmt_engine = crate::engine::load_dxmt_engine(paths, ver)?;
        let backend = crate::backend::dxmt::DxmtBackend::new(
            dxmt_engine.id.clone(),
            dxmt_engine.root_path(paths),
        );
        crate::backend::GraphicsBackend::install_to_prefix(&backend, &pfx_dir, meta.arch)?;
    }

    Ok(pfx_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn prefix_reset_and_remove_preserve_symlink_and_reclone() {
        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None)
            .expect("resolve paths");
        paths.ensure_dirs().expect("ensure dirs");

        let base = paths.base_prefixes_dir().join("mock-wine");
        fs::create_dir_all(base.join("dosdevices")).expect("mkdir");
        fs::write(base.join("system.reg"), b"clean-base").expect("write system.reg");
        #[cfg(unix)]
        std::os::unix::fs::symlink(Path::new("/"), base.join("dosdevices/z:")).expect("symlink");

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
        };
        write_toml_file(&game_dir.join(PREFIX_MANIFEST), &meta).expect("write manifest");

        let reset_pfx = reset_prefix(&paths, "demo").expect("reset prefix");
        assert_eq!(
            fs::read(reset_pfx.join("system.reg")).unwrap(),
            b"clean-base"
        );
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(reset_pfx.join("dosdevices/z:"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        remove_prefix(&paths, "demo").expect("remove prefix");
        assert!(!game_dir.exists());

        let err = remove_prefix(&paths, "demo").expect_err("missing prefix");
        assert!(matches!(err, PhotonError::PrefixNotFound(_)));
    }

    #[test]
    fn init_recipe_prefix_is_idempotent_and_preserves_existing_pfx() {
        use crate::engine::{EngineKind, WineEngine};
        use crate::recipe::{
            EngineConfig, GameConfig, GraphicsBackendKind, GraphicsConfig, PrefixConfig,
            PrefixMode, SCHEMA_VERSION, SyncMode,
        };

        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None)
            .expect("resolve paths");
        paths.ensure_dirs().expect("ensure dirs");

        // Create a mock registered wine engine
        let wine_dir = paths.engines_wine_dir().join("mock-wine");
        fs::create_dir_all(wine_dir.join("bin")).expect("mkdir bin");
        fs::write(wine_dir.join("bin/wine"), b"").expect("wine");
        fs::write(wine_dir.join("bin/wineserver"), b"").expect("wineserver");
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
        };
        write_toml_file(&wine_dir.join(crate::engine::ENGINE_MANIFEST), &wine_meta)
            .expect("write wine manifest");

        // Pre-seed ready base_prefix so init never invokes real Wine
        let base_dir = paths.base_prefixes_dir().join("mock-wine");
        fs::create_dir_all(&base_dir).expect("mkdir base");
        fs::write(base_dir.join("system.reg"), b"base-reg").expect("system.reg");
        fs::write(base_dir.join(BASE_READY_MARKER), b"mock-wine\n").expect("ready");

        let recipe = Recipe {
            schema_version: SCHEMA_VERSION,
            game: GameConfig {
                id: "save-test".to_string(),
                name: None,
                exe: "game.exe".to_string(),
                args: Vec::new(),
                workdir: None,
            },
            engine: EngineConfig {
                wine: "mock-wine".to_string(),
                sync: SyncMode::Auto,
            },
            graphics: GraphicsConfig {
                backend: GraphicsBackendKind::Builtin,
                version: None,
                hud: false,
            },
            prefix: PrefixConfig {
                arch: PrefixArch::Win64,
                mode: PrefixMode::Exclusive,
                headless_safe: true,
            },
            env: Default::default(),
            process_overrides: Default::default(),
        };

        let first = init_recipe_prefix(&paths, &recipe).expect("first init");
        let save_marker = first.prefix_dir.join("savegame.dat");
        fs::write(&save_marker, b"player-progress-123").expect("write save marker");

        let second = init_recipe_prefix(&paths, &recipe).expect("second init");
        assert_eq!(first.prefix_dir, second.prefix_dir);
        assert_eq!(fs::read(&save_marker).unwrap(), b"player-progress-123");
    }
}
