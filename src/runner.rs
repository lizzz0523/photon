use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::{debug, warn};

use crate::backend::{GraphicsBackend, resolve_backend};
use crate::engine::{WineEngine, join_rel, load_wine_engine};
use crate::error::{PhotonError, Result};
use crate::paths::{PhotonPaths, absolutize_if_relative};
use crate::prefix::appdefaults::{expand_app_defaults, normalize_dll_name};
use crate::prefix::{WineserverWaitOutcome, init_recipe_prefix, kill_wineserver, wait_wineserver};
use crate::recipe::{
    PrefixArch, PrefixMode, PrefixWaitMode, Recipe, SyncMode, merge_dll_overrides,
};

#[derive(Debug, Clone, Default)]
pub(crate) struct RunOptions {
    pub(crate) hud: Option<bool>,
    pub(crate) debug: Option<String>,
    pub(crate) dry_run: bool,
    pub(crate) timeout_secs: Option<u64>,
    pub(crate) override_exe: Option<String>,
    pub(crate) detach: bool,
    pub(crate) extra_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LaunchTargets {
    wine_bin: PathBuf,
    wineserver_bin: PathBuf,
    prefix_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LaunchPlan {
    wine_bin: PathBuf,
    wineserver_bin: PathBuf,
    exe: String,
    args: Vec<String>,
    workdir: Option<PathBuf>,
    prefix_dir: PathBuf,
    log_file: PathBuf,
    env: BTreeMap<String, String>,
    env_remove: Vec<String>,
    prefix_mode: PrefixMode,
    wait_mode: PrefixWaitMode,
    timeout: Option<Duration>,
    stream_stderr: bool,
}

impl LaunchPlan {
    fn render_dry_run(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("wine_bin:      {}\n", self.wine_bin.display()));
        out.push_str(&format!("wineserver:    {}\n", self.wineserver_bin.display()));
        out.push_str(&format!("prefix_dir:    {}\n", self.prefix_dir.display()));
        out.push_str(&format!("prefix_mode:   {}\n", self.prefix_mode.as_str()));
        if self.prefix_mode == PrefixMode::Shared {
            out.push_str(&format!("prefix_wait:   {}\n", self.wait_mode.as_str()));
        }
        out.push_str(&format!("log_file:      {}\n", self.log_file.display()));
        out.push_str(&format!("exe:           {}\n", self.exe));
        out.push_str(&format!("args:          {:?}\n", self.args));
        if let Some(wd) = &self.workdir {
            out.push_str(&format!("workdir:       {}\n", wd.display()));
        }
        if let Some(t) = self.timeout {
            out.push_str(&format!("timeout:       {}s\n", t.as_secs()));
        }
        let effective_remove: Vec<&str> = self
            .env_remove
            .iter()
            .filter(|k| !self.env.contains_key(*k))
            .map(String::as_str)
            .collect();
        if !effective_remove.is_empty() {
            out.push_str(&format!("env_remove:    {}\n", effective_remove.join(", ")));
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
pub(crate) struct RunResult {
    pub(crate) exit_code: i32,
    pub(crate) timed_out: bool,
    pub(crate) interrupted: bool,
    pub(crate) detached: bool,
    pub(crate) user_detached: bool,
    pub(crate) log_file: PathBuf,
    pub(crate) dry_run: bool,
}

pub(crate) fn install_signal_handler() -> Arc<AtomicBool> {
    static FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    FLAG.get_or_init(|| {
        let flag = Arc::new(AtomicBool::new(false));
        let handler_flag = Arc::clone(&flag);
        if let Err(err) = ctrlc::set_handler(move || {
            handler_flag.store(true, Ordering::SeqCst);
        }) {
            warn!(error = %err, "failed to install SIGINT/SIGTERM handler");
        }
        flag
    })
    .clone()
}

fn exe_basename(exe: &str) -> &str {
    exe.rsplit(['/', '\\']).next().unwrap_or(exe)
}

fn resolve_process_override_args(recipe: &Recipe, target_exe: &str) -> Vec<String> {
    let target = exe_basename(target_exe);
    for (exe, args) in &recipe.process_overrides.args {
        if exe.eq_ignore_ascii_case(target) {
            return args.clone();
        }
    }
    Vec::new()
}

fn resolve_winedebug(spec: &str) -> Result<String> {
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
        other => Err(PhotonError::InvalidInput(format!(
            "unknown --debug preset '{other}' (expected dll, err, audio, all, or raw WINEDEBUG spec)"
        ))),
    }
}

/// Translate a Windows or POSIX `workdir` path into a host path inside `prefix_dir`.
fn resolve_workdir(
    recipe: &Recipe,
    target_exe: &str,
    prefix_dir: &Path,
) -> Result<Option<PathBuf>> {
    let raw = match recipe.game.workdir.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => s,
        _ => {
            let exe_path = Path::new(target_exe);
            if exe_path.is_file()
                && let Some(parent) = exe_path.parent()
            {
                return Ok(Some(absolutize_if_relative(parent)?));
            }
            return Ok(None);
        }
    };

    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = raw[2..]
            .trim_start_matches(['\\', '/'])
            .replace('\\', "/");

        let translated = match drive {
            'c' => {
                if rest.is_empty() {
                    prefix_dir.join("drive_c")
                } else {
                    prefix_dir.join("drive_c").join(rest)
                }
            }
            'z' => {
                if rest.is_empty() {
                    PathBuf::from("/")
                } else {
                    PathBuf::from("/").join(rest)
                }
            }
            other => {
                let drive_root = prefix_dir.join("dosdevices").join(format!("{other}:"));
                if rest.is_empty() {
                    drive_root
                } else {
                    drive_root.join(rest)
                }
            }
        };
        return Ok(Some(translated));
    }

    Ok(Some(absolutize_if_relative(Path::new(raw))?))
}

fn merge_dyld_fallback_library_path(backend_val: &str, user_val: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut seen_norms: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut has_usr_lib = false;
    for raw in backend_val.split(':').chain(user_val.split(':')) {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        let norm = if entry == "/" {
            "/"
        } else {
            entry.trim_end_matches('/')
        };
        if norm == "/usr/lib" {
            has_usr_lib = true;
            continue;
        }
        if seen_norms.insert(norm.to_string()) {
            parts.push(norm.to_string());
        }
    }
    if has_usr_lib {
        parts.push("/usr/lib".to_string());
    }
    parts.join(":")
}

fn push_remove_unique(list: &mut Vec<String>, key: &str) {
    if !list.iter().any(|existing| existing == key) {
        list.push(key.to_string());
    }
}

fn unique_log_file(logs_dir: &Path, game_id: &str) -> PathBuf {
    static LOG_SEQ: AtomicU64 = AtomicU64::new(0);
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
    logs_dir.join(format!("{game_id}-{unix_ms}-{pid}-{seq}.log"))
}

fn resolve_wait_mode(recipe: &Recipe, detach: bool) -> Result<PrefixWaitMode> {
    if detach {
        if recipe.prefix.mode != PrefixMode::Shared {
            return Err(PhotonError::InvalidInput(
                "--detach is only supported for recipes with [prefix].mode = \"shared\""
                    .to_string(),
            ));
        }
        Ok(PrefixWaitMode::Process)
    } else {
        Ok(recipe.prefix.wait)
    }
}

fn build_launch_plan(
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

    let wait_mode = resolve_wait_mode(recipe, opts.detach)?;

    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut env_remove: Vec<String> = Vec::new();

    // Always strip inherited Wine loader/debug overrides before populating our own.
    for key in ["WINEDEBUG", "WINELOADER", "WINESERVER", "WINE"] {
        push_remove_unique(&mut env_remove, key);
    }

    // Apply user recipe env vars FIRST (defense-in-depth: Photon-managed keys override below).
    let mut user_winedlloverrides: Option<&str> = None;
    let mut user_winedebug: Option<&str> = None;
    for (k, v) in &recipe.env {
        if k.eq_ignore_ascii_case("WINEDLLOVERRIDES") {
            user_winedlloverrides = Some(v.as_str());
            continue;
        }
        if k.eq_ignore_ascii_case("WINEDEBUG") {
            user_winedebug = Some(v.as_str());
        }
        env.insert(k.clone(), v.clone());
    }

    // Isolation environment (Photon-managed, always authoritative).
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
        env.remove("WINEARCH");
        push_remove_unique(&mut env_remove, "WINEARCH");
    }

    // Sync primitive resolution based on probed Wine capabilities.
    match recipe.engine.sync {
        SyncMode::Auto => {
            if wine.supports_msync {
                env.insert("WINEMSYNC".to_string(), "1".to_string());
                env.remove("WINEESYNC");
                push_remove_unique(&mut env_remove, "WINEESYNC");
            } else if wine.supports_esync {
                env.insert("WINEESYNC".to_string(), "1".to_string());
                env.remove("WINEMSYNC");
                push_remove_unique(&mut env_remove, "WINEMSYNC");
            } else {
                env.remove("WINEMSYNC");
                env.remove("WINEESYNC");
                push_remove_unique(&mut env_remove, "WINEMSYNC");
                push_remove_unique(&mut env_remove, "WINEESYNC");
            }
        }
        SyncMode::Msync => {
            if wine.supports_msync {
                env.insert("WINEMSYNC".to_string(), "1".to_string());
                env.remove("WINEESYNC");
                push_remove_unique(&mut env_remove, "WINEESYNC");
            } else {
                warn!(
                    wine = %wine.id,
                    "recipe requested sync=msync but engine does not advertise msync support"
                );
                env.remove("WINEMSYNC");
                push_remove_unique(&mut env_remove, "WINEMSYNC");
            }
        }
        SyncMode::Esync => {
            if wine.supports_esync {
                env.insert("WINEESYNC".to_string(), "1".to_string());
                env.remove("WINEMSYNC");
                push_remove_unique(&mut env_remove, "WINEMSYNC");
            } else {
                warn!(
                    wine = %wine.id,
                    "recipe requested sync=esync but engine does not advertise esync support"
                );
                env.remove("WINEESYNC");
                push_remove_unique(&mut env_remove, "WINEESYNC");
            }
        }
        SyncMode::None => {
            env.remove("WINEMSYNC");
            env.remove("WINEESYNC");
            push_remove_unique(&mut env_remove, "WINEMSYNC");
            push_remove_unique(&mut env_remove, "WINEESYNC");
        }
    }

    // HUD & backend environment (CLI --hud/--no-hud always wins over recipe).
    let effective_hud = opts.hud.unwrap_or(recipe.graphics.hud);
    for (k, v) in backend.env_vars(paths, effective_hud) {
        if k == "DYLD_FALLBACK_LIBRARY_PATH" {
            let matching_keys: Vec<String> = env
                .keys()
                .filter(|ek| ek.eq_ignore_ascii_case("DYLD_FALLBACK_LIBRARY_PATH"))
                .cloned()
                .collect();
            let mut user_vals: Vec<String> = Vec::new();
            for ek in matching_keys {
                if let Some(val) = env.remove(&ek) {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        user_vals.push(trimmed.to_string());
                    }
                }
            }
            let combined_user = user_vals.join(":");
            let merged = merge_dyld_fallback_library_path(&v, &combined_user);
            env.insert(k, merged);
        } else {
            env.insert(k, v);
        }
    }
    if !effective_hud {
        env.remove("MTL_HUD_ENABLED");
        push_remove_unique(&mut env_remove, "MTL_HUD_ENABLED");
    }

    // WINEDLLOVERRIDES: base headless + backend overrides (OMITTING DLLs overridden in
    // process_overrides.dll_overrides so Wine consults AppDefaults\<exe>\DllOverrides
    // and HKCU\Software\Wine\DllOverrides rather than having the global env var win!).
    let app_default_dlls: std::collections::HashSet<String> =
        expand_app_defaults(&recipe.process_overrides.dll_overrides)?
            .into_iter()
            .map(|e| e.dll)
            .collect();

    let mut base_overrides: Vec<(&str, &str)> = vec![("winemenubuilder.exe", "d")];
    if recipe.prefix.headless_safe {
        base_overrides.push(("mscoree", "d"));
        base_overrides.push(("mshtml", "d"));
    }
    for (dll, mode) in backend.dll_overrides() {
        if !app_default_dlls.contains(&normalize_dll_name(dll)) {
            base_overrides.push((dll, mode));
        }
    }
    // Warn if user [env].WINEDLLOVERRIDES sets a DLL that is also configured in AppDefaults.
    if let Some(user_ov) = user_winedlloverrides
        && let Ok(user_pairs) = crate::recipe::parse_dll_override_pairs(user_ov)
    {
        for (dll, _) in user_pairs {
            let norm = normalize_dll_name(&dll);
            if app_default_dlls.contains(&norm) {
                warn!(
                    dll = %norm,
                    "env.WINEDLLOVERRIDES overrides process_overrides.dll_overrides (AppDefaults) because Wine gives WINEDLLOVERRIDES higher precedence"
                );
            }
        }
    }

    let merged_overrides = merge_dll_overrides(&base_overrides, user_winedlloverrides);
    if !merged_overrides.is_empty() {
        env.insert("WINEDLLOVERRIDES".to_string(), merged_overrides);
    }

    // WINEDEBUG resolution.
    let winedebug = if let Some(spec) = opts.debug.as_deref() {
        resolve_winedebug(spec)?
    } else if let Some(existing) = user_winedebug {
        existing.to_string()
    } else {
        "err+all".to_string()
    };
    env.insert("WINEDEBUG".to_string(), winedebug);

    // Ensure keys explicitly set in `env` are not also listed in `env_remove`
    // (we apply env_remove first, then env, so keeping both is harmless to Command,
    // and stripping duplicates keeps dry-run output unambiguous).
    env_remove.retain(|k| !env.contains_key(k));

    let trimmed_override = opts
        .override_exe
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let target_exe = trimmed_override.unwrap_or(&recipe.game.exe);
    let workdir = resolve_workdir(recipe, target_exe, &prefix_dir)?;

    let mut args = if trimmed_override.is_some() {
        Vec::new()
    } else {
        recipe.game.args.clone()
    };

    let override_args = resolve_process_override_args(recipe, target_exe);
    for arg in override_args {
        let is_flag = arg.starts_with('-');
        if is_flag && (args.contains(&arg) || opts.extra_args.contains(&arg)) {
            continue;
        }
        args.push(arg);
    }
    args.extend(opts.extra_args.iter().cloned());

    let log_file = unique_log_file(&paths.logs_dir(), &recipe.game.id);

    Ok(LaunchPlan {
        wine_bin,
        wineserver_bin,
        exe: target_exe.to_string(),
        args,
        workdir,
        prefix_dir,
        log_file,
        env,
        env_remove,
        prefix_mode: recipe.prefix.mode,
        wait_mode,
        timeout: opts.timeout_secs.map(Duration::from_secs),
        stream_stderr: opts.debug.is_some(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SharedWaitOutcome {
    wineserver_exited: bool,
    detached: bool,
    intentional_detach: bool,
    user_detached: bool,
}

fn handle_shared_wait_error(err: &PhotonError) -> SharedWaitOutcome {
    warn!(
        error = %err,
        "wineserver -w failed in shared mode (server left running)"
    );
    SharedWaitOutcome {
        wineserver_exited: false,
        detached: false,
        intentional_detach: false,
        user_detached: false,
    }
}

fn spawn_byte_tee<R: Read + Send + 'static, W: Write + Send + 'static>(
    mut reader: R,
    log: Arc<Mutex<File>>,
    mut mirror: Option<W>,
    mirror_enabled: Arc<AtomicBool>,
    stream_name: &'static str,
    done_tx: mpsc::Sender<()>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    match log.lock() {
                        Ok(mut file) => {
                            if let Err(err) = file.write_all(chunk) {
                                warn!(stream = stream_name, error = %err, "failed writing to log file");
                            }
                        }
                        Err(err) => {
                            warn!(stream = stream_name, error = %err, "log file mutex poisoned");
                        }
                    }
                    if mirror_enabled.load(Ordering::Relaxed)
                        && let Some(out) = mirror.as_mut()
                    {
                        if let Err(err) = out.write_all(chunk)
                            && err.kind() != io::ErrorKind::BrokenPipe
                        {
                            warn!(stream = stream_name, error = %err, "failed mirroring stream output");
                        }
                        let _ = out.flush();
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    warn!(stream = stream_name, error = %err, "stream reader error");
                    break;
                }
            }
        }
        let _ = done_tx.send(());
    })
}

fn execute_launch_plan(plan: &LaunchPlan, signal_flag: Arc<AtomicBool>) -> Result<RunResult> {
    execute_launch_plan_with_hooks(plan, signal_flag, None, None)
}

fn execute_launch_plan_with_hooks(
    plan: &LaunchPlan,
    signal_flag: Arc<AtomicBool>,
    shared_wait_override: Option<Duration>,
    notice_override: Option<(Duration, &dyn Fn())>,
) -> Result<RunResult> {
    if signal_flag.load(Ordering::SeqCst) {
        return Ok(RunResult {
            exit_code: 130,
            timed_out: false,
            interrupted: true,
            detached: false,
            user_detached: false,
            log_file: plan.log_file.clone(),
            dry_run: false,
        });
    }

    if let Some(parent) = plan.log_file.parent() {
        fs::create_dir_all(parent).map_err(|source| PhotonError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let direct_append_log = plan.prefix_mode == PrefixMode::Shared
        && plan.wait_mode == PrefixWaitMode::Process
        && !plan.stream_stderr;

    let mut cmd = Command::new(&plan.wine_bin);
    cmd.arg(&plan.exe)
        .args(&plan.args)
        .stdin(Stdio::null());

    let shared_log = if direct_append_log {
        // Single open with O_CREAT | O_APPEND (plus ftruncate on the open fd) avoids
        // truncate-then-reopen TOCTOU and lets surviving background processes keep writing
        // without SIGPIPE or lost logs after Photon exits.
        let stdout_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&plan.log_file)
            .map_err(|source| PhotonError::Io {
                path: plan.log_file.clone(),
                source,
            })?;
        stdout_file.set_len(0).map_err(|source| PhotonError::Io {
            path: plan.log_file.clone(),
            source,
        })?;
        let stderr_file = stdout_file.try_clone().map_err(|source| PhotonError::Io {
            path: plan.log_file.clone(),
            source,
        })?;
        cmd.stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        None
    } else {
        let log_handle = File::create(&plan.log_file).map_err(|source| PhotonError::Io {
            path: plan.log_file.clone(),
            source,
        })?;
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        Some(Arc::new(Mutex::new(log_handle)))
    };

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

    let mirror_enabled = Arc::new(AtomicBool::new(true));
    let (stdout_tee, stderr_tee) = if let Some(shared_log) = shared_log {
        let stdout_tee = child.stdout.take().map(|s| {
            let (tx, rx) = mpsc::channel();
            (
                spawn_byte_tee(
                    s,
                    Arc::clone(&shared_log),
                    Some(io::stdout()),
                    Arc::clone(&mirror_enabled),
                    "stdout",
                    tx,
                ),
                rx,
            )
        });
        let stderr_mirror = if plan.stream_stderr {
            Some(io::stderr())
        } else {
            None
        };
        let stderr_tee = child.stderr.take().map(|s| {
            let (tx, rx) = mpsc::channel();
            (
                spawn_byte_tee(
                    s,
                    Arc::clone(&shared_log),
                    stderr_mirror,
                    Arc::clone(&mirror_enabled),
                    "stderr",
                    tx,
                ),
                rx,
            )
        });
        (stdout_tee, stderr_tee)
    } else {
        (None, None)
    };

    let mut timed_out = false;
    let mut interrupted = false;
    let start = Instant::now();
    let mut wait_result: Result<i32> = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status.code().unwrap_or(1)),
            Ok(None) => {
                if signal_flag.load(Ordering::SeqCst) {
                    interrupted = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break Ok(130);
                }
                if let Some(limit) = plan.timeout
                    && start.elapsed() >= limit
                {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break Ok(124);
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(PhotonError::Io {
                    path: plan.wine_bin.clone(),
                    source,
                });
            }
        }
    };

    // Always tear down wineserver BEFORE joining stdout/stderr reader threads
    // in exclusive mode (or on error) to avoid pipe-inheritance deadlocks!
    let envs = plan.env_vec();
    let wait_outcome = match plan.prefix_mode {
        PrefixMode::Exclusive => {
            kill_wineserver(&plan.wineserver_bin, &envs, &plan.env_remove);
            SharedWaitOutcome {
                wineserver_exited: true,
                detached: false,
                intentional_detach: false,
                user_detached: false,
            }
        }
        PrefixMode::Shared => {
            if !interrupted
                && !timed_out
                && let Ok(primary_exit) = wait_result.as_ref().copied()
            {
                const PROCESS_MODE_PROBE: Duration = Duration::from_millis(200);
                let default_notice_cb = move || {
                    let _ = writeln!(
                        io::stderr(),
                        "primary process exited (code={primary_exit}); waiting for shared prefix session to finish (press Ctrl+C to detach without killing Wine)..."
                    );
                };
                let (effective_override, notice, probe_timeout_is_intentional) =
                    match plan.wait_mode {
                        PrefixWaitMode::Process => {
                            (shared_wait_override.or(Some(PROCESS_MODE_PROBE)), None, true)
                        }
                        PrefixWaitMode::Session => (
                            shared_wait_override,
                            Some(
                                notice_override
                                    .unwrap_or((Duration::from_millis(500), &default_notice_cb)),
                            ),
                            false,
                        ),
                    };

                let (wait_timeout, timeout_from_plan) =
                    match (effective_override, plan.timeout) {
                        (Some(ovr), Some(limit)) => {
                            let rem = limit.saturating_sub(start.elapsed());
                            if rem <= ovr {
                                (Some(rem), true)
                            } else {
                                (Some(ovr), false)
                            }
                        }
                        (Some(ovr), None) => (Some(ovr), false),
                        (None, Some(limit)) => (Some(limit.saturating_sub(start.elapsed())), true),
                        (None, None) => (None, false),
                    };

                match wait_wineserver(
                    &plan.wineserver_bin,
                    &envs,
                    &plan.env_remove,
                    wait_timeout,
                    Some(signal_flag.as_ref()),
                    notice,
                ) {
                    Ok(WineserverWaitOutcome::Exited) => SharedWaitOutcome {
                        wineserver_exited: true,
                        detached: false,
                        intentional_detach: false,
                        user_detached: false,
                    },
                    Ok(WineserverWaitOutcome::Interrupted) => SharedWaitOutcome {
                        wineserver_exited: false,
                        detached: true,
                        intentional_detach: true,
                        user_detached: true,
                    },
                    Ok(WineserverWaitOutcome::TimedOut) => {
                        if timeout_from_plan {
                            timed_out = true;
                            wait_result = Ok(124);
                            SharedWaitOutcome {
                                wineserver_exited: false,
                                detached: true,
                                intentional_detach: false,
                                user_detached: false,
                            }
                        } else {
                            SharedWaitOutcome {
                                wineserver_exited: false,
                                detached: true,
                                intentional_detach: probe_timeout_is_intentional,
                                user_detached: false,
                            }
                        }
                    }
                    Err(ref err) => handle_shared_wait_error(err),
                }
            } else {
                let grace_timeout = shared_wait_override.or(Some(Duration::from_secs(5)));
                match wait_wineserver(
                    &plan.wineserver_bin,
                    &envs,
                    &plan.env_remove,
                    grace_timeout,
                    None,
                    None,
                ) {
                    Ok(WineserverWaitOutcome::Exited) => SharedWaitOutcome {
                        wineserver_exited: true,
                        detached: false,
                        intentional_detach: false,
                        user_detached: false,
                    },
                    Ok(WineserverWaitOutcome::TimedOut | WineserverWaitOutcome::Interrupted) => {
                        SharedWaitOutcome {
                            wineserver_exited: false,
                            detached: true,
                            intentional_detach: false,
                            user_detached: false,
                        }
                    }
                    Err(ref err) => handle_shared_wait_error(err),
                }
            }
        }
    };

    if !wait_outcome.wineserver_exited {
        mirror_enabled.store(false, Ordering::SeqCst);
    }

    let detach_deadline = Instant::now() + Duration::from_millis(250);
    for (stream_name, tee) in [("stdout", stdout_tee), ("stderr", stderr_tee)] {
        if let Some((handle, done_rx)) = tee {
            if wait_outcome.wineserver_exited {
                let _ = handle.join();
            } else {
                let remaining = detach_deadline.saturating_duration_since(Instant::now());
                match done_rx.recv_timeout(remaining) {
                    Ok(()) => {
                        let _ = handle.join();
                    }
                    Err(_) => {
                        if wait_outcome.intentional_detach {
                            debug!(
                                stream = stream_name,
                                "detaching pipe reader thread after intentional shared-prefix detach"
                            );
                        } else {
                            warn!(
                                stream = stream_name,
                                "detaching pipe reader thread because surviving shared-prefix process still holds descriptor open"
                            );
                        }
                    }
                }
            }
        }
    }

    let exit_code = wait_result?;
    Ok(RunResult {
        exit_code,
        timed_out,
        interrupted,
        detached: wait_outcome.detached,
        user_detached: wait_outcome.user_detached,
        log_file: plan.log_file.clone(),
        dry_run: false,
    })
}

pub(crate) fn run_recipe(paths: &PhotonPaths, recipe: &Recipe, opts: RunOptions) -> Result<RunResult> {
    recipe.validate()?;
    resolve_wait_mode(recipe, opts.detach)?;

    let wine = load_wine_engine(paths, &recipe.engine.wine)?;
    let backend = resolve_backend(paths, recipe)?;
    backend.check_wine_compatibility(&wine)?;

    if opts.dry_run {
        // Validate external backend availability (e.g., unmounted D3DMetal) even in --dry-run.
        let _ = backend.stamp()?;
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
            interrupted: false,
            detached: false,
            user_detached: false,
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

    let signal_flag = install_signal_handler();
    signal_flag.store(false, Ordering::SeqCst);

    execute_launch_plan(&plan, signal_flag)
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
            sha256: None,
        }
    }

    fn base_recipe(sync: SyncMode, hud: bool) -> Recipe {
        let mut env = BTreeMap::new();
        env.insert(
            "WINEDLLOVERRIDES".to_string(),
            "d3dcompiler_47=n,b;dxgi=b".to_string(),
        );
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
                wait: PrefixWaitMode::Session,
                headless_safe: true,
                deps: Vec::new(),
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

        let p_forced_msync = build_launch_plan(
            &paths,
            &base_recipe(SyncMode::Msync, false),
            &mock_wine(false, false),
            &backend,
            mock_targets(),
            &opts,
        )
        .unwrap();
        assert!(!p_forced_msync.env.contains_key("WINEMSYNC"));
        assert!(p_forced_msync.env_remove.contains(&"WINEMSYNC".to_string()));

        let p_forced_esync = build_launch_plan(
            &paths,
            &base_recipe(SyncMode::Esync, false),
            &mock_wine(false, false),
            &backend,
            mock_targets(),
            &opts,
        )
        .unwrap();
        assert!(!p_forced_esync.env.contains_key("WINEESYNC"));
        assert!(p_forced_esync.env_remove.contains(&"WINEESYNC".to_string()));
    }

    #[test]
    fn hud_debug_protected_env_defense_and_dry_run() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let backend = DxmtBackend::new("v0.81".to_string(), tmp.path().to_path_buf());
        let mut recipe = base_recipe(SyncMode::None, true);
        recipe
            .env
            .insert("WINEDEBUG".to_string(), "fixme+all".to_string());
        // Defense-in-depth even if a caller constructs Recipe bypassing parse_toml
        recipe
            .env
            .insert("WINEPREFIX".to_string(), "/evil".to_string());

        let from_recipe_debug = build_launch_plan(
            &paths,
            &recipe,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions::default(),
        )
        .unwrap();
        assert_eq!(
            from_recipe_debug.env.get("WINEDEBUG").map(String::as_str),
            Some("fixme+all")
        );
        assert_eq!(
            from_recipe_debug.env.get("WINEPREFIX").map(String::as_str),
            Some("pfx")
        );
        assert_eq!(
            from_recipe_debug
                .env
                .get("MTL_HUD_ENABLED")
                .map(String::as_str),
            Some("1")
        );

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
        assert!(
            no_hud_plan
                .env_remove
                .contains(&"MTL_HUD_ENABLED".to_string())
        );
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
            Some(
                "d3d10core=n,b;d3d11=n,b;d3dcompiler_47=n,b;dxgi=b;mscoree=d;mshtml=d;winemenubuilder.exe=d;winemetal=n,b"
            )
        );
        assert_eq!(no_hud_plan.args, vec!["-fullscreen", "--bench"]);

        let rendered = no_hud_plan.render_dry_run();
        assert!(rendered.contains("WINEDLLOVERRIDES="));
        assert!(rendered.contains("DXMT_METAL_SHADER_CACHE_PATH="));
        assert!(rendered.contains("TMPDIR="));
        // WINEDEBUG must not appear in env_remove since it is explicitly set in env
        assert!(!rendered.contains("env_remove:    WINEDEBUG"));
    }

    #[test]
    fn windows_and_posix_workdir_translation() {
        let tmp = TempDir::new().unwrap();
        let pfx = tmp.path().join("pfx");

        let mut recipe = base_recipe(SyncMode::Auto, false);
        recipe.game.workdir = Some(r"C:\Program Files\Game\bin".to_string());
        assert_eq!(
            resolve_workdir(&recipe, &recipe.game.exe, &pfx).unwrap(),
            Some(pfx.join("drive_c/Program Files/Game/bin"))
        );

        recipe.game.workdir = Some(r"Z:\Users\demo\app".to_string());
        assert_eq!(
            resolve_workdir(&recipe, &recipe.game.exe, &pfx).unwrap(),
            Some(PathBuf::from("/Users/demo/app"))
        );

        recipe.game.workdir = Some(r"D:\Games\Cool".to_string());
        assert_eq!(
            resolve_workdir(&recipe, &recipe.game.exe, &pfx).unwrap(),
            Some(pfx.join("dosdevices/d:/Games/Cool"))
        );

        // Auto-derive from host .exe when workdir is empty
        let exe_dir = tmp.path().join("game/bin");
        fs::create_dir_all(&exe_dir).unwrap();
        let exe_file = exe_dir.join("app.exe");
        fs::write(&exe_file, b"mz").unwrap();
        recipe.game.workdir = None;
        recipe.game.exe = exe_file.display().to_string();
        assert_eq!(
            resolve_workdir(&recipe, &recipe.game.exe, &pfx).unwrap(),
            Some(exe_dir)
        );
    }

    #[test]
    fn exe_basename_and_process_override_args_and_override_exe() {
        assert_eq!(exe_basename(r"C:\Program Files\Steam\steamwebhelper.exe"), "steamwebhelper.exe");
        assert_eq!(exe_basename("/tmp/foo/Launcher.exe"), "Launcher.exe");
        assert_eq!(exe_basename("cmd"), "cmd");

        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let backend = DxmtBackend::new("v0.81".to_string(), tmp.path().to_path_buf());
        let mut recipe = base_recipe(SyncMode::Auto, false);
        recipe.process_overrides.args.insert(
            "steamwebhelper.exe".to_string(),
            vec!["-no-cef-sandbox".to_string(), "-cef-disable-gpu".to_string()],
        );

        let plan = build_launch_plan(
            &paths,
            &recipe,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions {
                override_exe: Some(r"C:\Steam\SteamWebHelper.exe".to_string()),
                extra_args: vec!["-cef-disable-gpu".to_string(), "--extra".to_string()],
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(plan.exe, r"C:\Steam\SteamWebHelper.exe");
        // Base recipe.game.args ("-fullscreen") suppressed; duplicate "-cef-disable-gpu" deduped.
        assert_eq!(
            plan.args,
            vec!["-no-cef-sandbox", "-cef-disable-gpu", "--extra"]
        );

        // Whitespace-only override_exe must NOT suppress recipe.game.args or change exe
        let ws_plan = build_launch_plan(
            &paths,
            &recipe,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions {
                override_exe: Some("   ".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ws_plan.exe, "demo.exe");
        assert_eq!(ws_plan.args, vec!["-fullscreen"]);

        // DLLs listed in process_overrides.dll_overrides must be omitted from WINEDLLOVERRIDES
        // so Wine consults AppDefaults\<exe>\DllOverrides and HKCU\Software\Wine\DllOverrides.
        let mut recipe_appdef = base_recipe(SyncMode::Auto, false);
        recipe_appdef.env.remove("WINEDLLOVERRIDES");
        recipe_appdef
            .process_overrides
            .dll_overrides
            .insert("Launcher.exe".to_string(), "d3d11=b".to_string());
        let appdef_plan = build_launch_plan(
            &paths,
            &recipe_appdef,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions::default(),
        )
        .unwrap();
        let overrides = appdef_plan.env.get("WINEDLLOVERRIDES").unwrap();
        assert!(!overrides.contains("d3d11="), "overrides: {overrides}");
        assert!(overrides.contains("dxgi=n,b"), "overrides: {overrides}");
        assert!(overrides.contains("winemetal=n,b"), "overrides: {overrides}");
    }

    #[cfg(unix)]
    struct PidCleanupGuard(PathBuf);

    #[cfg(unix)]
    impl Drop for PidCleanupGuard {
        fn drop(&mut self) {
            if let Ok(raw) = fs::read_to_string(&self.0) {
                let pid = raw.trim();
                if !pid.is_empty() {
                    let _ = Command::new("/bin/kill")
                        .args(["-9", pid])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }

    #[cfg(unix)]
    fn wait_for_pid_file(pid_file: &Path, limit: Duration) -> String {
        let start = Instant::now();
        while start.elapsed() < limit {
            if let Ok(raw) = fs::read_to_string(pid_file) {
                let pid = raw.trim();
                if !pid.is_empty() {
                    return pid.to_string();
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for non-empty pid file {}", pid_file.display());
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_child_and_does_not_hang_on_inherited_pipes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("fake_wine.sh");
        let fake_srv = tmp.path().join("fake_wineserver.sh");
        let pid_file = tmp.path().join("bg.pid");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\n(sleep 30 & echo $! > '{}')\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"-k\" ] && [ -f '{}' ]; then kill $(cat '{}') 2>/dev/null || true; fi\n",
                pid_file.display(),
                pid_file.display()
            ),
        )
        .unwrap();

        for script in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(script, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("timeout.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Exclusive,
            wait_mode: PrefixWaitMode::Session,
            timeout: Some(Duration::from_secs(6)),
            stream_stderr: false,
        };

        let start = Instant::now();
        let res = execute_launch_plan(&plan, Arc::new(AtomicBool::new(false)))
            .expect("execute should return timed_out result");
        let elapsed = start.elapsed();

        assert!(res.timed_out);
        assert!(!res.interrupted);
        assert!(!res.detached);
        assert_eq!(res.exit_code, 124);
        assert!(
            elapsed < Duration::from_secs(12),
            "expected prompt timeout teardown, took {elapsed:?}"
        );

        let pid = wait_for_pid_file(&pid_file, Duration::from_secs(1));
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "background child pid {pid} should have been killed");
    }

    #[cfg(unix)]
    #[test]
    fn signal_flag_interrupts_child_without_hanging_on_inherited_pipes() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("fake_wine_sig.sh");
        let fake_srv = tmp.path().join("fake_wineserver_sig.sh");
        let pid_file = tmp.path().join("bg.pid");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\n(sleep 30 & echo $! > '{}')\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"-k\" ] && [ -f '{}' ]; then kill $(cat '{}') 2>/dev/null || true; fi\n",
                pid_file.display(),
                pid_file.display()
            ),
        )
        .unwrap();
        for script in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(script, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("signal.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Exclusive,
            wait_mode: PrefixWaitMode::Session,
            timeout: Some(Duration::from_secs(30)),
            stream_stderr: false,
        };

        let flag = Arc::new(AtomicBool::new(false));
        let trigger_flag = Arc::clone(&flag);
        let trigger_pid_file = pid_file.clone();
        let trigger = thread::spawn(move || {
            let _ = wait_for_pid_file(&trigger_pid_file, Duration::from_secs(5));
            trigger_flag.store(true, Ordering::SeqCst);
        });

        let start = Instant::now();
        let res = execute_launch_plan(&plan, flag).expect("signal teardown");
        let elapsed = start.elapsed();
        trigger.join().unwrap();

        assert!(res.interrupted);
        assert!(!res.timed_out);
        assert!(!res.detached);
        assert_eq!(res.exit_code, 130);
        assert!(
            elapsed < Duration::from_secs(10),
            "expected prompt signal teardown, took {elapsed:?}"
        );

        let pid = wait_for_pid_file(&pid_file, Duration::from_secs(1));
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "background child pid {pid} should have been killed");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_wait_timeout_returns_promptly_without_pipe_deadlock() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_shared_bg.sh");
        let fake_srv = tmp.path().join("srv_shared_slow.sh");
        let pid_file = tmp.path().join("shared_bg.pid");
        let calls_log = tmp.path().join("shared_srv_calls.log");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\necho launched\nexit 0\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then exec sleep 30; fi\nexit 0\n",
                calls_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("shared_deadlock.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: Some(Duration::from_secs(10)),
            stream_stderr: false,
        };

        let start = Instant::now();
        let res = execute_launch_plan_with_hooks(
            &plan,
            Arc::new(AtomicBool::new(false)),
            Some(Duration::from_millis(3500)),
            None,
        )
        .expect("shared mode must return without deadlocking on open child pipes");
        let elapsed = start.elapsed();

        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out);
        assert!(!res.interrupted);
        assert!(res.detached);
        assert!(
            elapsed < Duration::from_secs(12),
            "shared mode tee thread deadlocked: took {elapsed:?}"
        );
        let calls = fs::read_to_string(&calls_log).unwrap_or_else(|e| {
            panic!(
                "missing {}: {e} (elapsed={elapsed:?}, srv_exists={}, pid_exists={})",
                calls_log.display(),
                plan.wineserver_bin.exists(),
                pid_file.exists()
            )
        });
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");
        let _ = wait_for_pid_file(&pid_file, Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_on_interrupt_runs_wineserver_wait_not_kill() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_wait.sh");
        let fake_srv = tmp.path().join("srv_wait.sh");
        let srv_flag = tmp.path().join("srv_flag.txt");
        let ready_file = tmp.path().join("wine_ready.txt");

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\necho ready > '{}'\nexec sleep 30\n",
                ready_file.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!("#!/bin/sh\necho \"$1\" > '{}'\nexit 0\n", srv_flag.display()),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("shared_sig.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: Some(Duration::from_secs(30)),
            stream_stderr: false,
        };

        let flag = Arc::new(AtomicBool::new(false));
        let tf = Arc::clone(&flag);
        let ready_clone = ready_file.clone();
        let t = thread::spawn(move || {
            let _ = wait_for_pid_file(&ready_clone, Duration::from_secs(5));
            tf.store(true, Ordering::SeqCst);
        });

        let res = execute_launch_plan(&plan, flag).unwrap();
        t.join().unwrap();
        assert!(res.interrupted);
        assert!(!res.timed_out);
        assert!(!res.detached);
        assert_eq!(res.exit_code, 130);
        assert_eq!(fs::read_to_string(&srv_flag).unwrap().trim(), "-w");

        // Pre-set signal flag returns interrupted immediately without spawning child
        let pre = Arc::new(AtomicBool::new(true));
        let pre_res = execute_launch_plan(&plan, pre).unwrap();
        assert!(pre_res.interrupted);
        assert!(!pre_res.detached);
        assert_eq!(pre_res.exit_code, 130);
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_waits_for_full_session_and_captures_post_launcher_output() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_launcher.sh");
        let fake_srv = tmp.path().join("srv_session.sh");
        let calls_log = tmp.path().join("calls.log");
        let notice_marker = tmp.path().join("notice_seen.marker");
        let done_marker = tmp.path().join("child_done.marker");
        let pid_file = tmp.path().join("bg.pid");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\n\
                 (\n\
                   i=0\n\
                   while [ ! -f '{notice}' ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done\n\
                   echo post-launcher-stdout\n\
                   echo post-launcher-stderr >&2\n\
                   echo done > '{done}'\n\
                 ) &\n\
                 echo $! > '{pid}'\n\
                 echo primary-stdout\n\
                 exit 0\n",
                notice = notice_marker.display(),
                done = done_marker.display(),
                pid = pid_file.display(),
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$1\" >> '{calls}'\n\
                 if [ \"$1\" = \"-w\" ]; then\n\
                   i=0\n\
                   while [ ! -f '{done}' ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done\n\
                 fi\n\
                 exit 0\n",
                calls = calls_log.display(),
                done = done_marker.display(),
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("shared_session.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: None,
            stream_stderr: false,
        };

        let notices = AtomicUsize::new(0);
        let notice_path = notice_marker.clone();
        let cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
            let _ = fs::write(&notice_path, b"seen\n");
        };
        let res = execute_launch_plan_with_hooks(
            &plan,
            Arc::new(AtomicBool::new(false)),
            None,
            Some((Duration::from_millis(50), &cb)),
        )
        .expect("full shared session wait");

        assert!(!res.detached);
        assert!(!res.timed_out);
        assert!(!res.interrupted);
        assert_eq!(res.exit_code, 0);
        assert_eq!(notices.load(Ordering::SeqCst), 1);

        let log = fs::read_to_string(&res.log_file).unwrap();
        assert!(log.contains("primary-stdout"), "log: {log}");
        assert!(log.contains("post-launcher-stdout"), "log: {log}");
        assert!(log.contains("post-launcher-stderr"), "log: {log}");

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_fast_exit_does_not_emit_notice() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_fast.sh");
        let fake_srv = tmp.path().join("srv_fast.sh");
        fs::write(&fake_wine, "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(&fake_srv, "#!/bin/sh\nexit 0\n").unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("shared_fast.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: None,
            stream_stderr: false,
        };

        let notices = AtomicUsize::new(0);
        let cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
        };
        let res = execute_launch_plan_with_hooks(
            &plan,
            Arc::new(AtomicBool::new(false)),
            None,
            Some((Duration::from_secs(5), &cb)),
        )
        .expect("fast shared exit");

        assert!(!res.detached);
        assert!(!res.timed_out);
        assert!(!res.interrupted);
        assert_eq!(res.exit_code, 0);
        assert_eq!(notices.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_phase2_ctrl_c_detaches_without_killing_survivor_or_losing_exit_code() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_restart.sh");
        let fake_srv = tmp.path().join("srv_wait_block.sh");
        let pid_file = tmp.path().join("survivor.pid");
        let ready_marker = tmp.path().join("srv_wait_ready.marker");
        let calls_log = tmp.path().join("calls.log");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nexit 42\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then\n  echo ready > '{}'\n  exec sleep 30\nfi\nexit 0\n",
                calls_log.display(),
                ready_marker.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("shared_detach.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: None,
            stream_stderr: false,
        };

        let flag = Arc::new(AtomicBool::new(false));
        let trigger_flag = Arc::clone(&flag);
        let ready_clone = ready_marker.clone();
        let trigger = thread::spawn(move || {
            let _ = wait_for_pid_file(&ready_clone, Duration::from_secs(10));
            trigger_flag.store(true, Ordering::SeqCst);
        });

        let notices = AtomicUsize::new(0);
        let cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
        };
        let start = Instant::now();
        let res = execute_launch_plan_with_hooks(
            &plan,
            flag,
            None,
            Some((Duration::from_secs(20), &cb)),
        )
        .expect("phase 2 detach");
        let elapsed = start.elapsed();
        trigger.join().unwrap();

        assert!(res.detached);
        assert!(res.user_detached);
        assert!(!res.interrupted);
        assert!(!res.timed_out);
        assert_eq!(res.exit_code, 42);
        assert_eq!(notices.load(Ordering::SeqCst), 0);
        assert!(elapsed < Duration::from_secs(15), "detach took too long: {elapsed:?}");

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");

        let survivor_pid = wait_for_pid_file(&pid_file, Duration::from_secs(1));
        let alive = Command::new("/bin/kill")
            .args(["-0", &survivor_pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(alive, "surviving child pid {survivor_pid} must stay alive on detach");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_phase2_plan_timeout_sets_124_and_leaves_survivor_alive() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_fast_bg.sh");
        let fake_srv = tmp.path().join("srv_slow_timeout.sh");
        let pid_file = tmp.path().join("survivor_timeout.pid");
        let calls_log = tmp.path().join("calls.log");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nexit 0\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then exec sleep 30; fi\nexit 0\n",
                calls_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("shared_p2_timeout.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: Some(Duration::from_secs(2)),
            stream_stderr: false,
        };

        let start = Instant::now();
        let res = execute_launch_plan(&plan, Arc::new(AtomicBool::new(false)))
            .expect("phase 2 timeout");
        let elapsed = start.elapsed();

        assert!(res.timed_out);
        assert!(res.detached);
        assert!(!res.interrupted);
        assert_eq!(res.exit_code, 124);
        assert!(elapsed < Duration::from_secs(10), "timeout took too long: {elapsed:?}");

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");

        let survivor_pid = wait_for_pid_file(&pid_file, Duration::from_secs(1));
        let alive = Command::new("/bin/kill")
            .args(["-0", &survivor_pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(alive, "surviving child pid {survivor_pid} must stay alive on timeout");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_wineserver_wait_error_preserves_exit_code_and_detached_false() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_exit7_bg.sh");
        let fake_srv = tmp.path().join("srv_err2.sh");
        let pid_file = tmp.path().join("survivor_err.pid");
        let calls_log = tmp.path().join("calls.log");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nexit 7\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nexit 2\n",
                calls_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("shared_err.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: None,
            stream_stderr: false,
        };

        let start = Instant::now();
        let res = execute_launch_plan(&plan, Arc::new(AtomicBool::new(false)))
            .expect("wineserver -w error must not mask primary exit");
        let elapsed = start.elapsed();

        assert!(!res.detached);
        assert!(!res.timed_out);
        assert!(!res.interrupted);
        assert_eq!(res.exit_code, 7);
        assert!(elapsed < Duration::from_secs(15), "pipe cleanup took too long: {elapsed:?}");
        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");
        let _ = wait_for_pid_file(&pid_file, Duration::from_secs(1));
    }

    #[test]
    fn spawn_byte_tee_stops_mirroring_when_disabled_but_keeps_logging() {
        struct ChannelReader(mpsc::Receiver<Vec<u8>>);
        impl Read for ChannelReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.recv() {
                    Ok(chunk) => {
                        let n = chunk.len().min(buf.len());
                        buf[..n].copy_from_slice(&chunk[..n]);
                        Ok(n)
                    }
                    Err(_) => Ok(0),
                }
            }
        }

        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if let Ok(mut guard) = self.0.lock() {
                    guard.extend_from_slice(buf);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("tee.log");
        let log_file = Arc::new(Mutex::new(File::create(&log_path).unwrap()));
        let mirror_buf = Arc::new(Mutex::new(Vec::new()));
        let mirror_enabled = Arc::new(AtomicBool::new(true));
        let (chunk_tx, chunk_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let handle = spawn_byte_tee(
            ChannelReader(chunk_rx),
            Arc::clone(&log_file),
            Some(SharedWriter(Arc::clone(&mirror_buf))),
            Arc::clone(&mirror_enabled),
            "stdout",
            done_tx,
        );

        chunk_tx.send(b"before\n".to_vec()).unwrap();
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_secs(5) {
            if mirror_buf
                .lock()
                .map(|b| b.as_slice() == b"before\n")
                .unwrap_or(false)
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            String::from_utf8_lossy(&mirror_buf.lock().unwrap()),
            "before\n"
        );

        mirror_enabled.store(false, Ordering::SeqCst);
        chunk_tx.send(b"after\n".to_vec()).unwrap();
        drop(chunk_tx);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();

        let mirrored = String::from_utf8_lossy(&mirror_buf.lock().unwrap()).to_string();
        assert!(mirrored.contains("before\n"), "mirrored: {mirrored:?}");
        assert!(!mirrored.contains("after\n"), "mirrored: {mirrored:?}");

        let logged = fs::read_to_string(&log_path).unwrap();
        assert_eq!(logged, "before\nafter\n");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_phase1_interrupt_grace_timeout_sets_detached_and_keeps_130() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_p1_int.sh");
        let fake_srv = tmp.path().join("srv_p1_int_hang.sh");
        let ready_marker = tmp.path().join("wine_ready.marker");
        let calls_log = tmp.path().join("calls.log");

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\necho ready > '{}'\nexec sleep 30\n",
                ready_marker.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then exec sleep 30; fi\nexit 0\n",
                calls_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("p1_int_grace.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: None,
            stream_stderr: false,
        };

        let flag = Arc::new(AtomicBool::new(false));
        let trigger_flag = Arc::clone(&flag);
        let ready_clone = ready_marker.clone();
        let trigger = thread::spawn(move || {
            let _ = wait_for_pid_file(&ready_clone, Duration::from_secs(10));
            trigger_flag.store(true, Ordering::SeqCst);
        });

        let start = Instant::now();
        let res = execute_launch_plan_with_hooks(
            &plan,
            flag,
            Some(Duration::from_secs(2)),
            None,
        )
        .expect("phase 1 interrupt grace timeout");
        let elapsed = start.elapsed();
        trigger.join().unwrap();

        assert!(res.interrupted);
        assert!(!res.timed_out);
        assert!(res.detached);
        assert_eq!(res.exit_code, 130);
        assert!(elapsed < Duration::from_secs(10), "took too long: {elapsed:?}");

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_phase1_timeout_grace_timeout_sets_detached_and_keeps_124() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_p1_to.sh");
        let fake_srv = tmp.path().join("srv_p1_to_hang.sh");
        let calls_log = tmp.path().join("calls.log");

        fs::write(&fake_wine, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then exec sleep 30; fi\nexit 0\n",
                calls_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("p1_to_grace.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: Some(Duration::from_millis(500)),
            stream_stderr: false,
        };

        let start = Instant::now();
        let res = execute_launch_plan_with_hooks(
            &plan,
            Arc::new(AtomicBool::new(false)),
            Some(Duration::from_secs(2)),
            None,
        )
        .expect("phase 1 timeout grace timeout");
        let elapsed = start.elapsed();

        assert!(res.timed_out);
        assert!(!res.interrupted);
        assert!(res.detached);
        assert_eq!(res.exit_code, 124);
        assert!(elapsed < Duration::from_secs(10), "took too long: {elapsed:?}");

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_plan_timeout_shares_budget_across_phase1_and_phase2() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_slow_budget.sh");
        let fake_srv = tmp.path().join("srv_budget_hang.sh");
        let calls_log = tmp.path().join("calls.log");

        // Phase 1 spends ~2s before exiting 0; Phase 2 must only receive the remaining ~2s.
        fs::write(&fake_wine, "#!/bin/sh\nsleep 2\nexit 0\n").unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then exec sleep 30; fi\nexit 0\n",
                calls_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("budget_shared.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: Some(Duration::from_secs(4)),
            stream_stderr: false,
        };

        let start = Instant::now();
        let res = execute_launch_plan(&plan, Arc::new(AtomicBool::new(false)))
            .expect("plan timeout must be shared across Phase 1 and Phase 2");
        let elapsed = start.elapsed();

        assert!(res.timed_out);
        assert!(res.detached);
        assert!(!res.interrupted);
        assert_eq!(res.exit_code, 124);
        assert!(
            elapsed < Duration::from_millis(5500),
            "expected Phase 2 to use remaining ~2s budget (total ~4s), not a fresh 4s (>=6s); took {elapsed:?}"
        );

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");
    }

    #[test]
    fn debug_preset_validation() {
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
    }

    #[test]
    fn d3dmetal_merges_backend_and_user_dyld_fallback_library_path() {
        use crate::backend::d3dmetal::D3dMetalBackend;
        use crate::engine::{D3dMetalEngine, EngineKind};

        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let ext_dir = tmp.path().join("gptk/redist/lib/external");
        let win64_dir = tmp.path().join("gptk/redist/lib/wine/x86_64-windows");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::create_dir_all(&win64_dir).unwrap();

        let backend = D3dMetalBackend::new(D3dMetalEngine {
            id: "gptk-3.0".to_string(),
            kind: EngineKind::D3dmetal,
            version: "3.0".to_string(),
            source_path: tmp.path().join("gptk"),
            external_dir: ext_dir.clone(),
            wine_x64_dir: win64_dir,
            dll_files: vec!["d3d12.dll".to_string(), "d3d11.dll".to_string(), "dxgi.dll".to_string()],
        });

        let mut recipe = base_recipe(SyncMode::Auto, true);
        recipe.graphics.backend = GraphicsBackendKind::D3dmetal;
        recipe.graphics.version = Some("gptk-3.0".to_string());
        recipe.env.insert(
            "DYLD_FALLBACK_LIBRARY_PATH".to_string(),
            format!("/custom/lib:{}:/usr/lib:/custom/lib", ext_dir.display()),
        );

        let plan = build_launch_plan(
            &paths,
            &recipe,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions::default(),
        )
        .unwrap();

        let expected = format!("{}:/custom/lib:/usr/lib", ext_dir.display());
        assert_eq!(
            plan.env.get("DYLD_FALLBACK_LIBRARY_PATH").map(String::as_str),
            Some(expected.as_str())
        );
        assert_eq!(plan.env.get("MTL_HUD_ENABLED").map(String::as_str), Some("1"));

        // 1. Single lowercase key -> merged into canonical uppercase key, lowercase removed.
        let mut r_lower = base_recipe(SyncMode::Auto, false);
        r_lower.graphics.backend = GraphicsBackendKind::D3dmetal;
        r_lower.graphics.version = Some("gptk-3.0".to_string());
        r_lower.env.insert(
            "dyld_fallback_library_path".to_string(),
            "/custom/lib/:/usr/lib/:/extra/lib".to_string(),
        );
        let p_lower = build_launch_plan(
            &paths,
            &r_lower,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions::default(),
        )
        .unwrap();
        assert!(!p_lower.env.contains_key("dyld_fallback_library_path"));
        assert_eq!(
            p_lower.env.get("DYLD_FALLBACK_LIBRARY_PATH").map(String::as_str),
            Some(format!("{}:/custom/lib:/extra/lib:/usr/lib", ext_dir.display()).as_str())
        );

        // 2. Multiple case-variant keys -> both merged deterministically, no orphan keys left.
        let mut r_multi = base_recipe(SyncMode::Auto, false);
        r_multi.graphics.backend = GraphicsBackendKind::D3dmetal;
        r_multi.graphics.version = Some("gptk-3.0".to_string());
        r_multi
            .env
            .insert("DYLD_FALLBACK_LIBRARY_PATH".to_string(), "/first/lib:/usr/lib/".to_string());
        r_multi
            .env
            .insert("dyld_fallback_library_path".to_string(), "/second/lib:/first/lib/".to_string());
        let p_multi = build_launch_plan(
            &paths,
            &r_multi,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions::default(),
        )
        .unwrap();
        assert!(!p_multi.env.contains_key("dyld_fallback_library_path"));
        assert_eq!(
            p_multi.env.get("DYLD_FALLBACK_LIBRARY_PATH").map(String::as_str),
            Some(format!("{}:/first/lib:/second/lib:/usr/lib", ext_dir.display()).as_str())
        );

        // 3. Empty / whitespace / "::" user value -> clean backend value.
        for empty in ["", "   ", "::", " : : "] {
            assert_eq!(
                merge_dyld_fallback_library_path(&format!("{}:/usr/lib/", ext_dir.display()), empty),
                format!("{}:/usr/lib", ext_dir.display())
            );
        }

        // 4. User value without /usr/lib AND with trailing-slash /usr/lib/ & /custom/lib/
        assert_eq!(
            merge_dyld_fallback_library_path("/b/one:/b/two", "/custom/lib/"),
            "/b/one:/b/two:/custom/lib"
        );
        assert_eq!(
            merge_dyld_fallback_library_path("/b/one:/b/two:/usr/lib", "/usr/lib/:/custom/lib/:/custom/lib"),
            "/b/one:/b/two:/custom/lib:/usr/lib"
        );

        // 5. Non-D3DMetal backend (builtin) leaves user DYLD_FALLBACK_LIBRARY_PATH untouched.
        let mut r_builtin = base_recipe(SyncMode::Auto, false);
        r_builtin.graphics.backend = GraphicsBackendKind::Builtin;
        r_builtin.graphics.version = None;
        r_builtin
            .env
            .insert("DYLD_FALLBACK_LIBRARY_PATH".to_string(), "/raw/user/lib:/usr/lib/".to_string());
        let p_builtin = build_launch_plan(
            &paths,
            &r_builtin,
            &mock_wine(true, true),
            &crate::backend::builtin::BuiltinBackend,
            mock_targets(),
            &RunOptions::default(),
        )
        .unwrap();
        assert_eq!(
            p_builtin.env.get("DYLD_FALLBACK_LIBRARY_PATH").map(String::as_str),
            Some("/raw/user/lib:/usr/lib/")
        );
    }

    #[test]
    fn headless_safe_defaults_off_and_is_opt_in_for_runtime_overrides() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let backend = DxmtBackend::new("v0.81".to_string(), tmp.path().to_path_buf());
        let opts = RunOptions::default();

        let mut recipe = base_recipe(SyncMode::Auto, false);
        recipe.prefix.headless_safe = false;
        let plan_default = build_launch_plan(
            &paths,
            &recipe,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &opts,
        )
        .unwrap();
        let ov_default = plan_default
            .env
            .get("WINEDLLOVERRIDES")
            .map(String::as_str)
            .unwrap_or("");
        assert!(ov_default.contains("winemenubuilder.exe=d"), "got: {ov_default}");
        assert!(ov_default.contains("d3d11="), "got: {ov_default}");
        assert!(!ov_default.contains("mscoree=d"), "got: {ov_default}");
        assert!(!ov_default.contains("mshtml=d"), "got: {ov_default}");

        recipe.prefix.headless_safe = true;
        let plan_headless = build_launch_plan(
            &paths,
            &recipe,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &opts,
        )
        .unwrap();
        let ov_headless = plan_headless
            .env
            .get("WINEDLLOVERRIDES")
            .map(String::as_str)
            .unwrap_or("");
        assert!(ov_headless.contains("mscoree=d"), "got: {ov_headless}");
        assert!(ov_headless.contains("mshtml=d"), "got: {ov_headless}");
    }

    #[cfg(unix)]
    #[test]
    fn executes_nonzero_exit_and_shared_mode_wineserver_wait() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("exit7.sh");
        let fake_srv = tmp.path().join("srv.sh");
        let srv_flag = tmp.path().join("srv_args.txt");

        fs::write(&fake_wine, "#!/bin/sh\necho hi\nexit 7\n").unwrap();
        fs::write(
            &fake_srv,
            format!("#!/bin/sh\necho \"$1\" > '{}'\nexit 0\n", srv_flag.display()),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("shared.log"),
            env: BTreeMap::new(),
            env_remove: vec!["WINELOADER".to_string()],
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Session,
            timeout: Some(Duration::from_secs(15)),
            stream_stderr: false,
        };

        let res = execute_launch_plan(&plan, Arc::new(AtomicBool::new(false)))
            .expect("run shared mode");
        assert!(!res.timed_out);
        assert!(!res.interrupted);
        assert!(!res.detached);
        assert_eq!(res.exit_code, 7);
        assert_eq!(
            fs::read_to_string(&srv_flag).unwrap().trim(),
            "-w",
            "shared mode must invoke wineserver -w (not -k)"
        );
    }

    #[test]
    fn detach_option_rejects_exclusive_and_overrides_shared_wait_mode() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let backend = DxmtBackend::new("v0.81".to_string(), tmp.path().to_path_buf());

        let exclusive = base_recipe(SyncMode::Auto, false);
        let err = build_launch_plan(
            &paths,
            &exclusive,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions {
                detach: true,
                ..Default::default()
            },
        )
        .expect_err("detach on exclusive must fail");
        assert!(
            matches!(err, PhotonError::InvalidInput(ref m) if m.contains("--detach") && m.contains("shared")),
            "unexpected error: {err:?}"
        );

        let exclusive_dry_run = build_launch_plan(
            &paths,
            &exclusive,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions::default(),
        )
        .unwrap()
        .render_dry_run();
        assert!(!exclusive_dry_run.contains("prefix_wait:"));

        let mut shared = base_recipe(SyncMode::Auto, false);
        shared.prefix.mode = PrefixMode::Shared;
        shared.prefix.wait = PrefixWaitMode::Session;
        let plan = build_launch_plan(
            &paths,
            &shared,
            &mock_wine(true, true),
            &backend,
            mock_targets(),
            &RunOptions {
                detach: true,
                ..Default::default()
            },
        )
        .expect("detach on shared should succeed");
        assert_eq!(plan.wait_mode, PrefixWaitMode::Process);
        let rendered = plan.render_dry_run();
        assert!(
            rendered.contains("prefix_mode:   shared\n"),
            "rendered: {rendered}"
        );
        assert!(
            rendered.contains("prefix_wait:   process\n"),
            "rendered: {rendered}"
        );
    }

    #[cfg(unix)]
    fn warmup_mock_wineserver(script: &Path) {
        // macOS Gatekeeper/AMFI first-exec scan of a freshly written script in TempDir can take
        // ~350-400ms, which exceeds the real 200ms PROCESS_MODE_PROBE. Warm the trust cache with
        // a no-op argument so tests exercise the real production probe timeout deterministically.
        let status = Command::new(script)
            .arg("--warmup")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("warmup mock wineserver");
        assert!(status.success(), "warmup failed: {status}");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_process_wait_detaches_promptly_and_surviving_child_keeps_logging() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_proc_detach.sh");
        let fake_srv = tmp.path().join("srv_proc_block.sh");
        let calls_log = tmp.path().join("calls.log");
        let pid_file = tmp.path().join("survivor.pid");
        let resume_marker = tmp.path().join("resume.marker");
        let done_marker = tmp.path().join("done.marker");
        let fd_types_file = tmp.path().join("fd_types.txt");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\n\
                 (\n\
                   i=0\n\
                   while [ ! -f '{resume}' ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done\n\
                   exec 3>&1\n\
                   printf 'stdout=%s\\nstderr=%s\\n' \"$(/usr/bin/stat -L -f '%HT' /dev/fd/3)\" \"$(/usr/bin/stat -L -f '%HT' /dev/fd/2)\" > '{fds}'\n\
                   exec 3>&-\n\
                   echo after-photon-exit-stdout\n\
                   echo after-photon-exit-stderr >&2\n\
                   echo done > '{done}'\n\
                 ) &\n\
                 echo $! > '{pid}'\n\
                 echo before-exit-stdout\n\
                 exit 42\n",
                resume = resume_marker.display(),
                fds = fd_types_file.display(),
                done = done_marker.display(),
                pid = pid_file.display(),
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--warmup\" ]; then exit 0; fi\n\
                 printf '%s\\n' \"$1\" >> '{calls}'\n\
                 if [ \"$1\" = \"-w\" ]; then\n\
                   i=0\n\
                   while [ ! -f '{done}' ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done\n\
                 fi\n\
                 exit 0\n",
                calls = calls_log.display(),
                done = done_marker.display(),
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }
        warmup_mock_wineserver(&fake_srv);

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("proc_detach.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Process,
            timeout: None,
            stream_stderr: false,
        };

        let notices = AtomicUsize::new(0);
        let notice_cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
        };
        let start = Instant::now();
        let res = execute_launch_plan_with_hooks(
            &plan,
            Arc::new(AtomicBool::new(false)),
            None,
            Some((Duration::from_millis(50), &notice_cb)),
        )
        .expect("process wait should detach promptly");
        let elapsed = start.elapsed();

        assert!(res.detached);
        assert!(!res.user_detached);
        assert!(!res.timed_out);
        assert!(!res.interrupted);
        assert_eq!(res.exit_code, 42);
        assert_eq!(notices.load(Ordering::SeqCst), 0);
        assert!(
            elapsed < Duration::from_secs(10),
            "process wait took too long to detach: {elapsed:?}"
        );

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");

        let survivor_pid = wait_for_pid_file(&pid_file, Duration::from_secs(1));
        let alive = Command::new("/bin/kill")
            .args(["-0", &survivor_pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(alive, "surviving child pid {survivor_pid} must still be alive after detach");

        // Now signal the surviving child AFTER execute_launch_plan has returned.
        fs::write(&resume_marker, b"go\n").unwrap();
        let _ = wait_for_pid_file(&done_marker, Duration::from_secs(10));

        let fd_types = fs::read_to_string(&fd_types_file).unwrap();
        assert!(
            fd_types.contains("stdout=Regular File") && fd_types.contains("stderr=Regular File"),
            "process mode must redirect stdout/stderr directly to regular log file (O_APPEND), got: {fd_types}"
        );

        let log = fs::read_to_string(&plan.log_file).unwrap();
        assert!(log.contains("before-exit-stdout"), "log: {log}");
        assert!(log.contains("after-photon-exit-stdout"), "log: {log}");
        assert!(log.contains("after-photon-exit-stderr"), "log: {log}");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_process_wait_clean_exit_reports_not_detached() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_proc_clean.sh");
        let fake_srv = tmp.path().join("srv_proc_clean.sh");
        let calls_log = tmp.path().join("calls.log");

        fs::write(&fake_wine, "#!/bin/sh\necho clean-out\nexit 7\n").unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\nexit 0\n",
                calls_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("proc_clean.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Process,
            timeout: None,
            stream_stderr: false,
        };

        let notices = AtomicUsize::new(0);
        let notice_cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
        };
        let res = execute_launch_plan_with_hooks(
            &plan,
            Arc::new(AtomicBool::new(false)),
            Some(Duration::from_secs(2)),
            Some((Duration::from_millis(50), &notice_cb)),
        )
        .expect("clean process wait exit");
        assert!(!res.detached);
        assert!(!res.user_detached);
        assert!(!res.timed_out);
        assert!(!res.interrupted);
        assert_eq!(res.exit_code, 7);
        assert_eq!(notices.load(Ordering::SeqCst), 0);

        let log = fs::read_to_string(&plan.log_file).unwrap();
        assert!(log.contains("clean-out"), "log: {log}");

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");
    }

    #[cfg(unix)]
    #[test]
    fn shared_mode_process_wait_with_debug_detaches_without_pipe_deadlock() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;

        let tmp = TempDir::new().unwrap();
        let fake_wine = tmp.path().join("wine_proc_debug.sh");
        let fake_srv = tmp.path().join("srv_proc_debug.sh");
        let calls_log = tmp.path().join("calls.log");
        let pid_file = tmp.path().join("survivor_dbg.pid");
        let _guard = PidCleanupGuard(pid_file.clone());

        fs::write(
            &fake_wine,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\necho debug-primary\nexit 42\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::write(
            &fake_srv,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--warmup\" ]; then exit 0; fi\nprintf '%s\\n' \"$1\" >> '{}'\nif [ \"$1\" = \"-w\" ]; then exec sleep 30; fi\nexit 0\n",
                calls_log.display()
            ),
        )
        .unwrap();
        for s in [&fake_wine, &fake_srv] {
            let mut perms = fs::metadata(s).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(s, perms).unwrap();
        }
        warmup_mock_wineserver(&fake_srv);

        let plan = LaunchPlan {
            wine_bin: fake_wine,
            wineserver_bin: fake_srv,
            exe: "ignored".to_string(),
            args: Vec::new(),
            workdir: None,
            prefix_dir: tmp.path().to_path_buf(),
            log_file: tmp.path().join("proc_debug.log"),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            prefix_mode: PrefixMode::Shared,
            wait_mode: PrefixWaitMode::Process,
            timeout: None,
            stream_stderr: true,
        };

        let notices = AtomicUsize::new(0);
        let notice_cb = || {
            notices.fetch_add(1, Ordering::SeqCst);
        };
        let start = Instant::now();
        let res = execute_launch_plan_with_hooks(
            &plan,
            Arc::new(AtomicBool::new(false)),
            None,
            Some((Duration::from_millis(50), &notice_cb)),
        )
        .expect("debug process wait must detach without pipe deadlock");
        let elapsed = start.elapsed();

        assert!(res.detached);
        assert!(!res.timed_out);
        assert!(!res.interrupted);
        assert_eq!(res.exit_code, 42);
        assert_eq!(notices.load(Ordering::SeqCst), 0);
        assert!(
            elapsed < Duration::from_secs(10),
            "debug process wait took too long to detach: {elapsed:?}"
        );

        let calls = fs::read_to_string(&calls_log).unwrap();
        assert!(calls.contains("-w"), "calls: {calls}");
        assert!(!calls.contains("-k"), "shared mode MUST NEVER call -k: {calls}");

        let log = fs::read_to_string(&plan.log_file).unwrap();
        assert!(log.contains("debug-primary"), "log: {log}");

        let survivor_pid = wait_for_pid_file(&pid_file, Duration::from_secs(1));
        let alive = Command::new("/bin/kill")
            .args(["-0", &survivor_pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(alive, "surviving child pid {survivor_pid} must stay alive on detach");
    }

    #[test]
    fn run_recipe_rejects_detach_on_exclusive_before_touching_disk() {
        let tmp = TempDir::new().unwrap();
        let paths = PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        let mut recipe = base_recipe(SyncMode::Auto, false);
        recipe.graphics.backend = GraphicsBackendKind::Builtin;
        recipe.graphics.version = None;
        recipe.prefix.mode = PrefixMode::Exclusive;

        let err = run_recipe(
            &paths,
            &recipe,
            RunOptions {
                detach: true,
                ..Default::default()
            },
        )
        .expect_err("run_recipe must fail fast on --detach + exclusive");
        assert!(
            matches!(err, PhotonError::InvalidInput(ref m) if m.contains("--detach") && m.contains("shared")),
            "unexpected error: {err:?}"
        );
        assert!(
            !paths.game_prefix_dir(&recipe.game.id).exists(),
            "prefix dir must not be created"
        );
        assert!(
            !paths.runtimes_dir().exists(),
            "runtimes/overlay dir must not be created"
        );
    }
}
