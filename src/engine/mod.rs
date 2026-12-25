pub(crate) mod catalog;
pub(crate) mod download;
pub(crate) mod overlay;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::{PhotonError, Result};
use crate::paths::{PhotonPaths, absolutize_if_relative};
use crate::recipe::validate_id;

pub(crate) const ENGINE_MANIFEST: &str = "engine.toml";

const KNOWN_D3DMETAL_DLLS: [&str; 7] = [
    "d3d12.dll",
    "d3d11.dll",
    "d3d10.dll",
    "d3d10core.dll",
    "dxgi.dll",
    "nvapi64.dll",
    "atidxx64.dll",
];

pub(crate) const DXMT_REQUIRED_MACDRV_SYMBOLS: [&str; 4] = [
    "macdrv_functions",
    "macdrv_view_create_metal_view",
    "macdrv_view_get_metal_layer",
    "macdrv_view_release_metal_view",
];

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EngineKind {
    Wine,
    Dxmt,
    D3dmetal,
}

impl EngineKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Wine => "wine",
            Self::Dxmt => "dxmt",
            Self::D3dmetal => "d3dmetal",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct WineEngine {
    pub(crate) id: String,
    pub(crate) kind: EngineKind,
    pub(crate) version: String,
    /// Relative path from `engines/wine/<id>/` to the Wine root containing `bin/wine`.
    pub(crate) root: String,
    /// Relative path from `root` to `wine` executable.
    pub(crate) wine_bin: String,
    /// Relative path from `root` to `wineserver` executable.
    pub(crate) wineserver_bin: String,
    pub(crate) supports_msync: bool,
    pub(crate) supports_esync: bool,
    pub(crate) supports_dxmt_metal_view: bool,
    pub(crate) supports_wow64: bool,
    #[serde(default)]
    pub(crate) sha256: Option<String>,
}

impl WineEngine {
    pub(crate) fn engine_dir(&self, paths: &PhotonPaths) -> PathBuf {
        paths.engines_wine_dir().join(&self.id)
    }

    pub(crate) fn root_path(&self, paths: &PhotonPaths) -> PathBuf {
        join_rel(&self.engine_dir(paths), &self.root)
    }

    pub(crate) fn wine_bin_path(&self, paths: &PhotonPaths) -> PathBuf {
        self.root_path(paths).join(&self.wine_bin)
    }

    pub(crate) fn wineserver_bin_path(&self, paths: &PhotonPaths) -> PathBuf {
        self.root_path(paths).join(&self.wineserver_bin)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct DxmtEngine {
    pub(crate) id: String,
    pub(crate) kind: EngineKind,
    pub(crate) version: String,
    /// Relative path from `engines/dxmt/<id>/` to the DXMT root containing `x86_64-unix` / `x86_64-windows`.
    pub(crate) root: String,
    pub(crate) supports_64bit: bool,
    pub(crate) supports_32bit: bool,
    #[serde(default)]
    pub(crate) sha256: Option<String>,
}

impl DxmtEngine {
    pub(crate) fn engine_dir(&self, paths: &PhotonPaths) -> PathBuf {
        paths.engines_dxmt_dir().join(&self.id)
    }

    pub(crate) fn root_path(&self, paths: &PhotonPaths) -> PathBuf {
        join_rel(&self.engine_dir(paths), &self.root)
    }
}

/// Externally mounted D3DMetal (GPTK) reference metadata.
/// Photon stores ONLY this manifest — never copies or redistributes Apple binaries.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct D3dMetalEngine {
    pub(crate) id: String,
    pub(crate) kind: EngineKind,
    pub(crate) version: String,
    pub(crate) source_path: PathBuf,
    pub(crate) external_dir: PathBuf,
    pub(crate) wine_x64_dir: PathBuf,
    pub(crate) dll_files: Vec<String>,
}

impl D3dMetalEngine {
    #[cfg(test)]
    fn engine_dir(&self, paths: &PhotonPaths) -> PathBuf {
        paths.engines_d3dmetal_dir().join(&self.id)
    }

    pub(crate) fn external_available(&self) -> bool {
        self.external_dir.join("D3DMetal.framework").is_dir()
            && self.external_dir.join("libd3dshared.dylib").is_file()
            && self.wine_x64_dir.is_dir()
    }
}

pub(crate) fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed == "." {
        base.to_path_buf()
    } else {
        base.join(trimmed)
    }
}

pub(crate) fn validate_engine_id(id: &str) -> Result<()> {
    if validate_id(id) {
        Ok(())
    } else {
        Err(PhotonError::InvalidEngineId(id.to_string()))
    }
}

/// Generate a collision-free staging path within `parent` using PID + monotonic counter.
pub(crate) fn unique_staging_path(parent: &Path, label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    parent.join(format!(".{label}.staging-{pid}-{seq}"))
}

/// APFS Copy-on-Write clone using `/bin/cp -c -P -R` (NEVER `-r`, which follows symlinks
/// like `dosdevices/z: -> /` on macOS!). Falls back to `/bin/cp -P -R` if `cp -c` fails.
pub(crate) fn cow_clone_dir(src: &Path, dst: &Path) -> Result<()> {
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

    if dst.exists() || fs::symlink_metadata(dst).is_ok() {
        remove_dir_force(dst)?;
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
        if dst.exists() || fs::symlink_metadata(dst).is_ok() {
            let _ = remove_dir_force(dst);
        }
        return Err(PhotonError::CommandFailed {
            cmd: format!("/bin/cp -P -R {} {}", src.display(), dst.display()),
            details: if fb_err.is_empty() {
                format!("{}", fallback.status)
            } else {
                fb_err
            },
        });
    }

    Ok(())
}

/// Remove `com.apple.quarantine` recursively on macOS without following symlinks (`-drs`),
/// ignoring harmless missing-xattr errors.
#[cfg(target_os = "macos")]
pub(crate) fn strip_quarantine(path: &Path) {
    let _ = Command::new("/usr/bin/xattr")
        .args(["-drs", "com.apple.quarantine"])
        .arg(path)
        .output();
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn strip_quarantine(_path: &Path) {}

/// Recursively add owner write permission (`u+w`) without following symlinks.
///
/// Uses `fs::symlink_metadata` so links such as `dosdevices/z: -> /` are always skipped.
pub(crate) fn make_writable_no_follow(root: &Path) -> Result<()> {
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

/// Recursively strip write bits (preserving read/exec bits) without following symlinks.
pub(crate) fn set_readonly_no_follow(root: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(root).map_err(|source| PhotonError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Ok(());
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
            set_readonly_no_follow(&entry.path())?;
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        let readonly_mode = mode & !0o222;
        if readonly_mode != mode {
            let mut perms = meta.permissions();
            perms.set_mode(readonly_mode);
            fs::set_permissions(root, perms).map_err(|source| PhotonError::Io {
                path: root.to_path_buf(),
                source,
            })?;
        }
    }

    Ok(())
}

/// Force-remove a directory tree (restoring owner write bits first without following symlinks).
pub(crate) fn remove_dir_force(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|source| PhotonError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() || meta.is_file() {
        return fs::remove_file(path).map_err(|source| PhotonError::Io {
            path: path.to_path_buf(),
            source,
        });
    }

    make_writable_no_follow(path)?;
    fs::remove_dir_all(path).map_err(|source| PhotonError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Discover the relative path of `WINE_ROOT` inside `engine_dir`.
///
/// Supports:
/// - `<dir>/bin/wine`
/// - `<dir>/wswine.bundle/bin/wine`
/// - `<dir>/Contents/Resources/wine/bin/wine`
/// - `<dir>/*.app/Contents/Resources/wine/bin/wine`
fn discover_wine_root(engine_dir: &Path) -> Result<String> {
    let direct_candidates = [".", "wswine.bundle", "Contents/Resources/wine"];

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

    Err(PhotonError::InvalidEngineBundle(format!(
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

/// Parse symbol names from `nm` output (`<addr> <type> <name>` or `<type> <name>`).
/// Strips a single leading `_` (Mach-O C symbol prefix).
fn parse_nm_symbols(output: &str) -> HashSet<String> {
    let mut symbols = HashSet::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() || line.ends_with(':') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let first = match parts.next() {
            Some(s) => s,
            None => continue,
        };
        let second = match parts.next() {
            Some(s) => s,
            None => continue,
        };
        // Format is either `<addr> <type> <name>` or `U <name>` / `<type> <name>`.
        // Skip undefined (`U`/`u`) symbols so imported references never count as exported.
        let sym = if let Some(third) = parts.next() {
            if second.len() == 1 && !second.eq_ignore_ascii_case("u") {
                third
            } else {
                continue;
            }
        } else if first.len() == 1 && !first.eq_ignore_ascii_case("u") {
            second
        } else {
            continue;
        };

        let normalized = sym.strip_prefix('_').unwrap_or(sym);
        if !normalized.is_empty() {
            symbols.insert(normalized.to_string());
        }
    }
    symbols
}

enum BinaryProbe {
    MachOSymbols(HashSet<String>),
    RawBytes(Vec<u8>),
    Missing,
}

fn probe_binary(path: &Path) -> BinaryProbe {
    if !path.is_file() {
        warn!(path = %path.display(), "expected Wine binary not found during capability probe");
        return BinaryProbe::Missing;
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("/usr/bin/nm").args(["-gU"]).arg(path).output()
            && out.status.success()
        {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut syms = parse_nm_symbols(&stdout);
            if let Ok(all_out) = Command::new("/usr/bin/nm").arg(path).output()
                && all_out.status.success()
            {
                syms.extend(parse_nm_symbols(&String::from_utf8_lossy(&all_out.stdout)));
            }
            return BinaryProbe::MachOSymbols(syms);
        }
    }

    match fs::read(path) {
        Ok(bytes) => BinaryProbe::RawBytes(bytes),
        Err(err) => {
            warn!(path = %path.display(), error = %err, "failed to read Wine binary during capability probe");
            BinaryProbe::Missing
        }
    }
}

fn probe_has_symbol(probe: &BinaryProbe, symbol: &str) -> bool {
    match probe {
        BinaryProbe::MachOSymbols(syms) => syms.contains(symbol),
        BinaryProbe::RawBytes(bytes) => contains_bytes(bytes, symbol.as_bytes()),
        BinaryProbe::Missing => false,
    }
}

fn probe_has_string_marker(path: &Path, probe: &BinaryProbe, markers: &[&[u8]]) -> bool {
    match probe {
        BinaryProbe::RawBytes(bytes) => markers.iter().any(|m| contains_bytes(bytes, m)),
        BinaryProbe::MachOSymbols(syms) => {
            // Check exact symbol match first; for env var strings like WINEMSYNC/WINEESYNC,
            // inspect binary bytes directly since string literals are not in the nm symbol table.
            if markers.iter().any(|m| {
                let s = String::from_utf8_lossy(m);
                syms.contains(s.as_ref())
            }) {
                return true;
            }
            match fs::read(path) {
                Ok(bytes) => markers.iter().any(|m| contains_bytes(&bytes, m)),
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "failed to read binary for marker check");
                    false
                }
            }
        }
        BinaryProbe::Missing => false,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WineCapabilities {
    supports_msync: bool,
    supports_esync: bool,
    supports_dxmt_metal_view: bool,
    supports_wow64: bool,
}

/// Probe Wine capabilities using Mach-O `nm` symbol table inspection (with non-Mach-O byte fallback).
fn probe_wine_capabilities(wine_root: &Path) -> WineCapabilities {
    let ntdll_path = wine_root.join("lib/wine/x86_64-unix/ntdll.so");
    let wineserver_path = wine_root.join("bin/wineserver");
    let winemac_path = wine_root.join("lib/wine/x86_64-unix/winemac.so");

    let ntdll = probe_binary(&ntdll_path);
    let wineserver = probe_binary(&wineserver_path);
    let winemac = probe_binary(&winemac_path);

    let msync_markers: [&[u8]; 3] = [b"WINEMSYNC", b"msync_init", b"msync: up and running"];
    let supports_msync = probe_has_string_marker(&ntdll_path, &ntdll, &msync_markers)
        || probe_has_string_marker(&wineserver_path, &wineserver, &msync_markers);

    let esync_markers: [&[u8]; 1] = [b"WINEESYNC"];
    let supports_esync = probe_has_string_marker(&ntdll_path, &ntdll, &esync_markers)
        || probe_has_string_marker(&wineserver_path, &wineserver, &esync_markers);

    // `_macdrv_functions` is an exported Mach-O symbol; the 3 `macdrv_view_*` entry points
    // may be stripped from `nm` in release builds (stored only in `macdrv_functions` metadata/bytes).
    let supports_dxmt_metal_view = probe_has_symbol(&winemac, "macdrv_functions")
        && DXMT_REQUIRED_MACDRV_SYMBOLS[1..]
            .iter()
            .all(|sym| probe_has_string_marker(&winemac_path, &winemac, &[sym.as_bytes()]));

    let supports_wow64 = wine_root.join("lib/wine/i386-windows").is_dir();

    WineCapabilities {
        supports_msync,
        supports_esync,
        supports_dxmt_metal_view,
        supports_wow64,
    }
}

fn dir_has_file_with_ext(dir: &Path, ext: &str) -> bool {
    fs::read_dir(dir)
        .ok()
        .map(|entries| {
            entries.filter_map(std::result::Result::ok).any(|e| {
                let p = e.path();
                p.is_file()
                    && p.extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| x.eq_ignore_ascii_case(ext))
            })
        })
        .unwrap_or(false)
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
            if dir.join("x86_64-unix").is_dir()
                && dir.join("x86_64-windows").is_dir()
                && let Ok(rel) = dir.strip_prefix(engine_dir)
            {
                return Ok(rel.to_string_lossy().to_string());
            }
        }
    }

    Err(PhotonError::InvalidEngineBundle(format!(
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

pub(crate) fn register_wine(paths: &PhotonPaths, id: &str, source_path: &Path) -> Result<WineEngine> {
    register_wine_with_sha256(paths, id, source_path, None)
}

pub(super) fn register_wine_with_sha256(
    paths: &PhotonPaths,
    id: &str,
    source_path: &Path,
    sha256: Option<&str>,
) -> Result<WineEngine> {
    validate_engine_id(id)?;
    paths.ensure_dirs()?;

    let wine_pool = paths.engines_wine_dir();
    let dst = wine_pool.join(id);
    if fs::symlink_metadata(&dst).is_ok() {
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

    let staging = unique_staging_path(&wine_pool, id);
    cow_clone_dir(source_path, &staging)?;

    let result = (|| -> Result<WineEngine> {
        make_writable_no_follow(&staging)?;
        strip_quarantine(&staging);

        let root = discover_wine_root(&staging)?;
        let wine_root = join_rel(&staging, &root);
        let wineserver_path = wine_root.join("bin/wineserver");
        if !wineserver_path.is_file() {
            return Err(PhotonError::InvalidEngineBundle(format!(
                "missing required bin/wineserver inside {}",
                wine_root.display()
            )));
        }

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
            sha256: sha256.map(str::to_string),
        };

        write_toml_file(&staging.join(ENGINE_MANIFEST), &engine)?;
        set_readonly_no_follow(&staging)?;

        if fs::symlink_metadata(&dst).is_ok() {
            return Err(PhotonError::EngineAlreadyExists {
                kind: "wine".to_string(),
                id: id.to_string(),
            });
        }
        fs::rename(&staging, &dst).map_err(|source| PhotonError::Io {
            path: dst.clone(),
            source,
        })?;
        Ok(engine)
    })();

    if result.is_err() && (staging.exists() || fs::symlink_metadata(&staging).is_ok()) {
        let _ = remove_dir_force(&staging);
    }
    result
}

pub(crate) fn register_dxmt(paths: &PhotonPaths, id: &str, source_path: &Path) -> Result<DxmtEngine> {
    register_dxmt_with_sha256(paths, id, source_path, None)
}

pub(super) fn register_dxmt_with_sha256(
    paths: &PhotonPaths,
    id: &str,
    source_path: &Path,
    sha256: Option<&str>,
) -> Result<DxmtEngine> {
    validate_engine_id(id)?;
    paths.ensure_dirs()?;

    let dxmt_pool = paths.engines_dxmt_dir();
    let dst = dxmt_pool.join(id);
    if fs::symlink_metadata(&dst).is_ok() {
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

    let staging = unique_staging_path(&dxmt_pool, id);
    cow_clone_dir(source_path, &staging)?;

    let result = (|| -> Result<DxmtEngine> {
        make_writable_no_follow(&staging)?;
        strip_quarantine(&staging);

        let root = discover_dxmt_root(&staging)?;
        let dxmt_root = join_rel(&staging, &root);

        let has_unix_so = dir_has_file_with_ext(&dxmt_root.join("x86_64-unix"), "so");
        let has_win64_dll = dir_has_file_with_ext(&dxmt_root.join("x86_64-windows"), "dll");
        if !has_unix_so || !has_win64_dll {
            return Err(PhotonError::InvalidEngineBundle(format!(
                "DXMT bundle at {} must contain at least one x86_64-unix/*.so and x86_64-windows/*.dll",
                dxmt_root.display()
            )));
        }

        let engine = DxmtEngine {
            id: id.to_string(),
            kind: EngineKind::Dxmt,
            version: id.to_string(),
            root,
            supports_64bit: true,
            supports_32bit: dir_has_file_with_ext(&dxmt_root.join("i386-windows"), "dll"),
            sha256: sha256.map(str::to_string),
        };

        write_toml_file(&staging.join(ENGINE_MANIFEST), &engine)?;
        set_readonly_no_follow(&staging)?;

        if fs::symlink_metadata(&dst).is_ok() {
            return Err(PhotonError::EngineAlreadyExists {
                kind: "dxmt".to_string(),
                id: id.to_string(),
            });
        }
        fs::rename(&staging, &dst).map_err(|source| PhotonError::Io {
            path: dst.clone(),
            source,
        })?;
        Ok(engine)
    })();

    if result.is_err() && (staging.exists() || fs::symlink_metadata(&staging).is_ok()) {
        let _ = remove_dir_force(&staging);
    }
    result
}

fn validate_rel_path(rel: &str, field: &str) -> Result<()> {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(());
    }
    let path = Path::new(trimmed);
    if path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir))
    {
        return Err(PhotonError::UnsafePath(format!(
            "unsafe relative path in {field}: '{trimmed}'"
        )));
    }
    Ok(())
}

fn validate_plain_dll_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && !name.contains("..")
        && !name.chars().any(|c| c == '\0' || c.is_control());
    if ok {
        Ok(())
    } else {
        Err(PhotonError::UnsafePath(format!(
            "unsafe DLL filename in D3DMetal manifest: '{name}'"
        )))
    }
}

pub(crate) fn load_wine_engine(paths: &PhotonPaths, id: &str) -> Result<WineEngine> {
    validate_engine_id(id)?;
    let manifest = paths.engines_wine_dir().join(id).join(ENGINE_MANIFEST);
    if !manifest.is_file() {
        return Err(PhotonError::EngineNotFound {
            kind: "wine".to_string(),
            id: id.to_string(),
        });
    }
    let engine: WineEngine = read_toml_file(&manifest)?;
    validate_rel_path(&engine.root, "engine.root")?;
    validate_rel_path(&engine.wine_bin, "engine.wine_bin")?;
    validate_rel_path(&engine.wineserver_bin, "engine.wineserver_bin")?;
    Ok(engine)
}

pub(crate) fn load_dxmt_engine(paths: &PhotonPaths, id: &str) -> Result<DxmtEngine> {
    validate_engine_id(id)?;
    let manifest = paths.engines_dxmt_dir().join(id).join(ENGINE_MANIFEST);
    if !manifest.is_file() {
        return Err(PhotonError::EngineNotFound {
            kind: "dxmt".to_string(),
            id: id.to_string(),
        });
    }
    let engine: DxmtEngine = read_toml_file(&manifest)?;
    validate_rel_path(&engine.root, "engine.root")?;
    Ok(engine)
}

pub(crate) fn list_wine_engines(paths: &PhotonPaths) -> Result<Vec<WineEngine>> {
    list_engines_in(&paths.engines_wine_dir())
}

pub(crate) fn list_dxmt_engines(paths: &PhotonPaths) -> Result<Vec<DxmtEngine>> {
    list_engines_in(&paths.engines_dxmt_dir())
}

/// Discover `(external_dir, wine_x64_dir, dll_files)` inside a user-supplied GPTK directory.
/// Supports `<root>/redist/lib`, `<root>/lib`, and direct `<root>` layouts.
fn discover_d3dmetal_dirs(root: &Path) -> Result<(PathBuf, PathBuf, Vec<String>)> {
    let candidates = [root.join("redist/lib"), root.join("lib"), root.to_path_buf()];
    let mut diagnostics = Vec::new();

    for base in candidates {
        let external_dir = base.join("external");
        let wine_x64_dir = base.join("wine/x86_64-windows");

        let has_framework = external_dir.join("D3DMetal.framework").is_dir();
        let has_shared = external_dir.join("libd3dshared.dylib").is_file();
        let has_wine_dir = wine_x64_dir.is_dir();

        if has_framework && has_shared && has_wine_dir {
            let mut dll_files = Vec::new();
            for dll in KNOWN_D3DMETAL_DLLS {
                if wine_x64_dir.join(dll).is_file() {
                    dll_files.push(dll.to_string());
                }
            }
            let has_core = dll_files.iter().any(|d| d == "d3d12.dll" || d == "d3d11.dll");
            if has_core {
                return Ok((external_dir, wine_x64_dir, dll_files));
            }
            diagnostics.push(format!(
                "{}: missing d3d12.dll or d3d11.dll in {}",
                base.display(),
                wine_x64_dir.display()
            ));
        } else {
            let mut missing = Vec::new();
            if !has_framework {
                missing.push("external/D3DMetal.framework");
            }
            if !has_shared {
                missing.push("external/libd3dshared.dylib");
            }
            if !has_wine_dir {
                missing.push("wine/x86_64-windows");
            }
            diagnostics.push(format!("{}: missing {}", base.display(), missing.join(", ")));
        }
    }

    Err(PhotonError::InvalidEngineBundle(format!(
        "could not locate a valid D3DMetal (GPTK) layout inside {} (checked: {})",
        root.display(),
        diagnostics.join("; ")
    )))
}

/// Import an external D3DMetal (GPTK) directory by writing ONLY `engine.toml` metadata.
/// Zero Apple closed-source binaries are copied into Photon's data directory.
pub(crate) fn import_d3dmetal(
    paths: &PhotonPaths,
    id: &str,
    source_path: &Path,
) -> Result<D3dMetalEngine> {
    validate_engine_id(id)?;
    paths.ensure_dirs()?;

    let pool = paths.engines_d3dmetal_dir();
    let dst = pool.join(id);
    if fs::symlink_metadata(&dst).is_ok() {
        return Err(PhotonError::EngineAlreadyExists {
            kind: "d3dmetal".to_string(),
            id: id.to_string(),
        });
    }

    let abs_source = absolutize_if_relative(source_path)?;
    if !abs_source.is_dir() {
        return Err(PhotonError::Io {
            path: abs_source,
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "D3DMetal source directory not found",
            ),
        });
    }

    let (external_dir, wine_x64_dir, dll_files) = discover_d3dmetal_dirs(&abs_source)?;
    let engine = D3dMetalEngine {
        id: id.to_string(),
        kind: EngineKind::D3dmetal,
        version: id.to_string(),
        source_path: abs_source,
        external_dir,
        wine_x64_dir,
        dll_files,
    };

    let staging = unique_staging_path(&pool, id);
    fs::create_dir_all(&staging).map_err(|source| PhotonError::Io {
        path: staging.clone(),
        source,
    })?;
    if let Err(err) = write_toml_file(&staging.join(ENGINE_MANIFEST), &engine) {
        let _ = remove_dir_force(&staging);
        return Err(err);
    }

    if fs::symlink_metadata(&dst).is_ok() {
        let _ = remove_dir_force(&staging);
        return Err(PhotonError::EngineAlreadyExists {
            kind: "d3dmetal".to_string(),
            id: id.to_string(),
        });
    }
    fs::rename(&staging, &dst).map_err(|source| {
        let _ = remove_dir_force(&staging);
        PhotonError::Io { path: dst, source }
    })?;

    Ok(engine)
}

pub(crate) fn load_d3dmetal_engine(paths: &PhotonPaths, id: &str) -> Result<D3dMetalEngine> {
    validate_engine_id(id)?;
    let manifest = paths.engines_d3dmetal_dir().join(id).join(ENGINE_MANIFEST);
    if !manifest.is_file() {
        return Err(PhotonError::EngineNotFound {
            kind: "d3dmetal".to_string(),
            id: id.to_string(),
        });
    }
    let engine: D3dMetalEngine = read_toml_file(&manifest)?;
    for dll in &engine.dll_files {
        validate_plain_dll_name(dll)?;
    }
    Ok(engine)
}

pub(crate) fn list_d3dmetal_engines(paths: &PhotonPaths) -> Result<Vec<D3dMetalEngine>> {
    list_engines_in(&paths.engines_d3dmetal_dir())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EngineInspection {
    pub(crate) kind: EngineKind,
    pub(crate) id: String,
    pub(crate) version: String,
    pub(crate) root: String,
    pub(crate) sha256: Option<String>,
    pub(crate) overlays: Vec<String>,
    pub(crate) prefixes: Vec<String>,
}

fn overlay_matches_engine(overlay_dir: &Path, name: &str, kind: EngineKind, id: &str) -> bool {
    let marker = overlay_dir.join(overlay::OVERLAY_READY_MARKER);
    if let Ok(content) = fs::read_to_string(&marker) {
        let mut wine_id = None;
        let mut backend_key = None;
        for line in content.lines() {
            if line == "---wine---" {
                break;
            }
            if let Some(v) = line.strip_prefix("wine_id=") {
                wine_id = Some(v.trim());
            } else if let Some(v) = line.strip_prefix("backend_key=") {
                backend_key = Some(v.trim());
            }
        }
        if wine_id.is_some() || backend_key.is_some() {
            return match kind {
                EngineKind::Wine => wine_id == Some(id),
                EngineKind::Dxmt => backend_key == Some(format!("dxmt-{id}").as_str()),
                EngineKind::D3dmetal => backend_key == Some(format!("d3dmetal-{id}").as_str()),
            };
        }
    }

    // Legacy fallback when marker lacks structured fields
    match kind {
        EngineKind::Wine => name.starts_with(&format!("{id}__")),
        EngineKind::Dxmt => name.ends_with(&format!("__dxmt-{id}")),
        EngineKind::D3dmetal => name.ends_with(&format!("__d3dmetal-{id}")),
    }
}

fn find_referencing_overlays(paths: &PhotonPaths, kind: EngineKind, id: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(paths.runtimes_dir()) else {
        return Vec::new();
    };
    let mut matches: Vec<String> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if overlay_matches_engine(&e.path(), &name, kind, id) {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    matches.sort();
    matches
}

fn find_referencing_prefixes(paths: &PhotonPaths, kind: EngineKind, id: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(paths.prefixes_dir()) else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for entry in entries.filter_map(std::result::Result::ok) {
        let manifest = entry.path().join(crate::prefix::PREFIX_MANIFEST);
        if !manifest.is_file() {
            continue;
        }
        match read_toml_file::<crate::prefix::PrefixMetadata>(&manifest) {
            Ok(meta) => {
                let hit = match kind {
                    EngineKind::Wine => meta.wine_id == id,
                    EngineKind::Dxmt => {
                        meta.backend == "dxmt" && meta.backend_version.as_deref() == Some(id)
                    }
                    EngineKind::D3dmetal => {
                        meta.backend == "d3dmetal" && meta.backend_version.as_deref() == Some(id)
                    }
                };
                if hit {
                    matches.push(meta.game_id);
                }
            }
            Err(err) => {
                warn!(path = %manifest.display(), error = %err, "skipping unreadable prefix.toml while checking engine references");
            }
        }
    }
    matches.sort();
    matches
}

pub(crate) fn inspect_wine_engine(paths: &PhotonPaths, id: &str) -> Result<EngineInspection> {
    let e = load_wine_engine(paths, id)?;
    Ok(EngineInspection {
        kind: EngineKind::Wine,
        id: e.id.clone(),
        version: e.version,
        root: e.root,
        sha256: e.sha256,
        overlays: find_referencing_overlays(paths, EngineKind::Wine, &e.id),
        prefixes: find_referencing_prefixes(paths, EngineKind::Wine, &e.id),
    })
}

pub(crate) fn inspect_dxmt_engine(paths: &PhotonPaths, id: &str) -> Result<EngineInspection> {
    let e = load_dxmt_engine(paths, id)?;
    Ok(EngineInspection {
        kind: EngineKind::Dxmt,
        id: e.id.clone(),
        version: e.version,
        root: e.root,
        sha256: e.sha256,
        overlays: find_referencing_overlays(paths, EngineKind::Dxmt, &e.id),
        prefixes: find_referencing_prefixes(paths, EngineKind::Dxmt, &e.id),
    })
}

pub(crate) fn inspect_d3dmetal_engine(paths: &PhotonPaths, id: &str) -> Result<EngineInspection> {
    let e = load_d3dmetal_engine(paths, id)?;
    let status = if e.external_available() {
        format!("external: {}", e.source_path.display())
    } else {
        format!("external (UNMOUNTED): {}", e.source_path.display())
    };
    Ok(EngineInspection {
        kind: EngineKind::D3dmetal,
        id: e.id.clone(),
        version: e.version,
        root: status,
        sha256: None,
        overlays: find_referencing_overlays(paths, EngineKind::D3dmetal, &e.id),
        prefixes: find_referencing_prefixes(paths, EngineKind::D3dmetal, &e.id),
    })
}

pub(crate) fn remove_engine(paths: &PhotonPaths, kind: EngineKind, id: &str, force: bool) -> Result<()> {
    validate_engine_id(id)?;
    let engine_dir = match kind {
        EngineKind::Wine => paths.engines_wine_dir().join(id),
        EngineKind::Dxmt => paths.engines_dxmt_dir().join(id),
        EngineKind::D3dmetal => paths.engines_d3dmetal_dir().join(id),
    };
    if fs::symlink_metadata(&engine_dir).is_err() {
        return Err(PhotonError::EngineNotFound {
            kind: kind.as_str().to_string(),
            id: id.to_string(),
        });
    }

    let prefixes = find_referencing_prefixes(paths, kind, id);
    if !prefixes.is_empty() && !force {
        return Err(PhotonError::EngineInUse {
            kind: kind.as_str().to_string(),
            id: id.to_string(),
            prefixes,
        });
    }

    remove_dir_force(&engine_dir)?;
    for overlay in find_referencing_overlays(paths, kind, id) {
        let overlay_path = paths.runtimes_dir().join(overlay);
        if fs::symlink_metadata(&overlay_path).is_ok()
            && let Err(err) = remove_dir_force(&overlay_path)
        {
            warn!(path = %overlay_path.display(), error = %err, "failed removing referencing overlay");
        }
    }
    if kind == EngineKind::Wine {
        let base_dir = paths.base_prefixes_dir().join(id);
        if fs::symlink_metadata(&base_dir).is_ok() {
            warn!(path = %base_dir.display(), "base prefix for removed wine engine still exists and may be removed manually");
        }
    }
    Ok(())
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
        match read_toml_file(&manifest) {
            Ok(item) => items.push(item),
            Err(err) => {
                warn!(path = %manifest.display(), error = %err, "skipping corrupt engine manifest");
            }
        }
    }
    Ok(items)
}

pub(crate) fn write_toml_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let encoded = toml::to_string_pretty(value)
        .map_err(|e| PhotonError::CorruptManifest(format!("toml serialize failed: {e}")))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| PhotonError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let label = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("manifest");
    let staging = unique_staging_path(parent, label);
    fs::write(&staging, encoded).map_err(|source| PhotonError::Io {
        path: staging.clone(),
        source,
    })?;
    fs::rename(&staging, path).map_err(|source| {
        let _ = fs::remove_file(&staging);
        PhotonError::Io {
            path: path.to_path_buf(),
            source,
        }
    })
}

pub(crate) fn read_toml_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let content = fs::read_to_string(path).map_err(|source| PhotonError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&content)
        .map_err(|e| PhotonError::CorruptManifest(format!("{}: {e}", path.display())))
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
    fn parse_nm_symbols_handles_macho_and_ignores_noise() {
        let nm_out = "\
/path/to/winemac.so:
0000000000012340 T _macdrv_functions
0000000000012380 D _macdrv_view_create_metal_view
00000000000123c0 T macdrv_view_get_metal_layer
                 U _macdrv_view_release_metal_view
0000000000099999 t _fake_macdrv_functions_helper
";
        let syms = parse_nm_symbols(nm_out);
        assert!(syms.contains("macdrv_functions"));
        assert!(syms.contains("macdrv_view_create_metal_view"));
        assert!(syms.contains("macdrv_view_get_metal_layer"));
        // Undefined (U) imported symbol must NOT be treated as exported.
        assert!(!syms.contains("macdrv_view_release_metal_view"));
        // Substring noise is stored under its exact name, NOT as macdrv_functions
        assert!(!syms.contains("macdrv_functions_helper"));
        assert!(syms.contains("fake_macdrv_functions_helper"));
    }

    #[test]
    fn probes_wine_capabilities_accurately() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();

        write_file(
            &root.join("lib/wine/x86_64-unix/ntdll.so"),
            b"\0WINEMSYNC\0WINEESYNC\0",
        );
        write_file(&root.join("bin/wineserver"), b"server");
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

        let contents = TempDir::new().expect("tempdir");
        write_file(
            &contents.path().join("Contents/Resources/wine/bin/wine"),
            b"",
        );
        assert_eq!(
            discover_wine_root(contents.path()).unwrap(),
            "Contents/Resources/wine"
        );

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
    fn register_and_list_wine_and_dxmt_round_trip_and_readonly_cleanup() {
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

        // Registered wine engine directory should be marked read-only
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(registered.engine_dir(&paths))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o222, 0, "expected read-only engine dir, got {mode:#o}");
        }

        let loaded = load_wine_engine(&paths, "test-wine").expect("load wine");
        assert_eq!(loaded, registered);
        assert_eq!(list_wine_engines(&paths).unwrap().len(), 1);

        let dup = register_wine(&paths, "test-wine", wine_src.path());
        assert!(matches!(dup, Err(PhotonError::EngineAlreadyExists { .. })));

        // Force-remove read-only registered engine dir cleanly
        remove_dir_force(&registered.engine_dir(&paths)).expect("remove readonly engine");
        assert!(!registered.engine_dir(&paths).exists());

        // Failed registration (missing wineserver) leaves no staging residue
        let bad_wine = TempDir::new().expect("bad wine");
        write_file(&bad_wine.path().join("bin/wine"), b"wine-only");
        assert!(register_wine(&paths, "bad-wine", bad_wine.path()).is_err());
        assert!(list_wine_engines(&paths).unwrap().is_empty());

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
    fn cow_clone_readonly_dir_and_make_writable_preserve_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().expect("tempdir");
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        write_file(&src.join("readonly.txt"), b"hello");
        std::os::unix::fs::symlink(Path::new("/"), src.join("z:")).expect("symlink");

        // Mark file 0o444 and dir 0o555
        let mut fperms = fs::metadata(src.join("readonly.txt")).unwrap().permissions();
        fperms.set_mode(0o444);
        fs::set_permissions(src.join("readonly.txt"), fperms).unwrap();
        let mut dperms = fs::metadata(&src).unwrap().permissions();
        dperms.set_mode(0o555);
        fs::set_permissions(&src, dperms).unwrap();

        cow_clone_dir(&src, &dst).expect("cow clone");
        assert_eq!(fs::read_link(dst.join("z:")).unwrap(), Path::new("/"));

        make_writable_no_follow(&dst).expect("make writable");
        let mode = fs::metadata(dst.join("readonly.txt")).unwrap().permissions().mode();
        assert_ne!(mode & 0o200, 0);
        assert_eq!(fs::read_link(dst.join("z:")).unwrap(), Path::new("/"));

        // Clean up read-only source via remove_dir_force
        remove_dir_force(&src).expect("remove readonly src");
        assert!(!src.exists());
    }

    #[test]
    fn import_d3dmetal_supports_all_layouts_and_copies_no_binaries() {
        let home = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(home.path()), None, None, None, None).unwrap();

        for (id, rel_base) in [
            ("gptk-redist", "redist/lib"),
            ("gptk-lib", "lib"),
            ("gptk-direct", ""),
        ] {
            let src = TempDir::new().unwrap();
            let base = if rel_base.is_empty() {
                src.path().to_path_buf()
            } else {
                src.path().join(rel_base)
            };
            fs::create_dir_all(base.join("external/D3DMetal.framework")).unwrap();
            fs::write(base.join("external/libd3dshared.dylib"), b"dylib").unwrap();
            fs::create_dir_all(base.join("wine/x86_64-windows")).unwrap();
            fs::write(base.join("wine/x86_64-windows/d3d12.dll"), b"d3d12").unwrap();
            fs::write(base.join("wine/x86_64-windows/d3d11.dll"), b"d3d11").unwrap();
            fs::write(base.join("wine/x86_64-windows/dxgi.dll"), b"dxgi").unwrap();

            let imported = import_d3dmetal(&paths, id, src.path()).unwrap();
            assert_eq!(imported.kind, EngineKind::D3dmetal);
            assert_eq!(imported.dll_files, vec!["d3d12.dll", "d3d11.dll", "dxgi.dll"]);
            assert!(imported.external_available());

            // Must contain ONLY engine.toml — zero copied Apple binaries!
            let entries: Vec<String> = fs::read_dir(imported.engine_dir(&paths))
                .unwrap()
                .filter_map(std::result::Result::ok)
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            assert_eq!(entries, vec!["engine.toml"]);
        }

        // Incomplete directory must fail clearly
        let incomplete = TempDir::new().unwrap();
        let err = import_d3dmetal(&paths, "bad-gptk", incomplete.path()).unwrap_err();
        assert!(matches!(err, PhotonError::InvalidEngineBundle(_)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn probes_real_macho_binary_with_nm() {
        let probe = probe_binary(Path::new("/usr/bin/true"));
        assert!(
            matches!(probe, BinaryProbe::MachOSymbols(_)),
            "expected Mach-O nm probe on /usr/bin/true"
        );
        assert!(probe_has_symbol(&probe, "_mh_execute_header") || probe_has_symbol(&probe, "main"));
        assert!(!probe_has_symbol(&probe, "photon_definitely_nonexistent_sym_xyz"));
    }
}
