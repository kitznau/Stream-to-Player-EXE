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

    /// Read only for backward compatibility: keep-alive playback is always
    /// enabled, so the code no longer branches on this value.
    #[serde(default = "default_true")]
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
            keep_alive_playback: true,
            media_folders: Vec::new(),
            media_server_uuid: String::new(),
        }
    }
}

fn default_true() -> bool {
    true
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

/// A local IPv4 adapter as reported by Windows.
#[derive(Debug, Clone)]
pub struct LanInterface {
    pub ip: std::net::Ipv4Addr,
    pub description: String,
    pub if_type: u32,
    pub has_gateway: bool,
}

impl LanInterface {
    /// True for adapters that are almost certainly a VPN tunnel, a virtual
    /// switch or a loopback helper rather than the physical home/office LAN.
    pub fn is_virtual(&self) -> bool {
        adapter_is_virtual(&self.description, self.if_type)
    }
}

/// Classifies an adapter by its IANA ifType and description.
///
/// Remote-access VPNs show up either as a tunnel/PPP adapter or as a virtual
/// miniport whose description names the client, so both signals are checked.
fn adapter_is_virtual(description: &str, if_type: u32) -> bool {
    // PPP, loopback, propVirtual and tunnel interfaces never carry the LAN.
    const NON_LAN_TYPES: &[u32] = &[23, 24, 53, 131];
    if NON_LAN_TYPES.contains(&if_type) {
        return true;
    }

    let description = description.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "vpn",
        "tap-",
        "tap windows",
        "wintun",
        "wireguard",
        "tunnel",
        "tailscale",
        "zerotier",
        "openvpn",
        "nordvpn",
        "proton",
        "mullvad",
        "expressvpn",
        "surfshark",
        "hamachi",
        "radmin",
        "virtual",
        "vmware",
        "virtualbox",
        "hyper-v",
        "vethernet",
        "docker",
        "wsl",
        "loopback",
        "bluetooth",
        "teredo",
        "isatap",
        "6to4",
    ];
    MARKERS.iter().any(|marker| description.contains(marker))
}

/// Preference score for a LAN candidate. Physical Wi-Fi/Ethernet wins over
/// anything virtual; a default gateway and a private address break ties.
fn adapter_score(interface: &LanInterface) -> i32 {
    if interface.is_virtual() {
        return -1000;
    }
    let mut score = 0;
    if matches!(interface.if_type, 6 | 71) {
        score += 100;
    }
    if interface.has_gateway {
        score += 40;
    }
    if interface.ip.is_private() {
        score += 20;
    }
    score
}

/// Reads the local IPv4 table straight from Windows.
#[cfg(windows)]
fn enumerate_adapters() -> Vec<LanInterface> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersInfo, IP_ADAPTER_INFO, IP_ADDR_STRING,
    };

    // ERROR_BUFFER_OVERFLOW tells us the required size on the first call.
    let mut size: u32 = 16 * 1024;
    let mut buffer = vec![0u8; size as usize];
    let mut result = unsafe {
        GetAdaptersInfo(
            buffer.as_mut_ptr() as *mut IP_ADAPTER_INFO,
            &mut size,
        )
    };
    if result == 111 {
        buffer.resize(size as usize, 0);
        result = unsafe {
            GetAdaptersInfo(
                buffer.as_mut_ptr() as *mut IP_ADAPTER_INFO,
                &mut size,
            )
        };
    }
    if result != 0 {
        return Vec::new();
    }

    let mut adapters = Vec::new();
    let mut current = buffer.as_ptr() as *const IP_ADAPTER_INFO;
    while !current.is_null() {
        let info = unsafe { &*current };
        let description = c_string(&info.Description);
        let gateway = c_string(&info.GatewayList.IpAddress.String);
        let has_gateway = gateway
            .parse::<std::net::Ipv4Addr>()
            .map(|ip| !ip.is_unspecified())
            .unwrap_or(false);
        let mut address = &info.IpAddressList as *const IP_ADDR_STRING;
        while !address.is_null() {
            let entry = unsafe { &*address };
            if let Ok(ip) = c_string(&entry.IpAddress.String).parse() {
                adapters.push(LanInterface {
                    ip,
                    description: description.clone(),
                    if_type: info.Type,
                    has_gateway,
                });
            }
            address = entry.Next;
        }
        current = info.Next;
    }
    adapters
}

#[cfg(not(windows))]
fn enumerate_adapters() -> Vec<LanInterface> {
    Vec::new()
}

/// Decodes a fixed-size NUL-terminated ASCII buffer.
#[cfg(windows)]
fn c_string(buffer: &[u8]) -> String {
    let end = buffer.iter().position(|byte| *byte == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).trim().to_string()
}

/// Probes the local interfaces to discover the primary LAN IPv4 address.
///
/// Educational note:
/// The Python build asked the OS for all addresses of the machine name and
/// preferred RFC-1918 ranges (192.168/16 → 172.16/12 → 10/8). That is not
/// enough on a machine with an active VPN: the tunnel often owns a 10.x
/// address and hijacks the default route, so the DLNA server would advertise
/// an address the TV cannot reach. We now ask Windows for the adapter table
/// and prefer a physical Wi-Fi/Ethernet interface, ignoring tunnels and
/// virtual miniports. The hostname probe stays as a last-resort fallback.
pub fn detect_lan_ip() -> String {
    if let Some(interface) = enumerate_adapters()
        .into_iter()
        .filter(is_usable_candidate)
        .max_by_key(adapter_score)
    {
        return interface.ip.to_string();
    }

    detect_lan_ip_fallback()
}

/// The best physical LAN address, if one is present.
pub fn preferred_lan_ipv4() -> Option<std::net::Ipv4Addr> {
    enumerate_adapters()
        .into_iter()
        .filter(is_usable_candidate)
        .max_by_key(adapter_score)
        .map(|interface| interface.ip)
}

/// True when `ip` is assigned to a VPN/virtual adapter (and to nothing else).
/// Unknown addresses return `false` so a manually chosen LAN address survives.
pub fn is_virtual_ip(ip: &str) -> bool {
    let Ok(parsed) = ip.trim().parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let matches: Vec<LanInterface> = enumerate_adapters()
        .into_iter()
        .filter(|interface| interface.ip == parsed)
        .collect();
    !matches.is_empty() && matches.iter().all(LanInterface::is_virtual)
}

/// True when `ip` is assigned to any local adapter.
pub fn is_local_ip(ip: &str) -> bool {
    let Ok(parsed) = ip.trim().parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    !parsed.is_unspecified()
        && enumerate_adapters()
            .iter()
            .any(|interface| interface.ip == parsed)
}

fn is_usable_candidate(interface: &LanInterface) -> bool {
    !interface.ip.is_loopback()
        && !interface.ip.is_unspecified()
        && !interface.ip.is_link_local()
        && !interface.is_virtual()
}

fn is_unusable_stored_ip(ip: &str) -> bool {
    let Ok(parsed) = ip.trim().parse::<std::net::Ipv4Addr>() else {
        return true;
    };
    if parsed.is_loopback() || parsed.is_unspecified() || parsed.is_link_local() {
        return true;
    }
    if is_virtual_ip(ip) {
        return true;
    }
    // Not assigned to any adapter right now. That is what a VPN address looks
    // like after the tunnel dropped, so replace it when a physical LAN exists.
    // With no LAN up yet (boot before Wi-Fi connects) keep it untouched.
    !is_local_ip(ip) && preferred_lan_ipv4().is_some()
}

/// Last-resort detection for machines where the adapter table is unavailable.
fn detect_lan_ip_fallback() -> String {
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
            Self::read_from_file(&path, true).unwrap_or_default()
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

    fn read_from_file(
        path: &Path,
        persist_correction: bool,
    ) -> Result<AppConfig, Box<dyn std::error::Error>> {
        let mut file = File::open(path)?;
        let mut content = String::new();
        file.read_to_string(&mut content)?;
        let mut cfg: AppConfig = serde_json::from_str(&content)?;
        // A config saved while a VPN was up may hold the tunnel address.
        // Re-detect so the proxy and DLNA server advertise the physical LAN.
        if is_unusable_stored_ip(&cfg.computer_ip) {
            let detected = detect_lan_ip();
            if detected != "127.0.0.1" {
                cfg.computer_ip = detected;
                // Keep the file truthful too; a stale tunnel address would
                // otherwise come back the next time another process loads it.
                if persist_correction {
                    if let Ok(serialized) = serde_json::to_string_pretty(&cfg) {
                        let _ = std::fs::write(path, serialized);
                    }
                }
            }
        }
        Ok(cfg)
    }

    /// Re-reads the configuration straight from disk, if it is there.
    ///
    /// The Media library dialog normally runs inside the tray instance, but a
    /// `--settings` process can run alongside it and only writes the file.
    /// Background workers which must react to an edit right away (the media
    /// server's folder list) read the file instead of trusting the copy this
    /// process loaded at startup.
    pub fn read_from_disk() -> Option<AppConfig> {
        let path = get_config_path();
        if path.exists() {
            Self::read_from_file(&path, false).ok()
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

#[cfg(test)]
mod tests {
    #[test]
    fn virtual_adapters_are_recognised() {
        assert!(super::adapter_is_virtual("TAP-Windows Adapter V9", 6));
        assert!(super::adapter_is_virtual("WireGuard Tunnel", 53));
        assert!(super::adapter_is_virtual("Hyper-V Virtual Ethernet Adapter", 6));
        assert!(!super::adapter_is_virtual("AIC8800D80 PCIe WiFi", 71));
        assert!(!super::adapter_is_virtual(
            "Realtek Gaming GbE Family Controller",
            6
        ));
    }
}
