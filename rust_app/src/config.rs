//! Configuration Management Module
//!
//! Educational notes:
//! - Uses `serde` with `#[derive(Serialize, Deserialize)]` for idiomatic JSON marshaling.
//! - Uses `Arc<tokio::sync::RwLock<Config>>` to allow safe, concurrent read and write access
//!   across background tasks without deadlocks.
//! - Employs a UDP socket probe (`192.168.0.1:80`) to query the OS routing table for the primary
//!   outbound local IPv4 address without transmitting any actual network packets.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::RwLock;

/// Application configuration matching the original JSON schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "detect_lan_ip")]
    pub computer_ip: String,

    #[serde(default)]
    pub dlna_host: String,

    #[serde(default, deserialize_with = "deserialize_port")]
    pub dlna_port: Option<u16>,

    #[serde(default)]
    pub firefox_registered: bool,

    #[serde(default)]
    pub dlna_control_url: String,

    #[serde(default)]
    pub dlna_friendly_name: String,

    #[serde(default)]
    pub dlna_last_discovered: f64,

    /// RAM pre-fetch buffer depth for HLS proxy segments (seconds).
    /// Pre-fetches enough upcoming segments to cover this duration so slow
    /// LAN/Wi-Fi connections never stall while waiting for upstream data.
    /// Clamped to 5–10 s at runtime; 0 disables buffering entirely.
    #[serde(default = "default_hls_buffer_secs")]
    pub hls_buffer_secs: u8,

    /// Play-proxy mode: keep the upstream HTTP connection and any server-side
    /// playback session alive while a cast is running.
    ///
    /// Some CDNs bind a signed playlist/segment URL to a short-lived session and
    /// drop it as soon as the client goes quiet (or uses a new TCP connection).
    /// When enabled the proxy reuses one pooled keep-alive connection and pings
    /// the playlist while the TV is playing.
    #[serde(default)]
    pub keep_alive_playback: bool,

    /// Play-proxy mode: transcode the cast stream to H.265/HEVC on the fly.
    ///
    /// Uses ffmpeg (libx265) to repackage the upstream HLS stream as HEVC in
    /// MPEG-TS, which lets older DLNA renderers play sources they cannot decode
    /// directly while using noticeably less LAN bandwidth.
    #[serde(default)]
    pub transcode_h265: bool,

    /// Play-proxy mode: route the external player ("Play") through the HLS
    /// proxy and transcode the stream to H.265/HEVC on the fly.
    ///
    /// This is deliberately independent from `transcode_h265` (TV cast): it
    /// only affects the `openPlayer` action, so enabling it does not change
    /// how DLNA casting behaves and it does not require a discovered TV.
    #[serde(default)]
    pub play_transcode_h265: bool,
}

fn default_hls_buffer_secs() -> u8 {
    7
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            computer_ip: detect_lan_ip(),
            dlna_host: String::new(),
            dlna_port: None,
            firefox_registered: false,
            dlna_control_url: String::new(),
            dlna_friendly_name: String::new(),
            dlna_last_discovered: 0.0,
            hls_buffer_secs: default_hls_buffer_secs(),
            keep_alive_playback: false,
            transcode_h265: false,
            play_transcode_h265: false,
        }
    }
}

/// Helper deserializer to tolerate both integers, strings, and empty fields in `dlna_port`.
fn deserialize_port<'de, D>(deserializer: D) -> Result<Option<u16>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum PortValue {
        Num(u16),
        Str(String),
        None,
    }

    match PortValue::deserialize(deserializer)? {
        PortValue::Num(n) => Ok(Some(n)),
        PortValue::Str(s) => Ok(s.trim().parse::<u16>().ok()),
        PortValue::None => Ok(None),
    }
}

/// Locates the base directory where the executable resides.
pub fn get_base_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Computes the path to `config.json`.
pub fn get_config_path() -> PathBuf {
    get_base_dir().join("config.json")
}

/// Probes the local interfaces to discover the primary LAN IPv4 address.
///
/// Educational note:
/// The Python build asked the OS for all addresses of the machine name and
/// preferred RFC-1918 ranges (192.168/16 → 172.16/12 → 10/8). The UDP
/// "connect" trick is only a fallback: on machines with VPN/virtual adapters
/// it can return an address the TV cannot reach.
pub fn detect_lan_ip() -> String {
    use std::net::ToSocketAddrs;

    let mut addrs: Vec<String> = Vec::new();
    let hostname = std::env::var("COMPUTERNAME").unwrap_or_default();
    if !hostname.is_empty() {
        if let Ok(iter) = (hostname.as_str(), 0u16).to_socket_addrs() {
            for sa in iter {
                if let std::net::IpAddr::V4(v4) = sa.ip() {
                    addrs.push(v4.to_string());
                }
            }
        }
    }

    if let Some(ip) = addrs.iter().find(|ip| ip.starts_with("192.168.")) {
        return ip.clone();
    }
    for ip in &addrs {
        let parts: Vec<&str> = ip.split('.').collect();
        if parts.len() == 4 && parts[0] == "172" {
            if let Ok(second) = parts[1].parse::<u16>() {
                if (16..=31).contains(&second) {
                    return ip.clone();
                }
            }
        }
    }
    if let Some(ip) = addrs.iter().find(|ip| ip.starts_with("10.")) {
        return ip.clone();
    }

    let dummy_target: SocketAddr = "192.168.0.1:80".parse().unwrap();
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect(dummy_target).is_ok() {
            if let Ok(local_addr) = socket.local_addr() {
                let ip = local_addr.ip();
                if !ip.is_loopback() && !ip.is_unspecified() {
                    return ip.to_string();
                }
            }
        }
    }
    "127.0.0.1".to_string()
}

/// Thread-safe container wrapping the shared configuration state.
///
/// The configuration file is the single source of truth across processes: the
/// tray/background instance and the browser-spawned native host each hold their
/// own `ConfigManager`. `get()` therefore re-reads the file whenever its
/// modification time changed, so a TV picked in Settings takes effect
/// immediately instead of after restarting the host.
#[derive(Clone)]
pub struct ConfigManager {
    inner: Arc<RwLock<AppConfig>>,
    path: PathBuf,
    /// File modification time (UNIX epoch nanoseconds, 0 = unknown/missing).
    last_mtime: Arc<AtomicU64>,
}

/// Returns the file's modification time as epoch nanoseconds (0 when absent).
fn mtime_nanos(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

impl ConfigManager {
    /// Loads configuration from disk, creating default settings if missing.
    pub fn load() -> Self {
        let path = get_config_path();
        let config = if path.exists() {
            Self::read_from_file(&path).unwrap_or_default()
        } else {
            let mut cfg = AppConfig::default();
            cfg.computer_ip = detect_lan_ip();
            cfg
        };
        let mtime = mtime_nanos(&path);

        Self {
            inner: Arc::new(RwLock::new(config)),
            path,
            last_mtime: Arc::new(AtomicU64::new(mtime)),
        }
    }

    fn read_from_file(path: &Path) -> Result<AppConfig, Box<dyn std::error::Error>> {
        let mut file = File::open(path)?;
        let mut content = String::new();
        file.read_to_string(&mut content)?;
        let mut cfg: AppConfig = serde_json::from_str(&content)?;
        if cfg.computer_ip.is_empty() {
            cfg.computer_ip = detect_lan_ip();
        }
        Ok(cfg)
    }

    /// Reloads the file when another process (Settings) has written a newer
    /// revision. The metadata check is cheap and happens on every `get()`.
    async fn reload_if_changed(&self) {
        let mtime = mtime_nanos(&self.path);
        if self.last_mtime.swap(mtime, Ordering::SeqCst) != mtime {
            // Drop the non-Send error before awaiting the write lock.
            let reloaded = Self::read_from_file(&self.path).ok();
            if let Some(cfg) = reloaded {
                *self.inner.write().await = cfg;
            }
        }
    }

    /// Obtains a read lock to snapshot current settings.
    pub async fn get(&self) -> AppConfig {
        self.reload_if_changed().await;
        self.inner.read().await.clone()
    }

    /// Modifies the configuration in a closure and writes changes atomically to disk.
    pub async fn update<F>(&self, update_fn: F) -> Result<(), Box<dyn std::error::Error>>
    where
        F: FnOnce(&mut AppConfig),
    {
        let mut lock = self.inner.write().await;
        update_fn(&mut lock);

        let serialized = serde_json::to_string_pretty(&*lock)?;

        // Write to a unique temp file and rename over the target: a concurrent
        // reader in another process must never observe a half-written file.
        let file_name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "config.json".to_string());
        let tmp = self.path.with_file_name(format!(
            "{}.{}.tmp",
            file_name,
            std::process::id()
        ));
        let mut file = File::create(&tmp)?;
        file.write_all(serialized.as_bytes())?;
        file.flush()?;
        drop(file);
        std::fs::rename(&tmp, &self.path)?;

        self.last_mtime
            .store(mtime_nanos(&self.path), Ordering::SeqCst);
        Ok(())
    }
}
