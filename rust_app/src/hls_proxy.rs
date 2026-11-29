//! HLS Reverse Proxy for DLNA Streaming
//!
//! Educational notes:
//! - Smart TVs with DLNA often fail to play HLS streams that require specific HTTP headers
//!   (e.g., custom Referer, User-Agent, authentication cookies) or HTTPS certificates not
//!   trusted by older TV firmware.
//! - This module runs an HTTP server (default port 8085) acting as a transparent reverse proxy.
//! - When the TV requests `/proxy?url=<encoded_url>`, the proxy fetches the resource upstream,
//!   rewrites child M3U8 URLs to route back through the proxy, and streams media segments
//!   chunk-by-chunk to the TV.
//! - Implements real-time bandwidth metering over a 3-second sliding window.
//!
//! RAM Buffer (slow-connection mode):
//! - When `hls_buffer_secs > 0`, the proxy pre-fetches upcoming HLS segments into RAM.
//! - After every M3U8 playlist response, it schedules a background task that downloads
//!   the next N segments (enough to cover `hls_buffer_secs` of playback) in parallel.
//! - Segment hits are served instantly from an in-memory LRU-style cache keyed by URL.
//! - The cache is bounded: segments older than the last playlist refresh are evicted
//!   to keep peak RSS reasonable (typically < 50 MB for a 10-second HD buffer).

use crate::dlna::is_dlna_available;
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::header::{HeaderValue, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use regex::Regex;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Mutex, RwLock};

// ── Segment RAM cache ──────────────────────────────────────────────────────
//
// A simple generation-based cache: each playlist refresh bumps `generation`.
// Entries from old generations are evicted lazily when the cache is queried,
// keeping memory bounded without a background GC task.

/// One cached HLS segment: its raw bytes and the playlist generation it belongs to.
#[derive(Clone)]
struct CachedSegment {
    data: Bytes,
    generation: u64, // matches SegmentCache::generation at insertion time
}

/// In-memory segment store shared between the prefetch task and request handlers.
struct SegmentCache {
    entries: HashMap<String, CachedSegment>,
    generation: u64,
}

impl SegmentCache {
    fn new() -> Self {
        Self { entries: HashMap::new(), generation: 0 }
    }

    /// Bump generation so stale entries from the previous playlist are ignored.
    fn next_generation(&mut self) {
        self.generation += 1;
        // Evict all entries from previous generations to free RAM promptly.
        let cur = self.generation;
        self.entries.retain(|_, v| v.generation == cur);
    }

    /// Store a fetched segment under the current generation.
    fn insert(&mut self, url: String, data: Bytes) {
        self.entries.insert(url, CachedSegment { data, generation: self.generation });
    }

    /// Return cached bytes only if they belong to the current generation.
    fn get(&self, url: &str) -> Option<Bytes> {
        self.entries
            .get(url)
            .filter(|e| e.generation == self.generation)
            .map(|e| e.data.clone())
    }
}

static URI_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"URI="([^"]+)""#).unwrap());
static SUB_DEFAULT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bDEFAULT=\w+").unwrap());
static SUB_AUTOSELECT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bAUTOSELECT=\w+").unwrap());

/// Resolves a relative URL against a base URL, returning an absolute URL.
pub fn resolve_abs_url(url: &str, base: &str) -> String {
    if url.starts_with("http://") || url.starts_with("https://") {
        return url.to_string();
    }
    if let Ok(base_parsed) = reqwest::Url::parse(base) {
        if let Ok(joined) = base_parsed.join(url) {
            return joined.to_string();
        }
    }
    url.to_string()
}

/// Rewrites the ffmpeg-generated playlist so every segment is fetched through
/// this proxy (and therefore counted in the transfer statistics).
fn rewrite_h265_playlist(text: &str, base_url: &str) -> String {
    let mut out = Vec::new();
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() {
            out.push(String::new());
        } else if s.starts_with('#') {
            if s.contains("URI=\"") {
                let rewritten = URI_RE
                    .replace_all(line, |caps: &regex::Captures| {
                        let uri = &caps[1];
                        if uri.starts_with("http://")
                            || uri.starts_with("https://")
                            || uri.starts_with("data:")
                        {
                            format!(r#"URI="{}""#, uri)
                        } else {
                            format!(r#"URI="{}{}""#, base_url, uri)
                        }
                    })
                    .to_string();
                out.push(rewritten);
            } else {
                out.push(line.to_string());
            }
        } else if s.starts_with("http://") || s.starts_with("https://") {
            out.push(line.to_string());
        } else {
            out.push(format!("{}{}", base_url, s));
        }
    }
    out.join("\n")
}

/// Short collision-resistant token used to namespace a transcode session.
fn unique_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{:x}{:x}",
        stamp,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Statistics snapshot returned to the browser extension overlay.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProxyStats {
    pub bytes_sent: u64,
    pub requests: u64,
    pub active_connections: usize,
    pub speed_bps: u64,
    pub elapsed: u64,
}

/// A whole-stream H.265 transcode session.
///
/// ffmpeg reads the upstream HLS stream at native speed (`-re`) and writes a
/// fresh HEVC/MPEG-TS HLS playlist into a temporary directory. The proxy serves
/// those files to the TV, so the renderer never has to decode the original
/// codec (and the LAN only carries the smaller HEVC bitrate).
struct H265Session {
    token: String,
    dir: PathBuf,
    child: Child,
}

struct ProxyState {
    computer_ip: String,
    port: u16,
    session_url: Option<String>,
    session_headers: HashMap<String, String>,
    selected_variant: Option<String>,
    master_text: Option<String>,
    bytes_sent: u64,
    requests: u64,
    active_connections: usize,
    speed_buf: Vec<(Instant, usize)>,
    started_at: Instant,
    /// RAM buffer depth in seconds (0 = disabled). Clamped to 5–10 s when non-zero.
    buffer_secs: u8,
    /// In-memory cache for pre-fetched HLS segments.
    seg_cache: SegmentCache,
    /// Reuse one pooled client so keep-alive sessions stay warm.
    client: reqwest::Client,
    /// Play-proxy mode: keep the upstream session alive while casting.
    keep_alive: bool,
    /// Play-proxy mode: serve an ffmpeg-generated H.265 variant.
    transcode_h265: bool,
    /// Active H.265 transcode, if any.
    h265: Option<H265Session>,
}

fn build_upstream_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(120))
        .pool_max_idle_per_host(16)
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

impl ProxyState {
    fn new(computer_ip: String, port: u16, buffer_secs: u8) -> Self {
        Self {
            computer_ip,
            port,
            session_url: None,
            session_headers: HashMap::new(),
            selected_variant: None,
            master_text: None,
            bytes_sent: 0,
            requests: 0,
            active_connections: 0,
            speed_buf: Vec::new(),
            started_at: Instant::now(),
            buffer_secs,
            seg_cache: SegmentCache::new(),
            client: build_upstream_client(),
            keep_alive: false,
            transcode_h265: false,
            h265: None,
        }
    }

    fn prx_url(&self, raw_url: &str) -> String {
        let encoded: String = form_urlencoded::byte_serialize(raw_url.as_bytes()).collect();
        format!("http://{}:{}/proxy?url={}", self.computer_ip, self.port, encoded)
    }

    /// URL the TV should open for the current session.
    fn session_entry_url(&self, raw_url: &str) -> String {
        if let Some(h) = &self.h265 {
            return format!(
                "http://{}:{}/h265/{}/index.m3u8",
                self.computer_ip, self.port, h.token
            );
        }
        self.prx_url(raw_url)
    }

    /// Kills the transcode process (if any) and removes its temporary files.
    fn stop_h265(&mut self) {
        if let Some(mut session) = self.h265.take() {
            let _ = session.child.kill();
            let _ = session.child.wait();
            let _ = std::fs::remove_dir_all(&session.dir);
        }
    }

    fn record_transfer(&mut self, bytes: usize) {
        let now = Instant::now();
        self.bytes_sent += bytes as u64;
        self.speed_buf.push((now, bytes));

        let cutoff = now.checked_sub(Duration::from_secs(3)).unwrap_or(now);
        self.speed_buf.retain(|(t, _)| *t >= cutoff);
    }

    fn get_stats(&mut self) -> ProxyStats {
        let now = Instant::now();
        let cutoff = now.checked_sub(Duration::from_secs(3)).unwrap_or(now);
        self.speed_buf.retain(|(t, _)| *t >= cutoff);

        let sum_bytes: usize = self.speed_buf.iter().map(|(_, b)| *b).sum();
        let speed = (sum_bytes as f64 / 3.0) as u64;

        ProxyStats {
            bytes_sent: self.bytes_sent,
            requests: self.requests,
            active_connections: self.active_connections,
            speed_bps: speed,
            elapsed: self.started_at.elapsed().as_secs(),
        }
    }
}

/// Shared proxy controller handle.
#[derive(Clone)]
pub struct HlsProxy {
    state: Arc<RwLock<ProxyState>>,
    stop_tx: Arc<Mutex<Option<broadcast::Sender<()>>>>,
}

/// Process-wide mirror of `is_running()` for synchronous callers (tray menu).
static PROXY_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True once `startHLSProxy` created a session (Python's `_hls_proxy is not None`).
///
/// The listener itself also serves `/echo`, so it can be up without a session.
static PROXY_SESSION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True while the HLS proxy listener is accepting connections.
pub fn proxy_active() -> bool {
    PROXY_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Convenience alias to check if the HTTP/proxy server is currently running.
#[allow(dead_code)]
pub fn is_proxy_running() -> bool {
    proxy_active()
}

/// True while a proxy session is active (drives `getProxyStats` success).
pub fn proxy_session_active() -> bool {
    PROXY_SESSION.load(std::sync::atomic::Ordering::Relaxed)
}

/// True when the installed ffmpeg build can encode H.265/HEVC.
///
/// Checked once and cached: the settings checkbox is only offered when this is
/// true, and `startHLSProxy` falls back to the transparent proxy otherwise.
pub fn h265_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let Some(ffmpeg) = crate::mkv_remux::find_ffmpeg() else {
            return false;
        };
        let mut cmd = Command::new(ffmpeg);
        cmd.arg("-hide_banner").arg("-encoders");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        match cmd.output() {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
                text.contains("libx265") || text.contains(" hevc ")
            }
            Err(_) => false,
        }
    })
}

/// Global atomic flag caching whether a VPN interface is active.
static VPN_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[allow(dead_code)]
pub fn is_vpn_active() -> bool {
    VPN_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Probes the network routing table to detect if outbound internet traffic routes through a VPN interface.
pub fn detect_vpn_active(lan_ip: &str) -> bool {
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:53").is_ok() {
            if let Ok(local_addr) = socket.local_addr() {
                let outbound_ip = local_addr.ip().to_string();
                if !lan_ip.is_empty() && outbound_ip != lan_ip && !outbound_ip.starts_with("127.") {
                    return true;
                }
            }
        }
    }
    false
}

/// Marks whether `startHLSProxy` created an active session.
pub fn set_proxy_session(active: bool) {
    PROXY_SESSION.store(active, std::sync::atomic::Ordering::Relaxed);
}

/// JSON body served by `/echo` (host liveness, DLNA availability, and VPN active status).
fn echo_body() -> Bytes {
    let lan_ip = crate::config::detect_lan_ip();
    let vpn = detect_vpn_active(&lan_ip);
    VPN_ACTIVE.store(vpn, std::sync::atomic::Ordering::Relaxed);

    Bytes::from(
        serde_json::json!({
            "id": "STP Host",
            "dlnaAvailable": is_dlna_available(),
            "vpnActive": vpn
        })
        .to_string(),
    )
}

fn echo_response() -> Response<BoxBody<Bytes, Infallible>> {
    let body = echo_body();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json")
        .header(CONTENT_LENGTH, body.len().to_string())
        .body(Full::new(body).map_err(|e| match e {}).boxed())
        .unwrap()
}

fn text_response(status: StatusCode, text: &'static str) -> Response<BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::from(text)).map_err(|e| match e {}).boxed())
        .unwrap()
}

/// HTTP `/echo` and background server listening on 0.0.0.0:8085
///
/// Binds 0.0.0.0:8085 so that both localhost (127.0.0.1) and LAN clients
/// (e.g. Android phone over Wi-Fi) can probe /echo and stream media.
pub async fn start_echo_server() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listener = TcpListener::bind(("0.0.0.0", 8085)).await?;
    PROXY_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                let service = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    if req.uri().path() == "/echo" {
                        Ok::<_, Infallible>(echo_response())
                    } else {
                        Ok::<_, Infallible>(text_response(StatusCode::NOT_FOUND, "Not Found"))
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, service).await;
            });
        }
    });
    Ok(())
}

/// True when the configured address cannot host a LAN proxy (single listener case).
pub fn is_loopback_ip(ip: &str) -> bool {
    let ip = ip.trim();
    ip.is_empty() || ip == "127.0.0.1" || ip.eq_ignore_ascii_case("localhost")
}

impl HlsProxy {
    pub fn new(computer_ip: String, port: u16, buffer_secs: u8) -> Self {
        // Clamp buffer depth to the allowed 5–10 s range (0 means disabled).
        let clamped = if buffer_secs == 0 { 0 } else { buffer_secs.clamp(5, 10) };
        Self {
            state: Arc::new(RwLock::new(ProxyState::new(computer_ip, port, clamped))),
            stop_tx: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn is_running(&self) -> bool {
        self.stop_tx.lock().await.is_some()
    }

    pub async fn url_for(&self, raw_url: &str) -> String {
        self.state.read().await.session_entry_url(raw_url)
    }

    /// Applies the two play-proxy modes read from config when a cast starts.
    pub async fn set_modes(&self, keep_alive: bool, transcode_h265: bool) {
        let mut st = self.state.write().await;
        st.keep_alive = keep_alive;
        st.transcode_h265 = transcode_h265;
        // Leaving transcode mode should tear down a running ffmpeg immediately.
        if !transcode_h265 {
            st.stop_h265();
        }
    }

    pub async fn get_stats(&self) -> ProxyStats {
        self.state.write().await.get_stats()
    }

    /// Updates the RAM buffer depth at runtime (called when settings change).
    /// Pass 0 to disable buffering entirely.
    pub async fn set_buffer_secs(&self, secs: u8) {
        let clamped = if secs == 0 { 0 } else { secs.clamp(5, 10) };
        self.state.write().await.buffer_secs = clamped;
    }

    /// Configures a new streaming session, pre-fetching the master playlist and selecting the best quality.
    pub async fn new_session(&self, url: &str, headers: Option<HashMap<String, String>>) {
        let hdrs = headers.unwrap_or_default();
        let (client, transcode) = {
            let mut st = self.state.write().await;
            st.stop_h265();
            st.session_url = Some(url.to_string());
            st.session_headers = hdrs.clone();
            st.bytes_sent = 0;
            st.requests = 0;
            st.active_connections = 0;
            st.speed_buf.clear();
            st.started_at = Instant::now();
            st.selected_variant = None;
            st.master_text = None;
            // Reset segment RAM cache for the new session.
            st.seg_cache = SegmentCache::new();
            (st.client.clone(), st.transcode_h265)
        };

        let mut transcoding = false;
        if transcode {
            // Pick the highest-quality variant ourselves. ffmpeg's HLS demuxer
            // exposes every variant as a separate stream, so `-map 0:v:0` would
            // otherwise select the first (usually lowest-bitrate) rendition.
            let target = match Self::select_best_variant(&client, url, &hdrs).await {
                Ok((Some(best), _)) => best,
                _ => url.to_string(),
            };
            match Self::start_h265(&target, &hdrs) {
                Ok(session) => {
                    self.state.write().await.h265 = Some(session);
                    transcoding = true;
                }
                Err(e) => {
                    // Never break playback because transcoding is unavailable:
                    // fall back to the transparent proxy path.
                    eprintln!("[H265] Transcode unavailable, using direct proxy: {}", e);
                }
            }
        }

        // Fetch master playlist once to extract optimal variant stream. This is
        // unnecessary when ffmpeg is already transcoding the master itself.
        if !transcoding {
            if let Ok((best_variant, master_text)) =
                Self::select_best_variant(&client, url, &hdrs).await
            {
                let mut st2 = self.state.write().await;
                st2.selected_variant = best_variant;
                st2.master_text = Some(master_text);
            }
        }

        if self.state.read().await.keep_alive {
            Self::spawn_keep_alive(self.state.clone(), url.to_string());
        }
    }

    /// Background ping that keeps an upstream playback session from expiring.
    fn spawn_keep_alive(state: Arc<RwLock<ProxyState>>, session_url: String) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let (client, headers, active, target) = {
                    let st = state.read().await;
                    (
                        st.client.clone(),
                        st.session_headers.clone(),
                        st.keep_alive
                            && st.session_url.as_deref() == Some(session_url.as_str()),
                        st.selected_variant
                            .clone()
                            .unwrap_or_else(|| session_url.clone()),
                    )
                };
                if !active {
                    break;
                }

                let mut req = client
                    .get(&target)
                    .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:145.0)")
                    .header("Accept-Encoding", "identity");
                for (k, v) in &headers {
                    if let (Ok(h_name), Ok(h_val)) = (
                        k.parse::<reqwest::header::HeaderName>(),
                        v.parse::<reqwest::header::HeaderValue>(),
                    ) {
                        req = req.header(h_name, h_val);
                    }
                }
                // Drop the body immediately; the request itself is the keep-alive.
                let _ = req.send().await;
            }
        });
    }

    /// Spawns ffmpeg to convert the whole upstream stream into HEVC HLS.
    fn start_h265(
        url: &str,
        headers: &HashMap<String, String>,
    ) -> Result<H265Session, String> {
        let ffmpeg = crate::mkv_remux::find_ffmpeg()
            .ok_or_else(|| "ffmpeg not found".to_string())?;

        let token = format!("{}_{}", std::process::id(), unique_token());
        let dir = std::env::temp_dir().join(format!("stp_h265_{}", token));
        std::fs::create_dir_all(&dir).map_err(|e| format!("temp dir: {}", e))?;
        let log_path = dir.join("ffmpeg.log");
        let log = std::fs::File::create(&log_path).map_err(|e| format!("log: {}", e))?;

        let mut cmd = Command::new(&ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-nostdin");

        let mut hdr = String::new();
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("connection")
                || k.eq_ignore_ascii_case("host")
                || k.eq_ignore_ascii_case("content-length")
            {
                continue;
            }
            hdr.push_str(k);
            hdr.push_str(": ");
            hdr.push_str(v);
            hdr.push_str("\r\n");
        }
        if !hdr.is_empty() {
            cmd.arg("-headers").arg(hdr);
        }

        cmd.arg("-re")
            .arg("-i")
            .arg(url)
            .arg("-map")
            .arg("0:v:0?")
            .arg("-map")
            .arg("0:a:0?")
            .arg("-c:v")
            .arg("libx265")
            .arg("-preset")
            .arg("ultrafast")
            .arg("-crf")
            .arg("26")
            .arg("-pix_fmt")
            .arg("yuv420p")
            .arg("-force_key_frames")
            .arg("expr:gte(t,n_forced*4)")
            .arg("-x265-params")
            .arg("log-level=error")
            .arg("-c:a")
            .arg("aac")
            .arg("-b:a")
            .arg("128k")
            .arg("-ac")
            .arg("2")
            .arg("-sn")
            .arg("-dn")
            .arg("-f")
            .arg("hls")
            .arg("-hls_time")
            .arg("4")
            .arg("-hls_list_size")
            .arg("0")
            .arg("-hls_flags")
            .arg("independent_segments")
            .arg("-hls_segment_filename")
            .arg(dir.join("seg_%05d.ts"))
            .arg(dir.join("index.m3u8"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log));

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }

        let child = cmd.spawn().map_err(|e| format!("spawn: {}", e))?;
        Ok(H265Session { token, dir, child })
    }

    async fn select_best_variant(
        client: &reqwest::Client,
        master_url: &str,
        headers: &HashMap<String, String>,
    ) -> Result<(Option<String>, String), Box<dyn std::error::Error + Send + Sync>> {
        let mut req = client.get(master_url);
        req = req.header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:145.0)");
        req = req.header("Accept-Encoding", "identity");
        for (k, v) in headers {
            if let (Ok(h_name), Ok(h_val)) = (
                k.parse::<reqwest::header::HeaderName>(),
                v.parse::<reqwest::header::HeaderValue>(),
            ) {
                req = req.header(h_name, h_val);
            }
        }

        let resp = req.send().await?;
        let text = resp.text().await?;

        // Scan master playlist for #EXT-X-STREAM-INF variants
        let mut variants: Vec<(u64, u32, String)> = Vec::new();
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0;
        let bw_re = Regex::new(r"BANDWIDTH=(\d+)").unwrap();
        let res_re = Regex::new(r"RESOLUTION=\d+x(\d+)").unwrap();

        while i < lines.len() {
            let s = lines[i].trim();
            if s.starts_with("#EXT-X-STREAM-INF:") {
                let bw: u64 = bw_re.captures(s).and_then(|c| c[1].parse().ok()).unwrap_or(0);
                let height: u32 = res_re.captures(s).and_then(|c| c[1].parse().ok()).unwrap_or(0);

                let mut j = i + 1;
                while j < lines.len() && (lines[j].trim().is_empty() || lines[j].trim().starts_with('#')) {
                    j += 1;
                }
                if j < lines.len() {
                    let var_url = resolve_abs_url(lines[j].trim(), master_url);
                    variants.push((bw, height, var_url));
                }
                i = j + 1;
                continue;
            }
            i += 1;
        }

        if let Some((_, _, best_url)) = variants.into_iter().max_by_key(|(bw, h, _)| (*bw, *h)) {
            Ok((Some(best_url), text))
        } else {
            Ok((None, text))
        }
    }

    /// Rewrites master playlist in single-pass O(n), keeping only the selected variant.
    fn rewrite_master_for_variant(master_text: &str, base_url: &str, selected_variant: &str, state: &ProxyState) -> String {
        let lines: Vec<&str> = master_text.lines().collect();
        let mut out = Vec::new();
        let selected_abs = resolve_abs_url(selected_variant, base_url);
        let mut i = 0;

        while i < lines.len() {
            let s = lines[i].trim();

            if s.starts_with("#EXT-X-MEDIA:") && s.contains("URI=") {
                let rewritten = URI_RE.replace(lines[i], |caps: &regex::Captures| {
                    let full_uri = resolve_abs_url(&caps[1], base_url);
                    format!(r#"URI="{}""#, state.prx_url(&full_uri))
                });
                let mut line_str = rewritten.to_string();
                if s.contains("TYPE=SUBTITLES") {
                    if line_str.contains("DEFAULT=") {
                        line_str = SUB_DEFAULT_RE.replace(&line_str, "DEFAULT=YES").to_string();
                    } else {
                        line_str.push_str(",DEFAULT=YES");
                    }
                    if line_str.contains("AUTOSELECT=") {
                        line_str = SUB_AUTOSELECT_RE.replace(&line_str, "AUTOSELECT=YES").to_string();
                    } else {
                        line_str.push_str(",AUTOSELECT=YES");
                    }
                }
                out.push(line_str);
                i += 1;
                continue;
            }

            if s.starts_with("#EXT-X-STREAM-INF:") {
                let mut j = i + 1;
                while j < lines.len() && (lines[j].trim().is_empty() || lines[j].trim().starts_with('#')) {
                    j += 1;
                }
                if j < lines.len() {
                    let abs_url = resolve_abs_url(lines[j].trim(), base_url);
                    if abs_url == selected_abs {
                        out.push(lines[i].to_string());
                        out.push(state.prx_url(&abs_url));
                    }
                }
                i = j + 1;
                continue;
            }

            if s.starts_with('#') {
                out.push(lines[i].to_string());
            }
            i += 1;
        }

        out.join("\n")
    }

    /// Rewrites all URLs in a media playlist to route through the proxy.
    fn rewrite_m3u8(text: &str, base_url: &str, state: &ProxyState) -> String {
        let mut out = Vec::new();
        for line in text.lines() {
            let s = line.trim();
            if s.starts_with("#EXT-X-MEDIA:") && s.contains("URI=") {
                let rewritten = URI_RE.replace(line, |caps: &regex::Captures| {
                    let full = resolve_abs_url(&caps[1], base_url);
                    format!(r#"URI="{}""#, state.prx_url(&full))
                });
                let mut line_str = rewritten.to_string();
                if s.contains("TYPE=SUBTITLES") {
                    if line_str.contains("DEFAULT=") {
                        line_str = SUB_DEFAULT_RE.replace(&line_str, "DEFAULT=YES").to_string();
                    } else {
                        line_str.push_str(",DEFAULT=YES");
                    }
                    if line_str.contains("AUTOSELECT=") {
                        line_str = SUB_AUTOSELECT_RE.replace(&line_str, "AUTOSELECT=YES").to_string();
                    } else {
                        line_str.push_str(",AUTOSELECT=YES");
                    }
                }
                out.push(line_str);
                continue;
            }

            if s.starts_with('#') && s.contains("URI=") {
                let rewritten = URI_RE.replace(line, |caps: &regex::Captures| {
                    let full = resolve_abs_url(&caps[1], base_url);
                    format!(r#"URI="{}""#, state.prx_url(&full))
                });
                out.push(rewritten.to_string());
                continue;
            }

            if !s.is_empty() && !s.starts_with('#') {
                let abs_url = resolve_abs_url(s, base_url);
                out.push(state.prx_url(&abs_url));
                continue;
            }

            out.push(line.to_string());
        }
        out.join("\n")
    }

    /// Starts the asynchronous HTTP proxy server on the configured LAN address.
    ///
    /// Binding the configured `computer_ip` (not `0.0.0.0`) mirrors the Python
    /// build and is what lets a browser-spawned host start the proxy while the
    /// tray instance already holds `127.0.0.1:8085` for `/echo`: Windows allows
    /// a specific-address bind next to a loopback-only listener, not next to a
    /// wildcard one.
    pub async fn start(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut lock = self.stop_tx.lock().await;
        if lock.is_some() {
            return Ok(());
        }

        let (port, ip) = {
            let st = self.state.read().await;
            (st.port, st.computer_ip.clone())
        };
        let bind_ip = if ip.trim().is_empty() || ip.trim() == "0.0.0.0" {
            "0.0.0.0".to_string()
        } else {
            ip.trim().to_string()
        };
        let addr: SocketAddr = format!("{}:{}", bind_ip, port)
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], port)));
        let listener = TcpListener::bind(addr).await?;

        let (tx, mut rx) = broadcast::channel(1);
        *lock = Some(tx);
        PROXY_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);

        let this = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    accept_res = listener.accept() => {
                        if let Ok((stream, _)) = accept_res {
                            let io = TokioIo::new(stream);
                            let proxy_clone = this.clone();
                            tokio::spawn(async move {
                                let service = service_fn(move |req| {
                                    let p = proxy_clone.clone();
                                    async move { p.handle_request(req).await }
                                });
                                let _ = http1::Builder::new().serve_connection(io, service).await;
                            });
                        }
                    }
                    _ = rx.recv() => {
                        break;
                    }
                }
            }
        });

        Ok(())
    }

    /// Stops the listener entirely (matches Python's `HLSProxy.stop()`).
    ///
    /// The short wait lets the accept task drop the socket so a following
    /// `start()` (e.g. the loopback-only `/echo` fallback) can re-bind it.
    pub async fn stop(&self) {
        let mut lock = self.stop_tx.lock().await;
        if let Some(tx) = lock.take() {
            let _ = tx.send(());
        }
        drop(lock);
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let mut st = self.state.write().await;
            st.stop_h265();
            st.session_url = None;
            st.session_headers.clear();
            st.selected_variant = None;
            st.master_text = None;
        }
        PROXY_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        set_proxy_session(false);
    }

    async fn handle_request(
        &self,
        req: Request<hyper::body::Incoming>,
    ) -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
        let path = req.uri().path();

        // 1. Background echo check endpoint: /echo
        if path == "/echo" {
            return Ok(echo_response());
        }

        // 2. H.265 transcode session: /h265/<token>/<file>
        if let Some(rest) = path.strip_prefix("/h265/") {
            return Ok(self.serve_h265(rest).await);
        }

        // 3. Reverse proxy endpoint: /proxy?url=<target_url>
        if path != "/proxy" || req.method() != Method::GET {
            return Ok(text_response(StatusCode::NOT_FOUND, "Not Found"));
        }

        // A listener kept alive for /echo on a loopback-only host must not act
        // as an open proxy before/after a cast session (Python's proxy server
        // simply is not listening then).
        if self.state.read().await.session_url.is_none() {
            return Ok(text_response(StatusCode::NOT_FOUND, "Proxy session not active"));
        }

        let query = req.uri().query().unwrap_or_default();
        let mut target_url = None;
        for (k, v) in form_urlencoded::parse(query.as_bytes()) {
            if k == "url" {
                target_url = Some(v.to_string());
                break;
            }
        }

        let url = match target_url {
            Some(u) => u,
            None => {
                let resp = Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(Full::new(Bytes::from("Missing url parameter")).map_err(|e| match e {}).boxed())
                    .unwrap();
                return Ok(resp);
            }
        };

        {
            let mut st = self.state.write().await;
            st.requests += 1;
            st.active_connections += 1;
        }

        let res = self.serve_url(&url).await;

        {
            let mut st = self.state.write().await;
            st.active_connections = st.active_connections.saturating_sub(1);
        }

        match res {
            Ok(resp) => Ok(resp),
            Err(e) => {
                let resp = Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(Full::new(Bytes::from(format!("Proxy Error: {}", e))).map_err(|e| match e {}).boxed())
                    .unwrap();
                Ok(resp)
            }
        }
    }

    async fn serve_url(&self, url: &str) -> Result<Response<BoxBody<Bytes, Infallible>>, Box<dyn std::error::Error + Send + Sync>> {
        let (session_url, selected_variant, master_text) = {
            let st = self.state.read().await;
            (st.session_url.clone(), st.selected_variant.clone(), st.master_text.clone())
        };

        // Cache hit: serve pre-selected variant master playlist directly without upstream fetch
        if let (Some(s_url), Some(sel_var), Some(m_text)) = (session_url, selected_variant, master_text) {
            if s_url == url {
                let st = self.state.read().await;
                let rewritten = Self::rewrite_master_for_variant(&m_text, &s_url, &sel_var, &st);
                let bytes = Bytes::from(rewritten);
                drop(st);

                self.state.write().await.record_transfer(bytes.len());

                let resp = Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "application/vnd.apple.mpegurl; charset=utf-8")
                    .header(CONTENT_LENGTH, bytes.len().to_string())
                    .header(CACHE_CONTROL, "no-cache, no-store")
                    .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .body(Full::new(bytes).map_err(|e| match e {}).boxed())?;
                return Ok(resp);
            }
        }

        // ── RAM segment cache hit ─────────────────────────────────────────────
        // If the segment was pre-fetched, serve it instantly from memory without
        // any upstream network round-trip, which is exactly what helps slow TVs.
        {
            let cached = self.state.read().await.seg_cache.get(url).clone();
            if let Some(bytes) = cached {
                self.state.write().await.record_transfer(bytes.len());
                let resp = Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "video/mp2t")
                    .header(CONTENT_LENGTH, bytes.len().to_string())
                    .header(CACHE_CONTROL, "no-cache, no-store")
                    .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .body(Full::new(bytes).map_err(|e| match e {}).boxed())?;
                return Ok(resp);
            }
        }

        // Fetch upstream asset using the shared pooled client so keep-alive
        // sessions reuse the same TCP connection across playlist/segments.
        let client = self.state.read().await.client.clone();

        let mut req = client.get(url);
        req = req.header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:145.0)");
        req = req.header("Accept-Encoding", "identity");

        {
            let st = self.state.read().await;
            for (k, v) in &st.session_headers {
                if let (Ok(h_name), Ok(h_val)) = (
                    k.parse::<reqwest::header::HeaderName>(),
                    v.parse::<reqwest::header::HeaderValue>(),
                ) {
                    req = req.header(h_name, h_val);
                }
            }
        }

        let resp = req.send().await?;
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();

        let is_m3u8 = url.split('?').next().map(|p| p.to_lowercase().ends_with(".m3u8") || p.to_lowercase().ends_with(".m3u")).unwrap_or(false)
            || ctype.to_lowercase().contains("mpegurl");

        if is_m3u8 {
            let body_raw = resp.bytes().await?;
            let body_text = String::from_utf8_lossy(&body_raw);

            // Bump generation so stale prefetch entries are evicted before we kick
            // off a new batch; must happen while holding write lock.
            {
                let mut st = self.state.write().await;
                st.seg_cache.next_generation();
            }

            let st = self.state.read().await;
            let rewritten = Self::rewrite_m3u8(&body_text, url, &st);
            let buffer_secs = st.buffer_secs;
            let headers_snap = st.session_headers.clone();
            drop(st);

            // ── Kick off async prefetch if RAM buffering is enabled ───────────
            if buffer_secs > 0 {
                // Collect raw (absolute) segment URLs from the upstream playlist.
                let seg_urls = Self::extract_segment_urls(&body_text, url);
                // Estimate how many segments cover `buffer_secs`.  HLS typically
                // uses 2–10 s segments; we extract target duration from the manifest
                // but fall back to 6 s if the tag is absent.
                let seg_dur = Self::parse_target_duration(&body_text).unwrap_or(6.0);
                let want = ((buffer_secs as f64 / seg_dur).ceil() as usize).max(1).min(seg_urls.len());
                let to_prefetch: Vec<String> = seg_urls.into_iter().take(want).collect();

                let state_clone = self.state.clone();
                tokio::spawn(async move {
                    Self::prefetch_segments(state_clone, to_prefetch, headers_snap).await;
                });
            }

            let bytes = Bytes::from(rewritten);
            self.state.write().await.record_transfer(bytes.len());

            let final_resp = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/vnd.apple.mpegurl; charset=utf-8")
                .header(CONTENT_LENGTH, bytes.len().to_string())
                .header(CACHE_CONTROL, "no-cache, no-store")
                .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Full::new(bytes).map_err(|e| match e {}).boxed())?;
            Ok(final_resp)
        } else {
            // Stream raw video segment chunk-by-chunk to the TV
            let content_len = resp.content_length();
            let byte_stream = resp.bytes_stream();
            let state_clone = self.state.clone();

            let mapped_stream = async_stream::stream! {
                use futures_util::StreamExt;
                let mut stream = byte_stream;
                while let Some(chunk_res) = stream.next().await {
                    if let Ok(chunk) = chunk_res {
                        let len = chunk.len();
                        {
                            let mut st = state_clone.write().await;
                            st.record_transfer(len);
                        }
                        yield Ok(Frame::data(chunk));
                    } else {
                        break;
                    }
                }
            };

            let body = StreamBody::new(mapped_stream);
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, HeaderValue::from_str(&ctype)?)
                .header(CACHE_CONTROL, "no-cache, no-store")
                .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*");

            if let Some(cl) = content_len {
                builder = builder.header(CONTENT_LENGTH, cl.to_string());
            }

            Ok(builder.body(body.boxed())?)
        }
    }

    // ── H.265 transcode serving ────────────────────────────────────────────

    /// Serves the playlist/segments produced by the ffmpeg transcode process.
    async fn serve_h265(&self, rest: &str) -> Response<BoxBody<Bytes, Infallible>> {
        let (token, file) = match rest.split_once('/') {
            Some(parts) => parts,
            None => return text_response(StatusCode::NOT_FOUND, "Not Found"),
        };
        if file.is_empty()
            || file.contains("..")
            || file.contains('/')
            || file.contains('\\')
        {
            return text_response(StatusCode::BAD_REQUEST, "Bad Request");
        }

        let (dir, base_url) = {
            let st = self.state.read().await;
            match &st.h265 {
                Some(h) if h.token == token => (
                    h.dir.clone(),
                    format!("http://{}:{}/h265/{}/", st.computer_ip, st.port, token),
                ),
                _ => {
                    return text_response(StatusCode::NOT_FOUND, "Transcode session not active")
                }
            }
        };

        let target = dir.join(file);

        if file == "index.m3u8" {
            // ffmpeg publishes the playlist only after the first segment, so the
            // TV's very first request may arrive a moment too early.
            for _ in 0..100 {
                if target.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }

            let text = match tokio::fs::read_to_string(&target).await {
                Ok(t) => t,
                Err(_) => {
                    let log = tokio::fs::read_to_string(dir.join("ffmpeg.log"))
                        .await
                        .unwrap_or_default();
                    let tail: Vec<&str> = log.lines().rev().take(6).collect();
                    let tail: Vec<&str> = tail.into_iter().rev().collect();
                    let body = if tail.is_empty() {
                        "Transcode not ready".to_string()
                    } else {
                        format!("Transcode failed:\n{}", tail.join("\n"))
                    };
                    return Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                        .body(
                            Full::new(Bytes::from(body))
                                .map_err(|e| match e {})
                                .boxed(),
                        )
                        .unwrap();
                }
            };

            let rewritten = rewrite_h265_playlist(&text, &base_url);
            let bytes = Bytes::from(rewritten);
            self.state.write().await.record_transfer(bytes.len());

            return Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/vnd.apple.mpegurl; charset=utf-8")
                .header(CONTENT_LENGTH, bytes.len().to_string())
                .header(CACHE_CONTROL, "no-cache, no-store")
                .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(Full::new(bytes).map_err(|e| match e {}).boxed())
                .unwrap();
        }

        match tokio::fs::read(&target).await {
            Ok(bytes) => {
                self.state.write().await.record_transfer(bytes.len());
                let ctype = if file.ends_with(".ts") {
                    "video/mp2t"
                } else {
                    "application/octet-stream"
                };
                Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, ctype)
                    .header(CONTENT_LENGTH, bytes.len().to_string())
                    .header(CACHE_CONTROL, "no-cache, no-store")
                    .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .body(Full::new(Bytes::from(bytes)).map_err(|e| match e {}).boxed())
                    .unwrap()
            }
            Err(_) => text_response(StatusCode::NOT_FOUND, "Not Found"),
        }
    }

    // ── Prefetch helpers ───────────────────────────────────────────────────

    /// Parses `#EXT-X-TARGETDURATION` from a media playlist.
    fn parse_target_duration(playlist: &str) -> Option<f64> {
        for line in playlist.lines() {
            let s = line.trim();
            if let Some(rest) = s.strip_prefix("#EXT-X-TARGETDURATION:") {
                if let Ok(v) = rest.trim().parse::<f64>() {
                    return Some(v);
                }
            }
        }
        None
    }

    /// Collects absolute segment URLs from a media playlist (non-comment, non-empty lines).
    fn extract_segment_urls(playlist: &str, base_url: &str) -> Vec<String> {
        let mut urls = Vec::new();
        for line in playlist.lines() {
            let s = line.trim();
            if s.is_empty() || s.starts_with('#') {
                continue;
            }
            urls.push(resolve_abs_url(s, base_url));
        }
        urls
    }

    /// Downloads the given segment URLs in parallel and stores them in the RAM cache.
    ///
    /// Each fetch is fire-and-forget: a single segment failure is silently skipped
    /// (the TV will re-request it via the proxy, which will then fetch it live).
    async fn prefetch_segments(
        state: Arc<RwLock<ProxyState>>,
        urls: Vec<String>,
        headers: HashMap<String, String>,
    ) {
        // Snapshot the generation so we can drop stale results without a lock.
        let gen = state.read().await.seg_cache.generation;

        // Reuse the session's pooled upstream client.
        let client = state.read().await.client.clone();

        // Fan out: download all segments concurrently.
        let mut tasks = Vec::with_capacity(urls.len());
        for url in urls {
            let client = client.clone();
            let headers = headers.clone();
            tasks.push(tokio::spawn(async move {
                let mut req = client.get(&url);
                req = req.header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:145.0)");
                req = req.header("Accept-Encoding", "identity");
                for (k, v) in &headers {
                    if let (Ok(h_name), Ok(h_val)) = (
                        k.parse::<reqwest::header::HeaderName>(),
                        v.parse::<reqwest::header::HeaderValue>(),
                    ) {
                        req = req.header(h_name, h_val);
                    }
                }
                let bytes = req.send().await.ok()?.bytes().await.ok()?;
                Some((url, bytes))
            }));
        }

        // Collect results and populate the cache, but only if the session generation
        // hasn't changed (i.e. the TV hasn't moved to a new playlist yet).
        for task in tasks {
            if let Ok(Some((url, data))) = task.await {
                let mut st = state.write().await;
                // Guard: drop the result if a newer playlist already bumped the generation.
                if st.seg_cache.generation == gen {
                    st.seg_cache.insert(url, data);
                }
            }
        }
    }
}
