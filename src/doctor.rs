use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::paths::PhotonPaths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct DoctorReport {
    pub checks: Vec<CheckItem>,
}

impl DoctorReport {
    pub fn has_failures(&self) -> bool {
        self.checks.iter().any(|c| c.status == CheckStatus::Fail)
    }

    pub fn render(&self) -> String {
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

pub fn run_doctor(paths: &PhotonPaths) -> DoctorReport {
    let mut checks = Vec::new();

    // 1. Host OS & CPU arch
    checks.push(CheckItem {
        name: "host",
        status: CheckStatus::Pass,
        detail: format!("{} / {}", std::env::consts::OS, std::env::consts::ARCH),
    });

    // 2. Rosetta 2 check on macOS aarch64
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        checks.push(check_rosetta());
    }

    // 3. APFS CoW + symlink-safe probe (cp -c -P -R)
    checks.push(probe_apfs_cow(&paths.data_dir));

    // 4. Local engine directories check
    checks.push(check_engines(paths));

    DoctorReport { checks }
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

pub fn probe_apfs_cow(target_data_dir: &Path) -> CheckItem {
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

    if let Err(err) = fs::write(src.join("sample.bin"), b"photon-cow-probe") {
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

    let output = Command::new("cp")
        .args(["-c", "-P", "-R"])
        .arg(&src)
        .arg(&dst)
        .output();

    match output {
        Ok(out) if out.status.success() => {
            #[cfg(unix)]
            {
                let copied_link = dst.join("z:");
                let is_symlink = fs::symlink_metadata(&copied_link)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if !is_symlink {
                    return CheckItem {
                        name: "apfs_cow",
                        status: CheckStatus::Fail,
                        detail: "cp -c -P -R did not preserve symlink semantics".to_string(),
                    };
                }
            }

            CheckItem {
                name: "apfs_cow",
                status: CheckStatus::Pass,
                detail: format!(
                    "cp -c -P -R clone + symlink preservation verified on {}",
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
                        format!("exit {}", out.status)
                    } else {
                        stderr
                    }
                ),
            }
        }
        Err(err) => CheckItem {
            name: "apfs_cow",
            status: CheckStatus::Warn,
            detail: format!("failed to invoke cp -c -P -R: {err}"),
        },
    }
}

fn count_subdirs(dir: &Path) -> usize {
    fs::read_dir(dir)
        .ok()
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
                .count()
        })
        .unwrap_or(0)
}

fn check_engines(paths: &PhotonPaths) -> CheckItem {
    let wine_count = count_subdirs(&paths.engines_wine_dir());
    let dxmt_count = count_subdirs(&paths.engines_dxmt_dir());

    if wine_count > 0 || dxmt_count > 0 {
        CheckItem {
            name: "engines",
            status: CheckStatus::Pass,
            detail: format!("{wine_count} wine, {dxmt_count} dxmt registered"),
        }
    } else {
        CheckItem {
            name: "engines",
            status: CheckStatus::Warn,
            detail: format!(
                "no engines registered yet (0 wine, 0 dxmt under {})",
                paths.engines_dir().display()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_cow_probe_passes_and_leaves_no_residue() {
        let tmp = TempDir::new().expect("create temp dir");
        let missing_data = tmp.path().join("does-not-exist/data");

        let item = probe_apfs_cow(&missing_data);
        assert_eq!(item.status, CheckStatus::Pass, "detail: {}", item.detail);

        // Neither the missing data_dir nor any probe dir should remain.
        assert!(!missing_data.exists());
        let leftover: Vec<_> = fs::read_dir(tmp.path())
            .expect("read temp dir")
            .filter_map(Result::ok)
            .collect();
        assert!(leftover.is_empty(), "expected no leftover files, found {leftover:?}");
    }

    #[test]
    fn report_render_and_failure_detection() {
        let report = DoctorReport {
            checks: vec![
                CheckItem {
                    name: "a",
                    status: CheckStatus::Pass,
                    detail: "ok".to_string(),
                },
                CheckItem {
                    name: "b",
                    status: CheckStatus::Warn,
                    detail: "careful".to_string(),
                },
            ],
        };
        assert!(!report.has_failures());
        let rendered = report.render();
        assert!(rendered.contains("[PASS] a: ok"));
        assert!(rendered.contains("[WARN] b: careful"));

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
