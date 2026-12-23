use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::warn;

use crate::backend::{GraphicsBackend, resolve_backend};
use crate::engine::{WineEngine, join_rel, load_wine_engine};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;
use crate::prefix::{init_recipe_prefix, kill_wineserver, run_wine_with_timeout};
use crate::recipe::{PrefixArch, PrefixMode, Recipe, SyncMode, merge_dll_overrides};

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub hud: Option<bool>,
    pub debug: Option<String>,
    pub dry_run: bool,
    pub timeout_secs: Option<u64>,
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub wine_bin: PathBuf,
    pub wineserver_bin: PathBuf,
    pub exe: String,
    pub args: Vec<String>,
    pub workdir: Option<PathBuf>,
    pub prefix_dir: PathBuf,
    pub log_file: PathBuf,
    pub env: BTreeMap<String, String>,
    pub env_remove: Vec<String>,
    pub prefix_mode: PrefixMode,
    pub timeout: Option<Duration>,
    pub stream_stderr: bool,
}

impl LaunchPlan {
    pub fn render_dry_run(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("wine_bin:      {}\n", self.wine_bin.display()));
        out.push_str(&format!("wineserver:    {}\n", self.wineserver_bin.display()));
        out.push_str(&format!("prefix_dir:    {}\n", self.prefix_dir.display()));
        out.push_str(&format!("prefix_mode:   {:?}\n", self.prefix_mode));
        out.push_str(&format!("log_file:      {}\n", self.log_file.display()));
        out.push_str(&format!("exe:           {}\n", self.exe));
        out.push_str(&format!("args:          {:?}\n", self.args));
        if let Some(wd) = &self.workdir {
            out.push_str(&format!("workdir:       {}\n", wd.display()));
        }
        if let Some(t) = self.timeout {
            out.push_str(&format!("timeout:       {}s\n", t.as_secs()));
        }
        if !self.env_remove.is_empty() {
            out.push_str(&format!("env_remove:    {}\n", self.env_remove.join(", ")));
        }
        out.push_str("env:\n");
        for (k, v) in &self.env {
            out.push_str(&format!("  {k}={v}\n"));
        }
        out
    }

    fn env_vec(&self) -> Vec<(String, String)> {
        self.env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub exit_code: i32,
    pub timed_out: bool,
    pub log_file: PathBuf,
    pub dry_run: bool,
}

pub fn resolve_winedebug(spec: &str) -> Result<String> {
    let trimmed = spec.trim();
    match trimmed {
        "dll" => Ok("+loaddll,err+module".to_string()),
        "err" => Ok("err+all".to_string()),
        "audio" => Ok("+dsound,+mmdevapi,+winecoreaudio,err+all".to_string()),
        "all" => Ok("+loaddll,err+all,fixme+d3d,fixme+dxmt".to_string()),
        s if s.starts_with('+')
            || s.starts_with('-')
            || s.starts_with("err")
            || s.starts_with("warn")
            || s.starts_with("fixme")
            || s.starts_with("trace") =>
        {
            Ok(s.to_string())
        }
        other => Err(PhotonError::InvalidRecipe(format!(
            "unknown --debug preset '{other}' (expected dll, err, audio, all, or raw WINEDEBUG spec)"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchTargets {
    pub wine_bin: PathBuf,
    pub wineserver_bin: PathBuf,
    pub prefix_dir: PathBuf,
}

pub fn build_launch_plan(
    paths: &PhotonPaths,
    recipe: &Recipe,
    wine: &WineEngine,
    backend: &dyn GraphicsBackend,
    targets: LaunchTargets,
    opts: &RunOptions,
) -> Result<LaunchPlan> {
    let LaunchTargets {
        wine_bin,
        wineserver_bin,
        prefix_dir,
    } = targets;
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut env_remove: Vec<String> = Vec::new();

    // Isolation environment
    env.insert("WINEPREFIX".to_string(), prefix_dir.display().to_string());
    env.insert("TMPDIR".to_string(), paths.tmp_dir().display().to_string());
    env.insert(
        "XDG_CONFIG_HOME".to_string(),
        paths.config_dir.display().to_string(),
    );
    env.insert(
        "XDG_DATA_HOME".to_string(),
        paths.data_dir.display().to_string(),
    );
    env.insert(
        "XDG_CACHE_HOME".to_string(),
        paths.cache_dir.display().to_string(),
    );

    if recipe.prefix.arch == PrefixArch::Win64 {
        env.insert("WINEARCH".to_string(), "win64".to_string());
    } else {
        env_remove.push("WINEARCH".to_string());
    }

    // Sync primitive resolution based on probed Wine capabilities
    match recipe.engine.sync {
        SyncMode::Auto => {
            if wine.supports_msync {
                env.insert("WINEMSYNC".to_string(), "1".to_string());
                env_remove.push("WINEESYNC".to_string());
            } else if wine.supports_esync {
                env.insert("WINEESYNC".to_string(), "1".to_string());
                env_remove.push("WINEMSYNC".to_string());
            } else {
                env_remove.push("WINEMSYNC".to_string());
                env_remove.push("WINEESYNC".to_string());
            }
        }
        SyncMode::Msync => {
            if wine.supports_msync {
                env.insert("WINEMSYNC".to_string(), "1".to_string());
            } else {
                warn!(
                    wine = %wine.id,
                    "recipe requested sync=msync but engine does not advertise msync support"
                );
                env_remove.push("WINEMSYNC".to_string());
            }
        }
        SyncMode::Esync => {
            if wine.supports_esync {
                env.insert("WINEESYNC".to_string(), "1".to_string());
            } else {
                warn!(
                    wine = %wine.id,
                    "recipe requested sync=esync but engine does not advertise esync support"
                );
                env_remove.push("WINEESYNC".to_string());
            }
        }
        SyncMode::None => {
            env_remove.push("WINEMSYNC".to_string());
            env_remove.push("WINEESYNC".to_string());
        }
    }

    // HUD & backend environment
    let effective_hud = opts.hud.unwrap_or(recipe.graphics.hud);
    for (k, v) in backend.env_vars(paths, effective_hud) {
        env.insert(k, v);
    }
    if !effective_hud {
        env.remove("MTL_HUD_ENABLED");
        env_remove.push("MTL_HUD_ENABLED".to_string());
    }

    // WINEDLLOVERRIDES: base headless + backend overrides + user overrides
    let mut base_overrides: Vec<(&str, &str)> = vec![("winemenubuilder.exe", "d")];
    if recipe.prefix.headless_safe {
        base_overrides.push(("mscoree", "d"));
        base_overrides.push(("mshtml", "d"));
    }
    base_overrides.extend(backend.dll_overrides());
    let merged_overrides = merge_dll_overrides(
        &base_overrides,
        recipe.env.get("WINEDLLOVERRIDES").map(String::as_str),
    );
    if !merged_overrides.is_empty() {
        env.insert("WINEDLLOVERRIDES".to_string(), merged_overrides);
    }

    // Apply additional recipe env vars (excluding WINEDLLOVERRIDES)
    for (k, v) in &recipe.env {
        if k != "WINEDLLOVERRIDES" {
            env.insert(k.clone(), v.clone());
        }
    }

    // WINEDEBUG resolution
    let winedebug = if let Some(spec) = opts.debug.as_deref() {
        resolve_winedebug(spec)?
    } else if let Some(existing) = recipe.env.get("WINEDEBUG") {
        existing.clone()
    } else {
        "err+all".to_string()
    };
    env.insert("WINEDEBUG".to_string(), winedebug);

    // Workdir resolution
    let workdir = recipe
        .game
        .workdir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let exe_path = Path::new(&recipe.game.exe);
            if exe_path.is_file() {
                exe_path.parent().map(Path::to_path_buf)
            } else {
                None
            }
        });

    let mut args = recipe.game.args.clone();
    args.extend(opts.extra_args.iter().cloned());

    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let log_file = paths
        .logs_dir()
        .join(format!("{}-{unix_secs}.log", recipe.game.id));

    Ok(LaunchPlan {
        wine_bin,
        wineserver_bin,
        exe: recipe.game.exe.clone(),
        args,
        workdir,
        prefix_dir,
        log_file,
        env,
        env_remove,
        prefix_mode: recipe.prefix.mode,
        timeout: opts.timeout_secs.map(Duration::from_secs),
        stream_stderr: opts.debug.is_some(),
    })
}

fn spawn_byte_tee<R: Read + Send + 'static, W: Write + Send + 'static>(
    mut reader: R,
    log: Arc<Mutex<File>>,
    mut mirror: Option<W>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    if let Ok(mut file) = log.lock() {
                        let _ = file.write_all(chunk);
                    }
                    if let Some(out) = mirror.as_mut() {
                        let _ = out.write_all(chunk);
                        let _ = out.flush();
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

pub fn run_recipe(paths: &PhotonPaths, recipe: &Recipe, opts: RunOptions) -> Result<RunResult> {
    recipe.validate()?;

    let wine = load_wine_engine(paths, &recipe.engine.wine)?;
    let backend = resolve_backend(paths, recipe)?;
    backend.check_wine_compatibility(&wine)?;

    if opts.dry_run {
        let overlay_dir = paths
            .runtimes_dir()
            .join(format!("{}__{}", wine.id, backend.cache_key()));
        let wine_root = join_rel(&overlay_dir, &wine.root);
        let plan = build_launch_plan(
            paths,
            recipe,
            &wine,
            backend.as_ref(),
            LaunchTargets {
                wine_bin: wine_root.join(&wine.wine_bin),
                wineserver_bin: wine_root.join(&wine.wineserver_bin),
                prefix_dir: paths.game_prefix_dir(&recipe.game.id).join("pfx"),
            },
            &opts,
        )?;
        print!("{}", plan.render_dry_run());
        return Ok(RunResult {
            exit_code: 0,
            timed_out: false,
            log_file: plan.log_file,
            dry_run: true,
        });
    }

    let summary = init_recipe_prefix(paths, recipe)?;
    let wine_root = join_rel(&summary.overlay_dir, &wine.root);
    let plan = build_launch_plan(
        paths,
        recipe,
        &wine,
        backend.as_ref(),
        LaunchTargets {
            wine_bin: wine_root.join(&wine.wine_bin),
            wineserver_bin: wine_root.join(&wine.wineserver_bin),
            prefix_dir: summary.prefix_dir,
        },
        &opts,
    )?;

    if let Some(parent) = plan.log_file.parent() {
        fs::create_dir_all(parent).map_err(|source| PhotonError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let log_handle = File::create(&plan.log_file).map_err(|source| PhotonError::Io {
        path: plan.log_file.clone(),
        source,
    })?;
    let shared_log = Arc::new(Mutex::new(log_handle));

    let mut cmd = Command::new(&plan.wine_bin);
    cmd.arg(&plan.exe)
        .args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(wd) = &plan.workdir {
        cmd.current_dir(wd);
    }
    for k in &plan.env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in &plan.env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|source| PhotonError::Io {
        path: plan.wine_bin.clone(),
        source,
    })?;

    let stdout_thread = child
        .stdout
        .take()
        .map(|s| spawn_byte_tee(s, Arc::clone(&shared_log), Some(io::stdout())));
    let stderr_mirror = if plan.stream_stderr {
        Some(io::stderr())
    } else {
        None
    };
    let stderr_thread = child
        .stderr
        .take()
        .map(|s| spawn_byte_tee(s, Arc::clone(&shared_log), stderr_mirror));

    let mut timed_out = false;
    let exit_code = match plan.timeout {
        Some(limit) => {
            let start = Instant::now();
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status.code().unwrap_or(1),
                    Ok(None) => {
                        if start.elapsed() >= limit {
                            timed_out = true;
                            let _ = child.kill();
                            let _ = child.wait();
                            break 124;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(source) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(PhotonError::Io {
                            path: plan.wine_bin.clone(),
                            source,
                        });
                    }
                }
            }
        }
        None => child
            .wait()
            .map_err(|source| PhotonError::Io {
                path: plan.wine_bin.clone(),
                source,
            })?
            .code()
            .unwrap_or(1),
    };

    if let Some(t) = stdout_thread {
        let _ = t.join();
    }
    if let Some(t) = stderr_thread {
        let _ = t.join();
    }

    // Always clean up wineserver according to prefix mode
    let envs = plan.env_vec();
    match plan.prefix_mode {
        PrefixMode::Exclusive => {
            kill_wineserver(&plan.wineserver_bin, &envs);
        }
        PrefixMode::Shared => {
            if let Err(err) = run_wine_with_timeout(
                &plan.wineserver_bin,
                &["-w"],
                &plan.wineserver_bin,
                &envs,
                Duration::from_secs(30),
            ) {
                warn!(error = %err, "wineserver -w timed out in shared mode");
            }
        }
    }

    Ok(RunResult {
        exit_code,
        timed_out,
        log_file: plan.log_file,
        dry_run: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::dxmt::DxmtBackend;
    use crate::engine::EngineKind;
    use crate::recipe::{
        EngineConfig, GameConfig, GraphicsBackendKind, GraphicsConfig, PrefixConfig, SCHEMA_VERSION,
    };
    use tempfile::TempDir;

    fn mock_wine(msync: bool, esync: bool) -> WineEngine {
        WineEngine {
            id: "mock-wine".to_string(),
            kind: EngineKind::Wine,
            version: "1.0".to_string(),
            root: ".".to_string(),
            wine_bin: "bin/wine".to_string(),
            wineserver_bin: "bin/wineserver".to_string(),
            supports_msync: msync,
            supports_esync: esync,
            supports_dxmt_metal_view: true,
            supports_wow64: true,
        }
    }

    fn base_recipe(sync: SyncMode, hud: bool) -> Recipe {
        let mut env = BTreeMap::new();
        env.insert("WINEDLLOVERRIDES".to_string(), "d3dcompiler_47=n,b;dxgi=b".to_string());
        env.insert("CUSTOM_FOO".to_string(), "bar".to_string());
        Recipe {
            schema_version: SCHEMA_VERSION,
            game: GameConfig {
                id: "demo-game".to_string(),
                name: None,
                exe: "demo.exe".to_string(),
                args: vec!["-fullscreen".to_string()],
                workdir: None,
            },
            engine: EngineConfig {
                wine: "mock-wine".to_string(),
                sync,
            },
            graphics: GraphicsConfig {
                backend: GraphicsBackendKind::Dxmt,
                version: Some("v0.81".to_string()),
                hud,
            },
            prefix: PrefixConfig {
                arch: PrefixArch::Win64,
                mode: PrefixMode::Exclusive,
                headless_safe: true,
            },
            env,
            process_overrides: Default::default(),
        }
    }

    fn mock_targets() -> LaunchTargets {
        LaunchTargets {
            wine_bin: PathBuf::from("wine"),
            wineserver_bin: PathBuf::from("wineserver"),
            prefix_dir: PathBuf::from("pfx"),
        }
    }

    #[test]
    fn sync_resolution_matches_engine_capabilities() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let backend = DxmtBackend::new("v0.81".to_string(), tmp.path().to_path_buf());
        let opts = RunOptions::default();

        // Auto picks msync first, then esync, then none
        let p_msync = build_launch_plan(
            &paths,
            &base_recipe(SyncMode::Auto, false),
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &opts,
        )
        .unwrap();
        assert_eq!(p_msync.env.get("WINEMSYNC").map(String::as_str), Some("1"));
        assert!(!p_msync.env.contains_key("WINEESYNC"));

        let p_esync = build_launch_plan(
            &paths,
            &base_recipe(SyncMode::Auto, false),
            &mock_wine(false, true),
            &backend,
            mock_targets(),
            &opts,
        )
        .unwrap();
        assert_eq!(p_esync.env.get("WINEESYNC").map(String::as_str), Some("1"));
        assert!(!p_esync.env.contains_key("WINEMSYNC"));

        let p_none = build_launch_plan(
            &paths,
            &base_recipe(SyncMode::Auto, false),
            &mock_wine(false, false),
            &backend,
            mock_targets(),
            &opts,
        )
        .unwrap();
        assert!(!p_none.env.contains_key("WINEMSYNC"));
        assert!(!p_none.env.contains_key("WINEESYNC"));

        // Explicit Msync on incapable engine removes WINEMSYNC instead of exporting it
        let p_forced = build_launch_plan(
            &paths,
            &base_recipe(SyncMode::Msync, false),
            &mock_wine(false, false),
            &backend,
            mock_targets(),
            &opts,
        )
        .unwrap();
        assert!(!p_forced.env.contains_key("WINEMSYNC"));
        assert!(p_forced.env_remove.contains(&"WINEMSYNC".to_string()));
    }

    #[test]
    fn hud_and_dll_overrides_and_dry_run_render_cleanly() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let backend = DxmtBackend::new("v0.81".to_string(), tmp.path().to_path_buf());
        let recipe = base_recipe(SyncMode::None, true);

        let no_hud_plan = build_launch_plan(
            &paths,
            &recipe,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions {
                hud: Some(false),
                debug: Some("dll".to_string()),
                extra_args: vec!["--bench".to_string()],
                ..Default::default()
            },
        )
        .unwrap();

        assert!(!no_hud_plan.env.contains_key("MTL_HUD_ENABLED"));
        assert!(no_hud_plan.env_remove.contains(&"MTL_HUD_ENABLED".to_string()));
        assert_eq!(
            no_hud_plan.env.get("WINEDEBUG").map(String::as_str),
            Some("+loaddll,err+module")
        );
        assert_eq!(
            no_hud_plan.env.get("CUSTOM_FOO").map(String::as_str),
            Some("bar")
        );
        assert_eq!(
            no_hud_plan.env.get("WINEDLLOVERRIDES").map(String::as_str),
            Some("d3d10core=n,b;d3d11=n,b;d3dcompiler_47=n,b;dxgi=b;mscoree=d;mshtml=d;winemenubuilder.exe=d;winemetal=n,b")
        );
        assert_eq!(no_hud_plan.args, vec!["-fullscreen", "--bench"]);

        let rendered = no_hud_plan.render_dry_run();
        assert!(rendered.contains("WINEDLLOVERRIDES="));
        assert!(rendered.contains("DXMT_METAL_SHADER_CACHE_PATH="));
        assert!(rendered.contains("TMPDIR="));
    }

    #[test]
    fn debug_preset_and_workdir_auto_derivation() {
        assert_eq!(resolve_winedebug("dll").unwrap(), "+loaddll,err+module");
        assert_eq!(resolve_winedebug("err").unwrap(), "err+all");
        assert_eq!(
            resolve_winedebug("audio").unwrap(),
            "+dsound,+mmdevapi,+winecoreaudio,err+all"
        );
        assert_eq!(
            resolve_winedebug("all").unwrap(),
            "+loaddll,err+all,fixme+d3d,fixme+dxmt"
        );
        assert_eq!(resolve_winedebug("+tid,err+seh").unwrap(), "+tid,err+seh");
        assert!(resolve_winedebug("bogus").is_err());

        let tmp = TempDir::new().unwrap();
        let exe_dir = tmp.path().join("game/bin");
        fs::create_dir_all(&exe_dir).unwrap();
        let exe_file = exe_dir.join("app.exe");
        fs::write(&exe_file, b"mz").unwrap();

        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let backend = DxmtBackend::new("v0.81".to_string(), tmp.path().to_path_buf());
        let mut recipe = base_recipe(SyncMode::Auto, false);
        recipe.game.exe = exe_file.display().to_string();
        recipe.prefix.arch = PrefixArch::Wow64;

        let plan = build_launch_plan(
            &paths,
            &recipe,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions::default(),
        )
        .unwrap();

        assert_eq!(plan.workdir.as_deref(), Some(exe_dir.as_path()));
        assert!(!plan.env.contains_key("WINEARCH"));
    }
}
