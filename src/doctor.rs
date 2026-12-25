use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::engine::{ENGINE_MANIFEST, load_d3dmetal_engine, load_dxmt_engine, load_wine_engine};
use crate::paths::PhotonPaths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

impl CheckStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckItem {
    pub(crate) name: &'static str,
    pub(crate) status: CheckStatus,
    pub(crate) detail: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DoctorReport {
    pub(crate) checks: Vec<CheckItem>,
}

impl DoctorReport {
    pub(crate) fn has_failures(&self) -> bool {
        self.checks.iter().any(|c| c.status == CheckStatus::Fail)
    }

    pub(crate) fn render(&self) -> String {
        let mut out = String::new();
        for check in &self.checks {
            out.push_str(&format!(
                "[{}] {}: {}\n",
                check.status.label(),
                check.name,
                check.detail
            ));
        }
        out
    }
}

pub(crate) fn run_doctor(paths: &PhotonPaths) -> DoctorReport {
    let mut checks = Vec::new();

    checks.push(CheckItem {
        name: "host",
        status: CheckStatus::Pass,
        detail: format!("{} / {}", std::env::consts::OS, std::env::consts::ARCH),
    });

    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        checks.push(check_rosetta());
    }

    checks.push(probe_apfs_cow(&paths.data_dir));
    checks.push(check_engines(paths));
    checks.push(check_winetricks(paths));

    DoctorReport { checks }
}

fn check_winetricks(paths: &PhotonPaths) -> CheckItem {
    let cabextract = if crate::prefix::deps::check_host_tool("cabextract") {
        "cabextract available"
    } else {
        "cabextract not on PATH (optional for some verbs)"
    };
    let wt = paths.winetricks_bin();
    match fs::symlink_metadata(&wt) {
        Ok(meta) if meta.file_type().is_symlink() => CheckItem {
            name: "winetricks",
            status: CheckStatus::Warn,
            detail: format!("refusing symlinked winetricks at {} ({cabextract})", wt.display()),
        },
        Ok(meta) if meta.is_file() => {
            let hash_ok = crate::engine::download::compute_file_sha256(&wt)
                .map(|h| h.eq_ignore_ascii_case(crate::prefix::deps::WINETRICKS_SHA256))
                .unwrap_or(false);
            if hash_ok {
                CheckItem {
                    name: "winetricks",
                    status: CheckStatus::Pass,
                    detail: format!(
                        "cached & verified ({}) at {} ({cabextract})",
                        crate::prefix::deps::WINETRICKS_VERSION,
                        wt.display()
                    ),
                }
            } else {
                CheckItem {
                    name: "winetricks",
                    status: CheckStatus::Warn,
                    detail: format!(
                        "cached winetricks at {} differs from pinned SHA256 ({}); will re-download ({cabextract})",
                        wt.display(),
                        crate::prefix::deps::WINETRICKS_VERSION
                    ),
                }
            }
        }
        _ => CheckItem {
            name: "winetricks",
            status: CheckStatus::Warn,
            detail: format!(
                "not cached yet; will download pinned {} on demand to {} ({cabextract})",
                crate::prefix::deps::WINETRICKS_VERSION,
                wt.display()
            ),
        },
    }
}

fn check_rosetta() -> CheckItem {
    match Command::new("arch").args(["-x86_64", "/usr/bin/true"]).output() {
        Ok(out) if out.status.success() => CheckItem {
            name: "rosetta2",
            status: CheckStatus::Pass,
            detail: "available (arch -x86_64 /usr/bin/true succeeded)".to_string(),
        },
        Ok(_) => CheckItem {
            name: "rosetta2",
            status: CheckStatus::Fail,
            detail: "not installed; run: softwareupdate --install-rosetta --agree-to-license"
                .to_string(),
        },
        Err(err) => CheckItem {
            name: "rosetta2",
            status: CheckStatus::Fail,
            detail: format!("failed to probe Rosetta 2: {err}"),
        },
    }
}

struct TempProbeDir(PathBuf);

impl TempProbeDir {
    fn create_in(parent: &Path) -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for _ in 0..16 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".photon-cow-probe-{pid}-{ts}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self(candidate)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }

        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique APFS probe directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempProbeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if ancestor.is_dir() {
            return ancestor.to_path_buf();
        }
    }
    std::env::temp_dir()
}

fn probe_apfs_cow(target_data_dir: &Path) -> CheckItem {
    let anchor = nearest_existing_ancestor(target_data_dir);
    let probe = match TempProbeDir::create_in(&anchor) {
        Ok(dir) => dir,
        Err(err) => {
            return CheckItem {
                name: "apfs_cow",
                status: CheckStatus::Warn,
                detail: format!(
                    "could not create probe directory under {}: {err}",
                    anchor.display()
                ),
            };
        }
    };

    let src = probe.path().join("src");
    let dst = probe.path().join("dst");
    if let Err(err) = fs::create_dir(&src) {
        return CheckItem {
            name: "apfs_cow",
            status: CheckStatus::Warn,
            detail: format!("could not initialize probe source: {err}"),
        };
    }

    let sample_bytes = b"photon-cow-probe";
    if let Err(err) = fs::write(src.join("sample.bin"), sample_bytes) {
        return CheckItem {
            name: "apfs_cow",
            status: CheckStatus::Warn,
            detail: format!("could not write probe file: {err}"),
        };
    }

    #[cfg(unix)]
    if let Err(err) = std::os::unix::fs::symlink(Path::new("/"), src.join("z:")) {
        return CheckItem {
            name: "apfs_cow",
            status: CheckStatus::Warn,
            detail: format!("could not create probe symlink: {err}"),
        };
    }

    let output = Command::new("/bin/cp")
        .args(["-c", "-P", "-R"])
        .arg(&src)
        .arg(&dst)
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let copied_sample = fs::read(dst.join("sample.bin")).unwrap_or_default();
            if copied_sample != sample_bytes {
                return CheckItem {
                    name: "apfs_cow",
                    status: CheckStatus::Fail,
                    detail: "/bin/cp -c -P -R did not preserve sample.bin contents".to_string(),
                };
            }

            #[cfg(unix)]
            {
                let copied_link = dst.join("z:");
                let link_ok = fs::symlink_metadata(&copied_link)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
                    && fs::read_link(&copied_link)
                        .map(|t| t == Path::new("/"))
                        .unwrap_or(false);
                if !link_ok {
                    return CheckItem {
                        name: "apfs_cow",
                        status: CheckStatus::Fail,
                        detail: "/bin/cp -c -P -R did not preserve symlink target -> /".to_string(),
                    };
                }
            }

            CheckItem {
                name: "apfs_cow",
                status: CheckStatus::Pass,
                detail: format!(
                    "/bin/cp -c -P -R clone + symlink preservation verified on {}",
                    anchor.display()
                ),
            }
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            CheckItem {
                name: "apfs_cow",
                status: CheckStatus::Warn,
                detail: format!(
                    "APFS CoW unavailable on {} ({}); non-APFS volume will require full copy fallback",
                    anchor.display(),
                    if stderr.is_empty() {
                        format!("{}", out.status)
                    } else {
                        stderr
                    }
                ),
            }
        }
        Err(err) => CheckItem {
            name: "apfs_cow",
            status: CheckStatus::Warn,
            detail: format!("failed to invoke /bin/cp -c -P -R: {err}"),
        },
    }
}

fn dir_ids(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    ids.sort();
    ids
}

fn check_engines(paths: &PhotonPaths) -> CheckItem {
    let wine_ids = dir_ids(&paths.engines_wine_dir());
    let dxmt_ids = dir_ids(&paths.engines_dxmt_dir());
    let d3dmetal_ids = dir_ids(&paths.engines_d3dmetal_dir());

    if wine_ids.is_empty() && dxmt_ids.is_empty() && d3dmetal_ids.is_empty() {
        return CheckItem {
            name: "engines",
            status: CheckStatus::Warn,
            detail: format!(
                "no engines registered yet (0 wine, 0 dxmt, 0 d3dmetal under {}); run `photon engine available` or `photon engine install wine sikarugir-10.0_8`",
                paths.engines_dir().display()
            ),
        };
    }

    let mut issues = Vec::new();
    for id in &wine_ids {
        match load_wine_engine(paths, id) {
            Ok(w) => {
                if !w.wine_bin_path(paths).is_file() {
                    issues.push(format!("wine:{id} missing {}", w.wine_bin));
                }
                if !w.wineserver_bin_path(paths).is_file() {
                    issues.push(format!("wine:{id} missing {}", w.wineserver_bin));
                }
            }
            Err(err) => {
                let manifest = paths.engines_wine_dir().join(id).join(ENGINE_MANIFEST);
                if manifest.is_file() {
                    issues.push(format!("wine:{id} invalid manifest ({err})"));
                } else {
                    issues.push(format!("wine:{id} missing {ENGINE_MANIFEST}"));
                }
            }
        }
    }

    for id in &dxmt_ids {
        match load_dxmt_engine(paths, id) {
            Ok(d) => {
                let root = d.root_path(paths);
                if !root.join("x86_64-unix").is_dir() || !root.join("x86_64-windows").is_dir() {
                    issues.push(format!("dxmt:{id} missing x86_64-unix/x86_64-windows"));
                }
            }
            Err(err) => {
                issues.push(format!("dxmt:{id} invalid manifest ({err})"));
            }
        }
    }

    for id in &d3dmetal_ids {
        match load_d3dmetal_engine(paths, id) {
            Ok(m) => {
                if !m.source_path.is_dir() || !m.external_available() {
                    issues.push(format!(
                        "d3dmetal:{id} external path unmounted or missing ({})",
                        m.source_path.display()
                    ));
                }
            }
            Err(err) => {
                issues.push(format!("d3dmetal:{id} invalid manifest ({err})"));
            }
        }
    }

    if issues.is_empty() {
        CheckItem {
            name: "engines",
            status: CheckStatus::Pass,
            detail: format!(
                "{} wine, {} dxmt, {} d3dmetal registered and verified",
                wine_ids.len(),
                dxmt_ids.len(),
                d3dmetal_ids.len()
            ),
        }
    } else {
        CheckItem {
            name: "engines",
            status: CheckStatus::Fail,
            detail: format!(
                "{} wine, {} dxmt, {} d3dmetal registered with issues: {}",
                wine_ids.len(),
                dxmt_ids.len(),
                d3dmetal_ids.len(),
                issues.join("; ")
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{EngineKind, WineEngine, write_toml_file};
    use tempfile::TempDir;

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_cow_probe_passes_and_leaves_no_residue() {
        let tmp = TempDir::new().expect("create temp dir");
        let missing_data = tmp.path().join("does-not-exist/data");

        let item = probe_apfs_cow(&missing_data);
        assert_eq!(item.status, CheckStatus::Pass, "detail: {}", item.detail);

        assert!(!missing_data.exists());
        let leftover: Vec<_> = fs::read_dir(tmp.path())
            .expect("read temp dir")
            .filter_map(Result::ok)
            .collect();
        assert!(
            leftover.is_empty(),
            "expected no leftover files, found {leftover:?}"
        );
    }

    #[test]
    fn check_engines_detects_valid_and_broken_manifests() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        assert_eq!(check_engines(&paths).status, CheckStatus::Warn);

        let wine_dir = paths.engines_wine_dir().join("good-wine");
        fs::create_dir_all(wine_dir.join("bin")).unwrap();
        fs::write(wine_dir.join("bin/wine"), b"").unwrap();
        fs::write(wine_dir.join("bin/wineserver"), b"").unwrap();
        write_toml_file(
            &wine_dir.join(ENGINE_MANIFEST),
            &WineEngine {
                id: "good-wine".to_string(),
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
            },
        )
        .unwrap();
        assert_eq!(check_engines(&paths).status, CheckStatus::Pass);

        // Broken wine entry (missing wineserver)
        let bad_dir = paths.engines_wine_dir().join("bad-wine");
        fs::create_dir_all(bad_dir.join("bin")).unwrap();
        fs::write(bad_dir.join("bin/wine"), b"").unwrap();
        write_toml_file(
            &bad_dir.join(ENGINE_MANIFEST),
            &WineEngine {
                id: "bad-wine".to_string(),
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
            },
        )
        .unwrap();
        let broken = check_engines(&paths);
        assert_eq!(broken.status, CheckStatus::Fail);
        assert!(broken.detail.contains("bad-wine"));
    }

    #[test]
    fn check_engines_detects_unmounted_d3dmetal_external_path() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        let d3d_dir = paths.engines_d3dmetal_dir().join("gptk2");
        fs::create_dir_all(&d3d_dir).unwrap();
        write_toml_file(
            &d3d_dir.join(ENGINE_MANIFEST),
            &crate::engine::D3dMetalEngine {
                id: "gptk2".to_string(),
                kind: EngineKind::D3dmetal,
                version: "gptk2".to_string(),
                source_path: tmp.path().join("unmounted-gptk"),
                external_dir: tmp.path().join("unmounted-gptk/external"),
                wine_x64_dir: tmp.path().join("unmounted-gptk/wine/x86_64-windows"),
                dll_files: vec!["d3d12.dll".to_string()],
            },
        )
        .unwrap();

        let item = check_engines(&paths);
        assert_eq!(item.status, CheckStatus::Fail);
        assert!(item.detail.contains("d3dmetal:gptk2"));
        assert!(item.detail.contains("unmounted"));
    }

    #[test]
    fn report_render_and_run_doctor_smoke() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let report = run_doctor(&paths);
        let rendered = report.render();
        assert!(rendered.contains("host:"));
        assert!(rendered.contains("apfs_cow:"));
        assert!(rendered.contains("engines:"));

        let failing = DoctorReport {
            checks: vec![CheckItem {
                name: "rosetta2",
                status: CheckStatus::Fail,
                detail: "missing".to_string(),
            }],
        };
        assert!(failing.has_failures());
    }
}
