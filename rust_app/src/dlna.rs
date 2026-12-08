//! DLNA / UPnP MediaRenderer Control & SSDP Discovery
//!
//! Educational notes:
//! - UPnP (Universal Plug and Play) uses SSDP (Simple Service Discovery Protocol) over UDP
//!   multicast address `239.255.255.250:1900`.
//! - Devices expose XML descriptions that specify service endpoints, such as `AVTransport:1`.
//! - Communication with the MediaRenderer is executed using SOAP 1.1 HTTP requests with
//!   specific `SOAPAction` headers.
//! - Video metadata is transported using DIDL-Lite (Digital Item Description Language) XML envelopes.

use crate::config::ConfigManager;
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use serde::Serialize;
use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Mutex;

/// Represents a discovered DLNA device
#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredDevice {
    pub friendly_name: String,
    pub control_url: String,
    pub host: String,
    pub port: Option<u16>,
    pub location_url: String,
}

static SSDP_MULTICAST_ADDR: &str = "239.255.255.250:1900";
static XML_STATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<CurrentTransportState>(\w+)</CurrentTransportState>"#).unwrap()
});

/// Shared lock ensuring single-threaded sequential execution of SOAP commands to TV devices.
static DLNA_SOAP_LOCK: LazyLock<Arc<Mutex<()>>> = LazyLock::new(|| Arc::new(Mutex::new(())));

/// Global atomic flag caching TV reachability status.
static DLNA_AVAILABLE: AtomicBool = AtomicBool::new(false);

/// Keepalive state for active streaming sessions.
static KEEPALIVE_STATE: LazyLock<Arc<Mutex<Option<(String, tokio::task::JoinHandle<()>)>>>> = 
    LazyLock::new(|| Arc::new(Mutex::new(None)));

pub fn is_dlna_available() -> bool {
    DLNA_AVAILABLE.load(Ordering::Relaxed)
}

fn set_dlna_available(val: bool) {
    DLNA_AVAILABLE.store(val, Ordering::Relaxed);
}

/// Escapes standard XML characters for DIDL-Lite payload construction.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Executes a SOAP 1.1 action against an AVTransport control endpoint.
async fn call_soap(ctrl_url: &str, action: &str, body_xml: &str, timeout_secs: u64) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let envelope = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>{}</s:Body>
</s:Envelope>"#,
        body_xml
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .build()?;

    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/xml; charset=\"utf-8\""));
    headers.insert(
        "SOAPAction",
        HeaderValue::from_str(&format!(r#""urn:schemas-upnp-org:service:AVTransport:1#{}""#, action))?,
    );

    let resp = client
        .post(ctrl_url)
        .headers(headers)
        .body(envelope)
        .send()
        .await?;

    let text = resp.text().await?;
    Ok(text)
}

/// Sends SSDP M-SEARCH multicast datagrams to discover local UPnP media renderers.
pub fn ssdp_search(search_target: &str, local_ip: &str, timeout: Duration) -> Vec<String> {
    let msg = format!(
        "M-SEARCH * HTTP/1.1\r\n\
        HOST: {}\r\n\
        MAN: \"ssdp:discover\"\r\n\
        MX: 3\r\n\
        ST: {}\r\n\r\n",
        SSDP_MULTICAST_ADDR, search_target
    );

    let mut locations = Vec::new();

    // Prefer the physical LAN card. A configured address that belongs to a VPN
    // adapter must not be used for the probe, or the M-SEARCH leaves through
    // the tunnel and no renderer ever sees it.
    let configured = local_ip
        .parse::<Ipv4Addr>()
        .ok()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .filter(|_| !crate::config::is_virtual_ip(local_ip));
    let lan = configured.or_else(crate::config::preferred_lan_ipv4);

    let socket = match search_socket(lan) {
        Some(socket) => socket,
        None => return locations,
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = socket.set_multicast_ttl_v4(4);

    let target: std::net::SocketAddr = SSDP_MULTICAST_ADDR.parse().unwrap();

    let start = std::time::Instant::now();
    let mut buf = [0u8; 4096];
    let loc_re = Regex::new(r"(?i)LOCATION:\s*(\S+)").unwrap();
    let mut seen = HashSet::new();

    // Multicast probes are regularly dropped (Wi-Fi power save, busy routers),
    // so retransmit a few times inside the collection window. A single lost
    // datagram used to turn a working search into "no devices found".
    let mut sends_left = 3u32;
    let mut next_send = start;

    while start.elapsed() < timeout {
        // Compare against the current instant: `start` never moves, so using
        // it here would only ever allow the very first probe to go out.
        if sends_left > 0 && std::time::Instant::now() >= next_send {
            let _ = socket.send_to(msg.as_bytes(), target);
            sends_left -= 1;
            next_send += Duration::from_millis(700);
        }
        if let Ok((len, _)) = socket.recv_from(&mut buf) {
            let resp_text = String::from_utf8_lossy(&buf[..len]);
            if let Some(caps) = loc_re.captures(&resp_text) {
                if let Some(m) = caps.get(1) {
                    let loc = m.as_str().to_string();
                    if seen.insert(loc.clone()) {
                        locations.push(loc);
                    }
                }
            }
        }
    }

    locations
}

/// Builds the multicast probe socket.
///
/// It binds to `0.0.0.0` so unicast replies are accepted on whichever adapter
/// the TV answers through, but `IP_MULTICAST_IF` pins the outgoing M-SEARCH to
/// the physical LAN interface. Without that pin Windows follows the default
/// route, which a VPN has usually taken over.
fn search_socket(lan: Option<Ipv4Addr>) -> Option<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    // Without a physical interface the datagram would leave through the
    // default route, which belongs to the VPN while it is connected. A TV on
    // the LAN would never see it, so report failure instead of probing.
    let lan = lan?;

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    socket.set_reuse_address(true).ok()?;
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .ok()?;
    socket.set_multicast_if_v4(&lan).ok()?;
    let _ = socket.set_multicast_ttl_v4(4);
    let _ = socket.set_multicast_loop_v4(false);
    Some(socket.into())
}

/// Parses UPnP device XML description, retrieving device Friendly Name and AVTransport Control URL.
pub fn parse_device_description(xml_data: &[u8], base_url: &str) -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
    let mut reader = Reader::from_reader(xml_data);
    let mut buf = Vec::new();

    let mut friendly_name = String::new();
    let mut control_url = String::new();

    let mut in_friendly_name = false;
    let mut in_service = false;
    let mut current_service_type = String::new();
    let mut current_control_url = String::new();
    let mut in_service_type = false;
    let mut in_control_url = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"friendlyName" => in_friendly_name = true,
                b"service" => {
                    in_service = true;
                    current_service_type.clear();
                    current_control_url.clear();
                }
                b"serviceType" if in_service => in_service_type = true,
                b"controlURL" if in_service => in_control_url = true,
                _ => {}
            },
            Ok(Event::Text(e)) => {
                if in_friendly_name {
                    friendly_name = e.unescape()?.to_string();
                } else if in_service_type {
                    current_service_type = e.unescape()?.to_string();
                } else if in_control_url {
                    current_control_url = e.unescape()?.to_string();
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"friendlyName" => in_friendly_name = false,
                b"serviceType" => in_service_type = false,
                b"controlURL" => in_control_url = false,
                b"service" => {
                    in_service = false;
                    if current_service_type.contains("AVTransport") && !current_control_url.is_empty() {
                        control_url = current_control_url.clone();
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string().into()),
            _ => {}
        }
        buf.clear();
    }

    if control_url.is_empty() {
        return Err("AVTransport service not found in UPnP device description".into());
    }

    // Resolve relative control URL against base
    let base_parsed = reqwest::Url::parse(base_url)?;
    let resolved_url = base_parsed.join(&control_url)?;

    Ok((friendly_name.trim().to_string(), resolved_url.to_string()))
}

/// Persists a successful discovery (control URL, friendly name, host/port, timestamp).
async fn apply_discovered(
    cfg_mgr: &ConfigManager,
    ctrl_url: &str,
    name: &str,
    host: &str,
    port: Option<u16>,
) {
    let ctrl = ctrl_url.to_string();
    let friendly = name.to_string();
    let host = host.to_string();
    cfg_mgr
        .update(|c| {
            c.dlna_control_url = ctrl.clone();
            c.dlna_friendly_name = friendly.clone();
            if !host.is_empty() {
                c.dlna_host = host.clone();
            }
            if port.is_some() {
                c.dlna_port = port;
            }
            c.dlna_last_discovered = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
        })
        .await
        .ok();
}

/// Discovers DLNA MediaRenderers on the LAN and updates the configuration with the first found device.
pub async fn discover_dlna(cfg_mgr: &ConfigManager) -> Result<(bool, String), Box<dyn std::error::Error + Send + Sync>> {
    let devices = discover_all_dlna(cfg_mgr).await?;
    
    if let Some(device) = devices.first() {
        apply_discovered(cfg_mgr, &device.control_url, &device.friendly_name, &device.host, device.port).await;
        set_dlna_available(true);
        return Ok((true, if device.friendly_name.is_empty() { "Device found".to_string() } else { device.friendly_name.clone() }));
    }

    Ok((false, "DLNA MediaRenderer not found".to_string()))
}

/// Discovers all DLNA MediaRenderers on the LAN and returns a list of devices.
/// Does not automatically apply/save the first device found.
pub async fn discover_all_dlna(cfg_mgr: &ConfigManager) -> Result<Vec<DiscoveredDevice>, Box<dyn std::error::Error + Send + Sync>> {
    let cfg = cfg_mgr.get().await;
    let local_ip = cfg.computer_ip.clone();

    // Perform SSDP search in a blocking thread to avoid async runtime socket blocking
    let locations = tokio::task::spawn_blocking(move || {
        let mut locs = Vec::new();
        for target in ["urn:schemas-upnp-org:device:MediaRenderer:1", "ssdp:all"] {
            for loc in ssdp_search(target, &local_ip, Duration::from_secs(4)) {
                if !locs.contains(&loc) {
                    locs.push(loc);
                }
            }
        }
        locs
    })
    .await?;

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;

    let mut devices = Vec::new();

    for loc in &locations {
        if let Ok(resp) = http_client.get(loc).send().await {
            if let Ok(bytes) = resp.bytes().await {
                if let Ok((name, ctrl_url)) = parse_device_description(&bytes, loc) {
                    if let Ok(parsed_loc) = reqwest::Url::parse(loc) {
                        let host = parsed_loc.host_str().unwrap_or_default().to_string();
                        let port = parsed_loc.port();
                        devices.push(DiscoveredDevice {
                            friendly_name: name,
                            control_url: ctrl_url,
                            host,
                            port,
                            location_url: loc.clone(),
                        });
                    }
                }
            }
        }
    }

    // Fallback: probe the saved host:port directly
    let (saved_host, saved_port) = {
        let cfg = cfg_mgr.get().await;
        (cfg.dlna_host.clone(), cfg.dlna_port)
    };
    if !saved_host.is_empty() {
        if let Some(port) = saved_port {
            for cpath in ["/", "/desc.xml", "/description.xml", "/device.xml", "/rootDesc.xml"] {
                let url = format!("http://{}:{}{}", saved_host, port, cpath);
                if let Ok(resp) = http_client.get(&url).send().await {
                    if let Ok(bytes) = resp.bytes().await {
                        if let Ok((name, ctrl_url)) = parse_device_description(&bytes, &url) {
                            // Check if this device is already in the list
                            let exists = devices.iter().any(|d| d.control_url == ctrl_url);
                            if !exists {
                                devices.push(DiscoveredDevice {
                                    friendly_name: name,
                                    control_url: ctrl_url,
                                    host: saved_host.clone(),
                                    port: Some(port),
                                    location_url: url,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // Refresh the cache the Explorer context menu reads for its submenu. An
    // empty sweep must not wipe it (the search is best-effort), and the saved
    // TV is always kept listed even when it never answers SSDP.
    if !devices.is_empty() {
        cache_discovered_devices(&devices);
    }
    seed_device_cache(&cfg);

    Ok(devices)
}

/// Caches the discovered renderers for the Explorer context menu.
///
/// The modern context menu asks for sub-commands while the menu is opening, so
/// a live SSDP sweep (several seconds) is impossible there. The shell instead
/// reads this file, which every discovery run refreshes. Format: one
/// `name<TAB>control URL` line per TV.
fn cache_discovered_devices(devices: &[DiscoveredDevice]) {
    let path = std::env::temp_dir().join("stream_to_player_devices.txt");
    let mut text = String::new();
    let mut seen: Vec<&str> = Vec::new();
    for device in devices {
        let control_url = device.control_url.trim();
        if control_url.is_empty() || seen.contains(&control_url) {
            continue;
        }
        seen.push(control_url);
        let name = device.friendly_name.replace(['\t', '\r', '\n'], " ");
        let name = name.trim();
        let name = if name.is_empty() {
            device.location_url.trim()
        } else {
            name
        };
        text.push_str(name);
        text.push('\t');
        text.push_str(control_url);
        text.push('\n');
    }
    let _ = std::fs::write(path, text);
}

/// Adds the saved TV to the Explorer device cache if it is not listed yet.
///
/// Startup discovery is skipped when the saved renderer already answers, so
/// without this the context-menu submenu would stay empty until the user ran
/// "Find TV" once.
pub fn seed_device_cache(cfg: &crate::config::AppConfig) {
    let control_url = cfg.dlna_control_url.trim();
    if control_url.is_empty() {
        return;
    }

    let path = std::env::temp_dir().join("stream_to_player_devices.txt");
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    let already_listed = text
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .any(|(_, url)| url.trim() == control_url);
    if already_listed {
        return;
    }

    let name = if cfg.dlna_friendly_name.is_empty() {
        cfg.dlna_host.as_str()
    } else {
        cfg.dlna_friendly_name.as_str()
    };
    if name.is_empty() {
        return;
    }

    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&name.replace(['\t', '\r', '\n'], " "));
    text.push('\t');
    text.push_str(control_url);
    text.push('\n');
    let _ = std::fs::write(path, text);
}

/// Checks whether the configured DLNA device responds to a lightweight GetTransportInfo query.
pub async fn check_dlna_availability(ctrl_url: &str) -> bool {
    if ctrl_url.is_empty() {
        set_dlna_available(false);
        return false;
    }

    let body = r#"<u:GetTransportInfo xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:GetTransportInfo>"#;
    let is_ok = call_soap(ctrl_url, "GetTransportInfo", body, 3).await.is_ok();
    set_dlna_available(is_ok);
    is_ok
}

/// Initiates DLNA casting of a stream URL to the configured AVTransport endpoint.
///
/// `target` overrides the saved control URL, which is how the Explorer device
/// submenu casts to a TV without rewriting the user's settings.
pub async fn dlna_cast(
    cfg_mgr: &ConfigManager,
    mut cast_url: String,
    title: &str,
    target: Option<&str>,
) -> serde_json::Value {
    let cfg = cfg_mgr.get().await;
    let ctrl_url = match target {
        Some(url) if !url.is_empty() => url.to_string(),
        _ => cfg.dlna_control_url.clone(),
    };
    if ctrl_url.is_empty() {
        return serde_json::json!({
            "success": false,
            "error": "DLNA TV not found. Pick a TV from the tray menu."
        });
    }

    let lan_ip = &cfg.computer_ip;
    if !lan_ip.is_empty() && lan_ip != "127.0.0.1" && lan_ip != "localhost" {
        cast_url = cast_url.replace("127.0.0.1", lan_ip).replace("localhost", lan_ip);
    }

    let (mime, op, flags) = if cast_url.to_lowercase().ends_with(".m3u8") {
        ("application/vnd.apple.mpegurl", "00", "81700000000000000000000000000000")
    } else if cast_url.to_lowercase().ends_with(".ts") {
        ("video/mp2t", "00", "81700000000000000000000000000000")
    } else {
        ("video/mp4", "01", "01700000000000000000000000000000")
    };

    let proto = format!("http-get:*:{}:DLNA.ORG_OP={};DLNA.ORG_CI=0;DLNA.ORG_FLAGS={}", mime, op, flags);
    let su = xml_escape(&cast_url);
    let title_esc = xml_escape(if title.is_empty() { "Video" } else { title });

    let meta = format!(
        r#"&lt;DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"&gt;&lt;item id="0" parentID="-1" restricted="0"&gt;&lt;dc:title&gt;{}&lt;/dc:title&gt;&lt;upnp:class&gt;object.item.videoItem&lt;/upnp:class&gt;&lt;res protocolInfo="{}"&gt;{}&lt;/res&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;"#,
        title_esc, proto, su
    );

    let _guard = DLNA_SOAP_LOCK.lock().await;

    // 1. Send Stop command (ignore errors if not currently playing)
    let stop_body = r#"<u:Stop xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:Stop>"#;
    let _ = call_soap(&ctrl_url, "Stop", stop_body, 4).await;

    // 2. Set AVTransport URI with DIDL-Lite metadata
    let set_uri_body = format!(
        r#"<u:SetAVTransportURI xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID><CurrentURI>{}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData></u:SetAVTransportURI>"#,
        su, meta
    );
    if let Err(e) = call_soap(&ctrl_url, "SetAVTransportURI", &set_uri_body, 8).await {
        return serde_json::json!({ "success": false, "error": format!("SetURI error: {}", e) });
    }

    // 3. Send Play command
    let play_body = r#"<u:Play xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID><Speed>1</Speed></u:Play>"#;
    let result = match call_soap(&ctrl_url, "Play", play_body, 8).await {
        Ok(_) => serde_json::json!({ "success": true, "castUrl": cast_url }),
        Err(e) => serde_json::json!({ "success": false, "error": format!("Play error: {}", e) }),
    };
    
    // Start keepalive if cast was successful
    if result.get("success").and_then(|v| v.as_bool()).unwrap_or(false) {
        // The TV just accepted a SOAP command, so the tray may show it as linked.
        set_dlna_available(true);
        start_keepalive_for_target(&ctrl_url).await;
    }
    
    result
}

/// Stops playback on an explicit renderer.
///
/// Called before announcing a new stream so the TV always ends the previous
/// one first instead of ignoring (or interleaving with) the new URI.
pub async fn dlna_stop_target(ctrl_url: &str) -> bool {
    if ctrl_url.is_empty() {
        return false;
    }
    let _guard = DLNA_SOAP_LOCK.lock().await;
    let stop_body = r#"<u:Stop xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:Stop>"#;
    call_soap(ctrl_url, "Stop", stop_body, 5).await.is_ok()
}

/// Stops active DLNA playback.
pub async fn dlna_stop(cfg_mgr: &ConfigManager) -> serde_json::Value {
    let cfg = cfg_mgr.get().await;
    let ctrl_url = cfg.dlna_control_url.clone();
    if ctrl_url.is_empty() {
        return serde_json::json!({ "success": false, "error": "DLNA TV not found" });
    }

    let _guard = DLNA_SOAP_LOCK.lock().await;
    let stop_body = r#"<u:Stop xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:Stop>"#;
    let result = match call_soap(&ctrl_url, "Stop", stop_body, 5).await {
        Ok(_) => serde_json::json!({ "success": true }),
        Err(e) => serde_json::json!({ "success": false, "error": e.to_string() }),
    };
    
    // Stop keepalive. A successful Stop also proves the TV is still reachable.
    stop_keepalive_for_current(cfg_mgr).await;
    if result.get("success").and_then(|v| v.as_bool()).unwrap_or(false) {
        set_dlna_available(true);
    }
    
    result
}

/// Retrieves the current DLNA player transport state (PLAYING, STOPPED, PAUSED_PLAYBACK, etc.).
pub async fn dlna_get_transport_state(cfg_mgr: &ConfigManager) -> serde_json::Value {
    let cfg = cfg_mgr.get().await;
    let ctrl_url = cfg.dlna_control_url;
    if ctrl_url.is_empty() {
        return serde_json::json!({ "success": false, "error": "DLNA TV not found", "state": "UNKNOWN" });
    }

    let _guard = DLNA_SOAP_LOCK.lock().await;
    let body = r#"<u:GetTransportInfo xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:GetTransportInfo>"#;
    match call_soap(&ctrl_url, "GetTransportInfo", body, 5).await {
        Ok(resp) => {
            set_dlna_available(true);
            let state = XML_STATE_RE
                .captures(&resp)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| "UNKNOWN".to_string());
            serde_json::json!({ "success": true, "state": state })
        }
        Err(e) => {
            set_dlna_available(false);
            serde_json::json!({ "success": false, "error": e.to_string(), "state": "UNKNOWN" })
        }
    }
}

/// Starts a keepalive task that periodically checks the transport state of the playing stream.
/// Returns a handle that can be used to stop the keepalive.
pub fn start_keepalive(ctrl_url: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            interval.tick().await;
            
            let body = r#"<u:GetTransportInfo xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:GetTransportInfo>"#;
            match call_soap(&ctrl_url, "GetTransportInfo", body, 5).await {
                Ok(resp) => {
                    set_dlna_available(true);
                    if let Some(caps) = XML_STATE_RE.captures(&resp) {
                        if let Some(state_match) = caps.get(1) {
                            let state = state_match.as_str();
                            // Stop keepalive if stream has ended. The TV still
                            // answered, so it stays "linked" in the tray.
                            if state == "STOPPED" || state == "END_OF_MEDIA" || state == "NO_MEDIA_PRESENT" {
                                break;
                            }
                        }
                    }
                }
                Err(_) => {
                    // If we can't reach the device, stop keepalive
                    set_dlna_available(false);
                    break;
                }
            }
        }
    })
}

/// Stops the keepalive task for the given control URL.
pub async fn stop_keepalive(ctrl_url: &str) {
    let mut guard = KEEPALIVE_STATE.lock().await;
    if let Some((url, handle)) = guard.take() {
        if url == ctrl_url {
            handle.abort();
        }
    }
}

/// Starts keepalive for an explicit control URL (a cast can target a device
/// that is not the saved one, e.g. from the Explorer submenu).
pub async fn start_keepalive_for_target(ctrl_url: &str) {
    if !ctrl_url.is_empty() {
        let handle = start_keepalive(ctrl_url.to_string());
        let mut guard = KEEPALIVE_STATE.lock().await;
        // Replace, do not stack: only one cast is live at a time.
        if let Some((_, previous)) = guard.take() {
            previous.abort();
        }
        *guard = Some((ctrl_url.to_string(), handle));
    }
}

/// Stops keepalive for an explicit control URL.
pub async fn stop_keepalive_for_target(ctrl_url: &str) {
    if !ctrl_url.is_empty() {
        stop_keepalive(ctrl_url).await;
    }
}

/// Stops keepalive for the currently configured DLNA device.
pub async fn stop_keepalive_for_current(cfg_mgr: &ConfigManager) {
    let cfg = cfg_mgr.get().await;
    let ctrl_url = cfg.dlna_control_url;
    if !ctrl_url.is_empty() {
        stop_keepalive(&ctrl_url).await;
    }
}

/// Background worker that keeps the tray's TV link indicator honest.
///
/// A minute is short enough that turning the TV on or off is reflected while
/// the user is looking at the tray, and a single GetTransportInfo request per
/// minute is negligible on a LAN.
pub fn start_dlna_poller(cfg_mgr: ConfigManager) {
    tokio::spawn(async move {
        loop {
            let cfg = cfg_mgr.get().await;
            if !cfg.dlna_control_url.is_empty() {
                check_dlna_availability(&cfg.dlna_control_url).await;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

/// Keeps the Explorer context-menu device cache current.
///
/// The shell asks for sub-commands while the menu is opening, so it can only
/// show what was cached beforehand. This worker sweeps the network right after
/// start and then every `REFRESH_SECS`, rewriting
/// `%TEMP%\stream_to_player_devices.txt` — without ever touching the
/// configured TV, so a stale or switched-off renderer simply drops out of the
/// menu while the saved one stays listed via [`seed_device_cache`].
pub fn start_device_cache_refresh(cfg_mgr: ConfigManager) {
    const REFRESH_SECS: u64 = 300;

    tokio::spawn(async move {
        loop {
            if let Err(e) = discover_all_dlna(&cfg_mgr).await {
                eprintln!("[DLNA] Background device scan failed: {e}");
            }
            tokio::time::sleep(Duration::from_secs(REFRESH_SECS)).await;
        }
    });
}

/// One-shot startup discovery, throttled to once a day while the saved TV is reachable.
///
/// The Python build did this so every browser launch did not fire an SSDP sweep:
/// if a control URL exists, answers, and was discovered less than 24 h ago, skip.
pub async fn auto_discover_dlna(cfg_mgr: ConfigManager) {
    const DISCOVER_INTERVAL: f64 = 86_400.0;

    let cfg = cfg_mgr.get().await;
    // Populate the Explorer submenu immediately with the saved TV; a scan may
    // take seconds and is skipped entirely when the device is reachable.
    seed_device_cache(&cfg);
    let has_url = !cfg.dlna_control_url.is_empty();
    let reachable = if has_url {
        check_dlna_availability(&cfg.dlna_control_url).await
    } else {
        false
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    if has_url && reachable && now - cfg.dlna_last_discovered < DISCOVER_INTERVAL {
        return;
    }

    tokio::spawn(async move {
        if let Ok((true, info)) = discover_dlna(&cfg_mgr).await {
            eprintln!("[DLNA] Discovery: {}", info);
            let cfg = cfg_mgr.get().await;
            if !cfg.dlna_control_url.is_empty() {
                check_dlna_availability(&cfg.dlna_control_url).await;
            }
        }
    });
}
