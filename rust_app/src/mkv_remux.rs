//! HLS to MKV Remuxer with RAM-Buffered Parallel Prefetching
//!
//! Educational notes:
//! - Standard `ffmpeg` processes HLS streams sequentially on a single thread, leading to
//!   network latency bottlenecks on high-latency or rate-limited CDNs.
//! - This module implements an in-memory streaming bridge:
//!     1. A worker pool downloads segments in parallel (up to 10 workers).
//!     2. Segments are buffered in a bounded in-RAM window (e.g., 10 segments or 384 MB budget).
//!     3. A local loopback HTTP server (127.0.0.1) serves the rewritten playlist and segments to ffmpeg.
//!     4. Memory is bounded: as soon as ffmpeg reads a segment, it is purged from RAM.
//! - Remuxing runs via stream-copy (`-c copy -f matroska`), so no CPU-heavy re-encoding takes place.
//! - Live / I-frame-only / unsupported playlists and direct media files fall back to letting
//!   ffmpeg read the source URL itself.
//! - Shows native Windows Save-As dialog (`GetSaveFileNameW`) on thread launch.

use crate::hls_proxy::resolve_abs_url;
use regex::Regex;
use reqwest::blocking::Client;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// Browser-like default UA: some CDNs sign the playlist for the exact browser.
const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:145.0) \
Gecko/20100101 Firefox/145.0";

const STREAM_WORKERS: usize = 10;
const STREAM_WINDOW: usize = 10;
const STREAM_RAM_BUDGET: usize = 384 * 1024 * 1024;
const STREAM_KEEP_SERVED: usize = 3;
const STREAM_MAX_SEGMENTS: usize = 20000;
const STREAM_TIMEOUT: u64 = 20;
const STREAM_RETRIES: usize = 3;
const STREAM_WAIT: Duration = Duration::from_secs(150);
const MKV_JOB_TTL: Duration = Duration::from_secs(600);

static HLS_URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.m3u8?($|[?#])").unwrap());
static MEDIA_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.(mp4|m4v|webm|mkv|mov|avi|flv|3gp)($|[?#])").unwrap()
});
static URI_ATTR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"URI="([^"]+)""#).unwrap());
static SEG_CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .timeout(Duration::from_secs(STREAM_TIMEOUT))
        .build()
        .unwrap_or_else(|_| Client::new())
});
static TEXT_CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| Client::new())
});

/// Remux jobs running in this process. The tray may live elsewhere, so this
/// value is also published through the status heartbeat.
static ACTIVE_JOBS: AtomicUsize = AtomicUsize::new(0);

/// True while at least one remux/export job is active.
pub fn remux_active() -> bool {
    ACTIVE_JOBS.load(Ordering::Relaxed) > 0
}

/// Decrements the counter on every exit path (cancel, error, success).
struct ActiveJobGuard;

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        ACTIVE_JOBS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Locates `ffmpeg.exe` across PATH, local directory, WinGet packages, and standard Program Files.
pub fn find_ffmpeg() -> Option<PathBuf> {
    // 1. Direct PATH lookup
    if let Ok(path) = which::which("ffmpeg") {
        return Some(path);
    }

    // 2. Proximity to current executable
    if let Ok(exe_dir) = std::env::current_exe().map(|p| p.parent().unwrap_or_else(|| Path::new(".")).to_path_buf()) {
        let local_ffmpeg = exe_dir.join("ffmpeg.exe");
        if local_ffmpeg.is_file() {
            return Some(local_ffmpeg);
        }
    }

    // 3. Common installation paths on Windows
    let common_paths = [
        r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
        r"C:\ffmpeg\bin\ffmpeg.exe",
        r"C:\ProgramData\chocolatey\bin\ffmpeg.exe",
        r"C:\ProgramData\scoop\shims\ffmpeg.exe",
    ];
    for p_str in common_paths {
        let p = PathBuf::from(p_str);
        if p.is_file() {
            return Some(p);
        }
    }

    // 4. WinGet links and packages (Gyan.FFmpeg)
    for p in winget_ffmpeg_candidates() {
        if p.is_file() {
            return Some(p);
        }
    }

    None
}

/// Probes `%LOCALAPPDATA%\Microsoft\WinGet\Packages` for a packaged ffmpeg.exe.
fn winget_ffmpeg_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    if local.is_empty() {
        return out;
    }

    let links = Path::new(&local).join(r"Microsoft\WinGet\Links\ffmpeg.exe");
    out.push(links);

    let packages = Path::new(&local).join(r"Microsoft\WinGet\Packages");
    let Ok(entries) = std::fs::read_dir(&packages) else {
        return out;
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if !name.contains("ffmpeg") {
            continue;
        }
        let root = entry.path();
        collect_ffmpeg(&root, 0, &mut out);
    }
    out
}

fn collect_ffmpeg(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_ffmpeg(&path, depth + 1, out);
        } else if path
            .file_name()
            .map(|n| n.eq_ignore_ascii_case("ffmpeg.exe"))
            .unwrap_or(false)
        {
            out.push(path);
        }
    }
}

/// Invokes the native Windows Save-As dialog via comdlg32.dll.
pub fn ask_save_path(suggested: &str, title: &str) -> (Option<String>, bool) {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Controls::Dialogs::{GetSaveFileNameW, OPENFILENAMEW};
        use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

        let mut file_buf = [0u16; 32768];
        let suggested_u16: Vec<u16> = OsStr::new(suggested).encode_wide().chain(Some(0)).collect();
        for (i, &c) in suggested_u16.iter().enumerate().take(file_buf.len() - 1) {
            file_buf[i] = c;
        }

        let filter = "Matroska video (*.mkv)\0*.mkv\0All files (*.*)\0*.*\0\0";
        let filter_u16: Vec<u16> = OsStr::new(filter).encode_wide().collect();
        let title_u16: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
        let def_ext_u16: Vec<u16> = OsStr::new("mkv").encode_wide().chain(Some(0)).collect();

        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = unsafe { GetForegroundWindow() };
        ofn.lpstrFilter = filter_u16.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrTitle = title_u16.as_ptr();
        ofn.lpstrDefExt = def_ext_u16.as_ptr();
        ofn.Flags = 0x00080000 | 0x00000002 | 0x00000800 | 0x00000008 | 0x00000004; // EXPLORER | OVERWRITEPROMPT | PATHMUSTEXIST | NOCHANGEDIR | HIDEREADONLY

        let success = unsafe { GetSaveFileNameW(&mut ofn) };
        if success != 0 {
            let len = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
            let path_str = String::from_utf16_lossy(&file_buf[..len]);
            return (Some(path_str.trim().to_string()), false);
        }

        // A dialog error (not a user cancel) is treated as "no dialog available"
        // so the caller can fall back to the suggested path.
        let err = unsafe { windows_sys::Win32::UI::Controls::Dialogs::CommDlgExtendedError() };
        if err != 0 {
            return (None, false);
        }
        return (None, true); // User cancelled dialog
    }

    #[cfg(not(windows))]
    (Some(suggested.to_string()), false)
}

/// Normalizes output filename to Matroska (.mkv).
pub fn normalize_output_path(path_str: &str) -> String {
    let mut p = PathBuf::from(path_str.trim().trim_matches('"'));
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext {
        Some(e) if e.len() <= 4 && e.chars().all(|c| c.is_ascii_alphanumeric()) => {
            p.set_extension("mkv");
        }
        _ => {
            // No extension or a dot inside the title ("Mr. Robot"): append.
            let mut s = p.to_string_lossy().to_string();
            s.push_str(".mkv");
            p = PathBuf::from(s);
        }
    }
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    p.to_string_lossy().to_string()
}

/// Progress state tracking a running or completed MKV export job.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MkvJobSnapshot {
    pub success: bool,
    pub state: String,
    pub phase: String,
    pub job_id: u64,
    pub pid: Option<u32>,
    pub output_path: Option<String>,
    pub percent: Option<u32>,
    pub out_time: f64,
    pub duration: Option<f64>,
    pub size: u64,
    pub speed: String,
    pub eta: Option<f64>,
    pub elapsed: f64,
    pub live: bool,
    pub segments_done: usize,
    pub segments_total: usize,
    pub buffered_bytes: usize,
    pub downloaded_bytes: usize,
    pub error: Option<String>,
}

pub struct MkvJob {
    pub id: u64,
    pub pid: AtomicUsize,
    pub output_path: StdMutex<Option<String>>,
    pub default_output_path: String,
    pub part_path: StdMutex<Option<String>>,
    pub progress_path: PathBuf,
    pub started_at: Instant,
    pub finished_at: StdMutex<Option<Instant>>,
    pub returncode: StdMutex<Option<i32>>,
    pub phase: StdMutex<String>,
    pub duration: StdMutex<Option<f64>>,
    pub live: AtomicBool,
    pub out_time: StdMutex<f64>,
    pub segments_total: AtomicUsize,
    pub segments_done: AtomicUsize,
    pub download_bytes: AtomicUsize,
    pub buffered_bytes: AtomicUsize,
    pub cancel_flag: AtomicBool,
    pub error: StdMutex<Option<String>>,
    pub stream_error: StdMutex<Option<String>>,
    pub headers: HashMap<String, String>,
    pub child_proc: StdMutex<Option<Child>>,
    pub store: StdMutex<Option<Arc<SegmentBuffer>>>,
    pub server: StdMutex<Option<Arc<MemHlsServer>>>,
}

impl MkvJob {
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.stop_stream();
        if let Ok(mut proc_guard) = self.child_proc.lock() {
            if let Some(ref mut child) = *proc_guard {
                let _ = child.kill();
            }
        }
    }

    fn stop_stream(&self) {
        if let Ok(mut guard) = self.store.lock() {
            if let Some(store) = guard.take() {
                store.close();
            }
        }
        if let Ok(mut guard) = self.server.lock() {
            if let Some(server) = guard.take() {
                server.stop();
            }
        }
    }
}

pub struct MkvJobManager {
    jobs: Arc<RwLock<HashMap<u64, Arc<MkvJob>>>>,
    seq: AtomicU64,
}

impl MkvJobManager {
    pub fn new() -> Self {
        Self {
            jobs: Arc::new(RwLock::new(HashMap::new())),
            seq: AtomicU64::new(1),
        }
    }

    pub async fn create_job(
        &self,
        default_output_path: String,
        headers: HashMap<String, String>,
    ) -> Arc<MkvJob> {
        self.prune().await;
        let id = self.seq.fetch_add(1, Ordering::SeqCst);
        let temp_dir = std::env::temp_dir();
        // Unique per process *and* per call (like Python's mkstemp): job ids
        // restart at 1 in every host instance, so a fixed name would let a
        // leftover file or a second instance feed stale progress into a job.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let progress_path = temp_dir.join(format!(
            "stp_ffmpeg_{}_{}_{}.progress",
            std::process::id(),
            id,
            stamp
        ));
        let _ = File::create(&progress_path);

        let job = Arc::new(MkvJob {
            id,
            pid: AtomicUsize::new(0),
            output_path: StdMutex::new(None),
            default_output_path,
            part_path: StdMutex::new(None),
            progress_path,
            started_at: Instant::now(),
            finished_at: StdMutex::new(None),
            returncode: StdMutex::new(None),
            phase: StdMutex::new("preparing".to_string()),
            duration: StdMutex::new(None),
            live: AtomicBool::new(false),
            out_time: StdMutex::new(0.0),
            segments_total: AtomicUsize::new(0),
            segments_done: AtomicUsize::new(0),
            download_bytes: AtomicUsize::new(0),
            buffered_bytes: AtomicUsize::new(0),
            cancel_flag: AtomicBool::new(false),
            error: StdMutex::new(None),
            stream_error: StdMutex::new(None),
            headers,
            child_proc: StdMutex::new(None),
            store: StdMutex::new(None),
            server: StdMutex::new(None),
        });

        self.jobs.write().await.insert(id, job.clone());
        job
    }

    pub async fn get_job(&self, id: u64) -> Option<Arc<MkvJob>> {
        self.prune().await;
        self.jobs.read().await.get(&id).cloned()
    }

    pub async fn get_job_by_pid(&self, pid: u32) -> Option<Arc<MkvJob>> {
        self.prune().await;
        let jobs = self.jobs.read().await;
        jobs.values()
            .find(|j| j.pid.load(Ordering::Relaxed) as u32 == pid)
            .cloned()
    }

    pub async fn get_newest_job(&self) -> Option<Arc<MkvJob>> {
        self.prune().await;
        let lock = self.jobs.read().await;
        lock.values().max_by_key(|j| j.started_at).cloned()
    }

    /// Job lookup by explicit jobId → ffmpeg pid → (optionally) newest job.
    pub async fn find_job(
        &self,
        job_id: Option<u64>,
        pid: Option<u32>,
        newest_if_none: bool,
    ) -> Option<Arc<MkvJob>> {
        if let Some(id) = job_id {
            if let Some(job) = self.get_job(id).await {
                return Some(job);
            }
            if pid.is_none() {
                return None;
            }
        }
        if let Some(p) = pid {
            return self.get_job_by_pid(p).await;
        }
        if newest_if_none {
            return self.get_newest_job().await;
        }
        None
    }

    /// Drops finished jobs after a 10-minute polling grace period.
    async fn prune(&self) {
        let mut jobs = self.jobs.write().await;
        jobs.retain(|_, job| {
            let finished = *job.finished_at.lock().unwrap_or_else(|e| e.into_inner());
            match finished {
                Some(t) => t.elapsed() < MKV_JOB_TTL,
                None => true,
            }
        });
    }

    pub async fn snapshot(&self, job: &MkvJob) -> MkvJobSnapshot {
        let finished = job.finished_at.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        let rc = *job.returncode.lock().unwrap_or_else(|e| e.into_inner());
        let mut phase = job.phase.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let duration = *job.duration.lock().unwrap_or_else(|e| e.into_inner());
        let live = job.live.load(Ordering::Relaxed);
        let elapsed = job.started_at.elapsed().as_secs_f64();
        let out_path = job.output_path.lock().unwrap_or_else(|e| e.into_inner()).clone();

        let out_time;
        let mut size = 0u64;
        let mut speed = String::new();
        let mut eta = None;
        let mut percent = None;

        if finished {
            let state = if rc == Some(0) { "finished" } else { "failed" };
            phase = "done".to_string();
            let out_time = *job.out_time.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref p) = out_path {
                match std::fs::metadata(p) {
                    Ok(meta) => size = meta.len(),
                    Err(_) => size = job.download_bytes.load(Ordering::Relaxed) as u64,
                }
            } else {
                size = job.download_bytes.load(Ordering::Relaxed) as u64;
            }
            if state == "finished" {
                percent = Some(100);
            }
            return MkvJobSnapshot {
                success: true,
                state: state.to_string(),
                phase,
                job_id: job.id,
                pid: {
                    let p = job.pid.load(Ordering::Relaxed);
                    if p > 0 { Some(p as u32) } else { None }
                },
                output_path: out_path,
                percent,
                out_time: (out_time * 10.0).round() / 10.0,
                duration: duration.map(|d| (d * 10.0).round() / 10.0),
                size,
                speed,
                eta,
                elapsed: (elapsed * 10.0).round() / 10.0,
                live,
                segments_done: job.segments_done.load(Ordering::Relaxed),
                segments_total: job.segments_total.load(Ordering::Relaxed),
                buffered_bytes: job.buffered_bytes.load(Ordering::Relaxed),
                downloaded_bytes: job.download_bytes.load(Ordering::Relaxed),
                error: job.error.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            };
        }

        // Parse active ffmpeg -progress file
        let prog = parse_ffmpeg_progress(&job.progress_path);
        out_time = ffmpeg_out_time(&prog);
        if let Some(s) = prog.get("total_size").and_then(|v| v.parse::<u64>().ok()) {
            size = s;
        }
        if let Some(sp) = prog.get("speed") {
            speed = sp.clone();
            let speed_factor = sp.trim_end_matches('x').trim().parse::<f64>().unwrap_or(0.0);
            if let Some(dur) = duration {
                if dur > 0.0 && !live {
                    let ratio = (out_time / dur).clamp(0.0, 1.0);
                    percent = Some(((ratio * 100.0).round() as u32).min(99));
                    if speed_factor > 0.0 {
                        eta = Some((dur - out_time).max(0.0) / speed_factor);
                    }
                }
            }
        }

        MkvJobSnapshot {
            success: true,
            state: "running".to_string(),
            phase,
            job_id: job.id,
            pid: {
                let p = job.pid.load(Ordering::Relaxed);
                if p > 0 { Some(p as u32) } else { None }
            },
            output_path: out_path,
            percent,
            out_time: (out_time * 10.0).round() / 10.0,
            duration: duration.map(|d| (d * 10.0).round() / 10.0),
            size,
            speed,
            eta: eta.map(|e| (e * 10.0).round() / 10.0),
            elapsed: (elapsed * 10.0).round() / 10.0,
            live,
            segments_done: job.segments_done.load(Ordering::Relaxed),
            segments_total: job.segments_total.load(Ordering::Relaxed),
            buffered_bytes: job.buffered_bytes.load(Ordering::Relaxed),
            downloaded_bytes: job.download_bytes.load(Ordering::Relaxed),
            error: job.error.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }
}

/// Reads machine-readable key=value output from ffmpeg's -progress file.
///
/// ffmpeg appends a small block every ~0.5 s. Only the tail is needed; a
/// partial first line (seek landed mid-line) and a partial last line (block
/// still being written) are dropped, like the Python build did.
fn parse_ffmpeg_progress(path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return map,
    };

    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut partial_head = false;
    if len > 65536 {
        if file.seek(SeekFrom::Start(len - 65536)).is_ok() {
            partial_head = true;
        }
    }

    let mut buf = Vec::new();
    let _ = file.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).replace('\r', "\n");
    let mut lines: Vec<&str> = text.split('\n').collect();
    if partial_head && !lines.is_empty() {
        lines.remove(0);
    }
    if !text.ends_with('\n') && !lines.is_empty() {
        lines.pop();
    }

    for line in lines {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

/// Seconds already processed, from an ffmpeg progress dict.
fn ffmpeg_out_time(prog: &HashMap<String, String>) -> f64 {
    for key in ["out_time_us", "out_time_ms"] {
        if let Some(val) = prog.get(key) {
            if val != "N/A" {
                if let Ok(us) = val.parse::<i64>() {
                    return (us as f64 / 1_000_000.0).max(0.0);
                }
            }
        }
    }
    if let Some(val) = prog.get("out_time") {
        if val != "N/A" {
            return crate::subtitles::parse_time_to_seconds(val);
        }
    }
    0.0
}

/// Case-insensitive header lookup.
fn hdr<'a>(headers: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty())
        .map(|(_, v)| v.as_str())
}

/// True for playlist URLs, false for direct media files (MP4, WebM, …).
fn looks_like_hls(url: &str) -> bool {
    if HLS_URL_RE.is_match(url) {
        return true;
    }
    !MEDIA_FILE_RE.is_match(url)
}

/// Launches the parallel RAM-buffered download & remux execution flow.
pub fn start_mkv_job(
    job: Arc<MkvJob>,
    source_url: String,
    ffmpeg_path: PathBuf,
    headers: HashMap<String, String>,
    ask_path: bool,
    save_path: Option<String>,
) {
    std::thread::spawn(move || {
        ACTIVE_JOBS.fetch_add(1, Ordering::Relaxed);
        let _active_guard = ActiveJobGuard;

        // 1. Resolve the destination before spending any bandwidth.
        if ask_path {
            *job.phase.lock().unwrap_or_else(|e| e.into_inner()) = "selecting".to_string();
            let (chosen, cancelled) = ask_save_path(&job.default_output_path, "Save video as");
            if cancelled || job.cancel_flag.load(Ordering::SeqCst) {
                finish_job(&job, -1, Some("cancelled".to_string()));
                return;
            }
            let final_out = normalize_output_path(chosen.as_deref().unwrap_or(&job.default_output_path));
            *job.output_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(final_out);
        } else {
            let chosen = save_path.unwrap_or_else(|| job.default_output_path.clone());
            *job.output_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(normalize_output_path(&chosen));
        }
        if job.cancel_flag.load(Ordering::SeqCst) {
            finish_job(&job, -1, Some("cancelled".to_string()));
            return;
        }

        let out_final = job.output_path.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap();
        let part_file = format!("{}.part", out_final);
        *job.part_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(part_file.clone());

        // 2. HLS playlists go through the parallel RAM buffer. Direct media
        //    files (MP4/WebM/…) are remuxed by ffmpeg from the URL itself.
        let mut input_url = source_url.clone();
        if looks_like_hls(&source_url) {
            *job.phase.lock().unwrap_or_else(|e| e.into_inner()) = "streaming".to_string();
            match setup_streaming(&source_url, &job) {
                Ok(Some((url, server, store))) => {
                    *job.store.lock().unwrap_or_else(|e| e.into_inner()) = Some(store);
                    *job.server.lock().unwrap_or_else(|e| e.into_inner()) = Some(server);
                    input_url = url;
                }
                Ok(None) => {
                    // Live / I-frame-only / unsupported → direct ffmpeg.
                }
                Err(e) => {
                    eprintln!("[native_host] playlist setup failed: {}", e);
                }
            }
        }

        if job.cancel_flag.load(Ordering::SeqCst) {
            finish_job(&job, -1, Some("cancelled".to_string()));
            return;
        }

        if input_url == source_url {
            *job.phase.lock().unwrap_or_else(|e| e.into_inner()) = "remuxing".to_string();
            if looks_like_hls(&source_url) {
                let job_probe = job.clone();
                let url_probe = source_url.clone();
                std::thread::spawn(move || probe_hls_duration(&job_probe, &url_probe));
            } else {
                let job_probe = job.clone();
                let url_probe = source_url.clone();
                let ff_probe = ffmpeg_path.clone();
                std::thread::spawn(move || probe_media_duration(&job_probe, &url_probe, &ff_probe));
            }
        } else {
            *job.phase.lock().unwrap_or_else(|e| e.into_inner()) = "remuxing".to_string();
        }

        // 3. Spawn ffmpeg reading either the loopback playlist or the source URL.
        let mut cmd = Command::new(&ffmpeg_path);
        let ua = hdr(&headers, "user-agent").unwrap_or(DEFAULT_UA);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-nostats")
            .arg("-protocol_whitelist")
            .arg("file,crypto,data,http,https,tcp,tls")
            .arg("-user_agent")
            .arg(ua)
            .arg("-progress")
            .arg(&job.progress_path);

        let mut header_str = String::new();
        for (k, v) in &headers {
            if !k.eq_ignore_ascii_case("user-agent") {
                header_str.push_str(&format!("{}: {}\r\n", k, v));
            }
        }
        if !header_str.is_empty() {
            cmd.arg("-headers").arg(header_str);
        }

        cmd.arg("-i")
            .arg(&input_url)
            .arg("-c")
            .arg("copy")
            .arg("-f")
            .arg("matroska")
            .arg("-y")
            .arg(&part_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }

        let rc = match cmd.spawn() {
            Ok(child) => {
                job.pid.store(child.id() as usize, Ordering::SeqCst);
                *job.child_proc.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);

                // Poll try_wait so `cancel()` can still lock the mutex and kill
                // the process while ffmpeg is running.
                loop {
                    let mut guard = job.child_proc.lock().unwrap_or_else(|e| e.into_inner());
                    let status = match guard.as_mut() {
                        Some(child) => child.try_wait(),
                        None => break -1,
                    };
                    match status {
                        Ok(Some(status)) => {
                            guard.take();
                            let code = status.code().unwrap_or(-1);
                            break code;
                        }
                        Ok(None) => {
                            drop(guard);
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        Err(_) => {
                            guard.take();
                            break -1;
                        }
                    }
                }
            }
            Err(e) => {
                *job.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("Failed to spawn ffmpeg: {}", e));
                finish_job(&job, -1, None);
                return;
            }
        };

        // ffmpeg exited: release the buffer and record the final out_time.
        job.stop_stream();
        let prog = parse_ffmpeg_progress(&job.progress_path);
        *job.out_time.lock().unwrap_or_else(|e| e.into_inner()) = ffmpeg_out_time(&prog);

        let mut final_rc = rc;
        if final_rc == 0 {
            if let Err(e) = std::fs::rename(&part_file, &out_final) {
                final_rc = -1;
                *job.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("cannot save file: {}", e));
            }
        }
        if final_rc != 0 {
            let _ = std::fs::remove_file(&part_file);
            let stream_error = job.stream_error.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mut err_guard = job.error.lock().unwrap_or_else(|e| e.into_inner());
            if err_guard.is_none() {
                if job.cancel_flag.load(Ordering::SeqCst) {
                    *err_guard = Some("cancelled".to_string());
                } else if let Some(se) = stream_error {
                    *err_guard = Some(if se == "cancelled" {
                        "cancelled".to_string()
                    } else {
                        format!("segment download failed: {}", se)
                    });
                } else {
                    *err_guard = Some(format!("ffmpeg exited with code {}", final_rc));
                }
            }
        }

        let _ = std::fs::remove_file(&job.progress_path);
        *job.returncode.lock().unwrap_or_else(|e| e.into_inner()) = Some(final_rc);
        *job.phase.lock().unwrap_or_else(|e| e.into_inner()) = "done".to_string();
        *job.finished_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    });
}

/// Finalizes a job that never reached (or never completed) ffmpeg.
fn finish_job(job: &Arc<MkvJob>, rc: i32, error: Option<String>) {
    job.stop_stream();
    *job.returncode.lock().unwrap_or_else(|e| e.into_inner()) = Some(rc);
    if rc != 0 {
        if let Some(part) = job.part_path.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let _ = std::fs::remove_file(part);
        }
        let mut err = job.error.lock().unwrap_or_else(|e| e.into_inner());
        if err.is_none() {
            *err = error.or_else(|| Some("cancelled".to_string()));
        }
    } else {
        *job.error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    let _ = std::fs::remove_file(&job.progress_path);
    *job.phase.lock().unwrap_or_else(|e| e.into_inner()) = "done".to_string();
    *job.finished_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

// ══════════════════════════════════════════════════════════════════════════════
//  HLS PLAYLIST PARSING & PARALLEL SEGMENT BUFFER
// ══════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone)]
struct Segment {
    url: String,
    range: Option<(u64, u64)>, // (offset, length)
}

struct PlaylistInfo {
    segments: Vec<Segment>,
    duration: f64,
    live: bool,
    iframe: bool,
}

/// Fetches a playlist as UTF-8 text with browser headers.
fn fetch_text(url: &str, headers: &HashMap<String, String>) -> Result<String, String> {
    let mut req = TEXT_CLIENT.get(url);
    req = req.header("User-Agent", hdr(headers, "user-agent").unwrap_or(DEFAULT_UA));
    req = req.header("Accept-Encoding", "identity");
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            k.parse::<reqwest::header::HeaderName>(),
            v.parse::<reqwest::header::HeaderValue>(),
        ) {
            req = req.header(name, value);
        }
    }
    let resp = req.send().map_err(|e| e.to_string())?;
    let bytes = resp.bytes().map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&bytes[..bytes.len().min(8 * 1024 * 1024)]).to_string())
}

/// Follows a master playlist to its first variant media playlist.
fn resolve_hls_media(
    url: &str,
    headers: &HashMap<String, String>,
    depth: usize,
) -> Result<(String, String), String> {
    let text = fetch_text(url, headers)?;
    let lines: Vec<&str> = text.lines().map(|l| l.trim()).collect();
    if depth < 2 && lines.iter().any(|l| l.starts_with("#EXT-X-STREAM-INF")) {
        for (i, line) in lines.iter().enumerate() {
            if !line.starts_with("#EXT-X-STREAM-INF") {
                continue;
            }
            for next in &lines[i + 1..] {
                if !next.is_empty() && !next.starts_with('#') {
                    let abs = resolve_abs_url(next, url);
                    return resolve_hls_media(&abs, headers, depth + 1);
                }
            }
            break;
        }
    }
    Ok((url.to_string(), text))
}

/// Parses segment URLs (with optional byte ranges) and VOD metadata.
fn parse_media_playlist(text: &str, base_url: &str) -> PlaylistInfo {
    let mut segments = Vec::new();
    let mut total = 0.0;
    let mut pending_dur = 0.0;
    let mut pending_range: Option<(Option<u64>, u64)> = None;
    let mut range_ends: HashMap<String, u64> = HashMap::new();

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            pending_dur = rest
                .split(',')
                .next()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let spec = rest.trim();
            pending_range = if let Some((len_s, off_s)) = spec.split_once('@') {
                match (len_s.trim().parse::<u64>(), off_s.trim().parse::<u64>()) {
                    (Ok(len), Ok(off)) => Some((Some(off), len)),
                    _ => None,
                }
            } else {
                spec.parse::<u64>().ok().map(|len| (None, len))
            };
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        let url = resolve_abs_url(line, base_url);
        let seg_range = pending_range.take().map(|(off, len)| {
            let offset = off.unwrap_or_else(|| *range_ends.get(&url).unwrap_or(&0));
            range_ends.insert(url.clone(), offset + len);
            (offset, len)
        });

        segments.push(Segment {
            url,
            range: seg_range,
        });
        total += pending_dur;
        pending_dur = 0.0;
    }

    PlaylistInfo {
        segments,
        duration: total,
        live: !text.contains("#EXT-X-ENDLIST"),
        iframe: text.contains("#EXT-X-I-FRAMES-ONLY"),
    }
}

/// Rewrites a media playlist so segment lines point at the local RAM server.
fn playlist_for_server(text: &str, base_url: &str, names: &[String]) -> String {
    let mut out = Vec::new();
    let mut idx = 0;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if line.starts_with("#EXT-X-BYTERANGE") {
                continue;
            }
            if line.starts_with("#EXT-X-KEY:")
                || line.starts_with("#EXT-X-MAP:")
                || line.starts_with("#EXT-X-SESSION-KEY:")
            {
                let rewritten = URI_ATTR_RE.replace(line, |caps: &regex::Captures| {
                    let abs = resolve_abs_url(&caps[1], base_url);
                    format!(r#"URI="{}""#, abs)
                });
                out.push(rewritten.to_string());
                continue;
            }
            out.push(line.to_string());
            continue;
        }
        if idx < names.len() {
            out.push(names[idx].clone());
        }
        idx += 1;
    }
    out.join("\n") + "\n"
}

/// Builds the RAM-buffered input for ffmpeg, or None when unsupported.
#[allow(clippy::type_complexity)]
fn setup_streaming(
    playlist_url: &str,
    job: &Arc<MkvJob>,
) -> Result<Option<(String, Arc<MemHlsServer>, Arc<SegmentBuffer>)>, String> {
    let (media_url, text) = resolve_hls_media(playlist_url, &job.headers, 0)?;
    let info = parse_media_playlist(&text, &media_url);

    *job.duration.lock().unwrap_or_else(|e| e.into_inner()) = if info.duration > 0.0 { Some(info.duration) } else { None };
    job.live.store(info.live, Ordering::Relaxed);

    if info.live
        || info.iframe
        || info.segments.is_empty()
        || info.segments.len() > STREAM_MAX_SEGMENTS
        || !info
            .segments
            .iter()
            .all(|s| s.url.to_ascii_lowercase().starts_with("http://") || s.url.to_ascii_lowercase().starts_with("https://"))
    {
        return Ok(None);
    }

    let token = unique_token();
    let mut local_names = Vec::with_capacity(info.segments.len());
    for (i, seg) in info.segments.iter().enumerate() {
        let ext = segment_extension(&seg.url);
        local_names.push(format!("seg_{:05}{}", i, ext));
    }

    // The playlist lives at `/<token>/playlist.m3u8`, so its segment lines are
    // plain relative names; the server prefixes them with the token.
    let playlist_text = playlist_for_server(&text, &media_url, &local_names);
    job.segments_total.store(info.segments.len(), Ordering::Relaxed);
    job.segments_done.store(0, Ordering::Relaxed);

    let store = Arc::new(SegmentBuffer::new(info.segments, job.clone()));
    let server = MemHlsServer::start(&playlist_text, local_names, store.clone(), &token)?;
    let url = server.url.clone();
    store.start();
    eprintln!(
        "[native_host] streaming {} segments via {}",
        store.count(),
        url
    );
    Ok(Some((url, server, store)))
}

fn unique_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!(
        "{:08x}{:08x}",
        nanos ^ (std::process::id() as u64),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn segment_extension(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    for (ext, mapped) in [
        (".ts", ".ts"),
        (".m4s", ".m4s"),
        (".mp4", ".mp4"),
        (".m4a", ".m4a"),
        (".aac", ".aac"),
        (".mp3", ".mp3"),
        (".ac3", ".ac3"),
        (".ec3", ".ec3"),
    ] {
        if path.ends_with(ext) {
            return mapped;
        }
    }
    ".ts"
}

struct StoreState {
    data: HashMap<usize, Vec<u8>>,
    errors: HashMap<usize, String>,
    next: usize,
    served: usize,
    avg: f64,
    closed: bool,
    error: Option<String>,
}

/// Parallel segment downloader with a bounded in-RAM window.
pub struct SegmentBuffer {
    segments: Vec<Segment>,
    job: Arc<MkvJob>,
    state: StdMutex<StoreState>,
    cond: Condvar,
}

impl SegmentBuffer {
    fn new(segments: Vec<Segment>, job: Arc<MkvJob>) -> Self {
        Self {
            segments,
            job,
            state: StdMutex::new(StoreState {
                data: HashMap::new(),
                errors: HashMap::new(),
                next: 0,
                served: 0,
                avg: 0.0,
                closed: false,
                error: None,
            }),
            cond: Condvar::new(),
        }
    }

    fn count(&self) -> usize {
        self.segments.len()
    }

    fn window_for(avg: f64) -> usize {
        if avg <= 0.0 {
            return STREAM_WINDOW;
        }
        let by_bytes = (STREAM_RAM_BUDGET as f64 / avg) as usize;
        by_bytes.clamp(2, STREAM_WINDOW)
    }

    fn start(self: &Arc<Self>) {
        let workers = STREAM_WORKERS.min(self.count()).max(1);
        for _ in 0..workers {
            let this = self.clone();
            std::thread::spawn(move || this.worker());
        }
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.error.is_none() {
            st.error = Some("stopped".to_string());
        }
        st.closed = true;
        self.cond.notify_all();
    }

    fn abort(&self, message: String) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.error.is_none() {
                st.error = Some(message.clone());
            }
            st.closed = true;
            self.cond.notify_all();
        }
        let mut stream_err = self.job.stream_error.lock().unwrap_or_else(|e| e.into_inner());
        if stream_err.is_none() {
            *stream_err = Some(message);
        }
    }

    fn claim(&self) -> Option<usize> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.closed || self.job.cancel_flag.load(Ordering::SeqCst) {
                return None;
            }
            if st.next >= self.count() {
                return None;
            }
            let window = Self::window_for(st.avg);
            if st.next < st.served + window {
                let idx = st.next;
                st.next += 1;
                return Some(idx);
            }
            let (guard, _) = self
                .cond
                .wait_timeout(st, Duration::from_millis(200))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    fn worker(self: Arc<Self>) {
        loop {
            let Some(idx) = self.claim() else {
                return;
            };
            let seg = &self.segments[idx];
            match download_segment_retry(seg, &self.job) {
                Ok(data) => {
                    let len = data.len();
                    let stored = {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if !st.closed {
                            st.avg = if st.avg <= 0.0 {
                                len as f64
                            } else {
                                st.avg * 0.8 + len as f64 * 0.2
                            };
                            st.data.insert(idx, data);
                            true
                        } else {
                            false
                        }
                    };
                    if stored {
                        self.job.buffered_bytes.fetch_add(len, Ordering::Relaxed);
                    }
                    self.job.segments_done.fetch_add(1, Ordering::Relaxed);
                    self.cond.notify_all();
                }
                Err(e) => {
                    if e == "cancelled" {
                        self.state
                            .lock()
                            .unwrap()
                            .errors
                            .entry(idx)
                            .or_insert_with(|| "cancelled".to_string());
                    }
                    self.abort(e);
                    return;
                }
            }
        }
    }

    /// Bytes for segment `idx`, waiting for the download if necessary.
    fn get(&self, idx: usize, timeout: Duration) -> Result<Vec<u8>, String> {
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(data) = st.data.get(&idx) {
                return Ok(data.clone());
            }
            if idx < st.next && idx < st.served {
                drop(st);
                return download_segment_retry(&self.segments[idx], &self.job);
            }
        }

        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(data) = st.data.get(&idx) {
                return Ok(data.clone());
            }
            if let Some(err) = st.errors.get(&idx).cloned().or_else(|| st.error.clone()) {
                return Err(err);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("timed out waiting for segment".to_string());
            }
            let wait = (deadline - now).min(Duration::from_millis(500));
            let (guard, _) = self
                .cond
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    /// ffmpeg finished reading segment `idx`: free RAM it no longer needs.
    fn mark_served(&self, idx: usize) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if idx + 1 > st.served {
            st.served = idx + 1;
        }
        let keep_from = st.served.saturating_sub(STREAM_KEEP_SERVED);
        let old: Vec<usize> = st.data.keys().copied().filter(|k| *k < keep_from).collect();
        let mut freed = 0usize;
        for k in old {
            if let Some(data) = st.data.remove(&k) {
                freed += data.len();
            }
        }
        drop(st);
        if freed > 0 {
            let current = self.job.buffered_bytes.load(Ordering::Relaxed);
            self.job
                .buffered_bytes
                .store(current.saturating_sub(freed), Ordering::Relaxed);
        }
        self.cond.notify_all();
    }
}

fn download_segment_retry(seg: &Segment, job: &Arc<MkvJob>) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for attempt in 0..STREAM_RETRIES {
        if job.cancel_flag.load(Ordering::SeqCst) {
            return Err("cancelled".to_string());
        }
        match download_segment(seg, job) {
            Ok(bytes) => return Ok(bytes),
            Err(e) => {
                last = e;
                std::thread::sleep(Duration::from_millis(400 * (attempt as u64 + 1)));
            }
        }
    }
    Err(if last.is_empty() {
        "download failed".to_string()
    } else {
        last
    })
}

fn download_segment(seg: &Segment, job: &Arc<MkvJob>) -> Result<Vec<u8>, String> {
    let mut req = SEG_CLIENT.get(&seg.url);
    req = req.header("User-Agent", hdr(&job.headers, "user-agent").unwrap_or(DEFAULT_UA));
    for (k, v) in &job.headers {
        if k.eq_ignore_ascii_case("user-agent") || k.eq_ignore_ascii_case("range") {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            k.parse::<reqwest::header::HeaderName>(),
            v.parse::<reqwest::header::HeaderValue>(),
        ) {
            req = req.header(name, value);
        }
    }
    if let Some((off, len)) = seg.range {
        req = req.header("Range", format!("bytes={}-{}", off, off + len - 1));
    }

    let resp = req.send().map_err(|e| e.to_string())?;
    let status = resp.status();
    let mut bytes = resp.bytes().map_err(|e| e.to_string())?.to_vec();

    if let Some((off, len)) = seg.range {
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            let off = off as usize;
            if off >= bytes.len() {
                bytes.clear();
            } else {
                bytes = bytes[off..].to_vec();
            }
        }
        bytes.truncate(len as usize);
    }

    if bytes.is_empty() {
        return Err("empty segment".to_string());
    }
    job.download_bytes.fetch_add(bytes.len(), Ordering::Relaxed);
    Ok(bytes)
}

// ══════════════════════════════════════════════════════════════════════════════
//  LOOPBACK HTTP SERVER (playlist + buffered segments)
// ══════════════════════════════════════════════════════════════════════════════

/// Loopback HTTP server exposing the RAM buffer to ffmpeg.
pub struct MemHlsServer {
    stop: Arc<AtomicBool>,
    url: String,
}

impl MemHlsServer {
    fn start(
        playlist_text: &str,
        names: Vec<String>,
        store: Arc<SegmentBuffer>,
        token: &str,
    ) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;

        let playlist_path = format!("{}/playlist.m3u8", token);
        let playlist_bytes = Arc::new(playlist_text.as_bytes().to_vec());
        let mut name_map = HashMap::new();
        for (i, name) in names.into_iter().enumerate() {
            name_map.insert(format!("{}/{}", token, name), i);
        }
        let name_map = Arc::new(name_map);
        let stop = Arc::new(AtomicBool::new(false));
        let url = format!("http://127.0.0.1:{}/{}", port, playlist_path);

        let stop_thread = stop.clone();
        let playlist_thread = playlist_bytes.clone();
        let names_thread = name_map.clone();
        std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let store = store.clone();
                        let playlist = playlist_thread.clone();
                        let names = names_thread.clone();
                        let path = playlist_path.clone();
                        std::thread::spawn(move || {
                            handle_connection(stream, &path, &playlist, &names, &store);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Arc::new(Self { stop, url }))
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn handle_connection(
    mut stream: TcpStream,
    playlist_path: &str,
    playlist: &[u8],
    names: &HashMap<String, usize>,
    store: &Arc<SegmentBuffer>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nonblocking(false);
    let mut buf = [0u8; 8192];
    let mut used = 0;
    loop {
        if used >= buf.len() {
            break;
        }
        match stream.read(&mut buf[used..]) {
            Ok(0) => break,
            Ok(n) => {
                used += n;
                if buf[..used].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }

    let request = String::from_utf8_lossy(&buf[..used]);
    let first = request.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path
        .split(['?', '#'])
        .next()
        .unwrap_or("/")
        .trim_start_matches('/');
    let head_only = method.eq_ignore_ascii_case("HEAD");

    if path == playlist_path {
        respond(
            &mut stream,
            200,
            "application/vnd.apple.mpegurl",
            playlist,
            head_only,
        );
        return;
    }

    if let Some(&idx) = names.get(path) {
        match store.get(idx, STREAM_WAIT) {
            Ok(data) => {
                let ctype = if path.to_ascii_lowercase().ends_with(".m4s")
                    || path.to_ascii_lowercase().ends_with(".mp4")
                    || path.to_ascii_lowercase().ends_with(".m4a")
                {
                    "video/mp4"
                } else {
                    "video/mp2t"
                };
                respond(&mut stream, 200, ctype, &data, head_only);
                if !head_only {
                    store.mark_served(idx);
                }
            }
            Err(e) => {
                eprintln!("[native_host] segment {} unavailable: {}", idx, e);
                respond(&mut stream, 502, "text/plain", e.as_bytes(), head_only);
            }
        }
        return;
    }

    respond(&mut stream, 404, "text/plain", b"not found", head_only);
}

fn respond(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8], head_only: bool) {
    let reason = match code {
        200 => "OK",
        404 => "Not Found",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.0 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        code,
        reason,
        ctype,
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    if !head_only {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

// ══════════════════════════════════════════════════════════════════════════════
//  DURATION PROBES
// ══════════════════════════════════════════════════════════════════════════════

/// Best-effort duration of an HLS playlist (already-resolved media playlist).
fn probe_hls_duration(job: &Arc<MkvJob>, url: &str) {
    if let Ok((media_url, text)) = resolve_hls_media(url, &job.headers, 0) {
        let info = parse_media_playlist(&text, &media_url);
        *job.duration.lock().unwrap_or_else(|e| e.into_inner()) = if info.duration > 0.0 { Some(info.duration) } else { None };
        job.live.store(info.live, Ordering::Relaxed);
    }
}

/// Best-effort duration of a direct media file (ffprobe next to ffmpeg).
fn probe_media_duration(job: &Arc<MkvJob>, url: &str, ffmpeg_path: &Path) {
    let probe = {
        let sibling = ffmpeg_path.with_file_name("ffprobe.exe");
        if sibling.is_file() {
            Some(sibling)
        } else {
            which::which("ffprobe").ok()
        }
    };
    let Some(probe) = probe else {
        return;
    };

    let mut cmd = Command::new(probe);
    cmd.arg("-v").arg("error");
    if let Some(ua) = hdr(&job.headers, "user-agent") {
        cmd.arg("-user_agent").arg(ua);
    }
    if let Some(referer) = hdr(&job.headers, "referer").or_else(|| hdr(&job.headers, "referrer")) {
        cmd.arg("-headers").arg(format!("Referer: {}\r\n", referer));
    }
    cmd.arg("-show_entries")
        .arg("format=duration")
        .arg("-of")
        .arg("default=nw=1:nk=1")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    if let Ok(output) = cmd.output() {
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some(line) = text.lines().map(|l| l.trim()).find(|l| !l.is_empty()) {
            if let Ok(dur) = line.parse::<f64>() {
                if dur > 0.0 {
                    *job.duration.lock().unwrap_or_else(|e| e.into_inner()) = Some(dur);
                }
            }
        }
    }
}
