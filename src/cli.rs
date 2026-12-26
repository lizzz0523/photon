use std::path::PathBuf;

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};

use crate::backend::resolve_backend;
use crate::cache::{CacheCleanOptions, clean_cache};
use crate::community::{
    DEFAULT_RECIPES_SOURCE, apply_recipe, list_local_recipes, load_cached_index,
    resolve_recipe_path, search_index, sync_index, validate_recipes_repo,
};
use crate::doctor::run_doctor;
use crate::engine::catalog::list_catalog;
use crate::engine::download::{DEFAULT_WORKERS, install_engine};
use crate::engine::overlay::ensure_runtime_overlay;
use crate::engine::{
    EngineKind, import_d3dmetal, inspect_d3dmetal_engine, inspect_dxmt_engine, inspect_wine_engine,
    list_d3dmetal_engines, list_dxmt_engines, list_wine_engines, load_wine_engine, read_toml_file,
    register_dxmt, register_wine, remove_engine,
};
use crate::error::{PhotonError, Result};
use crate::paths::{PathMode, PhotonPaths};
use crate::prefix::deps::{DepsOptions, install_deps};
use crate::prefix::snapshot::{
    create_snapshot, list_snapshots, remove_snapshot, restore_snapshot,
};
use crate::prefix::{
    InitOptions, PREFIX_MANIFEST, PrefixCloneSource, PrefixMetadata,
    init_recipe_prefix_with_options, remove_prefix, reset_prefix,
};
use crate::recipe::{GraphicsBackendKind, Recipe, validate_game_id, validate_id};
use crate::runner::{RunOptions, RunResult, run_recipe};
use crate::tui::run_tui;

#[derive(Debug, Parser)]
#[command(
    name = "photon",
    about = "Declarative Windows game launcher orchestrator for macOS"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show resolved config, data, and cache paths
    Paths {
        /// Output paths as JSON
        #[arg(long)]
        json: bool,
    },

    /// Check host environment (Rosetta 2, APFS CoW, registered engines)
    Doctor,

    /// Manage, sync, search, apply, and validate recipes
    Recipe {
        #[command(subcommand)]
        command: RecipeCommands,
    },

    /// Engine registry commands
    Engine {
        #[command(subcommand)]
        command: EngineCommands,
    },

    /// Initialize prefix and runtime overlay for a recipe
    Init {
        /// Recipe game ID (from config/recipes/<id>.toml) or path to game.toml
        recipe: PathBuf,
        /// Skip installing [prefix].deps via winetricks
        #[arg(long)]
        skip_deps: bool,
        /// Rebuild existing prefix from the current recipe (preserves snapshots/)
        #[arg(long)]
        recreate: bool,
        /// Clone an existing prefix or snapshot (GAME or GAME:SNAPSHOT) instead of the base prefix
        #[arg(long, value_name = "GAME[:SNAPSHOT]")]
        from_prefix: Option<String>,
    },

    /// Launch a game from a recipe
    Run {
        /// Recipe game ID (from config/recipes/<id>.toml) or path to game.toml
        recipe: PathBuf,
        /// Force-enable Apple Metal Performance HUD
        #[arg(long, conflicts_with = "no_hud")]
        hud: bool,
        /// Force-disable Apple Metal Performance HUD
        #[arg(long, conflicts_with = "hud")]
        no_hud: bool,
        /// Presets: dll (+loaddll,err+module), err, audio, all — or raw WINEDEBUG spec
        #[arg(long)]
        debug: Option<String>,
        /// Print the resolved launch plan without modifying disk or launching Wine
        #[arg(long)]
        dry_run: bool,
        /// Timeout in seconds (exits with code 124 on timeout)
        #[arg(long)]
        timeout: Option<u64>,
        /// Launch an alternate executable inside the recipe's prefix (e.g. Steam %command%)
        #[arg(long)]
        override_exe: Option<String>,
        /// Return after the primary process exits without waiting for surviving shared-prefix processes (shared mode only)
        #[arg(long)]
        detach: bool,
        /// Extra arguments appended to the launched executable (after `--`)
        #[arg(last = true)]
        extra_args: Vec<String>,
    },

    /// Prefix lifecycle commands
    Prefix {
        #[command(subcommand)]
        command: PrefixCommands,
    },

    /// Cache management commands
    Cache {
        #[command(subcommand)]
        command: CacheCommands,
    },

    /// Launch the interactive terminal UI
    Tui,
}

#[derive(Debug, Subcommand)]
enum RecipeCommands {
    /// Validate a game.toml v1 recipe
    Validate {
        /// Recipe game ID (from config/recipes/<id>.toml) or path to game.toml
        recipe: PathBuf,
    },
    /// List locally applied recipes in config/recipes/
    List,
    /// Sync the community recipe index into cache/community/
    Sync {
        /// Base HTTPS URL or local recipes repository directory
        #[arg(long, default_value = DEFAULT_RECIPES_SOURCE)]
        source: String,
        /// Bypass HTTP/SOCKS5 proxy environment variables
        #[arg(long)]
        no_proxy: bool,
    },
    /// Search the cached community recipe index
    Search {
        /// Optional substring matching id, name, category, or tags
        query: Option<String>,
    },
    /// Download, verify SHA256, and install a community recipe template
    Apply {
        /// Recipe template ID from index.toml
        id: String,
        /// Local directory containing the game files (required for host-dir templates; forbidden for in-prefix templates)
        #[arg(long)]
        game_dir: Option<PathBuf>,
        /// Optional source URL or local repo directory override (does not overwrite cache)
        #[arg(long)]
        source: Option<String>,
        /// Overwrite an existing local recipe with the same ID
        #[arg(long)]
        force: bool,
        /// Bypass HTTP/SOCKS5 proxy environment variables
        #[arg(long)]
        no_proxy: bool,
    },
    /// Validate an entire static recipes repository directory
    ValidateAll {
        /// Path to the recipes repository directory containing index.toml
        dir: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum EngineCommands {
    /// Register a local Wine or DXMT engine
    Register {
        /// Engine kind to register (wine or dxmt)
        #[arg(value_enum)]
        kind: ManagedEngineKindArg,
        /// Engine ID to register under
        #[arg(long)]
        id: String,
        /// Path to the unpacked engine directory
        #[arg(long)]
        path: PathBuf,
    },
    /// Import an external read-only engine reference (e.g. D3DMetal / GPTK; zero binary copy)
    Import {
        /// External engine kind (d3dmetal)
        #[arg(value_enum)]
        kind: ImportEngineKindArg,
        /// Engine ID to register under
        #[arg(long)]
        id: String,
        /// Path to the external Apple GPTK / D3DMetal directory
        #[arg(long)]
        path: PathBuf,
    },
    /// List registered Wine, DXMT, and imported D3DMetal engines
    List,
    /// List verified catalog entries available for installation
    Available {
        /// Optional filter (wine or dxmt)
        #[arg(value_enum)]
        kind: Option<ManagedEngineKindArg>,
    },
    /// Download, verify, and install a Wine or DXMT engine
    Install {
        /// Engine kind to install (wine or dxmt)
        #[arg(value_enum)]
        kind: ManagedEngineKindArg,
        /// Catalog engine ID (or custom ID when --url is supplied)
        id: String,
        /// Override archive URL instead of using the built-in catalog
        #[arg(long)]
        url: Option<String>,
        /// Expected archive SHA256 checksum (64 hex chars)
        #[arg(long)]
        sha256: Option<String>,
        /// Parallel download workers (1..=16)
        #[arg(long, default_value_t = DEFAULT_WORKERS, value_parser = parse_workers)]
        workers: usize,
        /// Bypass HTTP/SOCKS5 proxy environment variables
        #[arg(long)]
        no_proxy: bool,
    },
    /// Inspect an installed engine and its referencing overlays/prefixes
    Inspect {
        /// Engine kind (wine, dxmt, or d3dmetal)
        #[arg(value_enum)]
        kind: EngineKindArg,
        /// Registered engine ID
        id: String,
    },
    /// Remove an installed engine and its referencing overlays
    Rm {
        /// Engine kind (wine, dxmt, or d3dmetal)
        #[arg(value_enum)]
        kind: EngineKindArg,
        /// Registered engine ID
        id: String,
        /// Remove even if prefixes reference this engine
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CacheCommands {
    /// Remove cached downloads, DXMT shader caches, logs, or runtime overlays (combinable flags)
    #[command(group(
        ArgGroup::new("cache_targets")
            .required(true)
            .multiple(true)
            .args(["downloads", "dxmt", "logs", "overlays", "all"])
    ))]
    Clean {
        /// Remove cached archives under cache/downloads/
        #[arg(long)]
        downloads: bool,
        /// Remove DXMT shader caches under cache/dxmt-cache/
        #[arg(long)]
        dxmt: bool,
        /// Remove run and dependency logs under cache/logs/
        #[arg(long)]
        logs: bool,
        /// Remove assembled runtime overlays under data/runtimes/ (keeps engines/ and prefixes/)
        #[arg(long)]
        overlays: bool,
        /// Clear downloads, dxmt cache, logs, and overlays (leaves community/, tools/, tmp/ intact)
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ManagedEngineKindArg {
    Wine,
    Dxmt,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EngineKindArg {
    Wine,
    Dxmt,
    D3dmetal,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ImportEngineKindArg {
    D3dmetal,
}

#[derive(Debug, Subcommand)]
enum PrefixCommands {
    /// Remove a game's prefix directory
    Rm { game_id: String },
    /// Reset a game's prefix from its base prefix
    Reset { game_id: String },
    /// Manage APFS CoW prefix snapshots
    Snapshot {
        #[command(subcommand)]
        command: SnapshotCommands,
    },
    /// Manage automated winetricks dependencies for a prefix
    Deps {
        #[command(subcommand)]
        command: DepsCommands,
    },
}

#[derive(Debug, Subcommand)]
enum DepsCommands {
    /// Install one or more winetricks verbs into a prefix
    Install {
        /// Game ID of an initialized prefix
        game_id: String,
        /// One or more winetricks verbs to install
        #[arg(required = true)]
        deps: Vec<String>,
        /// Skip creating an automatic pre-deps snapshot before installing
        #[arg(long)]
        no_snapshot: bool,
        /// Override winetricks script download URL
        #[arg(long)]
        winetricks_url: Option<String>,
        /// Expected SHA256 checksum for the winetricks script
        #[arg(long)]
        winetricks_sha256: Option<String>,
        /// Bypass HTTP/SOCKS5 proxy environment variables
        #[arg(long)]
        no_proxy: bool,
        /// Timeout in seconds per dependency
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// List installed winetricks dependencies recorded in prefix.toml
    List {
        /// Game ID of an initialized prefix
        game_id: String,
    },
}

#[derive(Debug, Subcommand)]
enum SnapshotCommands {
    /// Create an APFS CoW snapshot of a game's prefix
    Create {
        game_id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// List snapshots for a game's prefix
    List { game_id: String },
    /// Restore a game's prefix from a snapshot
    Restore {
        game_id: String,
        snapshot_id: String,
    },
    /// Remove a snapshot for a game's prefix
    Rm {
        game_id: String,
        snapshot_id: String,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Paths { json } => {
            let paths = PhotonPaths::resolve()?;
            if json {
                print!("{}", format_paths_json(&paths));
            } else {
                print!("{}", format_paths_text(&paths));
            }
            Ok(())
        }
        Commands::Doctor => {
            let paths = PhotonPaths::resolve()?;
            let report = run_doctor(&paths);
            print!("{}", report.render());
            if report.has_failures() {
                return Err(PhotonError::CommandFailed {
                    cmd: "doctor".to_string(),
                    details: "one or more required checks failed".to_string(),
                });
            }
            Ok(())
        }
        Commands::Recipe {
            command: RecipeCommands::Validate { recipe },
        } => {
            let recipe = load_recipe_arg(&recipe)?;
            println!(
                "valid recipe: id={} schema=v{} wine={} backend={}{} sync={} mode={}",
                recipe.game.id,
                recipe.schema_version,
                recipe.engine.wine,
                recipe.graphics.backend.as_str(),
                recipe
                    .graphics
                    .version
                    .as_deref()
                    .map(|v| format!("({v})"))
                    .unwrap_or_default(),
                recipe.engine.sync.as_str(),
                recipe.prefix.mode.as_str(),
            );
            Ok(())
        }
        Commands::Recipe {
            command: RecipeCommands::List,
        } => {
            let paths = PhotonPaths::resolve()?;
            let recipes = list_local_recipes(&paths)?;
            if recipes.is_empty() {
                println!("no local recipes found in {}", paths.recipes_dir().display());
                return Ok(());
            }
            for (path, recipe) in recipes {
                println!(
                    "{}  wine={}  backend={}{}  arch={}  {}",
                    recipe.game.id,
                    recipe.engine.wine,
                    recipe.graphics.backend.as_str(),
                    recipe
                        .graphics
                        .version
                        .as_deref()
                        .map(|v| format!("({v})"))
                        .unwrap_or_default(),
                    recipe.prefix.arch.as_str(),
                    path.display(),
                );
            }
            Ok(())
        }
        Commands::Recipe {
            command: RecipeCommands::Sync { source, no_proxy },
        } => {
            let paths = PhotonPaths::resolve()?;
            let index = sync_index(&paths, &source, !no_proxy)?;
            println!(
                "synced community recipe index: {} entries from {source}",
                index.entries.len()
            );
            Ok(())
        }
        Commands::Recipe {
            command: RecipeCommands::Search { query },
        } => {
            let paths = PhotonPaths::resolve()?;
            let (_, index) = load_cached_index(&paths)?;
            let hits = search_index(&index, query.as_deref());
            if hits.is_empty() {
                println!("no matching recipes");
                return Ok(());
            }
            for entry in hits {
                println!(
                    "{}  [{}]  {}  wine={}  backend={}  arch={}  tags={}",
                    entry.id,
                    entry.category.as_str(),
                    entry.name,
                    entry.wine,
                    entry.backend.as_str(),
                    entry.arch.as_str(),
                    entry.tags.join(","),
                );
            }
            Ok(())
        }
        Commands::Recipe {
            command:
                RecipeCommands::Apply {
                    id,
                    game_dir,
                    source,
                    force,
                    no_proxy,
                },
        } => {
            let paths = PhotonPaths::resolve()?;
            let res = apply_recipe(
                &paths,
                &id,
                game_dir.as_deref(),
                source.as_deref(),
                force,
                !no_proxy,
            )?;
            for w in &res.warnings {
                eprintln!("warning: {w}");
            }
            println!(
                "applied recipe: {} -> {} (sha256={})",
                res.id,
                res.output_path.display(),
                res.sha256
            );
            for step in &res.next_steps {
                println!("next: {step}");
            }
            Ok(())
        }
        Commands::Recipe {
            command: RecipeCommands::ValidateAll { dir },
        } => {
            let report = validate_recipes_repo(&dir)?;
            println!(
                "validated {} recipes: {}",
                report.entry_count,
                report.validated_ids.join(", ")
            );
            Ok(())
        }
        Commands::Engine {
            command: EngineCommands::Register { kind, id, path },
        } => {
            let paths = PhotonPaths::resolve()?;
            match kind {
                ManagedEngineKindArg::Wine => {
                    let e = register_wine(&paths, &id, &path)?;
                    println!(
                        "registered wine engine: id={} version={} root={} msync={} esync={} dxmt_metal_view={} wow64={}",
                        e.id,
                        e.version,
                        e.root,
                        e.supports_msync,
                        e.supports_esync,
                        e.supports_dxmt_metal_view,
                        e.supports_wow64,
                    );
                }
                ManagedEngineKindArg::Dxmt => {
                    let e = register_dxmt(&paths, &id, &path)?;
                    println!(
                        "registered dxmt engine: id={} version={} root={} 64bit={} 32bit={}",
                        e.id, e.version, e.root, e.supports_64bit, e.supports_32bit,
                    );
                }
            }
            Ok(())
        }
        Commands::Engine {
            command:
                EngineCommands::Import {
                    kind: ImportEngineKindArg::D3dmetal,
                    id,
                    path,
                },
        } => {
            let paths = PhotonPaths::resolve()?;
            let e = import_d3dmetal(&paths, &id, &path)?;
            println!(
                "imported d3dmetal engine: id={} source={} dlls={} (external reference only; zero binaries copied)",
                e.id,
                e.source_path.display(),
                e.dll_files.join(","),
            );
            Ok(())
        }
        Commands::Engine {
            command: EngineCommands::List,
        } => {
            let paths = PhotonPaths::resolve()?;
            let wines = list_wine_engines(&paths)?;
            let dxmts = list_dxmt_engines(&paths)?;
            let d3dmetals = list_d3dmetal_engines(&paths)?;
            if wines.is_empty() && dxmts.is_empty() && d3dmetals.is_empty() {
                println!("no engines registered");
                return Ok(());
            }
            for w in wines {
                println!(
                    "wine      {}  version={}  msync={}  esync={}  dxmt_metal_view={}  wow64={}  root={}",
                    w.id,
                    w.version,
                    w.supports_msync,
                    w.supports_esync,
                    w.supports_dxmt_metal_view,
                    w.supports_wow64,
                    w.root,
                );
            }
            for d in dxmts {
                println!(
                    "dxmt      {}  version={}  64bit={}  32bit={}  root={}",
                    d.id, d.version, d.supports_64bit, d.supports_32bit, d.root,
                );
            }
            for m in d3dmetals {
                let status = if m.external_available() {
                    "mounted"
                } else {
                    "UNMOUNTED"
                };
                println!(
                    "d3dmetal  {}  status={}  dlls={}  source={}",
                    m.id,
                    status,
                    m.dll_files.join(","),
                    m.source_path.display(),
                );
            }
            Ok(())
        }
        Commands::Engine {
            command: EngineCommands::Available { kind },
        } => {
            let filter = kind.map(|k| match k {
                ManagedEngineKindArg::Wine => EngineKind::Wine,
                ManagedEngineKindArg::Dxmt => EngineKind::Dxmt,
            });
            for entry in list_catalog(filter) {
                println!(
                    "{}  {}  size={}  sha256={}  {}",
                    entry.kind.as_str(),
                    entry.id,
                    entry.expected_size,
                    entry.sha256,
                    entry.description,
                );
            }
            Ok(())
        }
        Commands::Engine {
            command:
                EngineCommands::Install {
                    kind,
                    id,
                    url,
                    sha256,
                    workers,
                    no_proxy,
                },
        } => {
            let paths = PhotonPaths::resolve()?;
            let engine_kind = match kind {
                ManagedEngineKindArg::Wine => EngineKind::Wine,
                ManagedEngineKindArg::Dxmt => EngineKind::Dxmt,
            };
            let summary = install_engine(
                &paths,
                engine_kind,
                &id,
                url.as_deref(),
                sha256.as_deref(),
                workers,
                !no_proxy,
            )?;
            println!(
                "installed {} engine: id={} version={} sha256={} cached={} chunked={}",
                summary.kind.as_str(),
                summary.id,
                summary.version,
                summary.sha256,
                summary.reused_cache,
                summary.used_chunked,
            );
            Ok(())
        }
        Commands::Engine {
            command: EngineCommands::Inspect { kind, id },
        } => {
            let paths = PhotonPaths::resolve()?;
            let info = match kind {
                EngineKindArg::Wine => inspect_wine_engine(&paths, &id)?,
                EngineKindArg::Dxmt => inspect_dxmt_engine(&paths, &id)?,
                EngineKindArg::D3dmetal => inspect_d3dmetal_engine(&paths, &id)?,
            };
            println!(
                "kind:     {}\n\
                 id:       {}\n\
                 version:  {}\n\
                 root:     {}\n\
                 sha256:   {}\n\
                 overlays: {}\n\
                 prefixes: {}",
                info.kind.as_str(),
                info.id,
                info.version,
                info.root,
                info.sha256.as_deref().unwrap_or("(none)"),
                if info.overlays.is_empty() {
                    "(none)".to_string()
                } else {
                    info.overlays.join(", ")
                },
                if info.prefixes.is_empty() {
                    "(none)".to_string()
                } else {
                    info.prefixes.join(", ")
                },
            );
            Ok(())
        }
        Commands::Engine {
            command: EngineCommands::Rm { kind, id, force },
        } => {
            let paths = PhotonPaths::resolve()?;
            let engine_kind = match kind {
                EngineKindArg::Wine => EngineKind::Wine,
                EngineKindArg::Dxmt => EngineKind::Dxmt,
                EngineKindArg::D3dmetal => EngineKind::D3dmetal,
            };
            remove_engine(&paths, engine_kind, &id, force)?;
            println!("removed {} engine: {id}", engine_kind.as_str());
            Ok(())
        }
        Commands::Cache {
            command:
                CacheCommands::Clean {
                    downloads,
                    dxmt,
                    logs,
                    overlays,
                    all,
                },
        } => {
            let paths = PhotonPaths::resolve()?;
            let report = clean_cache(
                &paths,
                CacheCleanOptions {
                    downloads: downloads || all,
                    dxmt: dxmt || all,
                    logs: logs || all,
                    overlays: overlays || all,
                },
            )?;
            println!(
                "cleaned cache: removed={} freed_bytes={}",
                report.removed_entries, report.freed_bytes
            );
            Ok(())
        }
        Commands::Tui => {
            let paths = PhotonPaths::resolve()?;
            run_tui(&paths)
        }
        Commands::Init {
            recipe,
            skip_deps,
            recreate,
            from_prefix,
        } => {
            let paths = PhotonPaths::resolve()?;
            let parsed = load_recipe_arg_with_paths(&paths, &recipe)?;
            let from_prefix = from_prefix
                .as_deref()
                .map(PrefixCloneSource::parse)
                .transpose()?;
            let summary = init_recipe_prefix_with_options(
                &paths,
                &parsed,
                InitOptions {
                    skip_deps,
                    recreate,
                    from_prefix,
                },
            )?;
            println!(
                "initialized prefix: game={} wine={} backend={} overlay={} base={} pfx={}",
                summary.game_id,
                summary.wine_id,
                summary.backend,
                summary.overlay_dir.display(),
                summary.base_prefix_dir.display(),
                summary.prefix_dir.display(),
            );
            Ok(())
        }
        Commands::Run {
            recipe,
            hud,
            no_hud,
            debug,
            dry_run,
            timeout,
            override_exe,
            detach,
            extra_args,
        } => {
            let paths = PhotonPaths::resolve()?;
            let parsed = load_recipe_arg_with_paths(&paths, &recipe)?;
            let hud_override = if hud {
                Some(true)
            } else if no_hud {
                Some(false)
            } else {
                None
            };
            let result = run_recipe(
                &paths,
                &parsed,
                RunOptions {
                    hud: hud_override,
                    debug,
                    dry_run,
                    timeout_secs: timeout,
                    override_exe,
                    detach,
                    extra_args,
                },
            )?;
            let (message, outcome) = finalize_run_result(&parsed.game.id, timeout, &result);
            if let Some(msg) = message {
                eprintln!("{msg}");
            }
            outcome
        }
        Commands::Prefix {
            command: PrefixCommands::Rm { game_id },
        } => {
            let paths = PhotonPaths::resolve()?;
            remove_prefix(&paths, &game_id)?;
            println!("removed prefix: {game_id}");
            Ok(())
        }
        Commands::Prefix {
            command: PrefixCommands::Reset { game_id },
        } => {
            let paths = PhotonPaths::resolve()?;
            let pfx = reset_prefix(&paths, &game_id)?;
            println!("reset prefix: {game_id} -> {}", pfx.display());
            Ok(())
        }
        Commands::Prefix {
            command:
                PrefixCommands::Snapshot {
                    command:
                        SnapshotCommands::Create {
                            game_id,
                            name,
                            note,
                        },
                },
        } => {
            let paths = PhotonPaths::resolve()?;
            let meta = create_snapshot(&paths, &game_id, name.as_deref(), note.as_deref())?;
            println!(
                "created snapshot: {}/{} (wine={} backend={} arch={}{})",
                meta.game_id,
                meta.id,
                meta.prefix.wine_id,
                meta.prefix.backend,
                meta.prefix.arch.as_str(),
                meta.note
                    .as_deref()
                    .map(|n| format!(" note=\"{n}\""))
                    .unwrap_or_default(),
            );
            Ok(())
        }
        Commands::Prefix {
            command: PrefixCommands::Snapshot {
                command: SnapshotCommands::List { game_id },
            },
        } => {
            let paths = PhotonPaths::resolve()?;
            let snaps = list_snapshots(&paths, &game_id)?;
            if snaps.is_empty() {
                println!("no snapshots for game: {game_id}");
                return Ok(());
            }
            for s in snaps {
                println!(
                    "{}  created={}  wine={}  backend={}  arch={}{}",
                    s.id,
                    s.created_at_unix,
                    s.prefix.wine_id,
                    s.prefix.backend,
                    s.prefix.arch.as_str(),
                    s.note
                        .as_deref()
                        .map(|n| format!("  note=\"{n}\""))
                        .unwrap_or_default(),
                );
            }
            Ok(())
        }
        Commands::Prefix {
            command:
                PrefixCommands::Snapshot {
                    command:
                        SnapshotCommands::Restore {
                            game_id,
                            snapshot_id,
                        },
                },
        } => {
            let paths = PhotonPaths::resolve()?;
            let meta = restore_snapshot(&paths, &game_id, &snapshot_id)?;
            println!(
                "restored snapshot: {}/{} (wine={} backend={} arch={})",
                meta.game_id,
                meta.id,
                meta.prefix.wine_id,
                meta.prefix.backend,
                meta.prefix.arch.as_str(),
            );
            Ok(())
        }
        Commands::Prefix {
            command:
                PrefixCommands::Snapshot {
                    command:
                        SnapshotCommands::Rm {
                            game_id,
                            snapshot_id,
                        },
                },
        } => {
            let paths = PhotonPaths::resolve()?;
            remove_snapshot(&paths, &game_id, &snapshot_id)?;
            println!("removed snapshot: {game_id}/{snapshot_id}");
            Ok(())
        }
        Commands::Prefix {
            command:
                PrefixCommands::Deps {
                    command:
                        DepsCommands::Install {
                            game_id,
                            deps,
                            no_snapshot,
                            winetricks_url,
                            winetricks_sha256,
                            no_proxy,
                            timeout,
                        },
                },
        } => {
            let paths = PhotonPaths::resolve()?;
            validate_game_id(&game_id)?;
            let manifest = paths.game_prefix_dir(&game_id).join(PREFIX_MANIFEST);
            if !manifest.is_file() {
                if paths.game_prefix_dir(&game_id).join("pfx").is_dir() {
                    return Err(PhotonError::CorruptManifest(format!(
                        "existing prefix '{game_id}' is missing {PREFIX_MANIFEST}; run `photon init {game_id} --recreate` to rebuild or `photon prefix rm {game_id}` to clean it up"
                    )));
                }
                return Err(PhotonError::PrefixNotFound(game_id));
            }
            let meta: PrefixMetadata = read_toml_file(&manifest)?;
            let wine = load_wine_engine(&paths, &meta.wine_id)?;
            let backend_kind = match meta.backend.as_str() {
                "builtin" => GraphicsBackendKind::Builtin,
                "dxmt" => GraphicsBackendKind::Dxmt,
                "d3dmetal" => GraphicsBackendKind::D3dmetal,
                other => {
                    return Err(PhotonError::CorruptManifest(format!(
                        "unknown backend '{other}' in prefix manifest for '{game_id}'"
                    )));
                }
            };
            let synthetic = Recipe {
                schema_version: crate::recipe::SCHEMA_VERSION,
                game: crate::recipe::GameConfig {
                    id: meta.game_id.clone(),
                    name: None,
                    exe: "cmd.exe".to_string(),
                    args: Vec::new(),
                    workdir: None,
                },
                engine: crate::recipe::EngineConfig {
                    wine: meta.wine_id.clone(),
                    sync: crate::recipe::SyncMode::Auto,
                },
                graphics: crate::recipe::GraphicsConfig {
                    backend: backend_kind,
                    version: meta.backend_version.clone(),
                    hud: false,
                },
                prefix: crate::recipe::PrefixConfig::default(),
                env: Default::default(),
                process_overrides: Default::default(),
            };
            let backend = resolve_backend(&paths, &synthetic)?;
            backend.check_wine_compatibility(&wine)?;
            let overlay = ensure_runtime_overlay(&paths, &wine, backend.as_ref())?;
            let result = install_deps(
                &paths,
                &overlay,
                &game_id,
                &deps,
                DepsOptions {
                    auto_snapshot: !no_snapshot,
                    winetricks_url,
                    winetricks_sha256,
                    use_proxy: !no_proxy,
                    timeout_secs: timeout,
                },
            )?;
            let installed_str = if result.installed_now.is_empty() {
                "(none)".to_string()
            } else {
                result.installed_now.join(", ")
            };
            let already_str = if result.already_installed.is_empty() {
                "(none)".to_string()
            } else {
                result.already_installed.join(", ")
            };
            println!(
                "deps updated for {game_id}: installed={installed_str} already_installed={already_str}{}",
                result
                    .snapshot_id
                    .as_deref()
                    .map(|s| format!(" snapshot={s}"))
                    .unwrap_or_default(),
            );
            Ok(())
        }
        Commands::Prefix {
            command: PrefixCommands::Deps {
                command: DepsCommands::List { game_id },
            },
        } => {
            let paths = PhotonPaths::resolve()?;
            validate_game_id(&game_id)?;
            let manifest = paths.game_prefix_dir(&game_id).join(PREFIX_MANIFEST);
            if !manifest.is_file() {
                if paths.game_prefix_dir(&game_id).join("pfx").is_dir() {
                    return Err(PhotonError::CorruptManifest(format!(
                        "existing prefix '{game_id}' is missing {PREFIX_MANIFEST}; run `photon init {game_id} --recreate` to rebuild or `photon prefix rm {game_id}` to clean it up"
                    )));
                }
                return Err(PhotonError::PrefixNotFound(game_id));
            }
            let meta: PrefixMetadata = read_toml_file(&manifest)?;
            if meta.installed_deps.is_empty() {
                println!("no deps installed for game: {game_id}");
            } else {
                for dep in meta.installed_deps {
                    println!("{dep}");
                }
            }
            Ok(())
        }
    }
}

fn finalize_run_result(
    game_id: &str,
    timeout: Option<u64>,
    result: &RunResult,
) -> (Option<String>, Result<()>) {
    if result.dry_run {
        return (None, Ok(()));
    }
    let shared_suffix = if result.detached {
        "; shared prefix left running"
    } else {
        ""
    };
    if result.interrupted {
        return (
            None,
            Err(PhotonError::ExitStatus {
                code: 130,
                details: format!(
                    "interrupted by signal (exit 130){shared_suffix}; log: {}",
                    result.log_file.display()
                ),
            }),
        );
    }
    if result.timed_out {
        return (
            None,
            Err(PhotonError::ExitStatus {
                code: 124,
                details: format!(
                    "timed out after {}s (exit 124){shared_suffix}; log: {}",
                    timeout.unwrap_or(0),
                    result.log_file.display()
                ),
            }),
        );
    }
    if result.detached {
        let msg = format!(
            "photon run detached: shared prefix session still running (primary exit={}, log={})",
            result.exit_code,
            result.log_file.display()
        );
        let outcome = if result.user_detached || result.exit_code == 0 {
            Ok(())
        } else {
            Err(PhotonError::ExitStatus {
                code: result.exit_code,
                details: format!(
                    "run {game_id} failed with exit code {} (shared prefix still running; log: {})",
                    result.exit_code,
                    result.log_file.display()
                ),
            })
        };
        return (Some(msg), outcome);
    }
    let msg = format!(
        "photon run finished: exit={} log={}",
        result.exit_code,
        result.log_file.display()
    );
    let outcome = if result.exit_code == 0 {
        Ok(())
    } else {
        Err(PhotonError::ExitStatus {
            code: result.exit_code,
            details: format!(
                "run {game_id} failed with exit code {} (log: {})",
                result.exit_code,
                result.log_file.display()
            ),
        })
    };
    (Some(msg), outcome)
}

fn parse_workers(raw: &str) -> std::result::Result<usize, String> {
    let val: usize = raw
        .parse()
        .map_err(|_| format!("invalid worker count '{raw}' (expected integer 1..=16)"))?;
    if (1..=16).contains(&val) {
        Ok(val)
    } else {
        Err(format!("worker count {val} out of range (expected 1..=16)"))
    }
}

fn load_recipe_arg(arg: &std::path::Path) -> Result<Recipe> {
    if arg.is_file() {
        return Recipe::from_file(arg);
    }
    let paths = PhotonPaths::resolve()?;
    load_recipe_arg_with_paths(&paths, arg)
}

fn load_recipe_arg_with_paths(paths: &PhotonPaths, arg: &std::path::Path) -> Result<Recipe> {
    let resolved = resolve_recipe_path(paths, arg)?;
    match Recipe::from_file(&resolved) {
        Err(PhotonError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound
                && arg.to_str().is_some_and(validate_id) =>
        {
            let id = arg.to_str().unwrap_or_default();
            let candidate = paths.recipes_dir().join(format!("{id}.toml"));
            Err(PhotonError::InvalidInput(format!(
                "recipe '{id}' not found as a file or at {}",
                candidate.display()
            )))
        }
        other => other,
    }
}

fn format_paths_text(paths: &PhotonPaths) -> String {
    let mode = match &paths.mode {
        PathMode::PhotonHome(p) => format!("PHOTON_HOME ({})", p.display()),
        PathMode::Xdg => "XDG".to_string(),
    };
    format!(
        "mode:             {mode}\n\
         config_dir:       {}\n\
         data_dir:         {}\n\
         cache_dir:        {}\n\
         recipes_dir:      {}\n\
         engines_wine:     {}\n\
         engines_dxmt:     {}\n\
         engines_d3dmetal: {}\n\
         runtimes_dir:     {}\n\
         base_prefixes:    {}\n\
         prefixes_dir:     {}\n\
         downloads_dir:    {}\n\
         dxmt_cache:       {}\n\
         logs_dir:         {}\n\
         tmp_dir:          {}\n\
         tools_dir:        {}\n\
         community_cache:  {}\n",
        paths.config_dir.display(),
        paths.data_dir.display(),
        paths.cache_dir.display(),
        paths.recipes_dir().display(),
        paths.engines_wine_dir().display(),
        paths.engines_dxmt_dir().display(),
        paths.engines_d3dmetal_dir().display(),
        paths.runtimes_dir().display(),
        paths.base_prefixes_dir().display(),
        paths.prefixes_dir().display(),
        paths.downloads_dir().display(),
        paths.dxmt_cache_dir().display(),
        paths.logs_dir().display(),
        paths.tmp_dir().display(),
        paths.tools_dir().display(),
        paths.community_cache_dir().display(),
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn format_paths_json(paths: &PhotonPaths) -> String {
    let mode = match &paths.mode {
        PathMode::PhotonHome(_) => "photon_home",
        PathMode::Xdg => "xdg",
    };
    let field = |k: &str, v: String| format!("  \"{k}\": \"{}\"", json_escape(&v));
    let lines = [
        field("mode", mode.to_string()),
        field("config_dir", paths.config_dir.display().to_string()),
        field("data_dir", paths.data_dir.display().to_string()),
        field("cache_dir", paths.cache_dir.display().to_string()),
        field("recipes_dir", paths.recipes_dir().display().to_string()),
        field(
            "engines_wine_dir",
            paths.engines_wine_dir().display().to_string(),
        ),
        field(
            "engines_dxmt_dir",
            paths.engines_dxmt_dir().display().to_string(),
        ),
        field(
            "engines_d3dmetal_dir",
            paths.engines_d3dmetal_dir().display().to_string(),
        ),
        field("runtimes_dir", paths.runtimes_dir().display().to_string()),
        field(
            "base_prefixes_dir",
            paths.base_prefixes_dir().display().to_string(),
        ),
        field("prefixes_dir", paths.prefixes_dir().display().to_string()),
        field("downloads_dir", paths.downloads_dir().display().to_string()),
        field(
            "dxmt_cache_dir",
            paths.dxmt_cache_dir().display().to_string(),
        ),
        field("logs_dir", paths.logs_dir().display().to_string()),
        field("tmp_dir", paths.tmp_dir().display().to_string()),
        field("tools_dir", paths.tools_dir().display().to_string()),
        field(
            "community_cache_dir",
            paths.community_cache_dir().display().to_string(),
        ),
    ];
    format!("{{\n{}\n}}\n", lines.join(",\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn format_paths_json_escapes_special_characters() {
        let paths = PhotonPaths::resolve_from_env(
            Some(Path::new("/tmp/a\"b\\c\td")),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let json = format_paths_json(&paths);
        assert!(json.contains("\"mode\": \"photon_home\""));
        assert!(json.contains("/tmp/a\\\"b\\\\c\\td/config"));
    }

    #[test]
    fn clap_rejects_conflicting_hud_flags_and_parses_extra_args() {
        let conflict = Cli::try_parse_from(["photon", "run", "game.toml", "--hud", "--no-hud"]);
        assert!(conflict.is_err());

        let parsed = Cli::try_parse_from([
            "photon",
            "run",
            "game.toml",
            "--no-hud",
            "--timeout",
            "15",
            "--override-exe",
            r"C:\Launcher.exe",
            "--detach",
            "--",
            "--arg1",
        ])
        .expect("should parse valid run args");

        match parsed.command {
            Commands::Run {
                hud,
                no_hud,
                timeout,
                override_exe,
                detach,
                extra_args,
                ..
            } => {
                assert!(!hud);
                assert!(no_hud);
                assert_eq!(timeout, Some(15));
                assert_eq!(override_exe.as_deref(), Some(r"C:\Launcher.exe"));
                assert!(detach);
                assert_eq!(extra_args, vec!["--arg1"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn clap_parses_prefix_snapshot_subcommands() {
        let create = Cli::try_parse_from([
            "photon",
            "prefix",
            "snapshot",
            "create",
            "demo",
            "--name",
            "clean",
            "--note",
            "baseline",
        ])
        .expect("parse snapshot create");
        assert!(matches!(
            create.command,
            Commands::Prefix {
                command: PrefixCommands::Snapshot {
                    command: SnapshotCommands::Create {
                        game_id,
                        name: Some(name),
                        note: Some(note),
                    }
                }
            } if game_id == "demo" && name == "clean" && note == "baseline"
        ));

        assert!(Cli::try_parse_from(["photon", "prefix", "snapshot", "list", "demo"]).is_ok());
        assert!(
            Cli::try_parse_from(["photon", "prefix", "snapshot", "restore", "demo", "clean"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from(["photon", "prefix", "snapshot", "rm", "demo", "clean"]).is_ok()
        );
    }

    #[test]
    fn clap_parses_engine_cache_init_and_deps_commands() {
        assert!(Cli::try_parse_from(["photon", "engine", "available"]).is_ok());
        assert!(Cli::try_parse_from(["photon", "engine", "available", "wine"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "photon",
                "engine",
                "install",
                "dxmt",
                "v0.81",
                "--workers",
                "2",
                "--no-proxy",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["photon", "engine", "inspect", "wine", "s1"]).is_ok());
        assert!(Cli::try_parse_from(["photon", "engine", "rm", "dxmt", "v0.81", "--force"]).is_ok());
        assert!(Cli::try_parse_from(["photon", "cache", "clean"]).is_err());
        assert!(Cli::try_parse_from(["photon", "cache", "clean", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["photon", "init", "game.toml", "--skip-deps", "--recreate"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "photon",
                "init",
                "mygame",
                "--from-prefix",
                "steam:installed",
                "--recreate",
                "--skip-deps",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["photon", "init", "mygame", "--from-prefix", "steam"]).is_ok());
        assert!(Cli::try_parse_from(["photon", "engine", "register", "d3dmetal", "--id", "g", "--path", "/p"]).is_err());
        assert!(Cli::try_parse_from(["photon", "engine", "install", "d3dmetal", "g"]).is_err());
        assert!(Cli::try_parse_from(["photon", "engine", "available", "d3dmetal"]).is_err());
        assert!(Cli::try_parse_from(["photon", "engine", "install", "wine", "s1", "--workers", "0"]).is_err());
        assert!(Cli::try_parse_from(["photon", "engine", "install", "wine", "s1", "--workers", "17"]).is_err());
        assert!(Cli::try_parse_from(["photon", "engine", "install", "wine", "s1", "--workers", "16"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "photon",
                "prefix",
                "deps",
                "install",
                "demo",
                "vcrun2019",
                "--no-snapshot",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["photon", "prefix", "deps", "list", "demo"]).is_ok());

        let err_124 = PhotonError::ExitStatus {
            code: 124,
            details: "timed out".to_string(),
        };
        assert_eq!(err_124.exit_code(), 124);
        let err_130 = PhotonError::ExitStatus {
            code: 130,
            details: "interrupted".to_string(),
        };
        assert_eq!(err_130.exit_code(), 130);
        let err_0 = PhotonError::ExitStatus {
            code: 0,
            details: "zero clamped".to_string(),
        };
        assert_eq!(err_0.exit_code(), 1);
        let err_300 = PhotonError::ExitStatus {
            code: 300,
            details: "high clamped".to_string(),
        };
        assert_eq!(err_300.exit_code(), 255);
        assert!(matches!(
            Cli::try_parse_from(["photon", "tui"]).map(|c| c.command),
            Ok(Commands::Tui)
        ));
    }

    #[test]
    fn clap_parses_community_recipe_subcommands() {
        assert!(Cli::try_parse_from(["photon", "recipe", "list"]).is_ok());
        assert!(Cli::try_parse_from(["photon", "recipe", "sync", "--no-proxy"]).is_ok());
        assert!(Cli::try_parse_from(["photon", "recipe", "search", "heaven"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "photon",
                "recipe",
                "apply",
                "unigine-heaven",
                "--game-dir",
                "/tmp/heaven",
                "--force",
                "--no-proxy",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["photon", "recipe", "validate-all", "./recipes"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "photon",
                "engine",
                "import",
                "d3dmetal",
                "--id",
                "gptk2",
                "--path",
                "/path/to/gptk",
            ])
            .is_ok()
        );
    }

    #[test]
    fn finalize_run_result_handles_all_outcomes() {
        let log = PathBuf::from("/tmp/game.log");

        // dry_run
        let dry = RunResult {
            exit_code: 0,
            timed_out: false,
            interrupted: false,
            detached: false,
            user_detached: false,
            log_file: log.clone(),
            dry_run: true,
        };
        let (msg, res) = finalize_run_result("demo", None, &dry);
        assert!(msg.is_none());
        assert!(res.is_ok());

        // interrupted (exclusive & shared detached)
        for detached in [false, true] {
            let r = RunResult {
                exit_code: 130,
                timed_out: false,
                interrupted: true,
                detached,
                user_detached: false,
                log_file: log.clone(),
                dry_run: false,
            };
            let (msg, res) = finalize_run_result("demo", None, &r);
            assert!(msg.is_none());
            match res.expect_err("interrupted must err") {
                PhotonError::ExitStatus { code, details } => {
                    assert_eq!(code, 130);
                    assert_eq!(
                        details.contains("; shared prefix left running"),
                        detached,
                        "details: {details}"
                    );
                    assert!(details.contains("/tmp/game.log"), "details: {details}");
                }
                other => panic!("unexpected error: {other:?}"),
            }
        }

        // timed_out (exclusive & shared detached)
        for detached in [false, true] {
            let r = RunResult {
                exit_code: 124,
                timed_out: true,
                interrupted: false,
                detached,
                user_detached: false,
                log_file: log.clone(),
                dry_run: false,
            };
            let (msg, res) = finalize_run_result("demo", Some(45), &r);
            assert!(msg.is_none());
            match res.expect_err("timed_out must err") {
                PhotonError::ExitStatus { code, details } => {
                    assert_eq!(code, 124);
                    assert!(details.contains("45s"), "details: {details}");
                    assert_eq!(
                        details.contains("; shared prefix left running"),
                        detached,
                        "details: {details}"
                    );
                    assert!(details.contains("/tmp/game.log"), "details: {details}");
                }
                other => panic!("unexpected error: {other:?}"),
            }
        }

        // user-initiated Ctrl+C detach with non-zero primary exit -> Ok(())
        let user_detached = RunResult {
            exit_code: 42,
            timed_out: false,
            interrupted: false,
            detached: true,
            user_detached: true,
            log_file: log.clone(),
            dry_run: false,
        };
        let (msg, res) = finalize_run_result("steam", None, &user_detached);
        assert!(res.is_ok());
        assert_eq!(
            msg.as_deref(),
            Some("photon run detached: shared prefix session still running (primary exit=42, log=/tmp/game.log)")
        );

        // process-mode / --detach with non-zero primary exit -> Err(ExitStatus { code: 42 })
        let process_detached_fail = RunResult {
            exit_code: 42,
            timed_out: false,
            interrupted: false,
            detached: true,
            user_detached: false,
            log_file: log.clone(),
            dry_run: false,
        };
        let (msg, res) = finalize_run_result("steam", None, &process_detached_fail);
        assert_eq!(
            msg.as_deref(),
            Some("photon run detached: shared prefix session still running (primary exit=42, log=/tmp/game.log)")
        );
        match res.expect_err("non-zero process-mode detach must propagate exit code") {
            PhotonError::ExitStatus { code, details } => {
                assert_eq!(code, 42);
                assert!(details.contains("steam"), "details: {details}");
                assert!(
                    details.contains("shared prefix still running"),
                    "details: {details}"
                );
                assert!(details.contains("/tmp/game.log"), "details: {details}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        // process-mode / --detach with exit code 0 -> Ok(())
        let process_detached_ok = RunResult {
            exit_code: 0,
            timed_out: false,
            interrupted: false,
            detached: true,
            user_detached: false,
            log_file: log.clone(),
            dry_run: false,
        };
        let (msg, res) = finalize_run_result("steam", None, &process_detached_ok);
        assert!(res.is_ok());
        assert_eq!(
            msg.as_deref(),
            Some("photon run detached: shared prefix session still running (primary exit=0, log=/tmp/game.log)")
        );

        // normal exit 0 -> Ok(())
        let ok = RunResult {
            exit_code: 0,
            timed_out: false,
            interrupted: false,
            detached: false,
            user_detached: false,
            log_file: log.clone(),
            dry_run: false,
        };
        let (msg, res) = finalize_run_result("demo", None, &ok);
        assert!(res.is_ok());
        assert_eq!(
            msg.as_deref(),
            Some("photon run finished: exit=0 log=/tmp/game.log")
        );

        // normal non-zero exit -> Err(ExitStatus)
        let fail = RunResult {
            exit_code: 7,
            timed_out: false,
            interrupted: false,
            detached: false,
            user_detached: false,
            log_file: log,
            dry_run: false,
        };
        let (msg, res) = finalize_run_result("demo", None, &fail);
        assert_eq!(
            msg.as_deref(),
            Some("photon run finished: exit=7 log=/tmp/game.log")
        );
        match res.expect_err("non-zero must err") {
            PhotonError::ExitStatus { code, details } => {
                assert_eq!(code, 7);
                assert!(details.contains("demo"), "details: {details}");
                assert!(details.contains("/tmp/game.log"), "details: {details}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
