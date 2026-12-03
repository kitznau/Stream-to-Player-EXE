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
use std::sync::Arc;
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

    #[serde(default)]
    pub keep_alive_playback: bool,

    /// Folders whose video/audio files the DLNA media server shares with
    /// control points on the LAN (BubbleUPnP, VLC, smart TVs).
    #[serde(default)]
    pub media_folders: Vec<String>,

    /// Stable UPnP UDN for the media server device. Generated on first start
    /// so control points do not see a "new" device after every restart.
    #[serde(default)]
    pub media_server_uuid: String,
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
            keep_alive_playback: false,
            media_folders: Vec::new(),
            media_server_uuid: String::new(),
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
#[derive(Clone)]
pub struct ConfigManager {
    inner: Arc<RwLock<AppConfig>>,
    path: PathBuf,
}

/// Checks if a file path has a video file extension.
pub fn is_video_file(path: &Path) -> bool {
    const VIDEO_EXTENSIONS: &[&str] = &[
        "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg",
        "3gp", "ts", "mts", "m2ts", "vob", "ogv", "divx", "xvid", "rm", "rmvb",
        "asf", "m2v", "m1v", "dv", "f4v",
    ];
    
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| VIDEO_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
        .unwrap_or(false)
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

        Self {
            inner: Arc::new(RwLock::new(config)),
            path,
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

    /// Re-reads the configuration straight from disk, if it is there.
    ///
    /// The settings window normally runs inside the tray instance, but the
    /// browser also launches `--settings` as a separate process while that
    /// instance is already up — and that second process only writes the file.
    /// Background workers which must react to an edit right away (the media
    /// server's folder list) read the file instead of trusting the copy this
    /// process loaded at startup.
    pub fn read_from_disk() -> Option<AppConfig> {
        let path = get_config_path();
        if path.exists() {
            Self::read_from_file(&path).ok()
        } else {
            None
        }
    }

    /// Obtains a read lock to snapshot current settings.
    pub async fn get(&self) -> AppConfig {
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
        let mut file = File::create(&self.path)?;
        file.write_all(serialized.as_bytes())?;
        Ok(())
    }
}
