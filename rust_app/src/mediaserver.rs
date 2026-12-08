//! DLNA MediaServer — shares local folders with apps on the LAN.
//!
//! Educational notes:
//! A UPnP MediaServer is three small pieces:
//!
//! 1. an **SSDP announcer** so control points (BubbleUPnP, VLC, a smart TV)
//!    can find us: answers `M-SEARCH` on `239.255.255.250:1900` and pushes
//!    `ssdp:alive` notifications so we stay in their device list;
//! 2. an **XML description** (`/desc.xml` plus the two service SCPDs) that
//!    says *what* we expose — here a `MediaServer:1` with `ContentDirectory`
//!    and `ConnectionManager`;
//! 3. a **SOAP endpoint** implementing `ContentDirectory:Browse`, which
//!    returns the catalogue as DIDL-Lite.
//!
//! The media itself travels over plain HTTP with `Range` support, because
//! every player seeks: a server that answers `200` to a `Range` request
//! cannot be scrubbed.
//!
//! Object ids are FNV-1a hashes of the absolute path — stable across restarts
//! (a control point may resume from an id it cached) and opaque enough not to
//! leak the whole path in every message.

use crate::config::{detect_lan_ip, is_video_file, ConfigManager};
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use regex::Regex;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio::net::TcpListener;
use tokio::sync::RwLock;

// ── Tunables ────────────────────────────────────────────────────────────────

/// First port tried for the HTTP endpoint; the proxy owns 8085-8094.
const BASE_PORT: u16 = 8200;
const PORT_ATTEMPTS: u16 = 10;

const SSDP_MULTICAST: &str = "239.255.255.250:1900";
/// Mirrors the notify interval: a control point drops us this long after the
/// last `alive`, so closing the app clears the device from the phone.
const SSDP_MAX_AGE: u64 = 300;
const NOTIFY_INTERVAL: Duration = Duration::from_secs(120);

/// Caps so a huge or network-mounted tree cannot stall a Browse.
const MAX_ITEMS: usize = 20_000;
const MAX_DEPTH: usize = 10;
/// How long a built catalogue is reused before it is rebuilt (picks up new
/// files copied into a shared folder while the app runs).
const INDEX_TTL: Duration = Duration::from_secs(60);

const SERVICE_CD: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
const SERVICE_CM: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
const DEVICE_TYPE: &str = "urn:schemas-upnp-org:device:MediaServer:1";

/// Device icons advertised in `<iconList>`. Without them control points show a
/// blank/generic tile for the server, which is what "no icon in the network"
/// looks like. Generated from `icon.ico` and embedded so the EXE stays
/// self-contained.
const ICON_48: &[u8] = include_bytes!("../assets/icon-48.png");
const ICON_120: &[u8] = include_bytes!("../assets/icon-120.png");

// ── State ───────────────────────────────────────────────────────────────────

struct Node {
    id: String,
    parent: String,
    title: String,
    path: PathBuf,
    container: bool,
    children: Vec<Arc<Node>>,
    size: u64,
    mime: &'static str,
    class: &'static str,
}

struct Index {
    /// Folder list the catalogue was built from — compared on every Browse so
    /// an edit from the Media library dialog takes effect without a restart.
    folders: Vec<String>,
    built: Instant,
    by_id: HashMap<String, Arc<Node>>,
}

#[derive(Clone)]
struct State {
    cfg_mgr: ConfigManager,
    uuid: Arc<RwLock<String>>,
    base_url: Arc<RwLock<String>>,
    index: Arc<RwLock<Option<Arc<Index>>>>,
}

// ── Entry point ─────────────────────────────────────────────────────────────

/// Actual HTTP port once the server bound, 0 while it is off.
static HTTP_PORT: AtomicU16 = AtomicU16::new(0);

/// True once the HTTP endpoint is accepting connections (SSDP follows it).
pub fn is_running() -> bool {
    http_port().is_some()
}

/// Port the media server actually listens on (`8200` unless it was taken).
pub fn http_port() -> Option<u16> {
    let port = HTTP_PORT.load(Ordering::Relaxed);
    (port != 0).then_some(port)
}

/// Starts the HTTP endpoint and the SSDP announcer in the background.
///
/// Only the primary (tray) instance calls this; a helper instance that merely
/// casts a file must not claim port 8200 or announce a second device.
pub fn start(cfg_mgr: ConfigManager) {
    eprintln!("[MediaServer] Starting media server");
    tokio::spawn(async move {
        let uuid = ensure_uuid(&cfg_mgr).await;

        let listener = match bind_http().await {
            Some(l) => l,
            None => {
                eprintln!(
                    "[MediaServer] no free port in {}..={}; media sharing stays off",
                    BASE_PORT,
                    BASE_PORT + PORT_ATTEMPTS - 1
                );
                return;
            }
        };
        let port = match listener.local_addr() {
            Ok(a) => a.port(),
            Err(e) => {
                eprintln!("[MediaServer] local_addr failed: {e}");
                return;
            }
        };
        HTTP_PORT.store(port, Ordering::Relaxed);

        // Control points fetch the description by IP, so advertise the LAN
        // address rather than 0.0.0.0 (a stale config falls back to a probe).
        let ip = lan_ip(&cfg_mgr.get().await.computer_ip);
        let base_url = format!("http://{ip}:{port}");

        let state = State {
            cfg_mgr,
            uuid: Arc::new(RwLock::new(uuid.clone())),
            base_url: Arc::new(RwLock::new(base_url.clone())),
            index: Arc::new(RwLock::new(None)),
        };

        // SSDP runs outside the async runtime, so mirror the advertised URL in
        // a std lock. A small watcher keeps both copies in sync when the VPN is
        // toggled, Wi-Fi reconnects or the DHCP lease changes while we run.
        let ssdp_location = Arc::new(std::sync::RwLock::new(format!("{base_url}/desc.xml")));
        {
            let watch_url = state.base_url.clone();
            let watch_location = ssdp_location.clone();
            let watch_cfg = state.cfg_mgr.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(20)).await;

                    let configured = watch_cfg.get().await.computer_ip;
                    let next = if crate::config::is_local_ip(&configured)
                        && !crate::config::is_virtual_ip(&configured)
                    {
                        configured.clone()
                    } else {
                        match crate::config::preferred_lan_ipv4() {
                            Some(ip) => ip.to_string(),
                            None => lan_ip(&configured),
                        }
                    };
                    if next.is_empty() || next == "127.0.0.1" {
                        continue;
                    }

                    let desired = format!("http://{next}:{port}");
                    if watch_url.read().await.as_str() == desired {
                        continue;
                    }
                    *watch_url.write().await = desired.clone();
                    if let Ok(mut location) = watch_location.write() {
                        *location = format!("{desired}/desc.xml");
                    }
                    if next != configured {
                        let _ = watch_cfg.update(|c| c.computer_ip = next.clone()).await;
                    }
                    eprintln!("[MediaServer] LAN address changed, now sharing at {desired}");
                }
            });
        }

        {
            let state = state.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| {
                    let state = state.clone();
                    async move { handle(state, req).await }
                });
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            let io = TokioIo::new(stream);
                            let service = service.clone();
                            tokio::spawn(async move {
                                let _ = http1::Builder::new().serve_connection(io, service).await;
                            });
                        }
                        Err(e) => {
                            eprintln!("[MediaServer] accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                }
            });
        }

        // SSDP runs on its own OS threads: a blocking UDP read loop has no
        // business occupying an async worker.
        let ssdp_uuid = uuid.clone();
        let ssdp_lan = ip
            .parse::<Ipv4Addr>()
            .ok()
            .filter(|ip| !ip.is_loopback() && !ip.is_unspecified());
        std::thread::spawn(move || ssdp_main(ssdp_uuid, ssdp_location, ssdp_lan));

        // Warm the catalogue so the first Browse from the phone is instant.
        let warm = state.clone();
        tokio::spawn(async move {
            let _ = load_index(&warm).await;
        });

        eprintln!("[MediaServer] sharing folders at {base_url}");
    });
}

async fn bind_http() -> Option<TcpListener> {
    for offset in 0..PORT_ATTEMPTS {
        let addr: SocketAddr = format!("0.0.0.0:{}", BASE_PORT + offset).parse().ok()?;
        if let Ok(listener) = TcpListener::bind(addr).await {
            return Some(listener);
        }
    }
    None
}

/// The device UDN, generated once and persisted so the phone does not see a
/// brand-new renderer after every restart.
async fn ensure_uuid(cfg_mgr: &ConfigManager) -> String {
    let existing = cfg_mgr.get().await.media_server_uuid;
    if !existing.is_empty() {
        return existing;
    }
    let fresh = new_guid();
    if let Err(e) = cfg_mgr.update(|c| c.media_server_uuid = fresh.clone()).await {
        eprintln!("[MediaServer] could not persist device uuid: {e}");
    }
    fresh
}

fn new_guid() -> String {
    #[repr(C)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoCreateGuid(pg: *mut Guid) -> i32;
    }

    let mut g = Guid {
        d1: 0,
        d2: 0,
        d3: 0,
        d4: [0; 8],
    };
    if unsafe { CoCreateGuid(&mut g) } == 0 {
        return format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            g.d1, g.d2, g.d3, g.d4[0], g.d4[1], g.d4[2], g.d4[3], g.d4[4], g.d4[5], g.d4[6], g.d4[7]
        );
    }
    // Extremely unlikely; fall back to a time-based id rather than panicking.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:08x}-0000-4000-8000-{:012x}", (nanos as u32) ^ 0x5354_5031, nanos & 0x0000_FFFF_FFFF)
}

fn lan_ip(configured: &str) -> String {
    // Advertise an address only if it is really assigned to a physical
    // adapter. A value left behind by a VPN that has since disconnected is
    // not on any adapter, so trusting it would send the TV to a dead host.
    if crate::config::is_local_ip(configured) && !crate::config::is_virtual_ip(configured) {
        return configured.to_string();
    }
    crate::config::preferred_lan_ipv4()
        .map(|ip| ip.to_string())
        .unwrap_or_else(detect_lan_ip)
}

// ── HTTP routing ────────────────────────────────────────────────────────────

async fn handle(
    state: State,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();

    // Control points poll eventing. We never emit change notifications, but
    // accepting the subscription keeps them from retrying in a loop.
    if method == "SUBSCRIBE" || method == "UNSUBSCRIBE" {
        let sid = format!("uuid:{}", state.uuid.read().await);
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("SID", sid)
            .header("TIMEOUT", "Second-1800")
            .body(empty_body())
            .unwrap_or_else(|_| Response::new(empty_body())));
    }

    let response = match method.as_str() {
        "GET" | "HEAD" => match path.as_str() {
            "/desc.xml" => {
                let body = device_desc(&state.uuid.read().await, &state.base_url.read().await);
                xml_response(&body)
            }
            "/ContentDirectory.xml" => xml_response(SCPD_CONTENT_DIRECTORY),
            "/ConnectionManager.xml" => xml_response(SCPD_CONNECTION_MANAGER),
            "/icon-48.png" => image_response(ICON_48),
            "/icon-120.png" => image_response(ICON_120),
            "/media" | "/media/" => text_response(StatusCode::OK, "Stream to Player media server"),
            p if p.starts_with("/media/") => {
                let id = percent_decode(&p["/media/".len()..]);
                let range = header_value(&req, "range");
                let head = method == "HEAD";
                serve_media(&state, &id, range.as_deref(), head).await
            }
            _ => text_response(StatusCode::NOT_FOUND, "Not found"),
        },
        "POST" => {
            // Headers first: `into_body()` consumes the request.
            let soap_action = header_value(&req, "soapaction");
            let raw = req
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let body = String::from_utf8_lossy(&raw).to_string();
            match path.as_str() {
                "/ctl/ContentDirectory" => {
                    soap_content_directory(&state, soap_action.as_deref(), &body).await
                }
                "/ctl/ConnectionManager" => {
                    soap_connection_manager(soap_action.as_deref(), &body)
                }
                _ => text_response(StatusCode::NOT_FOUND, "Not found"),
            }
        }
        _ => text_response(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed"),
    };

    Ok(response)
}

fn header_value<B>(req: &Request<B>, name: &str) -> Option<String> {
    req.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string())
}

fn empty_body() -> BoxBody<Bytes, Infallible> {
    Full::new(Bytes::new())
        .map_err(|e| match e {})
        .boxed()
}

fn xml_response(xml: &str) -> Response<BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
        .header(CONTENT_LENGTH, xml.len().to_string())
        .body(Full::new(Bytes::copy_from_slice(xml.as_bytes())).map_err(|e| match e {}).boxed())
        .unwrap_or_else(|_| Response::new(empty_body()))
}

fn text_response(status: StatusCode, text: &str) -> Response<BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=\"utf-8\"")
        .header(CONTENT_LENGTH, text.len().to_string())
        .body(Full::new(Bytes::copy_from_slice(text.as_bytes())).map_err(|e| match e {}).boxed())
        .unwrap_or_else(|_| Response::new(empty_body()))
}

/// Serves an embedded PNG (device icon) with a cacheable content type.
fn image_response(bytes: &'static [u8]) -> Response<BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "image/png")
        .header(CONTENT_LENGTH, bytes.len().to_string())
        .body(Full::new(Bytes::from_static(bytes)).map_err(|e| match e {}).boxed())
        .unwrap_or_else(|_| Response::new(empty_body()))
}

// ── Device description & service SCPDs ──────────────────────────────────────

fn device_desc(uuid: &str, base_url: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" configId="1">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <device>
  <deviceType>{DEVICE_TYPE}</deviceType>
  <friendlyName>Stream to Player</friendlyName>
  <manufacturer>Stream to Player</manufacturer>
  <modelDescription>Shares local video and audio folders over DLNA</modelDescription>
  <modelName>Stream to Player</modelName>
  <modelNumber>{version}</modelNumber>
  <serialNumber>1</serialNumber>
  <UDN>uuid:{uuid}</UDN>
  <dlna:X_DLNADOC xmlns:dlna="urn:schemas-dlna-org:device-1-0">DMS-1.50</dlna:X_DLNADOC>
  <iconList>
   <icon>
    <mimetype>image/png</mimetype>
    <width>48</width><height>48</height><depth>24</depth>
    <url>{base_url}/icon-48.png</url>
   </icon>
   <icon>
    <mimetype>image/png</mimetype>
    <width>120</width><height>120</height><depth>24</depth>
    <url>{base_url}/icon-120.png</url>
   </icon>
  </iconList>
  <serviceList>
   <service>
    <serviceType>{SERVICE_CM}</serviceType>
    <serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId>
    <SCPDURL>/ConnectionManager.xml</SCPDURL>
    <controlURL>/ctl/ConnectionManager</controlURL>
    <eventSubURL>/evt/ConnectionManager</eventSubURL>
   </service>
   <service>
    <serviceType>{SERVICE_CD}</serviceType>
    <serviceId>urn:upnp-org:serviceId:ContentDirectory</serviceId>
    <SCPDURL>/ContentDirectory.xml</SCPDURL>
    <controlURL>/ctl/ContentDirectory</controlURL>
    <eventSubURL>/evt/ContentDirectory</eventSubURL>
   </service>
  </serviceList>
  <presentationURL>{base_url}/</presentationURL>
 </device>
</root>
"#
    )
}

const SCPD_CONTENT_DIRECTORY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <actionList>
  <action>
   <name>Browse</name>
   <argumentList>
    <argument><name>ObjectID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_ObjectID</relatedStateVariable></argument>
    <argument><name>BrowseFlag</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_BrowseFlag</relatedStateVariable></argument>
    <argument><name>Filter</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Filter</relatedStateVariable></argument>
    <argument><name>StartingIndex</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Index</relatedStateVariable></argument>
    <argument><name>RequestedCount</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
    <argument><name>SortCriteria</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_SortCriteria</relatedStateVariable></argument>
    <argument><name>Result</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Result</relatedStateVariable></argument>
    <argument><name>NumberReturned</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
    <argument><name>TotalMatches</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Count</relatedStateVariable></argument>
    <argument><name>UpdateID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_UpdateID</relatedStateVariable></argument>
   </argumentList>
  </action>
  <action>
   <name>GetSearchCapabilities</name>
   <argumentList><argument><name>SearchCaps</name><direction>out</direction><relatedStateVariable>SearchCapabilities</relatedStateVariable></argument></argumentList>
  </action>
  <action>
   <name>GetSortCapabilities</name>
   <argumentList><argument><name>SortCaps</name><direction>out</direction><relatedStateVariable>SortCapabilities</relatedStateVariable></argument></argumentList>
  </action>
  <action>
   <name>GetSystemUpdateID</name>
   <argumentList><argument><name>Id</name><direction>out</direction><relatedStateVariable>SystemUpdateID</relatedStateVariable></argument></argumentList>
  </action>
 </actionList>
 <serviceStateTable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_ObjectID</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Result</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_BrowseFlag</name><dataType>string</dataType><allowedValueList><allowedValue>BrowseMetadata</allowedValue><allowedValue>BrowseDirectChildren</allowedValue></allowedValueList></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Filter</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_SortCriteria</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Index</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Count</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_UpdateID</name><dataType>ui4</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>SearchCapabilities</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>SortCapabilities</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="yes"><name>SystemUpdateID</name><dataType>ui4</dataType></stateVariable>
 </serviceStateTable>
</scpd>
"#;

const SCPD_CONNECTION_MANAGER: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <actionList>
  <action>
   <name>GetProtocolInfo</name>
   <argumentList>
    <argument><name>Source</name><direction>out</direction><relatedStateVariable>SourceProtocolInfo</relatedStateVariable></argument>
    <argument><name>Sink</name><direction>out</direction><relatedStateVariable>SinkProtocolInfo</relatedStateVariable></argument>
   </argumentList>
  </action>
  <action>
   <name>GetCurrentConnectionIDs</name>
   <argumentList><argument><name>ConnectionIDs</name><direction>out</direction><relatedStateVariable>CurrentConnectionIDs</relatedStateVariable></argument></argumentList>
  </action>
  <action>
   <name>GetCurrentConnectionInfo</name>
   <argumentList>
    <argument><name>ConnectionID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
    <argument><name>RcsID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_RcsID</relatedStateVariable></argument>
    <argument><name>AVTransportID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_AVTransportID</relatedStateVariable></argument>
    <argument><name>ProtocolInfo</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ProtocolInfo</relatedStateVariable></argument>
    <argument><name>PeerConnectionManager</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionManager</relatedStateVariable></argument>
    <argument><name>PeerConnectionID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
    <argument><name>Direction</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Direction</relatedStateVariable></argument>
    <argument><name>Status</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionStatus</relatedStateVariable></argument>
   </argumentList>
  </action>
 </actionList>
 <serviceStateTable>
  <stateVariable sendEvents="yes"><name>SourceProtocolInfo</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="yes"><name>SinkProtocolInfo</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="yes"><name>CurrentConnectionIDs</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionStatus</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionManager</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_Direction</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_ProtocolInfo</name><dataType>string</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionID</name><dataType>i4</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_AVTransportID</name><dataType>i4</dataType></stateVariable>
  <stateVariable sendEvents="no"><name>A_ARG_TYPE_RcsID</name><dataType>i4</dataType></stateVariable>
 </serviceStateTable>
</scpd>
"#;

// ── SOAP ────────────────────────────────────────────────────────────────────

async fn soap_content_directory(
    state: &State,
    soap_action: Option<&str>,
    body: &str,
) -> Response<BoxBody<Bytes, Infallible>> {
    match action_name(soap_action, body).as_str() {
        "Browse" => browse(state, body).await,
        "GetSearchCapabilities" => {
            soap_ok("GetSearchCapabilities", SERVICE_CD, "<SearchCaps></SearchCaps>")
        }
        "GetSortCapabilities" => soap_ok("GetSortCapabilities", SERVICE_CD, "<SortCaps></SortCaps>"),
        "GetSystemUpdateID" => soap_ok("GetSystemUpdateID", SERVICE_CD, "<Id>1</Id>"),
        other => {
            eprintln!("[MediaServer] unsupported ContentDirectory action: {other}");
            soap_fault(401, "Invalid Action")
        }
    }
}

fn soap_connection_manager(
    soap_action: Option<&str>,
    body: &str,
) -> Response<BoxBody<Bytes, Infallible>> {
    match action_name(soap_action, body).as_str() {
        "GetProtocolInfo" => soap_ok(
            "GetProtocolInfo",
            SERVICE_CM,
            "<Source>http-get:*:*:*</Source><Sink></Sink>",
        ),
        "GetCurrentConnectionIDs" => {
            soap_ok("GetCurrentConnectionIDs", SERVICE_CM, "<ConnectionIDs>0</ConnectionIDs>")
        }
        "GetCurrentConnectionInfo" => soap_ok(
            "GetCurrentConnectionInfo",
            SERVICE_CM,
            "<RcsID>-1</RcsID><AVTransportID>-1</AVTransportID>\
             <ProtocolInfo></ProtocolInfo><PeerConnectionManager></PeerConnectionManager>\
             <PeerConnectionID>-1</PeerConnectionID><Direction>Output</Direction>\
             <Status>OK</Status>",
        ),
        other => {
            eprintln!("[MediaServer] unsupported ConnectionManager action: {other}");
            soap_fault(401, "Invalid Action")
        }
    }
}

fn soap_ok(
    action: &str,
    service: &str,
    inner: &str,
) -> Response<BoxBody<Bytes, Infallible>> {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action}Response xmlns:u=\"{service}\">{inner}</u:{action}Response>\
         </s:Body></s:Envelope>"
    );
    xml_response(&xml)
}

fn soap_fault(code: u32, description: &str) -> Response<BoxBody<Bytes, Infallible>> {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><s:Fault><faultcode>s:Client</faultcode>\
         <faultstring>UPnPError</faultstring><detail>\
         <UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\">\
         <errorCode>{code}</errorCode><errorDescription>{description}</errorDescription>\
         </UPnPError></detail></s:Fault></s:Body></s:Envelope>"
    );
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
        .header(CONTENT_LENGTH, xml.len().to_string())
        .body(Full::new(Bytes::copy_from_slice(xml.as_bytes())).map_err(|e| match e {}).boxed())
        .unwrap_or_else(|_| Response::new(empty_body()))
}

/// Action name from the `SOAPACTION` header, falling back to the request body.
fn action_name(header: Option<&str>, body: &str) -> String {
    if let Some(raw) = header {
        let trimmed = raw.trim().trim_matches('"');
        if let Some((_, name)) = trimmed.rsplit_once('#') {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    static ACTION_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)<s:Body[^>]*>\s*<(?:[\w.-]+:)?(\w+)").expect("static regex")
    });
    ACTION_RE
        .captures(body)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

/// Extracts a SOAP argument, tolerating both `<ObjectID>` and `<u:ObjectID>`.
fn soap_arg(body: &str, name: &str) -> Option<String> {
    let pattern = format!(
        r"(?s)<(?:[\w.-]+:)?{name}(?:\s[^>]*)?>(.*?)</(?:[\w.-]+:)?{name}>"
    );
    let re = Regex::new(&pattern).ok()?;
    re.captures(body).map(|c| c[1].trim().to_string())
}

// ── Browse ──────────────────────────────────────────────────────────────────

async fn browse(state: &State, body: &str) -> Response<BoxBody<Bytes, Infallible>> {
    let object_id = soap_arg(body, "ObjectID").unwrap_or_else(|| "0".to_string());
    let flag = soap_arg(body, "BrowseFlag").unwrap_or_else(|| "BrowseDirectChildren".to_string());
    let start: usize = soap_arg(body, "StartingIndex")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let requested: usize = soap_arg(body, "RequestedCount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0); // 0 = "everything left"

    let mut index = load_index(state).await;
    let mut found = index.by_id.get(&object_id).cloned();
    if found.is_none() {
        // The id may predate a rescan (folder renamed or removed).
        state.index.write().await.take();
        index = load_index(state).await;
        found = index.by_id.get(&object_id).cloned();
    }
    let Some(node) = found else {
        return soap_fault(701, "No such object");
    };

    let (entries, total) = if flag == "BrowseMetadata" {
        (vec![Arc::clone(&node)], 1usize)
    } else {
        let total = node.children.len();
        let end = if requested == 0 {
            total
        } else {
            start.saturating_add(requested).min(total)
        };
        let slice = if start < total {
            node.children[start..end].to_vec()
        } else {
            Vec::new()
        };
        (slice, total)
    };

    let base_url = state.base_url.read().await.clone();
    let mut didl = String::with_capacity(entries.len() * 220);
    didl.push_str(DIDL_HEAD);
    for entry in &entries {
        push_didl_entry(&mut didl, entry, &base_url);
    }
    didl.push_str("</DIDL-Lite>");

    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:BrowseResponse xmlns:u=\"{SERVICE_CD}\">\
         <Result>{}</Result><NumberReturned>{}</NumberReturned>\
         <TotalMatches>{}</TotalMatches><UpdateID>1</UpdateID>\
         </u:BrowseResponse></s:Body></s:Envelope>",
        xml_escape(&didl),
        entries.len(),
        total
    );
    xml_response(&xml)
}

const DIDL_HEAD: &str = "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
     xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
     xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
     xmlns:dlna=\"urn:schemas-dlna-org:metadata-1-0/\">";

fn push_didl_entry(out: &mut String, node: &Node, base_url: &str) {
    if node.container {
        out.push_str(&format!(
            "<container id=\"{}\" parentID=\"{}\" restricted=\"1\" childCount=\"{}\">\
             <dc:title>{}</dc:title>\
             <upnp:class>object.container.storageFolder</upnp:class>\
             </container>",
            node.id,
            node.parent,
            node.children.len(),
            xml_escape(&node.title)
        ));
    } else {
        out.push_str(&format!(
            "<item id=\"{}\" parentID=\"{}\" restricted=\"1\">\
             <dc:title>{}</dc:title><upnp:class>{}</upnp:class>\
             <res protocolInfo=\"http-get:*:{}:*\" size=\"{}\">{}/media/{}</res>\
             </item>",
            node.id,
            node.parent,
            xml_escape(&node.title),
            node.class,
            node.mime,
            node.size,
            base_url,
            node.id
        ));
    }
}

// ── Catalogue ───────────────────────────────────────────────────────────────

/// Returns the catalogue, rebuilding it when the folder list changed or the
/// TTL expired (so files added while the app runs show up).
async fn load_index(state: &State) -> Arc<Index> {
    let folders = current_folders(state).await;
    {
        let guard = state.index.read().await;
        if let Some(index) = guard.as_ref() {
            if index.folders == folders && index.built.elapsed() < INDEX_TTL {
                return Arc::clone(index);
            }
        }
    }
    let built = build_index(folders).await;
    *state.index.write().await = Some(Arc::clone(&built));
    built
}

/// Folder list straight from disk: the Media library dialog may have been
/// opened by a second process (`--settings` while the tray instance is
/// running), and that process only writes the file.
async fn current_folders(state: &State) -> Vec<String> {
    if let Some(cfg) = ConfigManager::read_from_disk() {
        return cfg.media_folders;
    }
    state.cfg_mgr.get().await.media_folders
}

async fn build_index(folders: Vec<String>) -> Arc<Index> {
    let built = tokio::task::spawn_blocking(move || {
        let mut by_id: HashMap<String, Arc<Node>> = HashMap::new();
        let mut budget = MAX_ITEMS;
        let mut children = Vec::new();

        for folder in &folders {
            let path = PathBuf::from(folder);
            if !path.is_dir() {
                eprintln!("[MediaServer] skipping missing folder: {folder}");
                continue;
            }
            if let Some(node) = scan_dir(&path, 1, "0", &mut budget, &mut by_id) {
                children.push(node);
            }
        }

        let root = Arc::new(Node {
            id: "0".into(),
            parent: String::new(),
            title: "Stream to Player".into(),
            path: PathBuf::new(),
            container: true,
            children,
            size: 0,
            mime: "",
            class: "object.container",
        });
        by_id.insert("0".into(), Arc::clone(&root));

        Index {
            folders,
            built: Instant::now(),
            by_id,
        }
    })
    .await;

    match built {
        Ok(index) => Arc::new(index),
        Err(e) => {
            eprintln!("[MediaServer] catalogue build failed: {e}");
            Arc::new(Index {
                folders: Vec::new(),
                built: Instant::now(),
                by_id: HashMap::new(),
            })
        }
    }
}

/// Walks one directory, registering every node in `by_id`.
fn scan_dir(
    path: &Path,
    depth: usize,
    parent: &str,
    budget: &mut usize,
    by_id: &mut HashMap<String, Arc<Node>>,
) -> Option<Arc<Node>> {
    if depth > MAX_DEPTH || *budget == 0 {
        return None;
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<(PathBuf, u64)> = Vec::new();

    let entries = std::fs::read_dir(path).ok()?;
    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            // Windows bookkeeping folders are never what a phone wants to see.
            if name.starts_with('.') || name == "system volume information" || name == "$recycle.bin"
            {
                continue;
            }
            dirs.push(entry.path());
        } else if file_type.is_file() && *budget > 0 {
            let path = entry.path();
            if media_type(&path).is_some() {
                *budget -= 1;
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                files.push((path, size));
            }
        }
    }

    let key = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    dirs.sort_by_key(|p| key(p));
    files.sort_by_key(|(p, _)| key(p));

    let id = id_for(path);
    let mut children: Vec<Arc<Node>> = Vec::new();

    for dir in &dirs {
        if *budget == 0 {
            break;
        }
        if let Some(child) = scan_dir(dir, depth + 1, &id, budget, by_id) {
            children.push(child);
        }
    }

    for (file, size) in files {
        let Some((class, mime)) = media_type(&file) else {
            continue;
        };
        let file_id = id_for(&file);
        let node = Arc::new(Node {
            id: file_id.clone(),
            parent: id.clone(),
            title: title_of(&file),
            path: file,
            container: false,
            children: Vec::new(),
            size,
            mime,
            class,
        });
        by_id.insert(file_id, node);
    }

    // Files last, so a folder's children read as "subfolders then media".
    let file_ids: Vec<String> = by_id
        .values()
        .filter(|n| n.parent == id && !n.container)
        .map(|n| n.id.clone())
        .collect();
    for file_id in file_ids {
        if let Some(node) = by_id.get(&file_id) {
            children.push(Arc::clone(node));
        }
    }

    let node = Arc::new(Node {
        id: id.clone(),
        parent: parent.to_string(),
        title: container_title(path),
        path: path.to_path_buf(),
        container: true,
        children,
        size: 0,
        mime: "",
        class: "object.container",
    });
    by_id.insert(id, Arc::clone(&node));
    Some(node)
}

fn title_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

fn container_title(path: &Path) -> String {
    match path.file_name() {
        Some(name) if !name.is_empty() => name.to_string_lossy().to_string(),
        // Drive roots and other path shapes without a final component.
        _ => path.to_string_lossy().to_string(),
    }
}

/// Stable 64-bit FNV-1a of the lower-cased path (Windows paths are
/// case-insensitive, so `C:\Movies` and `c:\movies` must share an id).
fn id_for(path: &Path) -> String {
    let text = path.to_string_lossy().to_lowercase();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// `(upnp class, mime type)` for the media kinds this server shares.
fn media_type(path: &Path) -> Option<(&'static str, &'static str)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();

    if is_video_file(path) {
        let mime = match ext.as_str() {
            "mp4" | "m4v" | "mov" => "video/mp4",
            "mkv" => "video/x-matroska",
            "webm" => "video/webm",
            "avi" => "video/x-msvideo",
            "wmv" => "video/x-ms-wmv",
            "flv" => "video/x-flv",
            "mpg" | "mpeg" | "m2v" | "m1v" => "video/mpeg",
            "ts" | "mts" | "m2ts" => "video/mpeg",
            "3gp" | "3g2" => "video/3gpp",
            "ogv" => "video/ogg",
            _ => "video/mp4",
        };
        return Some(("object.item.videoItem", mime));
    }

    let mime = match ext.as_str() {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "m4a" | "aac" | "alac" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "wma" => "audio/x-ms-wma",
        "aiff" | "aif" => "audio/aiff",
        "ape" => "audio/ape",
        "ac3" => "audio/ac3",
        _ => return None,
    };
    Some(("object.item.audioItem.musicTrack", mime))
}

// ── Media delivery ──────────────────────────────────────────────────────────

async fn serve_media(
    state: &State,
    id: &str,
    range: Option<&str>,
    head: bool,
) -> Response<BoxBody<Bytes, Infallible>> {
    let node = match resolve_node(state, id).await {
        Some(node) if !node.container => node,
        _ => return text_response(StatusCode::NOT_FOUND, "No such object"),
    };

    let metadata = match tokio::fs::metadata(&node.path).await {
        Ok(m) if m.is_file() => m,
        _ => return text_response(StatusCode::NOT_FOUND, "File not found"),
    };
    let size = metadata.len();
    let mime = if node.mime.is_empty() {
        "application/octet-stream"
    } else {
        node.mime
    };

    let (start, end, partial, unsatisfiable) = parse_range(range, size);
    if unsatisfiable {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header("CONTENT-RANGE", format!("bytes */{size}"))
            .body(empty_body())
            .unwrap_or_else(|_| Response::new(empty_body()));
    }

    let content_length = if size == 0 { 0 } else { end - start + 1 };
    let mut builder = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(CONTENT_TYPE, mime)
        .header(CONTENT_LENGTH, content_length.to_string())
        .header("ACCEPT-RANGES", "bytes");
    if partial {
        builder = builder.header("CONTENT-RANGE", format!("bytes {start}-{end}/{size}"));
    }

    if head || size == 0 {
        return builder
            .body(empty_body())
            .unwrap_or_else(|_| Response::new(empty_body()));
    }

    let mut file = match tokio::fs::File::open(&node.path).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[MediaServer] open failed for {}: {e}", node.path.display());
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Read error");
        }
    };
    if let Err(e) = seek_to(&mut file, start).await {
        eprintln!("[MediaServer] seek failed for {}: {e}", node.path.display());
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Read error");
    }

    // Read the file in 64 KB chunks so a multi-gigabyte movie never lands in
    // memory; the phone can seek by issuing another Range request.
    let stream = async_stream::stream! {
        let mut file = file;
        let mut remaining = content_length;
        let mut buffer = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let want = (buffer.len() as u64).min(remaining) as usize;
            match file.read(&mut buffer[..want]).await {
                Ok(0) => break,
                Ok(n) => {
                    remaining -= n as u64;
                    yield Ok(Frame::data(Bytes::copy_from_slice(&buffer[..n])));
                }
                Err(e) => {
                    eprintln!("[MediaServer] read failed: {e}");
                    break;
                }
            }
        }
    };

    match builder.body(BodyExt::boxed(StreamBody::new(stream))) {
        Ok(resp) => resp,
        Err(e) => {
            eprintln!("[MediaServer] response build failed: {e}");
            text_response(StatusCode::INTERNAL_SERVER_ERROR, "Response error")
        }
    }
}

async fn seek_to(file: &mut tokio::fs::File, start: u64) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(start)).await?;
    Ok(())
}

/// Resolves an object id, rebuilding the catalogue once if it is unknown.
async fn resolve_node(state: &State, id: &str) -> Option<Arc<Node>> {
    let index = load_index(state).await;
    if let Some(node) = index.by_id.get(id) {
        return Some(Arc::clone(node));
    }
    state.index.write().await.take();
    let index = load_index(state).await;
    index.by_id.get(id).cloned()
}

/// Parses a single-range `Range` header.
///
/// Returns `(start, end_inclusive, partial, unsatisfiable)`. Multi-range
/// requests fall back to the whole file: players cope with `200`, and writing
/// a multipart body for them buys nothing.
fn parse_range(header: Option<&str>, size: u64) -> (u64, u64, bool, bool) {
    let last = size.saturating_sub(1);
    let Some(raw) = header else {
        return (0, last, false, false);
    };
    let Some(spec) = raw.trim().strip_prefix("bytes=") else {
        return (0, last, false, false);
    };
    if spec.contains(',') {
        return (0, last, false, false);
    }
    let Some((first, second)) = spec.split_once('-') else {
        return (0, last, false, false);
    };
    let first = first.trim();
    let second = second.trim();

    if first.is_empty() {
        // Suffix form: the last N bytes.
        let want: u64 = second.parse().unwrap_or(0);
        if size == 0 || want == 0 {
            return (0, 0, true, true);
        }
        return (size.saturating_sub(want), last, true, false);
    }

    let Ok(start) = first.parse::<u64>() else {
        return (0, last, false, false);
    };
    if size == 0 || start >= size {
        return (start, 0, true, true);
    }
    let end = if second.is_empty() {
        last
    } else {
        second.parse::<u64>().unwrap_or(last).min(last)
    };
    if end < start {
        return (start, 0, true, true);
    }
    (start, end, true, false)
}

// ── SSDP ────────────────────────────────────────────────────────────────────

fn ssdp_main(
    uuid: String,
    location: Arc<std::sync::RwLock<String>>,
    initial_lan: Option<Ipv4Addr>,
) {
    // Announcer: its own socket, only ever sending. Both the interface and the
    // advertised URL are re-read every cycle: the VPN may connect after we
    // start, and the DHCP lease or Wi-Fi link can change while we run.
    {
        let uuid = uuid.clone();
        let location = location.clone();
        std::thread::spawn(move || {
            let mut socket: Option<UdpSocket> = None;
            let mut bound = Ipv4Addr::UNSPECIFIED;
            loop {
                match effective_lan(initial_lan) {
                    Some(lan) => {
                        if socket.is_none() || lan != bound {
                            match multicast_sender(Some(lan)) {
                                Some(s) => {
                                    socket = Some(s);
                                    bound = lan;
                                }
                                None => {
                                    eprintln!("[MediaServer] notifier socket failed");
                                    socket = None;
                                }
                            }
                        }
                    }
                    // No physical interface: stay silent rather than let the
                    // default route (a VPN tunnel) carry our announcements.
                    None => {
                        socket = None;
                        bound = Ipv4Addr::UNSPECIFIED;
                    }
                }
                if let Some(sock) = socket.as_ref() {
                    let loc = current_location(&location);
                    for (nt, usn) in notify_targets(&uuid) {
                        let msg = notify_alive(&nt, &usn, &loc);
                        if let Err(e) = sock.send_to(msg.as_bytes(), SSDP_MULTICAST) {
                            eprintln!("[MediaServer] SSDP notify failed: {e}");
                        }
                    }
                }
                std::thread::sleep(NOTIFY_INTERVAL);
            }
        });
    }

    let mut bound_lan = effective_lan(initial_lan);
    let mut socket = bind_ssdp_listener(bound_lan);
    if socket.is_none() {
        eprintln!(
            "[MediaServer] UDP 1900 unavailable — control points will not discover this \
             server automatically (the saved TV still works)"
        );
    }

    let mut buffer = [0u8; 4096];
    let mut last_check = Instant::now();
    loop {
        if socket.is_none() {
            std::thread::sleep(Duration::from_secs(5));
            bound_lan = effective_lan(initial_lan);
            socket = bind_ssdp_listener(bound_lan);
            last_check = Instant::now();
            continue;
        }

        let received = match socket.as_ref() {
            Some(sock) => sock.recv_from(&mut buffer),
            None => continue,
        };
        match received {
            Ok((len, from)) => {
                let text = String::from_utf8_lossy(&buffer[..len]);
                let Some(st) = msearch_st(&text) else {
                    continue;
                };
                let loc = current_location(&location);
                for (reply_st, usn) in reply_targets(&st, &uuid) {
                    let msg = ssdp_response(&reply_st, &usn, &loc);
                    if let Err(e) = socket.as_ref().unwrap().send_to(msg.as_bytes(), from) {
                        eprintln!("[MediaServer] SSDP reply failed: {e}");
                    }
                }
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                    // Re-join the group when the physical LAN moves (Wi-Fi
                    // reconnect, new DHCP lease) so we stay visible on it.
                    if last_check.elapsed() >= Duration::from_secs(10) {
                        last_check = Instant::now();
                        let lan = effective_lan(initial_lan);
                        if lan != bound_lan {
                            bound_lan = lan;
                            socket = bind_ssdp_listener(lan);
                            if socket.is_none() {
                                eprintln!("[MediaServer] SSDP listener rebind failed; retrying");
                            }
                        }
                    }
                }
                _ => {
                    eprintln!("[MediaServer] SSDP receive failed: {e}");
                    std::thread::sleep(Duration::from_secs(1));
                }
            },
        }
    }
}

/// The interface SSDP should use right now: the physical LAN, or the address
/// we started with when no adapter can be scored (never a known VPN).
fn effective_lan(initial: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
    if let Some(ip) = crate::config::preferred_lan_ipv4() {
        return Some(ip);
    }
    initial.filter(|ip| {
        !ip.is_loopback() && !ip.is_unspecified() && !crate::config::is_virtual_ip(&ip.to_string())
    })
}

/// Reads the advertised description URL, tolerating a poisoned lock.
fn current_location(location: &std::sync::RwLock<String>) -> String {
    match location.read() {
        Ok(value) => value.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Binds `0.0.0.0:1900` with `SO_REUSEADDR` so coexisting UPnP stacks (and
/// our own test harness) can share the SSDP port, then joins the group on the
/// physical LAN interface. Joining on the VPN interface would make the server
/// invisible to TVs on the local network.
fn bind_ssdp_listener(lan: Option<Ipv4Addr>) -> Option<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    // Joining on INADDR_ANY would subscribe through whatever interface the
    // routing table prefers — that is the VPN once it is connected. Refuse to
    // start instead, and retry when a physical LAN appears.
    let interface = lan?;

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    socket.set_reuse_address(true).ok()?;
    let addr: SocketAddr = "0.0.0.0:1900".parse().ok()?;
    socket.bind(&addr.into()).ok()?;
    let group = Ipv4Addr::new(239, 255, 255, 250);
    socket.join_multicast_v4(&group, &interface).ok()?;
    socket.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    Some(socket.into())
}

/// Sending socket for SSDP NOTIFY datagrams, pinned to the LAN interface.
fn multicast_sender(lan: Option<Ipv4Addr>) -> Option<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    socket.set_reuse_address(true).ok()?;
    socket
        .bind(&"0.0.0.0:0".parse::<SocketAddr>().ok()?.into())
        .ok()?;
    if let Some(ip) = lan {
        socket.set_multicast_if_v4(&ip).ok()?;
    }
    let _ = socket.set_multicast_ttl_v4(4);
    let _ = socket.set_multicast_loop_v4(false);
    Some(socket.into())
}

fn msearch_st(text: &str) -> Option<String> {
    if !text.starts_with("M-SEARCH") {
        return None;
    }
    static ST_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?im)^ST:\s*(\S+)").expect("static regex"));
    ST_RE.captures(text).map(|c| c[1].to_string())
}

/// The targets we answer for a given search target.
fn reply_targets(search_target: &str, uuid: &str) -> Vec<(String, String)> {
    let all = all_targets(uuid);
    if search_target.eq_ignore_ascii_case("ssdp:all") {
        return all;
    }
    all.into_iter()
        .filter(|(target, _)| target.eq_ignore_ascii_case(search_target))
        .collect()
}

fn all_targets(uuid: &str) -> Vec<(String, String)> {
    let udn = format!("uuid:{uuid}");
    vec![
        ("upnp:rootdevice".to_string(), format!("{udn}::upnp:rootdevice")),
        (udn.clone(), udn.clone()),
        (
            DEVICE_TYPE.to_string(),
            format!("{udn}::{DEVICE_TYPE}"),
        ),
        (
            SERVICE_CD.to_string(),
            format!("{udn}::{SERVICE_CD}"),
        ),
        (
            SERVICE_CM.to_string(),
            format!("{udn}::{SERVICE_CM}"),
        ),
    ]
}

fn notify_targets(uuid: &str) -> Vec<(String, String)> {
    all_targets(uuid)
        .into_iter()
        .filter(|(target, _)| target != &format!("uuid:{uuid}"))
        .collect()
}

fn server_header() -> String {
    format!(
        "Windows/10.0 UPnP/1.0 StreamToPlayer/{}",
        env!("CARGO_PKG_VERSION")
    )
}

fn ssdp_response(search_target: &str, usn: &str, location: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\n\
         CACHE-CONTROL: max-age={SSDP_MAX_AGE}\r\n\
         DATE: {}\r\n\
         EXT:\r\n\
         LOCATION: {location}\r\n\
         SERVER: {}\r\n\
         ST: {search_target}\r\n\
         USN: {usn}\r\n\r\n",
        http_date(SystemTime::now()),
        server_header()
    )
}

fn notify_alive(target: &str, usn: &str, location: &str) -> String {
    format!(
        "NOTIFY * HTTP/1.1\r\n\
         HOST: {SSDP_MULTICAST}\r\n\
         NT: {target}\r\n\
         NTS: ssdp:alive\r\n\
         LOCATION: {location}\r\n\
         SERVER: {}\r\n\
         CACHE-CONTROL: max-age={SSDP_MAX_AGE}\r\n\
         USN: {usn}\r\n\r\n",
        server_header()
    )
}

/// RFC 1123 date, computed without a date crate.
fn http_date(when: SystemTime) -> String {
    let secs = when
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe as i64 + era * 400 + i64::from(month <= 2);

    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let weekday = DAYS[((days + 4) % 7) as usize];
    let month_name = MONTHS[(month - 1) as usize];
    format!(
        "{weekday}, {day:02} {month_name} {year:04} {hour:02}:{minute:02}:{second:02} GMT"
    )
}

// ── Small helpers ───────────────────────────────────────────────────────────

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Control characters are illegal in XML 1.0 and would make the
            // whole DIDL document unparseable.
            c if (c as u32) < 0x20 && c != '\t' && c != '\n' && c != '\r' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &input[i + 1..i + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
