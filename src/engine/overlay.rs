use std::fs;
use std::path::PathBuf;

use crate::backend::GraphicsBackend;
use crate::engine::{WineEngine, cow_clone_dir, join_rel, make_writable_no_follow};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;

const OVERLAY_READY_MARKER: &str = ".photon-overlay-ready";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayRuntime {
    pub overlay_dir: PathBuf,
    pub wine_root: PathBuf,
    pub wine_bin: PathBuf,
    pub wineserver_bin: PathBuf,
}

impl OverlayRuntime {
    fn from_engine_dir(overlay_dir: PathBuf, wine: &WineEngine) -> Self {
        let wine_root = join_rel(&overlay_dir, &wine.root);
        let wine_bin = wine_root.join(&wine.wine_bin);
        let wineserver_bin = wine_root.join(&wine.wineserver_bin);
        Self {
            overlay_dir,
            wine_root,
            wine_bin,
            wineserver_bin,
        }
    }
}

pub fn ensure_runtime_overlay(
    paths: &PhotonPaths,
    wine: &WineEngine,
    backend: &dyn GraphicsBackend,
) -> Result<OverlayRuntime> {
    paths.ensure_dirs()?;

    let cache_key = format!("{}__{}", wine.id, backend.cache_key());
    let target_dir = paths.runtimes_dir().join(&cache_key);
    let ready_marker = target_dir.join(OVERLAY_READY_MARKER);

    if ready_marker.is_file() {
        return Ok(OverlayRuntime::from_engine_dir(target_dir, wine));
    }

    // Build into a unique staging directory, then atomically rename into place.
    let staging_dir = paths
        .runtimes_dir()
        .join(format!(".{cache_key}.staging-{}", std::process::id()));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }

    let source_engine_dir = wine.engine_dir(paths);
    cow_clone_dir(&source_engine_dir, &staging_dir)?;
    if let Err(err) = make_writable_no_follow(&staging_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    let staging_wine_root = join_rel(&staging_dir, &wine.root);
    if let Err(err) = backend.install_to_overlay(&staging_wine_root) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    let marker_path = staging_dir.join(OVERLAY_READY_MARKER);
    if let Err(source) = fs::write(&marker_path, format!("{cache_key}\n")) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(PhotonError::Io {
            path: marker_path,
            source,
        });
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

    Ok(OverlayRuntime::from_engine_dir(target_dir, wine))
}
