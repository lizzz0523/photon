use std::fs;
use std::path::Path;

use tracing::warn;

use crate::engine::remove_dir_force;
use crate::error::{PhotonError, Result};
use crate::paths::{PhotonPaths, apply_tm_exclusion};

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CacheCleanOptions {
    pub(crate) downloads: bool,
    pub(crate) dxmt: bool,
    pub(crate) logs: bool,
    pub(crate) overlays: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CacheCleanReport {
    pub(crate) removed_entries: usize,
    pub(crate) freed_bytes: u64,
}

fn dir_size_no_follow(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            return 0;
        };
        return entries
            .filter_map(std::result::Result::ok)
            .map(|e| dir_size_no_follow(&e.path()))
            .sum();
    }
    0
}

fn clean_dir_contents(dir: &Path, apply_tm: bool) -> Result<CacheCleanReport> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(CacheCleanReport::default());
    };
    if meta.file_type().is_symlink() {
        warn!(path = %dir.display(), "refusing to traverse symlinked cache directory");
        return Ok(CacheCleanReport::default());
    }
    if !meta.is_dir() {
        return Ok(CacheCleanReport::default());
    }

    let mut report = CacheCleanReport::default();
    for entry in fs::read_dir(dir).map_err(|source| PhotonError::Io {
        path: dir.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| PhotonError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let bytes = dir_size_no_follow(&path);
        remove_dir_force(&path)?;
        report.removed_entries += 1;
        report.freed_bytes += bytes;
    }

    fs::create_dir_all(dir).map_err(|source| PhotonError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if apply_tm && let Err(err) = apply_tm_exclusion(dir) {
        warn!(path = %dir.display(), error = %err, "failed to re-apply Time Machine exclusion after cache clean");
    }

    Ok(report)
}

pub(crate) fn clean_cache(paths: &PhotonPaths, opts: CacheCleanOptions) -> Result<CacheCleanReport> {
    let mut total = CacheCleanReport::default();

    let targets = [
        (opts.downloads, paths.downloads_dir(), false),
        (opts.dxmt, paths.dxmt_cache_dir(), false),
        (opts.logs, paths.logs_dir(), false),
        (opts.overlays, paths.runtimes_dir(), true),
    ];

    for (enabled, dir, tm) in targets {
        if !enabled {
            continue;
        }
        let sub = clean_dir_contents(&dir, tm)?;
        total.removed_entries += sub.removed_entries;
        total.freed_bytes += sub.freed_bytes;
    }

    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::set_readonly_no_follow;
    use tempfile::TempDir;

    #[test]
    fn clean_cache_removes_selected_targets_including_readonly_overlays() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        fs::write(paths.downloads_dir().join("pkg.tar.xz"), vec![0u8; 100]).unwrap();
        fs::write(paths.dxmt_cache_dir().join("shader.bin"), vec![0u8; 250]).unwrap();
        fs::write(paths.logs_dir().join("game.log"), vec![0u8; 50]).unwrap();

        let overlay = paths.runtimes_dir().join("wine__dxmt-v0.81");
        fs::create_dir_all(&overlay).unwrap();
        fs::write(overlay.join("file.dll"), vec![0u8; 400]).unwrap();
        set_readonly_no_follow(&overlay).unwrap();

        let report = clean_cache(
            &paths,
            CacheCleanOptions {
                downloads: false,
                dxmt: true,
                logs: true,
                overlays: true,
            },
        )
        .unwrap();

        assert_eq!(report.removed_entries, 3);
        assert_eq!(report.freed_bytes, 700);
        assert!(paths.downloads_dir().join("pkg.tar.xz").is_file());
        assert!(paths.dxmt_cache_dir().is_dir());
        assert!(paths.logs_dir().is_dir());
        assert!(paths.runtimes_dir().is_dir());

        // --all / downloads cleans remaining download archive
        let all_report = clean_cache(
            &paths,
            CacheCleanOptions {
                downloads: true,
                dxmt: true,
                logs: true,
                overlays: true,
            },
        )
        .unwrap();
        assert_eq!(all_report.removed_entries, 1);
        assert_eq!(all_report.freed_bytes, 100);
        assert!(!paths.downloads_dir().join("pkg.tar.xz").exists());
    }

    #[cfg(unix)]
    #[test]
    fn clean_cache_never_traverses_symlinks() {
        let tmp = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        let external_file = external.path().join("keep.bin");
        fs::write(&external_file, vec![42u8; 512]).unwrap();

        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        // Symlinked entry inside logs/
        let link_in_logs = paths.logs_dir().join("ext_link");
        std::os::unix::fs::symlink(external.path(), &link_in_logs).unwrap();

        // Symlinked cache subdir itself (replace downloads/)
        fs::remove_dir_all(paths.downloads_dir()).unwrap();
        std::os::unix::fs::symlink(external.path(), paths.downloads_dir()).unwrap();

        let report = clean_cache(
            &paths,
            CacheCleanOptions {
                downloads: true,
                logs: true,
                ..Default::default()
            },
        )
        .unwrap();

        // Symlinked entry removed with 0 counted size; external target completely untouched.
        assert_eq!(report.removed_entries, 1);
        assert_eq!(report.freed_bytes, 0);
        assert!(!link_in_logs.exists());
        assert!(external_file.is_file());
        assert_eq!(fs::metadata(&external_file).unwrap().len(), 512);
    }
}
