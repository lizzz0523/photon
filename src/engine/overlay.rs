use std::fs;
use std::path::PathBuf;

use crate::backend::GraphicsBackend;
use crate::engine::{
    ENGINE_MANIFEST, WineEngine, cow_clone_dir, join_rel, make_writable_no_follow,
    remove_dir_force, unique_staging_path,
};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;

pub(super) const OVERLAY_READY_MARKER: &str = ".photon-overlay-ready";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OverlayRuntime {
    pub(crate) overlay_dir: PathBuf,
    pub(crate) wine_root: PathBuf,
    pub(crate) wine_bin: PathBuf,
    pub(crate) wineserver_bin: PathBuf,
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

fn overlay_stamp(
    paths: &PhotonPaths,
    wine: &WineEngine,
    backend: &dyn GraphicsBackend,
) -> Result<String> {
    let manifest_path = wine.engine_dir(paths).join(ENGINE_MANIFEST);
    let wine_manifest = fs::read_to_string(&manifest_path).map_err(|source| PhotonError::Io {
        path: manifest_path,
        source,
    })?;
    let backend_stamp = backend.stamp()?;
    Ok(format!(
        "wine_id={}\nbackend_key={}\ncache_key={}\nbackend_id={}\n---wine---\n{}\n---backend---\n{}",
        wine.id,
        backend.cache_key(),
        backend.cache_key(),
        backend.id(),
        wine_manifest,
        backend_stamp
    ))
}

pub(crate) fn ensure_runtime_overlay(
    paths: &PhotonPaths,
    wine: &WineEngine,
    backend: &dyn GraphicsBackend,
) -> Result<OverlayRuntime> {
    paths.ensure_dirs()?;

    let cache_key = format!("{}__{}", wine.id, backend.cache_key());
    let runtimes_dir = paths.runtimes_dir();
    let target_dir = runtimes_dir.join(&cache_key);
    let ready_marker = target_dir.join(OVERLAY_READY_MARKER);
    let expected_stamp = overlay_stamp(paths, wine, backend)?;

    if ready_marker.is_file()
        && fs::read_to_string(&ready_marker)
            .map(|s| s == expected_stamp)
            .unwrap_or(false)
    {
        return Ok(OverlayRuntime::from_engine_dir(target_dir, wine));
    }

    // Build into a unique staging directory, then swap atomically with backup/rollback.
    let staging_dir = unique_staging_path(&runtimes_dir, &cache_key);
    let source_engine_dir = wine.engine_dir(paths);
    cow_clone_dir(&source_engine_dir, &staging_dir)?;

    let build_res = (|| -> Result<()> {
        make_writable_no_follow(&staging_dir)?;
        let staging_wine_root = join_rel(&staging_dir, &wine.root);
        backend.install_to_overlay(&staging_wine_root)?;
        let marker_path = staging_dir.join(OVERLAY_READY_MARKER);
        fs::write(&marker_path, &expected_stamp).map_err(|source| PhotonError::Io {
            path: marker_path,
            source,
        })?;
        Ok(())
    })();

    if let Err(err) = build_res {
        let _ = remove_dir_force(&staging_dir);
        return Err(err);
    }

    let backup_dir = if fs::symlink_metadata(&target_dir).is_ok() {
        let bak = unique_staging_path(&runtimes_dir, &format!("{cache_key}.old"));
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

    Ok(OverlayRuntime::from_engine_dir(target_dir, wine))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::builtin::BuiltinBackend;
    use crate::engine::{EngineKind, write_toml_file};
    use crate::recipe::PrefixArch;
    use tempfile::TempDir;

    struct FailingBackend;

    impl GraphicsBackend for FailingBackend {
        fn id(&self) -> &str {
            "fail"
        }
        fn cache_key(&self) -> String {
            "fail-v1".to_string()
        }
        fn stamp(&self) -> Result<String> {
            Ok("fail-v1".to_string())
        }
        fn check_wine_compatibility(&self, _wine: &WineEngine) -> Result<()> {
            Ok(())
        }
        fn install_to_overlay(&self, _overlay_wine_root: &Path) -> Result<()> {
            Err(PhotonError::InvalidRecipe("simulated failure".to_string()))
        }
        fn install_to_prefix(&self, _prefix_dir: &Path, _arch: PrefixArch) -> Result<()> {
            Ok(())
        }
        fn dll_overrides(&self) -> Vec<(&'static str, &'static str)> {
            Vec::new()
        }
        fn env_vars(&self, _paths: &PhotonPaths, _hud: bool) -> Vec<(String, String)> {
            Vec::new()
        }
    }

    use std::path::Path;

    fn seed_wine(paths: &PhotonPaths, id: &str) -> WineEngine {
        paths.ensure_dirs().unwrap();
        let dir = paths.engines_wine_dir().join(id);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join("bin/wine"), b"wine-v1").unwrap();
        fs::write(dir.join("bin/wineserver"), b"srv-v1").unwrap();
        let meta = WineEngine {
            id: id.to_string(),
            kind: EngineKind::Wine,
            version: "1.0".to_string(),
            root: ".".to_string(),
            wine_bin: "bin/wine".to_string(),
            wineserver_bin: "bin/wineserver".to_string(),
            supports_msync: false,
            supports_esync: false,
            supports_dxmt_metal_view: false,
            supports_wow64: false,
            sha256: None,
        };
        write_toml_file(&dir.join(ENGINE_MANIFEST), &meta).unwrap();
        meta
    }

    #[test]
    fn overlay_creates_reuses_and_invalidates_on_stamp_change() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let wine = seed_wine(&paths, "mock-wine");
        let backend = BuiltinBackend;

        let first = ensure_runtime_overlay(&paths, &wine, &backend).unwrap();
        assert!(first.overlay_dir.join(OVERLAY_READY_MARKER).is_file());

        // Write a marker into the overlay; reuse should keep it.
        let sentinel = first.overlay_dir.join("reuse.sentinel");
        fs::write(&sentinel, b"kept").unwrap();
        let second = ensure_runtime_overlay(&paths, &wine, &backend).unwrap();
        assert_eq!(second.overlay_dir, first.overlay_dir);
        assert!(sentinel.is_file());

        // Source wine dir stays untouched.
        assert!(!wine.engine_dir(&paths).join("reuse.sentinel").exists());

        // Mutating engine.toml changes the stamp and forces rebuild.
        let mut updated = wine.clone();
        updated.version = "2.0".to_string();
        write_toml_file(&wine.engine_dir(&paths).join(ENGINE_MANIFEST), &updated).unwrap();
        let third = ensure_runtime_overlay(&paths, &updated, &backend).unwrap();
        assert_eq!(third.overlay_dir, first.overlay_dir);
        assert!(!sentinel.exists(), "stale overlay should have been rebuilt");
    }

    #[test]
    fn overlay_cleans_up_staging_on_backend_failure() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let wine = seed_wine(&paths, "mock-wine");

        let err = ensure_runtime_overlay(&paths, &wine, &FailingBackend).unwrap_err();
        assert!(matches!(err, PhotonError::InvalidRecipe(_)));

        let entries: Vec<_> = fs::read_dir(paths.runtimes_dir())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .collect();
        assert!(entries.is_empty(), "expected no staging residue, found {entries:?}");
    }

    #[test]
    fn overlay_invalidates_when_dxmt_payload_changes_under_same_id() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let wine = seed_wine(&paths, "mock-wine");

        // Ensure target overlay wine dirs exist for DXMT injection
        let wine_dir = wine.engine_dir(&paths);
        fs::create_dir_all(wine_dir.join("lib/wine/x86_64-unix")).unwrap();
        fs::create_dir_all(wine_dir.join("lib/wine/x86_64-windows")).unwrap();

        let dxmt_dir = paths.engines_dxmt_dir().join("v0.81");
        fs::create_dir_all(dxmt_dir.join("x86_64-unix")).unwrap();
        fs::create_dir_all(dxmt_dir.join("x86_64-windows")).unwrap();
        fs::write(dxmt_dir.join("x86_64-unix/winemetal.so"), b"so-v1").unwrap();
        fs::write(dxmt_dir.join("x86_64-windows/d3d11.dll"), b"dll-v1").unwrap();

        let backend = crate::backend::dxmt::DxmtBackend::new("v0.81".to_string(), dxmt_dir.clone());
        let first = ensure_runtime_overlay(&paths, &wine, &backend).unwrap();
        assert_eq!(
            fs::read(first.wine_root.join("lib/wine/x86_64-windows/d3d11.dll")).unwrap(),
            b"dll-v1"
        );

        // Replace payload file with different length under same DXMT id
        fs::write(dxmt_dir.join("x86_64-windows/d3d11.dll"), b"dll-v2-longer").unwrap();
        let second = ensure_runtime_overlay(&paths, &wine, &backend).unwrap();
        assert_eq!(
            fs::read(second.wine_root.join("lib/wine/x86_64-windows/d3d11.dll")).unwrap(),
            b"dll-v2-longer"
        );
    }
}
