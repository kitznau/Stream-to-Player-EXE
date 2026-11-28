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
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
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
    pub fn new(computer_ip: String, port: u16) -> Self {
        Self {
            state: Arc::new(RwLock::new(ProxyState::new(computer_ip, port))),
            stop_tx: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn is_running(&self) -> bool {
        self.stop_tx.lock().await.is_some()
    }

    pub async fn url_for(&self, raw_url: &str) -> String {
        self.state.read().await.prx_url(raw_url)
    }

    pub async fn get_stats(&self) -> ProxyStats {
        self.state.write().await.get_stats()
    }

    /// Configures a new streaming session, pre-fetching the master playlist and selecting the best quality.
    pub async fn new_session(&self, url: &str, headers: Option<HashMap<String, String>>) {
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

        // Fetch master playlist once to extract optimal variant stream
        drop(st);
        if let Ok((best_variant, master_text)) = Self::select_best_variant(url, &hdrs).await {
            let mut st2 = self.state.write().await;
            st2.selected_variant = best_variant;
            st2.master_text = Some(master_text);
        }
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

        // 2. Reverse proxy endpoint: /proxy?url=<target_url>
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

            Ok(builder.body(body.boxed())?)
        }
    }
}
