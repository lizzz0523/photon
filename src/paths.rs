use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use tracing::warn;

use crate::error::{PhotonError, Result};

const TM_EXCLUDE_ATTR: &str = "com.apple.metadata:com_apple_backup_excludeItem";
const TM_EXCLUDE_PLIST: &str = r#"<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><true/></plist>"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathMode {
    PhotonHome(PathBuf),
    Xdg,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotonPaths {
    pub(crate) mode: PathMode,
    pub(crate) config_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) cache_dir: PathBuf,
}

impl PhotonPaths {
    pub(crate) fn resolve() -> Result<Self> {
        let photon_home = env::var_os("PHOTON_HOME").map(PathBuf::from);
        let xdg_config = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let xdg_data = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let xdg_cache = env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
        let home = env::var_os("HOME").map(PathBuf::from);

        let paths = Self::resolve_from_env(
            photon_home.as_deref(),
            xdg_config.as_deref(),
            xdg_data.as_deref(),
            xdg_cache.as_deref(),
            home.as_deref(),
        )?;

        Ok(Self {
            mode: match paths.mode {
                PathMode::PhotonHome(p) => PathMode::PhotonHome(absolutize_if_relative(&p)?),
                PathMode::Xdg => PathMode::Xdg,
            },
            config_dir: absolutize_if_relative(&paths.config_dir)?,
            data_dir: absolutize_if_relative(&paths.data_dir)?,
            cache_dir: absolutize_if_relative(&paths.cache_dir)?,
        })
    }

    pub fn resolve_from_env(
        photon_home: Option<&Path>,
        xdg_config: Option<&Path>,
        xdg_data: Option<&Path>,
        xdg_cache: Option<&Path>,
        home: Option<&Path>,
    ) -> Result<Self> {
        if let Some(root) = photon_home.filter(|p| !p.as_os_str().is_empty()) {
            return Ok(Self {
                mode: PathMode::PhotonHome(root.to_path_buf()),
                config_dir: root.join("config"),
                data_dir: root.join("data"),
                cache_dir: root.join("cache"),
            });
        }

        let home_opt = home.filter(|p| !p.as_os_str().is_empty());

        let resolve_xdg = |override_dir: Option<&Path>, fallback_rel: &str| -> Result<PathBuf> {
            if let Some(dir) = override_dir.filter(|p| !p.as_os_str().is_empty()) {
                Ok(dir.join("photon"))
            } else if let Some(h) = home_opt {
                Ok(h.join(fallback_rel).join("photon"))
            } else {
                Err(PhotonError::MissingHomeDir)
            }
        };

        let config_dir = resolve_xdg(xdg_config, ".config")?;
        let data_dir = resolve_xdg(xdg_data, ".local/share")?;
        let cache_dir = resolve_xdg(xdg_cache, ".cache")?;

        Ok(Self {
            mode: PathMode::Xdg,
            config_dir,
            data_dir,
            cache_dir,
        })
    }

    pub(crate) fn recipes_dir(&self) -> PathBuf {
        self.config_dir.join("recipes")
    }

    pub(crate) fn engines_dir(&self) -> PathBuf {
        self.data_dir.join("engines")
    }

    pub(crate) fn engines_wine_dir(&self) -> PathBuf {
        self.engines_dir().join("wine")
    }

    pub(crate) fn engines_dxmt_dir(&self) -> PathBuf {
        self.engines_dir().join("dxmt")
    }

    pub(crate) fn engines_d3dmetal_dir(&self) -> PathBuf {
        self.engines_dir().join("d3dmetal")
    }

    pub(crate) fn runtimes_dir(&self) -> PathBuf {
        self.data_dir.join("runtimes")
    }

    pub(crate) fn base_prefixes_dir(&self) -> PathBuf {
        self.data_dir.join("base_prefixes")
    }

    pub(crate) fn prefixes_dir(&self) -> PathBuf {
        self.data_dir.join("prefixes")
    }

    pub(crate) fn game_prefix_dir(&self, game_id: &str) -> PathBuf {
        self.prefixes_dir().join(game_id)
    }

    pub(crate) fn game_snapshots_dir(&self, game_id: &str) -> PathBuf {
        self.game_prefix_dir(game_id).join("snapshots")
    }

    pub(crate) fn game_snapshot_dir(&self, game_id: &str, snapshot_id: &str) -> PathBuf {
        self.game_snapshots_dir(game_id).join(snapshot_id)
    }

    pub(crate) fn downloads_dir(&self) -> PathBuf {
        self.cache_dir.join("downloads")
    }

    pub(crate) fn dxmt_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("dxmt-cache")
    }

    pub(crate) fn logs_dir(&self) -> PathBuf {
        self.cache_dir.join("logs")
    }

    pub(crate) fn tmp_dir(&self) -> PathBuf {
        self.cache_dir.join("tmp")
    }

    pub(crate) fn tools_dir(&self) -> PathBuf {
        self.cache_dir.join("tools")
    }

    pub fn winetricks_bin(&self) -> PathBuf {
        self.tools_dir().join("winetricks")
    }

    pub(crate) fn community_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("community")
    }

    pub(crate) fn community_index_file(&self) -> PathBuf {
        self.community_cache_dir().join("index.toml")
    }

    pub(crate) fn community_source_file(&self) -> PathBuf {
        self.community_cache_dir().join("source.toml")
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        let all_dirs = [
            self.config_dir.clone(),
            self.recipes_dir(),
            self.data_dir.clone(),
            self.engines_dir(),
            self.engines_wine_dir(),
            self.engines_dxmt_dir(),
            self.engines_d3dmetal_dir(),
            self.runtimes_dir(),
            self.base_prefixes_dir(),
            self.prefixes_dir(),
            self.cache_dir.clone(),
            self.downloads_dir(),
            self.dxmt_cache_dir(),
            self.logs_dir(),
            self.tmp_dir(),
        ];

        for dir in &all_dirs {
            fs::create_dir_all(dir).map_err(|source| PhotonError::Io {
                path: dir.clone(),
                source,
            })?;
        }

        let tm_excluded = [
            self.engines_wine_dir().parent().map(Path::to_path_buf),
            Some(self.runtimes_dir()),
            Some(self.base_prefixes_dir()),
            Some(self.prefixes_dir()),
            Some(self.cache_dir.clone()),
        ];

        for dir in tm_excluded.into_iter().flatten() {
            apply_tm_exclusion(&dir)?;
        }

        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn apply_tm_exclusion(path: &Path) -> Result<()> {
    let output = match std::process::Command::new("/usr/bin/xattr")
        .args(["-w", TM_EXCLUDE_ATTR, TM_EXCLUDE_PLIST])
        .arg(path)
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            warn!(path = %path.display(), error = %err, "failed to invoke /usr/bin/xattr for Time Machine exclusion");
            return Ok(());
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("{}", output.status)
        } else {
            stderr
        };
        warn!(
            path = %path.display(),
            detail = %detail,
            "filesystem rejected Time Machine exclusion xattr; continuing"
        );
    }

    Ok(())
}

pub(crate) fn absolutize_if_relative(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::path::absolute(path).map_err(|source| PhotonError::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn apply_tm_exclusion(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn photon_home_takes_precedence_over_xdg() {
        let paths = PhotonPaths::resolve_from_env(
            Some(Path::new("/tmp/custom-photon")),
            Some(Path::new("/xdg/config")),
            Some(Path::new("/xdg/data")),
            Some(Path::new("/xdg/cache")),
            Some(Path::new("/Users/example")),
        )
        .expect("resolve should succeed");

        assert_eq!(
            paths.mode,
            PathMode::PhotonHome(PathBuf::from("/tmp/custom-photon"))
        );
        assert_eq!(paths.config_dir, PathBuf::from("/tmp/custom-photon/config"));
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/custom-photon/data"));
        assert_eq!(paths.cache_dir, PathBuf::from("/tmp/custom-photon/cache"));
        assert_eq!(
            paths.recipes_dir(),
            PathBuf::from("/tmp/custom-photon/config/recipes")
        );
        assert_eq!(
            paths.game_prefix_dir("superposition"),
            PathBuf::from("/tmp/custom-photon/data/prefixes/superposition")
        );
    }

    #[test]
    fn empty_photon_home_falls_back_to_default_xdg() {
        let paths = PhotonPaths::resolve_from_env(
            Some(Path::new("")),
            None,
            None,
            None,
            Some(Path::new("/Users/example")),
        )
        .expect("resolve should succeed");

        assert_eq!(paths.mode, PathMode::Xdg);
        assert_eq!(
            paths.config_dir,
            PathBuf::from("/Users/example/.config/photon")
        );
        assert_eq!(
            paths.data_dir,
            PathBuf::from("/Users/example/.local/share/photon")
        );
        assert_eq!(
            paths.cache_dir,
            PathBuf::from("/Users/example/.cache/photon")
        );
    }

    #[test]
    fn custom_xdg_vars_are_respected() {
        let paths = PhotonPaths::resolve_from_env(
            None,
            Some(Path::new("/opt/cfg")),
            Some(Path::new("/opt/data")),
            Some(Path::new("/opt/cache")),
            None,
        )
        .expect("resolve should succeed");

        assert_eq!(paths.mode, PathMode::Xdg);
        assert_eq!(paths.config_dir, PathBuf::from("/opt/cfg/photon"));
        assert_eq!(paths.data_dir, PathBuf::from("/opt/data/photon"));
        assert_eq!(paths.cache_dir, PathBuf::from("/opt/cache/photon"));
    }

    #[test]
    fn missing_home_and_xdg_returns_error() {
        let err = PhotonPaths::resolve_from_env(None, None, None, None, None)
            .expect_err("resolve should fail");
        assert!(matches!(err, PhotonError::MissingHomeDir));
    }

    #[test]
    fn empty_xdg_vars_fall_back_to_home() {
        let paths = PhotonPaths::resolve_from_env(
            None,
            Some(Path::new("")),
            Some(Path::new("")),
            Some(Path::new("")),
            Some(Path::new("/Users/example")),
        )
        .expect("resolve should succeed");

        assert_eq!(paths.mode, PathMode::Xdg);
        assert_eq!(
            paths.config_dir,
            PathBuf::from("/Users/example/.config/photon")
        );
        assert_eq!(
            paths.data_dir,
            PathBuf::from("/Users/example/.local/share/photon")
        );
        assert_eq!(
            paths.cache_dir,
            PathBuf::from("/Users/example/.cache/photon")
        );
    }

    #[test]
    fn absolutize_if_relative_converts_relative_paths() {
        let rel = Path::new("./photon-rel-test");
        let abs = absolutize_if_relative(rel).expect("absolutize should succeed");
        assert!(abs.is_absolute());
        assert!(abs.ends_with("photon-rel-test"));

        let already = Path::new("/tmp/already-abs");
        assert_eq!(
            absolutize_if_relative(already).expect("abs"),
            PathBuf::from("/tmp/already-abs")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ensure_dirs_applies_time_machine_exclusion_xattr() {
        let tmp = TempDir::new().expect("create temp dir");
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None)
            .expect("resolve should succeed");

        paths.ensure_dirs().expect("ensure_dirs should succeed");

        for dir in [
            paths.engines_dir(),
            paths.runtimes_dir(),
            paths.base_prefixes_dir(),
            paths.prefixes_dir(),
            paths.cache_dir.clone(),
        ] {
            assert!(dir.is_dir(), "expected directory to exist: {}", dir.display());
            let out = std::process::Command::new("/usr/bin/xattr")
                .args(["-p", TM_EXCLUDE_ATTR])
                .arg(&dir)
                .output()
                .expect("run xattr -p");
            assert!(
                out.status.success(),
                "expected Time Machine xattr on {}",
                dir.display()
            );
            let value = String::from_utf8_lossy(&out.stdout);
            assert!(
                value.contains("<true/>"),
                "unexpected xattr value on {}: {value}",
                dir.display()
            );
        }
    }
}
