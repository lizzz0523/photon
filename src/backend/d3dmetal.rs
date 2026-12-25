use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use tracing::warn;

use crate::backend::GraphicsBackend;
use crate::engine::{
    DXMT_REQUIRED_MACDRV_SYMBOLS, D3dMetalEngine, WineEngine, make_writable_no_follow,
    unique_staging_path,
};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::recipe::PrefixArch;

pub(crate) struct D3dMetalBackend {
    engine: D3dMetalEngine,
}

fn ensure_no_symlink_components(root: &Path, rel: &Path) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            if fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(PhotonError::UnsafePath(format!(
                    "refusing to write through symlinked path component: {}",
                    cur.display()
                )));
            }
        }
    }
    Ok(cur)
}

fn verify_within_source_root(path: &Path, source_root_canon: &Path, label: &str) -> Result<PathBuf> {
    let canon = fs::canonicalize(path).map_err(|err| PhotonError::CommandFailed {
        cmd: "d3dmetal".to_string(),
        details: format!("missing, non-file, or dangling {label}: {} ({err})", path.display()),
    })?;
    if !canon.starts_with(source_root_canon) {
        return Err(PhotonError::UnsafePath(format!(
            "{label} escapes external D3DMetal source root ({}): {} -> {}",
            source_root_canon.display(),
            path.display(),
            canon.display()
        )));
    }
    Ok(canon)
}

fn dll_stem(dll: &str) -> Result<String> {
    const DLL_SUFFIX: &[u8] = b".dll";
    let stem = if dll.len() >= DLL_SUFFIX.len()
        && dll.as_bytes()[dll.len() - DLL_SUFFIX.len()..].eq_ignore_ascii_case(DLL_SUFFIX)
    {
        &dll[..dll.len() - DLL_SUFFIX.len()]
    } else {
        dll
    };
    let trimmed = stem.trim();
    if trimmed.is_empty() {
        return Err(PhotonError::InvalidEngineBundle(format!(
            "D3DMetal manifest contains DLL with empty stem: '{dll}'"
        )));
    }
    Ok(trimmed.to_string())
}

fn has_ext_ascii_ci(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(expected))
}

struct ResolvedUnixLib {
    so_name: String,
    src_path: PathBuf,
    canon: PathBuf,
}

impl D3dMetalBackend {
    pub(crate) fn new(engine: D3dMetalEngine) -> Self {
        Self { engine }
    }

    fn wine_unix_dir(&self) -> Option<PathBuf> {
        self.engine
            .wine_x64_dir
            .parent()
            .map(|p| p.join("x86_64-unix"))
    }

    fn canonical_source_root(&self) -> Result<PathBuf> {
        fs::canonicalize(&self.engine.source_path).map_err(|err| PhotonError::CommandFailed {
            cmd: format!("d3dmetal:{}", self.engine.id),
            details: format!(
                "external D3DMetal source root not accessible (unmounted?): {} ({err})",
                self.engine.source_path.display()
            ),
        })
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

    /// Resolve `(unix_dir_present, Vec<ResolvedUnixLib>)` identically for both `stamp()` and
    /// `install_to_overlay()`.
    fn resolve_unix_libs(&self) -> Result<(bool, Vec<ResolvedUnixLib>)> {
        let source_root_canon = self.canonical_source_root()?;

        let mut sorted_dlls = self.engine.dll_files.clone();
        sorted_dlls.sort();

        let mut allowed_stems: BTreeMap<String, String> = BTreeMap::new();
        for dll in &sorted_dlls {
            let stem = dll_stem(dll)?;
            allowed_stems.insert(stem.to_ascii_lowercase(), format!("{}.so", stem.to_ascii_lowercase()));
        }

        let mut unix_dir_present = false;
        let mut unix_map: BTreeMap<String, PathBuf> = BTreeMap::new();
        if let Some(dir) = self.wine_unix_dir() {
            match fs::symlink_metadata(&dir) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(PhotonError::UnsafePath(format!(
                            "refusing to read symlinked external x86_64-unix directory: {}",
                            dir.display()
                        )));
                    }
                    if meta.is_dir() {
                        unix_dir_present = true;
                        for entry in fs::read_dir(&dir).map_err(|source| PhotonError::Io {
                            path: dir.clone(),
                            source,
                        })? {
                            let entry = entry.map_err(|source| PhotonError::Io {
                                path: dir.clone(),
                                source,
                            })?;
                            let entry_path = entry.path();
                            if !has_ext_ascii_ci(&entry_path, "so") {
                                continue;
                            }
                            let Some(stem) = entry_path.file_stem().and_then(|s| s.to_str()) else {
                                continue;
                            };
                            let stem_lower = stem.to_ascii_lowercase();
                            if allowed_stems.contains_key(&stem_lower) {
                                unix_map.insert(stem_lower, entry_path);
                            }
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(PhotonError::Io { path: dir, source });
                }
            }
        }

        let mut resolved = Vec::with_capacity(allowed_stems.len());
        for (stem_lower, so_name) in allowed_stems {
            if let Some(src_path) = unix_map.remove(&stem_lower) {
                if !src_path.is_file() {
                    return Err(PhotonError::CommandFailed {
                        cmd: format!("d3dmetal:{}", self.engine.id),
                        details: format!(
                            "missing, non-file, or dangling external unix library: {}",
                            src_path.display()
                        ),
                    });
                }
                let canon = verify_within_source_root(
                    &src_path,
                    &source_root_canon,
                    "external unix library",
                )?;
                resolved.push(ResolvedUnixLib {
                    so_name,
                    src_path,
                    canon,
                });
            } else {
                let shared_dylib = self.engine.external_dir.join("libd3dshared.dylib");
                if !shared_dylib.is_file() {
                    return Err(PhotonError::CommandFailed {
                        cmd: format!("d3dmetal:{}", self.engine.id),
                        details: format!(
                            "missing external libd3dshared.dylib: {}",
                            shared_dylib.display()
                        ),
                    });
                }
                let canon = verify_within_source_root(
                    &shared_dylib,
                    &source_root_canon,
                    "external libd3dshared.dylib",
                )?;
                resolved.push(ResolvedUnixLib {
                    so_name,
                    src_path: shared_dylib,
                    canon,
                });
            }
        }

        Ok((unix_dir_present, resolved))
    }
}

#[cfg(unix)]
fn replace_with_symlink(src: &Path, dst: &Path, backup_existing: bool) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dst) {
        if meta.file_type().is_symlink() {
            if fs::read_link(dst).ok().as_deref() == Some(src) {
                return Ok(());
            }
        } else {
            if backup_existing && meta.is_file() {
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
                let _ = make_writable_no_follow(dst);
            }
        }
    }

    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let label = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("link");
    let tmp_link = unique_staging_path(parent, label);
    std::os::unix::fs::symlink(src, &tmp_link).map_err(|source| PhotonError::Io {
        path: tmp_link.clone(),
        source,
    })?;
    if let Err(source) = fs::rename(&tmp_link, dst) {
        let _ = fs::remove_file(&tmp_link);
        return Err(PhotonError::Io {
            path: dst.to_path_buf(),
            source,
        });
    }
    Ok(())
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
        let source_root_canon = self.canonical_source_root()?;

        let mut lines = vec![
            format!("d3dmetal_id={}", self.engine.id),
            format!("source_path={}", self.engine.source_path.display()),
            format!("external_dir={}", self.engine.external_dir.display()),
            format!("wine_x64_dir={}", self.engine.wine_x64_dir.display()),
        ];

        let shared_path = self.engine.external_dir.join("libd3dshared.dylib");
        let shared_canon =
            verify_within_source_root(&shared_path, &source_root_canon, "external libd3dshared.dylib")?;
        let shared_len = fs::metadata(&shared_canon)
            .map_err(|source| PhotonError::Io {
                path: shared_canon.clone(),
                source,
            })?
            .len();
        lines.push(format!("libd3dshared.dylib={shared_len}"));

        let mut dlls = self.engine.dll_files.clone();
        dlls.sort();
        for dll in dlls {
            let p = self.engine.wine_x64_dir.join(&dll);
            let canon = verify_within_source_root(&p, &source_root_canon, "external DLL")?;
            let len = fs::metadata(&canon)
                .map_err(|source| PhotonError::Io {
                    path: canon.clone(),
                    source,
                })?
                .len();
            lines.push(format!("{dll}={len}"));
        }

        let (unix_dir_present, unix_libs) = self.resolve_unix_libs()?;
        lines.push(format!("x86_64_unix_present={unix_dir_present}"));
        for lib in unix_libs {
            let resolved_len = fs::metadata(&lib.canon)
                .map_err(|source| PhotonError::Io {
                    path: lib.canon.clone(),
                    source,
                })?
                .len();
            let link_or_path = fs::read_link(&lib.src_path).unwrap_or_else(|_| lib.src_path.clone());
            lines.push(format!(
                "unix:{}={resolved_len}|{}|{}",
                lib.so_name,
                link_or_path.display(),
                lib.canon.display()
            ));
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
        let source_root_canon = self.canonical_source_root()?;

        let ext_dst = ensure_no_symlink_components(overlay_wine_root, Path::new("lib/external"))?;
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
            let entry_path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let should_link = name_str.eq_ignore_ascii_case("D3DMetal.framework")
                || name_str.eq_ignore_ascii_case("libd3dshared.dylib")
                || has_ext_ascii_ci(&entry_path, "dylib")
                || has_ext_ascii_ci(&entry_path, "framework");
            if should_link {
                verify_within_source_root(&entry_path, &source_root_canon, "external entry")?;
                replace_with_symlink(&entry_path, &ext_dst.join(&name), false)?;
            }
        }

        let win64_dst =
            ensure_no_symlink_components(overlay_wine_root, Path::new("lib/wine/x86_64-windows"))?;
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
            verify_within_source_root(&src_file, &source_root_canon, "external DLL")?;
            replace_with_symlink(&src_file, &win64_dst.join(dll), true)?;
        }

        // Mount x86_64-unix/*.so symlinks so D3DMetal's builtin PE DLLs can complete __wine_unix_call.
        let unix64_dst =
            ensure_no_symlink_components(overlay_wine_root, Path::new("lib/wine/x86_64-unix"))?;
        fs::create_dir_all(&unix64_dst).map_err(|source| PhotonError::Io {
            path: unix64_dst.clone(),
            source,
        })?;
        let (_, unix_libs) = self.resolve_unix_libs()?;
        for lib in unix_libs {
            replace_with_symlink(&lib.src_path, &unix64_dst.join(lib.so_name), true)?;
        }

        Ok(())
    }

    fn install_to_prefix(&self, prefix_dir: &Path, arch: PrefixArch) -> Result<()> {
        self.ensure_external_available()?;
        let source_root_canon = self.canonical_source_root()?;
        if arch == PrefixArch::Wow64 {
            warn!(
                id = %self.engine.id,
                "D3DMetal primarily targets 64-bit titles; mounting x86_64 DLLs into system32 only"
            );
        }

        let system32 =
            ensure_no_symlink_components(prefix_dir, Path::new("drive_c/windows/system32"))?;
        if !system32.is_dir() {
            return Err(PhotonError::InvalidEngineBundle(format!(
                "required target directory missing: {}",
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
            verify_within_source_root(&src_file, &source_root_canon, "external DLL")?;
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
    use crate::engine::{ENGINE_MANIFEST, EngineKind, write_toml_file};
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
        fs::create_dir_all(overlay.path().join("lib/wine/x86_64-unix")).unwrap();
        fs::write(
            overlay.path().join("lib/wine/x86_64-windows/d3d11.dll"),
            b"orig-overlay-d3d11",
        )
        .unwrap();
        fs::write(
            overlay.path().join("lib/wine/x86_64-unix/d3d12.so"),
            b"orig-overlay-d3d12-so",
        )
        .unwrap();

        // Phase 1: fallback path when x86_64-unix/ is absent links all 3 .so directly to libd3dshared.dylib.
        let stamp_fallback = backend.stamp().unwrap();
        assert!(stamp_fallback.contains("x86_64_unix_present=false"));
        backend.install_to_overlay(overlay.path()).unwrap();
        for so in ["d3d12.so", "d3d11.so", "dxgi.so"] {
            assert_eq!(
                fs::read_link(overlay.path().join("lib/wine/x86_64-unix").join(so)).unwrap(),
                engine.external_dir.join("libd3dshared.dylib")
            );
        }
        assert_eq!(
            fs::read(overlay.path().join("lib/wine/x86_64-unix/d3d12.so.bak")).unwrap(),
            b"orig-overlay-d3d12-so"
        );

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

        // Phase 2: GPTK 3.0 layout with x86_64-unix/ links each *.so directly and updates stamp.
        let unix_src = gptk_tmp.path().join("redist/lib/wine/x86_64-unix");
        fs::create_dir_all(&unix_src).unwrap();
        for so in ["d3d12.so", "d3d11.so", "dxgi.so"] {
            std::os::unix::fs::symlink(
                "../../external/libd3dshared.dylib",
                unix_src.join(so),
            )
            .unwrap();
        }
        let stamp_with_unix = backend.stamp().unwrap();
        assert!(stamp_with_unix.contains("x86_64_unix_present=true"));
        for so in ["d3d12.so", "d3d11.so", "dxgi.so"] {
            assert!(
                stamp_with_unix.contains(&format!("unix:{so}=")),
                "missing unix:{so} in stamp:\n{stamp_with_unix}"
            );
        }
        backend.install_to_overlay(overlay.path()).unwrap();
        for so in ["d3d12.so", "d3d11.so", "dxgi.so"] {
            assert_eq!(
                fs::read_link(overlay.path().join("lib/wine/x86_64-unix").join(so)).unwrap(),
                unix_src.join(so)
            );
            assert_eq!(
                fs::read(overlay.path().join("lib/wine/x86_64-unix").join(so)).unwrap(),
                b"orig-dylib"
            );
        }
        // Existing .bak must STILL contain the original Wine file after switching from fallback to x86_64-unix/.
        assert_eq!(
            fs::read(overlay.path().join("lib/wine/x86_64-unix/d3d12.so.bak")).unwrap(),
            b"orig-overlay-d3d12-so"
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
        let expected_dyld = format!("{}:/usr/lib", engine.external_dir.display());
        assert!(vars.iter().any(|(k, v)| k == "DYLD_FALLBACK_LIBRARY_PATH" && v == &expected_dyld));
        assert!(vars.iter().any(|(k, v)| k == "MTL_HUD_ENABLED" && v == "1"));
    }

    #[cfg(unix)]
    #[test]
    fn d3dmetal_handles_empty_and_partial_unix_dirs_without_hijacking_core_wine_libs() {
        // 1. Empty x86_64-unix/ falls back cleanly to libd3dshared.dylib for all stems.
        let empty_gptk = TempDir::new().unwrap();
        let empty_engine = mock_gptk(empty_gptk.path());
        fs::create_dir_all(empty_gptk.path().join("redist/lib/wine/x86_64-unix")).unwrap();
        let empty_backend = D3dMetalBackend::new(empty_engine.clone());
        let overlay1 = TempDir::new().unwrap();
        empty_backend.install_to_overlay(overlay1.path()).unwrap();
        for so in ["d3d12.so", "d3d11.so", "dxgi.so"] {
            assert_eq!(
                fs::read_link(overlay1.path().join("lib/wine/x86_64-unix").join(so)).unwrap(),
                empty_engine.external_dir.join("libd3dshared.dylib")
            );
        }

        // 2. Partial x86_64-unix/ with d3d12.so, uppercase DXGI.SO, and rogue ntdll.so.
        let partial_gptk = TempDir::new().unwrap();
        let partial_engine = mock_gptk(partial_gptk.path());
        let unix_src = partial_gptk.path().join("redist/lib/wine/x86_64-unix");
        fs::create_dir_all(&unix_src).unwrap();
        fs::write(unix_src.join("d3d12.so"), b"custom-d3d12-so").unwrap();
        fs::write(unix_src.join("DXGI.SO"), b"custom-dxgi-so").unwrap();
        fs::write(unix_src.join("ntdll.so"), b"rogue-ntdll").unwrap();
        let partial_backend = D3dMetalBackend::new(partial_engine.clone());

        let overlay2 = TempDir::new().unwrap();
        let unix_dst = overlay2.path().join("lib/wine/x86_64-unix");
        fs::create_dir_all(&unix_dst).unwrap();
        fs::write(unix_dst.join("ntdll.so"), b"orig-wine-ntdll").unwrap();

        partial_backend.install_to_overlay(overlay2.path()).unwrap();
        assert_eq!(
            fs::read_link(unix_dst.join("d3d12.so")).unwrap(),
            unix_src.join("d3d12.so")
        );
        assert_eq!(
            fs::read_link(unix_dst.join("dxgi.so")).unwrap(),
            unix_src.join("DXGI.SO")
        );
        assert_eq!(
            fs::read_link(unix_dst.join("d3d11.so")).unwrap(),
            partial_engine.external_dir.join("libd3dshared.dylib")
        );
        // Core Wine ntdll.so MUST remain untouched (not replaced with rogue ntdll.so)!
        assert_eq!(fs::read(unix_dst.join("ntdll.so")).unwrap(), b"orig-wine-ntdll");
        assert!(!fs::symlink_metadata(unix_dst.join("ntdll.so")).unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn d3dmetal_stamp_invalidates_and_rebuilds_overlay_on_so_changes() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        let gptk = tmp.path().join("gptk");
        let engine = mock_gptk(&gptk);
        let unix_src = gptk.join("redist/lib/wine/x86_64-unix");
        fs::create_dir_all(&unix_src).unwrap();
        let d3d12_so = unix_src.join("d3d12.so");
        fs::write(&d3d12_so, b"v1").unwrap();
        fs::write(unix_src.join("d3d11.so"), b"d3d11-v1").unwrap();
        fs::write(unix_src.join("dxgi.so"), b"dxgi-v1").unwrap();

        let backend = D3dMetalBackend::new(engine.clone());
        let s1 = backend.stamp().unwrap();

        // Register mock Wine engine with Metal view support.
        let wine_dir = paths.engines_wine_dir().join("sika-mock");
        fs::create_dir_all(wine_dir.join("bin")).unwrap();
        fs::create_dir_all(wine_dir.join("lib/wine/x86_64-windows")).unwrap();
        fs::create_dir_all(wine_dir.join("lib/wine/x86_64-unix")).unwrap();
        fs::write(wine_dir.join("bin/wine"), b"w").unwrap();
        fs::write(wine_dir.join("bin/wineserver"), b"s").unwrap();
        fs::write(wine_dir.join("lib/wine/x86_64-unix/d3d12.so"), b"wine-orig").unwrap();
        let wine = WineEngine {
            id: "sika-mock".to_string(),
            kind: EngineKind::Wine,
            version: "1.0".to_string(),
            root: ".".to_string(),
            wine_bin: "bin/wine".to_string(),
            wineserver_bin: "bin/wineserver".to_string(),
            supports_msync: false,
            supports_esync: false,
            supports_dxmt_metal_view: true,
            supports_wow64: true,
            sha256: None,
        };
        write_toml_file(&wine_dir.join(ENGINE_MANIFEST), &wine).unwrap();

        let rt1 = crate::engine::overlay::ensure_runtime_overlay(&paths, &wine, &backend).unwrap();
        assert_eq!(
            fs::read(rt1.wine_root.join("lib/wine/x86_64-unix/d3d12.so")).unwrap(),
            b"v1"
        );
        assert_eq!(
            fs::read(wine_dir.join("lib/wine/x86_64-unix/d3d12.so")).unwrap(),
            b"wine-orig"
        );

        // Payload size change invalidates stamp and triggers overlay rebuild.
        fs::write(&d3d12_so, b"v2-longer-payload").unwrap();
        let s2 = backend.stamp().unwrap();
        assert_ne!(s1, s2);
        let rt2 = crate::engine::overlay::ensure_runtime_overlay(&paths, &wine, &backend).unwrap();
        assert_eq!(
            fs::read(rt2.wine_root.join("lib/wine/x86_64-unix/d3d12.so")).unwrap(),
            b"v2-longer-payload"
        );

        // Symlink target change also invalidates stamp.
        let alt_so = gptk.join("redist/lib/external/alt.dylib");
        fs::write(&alt_so, b"v2-longer-payload").unwrap();
        fs::remove_file(&d3d12_so).unwrap();
        std::os::unix::fs::symlink(&alt_so, &d3d12_so).unwrap();
        let s3 = backend.stamp().unwrap();
        assert_ne!(s2, s3);
        let rt3 = crate::engine::overlay::ensure_runtime_overlay(&paths, &wine, &backend).unwrap();
        assert_eq!(
            fs::read_link(rt3.wine_root.join("lib/wine/x86_64-unix/d3d12.so")).unwrap(),
            d3d12_so
        );
        assert_eq!(
            fs::read(wine_dir.join("lib/wine/x86_64-unix/d3d12.so")).unwrap(),
            b"wine-orig"
        );
    }

    #[cfg(unix)]
    #[test]
    fn d3dmetal_rejects_unsafe_symlinks_dangling_targets_directories_and_empty_stems() {
        let gptk_tmp = TempDir::new().unwrap();
        let engine = mock_gptk(gptk_tmp.path());
        let backend = D3dMetalBackend::new(engine.clone());
        let outside = TempDir::new().unwrap();
        let outside_file = outside.path().join("outside.so");
        fs::write(&outside_file, b"outside").unwrap();

        // Symlinked leaf dirs rejected with UnsafePath without touching outside dir.
        for rel in ["lib/external", "lib/wine/x86_64-windows", "lib/wine/x86_64-unix"] {
            let ov = TempDir::new().unwrap();
            let leaf = ov.path().join(rel);
            fs::create_dir_all(leaf.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(outside.path(), &leaf).unwrap();
            let err = backend.install_to_overlay(ov.path()).unwrap_err();
            assert!(matches!(err, PhotonError::UnsafePath(_)), "{rel}: {err}");
        }

        // Symlinked ancestor dirs rejected with UnsafePath.
        let ov_anc = TempDir::new().unwrap();
        fs::create_dir_all(ov_anc.path().join("lib")).unwrap();
        std::os::unix::fs::symlink(outside.path(), ov_anc.path().join("lib/wine")).unwrap();
        assert!(matches!(
            backend.install_to_overlay(ov_anc.path()),
            Err(PhotonError::UnsafePath(_))
        ));

        let pfx_leaf = TempDir::new().unwrap();
        fs::create_dir_all(pfx_leaf.path().join("drive_c/windows")).unwrap();
        std::os::unix::fs::symlink(outside.path(), pfx_leaf.path().join("drive_c/windows/system32")).unwrap();
        assert!(matches!(
            backend.install_to_prefix(pfx_leaf.path(), PrefixArch::Win64),
            Err(PhotonError::UnsafePath(_))
        ));

        let pfx_anc = TempDir::new().unwrap();
        fs::create_dir_all(pfx_anc.path().join("drive_c")).unwrap();
        std::os::unix::fs::symlink(outside.path(), pfx_anc.path().join("drive_c/windows")).unwrap();
        assert!(matches!(
            backend.install_to_prefix(pfx_anc.path(), PrefixArch::Win64),
            Err(PhotonError::UnsafePath(_))
        ));

        // Symlinked source x86_64-unix dir -> UnsafePath.
        let unix_link_gptk = TempDir::new().unwrap();
        let unix_link_eng = mock_gptk(unix_link_gptk.path());
        std::os::unix::fs::symlink(
            outside.path(),
            unix_link_gptk.path().join("redist/lib/wine/x86_64-unix"),
        )
        .unwrap();
        assert!(matches!(
            D3dMetalBackend::new(unix_link_eng).stamp(),
            Err(PhotonError::UnsafePath(_))
        ));

        // Escaping .so symlink pointing outside source_path -> UnsafePath.
        let esc_gptk = TempDir::new().unwrap();
        let esc_eng = mock_gptk(esc_gptk.path());
        let esc_unix = esc_gptk.path().join("redist/lib/wine/x86_64-unix");
        fs::create_dir_all(&esc_unix).unwrap();
        std::os::unix::fs::symlink(&outside_file, esc_unix.join("d3d12.so")).unwrap();
        assert!(matches!(
            D3dMetalBackend::new(esc_eng).stamp(),
            Err(PhotonError::UnsafePath(_))
        ));

        // Dangling .so symlink -> CommandFailed in both stamp() and install_to_overlay().
        let dang_gptk = TempDir::new().unwrap();
        let dang_eng = mock_gptk(dang_gptk.path());
        let dang_unix = dang_gptk.path().join("redist/lib/wine/x86_64-unix");
        fs::create_dir_all(&dang_unix).unwrap();
        std::os::unix::fs::symlink("missing.dylib", dang_unix.join("d3d12.so")).unwrap();
        let dang_backend = D3dMetalBackend::new(dang_eng);
        assert!(matches!(dang_backend.stamp(), Err(PhotonError::CommandFailed { .. })));
        let ov_dang = TempDir::new().unwrap();
        assert!(matches!(
            dang_backend.install_to_overlay(ov_dang.path()),
            Err(PhotonError::CommandFailed { .. })
        ));

        // Directory named d3d12.so/ -> CommandFailed.
        let dir_gptk = TempDir::new().unwrap();
        let dir_eng = mock_gptk(dir_gptk.path());
        fs::create_dir_all(dir_gptk.path().join("redist/lib/wine/x86_64-unix/d3d12.so")).unwrap();
        assert!(matches!(
            D3dMetalBackend::new(dir_eng).stamp(),
            Err(PhotonError::CommandFailed { .. })
        ));

        // Missing libd3dshared.dylib on fallback & missing external DLL -> CommandFailed.
        let no_shared_gptk = TempDir::new().unwrap();
        let no_shared_eng = mock_gptk(no_shared_gptk.path());
        fs::remove_file(no_shared_eng.external_dir.join("libd3dshared.dylib")).unwrap();
        assert!(matches!(
            D3dMetalBackend::new(no_shared_eng).stamp(),
            Err(PhotonError::CommandFailed { .. })
        ));
        let no_dll_gptk = TempDir::new().unwrap();
        let no_dll_eng = mock_gptk(no_dll_gptk.path());
        fs::remove_file(no_dll_eng.wine_x64_dir.join("dxgi.dll")).unwrap();
        assert!(matches!(
            D3dMetalBackend::new(no_dll_eng).stamp(),
            Err(PhotonError::CommandFailed { .. })
        ));

        // Existing directory at dst with backup_existing = true succeeds without EISDIR.
        let ov_dir = TempDir::new().unwrap();
        let target_dir = ov_dir.path().join("some-dir");
        fs::create_dir_all(&target_dir).unwrap();
        replace_with_symlink(&outside_file, &target_dir, true).unwrap();
        assert_eq!(fs::read_link(&target_dir).unwrap(), outside_file);

        // Empty DLL stem (".dll") rejected with InvalidEngineBundle.
        assert!(matches!(dll_stem(".dll"), Err(PhotonError::InvalidEngineBundle(_))));
        assert!(matches!(dll_stem("  .DLL"), Err(PhotonError::InvalidEngineBundle(_))));
        assert_eq!(dll_stem("DXGI.DLL").unwrap(), "DXGI");
    }
}
