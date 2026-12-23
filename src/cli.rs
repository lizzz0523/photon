use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::doctor::run_doctor;
use crate::engine::{list_dxmt_engines, list_wine_engines, register_dxmt, register_wine};
use crate::error::{PhotonError, Result};
use crate::paths::{PathMode, PhotonPaths};
use crate::prefix::{init_recipe_prefix, remove_prefix, reset_prefix};
use crate::recipe::Recipe;
use crate::runner::{RunOptions, run_recipe};

#[derive(Debug, Parser)]
#[command(
    name = "photon",
    about = "Declarative Windows game launcher orchestrator for macOS"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Show resolved config, data, and cache paths
    Paths {
        /// Output paths as JSON
        #[arg(long)]
        json: bool,
    },

    /// Check host environment (Rosetta 2, APFS CoW, registered engines)
    Doctor,

    /// Recipe inspection and validation commands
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
        /// Path to game.toml recipe
        recipe: PathBuf,
    },

    /// Launch a game from a recipe
    Run {
        /// Path to game.toml recipe
        recipe: PathBuf,
        #[arg(long, conflicts_with = "no_hud")]
        hud: bool,
        #[arg(long, conflicts_with = "hud")]
        no_hud: bool,
        #[arg(long)]
        debug: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(last = true)]
        extra_args: Vec<String>,
    },

    /// Prefix lifecycle commands
    Prefix {
        #[command(subcommand)]
        command: PrefixCommands,
    },
}

#[derive(Debug, Subcommand)]
pub enum RecipeCommands {
    /// Validate a game.toml v1 recipe
    Validate {
        /// Path to game.toml file
        path: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum EngineCommands {
    /// Register a local Wine or DXMT engine
    Register {
        #[arg(value_enum)]
        kind: EngineKindArg,
        #[arg(long)]
        id: String,
        #[arg(long)]
        path: PathBuf,
    },
    /// List registered Wine and DXMT engines
    List,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum EngineKindArg {
    Wine,
    Dxmt,
}

#[derive(Debug, Subcommand)]
pub enum PrefixCommands {
    /// Remove a game's prefix directory
    Rm { game_id: String },
    /// Reset a game's prefix from its base prefix
    Reset { game_id: String },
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
            command: RecipeCommands::Validate { path },
        } => {
            let recipe = Recipe::from_file(&path)?;
            println!(
                "valid recipe: id={} schema=v{} wine={} backend={:?}{} sync={:?} mode={:?}",
                recipe.game.id,
                recipe.schema_version,
                recipe.engine.wine,
                recipe.graphics.backend,
                recipe
                    .graphics
                    .version
                    .as_deref()
                    .map(|v| format!("({v})"))
                    .unwrap_or_default(),
                recipe.engine.sync,
                recipe.prefix.mode,
            );
            Ok(())
        }
        Commands::Engine {
            command: EngineCommands::Register { kind, id, path },
        } => {
            let paths = PhotonPaths::resolve()?;
            match kind {
                EngineKindArg::Wine => {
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
                EngineKindArg::Dxmt => {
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
            command: EngineCommands::List,
        } => {
            let paths = PhotonPaths::resolve()?;
            let wines = list_wine_engines(&paths)?;
            let dxmts = list_dxmt_engines(&paths)?;
            if wines.is_empty() && dxmts.is_empty() {
                println!("no engines registered");
                return Ok(());
            }
            for w in wines {
                println!(
                    "wine  {}  version={}  msync={}  esync={}  dxmt_metal_view={}  wow64={}  root={}",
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
                    "dxmt  {}  version={}  64bit={}  32bit={}  root={}",
                    d.id, d.version, d.supports_64bit, d.supports_32bit, d.root,
                );
            }
            Ok(())
        }
        Commands::Init { recipe } => {
            let paths = PhotonPaths::resolve()?;
            let parsed = Recipe::from_file(&recipe)?;
            let summary = init_recipe_prefix(&paths, &parsed)?;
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
            extra_args,
        } => {
            let paths = PhotonPaths::resolve()?;
            let parsed = Recipe::from_file(&recipe)?;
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
                    extra_args,
                },
            )?;
            if result.dry_run {
                return Ok(());
            }
            if result.timed_out {
                return Err(PhotonError::CommandFailed {
                    cmd: "run".to_string(),
                    details: format!(
                        "timed out after {}s (exit 124); log: {}",
                        timeout.unwrap_or(0),
                        result.log_file.display()
                    ),
                });
            }
            eprintln!(
                "photon run finished: exit={} log={}",
                result.exit_code,
                result.log_file.display()
            );
            if result.exit_code == 0 {
                Ok(())
            } else {
                Err(PhotonError::CommandFailed {
                    cmd: format!("run {}", parsed.game.id),
                    details: format!(
                        "exit code {} (log: {})",
                        result.exit_code,
                        result.log_file.display()
                    ),
                })
            }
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
    }
}

fn format_paths_text(paths: &PhotonPaths) -> String {
    let mode = match &paths.mode {
        PathMode::PhotonHome(p) => format!("PHOTON_HOME ({})", p.display()),
        PathMode::Xdg => "XDG".to_string(),
    };
    format!(
        "mode:          {mode}\n\
         config_dir:    {}\n\
         data_dir:      {}\n\
         cache_dir:     {}\n\
         recipes_dir:   {}\n\
         engines_wine:  {}\n\
         engines_dxmt:  {}\n\
         runtimes_dir:  {}\n\
         base_prefixes: {}\n\
         prefixes_dir:  {}\n\
         downloads_dir: {}\n\
         dxmt_cache:    {}\n\
         logs_dir:      {}\n\
         tmp_dir:       {}\n",
        paths.config_dir.display(),
        paths.data_dir.display(),
        paths.cache_dir.display(),
        paths.recipes_dir().display(),
        paths.engines_wine_dir().display(),
        paths.engines_dxmt_dir().display(),
        paths.runtimes_dir().display(),
        paths.base_prefixes_dir().display(),
        paths.prefixes_dir().display(),
        paths.downloads_dir().display(),
        paths.dxmt_cache_dir().display(),
        paths.logs_dir().display(),
        paths.tmp_dir().display(),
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

pub(crate) fn format_paths_json(paths: &PhotonPaths) -> String {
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
            "--",
            "-mode",
            "dx11",
        ])
        .expect("should parse valid run args");

        match parsed.command {
            Commands::Run {
                hud,
                no_hud,
                timeout,
                extra_args,
                ..
            } => {
                assert!(!hud);
                assert!(no_hud);
                assert_eq!(timeout, Some(15));
                assert_eq!(extra_args, vec!["-mode", "dx11"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
