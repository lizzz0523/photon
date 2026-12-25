use std::path::Path;

use crate::backend::GraphicsBackend;
use crate::engine::WineEngine;
use crate::error::Result;
use crate::paths::PhotonPaths;
use crate::recipe::PrefixArch;

pub(crate) struct BuiltinBackend;

impl GraphicsBackend for BuiltinBackend {
    fn id(&self) -> &str {
        "builtin"
    }

    fn cache_key(&self) -> String {
        "builtin".to_string()
    }

    fn stamp(&self) -> Result<String> {
        Ok("builtin".to_string())
    }

    fn check_wine_compatibility(&self, _wine: &WineEngine) -> Result<()> {
        Ok(())
    }

    fn install_to_overlay(&self, _overlay_wine_root: &Path) -> Result<()> {
        Ok(())
    }

    fn install_to_prefix(&self, _prefix_dir: &Path, _arch: PrefixArch) -> Result<()> {
        Ok(())
    }

    fn dll_overrides(&self) -> Vec<(&'static str, &'static str)> {
        Vec::new()
    }

    fn env_vars(&self, _paths: &PhotonPaths, hud: bool) -> Vec<(String, String)> {
        if hud {
            vec![("MTL_HUD_ENABLED".to_string(), "1".to_string())]
        } else {
            Vec::new()
        }
    }
}
