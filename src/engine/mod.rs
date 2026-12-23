pub mod overlay;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;

pub const ENGINE_MANIFEST: &str = "engine.toml";

pub const DXMT_REQUIRED_MACDRV_SYMBOLS: [&[u8]; 4] = [
    b"macdrv_functions",
    b"macdrv_view_create_metal_view",
    b"macdrv_view_get_metal_layer",
    b"macdrv_view_release_metal_view",
];

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    Wine,
    Dxmt,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wine => "wine",
            Self::Dxmt => "dxmt",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WineEngine {
    pub id: String,
    pub kind: EngineKind,
    pub version: String,
    /// Relative path from `engines/wine/<id>/` to the Wine root containing `bin/wine`.
    pub root: String,
    /// Relative path from `root` to `wine` executable.
    pub wine_bin: String,
    /// Relative path from `root` to `wineserver` executable.
    pub wineserver_bin: String,
    pub supports_msync: bool,
    pub supports_esync: bool,
    pub supports_dxmt_metal_view: bool,
    pub supports_wow64: bool,
}

impl WineEngine {
    pub fn engine_dir(&self, paths: &PhotonPaths) -> PathBuf {
        paths.engines_wine_dir().join(&self.id)
    }

    pub fn root_path(&self, paths: &PhotonPaths) -> PathBuf {
        join_rel(&self.engine_dir(paths), &self.root)
    }

    pub fn wine_bin_path(&self, paths: &PhotonPaths) -> PathBuf {
        self.root_path(paths).join(&self.wine_bin)
    }

    pub fn wineserver_bin_path(&self, paths: &PhotonPaths) -> PathBuf {
        self.root_path(paths).join(&self.wineserver_bin)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DxmtEngine {
    pub id: String,
    pub kind: EngineKind,
    pub version: String,
    /// Relative path from `engines/dxmt/<id>/` to the DXMT root containing `x86_64-unix` / `x86_64-windows`.
    pub root: String,
    pub supports_64bit: bool,
    pub supports_32bit: bool,
}

impl DxmtEngine {
    pub fn engine_dir(&self, paths: &PhotonPaths) -> PathBuf {
        paths.engines_dxmt_dir().join(&self.id)
    }

    pub fn root_path(&self, paths: &PhotonPaths) -> PathBuf {
        join_rel(&self.engine_dir(paths), &self.root)
    }
}

pub fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed == "." {
        base.to_path_buf()
    } else {
        base.join(trimmed)
    }
}

/// Shared safe identifier validator for both game IDs and engine IDs.
pub fn validate_id(id: &str) -> bool {
    let valid_len = !id.is_empty() && id.len() <= 64;
    let valid_chars = id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    let safe_dots = !id.starts_with('.') && !id.contains("..");
    valid_len && valid_chars && safe_dots
}

pub fn validate_engine_id(id: &str) -> Result<()> {
    if validate_id(id) {
        Ok(())
    } else {
        Err(PhotonError::InvalidEngineId(id.to_string()))
    }
}

/// APFS Copy-on-Write clone using `/bin/cp -c -P -R` (NEVER `-r`, which follows symlinks
/// like `dosdevices/z: -> /` on macOS!). Falls back to `/bin/cp -P -R` if `cp -c` fails.
pub fn cow_clone_dir(src: &Path, dst: &Path) -> Result<()> {
    let cow = Command::new("/bin/cp")
        .args(["-c", "-P", "-R"])
        .arg(src)
        .arg(dst)
        .output()
        .map_err(|source| PhotonError::Io {
            path: src.to_path_buf(),
            source,
        })?;

    if cow.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&cow.stderr).trim().to_string();
    warn!(
        src = %src.display(),
        dst = %dst.display(),
        err = %stderr,
        "APFS CoW clone (cp -c -P -R) failed; falling back to cp -P -R"
    );

    if dst.exists() {
        let _ = fs::remove_dir_all(dst);
    }

    let fallback = Command::new("/bin/cp")
        .args(["-P", "-R"])
        .arg(src)
        .arg(dst)
        .output()
        .map_err(|source| PhotonError::Io {
            path: src.to_path_buf(),
            source,
        })?;

    if !fallback.status.success() {
        let fb_err = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
        return Err(PhotonError::CommandFailed {
            cmd: format!("/bin/cp -P -R {} {}", src.display(), dst.display()),
            details: if fb_err.is_empty() {
                format!("exit status {}", fallback.status)
            } else {
                fb_err
            },
        });
    }

    Ok(())
}

/// Remove `com.apple.quarantine` recursively on macOS, ignoring harmless missing-xattr errors.
#[cfg(target_os = "macos")]
pub fn strip_quarantine(path: &Path) {
    let _ = Command::new("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(path)
        .output();
}

#[cfg(not(target_os = "macos"))]
pub fn strip_quarantine(_path: &Path) {}

/// Recursively add owner write permission (`u+w`) without following symlinks.
///
/// Uses `fs::symlink_metadata` so links such as `dosdevices/z: -> /` are always skipped.
pub fn make_writable_no_follow(root: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(root).map_err(|source| PhotonError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        let needed = if meta.is_dir() { 0o700 } else { 0o200 };
        if mode & needed != needed {
            let mut perms = meta.permissions();
            perms.set_mode(mode | needed);
            fs::set_permissions(root, perms).map_err(|source| PhotonError::Io {
                path: root.to_path_buf(),
                source,
            })?;
        }
    }

    if meta.is_dir() {
        let entries = fs::read_dir(root).map_err(|source| PhotonError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| PhotonError::Io {
                path: root.to_path_buf(),
                source,
            })?;
            make_writable_no_follow(&entry.path())?;
        }
    }

    Ok(())
}

/// Discover the relative path of `WINE_ROOT` inside `engine_dir`.
///
/// Supports:
/// - `<dir>/bin/wine`
/// - `<dir>/wswine.bundle/bin/wine`
/// - `<dir>/Contents/Resources/wine/bin/wine`
/// - `<dir>/*.app/Contents/Resources/wine/bin/wine`
pub fn discover_wine_root(engine_dir: &Path) -> Result<String> {
    let direct_candidates = [
        ".",
        "wswine.bundle",
        "Contents/Resources/wine",
    ];

    for rel in direct_candidates {
        if join_rel(engine_dir, rel).join("bin/wine").is_file() {
            return Ok(rel.to_string());
        }
    }

    if let Ok(entries) = fs::read_dir(engine_dir) {
        let mut apps: Vec<PathBuf> = entries
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            })
            .collect();
        apps.sort();

        for app in apps {
            let candidate = app.join("Contents/Resources/wine/bin/wine");
            if candidate.is_file()
                && let Ok(rel) = app
                    .join("Contents/Resources/wine")
                    .strip_prefix(engine_dir)
            {
                return Ok(rel.to_string_lossy().to_string());
            }
        }
    }

    Err(PhotonError::InvalidRecipe(format!(
        "could not locate bin/wine inside {}",
        engine_dir.display()
    )))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WineCapabilities {
    pub supports_msync: bool,
    pub supports_esync: bool,
    pub supports_dxmt_metal_view: bool,
    pub supports_wow64: bool,
}

/// Probe Wine capabilities directly from binary bytes (binary-safe, sandbox-safe).
pub fn probe_wine_capabilities(wine_root: &Path) -> WineCapabilities {
    let ntdll = fs::read(wine_root.join("lib/wine/x86_64-unix/ntdll.so")).unwrap_or_default();
    let wineserver = fs::read(wine_root.join("bin/wineserver")).unwrap_or_default();
    let winemac = fs::read(wine_root.join("lib/wine/x86_64-unix/winemac.so")).unwrap_or_default();

    let msync_needles: [&[u8]; 3] = [b"WINEMSYNC", b"msync_init", b"msync: up and running"];
    let supports_msync = msync_needles
        .iter()
        .any(|n| contains_bytes(&ntdll, n) || contains_bytes(&wineserver, n));

    let supports_esync =
        contains_bytes(&ntdll, b"WINEESYNC") || contains_bytes(&wineserver, b"WINEESYNC");

    let supports_dxmt_metal_view = DXMT_REQUIRED_MACDRV_SYMBOLS
        .iter()
        .all(|sym| contains_bytes(&winemac, sym));

    let supports_wow64 = wine_root.join("lib/wine/i386-windows").is_dir();

    WineCapabilities {
        supports_msync,
        supports_esync,
        supports_dxmt_metal_view,
        supports_wow64,
    }
}

fn discover_dxmt_root(engine_dir: &Path) -> Result<String> {
    if engine_dir.join("x86_64-unix").is_dir() && engine_dir.join("x86_64-windows").is_dir() {
        return Ok(".".to_string());
    }

    if let Ok(entries) = fs::read_dir(engine_dir) {
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            if dir.join("x86_64-unix").is_dir() && dir.join("x86_64-windows").is_dir()
                && let Ok(rel) = dir.strip_prefix(engine_dir)
            {
                return Ok(rel.to_string_lossy().to_string());
            }
        }
    }

    Err(PhotonError::InvalidRecipe(format!(
        "could not locate DXMT x86_64-unix/x86_64-windows inside {}",
        engine_dir.display()
    )))
}

fn read_wine_version(wine_root: &Path, fallback: &str) -> String {
    let version_file = wine_root.join("version");
    if let Ok(content) = fs::read_to_string(version_file) {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    fallback.to_string()
}

pub fn register_wine(paths: &PhotonPaths, id: &str, source_path: &Path) -> Result<WineEngine> {
    validate_engine_id(id)?;
    paths.ensure_dirs()?;

    let dst = paths.engines_wine_dir().join(id);
    if dst.exists() {
        return Err(PhotonError::EngineAlreadyExists {
            kind: "wine".to_string(),
            id: id.to_string(),
        });
    }

    if !source_path.is_dir() {
        return Err(PhotonError::Io {
            path: source_path.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "source directory not found"),
        });
    }

    cow_clone_dir(source_path, &dst)?;
    strip_quarantine(&dst);

    let root = match discover_wine_root(&dst) {
        Ok(r) => r,
        Err(err) => {
            let _ = fs::remove_dir_all(&dst);
            return Err(err);
        }
    };

    let wine_root = join_rel(&dst, &root);
    let caps = probe_wine_capabilities(&wine_root);
    let engine = WineEngine {
        id: id.to_string(),
        kind: EngineKind::Wine,
        version: read_wine_version(&wine_root, id),
        root,
        wine_bin: "bin/wine".to_string(),
        wineserver_bin: "bin/wineserver".to_string(),
        supports_msync: caps.supports_msync,
        supports_esync: caps.supports_esync,
        supports_dxmt_metal_view: caps.supports_dxmt_metal_view,
        supports_wow64: caps.supports_wow64,
    };

    write_toml_file(&dst.join(ENGINE_MANIFEST), &engine)?;
    Ok(engine)
}

pub fn register_dxmt(paths: &PhotonPaths, id: &str, source_path: &Path) -> Result<DxmtEngine> {
    validate_engine_id(id)?;
    paths.ensure_dirs()?;

    let dst = paths.engines_dxmt_dir().join(id);
    if dst.exists() {
        return Err(PhotonError::EngineAlreadyExists {
            kind: "dxmt".to_string(),
            id: id.to_string(),
        });
    }

    if !source_path.is_dir() {
        return Err(PhotonError::Io {
            path: source_path.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "source directory not found"),
        });
    }

    cow_clone_dir(source_path, &dst)?;
    strip_quarantine(&dst);

    let root = match discover_dxmt_root(&dst) {
        Ok(r) => r,
        Err(err) => {
            let _ = fs::remove_dir_all(&dst);
            return Err(err);
        }
    };

    let dxmt_root = join_rel(&dst, &root);
    let engine = DxmtEngine {
        id: id.to_string(),
        kind: EngineKind::Dxmt,
        version: id.to_string(),
        root,
        supports_64bit: dxmt_root.join("x86_64-windows").is_dir()
            && dxmt_root.join("x86_64-unix").is_dir(),
        supports_32bit: dxmt_root.join("i386-windows").is_dir(),
    };

    write_toml_file(&dst.join(ENGINE_MANIFEST), &engine)?;
    Ok(engine)
}

pub fn load_wine_engine(paths: &PhotonPaths, id: &str) -> Result<WineEngine> {
    validate_engine_id(id)?;
    let manifest = paths.engines_wine_dir().join(id).join(ENGINE_MANIFEST);
    if !manifest.is_file() {
        return Err(PhotonError::EngineNotFound {
            kind: "wine".to_string(),
            id: id.to_string(),
        });
    }
    read_toml_file(&manifest)
}

pub fn load_dxmt_engine(paths: &PhotonPaths, id: &str) -> Result<DxmtEngine> {
    validate_engine_id(id)?;
    let manifest = paths.engines_dxmt_dir().join(id).join(ENGINE_MANIFEST);
    if !manifest.is_file() {
        return Err(PhotonError::EngineNotFound {
            kind: "dxmt".to_string(),
            id: id.to_string(),
        });
    }
    read_toml_file(&manifest)
}

pub fn list_wine_engines(paths: &PhotonPaths) -> Result<Vec<WineEngine>> {
    list_engines_in(&paths.engines_wine_dir())
}

pub fn list_dxmt_engines(paths: &PhotonPaths) -> Result<Vec<DxmtEngine>> {
    list_engines_in(&paths.engines_dxmt_dir())
}

fn list_engines_in<T: for<'de> Deserialize<'de>>(dir: &Path) -> Result<Vec<T>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut manifests = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| PhotonError::Io {
        path: dir.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| PhotonError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let manifest = entry.path().join(ENGINE_MANIFEST);
        if manifest.is_file() {
            manifests.push(manifest);
        }
    }
    manifests.sort();

    let mut items = Vec::with_capacity(manifests.len());
    for manifest in manifests {
        items.push(read_toml_file(&manifest)?);
    }
    Ok(items)
}

pub fn write_toml_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let encoded = toml::to_string_pretty(value)
        .map_err(|e| PhotonError::InvalidRecipe(format!("toml serialize failed: {e}")))?;
    fs::write(path, encoded).map_err(|source| PhotonError::Io {
        path: path.to_path_buf(),
        source,
    })
}

pub fn read_toml_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let content = fs::read_to_string(path).map_err(|source| PhotonError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&content)
        .map_err(|e| PhotonError::InvalidRecipe(format!("{}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, bytes).expect("write file");
    }

    #[test]
    fn probes_wine_capabilities_accurately() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();

        write_file(
            &root.join("lib/wine/x86_64-unix/ntdll.so"),
            b"\0WINEMSYNC\0WINEESYNC\0",
        );
        write_file(
            &root.join("lib/wine/x86_64-unix/winemac.so"),
            b"macdrv_functions\0macdrv_view_create_metal_view\0macdrv_view_get_metal_layer\0macdrv_view_release_metal_view",
        );
        fs::create_dir_all(root.join("lib/wine/i386-windows")).expect("mkdir i386");

        let caps = probe_wine_capabilities(root);
        assert!(caps.supports_msync);
        assert!(caps.supports_esync);
        assert!(caps.supports_dxmt_metal_view);
        assert!(caps.supports_wow64);

        // Missing 1 of the 4 macdrv symbols must report false.
        write_file(
            &root.join("lib/wine/x86_64-unix/winemac.so"),
            b"macdrv_functions\0macdrv_view_create_metal_view\0macdrv_view_get_metal_layer",
        );
        let caps_missing = probe_wine_capabilities(root);
        assert!(!caps_missing.supports_dxmt_metal_view);
    }

    #[test]
    fn discovers_supported_wine_root_layouts() {
        let direct = TempDir::new().expect("tempdir");
        write_file(&direct.path().join("bin/wine"), b"");
        assert_eq!(discover_wine_root(direct.path()).unwrap(), ".");

        let bundle = TempDir::new().expect("tempdir");
        write_file(&bundle.path().join("wswine.bundle/bin/wine"), b"");
        assert_eq!(discover_wine_root(bundle.path()).unwrap(), "wswine.bundle");

        let app = TempDir::new().expect("tempdir");
        write_file(
            &app.path().join("Wine Staging.app/Contents/Resources/wine/bin/wine"),
            b"",
        );
        assert_eq!(
            discover_wine_root(app.path()).unwrap(),
            "Wine Staging.app/Contents/Resources/wine"
        );
    }

    #[test]
    fn register_and_list_wine_and_dxmt_round_trip() {
        let home = TempDir::new().expect("home");
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None)
            .expect("resolve paths");

        let wine_src = TempDir::new().expect("wine src");
        write_file(&wine_src.path().join("bin/wine"), b"wine");
        write_file(&wine_src.path().join("bin/wineserver"), b"msync_init");
        write_file(
            &wine_src.path().join("lib/wine/x86_64-unix/winemac.so"),
            b"macdrv_functions macdrv_view_create_metal_view macdrv_view_get_metal_layer macdrv_view_release_metal_view",
        );

        let registered = register_wine(&paths, "test-wine", wine_src.path()).expect("register wine");
        assert!(registered.supports_msync);
        assert!(!registered.supports_esync);
        assert!(registered.supports_dxmt_metal_view);

        let loaded = load_wine_engine(&paths, "test-wine").expect("load wine");
        assert_eq!(loaded, registered);
        assert_eq!(list_wine_engines(&paths).unwrap().len(), 1);

        let dup = register_wine(&paths, "test-wine", wine_src.path());
        assert!(matches!(dup, Err(PhotonError::EngineAlreadyExists { .. })));

        let dxmt_src = TempDir::new().expect("dxmt src");
        write_file(&dxmt_src.path().join("x86_64-unix/winemetal.so"), b"so");
        write_file(&dxmt_src.path().join("x86_64-windows/d3d11.dll"), b"dll");
        write_file(&dxmt_src.path().join("i386-windows/d3d11.dll"), b"dll32");

        let dxmt = register_dxmt(&paths, "v0.81", dxmt_src.path()).expect("register dxmt");
        assert!(dxmt.supports_64bit);
        assert!(dxmt.supports_32bit);
        assert_eq!(load_dxmt_engine(&paths, "v0.81").unwrap(), dxmt);
        assert_eq!(list_dxmt_engines(&paths).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn cow_clone_and_make_writable_preserve_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().expect("tempdir");
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        write_file(&src.join("readonly.txt"), b"hello");
        std::os::unix::fs::symlink(Path::new("/"), src.join("z:")).expect("symlink");

        let mut perms = fs::metadata(src.join("readonly.txt")).unwrap().permissions();
        perms.set_mode(0o444);
        fs::set_permissions(src.join("readonly.txt"), perms).unwrap();

        cow_clone_dir(&src, &dst).expect("cow clone");
        assert!(
            fs::symlink_metadata(dst.join("z:"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        make_writable_no_follow(&dst).expect("make writable");
        let mode = fs::metadata(dst.join("readonly.txt")).unwrap().permissions().mode();
        assert_ne!(mode & 0o200, 0);
        assert!(
            fs::symlink_metadata(dst.join("z:"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}
