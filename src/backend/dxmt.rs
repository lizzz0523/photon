use std::fs;
use std::path::{Path, PathBuf};

use crate::backend::GraphicsBackend;
use crate::engine::{
    DXMT_REQUIRED_MACDRV_SYMBOLS, WineEngine, make_writable_no_follow, strip_quarantine,
};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::recipe::PrefixArch;

pub(crate) struct DxmtBackend {
    version: String,
    dxmt_root: PathBuf,
}

impl DxmtBackend {
    pub(crate) fn new(version: String, dxmt_root: PathBuf) -> Self {
        Self { version, dxmt_root }
    }
}

fn copy_matching_files_with_backup(
    src_dir: &Path,
    dst_dir: &Path,
    ext: &str,
    required: bool,
) -> Result<usize> {
    if !src_dir.is_dir() {
        if required {
            return Err(PhotonError::InvalidEngineBundle(format!(
                "required DXMT source directory missing: {}",
                src_dir.display()
            )));
        }
        return Ok(0);
    }
    if !dst_dir.is_dir() {
        if required {
            return Err(PhotonError::InvalidEngineBundle(format!(
                "required target directory missing: {}",
                dst_dir.display()
            )));
        }
        return Ok(0);
    }
    if fs::symlink_metadata(dst_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(PhotonError::UnsafePath(format!(
            "refusing to write into symlinked target directory: {}",
            dst_dir.display()
        )));
    }

    let mut copied = 0usize;
    let entries = fs::read_dir(src_dir).map_err(|source| PhotonError::Io {
        path: src_dir.to_path_buf(),
        source,
    })?;

    for entry in entries {
        let entry = entry.map_err(|source| PhotonError::Io {
            path: src_dir.to_path_buf(),
            source,
        })?;
        let src_file = entry.path();
        if !src_file.is_file() {
            continue;
        }
        let matches_ext = src_file
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(ext));
        if !matches_ext {
            continue;
        }

        let file_name = entry.file_name();
        let dst_file = dst_dir.join(&file_name);

        if let Ok(meta) = fs::symlink_metadata(&dst_file) {
            if meta.file_type().is_symlink() {
                // Never write through a symlink to an external file!
                fs::remove_file(&dst_file).map_err(|source| PhotonError::Io {
                    path: dst_file.clone(),
                    source,
                })?;
            } else {
                let bak_name = format!("{}.bak", file_name.to_string_lossy());
                let bak_file = dst_dir.join(bak_name);
                match fs::symlink_metadata(&bak_file) {
                    Ok(bak_meta) if bak_meta.file_type().is_symlink() => {
                        return Err(PhotonError::UnsafePath(format!(
                            "refusing to write backup through symlink: {}",
                            bak_file.display()
                        )));
                    }
                    Ok(_) => {}
                    Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                        fs::copy(&dst_file, &bak_file).map_err(|source| PhotonError::Io {
                            path: bak_file.clone(),
                            source,
                        })?;
                        let _ = make_writable_no_follow(&bak_file);
                    }
                    Err(source) => {
                        return Err(PhotonError::Io {
                            path: bak_file,
                            source,
                        });
                    }
                }
                make_writable_no_follow(&dst_file)?;
            }
        }

        fs::copy(&src_file, &dst_file).map_err(|source| PhotonError::Io {
            path: dst_file.clone(),
            source,
        })?;
        // Ensure copied files from read-only engines/dxmt/<id>/ remain writable in overlays & prefixes.
        make_writable_no_follow(&dst_file)?;
        strip_quarantine(&dst_file);
        copied += 1;
    }

    if required && copied == 0 {
        return Err(PhotonError::InvalidEngineBundle(format!(
            "no *.{ext} files found in required DXMT directory: {}",
            src_dir.display()
        )));
    }

    Ok(copied)
}

impl GraphicsBackend for DxmtBackend {
    fn id(&self) -> &str {
        "dxmt"
    }

    fn cache_key(&self) -> String {
        format!("dxmt-{}", self.version)
    }

    fn stamp(&self) -> Result<String> {
        let mut lines = vec![format!("dxmt_version={}", self.version)];
        let manifest = self.dxmt_root.join(crate::engine::ENGINE_MANIFEST);
        if manifest.is_file() {
            let content = fs::read_to_string(&manifest).map_err(|source| PhotonError::Io {
                path: manifest,
                source,
            })?;
            lines.push(content);
        }

        for sub in ["x86_64-unix", "x86_64-windows", "i386-windows"] {
            let dir = self.dxmt_root.join(sub);
            if !dir.is_dir() {
                continue;
            }
            let mut entries: Vec<String> = Vec::new();
            for entry in fs::read_dir(&dir).map_err(|source| PhotonError::Io {
                path: dir.clone(),
                source,
            })? {
                let entry = entry.map_err(|source| PhotonError::Io {
                    path: dir.clone(),
                    source,
                })?;
                let meta = entry.metadata().map_err(|source| PhotonError::Io {
                    path: entry.path(),
                    source,
                })?;
                if meta.is_file() {
                    entries.push(format!(
                        "{sub}/{}={}",
                        entry.file_name().to_string_lossy(),
                        meta.len()
                    ));
                }
            }
            entries.sort();
            lines.extend(entries);
        }

        Ok(lines.join("\n"))
    }

    fn check_wine_compatibility(&self, wine: &WineEngine) -> Result<()> {
        if wine.supports_dxmt_metal_view {
            return Ok(());
        }

        let required = DXMT_REQUIRED_MACDRV_SYMBOLS.join(", ");
        Err(PhotonError::IncompatibleEngine(format!(
            "wine engine '{}' lacks DXMT Metal view support in winemac.so (requires symbols: {required})",
            wine.id
        )))
    }

    fn install_to_overlay(&self, overlay_wine_root: &Path) -> Result<()> {
        let unix_src = self.dxmt_root.join("x86_64-unix");
        let unix_dst = overlay_wine_root.join("lib/wine/x86_64-unix");
        copy_matching_files_with_backup(&unix_src, &unix_dst, "so", true)?;

        let win64_src = self.dxmt_root.join("x86_64-windows");
        let win64_dst = overlay_wine_root.join("lib/wine/x86_64-windows");
        copy_matching_files_with_backup(&win64_src, &win64_dst, "dll", true)?;

        let win32_src = self.dxmt_root.join("i386-windows");
        let win32_dst = overlay_wine_root.join("lib/wine/i386-windows");
        if win32_src.is_dir() && win32_dst.is_dir() {
            copy_matching_files_with_backup(&win32_src, &win32_dst, "dll", false)?;
        }

        Ok(())
    }

    fn install_to_prefix(&self, prefix_dir: &Path, arch: PrefixArch) -> Result<()> {
        let win64_src = self.dxmt_root.join("x86_64-windows");
        let system32 = prefix_dir.join("drive_c/windows/system32");
        copy_matching_files_with_backup(&win64_src, &system32, "dll", true)?;

        if arch == PrefixArch::Wow64 || prefix_dir.join("drive_c/windows/syswow64").is_dir() {
            let win32_src = self.dxmt_root.join("i386-windows");
            let syswow64 = prefix_dir.join("drive_c/windows/syswow64");
            if win32_src.is_dir() && syswow64.is_dir() {
                copy_matching_files_with_backup(&win32_src, &syswow64, "dll", false)?;
            }
        }

        Ok(())
    }

    fn dll_overrides(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("d3d11", "n,b"),
            ("d3d10core", "n,b"),
            ("dxgi", "n,b"),
            ("winemetal", "n,b"),
        ]
    }

    fn env_vars(&self, paths: &PhotonPaths, hud: bool) -> Vec<(String, String)> {
        let mut vars = vec![(
            "DXMT_METAL_SHADER_CACHE_PATH".to_string(),
            paths.dxmt_cache_dir().display().to_string(),
        )];
        if hud {
            vars.push(("MTL_HUD_ENABLED".to_string(), "1".to_string()));
        }
        vars
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineKind;
    use tempfile::TempDir;

    fn write_file(path: &Path, content: &[u8]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).expect("mkdir");
        }
        fs::write(path, content).expect("write");
    }

    fn mock_wine(supports_metal_view: bool) -> WineEngine {
        WineEngine {
            id: "mock-wine".to_string(),
            kind: EngineKind::Wine,
            version: "1.0".to_string(),
            root: ".".to_string(),
            wine_bin: "bin/wine".to_string(),
            wineserver_bin: "bin/wineserver".to_string(),
            supports_msync: false,
            supports_esync: false,
            supports_dxmt_metal_view: supports_metal_view,
            supports_wow64: true,
            sha256: None,
        }
    }

    #[test]
    fn dxmt_compatibility_check_enforces_metal_view_support() {
        let backend = DxmtBackend::new("v0.81".to_string(), PathBuf::from("/nonexistent"));
        assert!(backend.check_wine_compatibility(&mock_wine(true)).is_ok());

        let err = backend
            .check_wine_compatibility(&mock_wine(false))
            .expect_err("must reject incompatible wine");
        assert!(matches!(err, PhotonError::IncompatibleEngine(_)));
        let msg = err.to_string();
        assert!(msg.contains("macdrv_functions"));
        assert!(msg.contains("macdrv_view_create_metal_view"));
        assert!(msg.contains("macdrv_view_get_metal_layer"));
        assert!(msg.contains("macdrv_view_release_metal_view"));
    }

    #[test]
    fn dxmt_installs_overlay_and_prefix_with_single_bak_backup() {
        let dxmt_tmp = TempDir::new().expect("dxmt");
        write_file(&dxmt_tmp.path().join("x86_64-unix/winemetal.so"), b"new-so");
        write_file(&dxmt_tmp.path().join("x86_64-windows/d3d11.dll"), b"new-d3d11-64");
        write_file(&dxmt_tmp.path().join("i386-windows/d3d11.dll"), b"new-d3d11-32");

        let overlay_tmp = TempDir::new().expect("overlay");
        write_file(
            &overlay_tmp.path().join("lib/wine/x86_64-unix/winemetal.so"),
            b"orig-so",
        );
        write_file(
            &overlay_tmp.path().join("lib/wine/x86_64-windows/d3d11.dll"),
            b"orig-d3d11-64",
        );
        write_file(
            &overlay_tmp.path().join("lib/wine/i386-windows/d3d11.dll"),
            b"orig-d3d11-32",
        );

        let prefix_tmp = TempDir::new().expect("prefix");
        write_file(
            &prefix_tmp.path().join("drive_c/windows/system32/d3d11.dll"),
            b"pfx-orig-64",
        );
        write_file(
            &prefix_tmp.path().join("drive_c/windows/syswow64/d3d11.dll"),
            b"pfx-orig-32",
        );

        let backend = DxmtBackend::new("v0.81".to_string(), dxmt_tmp.path().to_path_buf());
        backend.install_to_overlay(overlay_tmp.path()).expect("overlay install");
        backend
            .install_to_prefix(prefix_tmp.path(), PrefixArch::Wow64)
            .expect("prefix install");

        // Re-running must NOT overwrite the original .bak backup.
        backend.install_to_overlay(overlay_tmp.path()).expect("second overlay install");
        backend
            .install_to_prefix(prefix_tmp.path(), PrefixArch::Wow64)
            .expect("second prefix install");

        assert_eq!(
            fs::read(overlay_tmp.path().join("lib/wine/x86_64-unix/winemetal.so")).unwrap(),
            b"new-so"
        );
        assert_eq!(
            fs::read(overlay_tmp.path().join("lib/wine/x86_64-unix/winemetal.so.bak")).unwrap(),
            b"orig-so"
        );
        assert_eq!(
            fs::read(overlay_tmp.path().join("lib/wine/x86_64-windows/d3d11.dll")).unwrap(),
            b"new-d3d11-64"
        );
        assert_eq!(
            fs::read(overlay_tmp.path().join("lib/wine/x86_64-windows/d3d11.dll.bak")).unwrap(),
            b"orig-d3d11-64"
        );
        assert_eq!(
            fs::read(overlay_tmp.path().join("lib/wine/i386-windows/d3d11.dll")).unwrap(),
            b"new-d3d11-32"
        );
        assert_eq!(
            fs::read(overlay_tmp.path().join("lib/wine/i386-windows/d3d11.dll.bak")).unwrap(),
            b"orig-d3d11-32"
        );

        assert_eq!(
            fs::read(prefix_tmp.path().join("drive_c/windows/system32/d3d11.dll")).unwrap(),
            b"new-d3d11-64"
        );
        assert_eq!(
            fs::read(prefix_tmp.path().join("drive_c/windows/system32/d3d11.dll.bak")).unwrap(),
            b"pfx-orig-64"
        );
        assert_eq!(
            fs::read(prefix_tmp.path().join("drive_c/windows/syswow64/d3d11.dll")).unwrap(),
            b"new-d3d11-32"
        );
        assert_eq!(
            fs::read(prefix_tmp.path().join("drive_c/windows/syswow64/d3d11.dll.bak")).unwrap(),
            b"pfx-orig-32"
        );
    }

    #[test]
    fn dxmt_errors_on_missing_required_dirs_or_empty_dir() {
        let dxmt_tmp = TempDir::new().unwrap();
        let overlay_tmp = TempDir::new().unwrap();
        let backend = DxmtBackend::new("v0.81".to_string(), dxmt_tmp.path().to_path_buf());
        assert!(matches!(
            backend.install_to_overlay(overlay_tmp.path()),
            Err(PhotonError::InvalidEngineBundle(_))
        ));
        assert!(matches!(
            backend.install_to_prefix(overlay_tmp.path(), PrefixArch::Win64),
            Err(PhotonError::InvalidEngineBundle(_))
        ));

        // Present but empty required directory must also fail
        fs::create_dir_all(dxmt_tmp.path().join("x86_64-unix")).unwrap();
        fs::create_dir_all(overlay_tmp.path().join("lib/wine/x86_64-unix")).unwrap();
        assert!(matches!(
            backend.install_to_overlay(overlay_tmp.path()),
            Err(PhotonError::InvalidEngineBundle(ref m)) if m.contains("no *.so")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn dxmt_replaces_destination_symlink_without_mutating_target() {
        let external = TempDir::new().unwrap();
        let external_file = external.path().join("external.dll");
        fs::write(&external_file, b"DO-NOT-TOUCH").unwrap();

        let dxmt_tmp = TempDir::new().unwrap();
        write_file(&dxmt_tmp.path().join("x86_64-windows/d3d11.dll"), b"new-dll");

        let prefix_tmp = TempDir::new().unwrap();
        let sys32 = prefix_tmp.path().join("drive_c/windows/system32");
        fs::create_dir_all(&sys32).unwrap();
        let dst_link = sys32.join("d3d11.dll");
        std::os::unix::fs::symlink(&external_file, &dst_link).unwrap();

        let backend = DxmtBackend::new("v0.81".to_string(), dxmt_tmp.path().to_path_buf());
        backend
            .install_to_prefix(prefix_tmp.path(), PrefixArch::Win64)
            .expect("install should replace symlink cleanly");

        assert!(!fs::symlink_metadata(&dst_link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&dst_link).unwrap(), b"new-dll");
        assert_eq!(fs::read(&external_file).unwrap(), b"DO-NOT-TOUCH");
    }

    #[cfg(unix)]
    #[test]
    fn dxmt_rejects_symlinked_bak_without_touching_target() {
        // Dangling backup symlink.
        {
            let external = TempDir::new().unwrap();
            let external_target = external.path().join("dangling-target.dll");

            let dxmt_tmp = TempDir::new().unwrap();
            write_file(&dxmt_tmp.path().join("x86_64-windows/d3d11.dll"), b"new-dll");

            let prefix_tmp = TempDir::new().unwrap();
            let sys32 = prefix_tmp.path().join("drive_c/windows/system32");
            fs::create_dir_all(&sys32).unwrap();
            fs::write(sys32.join("d3d11.dll"), b"orig-dll").unwrap();
            std::os::unix::fs::symlink(&external_target, sys32.join("d3d11.dll.bak")).unwrap();

            let backend = DxmtBackend::new("v0.81".to_string(), dxmt_tmp.path().to_path_buf());
            let err = backend
                .install_to_prefix(prefix_tmp.path(), PrefixArch::Win64)
                .expect_err("dangling bak symlink must fail");
            assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");
            assert!(
                fs::symlink_metadata(&external_target).is_err(),
                "external dangling target must not be created"
            );
            assert_eq!(fs::read(sys32.join("d3d11.dll")).unwrap(), b"orig-dll");
        }

        // Live backup symlink.
        {
            let external = TempDir::new().unwrap();
            let external_target = external.path().join("live-target.dll");
            fs::write(&external_target, b"EXTERNAL-KEEP").unwrap();

            let dxmt_tmp = TempDir::new().unwrap();
            write_file(&dxmt_tmp.path().join("x86_64-windows/d3d11.dll"), b"new-dll");

            let prefix_tmp = TempDir::new().unwrap();
            let sys32 = prefix_tmp.path().join("drive_c/windows/system32");
            fs::create_dir_all(&sys32).unwrap();
            fs::write(sys32.join("d3d11.dll"), b"orig-dll").unwrap();
            std::os::unix::fs::symlink(&external_target, sys32.join("d3d11.dll.bak")).unwrap();

            let backend = DxmtBackend::new("v0.81".to_string(), dxmt_tmp.path().to_path_buf());
            let err = backend
                .install_to_prefix(prefix_tmp.path(), PrefixArch::Win64)
                .expect_err("live bak symlink must fail");
            assert!(matches!(err, PhotonError::UnsafePath(_)), "{err}");
            assert_eq!(fs::read(&external_target).unwrap(), b"EXTERNAL-KEEP");
            assert_eq!(fs::read(sys32.join("d3d11.dll")).unwrap(), b"orig-dll");
        }
    }
}
