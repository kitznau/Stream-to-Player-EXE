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

use crate::dlna::is_dlna_available;
use bytes::Bytes;
use form_urlencoded;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::header::{HeaderValue, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use hyper::server::conn::http1;
use http_body_util::combinators::BoxBody;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use regex::Regex;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::io::SeekFrom;
use std::time::{Duration, Instant};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Mutex, RwLock};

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

/// Statistics snapshot returned to the browser extension overlay.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProxyStats {
    pub bytes_sent: u64,
    pub requests: u64,
    pub active_connections: usize,
    pub speed_bps: u64,
    pub elapsed: u64,
}

struct ProxyState {
    computer_ip: String,
    port: u16,
    session_url: Option<String>,
    session_headers: HashMap<String, String>,
    selected_variant: Option<String>,
    master_text: Option<String>,
    keep_alive: bool,
    keep_alive_gen: u64,
    bytes_sent: u64,
    requests: u64,
    active_connections: usize,
    speed_buf: Vec<(Instant, usize)>,
    started_at: Instant,
}

impl ProxyState {
    fn new(computer_ip: String, port: u16) -> Self {
        Self {
            computer_ip,
            port,
            session_url: None,
            session_headers: HashMap::new(),
            selected_variant: None,
            master_text: None,
            // Playback keep-alive is always on.
            keep_alive: true,
            keep_alive_gen: 0,
            bytes_sent: 0,
            requests: 0,
            active_connections: 0,
            speed_buf: Vec::new(),
            started_at: Instant::now(),
        }
    }

    fn prx_url(&self, raw_url: &str) -> String {
        let encoded: String = form_urlencoded::byte_serialize(raw_url.as_bytes()).collect();
        format!("http://{}:{}/proxy?url={}", self.computer_ip, self.port, encoded)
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
    remote: Arc<std::sync::atomic::AtomicBool>,
}

/// Process-wide mirror of `is_running()` for synchronous callers (tray menu).
static PROXY_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Port the listener actually bound, 0 while it is stopped.
static ACTIVE_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// True once `startHLSProxy` created a session (Python's `_hls_proxy is not None`).
///
/// The listener itself also serves `/echo`, so it can be up without a session.
static PROXY_SESSION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// URL the TV should fetch for the active session.
///
/// The tray needs this to move a running cast to another TV without rebuilding
/// the stream. It is set by `new_session` and cleared when the session ends.
static CURRENT_PROXY_URL: LazyLock<std::sync::Mutex<Option<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(None));

/// URL of the currently playing proxy stream, if a session is active.
pub fn current_proxy_url() -> Option<String> {
    CURRENT_PROXY_URL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn set_current_proxy_url(url: Option<String>) {
    *CURRENT_PROXY_URL.lock().unwrap_or_else(|e| e.into_inner()) = url;
}

/// True while the HLS proxy listener is accepting connections.
pub fn proxy_active() -> bool {
    PROXY_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Port the proxy listener bound (`8085` in practice), if it is up.
pub fn proxy_port() -> Option<u16> {
    let port = ACTIVE_PORT.load(std::sync::atomic::Ordering::Relaxed);
    (port != 0).then_some(port)
}

/// True while a proxy session is active (drives `getProxyStats` success).
pub fn proxy_session_active() -> bool {
    PROXY_SESSION.load(std::sync::atomic::Ordering::Relaxed)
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

/// True when the configured address cannot host a LAN proxy (single listener case).
#[allow(dead_code)]
pub fn is_loopback_ip(ip: &str) -> bool {
    let ip = ip.trim();
    ip.is_empty() || ip == "127.0.0.1" || ip.eq_ignore_ascii_case("localhost")
}

impl HlsProxy {
    pub fn new(computer_ip: String, port: u16) -> Self {
        Self {
            state: Arc::new(RwLock::new(ProxyState::new(computer_ip, port))),
            stop_tx: Arc::new(Mutex::new(None)),
            remote: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub async fn is_running(&self) -> bool {
        if self.remote.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        self.stop_tx.lock().await.is_some()
    }

    /// Connects to the primary instance's listener without ever binding.
    ///
    /// A helper process (Explorer context menu, second native host) must not
    /// bind port 8085: if it did, it would serve the cast and then exit,
    /// killing playback. Instead it waits for the primary's `/echo` endpoint
    /// and forwards the session over HTTP.
    pub async fn connect_primary(
        &self,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let port = { self.state.read().await.port };
        let echo_url = format!("http://127.0.0.1:{port}/echo");
        let client = reqwest::Client::new();

        // The primary may still be binding during startup (logon race).
        for _ in 0..20 {
            if let Ok(resp) = client
                .get(&echo_url)
                .timeout(Duration::from_millis(500))
                .send()
                .await
            {
                if resp.status().is_success() {
                    self.remote.store(true, std::sync::atomic::Ordering::Relaxed);
                    PROXY_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
                    ACTIVE_PORT.store(port, std::sync::atomic::Ordering::Relaxed);
                    crate::logging::log_line(&format!(
                        "proxy: using primary listener on 127.0.0.1:{port}"
                    ));
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        crate::logging::log_line(&format!(
            "proxy: primary listener on 127.0.0.1:{port} is not reachable"
        ));
        Err(format!("primary proxy not reachable on port {port}").into())
    }

    pub async fn url_for(&self, raw_url: &str) -> String {
        if self.remote.load(std::sync::atomic::Ordering::Relaxed) {
            let encoded: String = form_urlencoded::byte_serialize(raw_url.as_bytes()).collect();
            let computer_ip = self.state.read().await.computer_ip.clone();
            return format!("http://{}:8085/proxy?url={}", computer_ip, encoded);
        }
        self.state.read().await.prx_url(raw_url)
    }

    pub async fn get_stats(&self) -> ProxyStats {
        self.state.write().await.get_stats()
    }

    /// Configures a new streaming session, pre-fetching the master playlist and selecting the best quality.
    pub async fn new_session(&self, url: &str, headers: Option<HashMap<String, String>>) {
        if self.remote.load(std::sync::atomic::Ordering::Relaxed) {
            // Send session setup to primary instance via HTTP
            let client = reqwest::Client::new();
            let mut body = serde_json::json!({ "url": url });
            if let Some(h) = &headers {
                body["headers"] = serde_json::to_value(h).unwrap_or_default();
            }
            body["keepAlive"] = serde_json::json!(self.state.read().await.keep_alive);
            let _ = client
                .post("http://127.0.0.1:8085/start_session")
                .json(&body)
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            // Update local state
            {
                let mut st = self.state.write().await;
                st.session_url = Some(url.to_string());
                st.session_headers = headers.clone().unwrap_or_default();
            }
            crate::hls_proxy::set_proxy_session(true);
            set_current_proxy_url(Some(self.url_for(url).await));
            return;
        }

        let hdrs = headers.unwrap_or_default();
        let mut st = self.state.write().await;
        st.session_url = Some(url.to_string());
        st.session_headers = hdrs.clone();
        st.bytes_sent = 0;
        st.requests = 0;
        st.active_connections = 0;
        st.speed_buf.clear();
        st.started_at = Instant::now();
        st.selected_variant = None;
        st.master_text = None;
        st.keep_alive_gen = st.keep_alive_gen.wrapping_add(1);
        let generation = st.keep_alive_gen;
        let keep_alive = st.keep_alive;

        // Fetch master playlist once to extract optimal variant stream.
        // Local files are served directly and have no variants to probe.
        drop(st);
        if !url.starts_with("file://") {
            if let Ok((best_variant, master_text)) = Self::select_best_variant(url, &hdrs).await {
                let mut st2 = self.state.write().await;
                st2.selected_variant = best_variant;
                st2.master_text = Some(master_text);
            }
        }

        if keep_alive {
            Self::spawn_keep_alive(self.state.clone(), generation, url.to_string());
        }

        set_current_proxy_url(Some(self.url_for(url).await));
    }

    /// Enables or disables the 15-second playlist ping for the next session.
    pub async fn set_keep_alive(&self, enabled: bool) {
        self.state.write().await.keep_alive = enabled;
    }

    /// Publishes (or clears) the current cast title.
    ///
    /// A helper process owns no tray, so in remote mode it also forwards the
    /// title to the primary instance.
    pub async fn set_title(&self, title: Option<&str>) {
        crate::status::set_stream_title(title.map(str::to_string));
        if self.remote.load(std::sync::atomic::Ordering::Relaxed) {
            let body = serde_json::json!({ "title": title });
            let _ = reqwest::Client::new()
                .post("http://127.0.0.1:8085/stream_title")
                .json(&body)
                .timeout(Duration::from_secs(2))
                .send()
                .await;
        }
    }

    /// Background ping that keeps an upstream playback session from expiring.
    ///
    /// Some providers drop a stream (or its signed URL) when no playlist was
    /// requested for a while, for example while the TV is paused. A GET of the
    /// selected playlist every 15 s is enough to hold it open. The loop ends as
    /// soon as the session is replaced or stopped.
    fn spawn_keep_alive(
        state: Arc<RwLock<ProxyState>>,
        generation: u64,
        session_url: String,
    ) {
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let (active, headers, target) = {
                    let st = state.read().await;
                    let active = st.keep_alive
                        && st.keep_alive_gen == generation
                        && st.session_url.as_deref() == Some(session_url.as_str());
                    let target = st
                        .selected_variant
                        .clone()
                        .unwrap_or_else(|| session_url.clone());
                    (active, st.session_headers.clone(), target)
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
                // The request itself is the keep-alive; the body is irrelevant.
                let _ = req.send().await;
            }
        });
    }

    async fn select_best_variant(
        master_url: &str,
        headers: &HashMap<String, String>,
    ) -> Result<(Option<String>, String), Box<dyn std::error::Error + Send + Sync>> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()?;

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

        let (port, _computer_ip) = {
            let st = self.state.read().await;
            (st.port, st.computer_ip.clone())
        };

        // Try to bind to the configured port
        let addr: SocketAddr = format!("0.0.0.0:{}", port).parse().unwrap();
        match TcpListener::bind(addr).await {
            Ok(listener) => {
                let (tx, mut rx) = broadcast::channel(1);
                *lock = Some(tx);
                PROXY_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
                ACTIVE_PORT.store(port, std::sync::atomic::Ordering::Relaxed);
                crate::logging::log_line(&format!("proxy: listening on 0.0.0.0:{port}"));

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
            Err(_) => {
                // Port is in use - check if primary instance is running
                let echo_url = format!("http://127.0.0.1:{}/echo", port);
                let available = reqwest::Client::new()
                    .get(&echo_url)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await
                    .map(|r| r.status().is_success())
                    .unwrap_or(false);

                if available {
                    // Primary instance is running on this port - use remote mode
                    self.remote.store(true, std::sync::atomic::Ordering::Relaxed);
                    // Update port to primary's port (8085)
                    {
                        let mut st = self.state.write().await;
                        st.port = 8085;
                    }
                    PROXY_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
                    ACTIVE_PORT.store(8085, std::sync::atomic::Ordering::Relaxed);
                    crate::logging::log_line(
                        "proxy: port busy, forwarding to the primary instance",
                    );
                    Ok(())
                } else {
                    crate::logging::log_line(&format!(
                        "proxy: bind failed on {port} and /echo is not answering"
                    ));
                    Err(format!("Failed to bind to port {} and no primary instance found", port).into())
                }
            }
        }
    }

    /// Stops the listener entirely (matches Python's `HLSProxy.stop()`).
    ///
    /// The short wait lets the accept task drop the socket so a following
    /// `start()` (e.g. the loopback-only `/echo` fallback) can re-bind it.
    #[allow(dead_code)]
    pub async fn stop(&self) {
        if self.remote.load(std::sync::atomic::Ordering::Relaxed) {
            // Send stop to primary instance
            let client = reqwest::Client::new();
            let _ = client
                .post("http://127.0.0.1:8085/stop_session")
                .timeout(Duration::from_secs(5))
                .send()
                .await;
            {
                let mut st = self.state.write().await;
                st.session_url = None;
                st.session_headers.clear();
                st.selected_variant = None;
                st.master_text = None;
            }
            self.remote.store(false, std::sync::atomic::Ordering::Relaxed);
            PROXY_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
            ACTIVE_PORT.store(0, std::sync::atomic::Ordering::Relaxed);
            set_proxy_session(false);
            set_current_proxy_url(None);
            return;
        }

        let mut lock = self.stop_tx.lock().await;
        if let Some(tx) = lock.take() {
            let _ = tx.send(());
        }
        drop(lock);
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let mut st = self.state.write().await;
            st.session_url = None;
            st.session_headers.clear();
            st.selected_variant = None;
            st.master_text = None;
        }
        PROXY_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        ACTIVE_PORT.store(0, std::sync::atomic::Ordering::Relaxed);
        set_proxy_session(false);
        set_current_proxy_url(None);
    }

    /// Drops the current stream but keeps the listener (and `/echo`) alive.
    ///
    /// `stopHLSProxy` used to tear the listener down. That made the next
    /// context-menu cast bind the free port in a helper process, cast through
    /// it, and then exit — so playback stopped and only an app restart helped.
    /// The listener is cheap and always-on by design, so only the session is
    /// cleared here.
    pub async fn clear_session(&self) {
        if self.remote.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = reqwest::Client::new()
                .post("http://127.0.0.1:8085/stop_session")
                .timeout(Duration::from_secs(5))
                .send()
                .await;
            let mut st = self.state.write().await;
            st.session_url = None;
            st.session_headers.clear();
            st.selected_variant = None;
            st.master_text = None;
            drop(st);
            set_proxy_session(false);
            set_current_proxy_url(None);
            return;
        }

        {
            let mut st = self.state.write().await;
            st.session_url = None;
            st.session_headers.clear();
            st.selected_variant = None;
            st.master_text = None;
        }
        set_proxy_session(false);
        set_current_proxy_url(None);
    }

async fn handle_request(
        &self,
        req: Request<hyper::body::Incoming>,
    ) -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
        let path = req.uri().path().to_string();
        let method = req.method().clone();
        let _range_header = req.headers().get("range").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        
        // 1. Background echo check endpoint: /echo
        if path == "/echo" {
            return Ok(echo_response());
        }

        // 1a. Read-only in-process state (diagnostics; no control side effects).
        if path == "/state" {
            let body = serde_json::json!({
                "proxy": proxy_session_active(),
                "server": proxy_active(),
                "port": proxy_port(),
                "streamTitle": crate::status::stream_title(),
                "dlna": is_dlna_available(),
            })
            .to_string();
            let resp = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/json")
                .header(CONTENT_LENGTH, body.len().to_string())
                .body(Full::new(Bytes::from(body)).map_err(|e| match e {}).boxed())
                .unwrap();
            return Ok(resp);
        }

        // 1b. Remote session start endpoint
        if path == "/start_session" && method == Method::POST {
            let body_bytes = match req.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(_) => {
                    let resp = Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(Full::new(Bytes::from("Failed to read body")).map_err(|e| match e {}).boxed())
                        .unwrap();
                    return Ok(resp);
                }
            };
            
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                let url = json.get("url").and_then(|v| v.as_str()).unwrap_or_default();
                let headers = json.get("headers").cloned();
                // Keep-alive playback is always on; ignore any older caller
                // that still sends `keepAlive: false`.
                let keep_alive = true;

                let headers_map = headers.and_then(|h| {
                    if let serde_json::Value::Object(obj) = h {
                        let mut map = HashMap::new();
                        for (k, v) in obj {
                            if let Some(s) = v.as_str() {
                                map.insert(k, s.to_string());
                            }
                        }
                        Some(map)
                    } else {
                        None
                    }
                });
                
                let hdrs = headers_map.unwrap_or_default();
                let generation = {
                    let mut st = self.state.write().await;
                    st.session_url = Some(url.to_string());
                    st.session_headers = hdrs.clone();
                    st.bytes_sent = 0;
                    st.requests = 0;
                    st.active_connections = 0;
                    st.speed_buf.clear();
                    st.started_at = Instant::now();
                    st.selected_variant = None;
                    st.master_text = None;
                    st.keep_alive = keep_alive;
                    st.keep_alive_gen = st.keep_alive_gen.wrapping_add(1);
                    st.keep_alive_gen
                };
                
                if let Ok((best_variant, master_text)) = Self::select_best_variant(url, &hdrs).await {
                    let mut st2 = self.state.write().await;
                    st2.selected_variant = best_variant;
                    st2.master_text = Some(master_text);
                }

                if keep_alive {
                    Self::spawn_keep_alive(self.state.clone(), generation, url.to_string());
                }
                
                crate::hls_proxy::set_proxy_session(true);
                PROXY_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
                
                let proxy_url = {
                    let st = self.state.read().await;
                    st.prx_url(url)
                };
                
                let resp_body = serde_json::json!({ "success": true, "proxyUrl": proxy_url });
                let resp = Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Full::new(Bytes::from(resp_body.to_string())).map_err(|e| match e {}).boxed())
                    .unwrap();
                return Ok(resp);
            }
            
            let resp = Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::new(Bytes::from("Invalid JSON")).map_err(|e| match e {}).boxed())
                .unwrap();
            return Ok(resp);
        }

        // 1c. Remote session stop endpoint
        if path == "/stop_session" && method == Method::POST {
            {
                let mut st = self.state.write().await;
                st.session_url = None;
                st.session_headers.clear();
                st.selected_variant = None;
                st.master_text = None;
            }
            crate::hls_proxy::set_proxy_session(false);
            crate::hls_proxy::set_current_proxy_url(None);
            crate::status::set_stream_title(None);

            let resp = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from("{\"success\":true}")).map_err(|e| match e {}).boxed())
                .unwrap();
            return Ok(resp);
        }

        // 1d. Remote stream-title update (a helper process announces a cast
        // through the primary, so the primary's tray must learn the name).
        if path == "/stream_title" && method == Method::POST {
            let body_bytes = req
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let title = serde_json::from_slice::<serde_json::Value>(&body_bytes)
                .ok()
                .and_then(|v| v.get("title").and_then(|t| t.as_str()).map(str::to_string));
            crate::status::set_stream_title(title);
            let resp = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from("{\"success\":true}")).map_err(|e| match e {}).boxed())
                .unwrap();
            return Ok(resp);
        }

        // 2. Reverse proxy endpoint: /proxy?url=<target_url>
        if path != "/proxy" || method != Method::GET {
            return Ok(text_response(StatusCode::NOT_FOUND, "Not Found"));
        }

        // A listener kept alive for /echo on a loopback-only host must not act
        // as an open proxy before/after a cast session (Python's proxy server
        // simply is not listening then).
        if self.state.read().await.session_url.is_none() {
            return Ok(text_response(StatusCode::NOT_FOUND, "Proxy session not active"));
        }

        let query = req.uri().query().unwrap_or_default();
        let range_header = req.headers().get("range").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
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

        let res = self.serve_url(&url, range_header.as_deref()).await;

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

    async fn serve_url(&self, url: &str, range_header: Option<&str>) -> Result<Response<BoxBody<Bytes, Infallible>>, Box<dyn std::error::Error + Send + Sync>> {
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

        // Handle file:// URLs - serve local files directly
        if url.starts_with("file://") {
            return self.serve_local_file(url, range_header).await;
        }

        // Fetch upstream asset
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()?;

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
            let st = self.state.read().await;
            let rewritten = Self::rewrite_m3u8(&body_text, url, &st);
            let bytes = Bytes::from(rewritten);
            drop(st);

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

            Ok(builder.body(BodyExt::boxed(body))?)
        }
    }

/// Serves a local file via file:// URL
    async fn serve_local_file(&self, url: &str, range_header: Option<&str>) -> Result<Response<BoxBody<Bytes, Infallible>>, Box<dyn std::error::Error + Send + Sync>> {
        // Parse file:// URL to get local path
        let path_str = url.strip_prefix("file://").unwrap_or(url);
        // Handle URL encoding
        let path_str = Self::percent_decode(path_str);
        let path = PathBuf::from(&path_str);
        
        if !path.exists() {
            crate::logging::log_line(&format!(
                "proxy: local file missing: {}",
                path.display()
            ));
            let resp = Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Full::new(Bytes::from("File not found")).map_err(|e| match e {}).boxed())?;
            return Ok(resp);
        }
        
        let metadata = tokio::fs::metadata(&path).await?;
        let file_size = metadata.len();
        
        // Determine content type based on extension
        let content_type = match path.extension().and_then(|e| e.to_str()) {
            Some("m3u8") | Some("m3u") => "application/vnd.apple.mpegurl; charset=utf-8",
            Some("ts") => "video/mp2t",
            Some("mp4") | Some("m4v") => "video/mp4",
            Some("mkv") => "video/x-matroska",
            Some("avi") => "video/x-msvideo",
            Some("mov") => "video/quicktime",
            Some("webm") => "video/webm",
            _ => "application/octet-stream",
        };
        
        let is_m3u8 = content_type == "application/vnd.apple.mpegurl; charset=utf-8";
        
        if is_m3u8 {
            // Read and potentially rewrite M3U8 playlist
            let mut file = File::open(&path).await?;
            let mut contents = String::new();
            file.read_to_string(&mut contents).await?;
            
            // Rewrite relative URLs in the playlist to go through the proxy
            let st = self.state.read().await;
            let rewritten = Self::rewrite_m3u8(&contents, url, &st);
            let bytes = Bytes::from(rewritten);
            drop(st);
            
            self.state.write().await.record_transfer(bytes.len());
            
            let resp = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, content_type)
                .header(CONTENT_LENGTH, bytes.len().to_string())
                .header(CACHE_CONTROL, "no-cache, no-store")
                .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .header("Accept-Ranges", "bytes")
                .body(Full::new(bytes).map_err(|e| match e {}).boxed())?;
            Ok(resp)
        } else {
            // Handle Range requests for video seeking
            let range_header_str = range_header;

            // An empty file has no byte ranges; answer cleanly instead of
            // underflowing `file_size - 1`.
            if file_size == 0 {
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, content_type)
                    .header(CONTENT_LENGTH, "0")
                    .body(Full::new(Bytes::new()).map_err(|e| match e {}).boxed())?);
            }

            let (start, end) = if let Some(range) = range_header_str {
                // Parse Range header: "bytes=start-end"
                if let Some(range_str) = range.strip_prefix("bytes=") {
                    let parts: Vec<&str> = range_str.split('-').collect();
                    if parts.len() == 2 {
                        let start = parts[0].parse::<u64>().unwrap_or(0).min(file_size - 1);
                        let end = if parts[1].is_empty() {
                            file_size - 1
                        } else {
                            parts[1].parse::<u64>().unwrap_or(file_size - 1).min(file_size - 1)
                        };
                        (start, end.max(start))
                    } else {
                        (0, file_size - 1)
                    }
                } else {
                    (0, file_size - 1)
                }
            } else {
                (0, file_size - 1)
            };
            
            let content_length = end - start + 1;
            let status = if range_header.is_some() { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
            
            // Stream video file chunk-by-chunk from start position
            let mut file = File::open(&path).await?;
            file.seek(SeekFrom::Start(start)).await?;
            
            let state_clone = self.state.clone();
            let bytes_remaining = content_length;
            let mapped_stream = async_stream::stream! {
                let mut file = file;
                let mut bytes_left = bytes_remaining;
                let mut buffer = vec![0u8; 64 * 1024]; // 64KB chunks
                loop {
                    let read_size = (buffer.len() as u64).min(bytes_left) as usize;
                    if read_size == 0 {
                        break;
                    }
                    let n = match file.read(&mut buffer[..read_size]).await {
                        Ok(0) => break, // EOF
                        Ok(n) => n,
                        Err(e) => {
                            eprintln!("Error reading file: {}", e);
                            break;
                        }
                    };
                    let chunk = Bytes::copy_from_slice(&buffer[..n]);
                    let len = chunk.len();
                    {
                        let mut st = state_clone.write().await;
                        st.record_transfer(len);
                    }
                    bytes_left -= len as u64;
                    yield Ok(Frame::data(chunk));
                }
            };
            
            let body = StreamBody::new(mapped_stream);
            let mut builder = Response::builder()
                .status(status)
                .header(CONTENT_TYPE, HeaderValue::from_str(content_type)?)
                .header(CACHE_CONTROL, "no-cache, no-store")
                .header(ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .header("Accept-Ranges", "bytes")
                .header(CONTENT_LENGTH, content_length.to_string());
            
            if range_header.is_some() {
                builder = builder.header("Content-Range", format!("bytes {}-{}/{}", start, end, file_size));
            }
            
            Ok(builder.body(BodyExt::boxed(body))?)
        }
    }

    /// Simple percent-decode for file:// URLs
    fn percent_decode(input: &str) -> String {
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let (Some(hi), Some(lo)) = (Self::hex_value(bytes[i + 1]), Self::hex_value(bytes[i + 2])) {
                    out.push(hi * 16 + lo);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn hex_value(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
}
