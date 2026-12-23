use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::engine::catalog::find_catalog_entry;
use crate::engine::{
    EngineKind, read_toml_file, register_dxmt_with_sha256, register_wine_with_sha256,
    remove_dir_force, unique_staging_path, validate_engine_id, write_toml_file,
};
use crate::error::{PhotonError, Result};
use crate::paths::PhotonPaths;

pub const DEFAULT_WORKERS: usize = 4;
pub const DEFAULT_CHUNK_SIZE: u64 = 8 * 1024 * 1024;
pub const DEFAULT_MAX_RETRIES: usize = 8;
const CHUNK_META_FILE: &str = ".chunk-meta.toml";

#[derive(Debug, Clone)]
pub struct DownloadConfig {
    pub url: String,
    pub dest: PathBuf,
    pub expected_sha256: Option<String>,
    pub expected_size: Option<u64>,
    pub workers: usize,
    pub chunk_size: u64,
    pub max_retries: usize,
    pub use_proxy: bool,
}

impl DownloadConfig {
    pub fn new(url: String, dest: PathBuf) -> Self {
        Self {
            url,
            dest,
            expected_sha256: None,
            expected_size: None,
            workers: DEFAULT_WORKERS,
            chunk_size: DEFAULT_CHUNK_SIZE,
            max_retries: DEFAULT_MAX_RETRIES,
            use_proxy: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOutcome {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    pub reused_cache: bool,
    pub used_chunked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallSummary {
    pub kind: EngineKind,
    pub id: String,
    pub version: String,
    pub sha256: String,
    pub archive_path: PathBuf,
    pub reused_cache: bool,
    pub used_chunked: bool,
}

#[derive(Debug, Clone, Copy)]
struct RemoteProbe {
    total_size: Option<u64>,
    accepts_ranges: bool,
}

#[derive(Debug, Clone, Copy)]
struct ChunkSpec {
    index: usize,
    start: u64,
    end: u64,
}

impl ChunkSpec {
    fn expected_len(self) -> u64 {
        self.end - self.start + 1
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct ChunkMeta {
    url: String,
    total_size: u64,
    chunk_size: u64,
    expected_sha256: Option<String>,
}

fn to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn compute_file_sha256(path: &Path) -> Result<String> {
    let file = File::open(path).map_err(|source| PhotonError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|source| PhotonError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex_lower(&hasher.finalize()))
}

fn build_agent(use_proxy: bool) -> ureq::Agent {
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
    builder.build().into()
}

fn is_retryable_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParsedContentRange {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
}

pub(crate) fn parse_content_range_header(header_val: &str) -> Option<ParsedContentRange> {
    let spec = header_val.trim().strip_prefix("bytes ")?;
    let (range_part, total_str) = spec.split_once('/')?;
    let (start_s, end_s) = range_part.trim().split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if start > end {
        return None;
    }
    let total_str = total_str.trim();
    let total = if total_str == "*" {
        None
    } else {
        Some(total_str.parse::<u64>().ok()?)
    };
    Some(ParsedContentRange { start, end, total })
}

fn probe_remote(agent: &ureq::Agent, url: &str) -> RemoteProbe {
    let mut total_size = None;
    let mut accepts_ranges = false;
    let mut explicit_no_range = false;

    if let Ok(resp) = agent.head(url).call() {
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            total_size = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            if let Some(ar) = resp
                .headers()
                .get("accept-ranges")
                .and_then(|v| v.to_str().ok())
            {
                let ar = ar.trim();
                if ar.eq_ignore_ascii_case("bytes") {
                    accepts_ranges = true;
                } else if ar.eq_ignore_ascii_case("none") {
                    explicit_no_range = true;
                }
            }
            if total_size.is_some() && (accepts_ranges || explicit_no_range) {
                return RemoteProbe {
                    total_size,
                    accepts_ranges,
                };
            }
        }
    }

    // Fallback probe: GET bytes=0-0 (skipped when HEAD already reported Accept-Ranges: none + Content-Length).
    if let Ok(resp) = agent.get(url).header("Range", "bytes=0-0").call() {
        let status = resp.status().as_u16();
        if status == 206 {
            accepts_ranges = true;
            if let Some(cr) = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range_header)
                && let Some(total) = cr.total
            {
                total_size = Some(total);
            }
        } else if status == 200 && total_size.is_none() {
            total_size = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
        }
    }

    RemoteProbe {
        total_size,
        accepts_ranges,
    }
}

fn verify_sha256_and_size(
    actual_sha256: &str,
    actual_bytes: u64,
    expected_sha256: Option<&str>,
    expected_size: Option<u64>,
    url: &str,
) -> Result<()> {
    if let Some(exp_size) = expected_size
        && actual_bytes != exp_size
    {
        return Err(PhotonError::DownloadFailed {
            url: url.to_string(),
            details: format!("size mismatch: expected {exp_size} bytes, got {actual_bytes} bytes"),
        });
    }
    if let Some(exp_hash) = expected_sha256 {
        let exp = exp_hash.trim().to_ascii_lowercase();
        if !actual_sha256.eq_ignore_ascii_case(&exp) {
            return Err(PhotonError::ChecksumMismatch {
                expected: exp,
                actual: actual_sha256.to_string(),
            });
        }
    }
    Ok(())
}

fn maybe_print_progress(
    last_print: &Arc<Mutex<Instant>>,
    downloaded: &AtomicU64,
    total: Option<u64>,
) {
    let Ok(mut last) = last_print.try_lock() else {
        return;
    };
    if last.elapsed() < Duration::from_millis(500) {
        return;
    }
    *last = Instant::now();
    let have = downloaded.load(Ordering::Relaxed);
    if let Some(t) = total
        && t > 0
    {
        let pct = (have as f64 / t as f64) * 100.0;
        let _ = writeln!(io::stderr(), "downloading: {have}/{t} bytes ({pct:.1}%)");
    } else {
        let _ = writeln!(io::stderr(), "downloading: {have} bytes");
    }
}

fn validate_chunk_content_range(
    header: Option<&str>,
    expected_start: u64,
    expected_end: u64,
    expected_total: u64,
) -> std::result::Result<u64, String> {
    let raw = header.ok_or_else(|| "missing Content-Range header on HTTP 206".to_string())?;
    let parsed = parse_content_range_header(raw)
        .ok_or_else(|| format!("malformed Content-Range header '{raw}'"))?;
    if parsed.start != expected_start {
        return Err(format!(
            "Content-Range start mismatch: expected {expected_start}, got {}",
            parsed.start
        ));
    }
    if parsed.end < expected_start || parsed.end > expected_end {
        return Err(format!(
            "Content-Range end out of bounds: expected {expected_start}..={expected_end}, got {}",
            parsed.end
        ));
    }
    if let Some(total) = parsed.total
        && total != expected_total
    {
        return Err(format!(
            "Content-Range total mismatch: expected {expected_total}, got {total}"
        ));
    }
    Ok(parsed.end)
}

struct ChunkContext<'a> {
    agent: &'a ureq::Agent,
    url: &'a str,
    chunks_dir: &'a Path,
    max_retries: usize,
    total_size: u64,
    downloaded: &'a AtomicU64,
    abort: &'a AtomicBool,
    last_print: &'a Arc<Mutex<Instant>>,
}

fn download_chunk_with_resume(ctx: &ChunkContext<'_>, spec: ChunkSpec) -> Result<()> {
    let ChunkContext {
        agent,
        url,
        chunks_dir,
        max_retries,
        total_size,
        downloaded,
        abort,
        last_print,
    } = *ctx;

    let part_final = chunks_dir.join(format!("part_{:04}", spec.index));
    let part_tmp = chunks_dir.join(format!("part_{:04}.tmp", spec.index));
    let expected_len = spec.expected_len();

    if part_final.is_file()
        && fs::metadata(&part_final).map(|m| m.len()).unwrap_or(0) == expected_len
    {
        downloaded.fetch_add(expected_len, Ordering::Relaxed);
        return Ok(());
    }

    let mut have = if part_tmp.is_file() {
        let len = fs::metadata(&part_tmp).map(|m| m.len()).unwrap_or(0);
        if len > expected_len {
            let _ = fs::remove_file(&part_tmp);
            0
        } else {
            downloaded.fetch_add(len, Ordering::Relaxed);
            len
        }
    } else {
        0
    };

    let mut attempt = 0usize;
    while have < expected_len {
        if abort.load(Ordering::Relaxed) {
            return Err(PhotonError::DownloadFailed {
                url: url.to_string(),
                details: "aborted due to failure in another download worker".to_string(),
            });
        }

        let range_start = spec.start + have;
        let range_header = format!("bytes={range_start}-{}", spec.end);

        let resp_res = agent.get(url).header("Range", &range_header).call();
        let resp = match resp_res {
            Ok(r) => r,
            Err(err) => {
                attempt += 1;
                if attempt > max_retries {
                    return Err(PhotonError::DownloadFailed {
                        url: url.to_string(),
                        details: format!(
                            "chunk {} failed after {max_retries} retries: {err}",
                            spec.index
                        ),
                    });
                }
                thread::sleep(Duration::from_millis((attempt as u64).min(5) * 150));
                continue;
            }
        };

        let status = resp.status().as_u16();
        if is_retryable_status(status) {
            attempt += 1;
            if attempt > max_retries {
                return Err(PhotonError::DownloadFailed {
                    url: url.to_string(),
                    details: format!(
                        "chunk {} received HTTP {status} after {max_retries} retries",
                        spec.index
                    ),
                });
            }
            thread::sleep(Duration::from_millis((attempt as u64).min(5) * 200));
            continue;
        }
        if status != 206 {
            return Err(PhotonError::DownloadFailed {
                url: url.to_string(),
                details: format!(
                    "chunk {} expected HTTP 206 Partial Content for {range_header}, got HTTP {status}",
                    spec.index
                ),
            });
        }

        let cr_header = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok());
        let response_end = match validate_chunk_content_range(
            cr_header,
            range_start,
            spec.end,
            total_size,
        ) {
            Ok(end) => end,
            Err(reason) => {
                return Err(PhotonError::DownloadFailed {
                    url: url.to_string(),
                    details: format!("chunk {} invalid partial response: {reason}", spec.index),
                });
            }
        };
        let target_have = response_end - spec.start + 1;

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part_tmp)
            .map_err(|source| PhotonError::Io {
                path: part_tmp.clone(),
                source,
            })?;

        let mut reader = resp.into_body().into_reader();
        let mut buf = [0u8; 64 * 1024];
        let mut read_err: Option<String> = None;

        while have < target_have {
            if abort.load(Ordering::Relaxed) {
                return Err(PhotonError::DownloadFailed {
                    url: url.to_string(),
                    details: "aborted due to failure in another download worker".to_string(),
                });
            }
            let remaining = (target_have - have) as usize;
            let to_read = remaining.min(buf.len());
            match reader.read(&mut buf[..to_read]) {
                Ok(0) => {
                    read_err = Some("unexpected EOF before chunk completed".to_string());
                    break;
                }
                Ok(n) => {
                    file.write_all(&buf[..n]).map_err(|source| PhotonError::Io {
                        path: part_tmp.clone(),
                        source,
                    })?;
                    have += n as u64;
                    downloaded.fetch_add(n as u64, Ordering::Relaxed);
                    maybe_print_progress(last_print, downloaded, Some(total_size));
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    read_err = Some(e.to_string());
                    break;
                }
            }
        }
        let _ = file.flush();

        if let Some(msg) = read_err {
            attempt += 1;
            if attempt > max_retries {
                return Err(PhotonError::DownloadFailed {
                    url: url.to_string(),
                    details: format!(
                        "chunk {} failed after {max_retries} retries: {msg}",
                        spec.index
                    ),
                });
            }
            thread::sleep(Duration::from_millis((attempt as u64).min(5) * 150));
        }
        // If `read_err.is_none()` and `have == target_have < expected_len`, the server
        // legitimately returned a shorter HTTP 206 slice; loop advances cleanly without
        // burning a retry attempt.
    }

    fs::rename(&part_tmp, &part_final).map_err(|source| PhotonError::Io {
        path: part_final,
        source,
    })?;
    Ok(())
}

fn prepare_chunks_dir(chunks_dir: &Path, expected: &ChunkMeta) -> Result<()> {
    let meta_path = chunks_dir.join(CHUNK_META_FILE);
    if fs::symlink_metadata(chunks_dir).is_ok() {
        let valid = meta_path.is_file()
            && read_toml_file::<ChunkMeta>(&meta_path)
                .map(|existing| &existing == expected)
                .unwrap_or(false);
        if !valid {
            warn!(path = %chunks_dir.display(), "chunk metadata mismatch; wiping stale partial chunks");
            remove_dir_force(chunks_dir)?;
        }
    }

    fs::create_dir_all(chunks_dir).map_err(|source| PhotonError::Io {
        path: chunks_dir.to_path_buf(),
        source,
    })?;
    write_toml_file(&meta_path, expected)
}

fn build_chunk_specs(total_size: u64, chunk_size: u64) -> VecDeque<ChunkSpec> {
    let safe_chunk = chunk_size.max(1);
    let mut specs = VecDeque::new();
    let mut start = 0u64;
    let mut index = 0usize;
    while start < total_size {
        let span = (total_size - start).min(safe_chunk);
        let end = start + span - 1;
        specs.push_back(ChunkSpec { index, start, end });
        start += span;
        index += 1;
    }
    specs
}

fn download_chunked(
    agent: &ureq::Agent,
    cfg: &DownloadConfig,
    total_size: u64,
    workers: usize,
) -> Result<DownloadOutcome> {
    let parent = cfg.dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| PhotonError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let chunk_size = cfg.chunk_size.max(1);
    let chunks_dir = parent.join(format!(
        "{}.chunks",
        cfg.dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
    ));
    let expected_meta = ChunkMeta {
        url: cfg.url.clone(),
        total_size,
        chunk_size,
        expected_sha256: cfg
            .expected_sha256
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase()),
    };
    prepare_chunks_dir(&chunks_dir, &expected_meta)?;

    let specs = build_chunk_specs(total_size, chunk_size);
    let chunk_count = specs.len();
    let worker_count = workers.min(chunk_count).max(1);

    let queue = Mutex::new(specs);
    let first_err: Mutex<Option<PhotonError>> = Mutex::new(None);
    let downloaded = AtomicU64::new(0);
    let abort = AtomicBool::new(false);
    let last_print = Arc::new(Mutex::new(Instant::now()));

    let ctx = ChunkContext {
        agent,
        url: &cfg.url,
        chunks_dir: chunks_dir.as_path(),
        max_retries: cfg.max_retries,
        total_size,
        downloaded: &downloaded,
        abort: &abort,
        last_print: &last_print,
    };

    thread::scope(|scope| {
        for _ in 0..worker_count {
            let q = &queue;
            let err_slot = &first_err;
            let ctx_ref = &ctx;
            scope.spawn(move || {
                loop {
                    let next = match q.lock() {
                        Ok(mut g) => g.pop_front(),
                        Err(_) => {
                            ctx_ref.abort.store(true, Ordering::Relaxed);
                            if let Ok(mut slot) = err_slot.lock()
                                && slot.is_none()
                            {
                                *slot = Some(PhotonError::DownloadFailed {
                                    url: ctx_ref.url.to_string(),
                                    details: "internal download queue mutex poisoned".to_string(),
                                });
                            }
                            break;
                        }
                    };
                    let Some(spec) = next else {
                        break;
                    };
                    if let Err(err) = download_chunk_with_resume(ctx_ref, spec) {
                        ctx_ref.abort.store(true, Ordering::Relaxed);
                        if let Ok(mut slot) = err_slot.lock()
                            && slot.is_none()
                        {
                            *slot = Some(err);
                        }
                        break;
                    }
                }
            });
        }
    });

    if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(err);
    }

    let staging_new = unique_staging_path(
        parent,
        cfg.dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download"),
    );
    let mut out = File::create(&staging_new).map_err(|source| PhotonError::Io {
        path: staging_new.clone(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut total_written = 0u64;
    let mut buf = [0u8; 64 * 1024];

    let assemble_res = (|| -> Result<()> {
        for i in 0..chunk_count {
            let part_path = chunks_dir.join(format!("part_{i:04}"));
            let mut part = File::open(&part_path).map_err(|source| PhotonError::Io {
                path: part_path.clone(),
                source,
            })?;
            loop {
                let n = part.read(&mut buf).map_err(|source| PhotonError::Io {
                    path: part_path.clone(),
                    source,
                })?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|source| PhotonError::Io {
                    path: staging_new.clone(),
                    source,
                })?;
                hasher.update(&buf[..n]);
                total_written += n as u64;
            }
        }
        out.flush().map_err(|source| PhotonError::Io {
            path: staging_new.clone(),
            source,
        })?;
        Ok(())
    })();

    if let Err(err) = assemble_res {
        let _ = fs::remove_file(&staging_new);
        return Err(err);
    }

    let sha256 = to_hex_lower(&hasher.finalize());
    if let Err(err) = verify_sha256_and_size(
        &sha256,
        total_written,
        cfg.expected_sha256.as_deref(),
        cfg.expected_size.or(Some(total_size)),
        &cfg.url,
    ) {
        let _ = fs::remove_file(&staging_new);
        let _ = remove_dir_force(&chunks_dir);
        return Err(err);
    }

    fs::rename(&staging_new, &cfg.dest).map_err(|source| {
        let _ = fs::remove_file(&staging_new);
        PhotonError::Io {
            path: cfg.dest.clone(),
            source,
        }
    })?;
    let _ = remove_dir_force(&chunks_dir);

    Ok(DownloadOutcome {
        path: cfg.dest.clone(),
        bytes: total_written,
        sha256,
        reused_cache: false,
        used_chunked: true,
    })
}

fn download_single_stream(
    agent: &ureq::Agent,
    cfg: &DownloadConfig,
    accepts_ranges: bool,
    expected_total: Option<u64>,
) -> Result<DownloadOutcome> {
    let parent = cfg.dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| PhotonError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let tmp_path = unique_staging_path(
        parent,
        cfg.dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download"),
    );

    let size_cap = cfg.expected_size.or(expected_total);
    let mut have = 0u64;
    let mut attempt = 0usize;
    let downloaded = AtomicU64::new(0);
    let last_print = Arc::new(Mutex::new(Instant::now()));

    loop {
        let requested_start = if accepts_ranges && have > 0 { have } else { 0 };
        let req = if requested_start > 0 {
            agent
                .get(&cfg.url)
                .header("Range", format!("bytes={requested_start}-"))
        } else {
            have = 0;
            agent.get(&cfg.url)
        };

        let resp = match req.call() {
            Ok(r) => r,
            Err(err) => {
                attempt += 1;
                if attempt > cfg.max_retries {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(PhotonError::DownloadFailed {
                        url: cfg.url.clone(),
                        details: format!("request failed after {} retries: {err}", cfg.max_retries),
                    });
                }
                thread::sleep(Duration::from_millis((attempt as u64).min(5) * 150));
                continue;
            }
        };

        let status = resp.status().as_u16();
        if is_retryable_status(status) {
            attempt += 1;
            if attempt > cfg.max_retries {
                let _ = fs::remove_file(&tmp_path);
                return Err(PhotonError::DownloadFailed {
                    url: cfg.url.clone(),
                    details: format!(
                        "received HTTP {status} after {} retries",
                        cfg.max_retries
                    ),
                });
            }
            thread::sleep(Duration::from_millis((attempt as u64).min(5) * 200));
            continue;
        }
        if status != 200 && status != 206 {
            let _ = fs::remove_file(&tmp_path);
            return Err(PhotonError::DownloadFailed {
                url: cfg.url.clone(),
                details: format!("unexpected HTTP status {status}"),
            });
        }

        if status == 206 {
            let cr_header = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok());
            let parsed = cr_header.and_then(parse_content_range_header);
            match parsed {
                Some(cr) if cr.start == requested_start => {
                    if let (Some(exp), Some(actual_total)) = (size_cap, cr.total)
                        && actual_total != exp
                    {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(PhotonError::DownloadFailed {
                            url: cfg.url.clone(),
                            details: format!(
                                "Content-Range total mismatch: expected {exp}, got {actual_total}"
                            ),
                        });
                    }
                }
                _ => {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(PhotonError::DownloadFailed {
                        url: cfg.url.clone(),
                        details: format!(
                            "invalid Content-Range '{}' for start={requested_start}",
                            cr_header.unwrap_or("(missing)")
                        ),
                    });
                }
            }
        } else if status == 200 && have > 0 {
            have = 0;
        }

        let mut file = if status == 206 && requested_start > 0 {
            OpenOptions::new().create(true).append(true).open(&tmp_path)
        } else {
            File::create(&tmp_path)
        }
        .map_err(|source| PhotonError::Io {
            path: tmp_path.clone(),
            source,
        })?;

        let mut reader = resp.into_body().into_reader();
        let mut buf = [0u8; 64 * 1024];
        let mut stream_err = None;

        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    if let Some(cap) = size_cap
                        && have < cap
                    {
                        stream_err = Some(format!(
                            "premature EOF: got {have} of {cap} bytes"
                        ));
                    }
                    break;
                }
                Ok(n) => {
                    let next_total = have.saturating_add(n as u64);
                    if let Some(cap) = size_cap
                        && next_total > cap
                    {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(PhotonError::DownloadFailed {
                            url: cfg.url.clone(),
                            details: format!(
                                "response exceeded expected size cap of {cap} bytes"
                            ),
                        });
                    }
                    file.write_all(&buf[..n]).map_err(|source| PhotonError::Io {
                        path: tmp_path.clone(),
                        source,
                    })?;
                    have = next_total;
                    downloaded.store(have, Ordering::Relaxed);
                    maybe_print_progress(&last_print, &downloaded, size_cap);
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    stream_err = Some(e.to_string());
                    break;
                }
            }
        }
        let _ = file.flush();

        if let Some(msg) = stream_err {
            attempt += 1;
            if attempt > cfg.max_retries {
                let _ = fs::remove_file(&tmp_path);
                return Err(PhotonError::DownloadFailed {
                    url: cfg.url.clone(),
                    details: format!("stream failed after {} retries: {msg}", cfg.max_retries),
                });
            }
            thread::sleep(Duration::from_millis((attempt as u64).min(5) * 150));
            continue;
        }

        break;
    }

    let sha256 = match compute_file_sha256(&tmp_path) {
        Ok(h) => h,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if let Err(err) = verify_sha256_and_size(
        &sha256,
        have,
        cfg.expected_sha256.as_deref(),
        cfg.expected_size.or(size_cap),
        &cfg.url,
    ) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    fs::rename(&tmp_path, &cfg.dest).map_err(|source| {
        let _ = fs::remove_file(&tmp_path);
        PhotonError::Io {
            path: cfg.dest.clone(),
            source,
        }
    })?;

    Ok(DownloadOutcome {
        path: cfg.dest.clone(),
        bytes: have,
        sha256,
        reused_cache: false,
        used_chunked: false,
    })
}

pub fn download_file(cfg: &DownloadConfig) -> Result<DownloadOutcome> {
    if fs::symlink_metadata(&cfg.dest).is_ok_and(|m| m.is_file())
        && let Some(expected) = cfg.expected_sha256.as_deref()
    {
        let existing_hash = compute_file_sha256(&cfg.dest)?;
        if existing_hash.eq_ignore_ascii_case(expected.trim()) {
            let bytes = fs::metadata(&cfg.dest).map(|m| m.len()).unwrap_or(0);
            return Ok(DownloadOutcome {
                path: cfg.dest.clone(),
                bytes,
                sha256: existing_hash,
                reused_cache: true,
                used_chunked: false,
            });
        }
    }

    let agent = build_agent(cfg.use_proxy);
    let workers = cfg.workers.clamp(1, 16);
    let chunk_size = cfg.chunk_size.max(1);
    let probe = probe_remote(&agent, &cfg.url);
    let total_size = probe.total_size.or(cfg.expected_size);

    if probe.accepts_ranges
        && let Some(total) = total_size
        && total >= chunk_size
        && workers > 1
    {
        download_chunked(&agent, cfg, total, workers)
    } else {
        download_single_stream(&agent, cfg, probe.accepts_ranges, total_size)
    }
}

fn archive_filename_from_url(url: &str, fallback_id: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    without_query
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty() && *s != "." && !s.contains(".."))
        .map(str::to_string)
        .unwrap_or_else(|| format!("{fallback_id}.tar.gz"))
}

fn unwrap_single_top_dir(extract_dir: &Path) -> PathBuf {
    let Ok(entries) = fs::read_dir(extract_dir) else {
        return extract_dir.to_path_buf();
    };
    let items: Vec<PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();

    if items.len() == 1
        && fs::symlink_metadata(&items[0]).is_ok_and(|m| m.is_dir())
    {
        let name = items[0]
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let is_app = name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("app"));
        let keep_wrapped = is_app || name.eq_ignore_ascii_case("wswine.bundle");
        if !keep_wrapped {
            return items[0].clone();
        }
    }
    extract_dir.to_path_buf()
}

fn is_safe_archive_path(entry: &str) -> bool {
    if entry.is_empty() {
        return false;
    }
    let path = Path::new(entry);
    !path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir))
}

fn target_stays_within_root(entry_path: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.starts_with('\\') {
        return false;
    }
    let mut depth: isize = 0;
    if let Some(parent) = Path::new(entry_path).parent() {
        for comp in parent.components() {
            match comp {
                Component::Normal(_) => depth += 1,
                Component::CurDir => {}
                _ => return false,
            }
        }
    }
    for comp in Path::new(target).components() {
        match comp {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Extract the entry path portion of a `tar -tvf` line (supports both BSD and GNU formats).
fn extract_verbose_tar_path(line: &str) -> Option<&str> {
    // BSD: `lrwxr-xr-x  0 root wheel 0 Jan  1 00:00 path/to/file` (8 fields before path)
    // GNU: `lrwxrwxrwx root/root 0 2025-01-01 00:00 path/to/file` (5 fields before path)
    // Find the HH:MM (or 4-digit year in older BSD output) timestamp token.
    let mut rest = line;
    let mut idx = 0usize;
    let mut tokens_seen = 0usize;
    while !rest.is_empty() {
        let ws = rest.len() - rest.trim_start().len();
        idx += ws;
        rest = &rest[ws..];
        if rest.is_empty() {
            break;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let tok = &rest[..end];
        tokens_seen += 1;
        let tok_end = idx + end;
        rest = &rest[end..];
        idx = tok_end;

        let is_time = tok.len() == 5
            && tok.as_bytes()[2] == b':'
            && tok.as_bytes()[0..2].iter().all(u8::is_ascii_digit)
            && tok.as_bytes()[3..5].iter().all(u8::is_ascii_digit);
        let is_year = tokens_seen >= 7 && tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_digit());
        if (tokens_seen >= 5 && is_time) || is_year {
            let path = rest.trim_start();
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
}

pub(crate) fn validate_tar_verbose_listing(listing: &str) -> Result<()> {
    for raw in listing.lines() {
        let line = raw.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        let Some(mode_char) = line.chars().next() else {
            continue;
        };
        if line.contains(" link to ") {
            return Err(PhotonError::InvalidRecipe(format!(
                "archive hardlink entry rejected: '{line}'"
            )));
        }
        match mode_char {
            '-' | 'd' => {
                let path = extract_verbose_tar_path(line).ok_or_else(|| {
                    PhotonError::InvalidRecipe(format!(
                        "could not parse tar verbose entry: '{line}'"
                    ))
                })?;
                if !is_safe_archive_path(path) {
                    return Err(PhotonError::InvalidRecipe(format!(
                        "unsafe archive path entry rejected: '{path}'"
                    )));
                }
            }
            'l' => {
                let path_part = extract_verbose_tar_path(line).ok_or_else(|| {
                    PhotonError::InvalidRecipe(format!(
                        "could not parse tar symlink entry: '{line}'"
                    ))
                })?;
                let (entry_path, target) = path_part.split_once(" -> ").ok_or_else(|| {
                    PhotonError::InvalidRecipe(format!(
                        "malformed tar symlink entry: '{line}'"
                    ))
                })?;
                if !is_safe_archive_path(entry_path) {
                    return Err(PhotonError::InvalidRecipe(format!(
                        "unsafe archive symlink path rejected: '{entry_path}'"
                    )));
                }
                if !target_stays_within_root(entry_path, target) {
                    return Err(PhotonError::InvalidRecipe(format!(
                        "archive symlink escapes root: '{entry_path}' -> '{target}'"
                    )));
                }
            }
            _ => {
                return Err(PhotonError::InvalidRecipe(format!(
                    "disallowed tar entry type '{mode_char}' rejected: '{line}'"
                )));
            }
        }
    }
    Ok(())
}

/// Post-extract check ensuring no symlink inside `extract_dir` is absolute or escapes `extract_dir`.
pub(crate) fn verify_extracted_symlinks_within(extract_dir: &Path) -> Result<()> {
    fn walk(root: &Path, dir: &Path) -> Result<()> {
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
                let target = fs::read_link(&path).map_err(|source| PhotonError::Io {
                    path: path.clone(),
                    source,
                })?;
                let rel_entry = path
                    .strip_prefix(root)
                    .map_err(|_| {
                        PhotonError::InvalidRecipe(format!(
                            "extracted symlink outside root: {}",
                            path.display()
                        ))
                    })?
                    .to_string_lossy();
                let target_str = target.to_string_lossy();
                if !target_stays_within_root(&rel_entry, &target_str) {
                    return Err(PhotonError::InvalidRecipe(format!(
                        "extracted symlink escapes root: '{rel_entry}' -> '{target_str}'"
                    )));
                }
            } else if meta.is_dir() {
                walk(root, &path)?;
            }
        }
        Ok(())
    }
    walk(extract_dir, extract_dir)
}

pub fn install_engine(
    paths: &PhotonPaths,
    kind: EngineKind,
    id: &str,
    url_override: Option<&str>,
    sha256_override: Option<&str>,
    workers: usize,
    use_proxy: bool,
) -> Result<InstallSummary> {
    validate_engine_id(id)?;
    paths.ensure_dirs()?;

    let target_dir = match kind {
        EngineKind::Wine => paths.engines_wine_dir().join(id),
        EngineKind::Dxmt => paths.engines_dxmt_dir().join(id),
        EngineKind::D3dmetal => {
            return Err(PhotonError::InvalidRecipe(
                "D3DMetal (GPTK) cannot be downloaded; use `photon engine import d3dmetal --id <id> --path <gptk_dir>`"
                    .to_string(),
            ));
        }
    };
    if fs::symlink_metadata(&target_dir).is_ok() {
        return Err(PhotonError::EngineAlreadyExists {
            kind: kind.as_str().to_string(),
            id: id.to_string(),
        });
    }

    let (url, expected_size, expected_sha256) = if let Some(url) = url_override {
        if sha256_override.is_none() {
            warn!(url = %url, "installing custom engine URL without --sha256 checksum verification");
        }
        (url.to_string(), None, sha256_override.map(str::to_string))
    } else {
        let entry = find_catalog_entry(kind, id).ok_or_else(|| {
            PhotonError::CatalogEntryNotFound {
                kind: kind.as_str().to_string(),
                id: id.to_string(),
            }
        })?;
        (
            entry.url.to_string(),
            Some(entry.expected_size),
            sha256_override
                .map(str::to_string)
                .or_else(|| Some(entry.sha256.to_string())),
        )
    };

    let archive_name = archive_filename_from_url(&url, id);
    let dest_archive = paths.downloads_dir().join(archive_name);

    let mut cfg = DownloadConfig::new(url, dest_archive);
    cfg.expected_size = expected_size;
    cfg.expected_sha256 = expected_sha256;
    cfg.workers = workers;
    cfg.use_proxy = use_proxy;

    let outcome = download_file(&cfg)?;

    let extract_dir = unique_staging_path(&paths.tmp_dir(), "extract");
    fs::create_dir_all(&extract_dir).map_err(|source| PhotonError::Io {
        path: extract_dir.clone(),
        source,
    })?;

    let install_res = (|| -> Result<String> {
        let list_out = Command::new("/usr/bin/tar")
            .args(["-tvf"])
            .arg(&outcome.path)
            .output()
            .map_err(|source| PhotonError::Io {
                path: outcome.path.clone(),
                source,
            })?;
        if !list_out.status.success() {
            let stderr = String::from_utf8_lossy(&list_out.stderr).trim().to_string();
            return Err(PhotonError::CommandFailed {
                cmd: format!("/usr/bin/tar -tvf {}", outcome.path.display()),
                details: if stderr.is_empty() {
                    format!("{}", list_out.status)
                } else {
                    stderr
                },
            });
        }
        validate_tar_verbose_listing(&String::from_utf8_lossy(&list_out.stdout))?;

        let tar_out = Command::new("/usr/bin/tar")
            .args(["-xf"])
            .arg(&outcome.path)
            .args(["-C"])
            .arg(&extract_dir)
            .args(["--no-same-owner", "--no-same-permissions"])
            .output()
            .map_err(|source| PhotonError::Io {
                path: outcome.path.clone(),
                source,
            })?;

        if !tar_out.status.success() {
            let stderr = String::from_utf8_lossy(&tar_out.stderr).trim().to_string();
            return Err(PhotonError::CommandFailed {
                cmd: format!("/usr/bin/tar -xf {}", outcome.path.display()),
                details: if stderr.is_empty() {
                    format!("{}", tar_out.status)
                } else {
                    stderr
                },
            });
        }

        verify_extracted_symlinks_within(&extract_dir)?;
        let source_root = unwrap_single_top_dir(&extract_dir);
        let version = match kind {
            EngineKind::Wine => {
                register_wine_with_sha256(paths, id, &source_root, Some(&outcome.sha256))?.version
            }
            EngineKind::Dxmt => {
                register_dxmt_with_sha256(paths, id, &source_root, Some(&outcome.sha256))?.version
            }
            EngineKind::D3dmetal => {
                return Err(PhotonError::InvalidRecipe(
                    "D3DMetal (GPTK) cannot be downloaded; use `photon engine import d3dmetal`"
                        .to_string(),
                ));
            }
        };
        Ok(version)
    })();

    let _ = remove_dir_force(&extract_dir);
    let version = install_res?;

    Ok(InstallSummary {
        kind,
        id: id.to_string(),
        version,
        sha256: outcome.sha256,
        archive_path: outcome.path,
        reused_cache: outcome.reused_cache,
        used_chunked: outcome.used_chunked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_and_validates_content_range_headers() {
        let cr = parse_content_range_header("bytes 100-199/500").expect("valid");
        assert_eq!(cr.start, 100);
        assert_eq!(cr.end, 199);
        assert_eq!(cr.total, Some(500));

        assert_eq!(
            parse_content_range_header("bytes 0-9/*").unwrap().total,
            None
        );
        assert!(parse_content_range_header("bytes 200-100/500").is_none());
        assert!(parse_content_range_header("items 0-1/2").is_none());

        assert_eq!(
            validate_chunk_content_range(Some("bytes 100-199/500"), 100, 199, 500),
            Ok(199)
        );
        // Shorter valid 206 slice returns actual end for clean cursor advance
        assert_eq!(
            validate_chunk_content_range(Some("bytes 100-149/500"), 100, 199, 500),
            Ok(149)
        );
        assert!(validate_chunk_content_range(Some("bytes 0-99/500"), 100, 199, 500).is_err());
        assert!(validate_chunk_content_range(Some("bytes 100-250/500"), 100, 199, 500).is_err());
        assert!(validate_chunk_content_range(Some("bytes 100-199/999"), 100, 199, 500).is_err());
        assert!(validate_chunk_content_range(None, 0, 99, 500).is_err());
    }

    #[test]
    fn archive_filename_and_chunk_specs_handle_edge_cases() {
        assert_eq!(
            archive_filename_from_url("https://example.com/a/b.tar.xz?sig=1", "fb"),
            "b.tar.xz"
        );
        assert_eq!(
            archive_filename_from_url("https://example.com/.", "fb"),
            "fb.tar.gz"
        );
        assert_eq!(
            archive_filename_from_url("https://example.com/foo..bar", "fb"),
            "fb.tar.gz"
        );
        assert_eq!(
            archive_filename_from_url("https://example.com/..", "fb"),
            "fb.tar.gz"
        );

        let specs = build_chunk_specs(10, 0);
        assert_eq!(specs.len(), 10);
        assert_eq!(specs[0].start, 0);
        assert_eq!(specs[0].end, 0);
        assert_eq!(specs[9].start, 9);
        assert_eq!(specs[9].end, 9);
    }

    #[test]
    fn unwrap_single_top_dir_preserves_app_and_bundle_and_ignores_symlink() {
        let tmp = TempDir::new().unwrap();
        let app_wrap = tmp.path().join("app-wrap");
        fs::create_dir_all(app_wrap.join("Wine Staging.APP")).unwrap();
        assert_eq!(unwrap_single_top_dir(&app_wrap), app_wrap);

        let bundle_wrap = tmp.path().join("bundle-wrap");
        fs::create_dir_all(bundle_wrap.join("wswine.bundle")).unwrap();
        assert_eq!(unwrap_single_top_dir(&bundle_wrap), bundle_wrap);

        let regular_wrap = tmp.path().join("regular-wrap");
        fs::create_dir_all(regular_wrap.join("dxmt-v0.81")).unwrap();
        assert_eq!(
            unwrap_single_top_dir(&regular_wrap),
            regular_wrap.join("dxmt-v0.81")
        );

        #[cfg(unix)]
        {
            let link_wrap = tmp.path().join("link-wrap");
            let ext = TempDir::new().unwrap();
            fs::create_dir_all(&link_wrap).unwrap();
            std::os::unix::fs::symlink(ext.path(), link_wrap.join("escape")).unwrap();
            assert_eq!(unwrap_single_top_dir(&link_wrap), link_wrap);
        }
    }

    #[test]
    fn validate_tar_verbose_listing_and_post_extract_symlinks() {
        // Allowed: regular files, dirs, relative symlink staying inside archive root
        let ok_bsd = "\
drwxr-xr-x  0 root wheel 0 Jan  1 00:00 dxmt/
-rw-r--r--  0 root wheel 123 Jan  1 00:00 dxmt/x86_64-unix/winemetal.so
lrwxr-xr-x  0 root wheel 0 Jan  1 00:00 dxmt/sub/link.so -> ../x86_64-unix/winemetal.so
";
        assert!(validate_tar_verbose_listing(ok_bsd).is_ok());

        // Allowed GNU format
        let ok_gnu = "\
-rw-r--r-- root/root 123 2025-01-01 00:00 dxmt/file.dll
lrwxrwxrwx root/root 0 2025-01-01 00:00 dxmt/a/b -> ../file.dll
";
        assert!(validate_tar_verbose_listing(ok_gnu).is_ok());

        // Rejected: absolute path, escaping symlink, absolute symlink, hardlink, device, FIFO
        assert!(validate_tar_verbose_listing(
            "-rw-r--r--  0 root wheel 1 Jan  1 00:00 /etc/passwd\n"
        )
        .is_err());
        assert!(validate_tar_verbose_listing(
            "lrwxr-xr-x  0 root wheel 0 Jan  1 00:00 foo/bar -> ../../etc/passwd\n"
        )
        .is_err());
        assert!(validate_tar_verbose_listing(
            "lrwxr-xr-x  0 root wheel 0 Jan  1 00:00 foo/bar -> /etc/passwd\n"
        )
        .is_err());
        assert!(validate_tar_verbose_listing(
            "hrw-r--r--  0 root wheel 0 Jan  1 00:00 a link to b\n"
        )
        .is_err());
        assert!(validate_tar_verbose_listing(
            "-rw-r--r--  0 root wheel 0 Jan  1 00:00 a link to b\n"
        )
        .is_err());
        assert!(validate_tar_verbose_listing(
            "crw-r--r--  0 root wheel 0 Jan  1 00:00 dev/null\n"
        )
        .is_err());
        assert!(validate_tar_verbose_listing(
            "prw-r--r--  0 root wheel 0 Jan  1 00:00 my.fifo\n"
        )
        .is_err());

        // Post-extract symlink check catches escaping symlink on disk
        #[cfg(unix)]
        {
            let tmp = TempDir::new().unwrap();
            let sub = tmp.path().join("a");
            fs::create_dir_all(&sub).unwrap();
            fs::write(tmp.path().join("ok.txt"), b"ok").unwrap();
            std::os::unix::fs::symlink(Path::new("../ok.txt"), sub.join("good_link")).unwrap();
            assert!(verify_extracted_symlinks_within(tmp.path()).is_ok());

            std::os::unix::fs::symlink(Path::new("../../escape"), sub.join("bad_link")).unwrap();
            assert!(verify_extracted_symlinks_within(tmp.path()).is_err());
        }
    }

    #[test]
    fn prepare_chunks_dir_invalidates_stale_metadata() {
        let tmp = TempDir::new().unwrap();
        let chunks = tmp.path().join("pkg.chunks");
        let meta1 = ChunkMeta {
            url: "http://a".to_string(),
            total_size: 100,
            chunk_size: 50,
            expected_sha256: Some("abc".to_string()),
        };
        prepare_chunks_dir(&chunks, &meta1).unwrap();
        fs::write(chunks.join("part_0000"), b"stale-data").unwrap();

        // Matching meta preserves existing partial chunk
        prepare_chunks_dir(&chunks, &meta1).unwrap();
        assert!(chunks.join("part_0000").is_file());

        // Mismatched meta wipes stale chunks
        let meta2 = ChunkMeta {
            total_size: 200,
            ..meta1
        };
        prepare_chunks_dir(&chunks, &meta2).unwrap();
        assert!(!chunks.join("part_0000").exists());
    }
}
