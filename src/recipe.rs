use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{PhotonError, Result};

pub(crate) const SCHEMA_VERSION: u32 = 1;

const PROTECTED_ENV_KEYS: [&str; 13] = [
    "WINEPREFIX",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "DXMT_METAL_SHADER_CACHE_PATH",
    "WINEARCH",
    "WINEMSYNC",
    "WINEESYNC",
    "MTL_HUD_ENABLED",
    "WINELOADER",
    "WINESERVER",
    "WINE",
];

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Recipe {
    pub(crate) schema_version: u32,
    pub(crate) game: GameConfig,
    pub(crate) engine: EngineConfig,
    pub(crate) graphics: GraphicsConfig,
    #[serde(default)]
    pub(crate) prefix: PrefixConfig,
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) process_overrides: ProcessOverrides,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct GameConfig {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    pub(crate) exe: String,
    #[serde(default)]
    pub(crate) args: Vec<String>,
    #[serde(default)]
    pub(crate) workdir: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EngineConfig {
    pub(crate) wine: String,
    #[serde(default)]
    pub(crate) sync: SyncMode,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SyncMode {
    #[default]
    Auto,
    Msync,
    Esync,
    None,
}

impl SyncMode {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Msync => "msync",
            Self::Esync => "esync",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct GraphicsConfig {
    pub(crate) backend: GraphicsBackendKind,
    #[serde(default)]
    pub(crate) version: Option<String>,
    #[serde(default)]
    pub(crate) hud: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum GraphicsBackendKind {
    Dxmt,
    D3dmetal,
    Builtin,
}

impl GraphicsBackendKind {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Dxmt => "dxmt",
            Self::D3dmetal => "d3dmetal",
            Self::Builtin => "builtin",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct PrefixConfig {
    #[serde(default)]
    pub(crate) arch: PrefixArch,
    #[serde(default)]
    pub(crate) mode: PrefixMode,
    #[serde(default)]
    pub(crate) wait: PrefixWaitMode,
    #[serde(default)]
    pub(crate) headless_safe: bool,
    #[serde(default)]
    pub(crate) deps: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PrefixArch {
    #[default]
    Win64,
    Wow64,
}

impl PrefixArch {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Win64 => "win64",
            Self::Wow64 => "wow64",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PrefixMode {
    #[default]
    Exclusive,
    Shared,
}

impl PrefixMode {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::Shared => "shared",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PrefixWaitMode {
    #[default]
    Session,
    Process,
}

impl PrefixWaitMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Process => "process",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct ProcessOverrides {
    #[serde(default)]
    pub(crate) args: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub(crate) dll_overrides: BTreeMap<String, String>,
}

impl Recipe {
    pub(crate) fn parse_toml(input: &str) -> Result<Self> {
        let recipe: Self = toml::from_str(input).map_err(|e| {
            let mut msg = e.to_string();
            if input.contains("[meta]") && (input.contains("exe_rel") || input.contains("category")) {
                msg.push_str(
                    " (this looks like a community recipe template; use `photon recipe validate-all <dir>` or `photon recipe apply <id> [--game-dir <dir>]`)",
                );
            }
            PhotonError::InvalidRecipe(msg)
        })?;
        recipe.validate()?;
        Ok(recipe)
    }

    pub(crate) fn from_file(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path).map_err(|source| PhotonError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse_toml(&content)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(PhotonError::UnsupportedSchemaVersion {
                expected: SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }

        validate_game_id(&self.game.id)?;

        if self.game.exe.trim().is_empty() {
            return Err(PhotonError::InvalidRecipe(
                "game.exe must not be empty".to_string(),
            ));
        }

        if !validate_id(&self.engine.wine) {
            return Err(PhotonError::InvalidRecipe(format!(
                "invalid engine.wine id '{}': must be 1..=64 chars of [a-z0-9._-], not start with '.' or '-', and not contain '..'",
                self.engine.wine
            )));
        }

        if matches!(
            self.graphics.backend,
            GraphicsBackendKind::Dxmt | GraphicsBackendKind::D3dmetal
        ) {
            let backend_name = match self.graphics.backend {
                GraphicsBackendKind::Dxmt => "dxmt",
                GraphicsBackendKind::D3dmetal => "d3dmetal",
                GraphicsBackendKind::Builtin => "builtin",
            };
            let version = self
                .graphics
                .version
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    PhotonError::InvalidRecipe(format!(
                        "graphics.version is required when graphics.backend = \"{backend_name}\""
                    ))
                })?;
            if !validate_id(version) {
                return Err(PhotonError::InvalidRecipe(format!(
                    "invalid graphics.version id '{version}': must be 1..=64 chars of [a-z0-9._-], not start with '.' or '-', and not contain '..'"
                )));
            }
        } else if let Some(version) = self.graphics.version.as_deref()
            && !version.trim().is_empty()
            && !validate_id(version.trim())
        {
            return Err(PhotonError::InvalidRecipe(format!(
                "invalid graphics.version id '{version}'"
            )));
        }

        for key in self.env.keys() {
            if PROTECTED_ENV_KEYS
                .iter()
                .any(|protected| key.eq_ignore_ascii_case(protected))
            {
                let hint = match key.to_ascii_uppercase().as_str() {
                    "MTL_HUD_ENABLED" => "use graphics.hud or --hud/--no-hud",
                    "WINEMSYNC" | "WINEESYNC" => "use engine.sync",
                    "WINEARCH" => "use prefix.arch",
                    _ => "managed internally by Photon for prefix isolation",
                };
                return Err(PhotonError::InvalidRecipe(format!(
                    "env.{key} is protected ({hint})"
                )));
            }
        }

        let mut seen_arg_exes = std::collections::HashSet::new();
        for exe in self.process_overrides.args.keys() {
            validate_exe_name(exe)?;
            if !seen_arg_exes.insert(exe.to_ascii_lowercase()) {
                return Err(PhotonError::InvalidRecipe(format!(
                    "duplicate case-insensitive executable key '{exe}' in process_overrides.args"
                )));
            }
        }
        let mut seen_dll_exes = std::collections::HashSet::new();
        for (exe, spec) in &self.process_overrides.dll_overrides {
            validate_exe_name(exe)?;
            if !seen_dll_exes.insert(exe.to_ascii_lowercase()) {
                return Err(PhotonError::InvalidRecipe(format!(
                    "duplicate case-insensitive executable key '{exe}' in process_overrides.dll_overrides"
                )));
            }
            parse_dll_override_pairs(spec)?;
        }

        for dep in &self.prefix.deps {
            validate_dep_name(dep)?;
        }

        if self.prefix.mode == PrefixMode::Exclusive && self.prefix.wait == PrefixWaitMode::Process
        {
            return Err(PhotonError::InvalidRecipe(
                "[prefix].wait = \"process\" is only valid when [prefix].mode = \"shared\""
                    .to_string(),
            ));
        }

        Ok(())
    }
}

pub(crate) fn validate_dep_name(dep: &str) -> Result<()> {
    let valid_len = !dep.is_empty() && dep.len() <= 64;
    let valid_chars = dep
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let safe_prefix = !dep.starts_with('-') && !dep.starts_with('.');
    let safe_dots = !dep.contains("..");

    if valid_len && valid_chars && safe_prefix && safe_dots {
        Ok(())
    } else {
        Err(PhotonError::InvalidRecipe(format!(
            "invalid winetricks dependency name '{dep}': must be 1..=64 ASCII chars of [a-zA-Z0-9._-], not start with '-' or '.', and not contain '..'"
        )))
    }
}

fn validate_exe_name(name: &str) -> Result<()> {
    let valid_len = !name.is_empty() && name.len() <= 128;
    let has_forbidden = name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('"')
        || name.contains('=')
        || name.chars().any(|c| c == '\0' || c.is_control());

    if valid_len && !has_forbidden {
        Ok(())
    } else {
        Err(PhotonError::InvalidRecipe(format!(
            "invalid process_overrides executable name '{name}'"
        )))
    }
}

pub(crate) fn dll_override_to_registry_value(mode: &str) -> Result<&'static str> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "n" | "native" => Ok("native"),
        "b" | "builtin" => Ok("builtin"),
        "n,b" | "native,builtin" => Ok("native,builtin"),
        "b,n" | "builtin,native" => Ok("builtin,native"),
        "d" | "" => Ok(""),
        other => Err(PhotonError::InvalidRecipe(format!(
            "invalid DLL override mode '{other}' (expected n, b, n,b, b,n, native, builtin, d, or empty)"
        ))),
    }
}

pub(crate) fn parse_dll_override_pairs(spec: &str) -> Result<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    for segment in spec.split(';') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let (dll_list, mode) = segment.split_once('=').ok_or_else(|| {
            PhotonError::InvalidRecipe(format!(
                "invalid DLL override segment '{segment}' (expected dll=mode)"
            ))
        })?;
        let reg_mode = dll_override_to_registry_value(mode)?.to_string();
        for dll in dll_list.split(',') {
            let dll = dll.trim();
            if dll.is_empty() {
                continue;
            }
            if dll.contains('/')
                || dll.contains('\\')
                || dll.contains('"')
                || dll.chars().any(|c| c == '\0' || c.is_control())
            {
                return Err(PhotonError::InvalidRecipe(format!(
                    "invalid DLL name '{dll}' in override '{segment}'"
                )));
            }
            pairs.push((dll.to_string(), reg_mode.clone()));
        }
    }
    Ok(pairs)
}

/// Shared safe identifier validator for game IDs, engine IDs, and backend versions.
pub(crate) fn validate_id(id: &str) -> bool {
    let valid_len = !id.is_empty() && id.len() <= 64;
    let valid_chars = id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    let safe_prefix = !id.starts_with('.') && !id.starts_with('-');
    let safe_dots = !id.contains("..");

    valid_len && valid_chars && safe_prefix && safe_dots
}

pub(crate) fn validate_game_id(id: &str) -> Result<()> {
    if validate_id(id) {
        Ok(())
    } else {
        Err(PhotonError::InvalidGameId(id.to_string()))
    }
}

/// Merge base Wine DLL overrides with an optional user `WINEDLLOVERRIDES` string.
///
/// Supports semicolon-separated entries and comma-separated DLL lists
/// (e.g. `d3d11,d3d10core,dxgi=n,b`). User entries override base entries per DLL.
/// Output is deterministically sorted by DLL name via `BTreeMap`.
pub(crate) fn merge_dll_overrides(base: &[(&str, &str)], user_override: Option<&str>) -> String {
    let mut map: BTreeMap<String, String> = BTreeMap::new();

    for (dll, mode) in base {
        let dll = dll.trim();
        let mode = mode.trim();
        if !dll.is_empty() && !mode.is_empty() {
            map.insert(dll.to_string(), mode.to_string());
        }
    }

    if let Some(raw) = user_override {
        for segment in raw.split(';') {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }
            if let Some((dll_list, mode)) = segment.split_once('=') {
                let mode = mode.trim();
                for dll in dll_list.split(',') {
                    let dll = dll.trim();
                    if !dll.is_empty() {
                        map.insert(dll.to_string(), mode.to_string());
                    }
                }
            }
        }
    }

    map.into_iter()
        .map(|(dll, mode)| format!("{dll}={mode}"))
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_valid_v1_recipe() {
        let toml = r#"
schema_version = 1

[game]
id = "superposition"
name = "Unigine Superposition"
exe = "C:\\Program Files\\Unigine\\Superposition\\bin\\superposition.exe"
args = ["-mode", "dx11"]
workdir = "C:\\Program Files\\Unigine\\Superposition\\bin"

[engine]
wine = "wine-staging-11.23"
sync = "msync"

[graphics]
backend = "dxmt"
version = "v0.81"
hud = true

[prefix]
arch = "wow64"
mode = "shared"
headless_safe = true

[env]
WINEDLLOVERRIDES = "d3dcompiler_47=n,b"

[process_overrides.args]
"steamwebhelper.exe" = ["-no-cef-sandbox"]

[process_overrides.dll_overrides]
"launcher.exe" = "d3d11=b"
"#;

        let recipe = Recipe::parse_toml(toml).expect("valid recipe");
        assert_eq!(recipe.schema_version, 1);
        assert_eq!(recipe.game.id, "superposition");
        assert_eq!(recipe.game.name.as_deref(), Some("Unigine Superposition"));
        assert_eq!(
            recipe.game.exe,
            "C:\\Program Files\\Unigine\\Superposition\\bin\\superposition.exe"
        );
        assert_eq!(recipe.game.args, vec!["-mode", "dx11"]);
        assert_eq!(
            recipe.game.workdir.as_deref(),
            Some("C:\\Program Files\\Unigine\\Superposition\\bin")
        );
        assert_eq!(recipe.engine.wine, "wine-staging-11.23");
        assert_eq!(recipe.engine.sync, SyncMode::Msync);
        assert_eq!(recipe.graphics.backend, GraphicsBackendKind::Dxmt);
        assert_eq!(recipe.graphics.version.as_deref(), Some("v0.81"));
        assert!(recipe.graphics.hud);
        assert_eq!(recipe.prefix.arch, PrefixArch::Wow64);
        assert_eq!(recipe.prefix.mode, PrefixMode::Shared);
        assert!(recipe.prefix.headless_safe);
        assert_eq!(
            recipe.env.get("WINEDLLOVERRIDES").map(String::as_str),
            Some("d3dcompiler_47=n,b")
        );
        assert_eq!(
            recipe
                .process_overrides
                .args
                .get("steamwebhelper.exe")
                .map(Vec::as_slice),
            Some(&["-no-cef-sandbox".to_string()][..])
        );
        assert_eq!(
            recipe
                .process_overrides
                .dll_overrides
                .get("launcher.exe")
                .map(String::as_str),
            Some("d3d11=b")
        );
    }

    #[test]
    fn parses_minimal_builtin_recipe_with_defaults() {
        let toml = r#"
schema_version = 1

[game]
id = "hello_1.0-test"
exe = "cmd.exe"

[engine]
wine = "wine-staging-11.23"

[graphics]
backend = "builtin"
"#;

        let recipe = Recipe::parse_toml(toml).expect("valid minimal recipe");
        assert_eq!(recipe.engine.sync, SyncMode::Auto);
        assert!(!recipe.graphics.hud);
        assert_eq!(recipe.graphics.version, None);
        assert_eq!(recipe.prefix.arch, PrefixArch::Win64);
        assert_eq!(recipe.prefix.mode, PrefixMode::Exclusive);
        assert!(!recipe.prefix.headless_safe);
        assert!(recipe.game.args.is_empty());
        assert!(recipe.env.is_empty());
    }

    #[test]
    fn rejects_unsupported_schema_version() {
        let toml = r#"
schema_version = 2

[game]
id = "demo"
exe = "demo.exe"

[engine]
wine = "wine-staging-11.23"

[graphics]
backend = "builtin"
"#;
        let err = Recipe::parse_toml(toml).expect_err("should reject schema v2");
        assert!(matches!(
            err,
            PhotonError::UnsupportedSchemaVersion {
                expected: 1,
                actual: 2
            }
        ));
    }

    #[test]
    fn rejects_invalid_game_ids() {
        for bad in ["", "../etc", ".hidden", "-leading-dash", "BadCase", "a..b", "with space"] {
            let err = validate_game_id(bad).expect_err("should reject invalid id");
            assert!(
                matches!(err, PhotonError::InvalidGameId(_)),
                "expected InvalidGameId for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_whitespace_dxmt_version_and_unsafe_engine_ids() {
        let whitespace_ver = r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "wine-staging-11.23"
[graphics]
backend = "dxmt"
version = "   "
"#;
        assert!(matches!(
            Recipe::parse_toml(whitespace_ver),
            Err(PhotonError::InvalidRecipe(_))
        ));

        let traversal_wine = r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "../escape"
[graphics]
backend = "builtin"
"#;
        assert!(matches!(
            Recipe::parse_toml(traversal_wine),
            Err(PhotonError::InvalidRecipe(_))
        ));

        let traversal_dxmt = r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "wine-staging-11.23"
[graphics]
backend = "dxmt"
version = "../v0.81"
"#;
        assert!(matches!(
            Recipe::parse_toml(traversal_dxmt),
            Err(PhotonError::InvalidRecipe(_))
        ));
    }

    #[test]
    fn rejects_protected_env_keys() {
        for key in PROTECTED_ENV_KEYS {
            let toml = format!(
                r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "wine-staging-11.23"
[graphics]
backend = "builtin"
[env]
{key} = "override"
"#
            );
            let err = Recipe::parse_toml(&toml).expect_err("should reject protected env key");
            assert!(
                matches!(err, PhotonError::InvalidRecipe(ref m) if m.contains("protected")),
                "unexpected error for {key}: {err:?}"
            );
        }
    }

    #[test]
    fn rejects_dxmt_without_version() {
        let toml = r#"
schema_version = 1

[game]
id = "demo"
exe = "demo.exe"

[engine]
wine = "wine-staging-11.23"

[graphics]
backend = "dxmt"
"#;
        let err = Recipe::parse_toml(toml).expect_err("dxmt requires version");
        assert!(matches!(err, PhotonError::InvalidRecipe(_)));
    }

    #[test]
    fn merges_dll_overrides_deterministically() {
        let base = [
            ("d3d11", "n,b"),
            ("dxgi", "n,b"),
            ("winemenubuilder.exe", "d"),
        ];
        let merged = merge_dll_overrides(
            &base,
            Some(" ; d3d11,d3d10core=b ; d3dcompiler_47=n,b ; ; "),
        );
        assert_eq!(
            merged,
            "d3d10core=b;d3d11=b;d3dcompiler_47=n,b;dxgi=n,b;winemenubuilder.exe=d"
        );
    }

    #[test]
    fn merge_dll_overrides_handles_none_user_value() {
        let base = [("dxgi", "n,b"), ("d3d11", "n,b")];
        assert_eq!(merge_dll_overrides(&base, None), "d3d11=n,b;dxgi=n,b");
    }

    #[test]
    fn validates_process_overrides_exe_names_and_dll_modes() {
        assert!(validate_exe_name("Launcher.exe").is_ok());
        assert!(validate_exe_name("steamwebhelper.exe").is_ok());
        for bad in ["", "dir/app.exe", "C:\\app.exe", "..app.exe", "a\"b.exe", "a=b.exe", "bad\n.exe"] {
            assert!(validate_exe_name(bad).is_err(), "expected error for {bad:?}");
        }

        assert_eq!(dll_override_to_registry_value("n").unwrap(), "native");
        assert_eq!(dll_override_to_registry_value("native").unwrap(), "native");
        assert_eq!(dll_override_to_registry_value("b").unwrap(), "builtin");
        assert_eq!(dll_override_to_registry_value("builtin").unwrap(), "builtin");
        assert_eq!(dll_override_to_registry_value("n,b").unwrap(), "native,builtin");
        assert_eq!(dll_override_to_registry_value("b,n").unwrap(), "builtin,native");
        assert_eq!(dll_override_to_registry_value("d").unwrap(), "");
        assert_eq!(dll_override_to_registry_value("").unwrap(), "");
        assert!(dll_override_to_registry_value("bogus").is_err());

        let pairs = parse_dll_override_pairs("d3d11,dxgi=b; d3dcompiler_47=n,b; winmm=d").unwrap();
        assert_eq!(
            pairs,
            vec![
                ("d3d11".to_string(), "builtin".to_string()),
                ("dxgi".to_string(), "builtin".to_string()),
                ("d3dcompiler_47".to_string(), "native,builtin".to_string()),
                ("winmm".to_string(), "".to_string()),
            ]
        );
        assert!(parse_dll_override_pairs("missing_equals").is_err());

        // Reject case-insensitive duplicate exe keys in process_overrides
        let dup_toml = r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[process_overrides.dll_overrides]
"Launcher.exe" = "d3d11=b"
"launcher.exe" = "dxgi=b"
"#;
        let err = Recipe::parse_toml(dup_toml).expect_err("duplicate exe key");
        assert!(matches!(err, PhotonError::InvalidRecipe(ref m) if m.contains("duplicate")));
    }

    #[test]
    fn validates_prefix_deps_names() {
        assert!(validate_dep_name("vcrun2019").is_ok());
        assert!(validate_dep_name("d3dcompiler_47").is_ok());
        assert!(validate_dep_name("DXVK_1.0-test").is_ok());
        for bad in ["", "../bad", "-q", "has space", ".hidden", "a..b"] {
            assert!(
                validate_dep_name(bad).is_err(),
                "expected invalid dep error for {bad:?}"
            );
        }
    }

    #[test]
    fn validates_prefix_wait_mode() {
        let default_toml = r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
"#;
        let default_recipe = Recipe::parse_toml(default_toml).expect("default recipe");
        assert_eq!(default_recipe.prefix.wait, PrefixWaitMode::Session);

        let shared_process_toml = r#"
schema_version = 1
[game]
id = "steam"
exe = "steam.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[prefix]
mode = "shared"
wait = "process"
"#;
        let shared_recipe =
            Recipe::parse_toml(shared_process_toml).expect("shared + process should parse");
        assert_eq!(shared_recipe.prefix.mode, PrefixMode::Shared);
        assert_eq!(shared_recipe.prefix.wait, PrefixWaitMode::Process);
        assert_eq!(shared_recipe.prefix.wait.as_str(), "process");
        assert_eq!(PrefixWaitMode::Session.as_str(), "session");

        let exclusive_process_toml = r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[prefix]
mode = "exclusive"
wait = "process"
"#;
        let err =
            Recipe::parse_toml(exclusive_process_toml).expect_err("exclusive + process must fail");
        assert!(
            matches!(err, PhotonError::InvalidRecipe(ref m) if m.contains("[prefix].wait = \"process\"") && m.contains("shared")),
            "unexpected error: {err:?}"
        );

        let exclusive_session_toml = r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[prefix]
mode = "exclusive"
wait = "session"
"#;
        let exclusive_session =
            Recipe::parse_toml(exclusive_session_toml).expect("exclusive + session should parse");
        assert_eq!(exclusive_session.prefix.mode, PrefixMode::Exclusive);
        assert_eq!(exclusive_session.prefix.wait, PrefixWaitMode::Session);

        let bogus_wait_toml = r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[prefix]
mode = "shared"
wait = "bogus"
"#;
        assert!(matches!(
            Recipe::parse_toml(bogus_wait_toml),
            Err(PhotonError::InvalidRecipe(_))
        ));
    }

    #[test]
    fn parse_toml_gives_template_hint_for_in_prefix_template() {
        let in_prefix_tmpl = r#"
schema_version = 1
[meta]
id = "steam"
name = "Steam"
category = "game"
[game]
exe = "C:\\Program Files (x86)\\Steam\\steam.exe"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "dxmt"
version = "v0.81"
[prefix]
arch = "wow64"
mode = "shared"
"#;
        let err = Recipe::parse_toml(in_prefix_tmpl).expect_err("template must fail as Recipe");
        assert!(
            matches!(err, PhotonError::InvalidRecipe(ref m) if m.contains("community recipe template")),
            "expected template hint, got: {err:?}"
        );
    }
}
