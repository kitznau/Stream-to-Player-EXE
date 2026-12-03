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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, Default)]
pub struct StatusSnapshot {
    pub players: bool,
    pub proxy_session: bool,
    pub proxy_server: bool,
    pub dlna: bool,
    pub remux: bool,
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

/// Starts the heartbeat thread (idempotent).
pub fn start_heartbeat() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || loop {
        let snapshot = StatusSnapshot {
            players: crate::native_host::any_player_running(),
            proxy_session: crate::hls_proxy::proxy_session_active(),
            proxy_server: crate::hls_proxy::proxy_active(),
            dlna: crate::mediaserver::is_running(),
            remux: crate::mkv_remux::remux_active(),
        };
        let json = format!(
            "{{\"players\":{},\"proxy\":{},\"server\":{},\"dlna\":{},\"remux\":{},\"updated\":{}}}",
            snapshot.players as u8,
            snapshot.proxy_session as u8,
            snapshot.proxy_server as u8,
            snapshot.dlna as u8,
            snapshot.remux as u8,
            now_ms()
        );
        let _ = std::fs::write(status_path(), json);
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
    }
}
