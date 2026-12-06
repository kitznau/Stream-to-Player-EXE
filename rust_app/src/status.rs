//! Cross-process status beacon for the tray menu.
//!
//! Firefox launches the native messaging host as its own process. When the
//! user also starts the desktop EXE (autostart / Start menu), the tray icon
//! lives in a *different* process from the one that spawns the player and owns
//! the HLS proxy session. A process-local registry therefore cannot answer
//! "is the player running?" for the tray.
//!
//! A tiny JSON heartbeat in the per-user temp directory bridges the two
//! processes. The native host refreshes it every two seconds; the tray treats
//! an entry older than six seconds as stale, so a crashed host falls back to
//! "idle" instead of a stuck "playing" label.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static STARTED: AtomicBool = AtomicBool::new(false);

/// Title of the media currently open in an external player (same process).
static PLAYBACK_TITLE: Mutex<Option<String>> = Mutex::new(None);
/// Title of the media currently cast to the TV (same process).
static STREAM_TITLE: Mutex<Option<String>> = Mutex::new(None);

#[derive(Debug, Clone, Default)]
pub struct StatusSnapshot {
    pub players: bool,
    pub proxy_session: bool,
    pub proxy_server: bool,
    pub dlna: bool,
    pub remux: bool,
    pub tv_link: bool,
    pub playback_title: String,
    pub stream_title: String,
}

fn status_path() -> PathBuf {
    std::env::temp_dir().join("stream_to_player_status.json")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Remembers (or clears) the title of the locally playing file.
pub fn set_playback_title(title: Option<String>) {
    *PLAYBACK_TITLE.lock().unwrap_or_else(|e| e.into_inner()) = title.filter(|t| !t.trim().is_empty());
}

/// Remembers (or clears) the title of the file cast to the TV.
pub fn set_stream_title(title: Option<String>) {
    *STREAM_TITLE.lock().unwrap_or_else(|e| e.into_inner()) = title.filter(|t| !t.trim().is_empty());
}

/// Local copy of the playback title (the beacon may lag by up to two seconds).
pub fn playback_title() -> String {
    PLAYBACK_TITLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// Local copy of the cast title.
pub fn stream_title() -> String {
    STREAM_TITLE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// Starts the heartbeat thread (idempotent).
pub fn start_heartbeat() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || loop {
        let json = serde_json::json!({
            "players": crate::native_host::any_player_running() as u8,
            "proxy": crate::hls_proxy::proxy_session_active() as u8,
            "server": crate::hls_proxy::proxy_active() as u8,
            "dlna": crate::mediaserver::is_running() as u8,
            "remux": crate::mkv_remux::remux_active() as u8,
            "tv": crate::dlna::is_dlna_available() as u8,
            "playback_title": playback_title(),
            "stream_title": stream_title(),
            "updated": now_ms(),
        });
        let _ = std::fs::write(status_path(), json.to_string());
        std::thread::sleep(Duration::from_secs(2));
    });
}

/// Reads the beacon written by the native-host process, ignoring stale entries.
pub fn snapshot() -> StatusSnapshot {
    let Ok(text) = std::fs::read_to_string(status_path()) else {
        return StatusSnapshot::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return StatusSnapshot::default();
    };
    let updated = value.get("updated").and_then(|v| v.as_u64()).unwrap_or(0);
    if now_ms().saturating_sub(updated) > 6_000 {
        return StatusSnapshot::default();
    }
    StatusSnapshot {
        players: value.get("players").and_then(|v| v.as_u64()).unwrap_or(0) > 0,
        proxy_session: value.get("proxy").and_then(|v| v.as_u64()).unwrap_or(0) > 0,
        proxy_server: value.get("server").and_then(|v| v.as_u64()).unwrap_or(0) > 0,
        dlna: value.get("dlna").and_then(|v| v.as_u64()).unwrap_or(0) > 0,
        remux: value.get("remux").and_then(|v| v.as_u64()).unwrap_or(0) > 0,
        tv_link: value.get("tv").and_then(|v| v.as_u64()).unwrap_or(0) > 0,
        playback_title: value
            .get("playback_title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        stream_title: value
            .get("stream_title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}
