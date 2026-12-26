use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use photon::{DownloadConfig, PhotonPaths, compute_file_sha256, download_file, ensure_winetricks};
use tempfile::TempDir;

fn photon_cmd(photon_home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_photon"));
    cmd.env("PHOTON_HOME", photon_home);
    cmd
}

fn build_mock_dxmt_tar_gz(tmp: &Path, payload_len: usize) -> (std::path::PathBuf, String) {
    let pkg_root = tmp.join("dxmt-pkg/dxmt-mock");
    fs::create_dir_all(pkg_root.join("x86_64-unix")).unwrap();
    fs::create_dir_all(pkg_root.join("x86_64-windows")).unwrap();

    // Deterministic incompressible-ish payload so tar.gz stays large enough for multi-chunk tests.
    let mut data = Vec::with_capacity(payload_len);
    let mut state: u32 = 0x1234_5678;
    for _ in 0..payload_len {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        data.push((state >> 24) as u8);
    }

    fs::write(pkg_root.join("x86_64-unix/winemetal.so"), b"mock-so").unwrap();
    fs::write(pkg_root.join("x86_64-windows/d3d11.dll"), &data).unwrap();

    let archive = tmp.join("dxmt-mock.tar.gz");
    let status = Command::new("/usr/bin/tar")
        .args(["-czf"])
        .arg(&archive)
        .args(["-C"])
        .arg(tmp.join("dxmt-pkg"))
        .arg("dxmt-mock")
        .status()
        .expect("run /usr/bin/tar");
    assert!(status.success(), "tar -czf failed: {status}");

    let sha256 = compute_file_sha256(&archive).expect("compute archive sha256");
    (archive, sha256)
}

fn parse_range_header(headers: &[String], total: usize) -> Option<(usize, usize)> {
    let val = headers.iter().find_map(|h| {
        let (k, v) = h.split_once(':')?;
        if k.trim().eq_ignore_ascii_case("range") {
            Some(v.trim())
        } else {
            None
        }
    })?;
    let spec = val.strip_prefix("bytes=")?;
    let (start_s, end_s) = spec.split_once('-')?;
    let start = start_s.parse::<usize>().ok()?;
    let end = if end_s.is_empty() {
        total.saturating_sub(1)
    } else {
        end_s.parse::<usize>().ok()?.min(total.saturating_sub(1))
    };
    if start <= end && start < total {
        Some((start, end))
    } else {
        None
    }
}

#[derive(Clone, Copy)]
enum ServerMode {
    RangeOk,
    RangeWithSingleDropOnChunk0,
    NoRange200Only,
    NoRangePrematureEof,
    Redirect302ToFile,
}

struct LoopbackServer {
    base_url: String,
    req_count: Arc<AtomicUsize>,
    dropped_once: Arc<AtomicBool>,
    dropped_resume_at: Arc<AtomicUsize>,
    resumed_nonzero_range: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn spawn_http_server(body: Vec<u8>, mode: ServerMode) -> LoopbackServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.set_nonblocking(true).expect("set nonblocking");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}");

    let req_count = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let dropped_once = Arc::new(AtomicBool::new(false));
    let dropped_resume_at = Arc::new(AtomicUsize::new(0));
    let resumed_nonzero_range = Arc::new(AtomicBool::new(false));

    let req_c = Arc::clone(&req_count);
    let stop_c = Arc::clone(&stop);
    let drop_c = Arc::clone(&dropped_once);
    let drop_at_c = Arc::clone(&dropped_resume_at);
    let resumed_c = Arc::clone(&resumed_nonzero_range);

    let handle = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            let stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
            let mut reader = BufReader::new(match stream.try_clone() {
                Ok(c) => c,
                Err(_) => continue,
            });

            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                headers.push(trimmed.to_string());
            }

            req_c.fetch_add(1, Ordering::Relaxed);
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("GET");
            let path = parts.next().unwrap_or("/");
            let mut writer = stream;

            if matches!(mode, ServerMode::Redirect302ToFile) && path == "/redirect.tar.gz" {
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/actual.tar.gz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = writer.write_all(resp.as_bytes());
                let _ = writer.flush();
                continue;
            }

            let total = body.len();
            if method == "HEAD" {
                let accept = if matches!(mode, ServerMode::NoRange200Only | ServerMode::NoRangePrematureEof) {
                    "none"
                } else {
                    "bytes"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: {accept}\r\nConnection: close\r\n\r\n"
                );
                let _ = writer.write_all(resp.as_bytes());
                let _ = writer.flush();
                continue;
            }

            if !matches!(mode, ServerMode::NoRange200Only | ServerMode::NoRangePrematureEof)
                && let Some((start, end)) = parse_range_header(&headers, total)
            {
                let expected_resume = drop_at_c.load(Ordering::SeqCst);
                if expected_resume > 0 && start == expected_resume {
                    resumed_c.store(true, Ordering::SeqCst);
                }
                let slice = &body[start..=end];
                let resp_hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = writer.write_all(resp_hdr.as_bytes());

                if matches!(mode, ServerMode::RangeWithSingleDropOnChunk0)
                    && start == 0
                    && slice.len() > 2048
                    && !drop_c.swap(true, Ordering::SeqCst)
                {
                    let half = slice.len() / 2;
                    drop_at_c.store(half, Ordering::SeqCst);
                    let _ = writer.write_all(&slice[..half]);
                    let _ = writer.flush();
                    let _ = writer.shutdown(Shutdown::Both);
                    continue;
                }

                let _ = writer.write_all(slice);
                let _ = writer.flush();
                continue;
            }

            let resp_hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
            );
            let _ = writer.write_all(resp_hdr.as_bytes());
            if matches!(mode, ServerMode::NoRangePrematureEof) {
                let half = body.len() / 2;
                let _ = writer.write_all(&body[..half]);
                let _ = writer.flush();
                let _ = writer.shutdown(Shutdown::Both);
                continue;
            }
            let _ = writer.write_all(&body);
            let _ = writer.flush();
        }
    });

    LoopbackServer {
        base_url,
        req_count,
        dropped_once,
        dropped_resume_at,
        resumed_nonzero_range,
        stop,
        handle: Some(handle),
    }
}

#[test]
fn cli_full_lifecycle_without_network() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");

    // 1. paths --json
    let out = photon_cmd(&home).args(["paths", "--json"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"mode\": \"photon_home\""));

    // 2. doctor
    let out = photon_cmd(&home).arg("doctor").output().unwrap();
    assert!(out.status.success(), "doctor stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("host:"));
    assert!(stdout.contains("apfs_cow:"));

    // 3. recipe validate: valid, protected env rejection, invalid exe override
    let valid_recipe = tmp.path().join("valid.toml");
    fs::write(
        &valid_recipe,
        r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
args = ["-default"]
[engine]
wine = "mock-wine"
sync = "auto"
[graphics]
backend = "builtin"
hud = false
[process_overrides.args]
"steamwebhelper.exe" = ["-no-cef-sandbox", "-cef-disable-gpu"]
"#,
    )
    .unwrap();
    assert!(
        photon_cmd(&home)
            .args(["recipe", "validate"])
            .arg(&valid_recipe)
            .output()
            .unwrap()
            .status
            .success()
    );

    let bad_env = tmp.path().join("bad_env.toml");
    fs::write(
        &bad_env,
        r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[env]
WINEPREFIX = "/tmp/nope"
"#,
    )
    .unwrap();
    assert!(
        !photon_cmd(&home)
            .args(["recipe", "validate"])
            .arg(&bad_env)
            .output()
            .unwrap()
            .status
            .success()
    );

    let bad_override = tmp.path().join("bad_override.toml");
    fs::write(
        &bad_override,
        r#"
schema_version = 1
[game]
id = "demo"
exe = "demo.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[process_overrides.dll_overrides]
"bad/path.exe" = "d3d11=b"
"#,
    )
    .unwrap();
    assert!(
        !photon_cmd(&home)
            .args(["recipe", "validate"])
            .arg(&bad_override)
            .output()
            .unwrap()
            .status
            .success()
    );

    // 4. engine available
    let out = photon_cmd(&home)
        .args(["engine", "available"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("sikarugir-10.0_8"));
    assert!(stdout.contains("wine-staging-11.23"));
    assert!(stdout.contains("v0.81"));

    // 5. engine register -> list -> inspect
    let mock_wine = tmp.path().join("mock-wine-src");
    fs::create_dir_all(mock_wine.join("bin")).unwrap();
    fs::write(mock_wine.join("bin/wine"), b"wine").unwrap();
    fs::write(mock_wine.join("bin/wineserver"), b"srv").unwrap();

    assert!(
        photon_cmd(&home)
            .args(["engine", "register", "wine", "--id", "mock-wine", "--path"])
            .arg(&mock_wine)
            .output()
            .unwrap()
            .status
            .success()
    );

    let list_out = photon_cmd(&home).args(["engine", "list"]).output().unwrap();
    assert!(list_out.status.success());
    assert!(String::from_utf8_lossy(&list_out.stdout).contains("mock-wine"));

    let inspect_out = photon_cmd(&home)
        .args(["engine", "inspect", "wine", "mock-wine"])
        .output()
        .unwrap();
    assert!(inspect_out.status.success());
    assert!(String::from_utf8_lossy(&inspect_out.stdout).contains("id:       mock-wine"));

    // 6. run --dry-run with --override-exe & process_overrides.args
    let dry = photon_cmd(&home)
        .args(["run"])
        .arg(&valid_recipe)
        .args(["--dry-run", "--override-exe", r"C:\Steam\steamwebhelper.exe"])
        .output()
        .unwrap();
    assert!(dry.status.success());
    let dry_txt = String::from_utf8_lossy(&dry.stdout);
    let args_line = dry_txt
        .lines()
        .find(|l| l.starts_with("args:"))
        .expect("missing args: line in dry-run output");
    assert!(args_line.contains("-no-cef-sandbox"), "args_line: {args_line}");
    assert!(args_line.contains("-cef-disable-gpu"), "args_line: {args_line}");
    assert!(!args_line.contains("-default"), "args_line: {args_line}");

    // 7. Create mock prefix referencing mock-wine, test snapshots, test engine rm protection
    let game_dir = home.join("data/prefixes/demo");
    fs::create_dir_all(game_dir.join("pfx")).unwrap();
    fs::write(game_dir.join("pfx/save.dat"), b"v1").unwrap();
    fs::write(
        game_dir.join("prefix.toml"),
        "game_id = \"demo\"\nwine_id = \"mock-wine\"\nbackend = \"builtin\"\narch = \"win64\"\nheadless_safe = true\n",
    )
    .unwrap();

    assert!(
        photon_cmd(&home)
            .args(["prefix", "snapshot", "create", "demo", "--name", "s1"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let snaps_list = photon_cmd(&home)
        .args(["prefix", "snapshot", "list", "demo"])
        .output()
        .unwrap();
    assert!(snaps_list.status.success());
    assert!(String::from_utf8_lossy(&snaps_list.stdout).contains("s1"));
    fs::write(game_dir.join("pfx/save.dat"), b"v2").unwrap();
    assert!(
        photon_cmd(&home)
            .args(["prefix", "snapshot", "restore", "demo", "s1"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(game_dir.join("pfx/save.dat")).unwrap(), b"v1");
    assert!(
        photon_cmd(&home)
            .args(["prefix", "snapshot", "rm", "demo", "s1"])
            .output()
            .unwrap()
            .status
            .success()
    );

    // engine rm refused while in use
    let rm_refused = photon_cmd(&home)
        .args(["engine", "rm", "wine", "mock-wine"])
        .output()
        .unwrap();
    assert!(!rm_refused.status.success());
    assert!(String::from_utf8_lossy(&rm_refused.stderr).contains("in use"));

    // engine rm --force succeeds and removes engine + referencing overlay
    let overlay_dir = home.join("data/runtimes/mock-wine__builtin");
    fs::create_dir_all(&overlay_dir).unwrap();
    assert!(
        photon_cmd(&home)
            .args(["engine", "rm", "wine", "mock-wine", "--force"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!home.join("data/engines/wine/mock-wine").exists());
    assert!(!overlay_dir.exists());

    // DXMT engine rm refused while in use
    let dxmt_src = tmp.path().join("mock-dxmt-src");
    fs::create_dir_all(dxmt_src.join("x86_64-unix")).unwrap();
    fs::create_dir_all(dxmt_src.join("x86_64-windows")).unwrap();
    fs::write(dxmt_src.join("x86_64-unix/winemetal.so"), b"so").unwrap();
    fs::write(dxmt_src.join("x86_64-windows/d3d11.dll"), b"dll").unwrap();
    assert!(
        photon_cmd(&home)
            .args(["engine", "register", "dxmt", "--id", "v0.99", "--path"])
            .arg(&dxmt_src)
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(
        game_dir.join("prefix.toml"),
        "game_id = \"demo\"\nwine_id = \"mock-wine\"\nbackend = \"dxmt\"\nbackend_version = \"v0.99\"\narch = \"win64\"\nheadless_safe = true\n",
    )
    .unwrap();
    let dxmt_refused = photon_cmd(&home)
        .args(["engine", "rm", "dxmt", "v0.99"])
        .output()
        .unwrap();
    assert!(!dxmt_refused.status.success());
    assert!(String::from_utf8_lossy(&dxmt_refused.stderr).contains("in use"));
    assert!(home.join("data/engines/dxmt/v0.99").is_dir());

    // 8. cache clean --logs --dxmt
    fs::create_dir_all(home.join("cache/logs")).unwrap();
    fs::create_dir_all(home.join("cache/dxmt-cache")).unwrap();
    fs::write(home.join("cache/logs/a.log"), b"logdata").unwrap();
    fs::write(home.join("cache/dxmt-cache/b.bin"), b"cachedata").unwrap();
    let clean = photon_cmd(&home)
        .args(["cache", "clean", "--logs", "--dxmt"])
        .output()
        .unwrap();
    assert!(clean.status.success());
    assert!(String::from_utf8_lossy(&clean.stdout).contains("removed=2"));
    assert!(!home.join("cache/logs/a.log").exists());
    assert!(!home.join("cache/dxmt-cache/b.bin").exists());
}

#[test]
fn loopback_chunked_download_resume_and_cache_reuse() {
    let tmp = TempDir::new().unwrap();
    let (archive, sha256) = build_mock_dxmt_tar_gz(tmp.path(), 64 * 1024);
    let body = fs::read(&archive).unwrap();
    assert!(body.len() > 40 * 1024, "archive should span 3+ 16 KiB chunks");

    // 1. Multi-chunk parallel download with mid-stream disconnect & byte-level resume
    let srv = spawn_http_server(body.clone(), ServerMode::RangeWithSingleDropOnChunk0);
    let dest = tmp.path().join("downloaded.tar.gz");
    let mut cfg = DownloadConfig::new(format!("{}/file.tar.gz", srv.base_url), dest.clone());
    cfg.expected_sha256 = Some(sha256.clone());
    cfg.expected_size = Some(body.len() as u64);
    cfg.chunk_size = 16 * 1024;
    cfg.workers = 3;
    cfg.use_proxy = false;

    let outcome = download_file(&cfg).expect("chunked resume download");
    assert!(outcome.used_chunked);
    assert!(!outcome.reused_cache);
    assert_eq!(outcome.sha256, sha256);
    assert_eq!(fs::read(&dest).unwrap(), body);
    assert!(
        srv.dropped_once.load(Ordering::SeqCst),
        "server must have injected a mid-stream drop on chunk 0"
    );
    let drop_at = srv.dropped_resume_at.load(Ordering::SeqCst);
    assert!(drop_at > 0, "dropped_resume_at must be > 0");
    assert!(
        srv.resumed_nonzero_range.load(Ordering::SeqCst),
        "client must have resumed chunk 0 at exact byte offset {drop_at}"
    );
    assert!(
        srv.req_count.load(Ordering::Relaxed) >= 6,
        "expected HEAD + 4+ chunk requests + resume retry, got {}",
        srv.req_count.load(Ordering::Relaxed)
    );

    // 2. Cached archive reuse must make ZERO HTTP requests
    let before = srv.req_count.load(Ordering::Relaxed);
    let reused = download_file(&cfg).expect("cache hit");
    assert!(reused.reused_cache);
    assert_eq!(reused.sha256, sha256);
    assert_eq!(
        srv.req_count.load(Ordering::Relaxed),
        before,
        "cache hit must send 0 HTTP requests"
    );
}

#[test]
fn loopback_single_stream_premature_eof_without_sha256_fails() {
    let tmp = TempDir::new().unwrap();
    let body = vec![0x42u8; 8192];
    let srv = spawn_http_server(body, ServerMode::NoRangePrematureEof);
    let dest = tmp.path().join("truncated.bin");
    let mut cfg = DownloadConfig::new(format!("{}/truncated.bin", srv.base_url), dest.clone());
    cfg.expected_sha256 = None;
    cfg.expected_size = None;
    cfg.workers = 1;
    cfg.max_retries = 2;
    cfg.use_proxy = false;

    let err = download_file(&cfg).expect_err("premature EOF must never return truncated Ok");
    assert!(
        err.to_string().to_ascii_lowercase().contains("eof")
            || err.to_string().to_ascii_lowercase().contains("truncat")
            || err.to_string().to_ascii_lowercase().contains("incomplete")
            || err.to_string().to_ascii_lowercase().contains("size")
            || err.to_string().to_ascii_lowercase().contains("retry"),
        "unexpected error: {err}"
    );
    assert!(!dest.exists(), "truncated file must not be moved into dest");
}

#[test]
fn loopback_cli_install_redirect_checksum_mismatch_and_non_range_fallback() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");
    let (archive, sha256) = build_mock_dxmt_tar_gz(tmp.path(), 40 * 1024);
    let body = fs::read(&archive).unwrap();

    // 1. 302 redirect -> install succeeds (even with dead HTTP_PROXY because --no-proxy is set)
    let redir_srv = spawn_http_server(body.clone(), ServerMode::Redirect302ToFile);
    let install_ok = photon_cmd(&home)
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1")
        .args([
            "engine",
            "install",
            "dxmt",
            "mock-redir",
            "--url",
            &format!("{}/redirect.tar.gz", redir_srv.base_url),
            "--sha256",
            &sha256,
            "--no-proxy",
        ])
        .output()
        .unwrap();
    drop(redir_srv);
    assert!(
        install_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&install_ok.stderr)
    );

    let inspect = photon_cmd(&home)
        .args(["engine", "inspect", "dxmt", "mock-redir"])
        .output()
        .unwrap();
    assert!(inspect.status.success());
    assert!(String::from_utf8_lossy(&inspect.stdout).contains(&sha256));

    // 2. SHA256 mismatch -> fails cleanly, no engine registered, no corrupted archive kept
    let bad_srv = spawn_http_server(body.clone(), ServerMode::RangeOk);
    let bad_install = photon_cmd(&home)
        .args([
            "engine",
            "install",
            "dxmt",
            "mock-bad",
            "--url",
            &format!("{}/bad.tar.gz", bad_srv.base_url),
            "--sha256",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "--no-proxy",
        ])
        .output()
        .unwrap();
    drop(bad_srv);
    assert!(!bad_install.status.success());
    assert!(
        String::from_utf8_lossy(&bad_install.stderr)
            .to_ascii_lowercase()
            .contains("checksum mismatch")
    );
    assert!(!home.join("data/engines/dxmt/mock-bad").exists());
    assert!(!home.join("cache/downloads/bad.tar.gz").exists());

    // 3. Non-Range (200 OK) fallback -> succeeds
    let norange_srv = spawn_http_server(body, ServerMode::NoRange200Only);
    let fallback_install = photon_cmd(&home)
        .args([
            "engine",
            "install",
            "dxmt",
            "mock-norange",
            "--url",
            &format!("{}/norange.tar.gz", norange_srv.base_url),
            "--sha256",
            &sha256,
            "--no-proxy",
        ])
        .output()
        .unwrap();
    drop(norange_srv);
    assert!(
        fallback_install.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fallback_install.stderr)
    );
    assert!(home.join("data/engines/dxmt/mock-norange").is_dir());
}

#[test]
fn loopback_winetricks_deps_install_idempotency_and_rollback_hint() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");

    // Seed mock wine engine & prefix
    let mock_wine = tmp.path().join("mock-wine-src");
    fs::create_dir_all(mock_wine.join("bin")).unwrap();
    fs::write(mock_wine.join("bin/wine"), b"wine").unwrap();
    fs::write(mock_wine.join("bin/wineserver"), b"srv").unwrap();
    assert!(
        photon_cmd(&home)
            .args(["engine", "register", "wine", "--id", "wt-wine", "--path"])
            .arg(&mock_wine)
            .output()
            .unwrap()
            .status
            .success()
    );

    let game_dir = home.join("data/prefixes/demo");
    fs::create_dir_all(game_dir.join("pfx")).unwrap();
    fs::write(
        game_dir.join("prefix.toml"),
        "game_id = \"demo\"\nwine_id = \"wt-wine\"\nbackend = \"builtin\"\narch = \"win64\"\nheadless_safe = true\n",
    )
    .unwrap();

    // Serve mock winetricks script over loopback HTTP and record env isolation
    let env_log = tmp.path().join("wt_env.log");
    let script = format!(
        "#!/bin/sh\ndep=\"$3\"\nprintf 'WINEARCH=%s\\nWINEDLLPATH=%s\\nWINETRICKS_TMP=%s\\n' \"$WINEARCH\" \"$WINEDLLPATH\" \"$WINETRICKS_TMP\" > '{}'\nif [ \"$dep\" = \"bad_verb\" ]; then echo fail >&2; exit 3; fi\nexit 0\n",
        env_log.display()
    )
    .into_bytes();
    let wt_tmp = tmp.path().join("wt-src.sh");
    fs::write(&wt_tmp, &script).unwrap();
    let wt_sha = compute_file_sha256(&wt_tmp).unwrap();
    let srv = spawn_http_server(script, ServerMode::NoRange200Only);
    let wt_url = format!("{}/winetricks", srv.base_url);

    // 1. Install fake_vcrun and fake_dx with hostile inherited env vars & pinned --winetricks-sha256
    let out = photon_cmd(&home)
        .env("WINEARCH", "win32")
        .env("WINEDLLPATH", "/bad")
        .env("WINETRICKS_TMP", "/bad")
        .args([
            "prefix",
            "deps",
            "install",
            "demo",
            "fake_vcrun",
            "fake_dx",
            "--winetricks-url",
            &wt_url,
            "--winetricks-sha256",
            &wt_sha,
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded_env = fs::read_to_string(&env_log).expect("mock winetricks env log");
    assert!(recorded_env.contains("WINEARCH=win64\n"), "env: {recorded_env}");
    assert!(recorded_env.contains("WINEDLLPATH=\n"), "env: {recorded_env}");
    assert!(recorded_env.contains("WINETRICKS_TMP=\n"), "env: {recorded_env}");
    let wt_bin = home.join("cache/tools/winetricks");
    assert!(wt_bin.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(fs::metadata(&wt_bin).unwrap().permissions().mode() & 0o111, 0);
    }

    // pre-deps-* snapshot must exist
    let snaps_out = photon_cmd(&home)
        .args(["prefix", "snapshot", "list", "demo"])
        .output()
        .unwrap();
    assert!(snaps_out.status.success());
    let snaps_txt = String::from_utf8_lossy(&snaps_out.stdout);
    assert!(snaps_txt.contains("pre-deps-"));
    let pre_snap_id = snaps_txt
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    // deps list prints both
    let list_out = photon_cmd(&home)
        .args(["prefix", "deps", "list", "demo"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_txt = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_txt.contains("fake_vcrun"));
    assert!(list_txt.contains("fake_dx"));

    // 2. Second run skips already-installed deps with ZERO additional HTTP requests
    let before = srv.req_count.load(Ordering::Relaxed);
    let out2 = photon_cmd(&home)
        .args([
            "prefix",
            "deps",
            "install",
            "demo",
            "fake_vcrun",
            "fake_dx",
            "--winetricks-url",
            &wt_url,
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(out2.status.success());
    assert_eq!(srv.req_count.load(Ordering::Relaxed), before);

    // 3. Failing verb exits non-zero with rollback snapshot command hint
    let fail_out = photon_cmd(&home)
        .args([
            "prefix",
            "deps",
            "install",
            "demo",
            "bad_verb",
            "--winetricks-url",
            &wt_url,
            "--no-proxy",
        ])
        .output()
        .unwrap();
    assert!(!fail_out.status.success());
    let fail_err = String::from_utf8_lossy(&fail_out.stderr);
    assert!(fail_err.contains("bad_verb"), "stderr: {fail_err}");
    assert!(
        fail_err.contains("photon prefix snapshot restore demo pre-deps-"),
        "stderr: {fail_err}"
    );

    // Restore from pre-deps snapshot succeeds and rolls installed_deps back cleanly
    let restore_out = photon_cmd(&home)
        .args(["prefix", "snapshot", "restore", "demo", &pre_snap_id])
        .output()
        .unwrap();
    assert!(
        restore_out.status.success(),
        "restore stderr: {}",
        String::from_utf8_lossy(&restore_out.stderr)
    );
    let post_restore_deps = photon_cmd(&home)
        .args(["prefix", "deps", "list", "demo"])
        .output()
        .unwrap();
    assert!(post_restore_deps.status.success());
    assert!(
        String::from_utf8_lossy(&post_restore_deps.stdout).contains("no deps installed")
    );
}

#[test]
fn loopback_winetricks_tamper_recovery_and_sha256_mismatch() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");
    let script = b"#!/bin/sh\nexit 0\n".to_vec();
    let wt_src = tmp.path().join("wt.sh");
    fs::write(&wt_src, &script).unwrap();
    let valid_sha = compute_file_sha256(&wt_src).unwrap();
    let srv = spawn_http_server(script.clone(), ServerMode::NoRange200Only);
    let url = format!("{}/winetricks", srv.base_url);

    let paths = PhotonPaths::resolve_from_env(Some(&home), None, None, None, None)
        .unwrap();
    paths.ensure_dirs().unwrap();

    // Seed a tampered cached winetricks script
    let wt_bin = paths.winetricks_bin();
    fs::create_dir_all(wt_bin.parent().unwrap()).unwrap();
    fs::write(&wt_bin, b"#!/bin/sh\necho tampered\n").unwrap();

    // 1. Mismatched sha256 fails cleanly with ChecksumMismatch
    let wrong_sha = "0".repeat(64);
    let err = ensure_winetricks(&paths, Some(&url), Some(&wrong_sha), false)
        .expect_err("mismatched sha256 must fail");
    assert!(
        err.to_string().to_ascii_lowercase().contains("checksum mismatch"),
        "err: {err}"
    );

    // 2. Valid sha256 recovers automatically by re-downloading over the tampered cache
    let recovered =
        ensure_winetricks(&paths, Some(&url), Some(&valid_sha), false)
            .expect("ensure_winetricks must recover from tampered cache");
    assert_eq!(fs::read(&recovered).unwrap(), script);
    assert_eq!(compute_file_sha256(&recovered).unwrap(), valid_sha);
}

#[test]
fn community_recipes_local_validate_sync_search_apply_and_run_by_id() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");
    let repo_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("recipes");

    // 1. validate-all on repo's own recipes/
    let val = photon_cmd(&home)
        .args(["recipe", "validate-all"])
        .arg(&repo_dir)
        .output()
        .unwrap();
    assert!(val.status.success(), "stderr: {}", String::from_utf8_lossy(&val.stderr));
    let val_txt = String::from_utf8_lossy(&val.stdout);
    assert!(val_txt.contains("unigine-superposition"));
    assert!(val_txt.contains("unigine-heaven"));
    assert!(val_txt.contains("celeste64"));
    assert!(val_txt.contains("order-of-the-sinking-star"));
    assert!(val_txt.contains("moncage"));
    assert!(val_txt.contains("steam"));

    // 2. sync from local directory
    let sync = photon_cmd(&home)
        .args(["recipe", "sync", "--source"])
        .arg(&repo_dir)
        .output()
        .unwrap();
    assert!(sync.status.success(), "stderr: {}", String::from_utf8_lossy(&sync.stderr));
    assert!(String::from_utf8_lossy(&sync.stdout).contains("6 entries"));

    // 3. search heaven
    let search = photon_cmd(&home)
        .args(["recipe", "search", "heaven"])
        .output()
        .unwrap();
    assert!(search.status.success());
    let search_txt = String::from_utf8_lossy(&search.stdout);
    assert!(search_txt.contains("unigine-heaven"));
    assert!(!search_txt.contains("unigine-superposition"));

    // 4. apply unigine-heaven --game-dir <tmp>/heaven
    let game_dir = tmp.path().join("heaven");
    let apply = photon_cmd(&home)
        .args(["recipe", "apply", "unigine-heaven", "--game-dir"])
        .arg(&game_dir)
        .output()
        .unwrap();
    assert!(apply.status.success(), "stderr: {}", String::from_utf8_lossy(&apply.stderr));

    // 4a. in-prefix launcher & game apply cleanly without --game-dir and reject mismatched --game-dir
    let apply_steam = photon_cmd(&home)
        .args(["recipe", "apply", "steam"])
        .output()
        .unwrap();
    assert!(
        apply_steam.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply_steam.stderr)
    );
    let apply_steam_out = String::from_utf8_lossy(&apply_steam.stdout);
    assert!(
        apply_steam_out.contains("next: photon init steam"),
        "stdout: {apply_steam_out}"
    );

    let apply_moncage = photon_cmd(&home)
        .args(["recipe", "apply", "moncage"])
        .output()
        .unwrap();
    assert!(
        apply_moncage.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply_moncage.stderr)
    );
    let validate_moncage = photon_cmd(&home)
        .args(["recipe", "validate", "moncage"])
        .output()
        .unwrap();
    assert!(
        validate_moncage.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&validate_moncage.stderr)
    );
    assert!(String::from_utf8_lossy(&validate_moncage.stdout).contains("valid recipe: id=moncage"));

    let moncage_with_dir = photon_cmd(&home)
        .args(["recipe", "apply", "moncage", "--force", "--game-dir"])
        .arg(&game_dir)
        .output()
        .unwrap();
    assert!(!moncage_with_dir.status.success());
    assert!(
        String::from_utf8_lossy(&moncage_with_dir.stderr).contains("does not accept --game-dir"),
        "stderr: {}",
        String::from_utf8_lossy(&moncage_with_dir.stderr)
    );

    let celeste_no_dir = photon_cmd(&home)
        .args(["recipe", "apply", "celeste64"])
        .output()
        .unwrap();
    assert!(!celeste_no_dir.status.success());
    assert!(
        String::from_utf8_lossy(&celeste_no_dir.stderr).contains("requires --game-dir"),
        "stderr: {}",
        String::from_utf8_lossy(&celeste_no_dir.stderr)
    );

    // 4b. validate by bare <game_id>
    let validate_id = photon_cmd(&home)
        .args(["recipe", "validate", "unigine-heaven"])
        .output()
        .unwrap();
    assert!(
        validate_id.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&validate_id.stderr)
    );
    assert!(String::from_utf8_lossy(&validate_id.stdout).contains("valid recipe: id=unigine-heaven"));

    // 5. list shows unigine-heaven
    let list = photon_cmd(&home).args(["recipe", "list"]).output().unwrap();
    assert!(list.status.success());
    assert!(String::from_utf8_lossy(&list.stdout).contains("unigine-heaven"));

    // 6. register mock engines matching template and run --dry-run BY ID
    let mock_wine = tmp.path().join("sika-src");
    fs::create_dir_all(mock_wine.join("bin")).unwrap();
    fs::create_dir_all(mock_wine.join("lib/wine/x86_64-unix")).unwrap();
    fs::write(mock_wine.join("bin/wine"), b"wine").unwrap();
    fs::write(mock_wine.join("bin/wineserver"), b"srv").unwrap();
    fs::write(
        mock_wine.join("lib/wine/x86_64-unix/winemac.so"),
        b"macdrv_functions macdrv_view_create_metal_view macdrv_view_get_metal_layer macdrv_view_release_metal_view",
    )
    .unwrap();
    assert!(
        photon_cmd(&home)
            .args(["engine", "register", "wine", "--id", "sikarugir-10.0_8", "--path"])
            .arg(&mock_wine)
            .output()
            .unwrap()
            .status
            .success()
    );
    let mock_dxmt = tmp.path().join("dxmt-src");
    fs::create_dir_all(mock_dxmt.join("x86_64-unix")).unwrap();
    fs::create_dir_all(mock_dxmt.join("x86_64-windows")).unwrap();
    fs::write(mock_dxmt.join("x86_64-unix/winemetal.so"), b"so").unwrap();
    fs::write(mock_dxmt.join("x86_64-windows/d3d11.dll"), b"dll").unwrap();
    assert!(
        photon_cmd(&home)
            .args(["engine", "register", "dxmt", "--id", "v0.81", "--path"])
            .arg(&mock_dxmt)
            .output()
            .unwrap()
            .status
            .success()
    );

    let dry = photon_cmd(&home)
        .args(["run", "unigine-heaven", "--dry-run"])
        .output()
        .unwrap();
    assert!(dry.status.success(), "stderr: {}", String::from_utf8_lossy(&dry.stderr));
    let dry_txt = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_txt.contains("Heaven.exe"), "dry_txt: {dry_txt}");
    assert!(
        dry_txt.contains("DXMT_METAL_SHADER_CACHE_PATH="),
        "dry_txt: {dry_txt}"
    );
    assert!(dry_txt.contains("workdir:"), "dry_txt: {dry_txt}");
    assert!(dry_txt.contains("MTL_HUD_ENABLED=1"), "dry_txt: {dry_txt}");
    assert!(!dry_txt.contains("WINEARCH="), "wow64 must omit WINEARCH: {dry_txt}");
    assert!(
        dry_txt
            .lines()
            .find(|l| l.starts_with("env_remove:"))
            .is_some_and(|l| l.contains("WINEARCH")),
        "wow64 must remove inherited WINEARCH: {dry_txt}"
    );
}

#[test]
fn loopback_community_recipes_http_sync_apply_and_tamper_rejection() {
    let repo_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("recipes");
    let index_bytes = fs::read(repo_dir.join("index.toml")).unwrap();
    let heaven_bytes = fs::read(repo_dir.join("benchmarks/unigine-heaven.toml")).unwrap();
    let super_bytes = fs::read(repo_dir.join("benchmarks/unigine-superposition.toml")).unwrap();

    let tamper = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let tamper_c = Arc::clone(&tamper);
    let stop_c = Arc::clone(&stop);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let handle = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            let stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
            let mut reader = BufReader::new(match stream.try_clone() {
                Ok(c) => c,
                Err(_) => continue,
            });
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                    break;
                }
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            let payload: Vec<u8> = match path {
                "/index.toml" => index_bytes.clone(),
                "/benchmarks/unigine-heaven.toml" => heaven_bytes.clone(),
                "/benchmarks/unigine-superposition.toml" => {
                    if tamper_c.load(Ordering::Relaxed) {
                        b"tampered-content".to_vec()
                    } else {
                        super_bytes.clone()
                    }
                }
                _ => {
                    let mut w = stream;
                    let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    continue;
                }
            };
            let mut w = stream;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = w.write_all(hdr.as_bytes());
            let _ = w.write_all(&payload);
            let _ = w.flush();
        }
    });

    struct InlineServerGuard {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }
    impl Drop for InlineServerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
    let _server_guard = InlineServerGuard {
        stop: Arc::clone(&stop),
        handle: Some(handle),
    };

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");

    // 1. sync + apply unigine-heaven succeeds
    let sync = photon_cmd(&home)
        .args(["recipe", "sync", "--source", &base_url, "--no-proxy"])
        .output()
        .unwrap();
    assert!(sync.status.success(), "stderr: {}", String::from_utf8_lossy(&sync.stderr));

    let apply_ok = photon_cmd(&home)
        .args(["recipe", "apply", "unigine-heaven", "--game-dir"])
        .arg(tmp.path().join("heaven"))
        .args(["--no-proxy"])
        .output()
        .unwrap();
    assert!(apply_ok.status.success(), "stderr: {}", String::from_utf8_lossy(&apply_ok.stderr));
    assert!(home.join("config/recipes/unigine-heaven.toml").is_file());

    // 2. tampered template fails with checksum mismatch and writes no local file
    tamper.store(true, Ordering::Relaxed);
    let apply_bad = photon_cmd(&home)
        .args(["recipe", "apply", "unigine-superposition", "--game-dir"])
        .arg(tmp.path().join("super"))
        .args(["--no-proxy"])
        .output()
        .unwrap();
    assert!(!apply_bad.status.success());
    assert!(
        String::from_utf8_lossy(&apply_bad.stderr)
            .to_ascii_lowercase()
            .contains("checksum mismatch")
    );
    assert!(!home.join("config/recipes/unigine-superposition.toml").exists());
}

#[test]
fn d3dmetal_external_import_dry_run_inspect_and_safe_remove() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");

    // Mock Wine engine with DXMT/D3DMetal Metal view support
    let mock_wine = tmp.path().join("sika-src");
    fs::create_dir_all(mock_wine.join("bin")).unwrap();
    fs::create_dir_all(mock_wine.join("lib/wine/x86_64-unix")).unwrap();
    fs::write(mock_wine.join("bin/wine"), b"wine").unwrap();
    fs::write(mock_wine.join("bin/wineserver"), b"srv").unwrap();
    fs::write(
        mock_wine.join("lib/wine/x86_64-unix/winemac.so"),
        b"macdrv_functions macdrv_view_create_metal_view macdrv_view_get_metal_layer macdrv_view_release_metal_view",
    )
    .unwrap();
    assert!(
        photon_cmd(&home)
            .args(["engine", "register", "wine", "--id", "sikarugir-10.0_8", "--path"])
            .arg(&mock_wine)
            .output()
            .unwrap()
            .status
            .success()
    );

    // Mock external GPTK directory (including GPTK 3.0 x86_64-unix/*.so symlinks)
    let gptk = tmp.path().join("mock-gptk");
    fs::create_dir_all(gptk.join("redist/lib/external/D3DMetal.framework")).unwrap();
    fs::write(gptk.join("redist/lib/external/libd3dshared.dylib"), b"dylib").unwrap();
    fs::create_dir_all(gptk.join("redist/lib/wine/x86_64-windows")).unwrap();
    fs::write(gptk.join("redist/lib/wine/x86_64-windows/d3d12.dll"), b"d3d12").unwrap();
    fs::write(gptk.join("redist/lib/wine/x86_64-windows/d3d11.dll"), b"d3d11").unwrap();
    fs::write(gptk.join("redist/lib/wine/x86_64-windows/dxgi.dll"), b"dxgi").unwrap();
    #[cfg(unix)]
    {
        fs::create_dir_all(gptk.join("redist/lib/wine/x86_64-unix")).unwrap();
        for so in ["d3d12.so", "d3d11.so", "dxgi.so"] {
            std::os::unix::fs::symlink(
                "../../external/libd3dshared.dylib",
                gptk.join("redist/lib/wine/x86_64-unix").join(so),
            )
            .unwrap();
        }
    }

    // 1. import d3dmetal
    let imp = photon_cmd(&home)
        .args(["engine", "import", "d3dmetal", "--id", "gptk2", "--path"])
        .arg(&gptk)
        .output()
        .unwrap();
    assert!(imp.status.success(), "stderr: {}", String::from_utf8_lossy(&imp.stderr));
    // Must store ONLY engine.toml
    let entries: Vec<_> = fs::read_dir(home.join("data/engines/d3dmetal/gptk2"))
        .unwrap()
        .filter_map(std::result::Result::ok)
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].file_name(), "engine.toml");

    // 2. list, inspect, doctor
    let list = photon_cmd(&home).args(["engine", "list"]).output().unwrap();
    assert!(list.status.success());
    let list_txt = String::from_utf8_lossy(&list.stdout);
    assert!(list_txt.contains("d3dmetal"));
    assert!(list_txt.contains("gptk2"));
    assert!(list_txt.contains("mounted"));

    let inspect = photon_cmd(&home)
        .args(["engine", "inspect", "d3dmetal", "gptk2"])
        .output()
        .unwrap();
    assert!(inspect.status.success());
    assert!(String::from_utf8_lossy(&inspect.stdout).contains("kind:     d3dmetal"));

    let doctor = photon_cmd(&home).arg("doctor").output().unwrap();
    assert!(doctor.status.success());
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("1 d3dmetal registered and verified"));

    // 3. recipe validate + run --dry-run
    let recipe_path = tmp.path().join("d3dmetal.toml");
    fs::write(
        &recipe_path,
        r#"
schema_version = 1
[game]
id = "gptk-game"
exe = "game.exe"
[engine]
wine = "sikarugir-10.0_8"
sync = "auto"
[graphics]
backend = "d3dmetal"
version = "gptk2"
hud = true
[prefix]
arch = "win64"
mode = "exclusive"
headless_safe = true
"#,
    )
    .unwrap();
    assert!(
        photon_cmd(&home)
            .args(["recipe", "validate"])
            .arg(&recipe_path)
            .output()
            .unwrap()
            .status
            .success()
    );

    let dry = photon_cmd(&home)
        .args(["run"])
        .arg(&recipe_path)
        .arg("--dry-run")
        .output()
        .unwrap();
    assert!(dry.status.success(), "stderr: {}", String::from_utf8_lossy(&dry.stderr));
    let dry_txt = String::from_utf8_lossy(&dry.stdout);
    let expected_ext = format!(
        "DYLD_FALLBACK_LIBRARY_PATH={}:/usr/lib",
        gptk.join("redist/lib/external").display()
    );
    assert!(
        dry_txt.contains(&expected_ext),
        "expected {expected_ext} in:\n{dry_txt}"
    );
    assert!(dry_txt.contains("d3d11=n,b"));
    assert!(dry_txt.contains("d3d12=n,b"));
    assert!(dry_txt.contains("dxgi=n,b"));
    assert!(dry_txt.contains("MTL_HUD_ENABLED=1"));

    // 3b. User DYLD_FALLBACK_LIBRARY_PATH with duplicate & trailing-slash /usr/lib/ merges cleanly
    let merged_recipe = tmp.path().join("d3dmetal-dyld.toml");
    fs::write(
        &merged_recipe,
        format!(
            "schema_version = 1\n\
             [game]\n\
             id = \"gptk-dyld\"\n\
             exe = \"game.exe\"\n\
             [engine]\n\
             wine = \"sikarugir-10.0_8\"\n\
             sync = \"auto\"\n\
             [graphics]\n\
             backend = \"d3dmetal\"\n\
             version = \"gptk2\"\n\
             hud = false\n\
             [env]\n\
             DYLD_FALLBACK_LIBRARY_PATH = \"/custom/lib/:/usr/lib/:{}/:/custom/lib\"\n",
            gptk.join("redist/lib/external").display()
        ),
    )
    .unwrap();
    let dry_merged = photon_cmd(&home)
        .args(["run"])
        .arg(&merged_recipe)
        .arg("--dry-run")
        .output()
        .unwrap();
    assert!(
        dry_merged.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_merged.stderr)
    );
    let merged_txt = String::from_utf8_lossy(&dry_merged.stdout);
    let expected_merged = format!(
        "DYLD_FALLBACK_LIBRARY_PATH={}:/custom/lib:/usr/lib",
        gptk.join("redist/lib/external").display()
    );
    assert!(
        merged_txt.lines().any(|l| l.trim() == expected_merged),
        "expected line `{expected_merged}` in:\n{merged_txt}"
    );

    // 4. engine rm refused while in use, succeeds with --force (without touching external gptk!)
    let pfx_dir = home.join("data/prefixes/gptk-game");
    fs::create_dir_all(pfx_dir.join("pfx")).unwrap();
    fs::write(
        pfx_dir.join("prefix.toml"),
        "game_id = \"gptk-game\"\nwine_id = \"sikarugir-10.0_8\"\nbackend = \"d3dmetal\"\nbackend_version = \"gptk2\"\narch = \"win64\"\nheadless_safe = true\n",
    )
    .unwrap();
    let rm_refused = photon_cmd(&home)
        .args(["engine", "rm", "d3dmetal", "gptk2"])
        .output()
        .unwrap();
    assert!(!rm_refused.status.success());
    assert!(String::from_utf8_lossy(&rm_refused.stderr).contains("in use"));

    let rm_force = photon_cmd(&home)
        .args(["engine", "rm", "d3dmetal", "gptk2", "--force"])
        .output()
        .unwrap();
    assert!(rm_force.status.success());
    assert!(!home.join("data/engines/d3dmetal/gptk2").exists());
    // External GPTK directory MUST remain completely untouched!
    assert!(gptk.join("redist/lib/external/libd3dshared.dylib").is_file());

    // 5. Re-import, remove external directory, confirm `photon run --dry-run` fails cleanly
    assert!(
        photon_cmd(&home)
            .args(["engine", "import", "d3dmetal", "--id", "gptk-gone", "--path"])
            .arg(&gptk)
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::remove_dir_all(&gptk).unwrap();
    let gone_recipe = tmp.path().join("d3dmetal-gone.toml");
    fs::write(
        &gone_recipe,
        r#"
schema_version = 1
[game]
id = "gptk-gone-game"
exe = "game.exe"
[engine]
wine = "sikarugir-10.0_8"
sync = "auto"
[graphics]
backend = "d3dmetal"
version = "gptk-gone"
hud = false
"#,
    )
    .unwrap();
    let unmounted_dry = photon_cmd(&home)
        .args(["run"])
        .arg(&gone_recipe)
        .arg("--dry-run")
        .output()
        .unwrap();
    assert!(!unmounted_dry.status.success());
    assert!(
        String::from_utf8_lossy(&unmounted_dry.stderr)
            .to_ascii_lowercase()
            .contains("unmounted"),
        "stderr: {}",
        String::from_utf8_lossy(&unmounted_dry.stderr)
    );
}

#[test]
fn cli_init_from_prefix_snapshot_clones_recreates_and_preserves_target_snapshots() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");

    let mock_wine = tmp.path().join("mock-wine-src");
    fs::create_dir_all(mock_wine.join("bin")).unwrap();
    fs::write(mock_wine.join("bin/wine"), b"wine").unwrap();
    fs::write(mock_wine.join("bin/wineserver"), b"srv").unwrap();
    let reg = photon_cmd(&home)
        .args(["engine", "register", "wine", "--id", "mock-wine", "--path"])
        .arg(&mock_wine)
        .output()
        .unwrap();
    assert!(
        reg.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&reg.stderr)
    );

    let src_dir = home.join("data/prefixes/steam");
    let src_pfx = src_dir.join("pfx");
    let steam_file = src_pfx.join("drive_c/Program Files (x86)/Steam/steam.exe");
    fs::create_dir_all(steam_file.parent().unwrap()).unwrap();
    fs::write(&steam_file, b"steam-from-snapshot").unwrap();
    fs::write(
        src_dir.join("prefix.toml"),
        "game_id = \"steam\"\nwine_id = \"mock-wine\"\nbackend = \"builtin\"\narch = \"win64\"\nheadless_safe = true\n",
    )
    .unwrap();

    let snap_out = photon_cmd(&home)
        .args(["prefix", "snapshot", "create", "steam", "--name", "installed"])
        .output()
        .unwrap();
    assert!(
        snap_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&snap_out.stderr)
    );
    fs::write(&steam_file, b"live-source-changed").unwrap();

    let recipe_path = tmp.path().join("target.toml");
    fs::write(
        &recipe_path,
        r#"
schema_version = 1
[game]
id = "target"
exe = "game.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[prefix]
arch = "win64"
mode = "exclusive"
headless_safe = true
"#,
    )
    .unwrap();

    let target_dir = home.join("data/prefixes/target");
    let target_file = target_dir.join("pfx/drive_c/Program Files (x86)/Steam/steam.exe");

    let init_out = photon_cmd(&home)
        .args(["init"])
        .arg(&recipe_path)
        .args(["--from-prefix", "steam:installed", "--skip-deps"])
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert_eq!(fs::read(&target_file).unwrap(), b"steam-from-snapshot");
    assert_eq!(fs::read(&steam_file).unwrap(), b"live-source-changed");
    let snap_file = home.join(
        "data/prefixes/steam/snapshots/installed/pfx/drive_c/Program Files (x86)/Steam/steam.exe",
    );
    assert_eq!(fs::read(&snap_file).unwrap(), b"steam-from-snapshot");

    fs::write(target_dir.join("pfx/target-marker.txt"), b"target-only").unwrap();
    let target_snap = photon_cmd(&home)
        .args(["prefix", "snapshot", "create", "target", "--name", "keep-me"])
        .output()
        .unwrap();
    assert!(
        target_snap.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&target_snap.stderr)
    );
    let target_snap_manifest = target_dir.join("snapshots/keep-me/snapshot.toml");
    assert!(target_snap_manifest.is_file());

    let fail_out = photon_cmd(&home)
        .args(["init"])
        .arg(&recipe_path)
        .args(["--from-prefix", "steam:installed", "--skip-deps"])
        .output()
        .unwrap();
    assert!(!fail_out.status.success());
    let fail_err = String::from_utf8_lossy(&fail_out.stderr);
    assert!(fail_err.contains("already exists"), "stderr: {fail_err}");
    assert!(fail_err.contains("--recreate"), "stderr: {fail_err}");
    assert!(target_dir.join("pfx/target-marker.txt").is_file());

    let recreate = photon_cmd(&home)
        .args(["init"])
        .arg(&recipe_path)
        .args(["--from-prefix", "steam:installed", "--skip-deps", "--recreate"])
        .output()
        .unwrap();
    assert!(
        recreate.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&recreate.stderr)
    );
    assert_eq!(fs::read(&target_file).unwrap(), b"steam-from-snapshot");
    assert!(!target_dir.join("pfx/target-marker.txt").exists());
    assert!(
        target_snap_manifest.is_file(),
        "target snapshots must survive --recreate"
    );
    let target_snap_file = target_dir.join("snapshots/keep-me/pfx/target-marker.txt");
    assert_eq!(fs::read(&target_snap_file).unwrap(), b"target-only");
    assert_eq!(fs::read(&steam_file).unwrap(), b"live-source-changed");
    assert_eq!(fs::read(&snap_file).unwrap(), b"steam-from-snapshot");
}

#[test]
fn cli_lists_and_shows_help_for_tui_command() {
    let tmp = TempDir::new().unwrap();
    let root_help = photon_cmd(tmp.path()).arg("--help").output().unwrap();
    assert!(root_help.status.success());
    assert!(String::from_utf8_lossy(&root_help.stdout).contains("tui"));

    let tui_help = photon_cmd(tmp.path()).args(["tui", "--help"]).output().unwrap();
    assert!(tui_help.status.success());
    assert!(String::from_utf8_lossy(&tui_help.stdout).contains("interactive terminal UI"));

    let init_help = photon_cmd(tmp.path()).args(["init", "--help"]).output().unwrap();
    assert!(init_help.status.success());
    assert!(String::from_utf8_lossy(&init_help.stdout).contains("--recreate"));

    let install_help = photon_cmd(tmp.path())
        .args(["engine", "install", "--help"])
        .output()
        .unwrap();
    assert!(install_help.status.success());
    assert!(String::from_utf8_lossy(&install_help.stdout).contains("1..=16"));

    // Missing recipe ID prints clear hint referencing config/recipes/<id>.toml
    let missing = photon_cmd(tmp.path())
        .args(["recipe", "validate", "no-such-game"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("no-such-game.toml"),
        "stderr: {}",
        String::from_utf8_lossy(&missing.stderr)
    );

    // Passing a community recipe template to `recipe validate` gives a helpful hint
    let tmpl_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("recipes/benchmarks/unigine-heaven.toml");
    let bad_val = photon_cmd(tmp.path())
        .args(["recipe", "validate"])
        .arg(&tmpl_path)
        .output()
        .unwrap();
    assert!(!bad_val.status.success());
    assert!(
        String::from_utf8_lossy(&bad_val.stderr).contains("community recipe template"),
        "stderr: {}",
        String::from_utf8_lossy(&bad_val.stderr)
    );
}

#[test]
fn cli_run_detach_flag_help_and_dry_run_validation() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("photon-home");

    let run_help = photon_cmd(&home).args(["run", "--help"]).output().unwrap();
    assert!(run_help.status.success());
    let run_help_txt = String::from_utf8_lossy(&run_help.stdout);
    assert!(run_help_txt.contains("--detach"), "stdout: {run_help_txt}");

    // Register a mock builtin-compatible Wine engine
    let mock_wine = tmp.path().join("mock-wine-src");
    fs::create_dir_all(mock_wine.join("bin")).unwrap();
    fs::write(mock_wine.join("bin/wine"), b"wine").unwrap();
    fs::write(mock_wine.join("bin/wineserver"), b"srv").unwrap();
    assert!(
        photon_cmd(&home)
            .args(["engine", "register", "wine", "--id", "mock-wine", "--path"])
            .arg(&mock_wine)
            .output()
            .unwrap()
            .status
            .success()
    );

    let excl_recipe = tmp.path().join("exclusive.toml");
    fs::write(
        &excl_recipe,
        r#"
schema_version = 1
[game]
id = "excl-demo"
exe = "demo.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[prefix]
mode = "exclusive"
"#,
    )
    .unwrap();

    let excl_out = photon_cmd(&home)
        .args(["run"])
        .arg(&excl_recipe)
        .args(["--detach", "--dry-run"])
        .output()
        .unwrap();
    assert!(!excl_out.status.success());
    let excl_err = String::from_utf8_lossy(&excl_out.stderr);
    assert!(
        excl_err.contains("--detach") && excl_err.contains("shared"),
        "stderr: {excl_err}"
    );

    let shared_recipe = tmp.path().join("shared.toml");
    fs::write(
        &shared_recipe,
        r#"
schema_version = 1
[game]
id = "shared-demo"
exe = "steam.exe"
[engine]
wine = "mock-wine"
[graphics]
backend = "builtin"
[prefix]
mode = "shared"
"#,
    )
    .unwrap();

    let shared_out = photon_cmd(&home)
        .args(["run"])
        .arg(&shared_recipe)
        .args(["--detach", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        shared_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&shared_out.stderr)
    );
    let shared_stdout = String::from_utf8_lossy(&shared_out.stdout);
    assert!(
        shared_stdout.contains("prefix_mode:   shared\n"),
        "stdout: {shared_stdout}"
    );
    assert!(
        shared_stdout.contains("prefix_wait:   process\n"),
        "stdout: {shared_stdout}"
    );
}
