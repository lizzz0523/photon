use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{error, warn};

use crate::engine::{
    cow_clone_dir, make_writable_no_follow, read_toml_file, remove_dir_force, unique_staging_path,
    write_toml_file,
};
use crate::error::{PhotonError, Result};
use crate::paths::{PhotonPaths, apply_tm_exclusion};
use crate::prefix::{PREFIX_MANIFEST, PrefixMetadata};
use crate::recipe::{validate_game_id, validate_id};

pub(super) const SNAPSHOT_MANIFEST: &str = "snapshot.toml";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct SnapshotMetadata {
    pub(crate) id: String,
    pub(crate) game_id: String,
    pub(crate) created_at_unix: u64,
    #[serde(default)]
    pub(crate) note: Option<String>,
    pub(crate) prefix: PrefixMetadata,
}

fn validate_snapshot_id(id: &str) -> Result<()> {
    if validate_id(id) {
        Ok(())
    } else {
        Err(PhotonError::InvalidSnapshotId(id.to_string()))
    }
}

fn now_unix_secs_and_ms() -> (u64, u128) {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (dur.as_secs(), dur.as_millis())
}

pub(super) fn allocate_auto_snapshot_id(
    paths: &PhotonPaths,
    game_id: &str,
    prefix: &str,
    secs: u64,
    ms: u128,
) -> String {
    let first = format!("{prefix}-{secs}");
    if fs::symlink_metadata(paths.game_snapshot_dir(game_id, &first)).is_err() {
        return first;
    }
    let ms_base = format!("{prefix}-{ms}");
    if fs::symlink_metadata(paths.game_snapshot_dir(game_id, &ms_base)).is_err() {
        return ms_base;
    }
    for seq in 1u64.. {
        let candidate = format!("{ms_base}-{seq}");
        if fs::symlink_metadata(paths.game_snapshot_dir(game_id, &candidate)).is_err() {
            return candidate;
        }
    }
    ms_base
}

pub(crate) fn create_snapshot(
    paths: &PhotonPaths,
    game_id: &str,
    snapshot_id: Option<&str>,
    note: Option<&str>,
) -> Result<SnapshotMetadata> {
    validate_game_id(game_id)?;

    let game_dir = paths.game_prefix_dir(game_id);
    let pfx_dir = game_dir.join("pfx");
    let manifest_path = game_dir.join(PREFIX_MANIFEST);
    if !pfx_dir.is_dir() || !manifest_path.is_file() {
        return Err(PhotonError::PrefixNotFound(game_id.to_string()));
    }

    let prefix_meta: PrefixMetadata = read_toml_file(&manifest_path)?;
    let (created_at_unix, now_ms) = now_unix_secs_and_ms();

    let id = match snapshot_id {
        Some(raw) => {
            validate_snapshot_id(raw)?;
            raw.to_string()
        }
        None => allocate_auto_snapshot_id(paths, game_id, "snap", created_at_unix, now_ms),
    };

    let snapshots_dir = paths.game_snapshots_dir(game_id);
    let snap_dir = paths.game_snapshot_dir(game_id, &id);
    if fs::symlink_metadata(&snap_dir).is_ok() {
        return Err(PhotonError::SnapshotAlreadyExists {
            game_id: game_id.to_string(),
            snapshot_id: id,
        });
    }

    fs::create_dir_all(&snapshots_dir).map_err(|source| PhotonError::Io {
        path: snapshots_dir.clone(),
        source,
    })?;
    if let Err(err) = apply_tm_exclusion(&snapshots_dir) {
        warn!(path = %snapshots_dir.display(), error = %err, "failed to apply Time Machine exclusion to snapshots directory");
    }

    let meta = SnapshotMetadata {
        id: id.clone(),
        game_id: game_id.to_string(),
        created_at_unix,
        note: note
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        prefix: prefix_meta,
    };

    let staging_dir = unique_staging_path(&snapshots_dir, &id);
    let build_res = (|| -> Result<()> {
        fs::create_dir_all(&staging_dir).map_err(|source| PhotonError::Io {
            path: staging_dir.clone(),
            source,
        })?;
        cow_clone_dir(&pfx_dir, &staging_dir.join("pfx"))?;
        write_toml_file(&staging_dir.join(SNAPSHOT_MANIFEST), &meta)?;
        Ok(())
    })();

    if let Err(err) = build_res {
        if fs::symlink_metadata(&staging_dir).is_ok() {
            let _ = remove_dir_force(&staging_dir);
        }
        return Err(err);
    }

    if fs::symlink_metadata(&snap_dir).is_ok() {
        let _ = remove_dir_force(&staging_dir);
        return Err(PhotonError::SnapshotAlreadyExists {
            game_id: game_id.to_string(),
            snapshot_id: id,
        });
    }

    fs::rename(&staging_dir, &snap_dir).map_err(|source| {
        let _ = remove_dir_force(&staging_dir);
        PhotonError::Io {
            path: snap_dir,
            source,
        }
    })?;

    Ok(meta)
}

pub(crate) fn list_snapshots(paths: &PhotonPaths, game_id: &str) -> Result<Vec<SnapshotMetadata>> {
    validate_game_id(game_id)?;
    let snapshots_dir = paths.game_snapshots_dir(game_id);
    if !snapshots_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut items = Vec::new();
    for entry in fs::read_dir(&snapshots_dir).map_err(|source| PhotonError::Io {
        path: snapshots_dir.clone(),
        source,
    })? {
        let entry = entry.map_err(|source| PhotonError::Io {
            path: snapshots_dir.clone(),
            source,
        })?;
        let manifest = entry.path().join(SNAPSHOT_MANIFEST);
        if manifest.is_file() {
            match read_toml_file::<SnapshotMetadata>(&manifest) {
                Ok(meta) => items.push(meta),
                Err(err) => {
                    warn!(path = %manifest.display(), error = %err, "skipping unreadable snapshot manifest");
                }
            }
        }
    }

    items.sort_by(|a, b| {
        a.created_at_unix
            .cmp(&b.created_at_unix)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(items)
}

pub(crate) fn restore_snapshot(
    paths: &PhotonPaths,
    game_id: &str,
    snapshot_id: &str,
) -> Result<SnapshotMetadata> {
    validate_game_id(game_id)?;
    validate_snapshot_id(snapshot_id)?;

    let snap_dir = paths.game_snapshot_dir(game_id, snapshot_id);
    let snap_manifest = snap_dir.join(SNAPSHOT_MANIFEST);
    let snap_pfx = snap_dir.join("pfx");
    if !snap_manifest.is_file() || !snap_pfx.is_dir() {
        return Err(PhotonError::SnapshotNotFound {
            game_id: game_id.to_string(),
            snapshot_id: snapshot_id.to_string(),
        });
    }

    let meta: SnapshotMetadata = read_toml_file(&snap_manifest)?;
    if meta.game_id != game_id || meta.prefix.game_id != game_id {
        return Err(PhotonError::CorruptManifest(format!(
            "snapshot '{game_id}/{snapshot_id}' metadata game_id mismatch (snapshot='{}', prefix='{}')",
            meta.game_id, meta.prefix.game_id
        )));
    }

    let game_dir = paths.game_prefix_dir(game_id);
    fs::create_dir_all(&game_dir).map_err(|source| PhotonError::Io {
        path: game_dir.clone(),
        source,
    })?;

    let pfx_dir = game_dir.join("pfx");
    let staging_pfx = unique_staging_path(&game_dir, "pfx-restore");
    let staging_manifest = unique_staging_path(&game_dir, "prefix-toml-restore");
    cow_clone_dir(&snap_pfx, &staging_pfx)?;

    let prep_res = (|| -> Result<()> {
        make_writable_no_follow(&staging_pfx)?;
        write_toml_file(&staging_manifest, &meta.prefix)?;
        Ok(())
    })();
    if let Err(err) = prep_res {
        let _ = remove_dir_force(&staging_pfx);
        let _ = fs::remove_file(&staging_manifest);
        return Err(err);
    }

    let backup_pfx = if fs::symlink_metadata(&pfx_dir).is_ok() {
        let bak = unique_staging_path(&game_dir, "pfx-pre-restore");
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
        if let Some(ref bak) = backup_pfx
            && let Err(rb_err) = fs::rename(bak, &pfx_dir)
        {
            error!(backup = %bak.display(), error = %rb_err, "failed to roll back prefix backup after rename failure");
        }
        let _ = remove_dir_force(&staging_pfx);
        let _ = fs::remove_file(&staging_manifest);
        return Err(PhotonError::Io {
            path: pfx_dir,
            source,
        });
    }

    let prefix_manifest_path = game_dir.join(PREFIX_MANIFEST);
    if let Err(source) = fs::rename(&staging_manifest, &prefix_manifest_path) {
        // Move swapped pfx_dir aside (never delete-first!) before restoring backup.
        let failed_pfx = unique_staging_path(&game_dir, "pfx-restore-failed");
        let _ = fs::rename(&pfx_dir, &failed_pfx);
        if let Some(ref bak) = backup_pfx
            && let Err(rb_err) = fs::rename(bak, &pfx_dir)
        {
            error!(backup = %bak.display(), error = %rb_err, "failed to roll back prefix backup after manifest rename failure");
        }
        let _ = remove_dir_force(&failed_pfx);
        let _ = fs::remove_file(&staging_manifest);
        return Err(PhotonError::Io {
            path: prefix_manifest_path,
            source,
        });
    }

    if let Some(bak) = backup_pfx {
        let _ = remove_dir_force(&bak);
    }

    Ok(meta)
}

pub(crate) fn remove_snapshot(paths: &PhotonPaths, game_id: &str, snapshot_id: &str) -> Result<()> {
    validate_game_id(game_id)?;
    validate_snapshot_id(snapshot_id)?;

    let snap_dir = paths.game_snapshot_dir(game_id, snapshot_id);
    if fs::symlink_metadata(&snap_dir).is_err() {
        return Err(PhotonError::SnapshotNotFound {
            game_id: game_id.to_string(),
            snapshot_id: snapshot_id.to_string(),
        });
    }
    remove_dir_force(&snap_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ENGINE_MANIFEST, EngineKind, WineEngine};
    use crate::prefix::reset_prefix;
    use crate::recipe::PrefixArch;
    use std::collections::BTreeMap;
    use std::path::Path;
    use tempfile::TempDir;

    fn seed_game_prefix(paths: &PhotonPaths, game_id: &str) -> PrefixMetadata {
        paths.ensure_dirs().unwrap();
        let game_dir = paths.game_prefix_dir(game_id);
        let pfx = game_dir.join("pfx");
        fs::create_dir_all(pfx.join("dosdevices")).unwrap();
        fs::write(pfx.join("save.dat"), b"clean-save-v1").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(Path::new("/"), pfx.join("dosdevices/z:")).unwrap();

        let meta = PrefixMetadata {
            game_id: game_id.to_string(),
            wine_id: "mock-wine".to_string(),
            backend: "builtin".to_string(),
            backend_version: None,
            arch: PrefixArch::Win64,
            headless_safe: true,
            managed_app_defaults: BTreeMap::new(),
            managed_global_dll_overrides: Vec::new(),
            installed_deps: Vec::new(),
        };
        write_toml_file(&game_dir.join(PREFIX_MANIFEST), &meta).unwrap();
        meta
    }

    #[test]
    fn create_list_restore_and_remove_snapshot_lifecycle() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let orig_meta = seed_game_prefix(&paths, "demo");
        let pfx = paths.game_prefix_dir("demo").join("pfx");

        let created = create_snapshot(&paths, "demo", Some("clean"), Some("baseline")).unwrap();
        assert_eq!(created.id, "clean");
        assert_eq!(created.game_id, "demo");
        assert_eq!(created.note.as_deref(), Some("baseline"));
        assert_eq!(created.prefix, orig_meta);

        let listed = list_snapshots(&paths, "demo").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "clean");

        fs::write(pfx.join("save.dat"), b"corrupted").unwrap();
        fs::write(pfx.join("bad_mod.dll"), b"bad").unwrap();
        let drifted_meta = PrefixMetadata {
            arch: PrefixArch::Wow64,
            ..orig_meta.clone()
        };
        write_toml_file(&paths.game_prefix_dir("demo").join(PREFIX_MANIFEST), &drifted_meta)
            .unwrap();

        let restored = restore_snapshot(&paths, "demo", "clean").unwrap();
        assert_eq!(restored.prefix, orig_meta);
        assert_eq!(fs::read(pfx.join("save.dat")).unwrap(), b"clean-save-v1");
        assert!(!pfx.join("bad_mod.dll").exists());
        #[cfg(unix)]
        assert_eq!(fs::read_link(pfx.join("dosdevices/z:")).unwrap(), Path::new("/"));
        let current_meta: PrefixMetadata =
            read_toml_file(&paths.game_prefix_dir("demo").join(PREFIX_MANIFEST)).unwrap();
        assert_eq!(current_meta, orig_meta);

        fs::write(pfx.join("save.dat"), b"new-progress-after-restore").unwrap();
        restore_snapshot(&paths, "demo", "clean").unwrap();
        assert_eq!(fs::read(pfx.join("save.dat")).unwrap(), b"clean-save-v1");

        remove_snapshot(&paths, "demo", "clean").unwrap();
        assert!(list_snapshots(&paths, "demo").unwrap().is_empty());
        assert!(matches!(
            remove_snapshot(&paths, "demo", "clean"),
            Err(PhotonError::SnapshotNotFound { .. })
        ));
    }

    #[test]
    fn rejects_duplicate_invalid_and_mismatched_game_id_snapshots() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        seed_game_prefix(&paths, "demo");

        for bad in ["../x", "-bad", "UPPER", ".hidden", ""] {
            assert!(matches!(
                create_snapshot(&paths, "demo", Some(bad), None),
                Err(PhotonError::InvalidSnapshotId(_))
            ));
        }

        let auto = create_snapshot(&paths, "demo", None, None).unwrap();
        assert!(auto.id.starts_with("snap-"));

        // Same-ms collision suffix test
        let s1 = allocate_auto_snapshot_id(&paths, "demo", "col", 100, 100_000);
        assert_eq!(s1, "col-100");
        fs::create_dir_all(paths.game_snapshot_dir("demo", "col-100")).unwrap();
        let s2 = allocate_auto_snapshot_id(&paths, "demo", "col", 100, 100_000);
        assert_eq!(s2, "col-100000");
        fs::create_dir_all(paths.game_snapshot_dir("demo", "col-100000")).unwrap();
        let s3 = allocate_auto_snapshot_id(&paths, "demo", "col", 100, 100_000);
        assert_eq!(s3, "col-100000-1");

        create_snapshot(&paths, "demo", Some("dup-snap"), None).unwrap();
        assert!(matches!(
            create_snapshot(&paths, "demo", Some("dup-snap"), None),
            Err(PhotonError::SnapshotAlreadyExists { .. })
        ));

        // Corrupt snapshot manifest is skipped in list_snapshots without hiding healthy ones
        let corrupt_dir = paths.game_snapshot_dir("demo", "corrupt");
        fs::create_dir_all(&corrupt_dir).unwrap();
        fs::write(corrupt_dir.join(SNAPSHOT_MANIFEST), b"not valid toml {{{{").unwrap();
        let listed = list_snapshots(&paths, "demo").unwrap();
        assert!(listed.iter().any(|s| s.id == "dup-snap"));
        assert!(!listed.iter().any(|s| s.id == "corrupt"));

        // Mismatched game_id in snapshot.toml must be rejected before swap
        let mismatch_dir = paths.game_snapshot_dir("demo", "wrong-game");
        fs::create_dir_all(mismatch_dir.join("pfx")).unwrap();
        let mut wrong_meta = create_snapshot(&paths, "demo", Some("tmpl"), None).unwrap();
        wrong_meta.game_id = "other-game".to_string();
        write_toml_file(&mismatch_dir.join(SNAPSHOT_MANIFEST), &wrong_meta).unwrap();
        assert!(matches!(
            restore_snapshot(&paths, "demo", "wrong-game"),
            Err(PhotonError::CorruptManifest(ref m)) if m.contains("game_id mismatch")
        ));

        assert!(matches!(
            create_snapshot(&paths, "missing-game", Some("s1"), None),
            Err(PhotonError::PrefixNotFound(_))
        ));
    }

    #[test]
    fn reset_prefix_clears_managed_state_and_preserves_restorable_snapshots() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let mut meta = seed_game_prefix(&paths, "demo");
        meta.installed_deps = vec!["vcrun2019".to_string()];
        meta.managed_app_defaults
            .insert("Launcher.exe".to_string(), vec!["d3d11".to_string()]);
        meta.managed_global_dll_overrides = vec!["d3d11".to_string()];
        write_toml_file(&paths.game_prefix_dir("demo").join(PREFIX_MANIFEST), &meta).unwrap();

        let wine_dir = paths.engines_wine_dir().join("mock-wine");
        fs::create_dir_all(wine_dir.join("bin")).unwrap();
        fs::write(wine_dir.join("bin/wine"), b"").unwrap();
        fs::write(wine_dir.join("bin/wineserver"), b"").unwrap();
        write_toml_file(
            &wine_dir.join(ENGINE_MANIFEST),
            &WineEngine {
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
            },
        )
        .unwrap();

        let base_dir = paths.base_prefixes_dir().join("mock-wine");
        fs::create_dir_all(&base_dir).unwrap();
        fs::write(base_dir.join("system.reg"), b"fresh-base").unwrap();
        fs::write(
            base_dir.join(".photon-base-ready"),
            b"wine_id=mock-wine\nheadless_safe=true\n",
        )
        .unwrap();

        create_snapshot(&paths, "demo", Some("keep-me"), Some("before reset")).unwrap();
        let reset_pfx = reset_prefix(&paths, "demo").unwrap();
        assert_eq!(fs::read(reset_pfx.join("system.reg")).unwrap(), b"fresh-base");

        // After reset, installed_deps & managed overrides must be cleared in prefix.toml
        let post_reset_meta: PrefixMetadata =
            read_toml_file(&paths.game_prefix_dir("demo").join(PREFIX_MANIFEST)).unwrap();
        assert!(post_reset_meta.installed_deps.is_empty());
        assert!(post_reset_meta.managed_app_defaults.is_empty());
        assert!(post_reset_meta.managed_global_dll_overrides.is_empty());

        // Snapshot is still intact and restores both pfx/ and original metadata
        let restored = restore_snapshot(&paths, "demo", "keep-me").unwrap();
        assert_eq!(restored.prefix.installed_deps, vec!["vcrun2019".to_string()]);
        assert_eq!(fs::read(reset_pfx.join("save.dat")).unwrap(), b"clean-save-v1");
    }
}
