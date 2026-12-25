pub(crate) mod builtin;
pub(crate) mod d3dmetal;
pub(crate) mod dxmt;

use std::path::Path;

use crate::engine::{WineEngine, load_d3dmetal_engine, load_dxmt_engine};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::recipe::{GraphicsBackendKind, PrefixArch, Recipe};

pub(crate) trait GraphicsBackend {
    fn id(&self) -> &str;
    fn cache_key(&self) -> String;
    fn stamp(&self) -> Result<String>;
    fn check_wine_compatibility(&self, wine: &WineEngine) -> Result<()>;
    fn install_to_overlay(&self, overlay_wine_root: &Path) -> Result<()>;
    fn install_to_prefix(&self, prefix_dir: &Path, arch: PrefixArch) -> Result<()>;
    fn dll_overrides(&self) -> Vec<(&'static str, &'static str)>;
    fn env_vars(&self, paths: &PhotonPaths, hud: bool) -> Vec<(String, String)>;
}

pub(crate) fn resolve_backend(paths: &PhotonPaths, recipe: &Recipe) -> Result<Box<dyn GraphicsBackend>> {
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
        GraphicsBackendKind::D3dmetal => {
            let version = recipe
                .graphics
                .version
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    PhotonError::InvalidRecipe(
                        "graphics.version is required when graphics.backend = \"d3dmetal\""
                            .to_string(),
                    )
                })?;
            let engine = load_d3dmetal_engine(paths, version)?;
            Ok(Box::new(d3dmetal::D3dMetalBackend::new(engine)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{EngineKind, write_toml_file};
    use crate::recipe::{
        EngineConfig, GameConfig, GraphicsConfig, PrefixConfig, SCHEMA_VERSION, SyncMode,
    };
    use std::fs;
    use tempfile::TempDir;

    fn sample_recipe(backend: GraphicsBackendKind, version: Option<&str>) -> Recipe {
        Recipe {
            schema_version: SCHEMA_VERSION,
            game: GameConfig {
                id: "demo".to_string(),
                name: None,
                exe: "demo.exe".to_string(),
                args: Vec::new(),
                workdir: None,
            },
            engine: EngineConfig {
                wine: "mock-wine".to_string(),
                sync: SyncMode::Auto,
            },
            graphics: GraphicsConfig {
                backend,
                version: version.map(str::to_string),
                hud: false,
            },
            prefix: PrefixConfig::default(),
            env: Default::default(),
            process_overrides: Default::default(),
        }
    }

    #[test]
    fn resolve_backend_dispatches_builtin_and_dxmt() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();

        let builtin = resolve_backend(&paths, &sample_recipe(GraphicsBackendKind::Builtin, None))
            .expect("resolve builtin");
        assert_eq!(builtin.id(), "builtin");
        assert_eq!(builtin.cache_key(), "builtin");
        assert!(builtin.dll_overrides().is_empty());
        assert_eq!(
            builtin.env_vars(&paths, true),
            vec![("MTL_HUD_ENABLED".to_string(), "1".to_string())]
        );
        assert!(builtin.env_vars(&paths, false).is_empty());

        let dxmt_dir = paths.engines_dxmt_dir().join("v0.81");
        fs::create_dir_all(&dxmt_dir).unwrap();
        let dxmt_meta = crate::engine::DxmtEngine {
            id: "v0.81".to_string(),
            kind: EngineKind::Dxmt,
            version: "v0.81".to_string(),
            root: ".".to_string(),
            supports_64bit: true,
            supports_32bit: true,
            sha256: None,
        };
        write_toml_file(&dxmt_dir.join(crate::engine::ENGINE_MANIFEST), &dxmt_meta).unwrap();

        let dxmt = resolve_backend(
            &paths,
            &sample_recipe(GraphicsBackendKind::Dxmt, Some("v0.81")),
        )
        .expect("resolve dxmt");
        assert_eq!(dxmt.id(), "dxmt");
        assert_eq!(dxmt.cache_key(), "dxmt-v0.81");
        assert!(dxmt.dll_overrides().contains(&("d3d11", "n,b")));
        let vars = dxmt.env_vars(&paths, true);
        assert!(vars.iter().any(|(k, _)| k == "DXMT_METAL_SHADER_CACHE_PATH"));
        assert!(vars.iter().any(|(k, v)| k == "MTL_HUD_ENABLED" && v == "1"));

        let d3d_dir = paths.engines_d3dmetal_dir().join("gptk2");
        fs::create_dir_all(&d3d_dir).unwrap();
        let d3d_meta = crate::engine::D3dMetalEngine {
            id: "gptk2".to_string(),
            kind: EngineKind::D3dmetal,
            version: "gptk2".to_string(),
            source_path: tmp.path().to_path_buf(),
            external_dir: tmp.path().join("external"),
            wine_x64_dir: tmp.path().join("wine/x86_64-windows"),
            dll_files: vec!["d3d12.dll".to_string(), "d3d11.dll".to_string()],
        };
        write_toml_file(&d3d_dir.join(crate::engine::ENGINE_MANIFEST), &d3d_meta).unwrap();
        let d3d = resolve_backend(
            &paths,
            &sample_recipe(GraphicsBackendKind::D3dmetal, Some("gptk2")),
        )
        .expect("resolve d3dmetal");
        assert_eq!(d3d.id(), "d3dmetal");
        assert_eq!(d3d.cache_key(), "d3dmetal-gptk2");
    }
}
