use std::fs;
use std::path::Path;

use tracing::warn;

use crate::backend::GraphicsBackend;
use crate::engine::{
    DXMT_REQUIRED_MACDRV_SYMBOLS, D3dMetalEngine, WineEngine, make_writable_no_follow,
};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::recipe::PrefixArch;

pub struct D3dMetalBackend {
    engine: D3dMetalEngine,
}

impl D3dMetalBackend {
    pub fn new(engine: D3dMetalEngine) -> Self {
        Self { engine }
    }

    fn ensure_external_available(&self) -> Result<()> {
        if !self.engine.external_dir.is_dir() {
            return Err(PhotonError::CommandFailed {
                cmd: format!("d3dmetal:{}", self.engine.id),
                details: format!(
                    "external D3DMetal directory not found (unmounted?): {}",
                    self.engine.external_dir.display()
                ),
            });
        }
        if !self.engine.wine_x64_dir.is_dir() {
            return Err(PhotonError::CommandFailed {
                cmd: format!("d3dmetal:{}", self.engine.id),
                details: format!(
                    "external D3DMetal wine/x86_64-windows directory not found (unmounted?): {}",
                    self.engine.wine_x64_dir.display()
                ),
            });
        }
        Ok(())
    }
}

#[cfg(unix)]
fn replace_with_symlink(src: &Path, dst: &Path, backup_existing: bool) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dst) {
        if meta.file_type().is_symlink() {
            fs::remove_file(dst).map_err(|source| PhotonError::Io {
                path: dst.to_path_buf(),
                source,
            })?;
        } else {
            if backup_existing {
                let bak_name = format!(
                    "{}.bak",
                    dst.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file")
                );
                let bak_path = dst.with_file_name(bak_name);
                if fs::symlink_metadata(&bak_path).is_err() {
                    fs::copy(dst, &bak_path).map_err(|source| PhotonError::Io {
                        path: bak_path.clone(),
                        source,
                    })?;
                    let _ = make_writable_no_follow(&bak_path);
                }
            }
            if meta.is_dir() {
                crate::engine::remove_dir_force(dst)?;
            } else {
                make_writable_no_follow(dst)?;
                fs::remove_file(dst).map_err(|source| PhotonError::Io {
                    path: dst.to_path_buf(),
                    source,
                })?;
            }
        }
    }

    std::os::unix::fs::symlink(src, dst).map_err(|source| PhotonError::Io {
        path: dst.to_path_buf(),
        source,
    })
}

#[cfg(not(unix))]
fn replace_with_symlink(_src: &Path, dst: &Path, _backup_existing: bool) -> Result<()> {
    Err(PhotonError::CommandFailed {
        cmd: "d3dmetal".to_string(),
        details: format!(
            "external D3DMetal symlink mounting is only supported on Unix/macOS: {}",
            dst.display()
        ),
    })
}

fn known_override_name(dll: &str) -> Option<&'static str> {
    match dll.to_ascii_lowercase().as_str() {
        "d3d12.dll" => Some("d3d12"),
        "d3d11.dll" => Some("d3d11"),
        "d3d10.dll" => Some("d3d10"),
        "d3d10core.dll" => Some("d3d10core"),
        "dxgi.dll" => Some("dxgi"),
        "nvapi64.dll" => Some("nvapi64"),
        "atidxx64.dll" => Some("atidxx64"),
        _ => None,
    }
}

impl GraphicsBackend for D3dMetalBackend {
    fn id(&self) -> &str {
        "d3dmetal"
    }

    fn cache_key(&self) -> String {
        format!("d3dmetal-{}", self.engine.id)
    }

    fn stamp(&self) -> Result<String> {
        self.ensure_external_available()?;
        let mut lines = vec![
            format!("d3dmetal_id={}", self.engine.id),
            format!("source_path={}", self.engine.source_path.display()),
            format!("external_dir={}", self.engine.external_dir.display()),
            format!("wine_x64_dir={}", self.engine.wine_x64_dir.display()),
        ];

        let shared_len = fs::metadata(self.engine.external_dir.join("libd3dshared.dylib"))
            .map(|m| m.len())
            .unwrap_or(0);
        lines.push(format!("libd3dshared.dylib={shared_len}"));

        let mut dlls = self.engine.dll_files.clone();
        dlls.sort();
        for dll in dlls {
            let p = self.engine.wine_x64_dir.join(&dll);
            let len = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            lines.push(format!("{dll}={len}"));
        }

        Ok(lines.join("\n"))
    }

    fn check_wine_compatibility(&self, wine: &WineEngine) -> Result<()> {
        if wine.supports_dxmt_metal_view {
            return Ok(());
        }
        let required = DXMT_REQUIRED_MACDRV_SYMBOLS.join(", ");
        Err(PhotonError::IncompatibleEngine(format!(
            "wine engine '{}' lacks Metal view support in winemac.so required by D3DMetal (requires symbols: {required})",
            wine.id
        )))
    }

    fn install_to_overlay(&self, overlay_wine_root: &Path) -> Result<()> {
        self.ensure_external_available()?;

        let ext_dst = overlay_wine_root.join("lib/external");
        if fs::symlink_metadata(&ext_dst).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(PhotonError::InvalidRecipe(format!(
                "refusing to write into symlinked directory: {}",
                ext_dst.display()
            )));
        }
        fs::create_dir_all(&ext_dst).map_err(|source| PhotonError::Io {
            path: ext_dst.clone(),
            source,
        })?;

        for entry in fs::read_dir(&self.engine.external_dir).map_err(|source| PhotonError::Io {
            path: self.engine.external_dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| PhotonError::Io {
                path: self.engine.external_dir.clone(),
                source,
            })?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let should_link = name_str == "D3DMetal.framework"
                || name_str == "libd3dshared.dylib"
                || name_str.ends_with(".dylib")
                || name_str.ends_with(".framework");
            if should_link {
                replace_with_symlink(&entry.path(), &ext_dst.join(&name), false)?;
            }
        }

        let win64_dst = overlay_wine_root.join("lib/wine/x86_64-windows");
        if fs::symlink_metadata(&win64_dst).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(PhotonError::InvalidRecipe(format!(
                "refusing to write into symlinked directory: {}",
                win64_dst.display()
            )));
        }
        fs::create_dir_all(&win64_dst).map_err(|source| PhotonError::Io {
            path: win64_dst.clone(),
            source,
        })?;
        for dll in &self.engine.dll_files {
            let src_file = self.engine.wine_x64_dir.join(dll);
            if !src_file.is_file() {
                return Err(PhotonError::CommandFailed {
                    cmd: format!("d3dmetal:{}", self.engine.id),
                    details: format!("missing external DLL: {}", src_file.display()),
                });
            }
            replace_with_symlink(&src_file, &win64_dst.join(dll), true)?;
        }

        Ok(())
    }

    fn install_to_prefix(&self, prefix_dir: &Path, arch: PrefixArch) -> Result<()> {
        self.ensure_external_available()?;
        if arch == PrefixArch::Wow64 {
            warn!(
                id = %self.engine.id,
                "D3DMetal primarily targets 64-bit titles; mounting x86_64 DLLs into system32 only"
            );
        }

        let system32 = prefix_dir.join("drive_c/windows/system32");
        if !system32.is_dir() {
            return Err(PhotonError::InvalidRecipe(format!(
                "required target directory missing: {}",
                system32.display()
            )));
        }
        if fs::symlink_metadata(&system32).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(PhotonError::InvalidRecipe(format!(
                "refusing to write into symlinked directory: {}",
                system32.display()
            )));
        }

        for dll in &self.engine.dll_files {
            let src_file = self.engine.wine_x64_dir.join(dll);
            if !src_file.is_file() {
                return Err(PhotonError::CommandFailed {
                    cmd: format!("d3dmetal:{}", self.engine.id),
                    details: format!("missing external DLL: {}", src_file.display()),
                });
            }
            replace_with_symlink(&src_file, &system32.join(dll), true)?;
        }

        Ok(())
    }

    fn dll_overrides(&self) -> Vec<(&'static str, &'static str)> {
        self.engine
            .dll_files
            .iter()
            .filter_map(|dll| known_override_name(dll).map(|name| (name, "n,b")))
            .collect()
    }

    fn env_vars(&self, _paths: &PhotonPaths, hud: bool) -> Vec<(String, String)> {
        let mut vars = vec![(
            "DYLD_FALLBACK_LIBRARY_PATH".to_string(),
            format!("{}:/usr/lib", self.engine.external_dir.display()),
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

    fn mock_gptk(tmp: &Path) -> D3dMetalEngine {
        let ext = tmp.join("redist/lib/external");
        let win64 = tmp.join("redist/lib/wine/x86_64-windows");
        fs::create_dir_all(ext.join("D3DMetal.framework")).unwrap();
        fs::write(ext.join("libd3dshared.dylib"), b"orig-dylib").unwrap();
        fs::create_dir_all(&win64).unwrap();
        fs::write(win64.join("d3d12.dll"), b"ext-d3d12").unwrap();
        fs::write(win64.join("d3d11.dll"), b"ext-d3d11").unwrap();
        fs::write(win64.join("dxgi.dll"), b"ext-dxgi").unwrap();

        D3dMetalEngine {
            id: "gptk2".to_string(),
            kind: EngineKind::D3dmetal,
            version: "gptk2".to_string(),
            source_path: tmp.to_path_buf(),
            external_dir: ext,
            wine_x64_dir: win64,
            dll_files: vec![
                "d3d12.dll".to_string(),
                "d3d11.dll".to_string(),
                "dxgi.dll".to_string(),
            ],
        }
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

    #[cfg(unix)]
    #[test]
    fn d3dmetal_mounts_symlinks_backs_up_and_sets_env() {
        let gptk_tmp = TempDir::new().unwrap();
        let engine = mock_gptk(gptk_tmp.path());
        let backend = D3dMetalBackend::new(engine.clone());

        assert_eq!(backend.id(), "d3dmetal");
        assert_eq!(backend.cache_key(), "d3dmetal-gptk2");
        assert!(backend.check_wine_compatibility(&mock_wine(true)).is_ok());
        assert!(matches!(
            backend.check_wine_compatibility(&mock_wine(false)),
            Err(PhotonError::IncompatibleEngine(_))
        ));

        let overlay = TempDir::new().unwrap();
        fs::create_dir_all(overlay.path().join("lib/wine/x86_64-windows")).unwrap();
        fs::write(
            overlay.path().join("lib/wine/x86_64-windows/d3d11.dll"),
            b"orig-overlay-d3d11",
        )
        .unwrap();
        backend.install_to_overlay(overlay.path()).unwrap();

        let fw_link = overlay.path().join("lib/external/D3DMetal.framework");
        let dylib_link = overlay.path().join("lib/external/libd3dshared.dylib");
        let dll_link = overlay.path().join("lib/wine/x86_64-windows/d3d11.dll");
        assert_eq!(
            fs::read_link(&fw_link).unwrap(),
            engine.external_dir.join("D3DMetal.framework")
        );
        assert_eq!(
            fs::read_link(&dylib_link).unwrap(),
            engine.external_dir.join("libd3dshared.dylib")
        );
        assert_eq!(
            fs::read_link(&dll_link).unwrap(),
            engine.wine_x64_dir.join("d3d11.dll")
        );
        assert_eq!(
            fs::read(overlay.path().join("lib/wine/x86_64-windows/d3d11.dll.bak")).unwrap(),
            b"orig-overlay-d3d11"
        );

        let prefix = TempDir::new().unwrap();
        let sys32 = prefix.path().join("drive_c/windows/system32");
        fs::create_dir_all(&sys32).unwrap();
        fs::write(sys32.join("d3d12.dll"), b"orig-pfx-d3d12").unwrap();
        backend.install_to_prefix(prefix.path(), PrefixArch::Win64).unwrap();
        assert_eq!(
            fs::read_link(sys32.join("d3d12.dll")).unwrap(),
            engine.wine_x64_dir.join("d3d12.dll")
        );
        assert_eq!(fs::read(sys32.join("d3d12.dll.bak")).unwrap(), b"orig-pfx-d3d12");
        assert_eq!(
            fs::read(engine.wine_x64_dir.join("d3d12.dll")).unwrap(),
            b"ext-d3d12"
        );

        assert_eq!(
            backend.dll_overrides(),
            vec![("d3d12", "n,b"), ("d3d11", "n,b"), ("dxgi", "n,b")]
        );
        let paths = PhotonPaths::resolve_from_env(Some(prefix.path()), None, None, None, None).unwrap();
        let vars = backend.env_vars(&paths, true);
        assert!(vars.iter().any(|(k, v)| k == "DYLD_FALLBACK_LIBRARY_PATH" && v.ends_with(":/usr/lib")));
        assert!(vars.iter().any(|(k, v)| k == "MTL_HUD_ENABLED" && v == "1"));
    }
}
