//! Firefox Native Messaging stdio Protocol Handler
//!
//! Educational notes:
//! - Firefox and Chromium native messaging protocols use length-prefixed I/O over stdin/stdout.
//! - Each frame consists of a 32-bit unsigned integer (4 bytes, native byte order on Windows/x86)
//!   representing the exact payload size, followed by the UTF-8 encoded JSON string.
//! - To prevent race conditions and broken frames, stdout is managed by a dedicated sequential writer
//!   task fed by an asynchronous unbounded channel.
//! - Incoming requests are parsed and handed off to asynchronous worker tasks.

use crate::config::ConfigManager;
use crate::dlna::{dlna_cast, dlna_get_transport_state, dlna_stop};
use crate::firefox::detect_vlc_path;
use crate::hls_proxy::HlsProxy;
use crate::mkv_remux::{find_ffmpeg, normalize_output_path, start_mkv_job, MkvJobManager};
use crate::subtitles::{convert_ttml_to_srt, extract_ttml_lang_code};
use base64::Engine;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

static PID_COUNTER: AtomicU32 = AtomicU32::new(1000);

struct PlayerRegistry {
    procs: Mutex<HashMap<u32, Arc<Mutex<Option<Child>>>>>,
}

/// One registry for the whole process so the tray can report player state.
static PLAYERS: std::sync::LazyLock<Arc<PlayerRegistry>> =
    std::sync::LazyLock::new(|| Arc::new(PlayerRegistry::new()));

/// True while any external player (VLC, MPC-HC, …) spawned by this host is alive.
pub fn any_player_running() -> bool {
    PLAYERS.any_running()
}

impl PlayerRegistry {
    fn new() -> Self {
        Self {
            procs: Mutex::new(HashMap::new()),
        }
    }

    fn register(&self, child: Child) -> u32 {
        let pid = child.id();
        self.procs.lock().unwrap().insert(pid, Arc::new(Mutex::new(Some(child))));
        pid
    }

    fn stop(&self, pid: u32) -> bool {
        if let Some(child_arc) = self.procs.lock().unwrap().remove(&pid) {
            let mut guard = child_arc.lock().unwrap();
            if let Some(ref mut child) = *guard {
                let _ = child.kill();
                return true;
            }
        }
        false
    }

    fn is_running(&self, pid: u32) -> bool {
        let procs = self.procs.lock().unwrap();
        if let Some(child_arc) = procs.get(&pid) {
            let mut guard = child_arc.lock().unwrap();
            if let Some(ref mut child) = *guard {
                match child.try_wait() {
                    Ok(None) => return true,
                    _ => {
                        *guard = None;
                    }
                }
            }
        }
        false
    }

    /// Reaps finished children and reports whether any player is still alive.
    fn any_running(&self) -> bool {
        let pids: Vec<u32> = self.procs.lock().unwrap().keys().copied().collect();
        pids.into_iter().any(|pid| self.is_running(pid))
    }
}

/// Reads a 4-byte length prefix and the subsequent message body from standard input.
fn read_native_message<R: Read>(reader: &mut R) -> Result<Option<Value>, Box<dyn std::error::Error + Send + Sync>> {
    let mut len_buf = [0u8; 4];
    if let Err(e) = reader.read_exact(&mut len_buf) {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            return Ok(None);
        }
        return Err(e.into());
    }

    let len = u32::from_ne_bytes(len_buf) as usize;
    if len == 0 || len > 10 * 1024 * 1024 {
        return Err("Invalid message length".into());
    }

    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;

    let val: Value = serde_json::from_slice(&body)?;
    Ok(Some(val))
}

/// Serializes and formats response with the required 4-byte native length prefix.
fn encode_native_message(val: &Value) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let json_bytes = serde_json::to_vec(val)?;
    let len = json_bytes.len() as u32;
    let mut out = Vec::with_capacity(4 + json_bytes.len());
    out.extend_from_slice(&len.to_ne_bytes());
    out.extend_from_slice(&json_bytes);
    Ok(out)
}

/// Main native host loop coordinating stdio communication with the browser extension.
pub async fn run_native_host_loop(
    cfg_mgr: ConfigManager,
    proxy: HlsProxy,
    mkv_mgr: Arc<MkvJobManager>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();

    // Dedicated stdout writer thread
    std::thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        while let Some(msg_bytes) = rx.blocking_recv() {
            if stdout.write_all(&msg_bytes).is_err() || stdout.flush().is_err() {
                break;
            }
        }
    });

    let players = PLAYERS.clone();

    // Publish player/proxy state for the tray when it lives in another process.
    crate::status::start_heartbeat();

    // Stdin reading loop running in a dedicated blocking thread
    let (msg_tx, mut msg_rx) = mpsc::channel::<Value>(64);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            match read_native_message(&mut stdin) {
                Ok(Some(msg)) => {
                    if msg_tx.blocking_send(msg).is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    });

    while let Some(msg) = msg_rx.recv().await {
        let seq = msg.get("seq").cloned();
        let action = msg.get("action").and_then(|v| v.as_str()).unwrap_or_default().to_string();

        let cfg_clone = cfg_mgr.clone();
        let proxy_clone = proxy.clone();
        let mkv_clone = mkv_mgr.clone();
        let players_clone = players.clone();
        let writer_tx = tx.clone();

        tokio::spawn(async move {
            let mut response = handle_action(action, msg, cfg_clone, proxy_clone, mkv_clone, players_clone).await;
            if let Some(s) = seq {
                if let Some(obj) = response.as_object_mut() {
                    obj.insert("seq".to_string(), s);
                }
            }

            if let Ok(encoded) = encode_native_message(&response) {
                let _ = writer_tx.send(encoded);
            }
        });
    }

    Ok(())
}

async fn handle_action(
    action: String,
    msg: Value,
    cfg_mgr: ConfigManager,
    proxy: HlsProxy,
    mkv_mgr: Arc<MkvJobManager>,
    players: Arc<PlayerRegistry>,
) -> Value {
    match action.as_str() {
        "openPlayer" => {
            let player = msg.get("playerPath").and_then(|v| v.as_str()).unwrap_or_default();
            let stream_url = msg.get("streamUrl").and_then(|v| v.as_str()).unwrap_or_default();
            let title = msg.get("title").and_then(|v| v.as_str());
            let browser_headers = clean_headers(msg.get("browserHeaders"));

            if player.is_empty() || stream_url.is_empty() {
                return serde_json::json!({ "success": false, "error": "Missing playerPath or streamUrl" });
            }

            // Play-proxy mode (independent from TV cast): route the external
            // player through the HLS proxy and transcode to H.265 on the fly.
            let cfg = cfg_mgr.get().await;
            let mut proxy_url: Option<String> = None;
            let mut play_url = stream_url.to_string();
            if cfg.play_transcode_h265 {
                if !crate::hls_proxy::h265_available() {
                    return serde_json::json!({
                        "success": false,
                        "error": "Play proxy needs ffmpeg with libx265 (install Gyan.FFmpeg)"
                    });
                }
                // Play keeps its own lifecycle: no keep-alive ping, only H.265.
                proxy.set_modes(false, true).await;
                if !proxy.is_running().await {
                    if let Err(e) = proxy.start().await {
                        return serde_json::json!({ "success": false, "error": format!("Failed to start proxy: {}", e) });
                    }
                }
                proxy.new_session(&stream_url, Some(browser_headers.clone())).await;
                crate::hls_proxy::set_proxy_session(true);
                let proxied = proxy.url_for(&stream_url).await;
                proxy_url = Some(proxied.clone());
                play_url = proxied;
            }

            let is_vlc = player.to_lowercase().contains("vlc.exe");
            let mut cmd = Command::new(player);
            cmd.arg(&play_url);

            if let Some(t) = title {
                if is_vlc {
                    cmd.arg(format!("--meta-title={}", t));
                } else if player.to_lowercase().contains("mpc-hc") {
                    cmd.arg("/title").arg(t);
                }
            }

            let mut sub_temp_dir: Option<PathBuf> = None;
            // Check for subtitle streams
            if is_vlc {
                cmd.arg("--fullscreen");
                if let Some(slave_urls) = msg.get("slaveUrls").and_then(|v| v.as_array()) {
                    if let Some(sub_val) = slave_urls.first().and_then(|v| v.as_str()) {
                        // The extension percent-encodes data URIs / URLs.
                        let raw_sub = percent_decode(sub_val);
                        if let Ok(sub_bytes) = fetch_subtitle_bytes(&raw_sub).await {
                            if let Ok(srt_text) = convert_ttml_to_srt(&sub_bytes) {
                                let lang = extract_ttml_lang_code(&sub_bytes);
                                // Unique per process and per call (Python uses mkdtemp):
                                // two host instances both start their counter at 1000.
                                let stamp = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_nanos();
                                let temp_dir = std::env::temp_dir().join(format!(
                                    "stp_sub_{}_{}_{}",
                                    std::process::id(),
                                    PID_COUNTER.fetch_add(1, Ordering::Relaxed),
                                    stamp
                                ));
                                let _ = std::fs::create_dir_all(&temp_dir);
                                let sub_path = temp_dir.join(format!("{}.srt", lang));
                                if std::fs::write(&sub_path, srt_text).is_ok() {
                                    cmd.arg(format!("--sub-file={}", sub_path.to_string_lossy()));
                                    sub_temp_dir = Some(temp_dir);
                                }
                            }
                        }
                    }
                }

                // Some CDNs sign the playlist for the browser that requested it.
                // VLC 3.x ignores the global UA option but honours per-item
                // input options that follow the MRL.
                if let Some(ua) = header_value(&browser_headers, "user-agent") {
                    cmd.arg(format!(":http-user-agent={}", ua));
                }
                if let Some(referer) = header_value(&browser_headers, "referer")
                    .or_else(|| header_value(&browser_headers, "referrer"))
                {
                    cmd.arg(format!(":http-referrer={}", referer));
                }
            }

            match cmd.spawn() {
                Ok(child) => {
                    let pid = players.register(child);
                    if let Some(dir) = sub_temp_dir {
                        let registry = players.clone();
                        std::thread::spawn(move || {
                            // Keep the SRT file alive while the player runs, then clean up.
                            while registry.is_running(pid) {
                                std::thread::sleep(std::time::Duration::from_secs(1));
                            }
                            let _ = std::fs::remove_dir_all(dir);
                        });
                    }
                    let mut response = serde_json::json!({ "success": true, "pid": pid });
                    if let Some(proxied) = proxy_url {
                        response["proxyUrl"] = serde_json::json!(proxied);
                    }
                    response
                }
                Err(e) => {
                    // Do not leave a transcode session running without a player.
                    if proxy_url.is_some() {
                        proxy.stop().await;
                    }
                    serde_json::json!({ "success": false, "error": format!("Failed to spawn player: {}", e) })
                }
            }
        }

        "stopPlayer" => {
            let pid = msg.get("pid").and_then(|v| v.as_u64()).map(|p| p as u32);
            let stopped = pid.map(|p| players.stop(p)).unwrap_or(false);
            serde_json::json!({ "success": true, "stopped": stopped })
        }

        "getPlayerState" => {
            let pid = msg.get("pid").and_then(|v| v.as_u64()).map(|p| p as u32);
            let is_running = pid.map(|p| players.is_running(p)).unwrap_or(false);
            serde_json::json!({ "state": if is_running { "running" } else { "stopped" } })
        }

        "downloadMkv" => {
            let playlist_url = msg
                .get("playlistUrl")
                .or_else(|| msg.get("mediaUrl"))
                .or_else(|| msg.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();

            if playlist_url.is_empty() {
                return serde_json::json!({ "success": false, "error": "Missing playlistUrl" });
            }

            let ffmpeg = match find_ffmpeg() {
                Some(f) => f,
                None => {
                    return serde_json::json!({
                        "success": false,
                        "error": "ffmpeg not found — install it (winget install Gyan.FFmpeg) or put ffmpeg.exe next to this EXE"
                    });
                }
            };

            let title = msg.get("title").and_then(|v| v.as_str()).unwrap_or("video");
            let quality = msg.get("quality").and_then(|v| v.as_str()).unwrap_or_default();
            let safe_title = sanitize_filename(title);
            let filename = if quality.is_empty() {
                format!("{}.mkv", safe_title)
            } else {
                format!("{}_{}.mkv", safe_title, quality)
            };

            let downloads_dir = dirs_fallback_downloads();
            let default_path = downloads_dir.join(filename).to_string_lossy().to_string();

            let save_path = msg
                .get("savePath")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let output_path = save_path.map(normalize_output_path);
            let ask_path = output_path.is_none();

            let headers_map = clean_headers(msg.get("browserHeaders"));

            let job = mkv_mgr
                .create_job(default_path.clone(), headers_map.clone())
                .await;
            let job_id = job.id;

            start_mkv_job(
                job,
                playlist_url.to_string(),
                ffmpeg,
                headers_map,
                ask_path,
                output_path.clone(),
            );

            serde_json::json!({
                "success": true,
                "jobId": job_id,
                "pid": null,
                "outputPath": output_path,
                "suggestedOutputPath": default_path,
                "needsSavePath": ask_path
            })
        }

        "getMkvProgress" => {
            let jid = as_int(msg.get("jobId"));
            let pid = as_int(msg.get("pid")).map(|p| p as u32);
            let job_opt = mkv_mgr.find_job(jid, pid, true).await;

            match job_opt {
                Some(job) => serde_json::to_value(mkv_mgr.snapshot(&job).await).unwrap_or(serde_json::json!({ "success": false })),
                None => serde_json::json!({ "success": false, "state": "unknown", "error": "Unknown download" }),
            }
        }

        "stopMkv" => {
            let jid = as_int(msg.get("jobId"));
            let pid = as_int(msg.get("pid")).map(|p| p as u32);
            if let Some(job) = mkv_mgr.find_job(jid, pid, false).await {
                job.cancel();
            }
            serde_json::json!({ "success": true })
        }

        "dlnaCast" => {
            let cast_url = msg.get("castUrl").and_then(|v| v.as_str()).unwrap_or_default();
            let title = msg.get("title").and_then(|v| v.as_str()).unwrap_or("Video");
            dlna_cast(&cfg_mgr, cast_url.to_string(), title).await
        }

        "dlnaStop" => dlna_stop(&cfg_mgr).await,

        "dlnaGetTransportState" => dlna_get_transport_state(&cfg_mgr).await,

        "startHLSProxy" => {
            let url = msg.get("url").and_then(|v| v.as_str()).unwrap_or_default();
            if url.is_empty() {
                return serde_json::json!({ "success": false, "error": "Missing url" });
            }

            let cfg = cfg_mgr.get().await;
            if cfg.transcode_h265 && !crate::hls_proxy::h265_available() {
                return serde_json::json!({
                    "success": false,
                    "error": "H.265 mode needs ffmpeg with libx265 (install Gyan.FFmpeg)"
                });
            }

            // Optional RAM buffer depth override from the extension (5–10 s, 0 = off).
            // Falls back to whatever was loaded from config.json at startup.
            if let Some(buf) = msg.get("bufferSecs").and_then(|v| v.as_u64()) {
                proxy.set_buffer_secs(buf as u8).await;
            }

            // Apply the two play-proxy modes from Settings before starting.
            proxy
                .set_modes(cfg.keep_alive_playback, cfg.transcode_h265)
                .await;

            if !proxy.is_running().await {
                if let Err(e) = proxy.start().await {
                    return serde_json::json!({ "success": false, "error": format!("Failed to start proxy: {}", e) });
                }
            }

            proxy.new_session(url, Some(clean_headers(msg.get("browserHeaders")))).await;
            crate::hls_proxy::set_proxy_session(true);
            serde_json::json!({ "success": true, "proxyUrl": proxy.url_for(url).await })
        }

        "stopHLSProxy" => {
            // Python's HLSProxy.stop(): close the listener and drop the session.
            proxy.stop().await;
            // A loopback-only host shares one listener between /echo and /proxy,
            // so bring the listener back for the liveness endpoint.
            if crate::hls_proxy::is_loopback_ip(&cfg_mgr.get().await.computer_ip) {
                let _ = proxy.start().await;
            }
            serde_json::json!({ "success": true })
        }

        "getProxyStats" => {
            if crate::hls_proxy::proxy_session_active() {
                let stats = proxy.get_stats().await;
                // Python flattened the counters into the response.
                serde_json::json!({
                    "success": true,
                    "bytes_sent": stats.bytes_sent,
                    "requests": stats.requests,
                    "active_connections": stats.active_connections,
                    "speed_bps": stats.speed_bps,
                    "elapsed": stats.elapsed
                })
            } else {
                serde_json::json!({ "success": false, "error": "STP Host not running" })
            }
        }

        "pingNativeHost" => serde_json::json!({ "success": true, "echo": "STP Host" }),

        "detectVlc" => {
            let path = detect_vlc_path().map(|p| p.to_string_lossy().to_string());
            serde_json::json!({ "path": path })
        }

        other => serde_json::json!({ "success": false, "error": format!("Unknown action: {}", other) }),
    }
}

async fn fetch_subtitle_bytes(sub_val: &str) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    if sub_val.starts_with("http://") || sub_val.starts_with("https://") {
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build()?;
        let resp = client.get(sub_val).header("User-Agent", "Mozilla/5.0").send().await?;
        Ok(resp.bytes().await?.to_vec())
    } else if let Some(stripped) = sub_val.strip_prefix("data:") {
        if let Some((header, encoded)) = stripped.split_once(',') {
            if header.contains(";base64") {
                return Ok(base64::engine::general_purpose::STANDARD.decode(encoded)?);
            }
            return Ok(percent_decode(encoded).into_bytes());
        }
        Err("Invalid data URI".into())
    } else {
        Err("Unsupported subtitle URL schema".into())
    }
}

/// Only plain string→string pairs, no CR/LF injection into player/ffmpeg argv.
fn clean_headers(raw: Option<&Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = raw.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let key = k.to_string();
            let val = match v.as_str() {
                Some(s) => s.to_string(),
                None => v.to_string(),
            };
            if key.is_empty() || key.len() > 64 || val.len() > 1024 {
                continue;
            }
            let bad = |s: &str| s.chars().any(|c| c == '\r' || c == '\n' || c == '\0');
            if bad(&key) || bad(&val) {
                continue;
            }
            out.insert(key, val);
        }
    }
    out
}

/// Case-insensitive header lookup.
fn header_value<'a>(headers: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty())
        .map(|(_, v)| v.as_str())
}

/// Accepts both numeric and string job/pid identifiers.
fn as_int(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// Decodes percent-escapes (but keeps '+' literal, unlike form encoding).
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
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

fn sanitize_filename(name: &str) -> String {
    let re = Regex::new(r#"[<>:"/\\|?*\x00-\x1f]+"#).unwrap();
    let sanitized = re.replace_all(name, "_").trim_matches('_').to_string();
    if sanitized.is_empty() { "video".to_string() } else { sanitized }
}

fn dirs_fallback_downloads() -> PathBuf {
    let base = std::env::var("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let downloads = base.join("Downloads");
    let _ = std::fs::create_dir_all(&downloads);
    downloads
}
