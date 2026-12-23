pub mod builtin;
pub mod dxmt;

use std::path::Path;

use crate::engine::{WineEngine, load_dxmt_engine};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::recipe::{GraphicsBackendKind, PrefixArch, Recipe};

pub trait GraphicsBackend {
    fn id(&self) -> &str;
    fn cache_key(&self) -> String;
    fn check_wine_compatibility(&self, wine: &WineEngine) -> Result<()>;
    fn install_to_overlay(&self, overlay_wine_root: &Path) -> Result<()>;
    fn install_to_prefix(&self, prefix_dir: &Path, arch: PrefixArch) -> Result<()>;
    fn dll_overrides(&self) -> Vec<(&'static str, &'static str)>;
    fn env_vars(&self, paths: &PhotonPaths, hud: bool) -> Vec<(String, String)>;
}

pub fn resolve_backend(paths: &PhotonPaths, recipe: &Recipe) -> Result<Box<dyn GraphicsBackend>> {
    match recipe.graphics.backend {
        GraphicsBackendKind::Builtin => Ok(Box::new(builtin::BuiltinBackend)),
        GraphicsBackendKind::Dxmt => {
            let version = recipe
                .graphics
                .version
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    PhotonError::InvalidRecipe(
                        "graphics.version is required when graphics.backend = \"dxmt\"".to_string(),
                    )
                })?;
            let engine = load_dxmt_engine(paths, version)?;
            let root = engine.root_path(paths);
            Ok(Box::new(dxmt::DxmtBackend::new(engine.id, root)))
        }
    }
}
