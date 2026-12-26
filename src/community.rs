use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::engine::{read_toml_file, unique_staging_path};
use crate::error::{PhotonError, Result};
use crate::paths::{PhotonPaths, absolutize_if_relative};
use crate::prefix::PrefixCloneSource;
use crate::recipe::{
    EngineConfig, GameConfig, GraphicsBackendKind, GraphicsConfig, PrefixArch, PrefixConfig,
    ProcessOverrides, Recipe, SCHEMA_VERSION, validate_id,
};

pub(crate) const DEFAULT_RECIPES_SOURCE: &str =
    "https://raw.githubusercontent.com/lizzz0523/photon/main/recipes";

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RecipeCategory {
    Game,
    Benchmark,
    Launcher,
}

impl RecipeCategory {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Benchmark => "benchmark",
            Self::Launcher => "launcher",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct TemplateMeta {
    id: String,
    name: String,
    category: RecipeCategory,
    #[serde(default)]
    steam_app_id: Option<u32>,
    #[serde(default)]
    recommended_from_prefix: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    verified_os: Option<String>,
    #[serde(default)]
    verified_chip: Option<String>,
    #[serde(default)]
    notes: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct TemplateGameConfig {
    #[serde(default)]
    exe_rel: Option<String>,
    #[serde(default)]
    exe: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    workdir_rel: Option<String>,
    #[serde(default)]
    workdir: Option<String>,
}

enum TemplateLaunchTarget<'a> {
    HostDir {
        exe_rel: &'a str,
        workdir_rel: Option<&'a str>,
    },
    InPrefix {
        exe: &'a str,
        workdir: Option<&'a str>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct RecipeTemplate {
    schema_version: u32,
    meta: TemplateMeta,
    game: TemplateGameConfig,
    engine: EngineConfig,
    graphics: GraphicsConfig,
    #[serde(default)]
    prefix: PrefixConfig,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    process_overrides: ProcessOverrides,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct RecipeIndexEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) category: RecipeCategory,
    path: String,
    sha256: String,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    pub(crate) wine: String,
    pub(crate) backend: GraphicsBackendKind,
    pub(crate) arch: PrefixArch,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct RecipeIndex {
    schema_version: u32,
    pub(crate) entries: Vec<RecipeIndexEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct SourceRecord {
    source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplyResult {
    pub(crate) id: String,
    pub(crate) output_path: PathBuf,
    pub(crate) sha256: String,
    pub(crate) warnings: Vec<String>,
    pub(crate) next_steps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoValidationReport {
    pub(crate) entry_count: usize,
    pub(crate) validated_ids: Vec<String>,
}

fn sha256_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_safe_rel_path(raw: &str, field: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must not be empty"
        )));
    }
    if trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must not contain control characters"
        )));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must be relative without a Windows drive prefix: '{trimmed}'"
        )));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must be relative, not absolute: '{trimmed}'"
        )));
    }
    let normalized = trimmed.replace('\\', "/");
    for comp in Path::new(&normalized).components() {
        if matches!(comp, Component::ParentDir | Component::RootDir) {
            return Err(PhotonError::InvalidRecipe(format!(
                "{field} must not escape parent directories: '{trimmed}'"
            )));
        }
    }
    Ok(())
}

fn validate_in_prefix_win_path(raw: &str, field: &str) -> Result<()> {
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must not contain control characters"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must not be empty"
        )));
    }
    let bytes = trimmed.as_bytes();
    if !(bytes.len() >= 3
        && bytes[0].eq_ignore_ascii_case(&b'c')
        && bytes[1] == b':'
        && bytes[2] == b'\\')
    {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must be an in-prefix Windows path starting with 'C:\\': '{trimmed}'"
        )));
    }
    let rest = &trimmed[3..];
    if rest.is_empty() {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must specify a path beneath 'C:\\': '{trimmed}'"
        )));
    }
    if rest.contains(':') {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must not contain ':' after drive prefix: '{trimmed}'"
        )));
    }
    if rest.contains('/') {
        return Err(PhotonError::InvalidRecipe(format!(
            "{field} must use backslash separators ('\\') beneath 'C:\\': '{trimmed}'"
        )));
    }
    for seg in rest.split('\\') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(PhotonError::InvalidRecipe(format!(
                "{field} contains invalid path segment '{seg}': '{trimmed}'"
            )));
        }
    }
    Ok(())
}

fn in_prefix_win_path_to_host_path(prefix_dir: &Path, win_path: &str) -> Result<PathBuf> {
    validate_in_prefix_win_path(win_path, "game.exe")?;
    let rest = &win_path.trim()[3..];
    let mut path = prefix_dir.join("pfx").join("drive_c");
    for seg in rest.split('\\') {
        path.push(seg);
    }
    Ok(path)
}

impl TemplateGameConfig {
    fn launch_target(&self) -> Result<TemplateLaunchTarget<'_>> {
        match (self.exe_rel.as_deref(), self.exe.as_deref()) {
            (Some(_), Some(_)) => Err(PhotonError::InvalidRecipe(
                "game.exe and game.exe_rel are mutually exclusive".to_string(),
            )),
            (None, None) => Err(PhotonError::InvalidRecipe(
                "either game.exe_rel or game.exe must be specified".to_string(),
            )),
            (Some(exe_rel), None) => {
                if self.workdir.is_some() {
                    return Err(PhotonError::InvalidRecipe(
                        "game.workdir cannot be combined with game.exe_rel; use game.workdir_rel"
                            .to_string(),
                    ));
                }
                validate_safe_rel_path(exe_rel, "game.exe_rel")?;
                if let Some(wd) = self.workdir_rel.as_deref() {
                    validate_safe_rel_path(wd, "game.workdir_rel")?;
                }
                Ok(TemplateLaunchTarget::HostDir {
                    exe_rel,
                    workdir_rel: self.workdir_rel.as_deref(),
                })
            }
            (None, Some(exe)) => {
                if self.workdir_rel.is_some() {
                    return Err(PhotonError::InvalidRecipe(
                        "game.workdir_rel cannot be combined with game.exe; use game.workdir"
                            .to_string(),
                    ));
                }
                validate_in_prefix_win_path(exe, "game.exe")?;
                if let Some(wd) = self.workdir.as_deref() {
                    validate_in_prefix_win_path(wd, "game.workdir")?;
                }
                Ok(TemplateLaunchTarget::InPrefix {
                    exe,
                    workdir: self.workdir.as_deref(),
                })
            }
        }
    }
}

impl RecipeTemplate {
    fn parse_toml(input: &str) -> Result<Self> {
        let tmpl: Self =
            toml::from_str(input).map_err(|e| PhotonError::InvalidRecipe(e.to_string()))?;
        tmpl.validate()?;
        Ok(tmpl)
    }

    fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(PhotonError::UnsupportedSchemaVersion {
                expected: SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        if !validate_id(&self.meta.id) {
            return Err(PhotonError::InvalidGameId(self.meta.id.clone()));
        }
        if self.meta.name.trim().is_empty() {
            return Err(PhotonError::InvalidRecipe(
                "meta.name must not be empty".to_string(),
            ));
        }
        if let Some(raw_src) = self.meta.recommended_from_prefix.as_deref() {
            let parsed = PrefixCloneSource::parse(raw_src).map_err(|e| {
                PhotonError::InvalidRecipe(format!(
                    "invalid meta.recommended_from_prefix '{raw_src}': {e}"
                ))
            })?;
            if parsed.game_id == self.meta.id && parsed.snapshot_id.is_none() {
                return Err(PhotonError::InvalidRecipe(format!(
                    "meta.recommended_from_prefix '{raw_src}' cannot reference itself without a snapshot"
                )));
            }
        }

        let (exe, workdir) = match self.game.launch_target()? {
            TemplateLaunchTarget::HostDir {
                exe_rel,
                workdir_rel,
            } => (
                exe_rel.trim().to_string(),
                workdir_rel.map(|wd| wd.trim().to_string()),
            ),
            TemplateLaunchTarget::InPrefix { exe, workdir } => (
                exe.trim().to_string(),
                workdir.map(|wd| wd.trim().to_string()),
            ),
        };

        // Materialize a dummy Recipe to reuse all Recipe::validate() checks.
        let dummy = Recipe {
            schema_version: self.schema_version,
            game: GameConfig {
                id: self.meta.id.clone(),
                name: Some(self.meta.name.clone()),
                exe,
                args: self.game.args.clone(),
                workdir,
            },
            engine: self.engine.clone(),
            graphics: self.graphics.clone(),
            prefix: self.prefix.clone(),
            env: self.env.clone(),
            process_overrides: self.process_overrides.clone(),
        };
        dummy.validate()
    }

    fn materialize(&self, game_dir: Option<&Path>) -> Result<Recipe> {
        self.validate()?;
        let (exe, workdir) = match self.game.launch_target()? {
            TemplateLaunchTarget::HostDir {
                exe_rel,
                workdir_rel,
            } => {
                let Some(dir) = game_dir else {
                    return Err(PhotonError::InvalidInput(format!(
                        "recipe '{}' requires --game-dir <dir> to bind '{}'",
                        self.meta.id,
                        exe_rel.trim()
                    )));
                };
                let abs_dir = absolutize_if_relative(dir)?;
                let exe = abs_dir
                    .join(exe_rel.trim().replace('\\', "/"))
                    .display()
                    .to_string();
                let workdir = workdir_rel.map(|wd| {
                    abs_dir
                        .join(wd.trim().replace('\\', "/"))
                        .display()
                        .to_string()
                });
                (exe, workdir)
            }
            TemplateLaunchTarget::InPrefix { exe, workdir } => {
                if game_dir.is_some() {
                    return Err(PhotonError::InvalidInput(format!(
                        "recipe '{}' uses an in-prefix executable ('{}') and does not accept --game-dir",
                        self.meta.id,
                        exe.trim()
                    )));
                }
                (
                    exe.trim().to_string(),
                    workdir.map(|wd| wd.trim().to_string()),
                )
            }
        };

        let recipe = Recipe {
            schema_version: self.schema_version,
            game: GameConfig {
                id: self.meta.id.clone(),
                name: Some(self.meta.name.clone()),
                exe,
                args: self.game.args.clone(),
                workdir,
            },
            engine: self.engine.clone(),
            graphics: self.graphics.clone(),
            prefix: self.prefix.clone(),
            env: self.env.clone(),
            process_overrides: self.process_overrides.clone(),
        };
        recipe.validate()?;
        Ok(recipe)
    }
}

impl RecipeIndex {
    fn parse_toml(input: &str) -> Result<Self> {
        let index: Self =
            toml::from_str(input).map_err(|e| PhotonError::InvalidRecipe(e.to_string()))?;
        index.validate()?;
        Ok(index)
    }

    fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(PhotonError::UnsupportedSchemaVersion {
                expected: SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        let mut seen_ids = HashSet::new();
        let mut seen_paths = HashSet::new();
        for entry in &self.entries {
            if !validate_id(&entry.id) {
                return Err(PhotonError::InvalidGameId(entry.id.clone()));
            }
            if !seen_ids.insert(entry.id.clone()) {
                return Err(PhotonError::InvalidRecipe(format!(
                    "duplicate recipe id in index.toml: '{}'",
                    entry.id
                )));
            }
            if entry.name.trim().is_empty() {
                return Err(PhotonError::InvalidRecipe(format!(
                    "recipe index entry '{}' has empty name",
                    entry.id
                )));
            }
            validate_safe_rel_path(&entry.path, "index.entries.path")?;
            if entry.path != entry.path.trim()
                || entry.path.contains(['\\', '?', '#'])
            {
                return Err(PhotonError::InvalidRecipe(format!(
                    "recipe index path contains disallowed characters: '{}'",
                    entry.path
                )));
            }
            if !entry.path.ends_with(".toml") {
                return Err(PhotonError::InvalidRecipe(format!(
                    "recipe index path must end with .toml: '{}'",
                    entry.path
                )));
            }
            if !seen_paths.insert(entry.path.clone()) {
                return Err(PhotonError::InvalidRecipe(format!(
                    "duplicate recipe path in index.toml: '{}'",
                    entry.path
                )));
            }
            if !is_valid_sha256_hex(&entry.sha256) {
                return Err(PhotonError::InvalidRecipe(format!(
                    "recipe index entry '{}' has invalid sha256 '{}'",
                    entry.id, entry.sha256
                )));
            }
        }
        Ok(())
    }
}

fn is_http_source(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

const MAX_REMOTE_RECIPE_BYTES: u64 = 4 * 1024 * 1024;

fn fetch_source_bytes(source: &str, rel_path: &str, use_proxy: bool) -> Result<Vec<u8>> {
    validate_safe_rel_path(rel_path, "source rel_path")?;
    if is_http_source(source) {
        if let Some(rest) = source.strip_prefix("http://") {
            let host = rest.split(['/', ':', '?']).next().unwrap_or("");
            let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
            if !is_loopback {
                warn!(
                    source = %source,
                    "fetching community recipes over plain HTTP (prefer HTTPS)"
                );
            }
        }
        let base = source.trim_end_matches('/');
        let url = format!("{base}/{rel_path}");
        let mut builder = ureq::Agent::config_builder()
            .max_redirects(10)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_body(None)
            .timeout_per_read(Some(Duration::from_secs(30)));
        if use_proxy {
            builder = builder.proxy(ureq::Proxy::try_from_env());
        } else {
            builder = builder.proxy(None);
        }
        let agent: ureq::Agent = builder.build().into();
        let resp = agent
            .get(&url)
            .call()
            .map_err(|e| PhotonError::DownloadFailed {
                url: url.clone(),
                details: e.to_string(),
            })?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(PhotonError::DownloadFailed {
                url,
                details: format!("unexpected HTTP status {status}"),
            });
        }
        let mut bytes = Vec::new();
        resp.into_body()
            .into_reader()
            .take(MAX_REMOTE_RECIPE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| PhotonError::DownloadFailed {
                url: url.clone(),
                details: e.to_string(),
            })?;
        if (bytes.len() as u64) > MAX_REMOTE_RECIPE_BYTES {
            return Err(PhotonError::DownloadFailed {
                url,
                details: format!(
                    "remote recipe file exceeded {MAX_REMOTE_RECIPE_BYTES} byte limit"
                ),
            });
        }
        Ok(bytes)
    } else {
        let base = Path::new(source);
        let mut cur = base.to_path_buf();
        for comp in Path::new(rel_path).components() {
            if let Component::Normal(seg) = comp {
                cur.push(seg);
                let meta = fs::symlink_metadata(&cur).map_err(|source| PhotonError::Io {
                    path: cur.clone(),
                    source,
                })?;
                if meta.file_type().is_symlink() {
                    return Err(PhotonError::InvalidRecipe(format!(
                        "refusing to traverse symlinked recipe path: {}",
                        cur.display()
                    )));
                }
            }
        }
        fs::read(&cur).map_err(|source| PhotonError::Io { path: cur, source })
    }
}

fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| PhotonError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let label = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("recipe");
    let staging = unique_staging_path(parent, label);
    fs::write(&staging, bytes).map_err(|source| PhotonError::Io {
        path: staging.clone(),
        source,
    })?;
    fs::rename(&staging, dest).map_err(|source| {
        let _ = fs::remove_file(&staging);
        PhotonError::Io {
            path: dest.to_path_buf(),
            source,
        }
    })
}

pub(crate) fn sync_index(paths: &PhotonPaths, source: &str, use_proxy: bool) -> Result<RecipeIndex> {
    let bytes = fetch_source_bytes(source, "index.toml", use_proxy)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| PhotonError::InvalidRecipe(format!("index.toml is not valid UTF-8: {e}")))?;
    let index = RecipeIndex::parse_toml(text)?;

    let cache_dir = paths.community_cache_dir();
    fs::create_dir_all(&cache_dir).map_err(|source| PhotonError::Io {
        path: cache_dir,
        source,
    })?;
    atomic_write_bytes(&paths.community_index_file(), &bytes)?;
    let src_rec = SourceRecord {
        source: source.to_string(),
    };
    let encoded = toml::to_string_pretty(&src_rec)
        .map_err(|e| PhotonError::InvalidRecipe(format!("source.toml encode failed: {e}")))?;
    atomic_write_bytes(&paths.community_source_file(), encoded.as_bytes())?;
    Ok(index)
}

pub(crate) fn load_cached_index(paths: &PhotonPaths) -> Result<(String, RecipeIndex)> {
    let index_path = paths.community_index_file();
    if !index_path.is_file() {
        return Err(PhotonError::InvalidInput(
            "community recipe index not synced yet; run `photon recipe sync` first".to_string(),
        ));
    }
    let index: RecipeIndex = read_toml_file(&index_path)?;
    index.validate()?;

    let source_path = paths.community_source_file();
    let source = if source_path.is_file() {
        read_toml_file::<SourceRecord>(&source_path)
            .map(|r| r.source)
            .unwrap_or_else(|_| DEFAULT_RECIPES_SOURCE.to_string())
    } else {
        DEFAULT_RECIPES_SOURCE.to_string()
    };

    Ok((source, index))
}

pub(crate) fn search_index<'a>(index: &'a RecipeIndex, query: Option<&str>) -> Vec<&'a RecipeIndexEntry> {
    let q = query.map(|s| s.trim().to_ascii_lowercase());
    index
        .entries
        .iter()
        .filter(|entry| {
            let Some(needle) = q.as_deref().filter(|s| !s.is_empty()) else {
                return true;
            };
            entry.id.to_ascii_lowercase().contains(needle)
                || entry.name.to_ascii_lowercase().contains(needle)
                || entry.category.as_str().contains(needle)
                || entry
                    .tags
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(needle))
        })
        .collect()
}

pub(crate) fn apply_recipe(
    paths: &PhotonPaths,
    id: &str,
    game_dir: Option<&Path>,
    source_override: Option<&str>,
    force: bool,
    use_proxy: bool,
) -> Result<ApplyResult> {
    if !validate_id(id) {
        return Err(PhotonError::InvalidGameId(id.to_string()));
    }

    let (source, index) = if let Some(src) = source_override {
        // Fetch index in memory without overwriting the user's cached community index.
        let idx_bytes = fetch_source_bytes(src, "index.toml", use_proxy)?;
        let idx_text = std::str::from_utf8(&idx_bytes).map_err(|e| {
            PhotonError::InvalidRecipe(format!("index.toml is not valid UTF-8: {e}"))
        })?;
        (src.to_string(), RecipeIndex::parse_toml(idx_text)?)
    } else {
        load_cached_index(paths)?
    };

    let entry = index
        .entries
        .iter()
        .find(|e| e.id == id)
        .ok_or_else(|| PhotonError::InvalidInput(format!("recipe '{id}' not found in index")))?;

    let output_path = paths.recipes_dir().join(format!("{id}.toml"));
    if fs::symlink_metadata(&output_path).is_ok() && !force {
        return Err(PhotonError::InvalidInput(format!(
            "local recipe already exists at {} (pass --force to overwrite)",
            output_path.display()
        )));
    }

    let raw_bytes = fetch_source_bytes(&source, &entry.path, use_proxy)?;
    let actual_sha256 = sha256_hex_lower(&raw_bytes);
    if !actual_sha256.eq_ignore_ascii_case(&entry.sha256) {
        return Err(PhotonError::ChecksumMismatch {
            expected: entry.sha256.clone(),
            actual: actual_sha256,
        });
    }

    let text = std::str::from_utf8(&raw_bytes).map_err(|e| {
        PhotonError::InvalidRecipe(format!("recipe '{}' is not valid UTF-8: {e}", entry.path))
    })?;
    let template = RecipeTemplate::parse_toml(text)?;
    if template.meta.id != entry.id {
        return Err(PhotonError::InvalidRecipe(format!(
            "template meta.id '{}' does not match index id '{}'",
            template.meta.id, entry.id
        )));
    }

    let recipe = template.materialize(game_dir)?;
    let encoded = toml::to_string_pretty(&recipe)
        .map_err(|e| PhotonError::InvalidRecipe(format!("failed encoding recipe: {e}")))?;
    atomic_write_bytes(&output_path, encoded.as_bytes())?;

    let mut warnings = Vec::new();
    let mut next_steps = Vec::new();
    match template.game.launch_target()? {
        TemplateLaunchTarget::HostDir { .. } => {
            if let Some(dir) = game_dir {
                if !dir.is_dir() {
                    warnings.push(format!(
                        "game directory does not exist yet: {} (create or extract game files here before running)",
                        dir.display()
                    ));
                } else if !Path::new(&recipe.game.exe).is_file() {
                    warnings.push(format!(
                        "resolved executable not found: {} (verify --game-dir or edit exe in {})",
                        recipe.game.exe,
                        output_path.display()
                    ));
                }
            }
            next_steps.push(format!("photon init {id} && photon run {id}"));
        }
        TemplateLaunchTarget::InPrefix { exe, .. } => {
            if let Some(raw_src) = template.meta.recommended_from_prefix.as_deref() {
                let src = PrefixCloneSource::parse(raw_src)?;
                let src_pfx = match src.snapshot_id.as_deref() {
                    Some(snap) => paths.game_snapshot_dir(&src.game_id, snap).join("pfx"),
                    None => paths.game_prefix_dir(&src.game_id).join("pfx"),
                };
                if src_pfx.is_dir() {
                    next_steps.push(format!(
                        "photon init {id} --from-prefix {raw_src} --skip-deps"
                    ));
                    next_steps.push(format!("photon run {id}"));
                } else {
                    warnings.push(format!(
                        "recommended base prefix '{raw_src}' was not found locally"
                    ));
                    let base_pfx_exists = paths.game_prefix_dir(&src.game_id).join("pfx").is_dir();
                    if !base_pfx_exists {
                        let base_recipe_exists = paths
                            .recipes_dir()
                            .join(format!("{}.toml", src.game_id))
                            .is_file();
                        if !base_recipe_exists {
                            next_steps.push(format!("photon recipe apply {}", src.game_id));
                        }
                        next_steps.push(format!("photon init {}", src.game_id));
                    }
                    next_steps.push(format!(
                        "install and sign in inside '{}', then exit cleanly",
                        src.game_id
                    ));
                    if let Some(snap) = src.snapshot_id.as_deref() {
                        next_steps.push(format!(
                            "photon prefix snapshot create {} --name {snap}",
                            src.game_id
                        ));
                    }
                    next_steps.push(format!(
                        "photon init {id} --from-prefix {raw_src} --skip-deps"
                    ));
                    next_steps.push(format!("photon run {id}"));
                }
            } else {
                let host_exe = in_prefix_win_path_to_host_path(&paths.game_prefix_dir(id), exe)?;
                if !host_exe.is_file() {
                    next_steps.push(format!("photon init {id}"));
                    if let Some(notes) = template
                        .meta
                        .notes
                        .as_deref()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                    {
                        next_steps.push(notes.to_string());
                    }
                } else {
                    next_steps.push(format!("photon run {id}"));
                }
            }
        }
    }

    Ok(ApplyResult {
        id: id.to_string(),
        output_path,
        sha256: actual_sha256,
        warnings,
        next_steps,
    })
}

fn collect_toml_files_no_follow(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(|source| PhotonError::Io {
        path: dir.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| PhotonError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|source| PhotonError::Io {
            path: path.clone(),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(PhotonError::InvalidRecipe(format!(
                "symlinks are not allowed inside recipes repo: {}",
                path.display()
            )));
        }
        if meta.is_dir() {
            collect_toml_files_no_follow(root, &path, out)?;
        } else if meta.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("toml")
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str != "index.toml" {
                out.push(rel_str);
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_recipes_repo(repo_dir: &Path) -> Result<RepoValidationReport> {
    let index_path = repo_dir.join("index.toml");
    let index_meta = fs::symlink_metadata(&index_path).map_err(|source| PhotonError::Io {
        path: index_path.clone(),
        source,
    })?;
    if index_meta.file_type().is_symlink() || !index_meta.is_file() {
        return Err(PhotonError::InvalidRecipe(format!(
            "invalid index.toml at {}",
            index_path.display()
        )));
    }

    let index_text = fs::read_to_string(&index_path).map_err(|source| PhotonError::Io {
        path: index_path,
        source,
    })?;
    let index = RecipeIndex::parse_toml(&index_text)?;

    let mut all_files = Vec::new();
    collect_toml_files_no_follow(repo_dir, repo_dir, &mut all_files)?;
    let indexed_paths: HashSet<&str> = index.entries.iter().map(|e| e.path.as_str()).collect();
    for file in &all_files {
        if !indexed_paths.contains(file.as_str()) {
            return Err(PhotonError::InvalidRecipe(format!(
                "orphan recipe file not listed in index.toml: '{file}'"
            )));
        }
    }

    let indexed_ids: HashSet<&str> = index.entries.iter().map(|e| e.id.as_str()).collect();
    let mut validated_ids = Vec::with_capacity(index.entries.len());
    for entry in &index.entries {
        let full = repo_dir.join(&entry.path);
        let meta = fs::symlink_metadata(&full).map_err(|source| PhotonError::Io {
            path: full.clone(),
            source,
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(PhotonError::InvalidRecipe(format!(
                "recipe file must be a regular file (no symlinks): '{}'",
                entry.path
            )));
        }

        let bytes = fs::read(&full).map_err(|source| PhotonError::Io { path: full, source })?;
        let actual_sha256 = sha256_hex_lower(&bytes);
        if !actual_sha256.eq_ignore_ascii_case(&entry.sha256) {
            return Err(PhotonError::ChecksumMismatch {
                expected: entry.sha256.clone(),
                actual: actual_sha256,
            });
        }

        let text = std::str::from_utf8(&bytes).map_err(|e| {
            PhotonError::InvalidRecipe(format!("'{}' is not valid UTF-8: {e}", entry.path))
        })?;
        let tmpl = RecipeTemplate::parse_toml(text)?;
        let mut mismatches = Vec::new();
        if tmpl.meta.id != entry.id {
            mismatches.push(format!("id ({} != {})", tmpl.meta.id, entry.id));
        }
        if tmpl.meta.name != entry.name {
            mismatches.push(format!("name ({} != {})", tmpl.meta.name, entry.name));
        }
        if tmpl.meta.category != entry.category {
            mismatches.push(format!(
                "category ({} != {})",
                tmpl.meta.category.as_str(),
                entry.category.as_str()
            ));
        }
        if tmpl.engine.wine != entry.wine {
            mismatches.push(format!("wine ({} != {})", tmpl.engine.wine, entry.wine));
        }
        if tmpl.graphics.backend != entry.backend {
            mismatches.push(format!(
                "backend ({} != {})",
                tmpl.graphics.backend.as_str(),
                entry.backend.as_str()
            ));
        }
        if tmpl.prefix.arch != entry.arch {
            mismatches.push(format!(
                "arch ({} != {})",
                tmpl.prefix.arch.as_str(),
                entry.arch.as_str()
            ));
        }
        if !mismatches.is_empty() {
            return Err(PhotonError::InvalidRecipe(format!(
                "index metadata mismatch for '{}': {}",
                entry.id,
                mismatches.join(", ")
            )));
        }
        if let Some(raw_src) = tmpl.meta.recommended_from_prefix.as_deref() {
            let parsed = PrefixCloneSource::parse(raw_src).map_err(|e| {
                PhotonError::InvalidRecipe(format!(
                    "invalid meta.recommended_from_prefix '{raw_src}' in '{}': {e}",
                    entry.id
                ))
            })?;
            if !indexed_ids.contains(parsed.game_id.as_str()) {
                return Err(PhotonError::InvalidRecipe(format!(
                    "recipe '{}' references unknown base prefix '{}' (game id '{}' not found in index.toml)",
                    entry.id, raw_src, parsed.game_id
                )));
            }
        }
        validated_ids.push(entry.id.clone());
    }

    Ok(RepoValidationReport {
        entry_count: validated_ids.len(),
        validated_ids,
    })
}

pub(crate) fn list_local_recipes(paths: &PhotonPaths) -> Result<Vec<(PathBuf, Recipe)>> {
    let dir = paths.recipes_dir();
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|source| PhotonError::Io {
        path: dir.clone(),
        source,
    })? {
        let entry = entry.map_err(|source| PhotonError::Io {
            path: dir.clone(),
            source,
        })?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("toml") {
            match Recipe::from_file(&path) {
                Ok(recipe) => items.push((path, recipe)),
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "skipping unreadable local recipe");
                }
            }
        }
    }
    items.sort_by(|a, b| a.1.game.id.cmp(&b.1.game.id));
    Ok(items)
}

pub(crate) fn resolve_recipe_path(paths: &PhotonPaths, arg: &Path) -> Result<PathBuf> {
    if arg.is_file() {
        return Ok(arg.to_path_buf());
    }
    if let Some(id) = arg.to_str()
        && validate_id(id)
    {
        let candidate = paths.recipes_dir().join(format!("{id}.toml"));
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Ok(arg.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn repo_own_recipes_directory_passes_validate_all() {
        let repo_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("recipes");
        let report = validate_recipes_repo(&repo_dir).expect("recipes/ must be valid");
        assert_eq!(report.entry_count, 6);
        assert!(
            report
                .validated_ids
                .contains(&"unigine-superposition".to_string())
        );
        assert!(report.validated_ids.contains(&"unigine-heaven".to_string()));
        assert!(report.validated_ids.contains(&"celeste64".to_string()));
        assert!(
            report
                .validated_ids
                .contains(&"order-of-the-sinking-star".to_string())
        );
        assert!(report.validated_ids.contains(&"moncage".to_string()));
        assert!(report.validated_ids.contains(&"steam".to_string()));
    }

    #[test]
    fn validate_safe_rel_path_rejects_unsafe_inputs() {
        assert!(validate_safe_rel_path("bin/game.exe", "exe_rel").is_ok());
        assert!(validate_safe_rel_path("benchmarks/a.toml", "path").is_ok());
        for bad in ["", "/etc/passwd", "C:\\game.exe", "../escape.exe", "a/../b"] {
            assert!(
                validate_safe_rel_path(bad, "test").is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn local_sync_search_apply_list_and_resolve_recipe_id() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let repo_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("recipes");

        let index = sync_index(&paths, repo_dir.to_str().unwrap(), false).unwrap();
        assert_eq!(index.entries.len(), 6);

        let hits = search_index(&index, Some("wow64"));
        let hit_ids: Vec<&str> = hits.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(hit_ids, vec!["unigine-heaven", "steam"]);

        let d3dmetal_hits = search_index(&index, Some("d3dmetal"));
        assert_eq!(d3dmetal_hits.len(), 1);
        assert_eq!(d3dmetal_hits[0].id, "order-of-the-sinking-star");

        let launcher_hits = search_index(&index, Some("launcher"));
        assert_eq!(launcher_hits.len(), 1);
        assert_eq!(launcher_hits[0].id, "steam");

        let game_dir = tmp.path().join("my-heaven");
        let applied = apply_recipe(
            &paths,
            "unigine-heaven",
            Some(&game_dir),
            None,
            false,
            false,
        )
        .unwrap();
        assert!(applied.output_path.is_file());
        assert_eq!(
            applied.next_steps,
            vec!["photon init unigine-heaven && photon run unigine-heaven"]
        );

        // Refuses overwrite without --force
        assert!(
            apply_recipe(&paths, "unigine-heaven", Some(&game_dir), None, false, false).is_err()
        );
        // Succeeds with --force
        assert!(
            apply_recipe(&paths, "unigine-heaven", Some(&game_dir), None, true, false).is_ok()
        );

        let locals = list_local_recipes(&paths).unwrap();
        assert_eq!(locals.len(), 1);
        assert_eq!(locals[0].1.game.id, "unigine-heaven");
        assert!(locals[0].1.game.exe.ends_with("my-heaven/bin/Heaven.exe"));

        // resolve_recipe_path finds local recipe by plain ID
        let resolved = resolve_recipe_path(&paths, Path::new("unigine-heaven")).unwrap();
        assert_eq!(resolved, applied.output_path);
    }

    #[test]
    fn validate_recipes_repo_rejects_orphan_files() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("index.toml"),
            "schema_version = 1\nentries = []\n",
        )
        .unwrap();
        fs::write(tmp.path().join("orphan.toml"), b"").unwrap();
        let err = validate_recipes_repo(tmp.path()).expect_err("orphan must fail");
        assert!(err.to_string().contains("orphan"));
    }

    #[test]
    fn rejects_disallowed_index_path_chars_and_template_id_mismatch_and_symlinks() {
        // Index path rejects ?, #, \ and surrounding whitespace
        for bad_path in [
            "benchmarks/a.toml?x=1",
            "benchmarks/a.toml#frag",
            "benchmarks\\a.toml",
            " benchmarks/a.toml",
        ] {
            let idx = RecipeIndex {
                schema_version: 1,
                entries: vec![RecipeIndexEntry {
                    id: "demo".to_string(),
                    name: "Demo".to_string(),
                    category: RecipeCategory::Game,
                    path: bad_path.to_string(),
                    sha256: "a".repeat(64),
                    tags: Vec::new(),
                    wine: "sikarugir-10.0_8".to_string(),
                    backend: GraphicsBackendKind::Builtin,
                    arch: PrefixArch::Win64,
                }],
            };
            assert!(idx.validate().is_err(), "expected rejection for {bad_path:?}");
        }

        // Symlinked subdirectory rejected by fetch_source_bytes and validate_recipes_repo
        #[cfg(unix)]
        {
            let tmp = TempDir::new().unwrap();
            let ext = TempDir::new().unwrap();
            fs::write(ext.path().join("demo.toml"), b"").unwrap();
            std::os::unix::fs::symlink(ext.path(), tmp.path().join("benchmarks")).unwrap();
            fs::write(
                tmp.path().join("index.toml"),
                "schema_version = 1\nentries = []\n",
            )
            .unwrap();
            assert!(fetch_source_bytes(tmp.path().to_str().unwrap(), "benchmarks/demo.toml", false).is_err());
            assert!(validate_recipes_repo(tmp.path()).is_err());
        }

        // apply_recipe with source_override rejects template.meta.id != entry.id
        // without touching cached community index
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(repo.join("benchmarks")).unwrap();
        let tmpl = r#"
schema_version = 1
[meta]
id = "wrong-id"
name = "Wrong"
category = "game"
[game]
exe_rel = "game.exe"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
"#;
        let hash = sha256_hex_lower(tmpl.as_bytes());
        fs::write(repo.join("benchmarks/demo.toml"), tmpl).unwrap();
        fs::write(
            repo.join("index.toml"),
            format!(
                "schema_version = 1\n[[entries]]\nid = \"demo\"\nname = \"Demo\"\ncategory = \"game\"\npath = \"benchmarks/demo.toml\"\nsha256 = \"{hash}\"\nwine = \"sikarugir-10.0_8\"\nbackend = \"builtin\"\narch = \"win64\"\n"
            ),
        )
        .unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(&home), None, None, None, None).unwrap();
        let err = apply_recipe(
            &paths,
            "demo",
            Some(&tmp.path().join("game")),
            Some(repo.to_str().unwrap()),
            false,
            false,
        )
        .expect_err("id mismatch must fail");
        assert!(err.to_string().contains("does not match index id"));
        assert!(!paths.community_index_file().exists());
    }

    #[test]
    fn template_launch_target_validates_host_dir_and_in_prefix_exclusivity_and_security() {
        let valid_in_prefix = r#"
schema_version = 1
[meta]
id = "steam"
name = "Steam"
category = "launcher"
[game]
exe = "C:\\Program Files (x86)\\Steam\\steam.exe"
workdir = "C:\\Program Files (x86)\\Steam"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
"#;
        let tmpl = RecipeTemplate::parse_toml(valid_in_prefix).expect("valid in-prefix template");
        assert_eq!(tmpl.meta.category, RecipeCategory::Launcher);
        assert_eq!(tmpl.meta.category.as_str(), "launcher");
        assert!(matches!(
            tmpl.game.launch_target().unwrap(),
            TemplateLaunchTarget::InPrefix {
                exe: "C:\\Program Files (x86)\\Steam\\steam.exe",
                workdir: Some("C:\\Program Files (x86)\\Steam"),
            }
        ));

        let both_exe = r#"
schema_version = 1
[meta]
id = "demo"
name = "Demo"
category = "game"
[game]
exe = "C:\\game\\demo.exe"
exe_rel = "demo.exe"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
"#;
        assert!(matches!(
            RecipeTemplate::parse_toml(both_exe),
            Err(PhotonError::InvalidRecipe(ref m)) if m.contains("mutually exclusive")
        ));

        let neither_exe = r#"
schema_version = 1
[meta]
id = "demo"
name = "Demo"
category = "game"
[game]
args = []
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
"#;
        assert!(matches!(
            RecipeTemplate::parse_toml(neither_exe),
            Err(PhotonError::InvalidRecipe(ref m)) if m.contains("either game.exe_rel or game.exe")
        ));

        let mixed_exe_and_workdir_rel = r#"
schema_version = 1
[meta]
id = "demo"
name = "Demo"
category = "game"
[game]
exe = "C:\\game\\demo.exe"
workdir_rel = "bin"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
"#;
        assert!(matches!(
            RecipeTemplate::parse_toml(mixed_exe_and_workdir_rel),
            Err(PhotonError::InvalidRecipe(ref m)) if m.contains("workdir_rel")
        ));

        let mixed_exe_rel_and_workdir = r#"
schema_version = 1
[meta]
id = "demo"
name = "Demo"
category = "game"
[game]
exe_rel = "bin/demo.exe"
workdir = "C:\\game\\bin"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
"#;
        assert!(matches!(
            RecipeTemplate::parse_toml(mixed_exe_rel_and_workdir),
            Err(PhotonError::InvalidRecipe(ref m)) if m.contains("workdir")
        ));

        for bad in [
            "/bin/sh",
            "Z:\\bin\\sh",
            "D:\\game.exe",
            "\\\\server\\share\\a.exe",
            "C:relative\\a.exe",
            "C:/forward/a.exe",
            "C:\\a\\..\\b.exe",
            "C:\\",
            "C:\\a\\.\\b.exe",
            "C:\\a\\\\b.exe",
            "steam.exe",
        ] {
            let err = validate_in_prefix_win_path(bad, "game.exe")
                .expect_err("expected unsafe path rejection");
            assert!(
                matches!(err, PhotonError::InvalidRecipe(_)),
                "expected InvalidRecipe for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn apply_in_prefix_recipe_without_game_dir_and_rejects_mismatched_game_dir() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let repo_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("recipes");

        sync_index(&paths, repo_dir.to_str().unwrap(), false).unwrap();

        // Apply steam launcher without --game-dir
        let steam_res = apply_recipe(&paths, "steam", None, None, false, false).unwrap();
        assert!(steam_res.output_path.is_file());
        assert!(
            !steam_res
                .warnings
                .iter()
                .any(|w| w.contains("game directory does not exist"))
        );
        assert!(
            steam_res
                .next_steps
                .iter()
                .any(|s| s == "photon init steam")
        );
        let steam_recipe = Recipe::from_file(&steam_res.output_path).unwrap();
        assert_eq!(steam_recipe.game.exe, r"C:\Program Files (x86)\Steam\steam.exe");

        // Apply moncage without --game-dir when steam:logged-in is absent
        let moncage_res = apply_recipe(&paths, "moncage", None, None, false, false).unwrap();
        let moncage_recipe = Recipe::from_file(&moncage_res.output_path).unwrap();
        assert_eq!(
            moncage_recipe.game.exe,
            r"C:\Program Files (x86)\Steam\steam.exe"
        );
        assert!(
            !moncage_res
                .warnings
                .iter()
                .any(|w| w.contains("game directory does not exist"))
        );
        assert!(
            moncage_res
                .warnings
                .iter()
                .any(|w| w.contains("steam:logged-in"))
        );
        assert!(
            moncage_res
                .next_steps
                .iter()
                .any(|s| s.contains("photon prefix snapshot create steam --name logged-in"))
        );
        assert!(
            moncage_res
                .next_steps
                .iter()
                .any(|s| s == "photon init moncage --from-prefix steam:logged-in --skip-deps")
        );

        // Once steam:logged-in/pfx exists, re-applying yields direct --from-prefix with zero warnings
        fs::create_dir_all(paths.game_snapshot_dir("steam", "logged-in").join("pfx")).unwrap();
        let moncage_ready = apply_recipe(&paths, "moncage", None, None, true, false).unwrap();
        assert!(
            moncage_ready.warnings.is_empty(),
            "unexpected warnings: {:?}",
            moncage_ready.warnings
        );
        assert_eq!(
            moncage_ready.next_steps,
            vec![
                "photon init moncage --from-prefix steam:logged-in --skip-deps",
                "photon run moncage",
            ]
        );

        // Passing --game-dir to an in-prefix template fails with InvalidInput
        let err = apply_recipe(
            &paths,
            "moncage",
            Some(&tmp.path().join("some-dir")),
            None,
            true,
            false,
        )
        .expect_err("in-prefix template must reject --game-dir");
        assert!(matches!(err, PhotonError::InvalidInput(_)), "got {err:?}");

        // Omitting --game-dir for a host-dir template fails with InvalidInput without writing output
        let err = apply_recipe(&paths, "celeste64", None, None, false, false)
            .expect_err("host-dir template must require --game-dir");
        assert!(matches!(err, PhotonError::InvalidInput(_)), "got {err:?}");
        assert!(!paths.recipes_dir().join("celeste64.toml").exists());
    }

    #[test]
    fn validate_recipes_repo_rejects_dangling_or_invalid_recommended_from_prefix() {
        let write_repo = |tmpl: &str, id: &str, category: &str| -> TempDir {
            let tmp = TempDir::new().unwrap();
            fs::create_dir_all(tmp.path().join("games")).unwrap();
            let path = format!("games/{id}.toml");
            fs::write(tmp.path().join(&path), tmpl).unwrap();
            let hash = sha256_hex_lower(tmpl.as_bytes());
            fs::write(
                tmp.path().join("index.toml"),
                format!(
                    "schema_version = 1\n[[entries]]\nid = \"{id}\"\nname = \"Test\"\ncategory = \"{category}\"\npath = \"{path}\"\nsha256 = \"{hash}\"\nwine = \"sikarugir-10.0_8\"\nbackend = \"builtin\"\narch = \"wow64\"\n"
                ),
            )
            .unwrap();
            tmp
        };

        let dangling = write_repo(
            r#"
schema_version = 1
[meta]
id = "demo"
name = "Test"
category = "game"
recommended_from_prefix = "missing-launcher:logged-in"
[game]
exe = "C:\\Program Files (x86)\\Steam\\steam.exe"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
[prefix]
arch = "wow64"
"#,
            "demo",
            "game",
        );
        let err = validate_recipes_repo(dangling.path()).expect_err("dangling ref must fail");
        assert!(
            matches!(err, PhotonError::InvalidRecipe(ref m) if m.contains("missing-launcher")),
            "unexpected error: {err:?}"
        );

        let malformed = write_repo(
            r#"
schema_version = 1
[meta]
id = "demo"
name = "Test"
category = "game"
recommended_from_prefix = "steam:"
[game]
exe = "C:\\Program Files (x86)\\Steam\\steam.exe"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
[prefix]
arch = "wow64"
"#,
            "demo",
            "game",
        );
        let err = validate_recipes_repo(malformed.path()).expect_err("malformed ref must fail");
        assert!(
            matches!(err, PhotonError::InvalidRecipe(ref m) if m.contains("recommended_from_prefix")),
            "unexpected error: {err:?}"
        );

        let self_ref = write_repo(
            r#"
schema_version = 1
[meta]
id = "steam"
name = "Test"
category = "launcher"
recommended_from_prefix = "steam"
[game]
exe = "C:\\Program Files (x86)\\Steam\\steam.exe"
[engine]
wine = "sikarugir-10.0_8"
[graphics]
backend = "builtin"
[prefix]
arch = "wow64"
"#,
            "steam",
            "launcher",
        );
        let err = validate_recipes_repo(self_ref.path()).expect_err("self ref must fail");
        assert!(
            matches!(err, PhotonError::InvalidRecipe(ref m) if m.contains("cannot reference itself")),
            "unexpected error: {err:?}"
        );
    }
}
