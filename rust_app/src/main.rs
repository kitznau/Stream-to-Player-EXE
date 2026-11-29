//! Stream-to-Player — Native Host, DLNA Caster & HLS Proxy
//!
//! Educational notes:
//! - Implements Windows Single Instance Mutex (`Global\Stream to Player`) to ensure
//!   only one background server/tray instance coordinates port bindings.
//! - Inspects standard input via Win32 `GetFileType` to determine if launched by Firefox
//!   as a Native Messaging Host pipe or launched directly by the user as a desktop background service.
//! - Uses Win32 `SetThreadExecutionState` to prevent PC sleep during active media casting.
//! - Asynchronous multi-threaded runtime powered by Tokio.

#![windows_subsystem = "windows"]

mod config;
mod chooser;
mod dlna;
mod firefox;
mod hls_proxy;
mod mkv_remux;
mod native_host;
mod settings;
mod status;
mod subtitles;
mod tray;

use config::ConfigManager;
use dlna::{auto_discover_dlna, start_dlna_poller};
use firefox::register_native_host;
use hls_proxy::HlsProxy;
use mkv_remux::MkvJobManager;
use native_host::run_native_host_loop;
use std::sync::Arc;

pub const APP_NAME: &str = "Stream to Player";
pub const APP_VERSION: &str = "2.1.9";

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(
        lp_mutex_attributes: *const std::ffi::c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> isize;
    fn GetLastError() -> u32;
}

/// Acquires a named Windows Mutex to enforce single-instance semantics.
fn acquire_single_instance_mutex(name: &str) -> Option<usize> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        let wide: Vec<u16> = OsStr::new(name).encode_wide().chain(Some(0)).collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 1, wide.as_ptr()) };
        if handle == 0 {
            return None;
        }

        // ERROR_ALREADY_EXISTS = 183
        if unsafe { GetLastError() } == 183 {
            return None;
        }

        return Some(handle as usize);
    }

    #[cfg(not(windows))]
    Some(1)
}

/// Prevents the Windows operating system from entering idle sleep during casting.
pub(crate) fn set_sleep_block(enable: bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Power::{
            SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
        };
        let flags = if enable {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        unsafe {
            SetThreadExecutionState(flags);
        }
    }
}

/// Detects whether the standard input handle is connected to an IPC pipe (browser native messaging).
fn is_stdin_pipe() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::FILE_TYPE_PIPE;

        const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
        let handle = unsafe { windows_sys::Win32::System::Console::GetStdHandle(STD_INPUT_HANDLE) };
        if handle == 0 || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        let file_type = unsafe { windows_sys::Win32::Storage::FileSystem::GetFileType(handle) };
        file_type == FILE_TYPE_PIPE
    }

    #[cfg(not(windows))]
    false
}

/// Starts the always-on HTTP surface.
///
/// `/echo` is loopback-only (like Python's separate echo server), so the proxy
/// can later bind `computer_ip:8085` even while the tray instance is running.
/// On a host without a LAN address one listener serves both endpoints.
async fn start_background_http(cfg: &config::AppConfig, proxy: &HlsProxy) {
    if hls_proxy::is_loopback_ip(&cfg.computer_ip) {
        let _ = proxy.start().await;
    } else {
        let _ = hls_proxy::start_echo_server().await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Must run before the tray window exists so the process is DPI-aware.
    settings::init_dpi_awareness();

    let cfg_mgr = ConfigManager::load();
    let is_native_pipe = is_stdin_pipe();

    // `stream-to-player.exe --settings` opens the configuration window directly
    // (handy from a shortcut, and it does not start the background services).
    if std::env::args().any(|a| a.eq_ignore_ascii_case("--settings")) {
        // Run on a plain thread: the settings code drives its own small runtime,
        // which is not allowed inside the async main runtime.
        let handle = std::thread::spawn(move || settings::run_settings_window(cfg_mgr));
        let _ = handle.join();
        return Ok(());
    }

    let mutex_name = format!("Global\\{}", APP_NAME);
    let mutex_handle = acquire_single_instance_mutex(&mutex_name);
    let is_primary_instance = mutex_handle.is_some();

    if is_native_pipe {
        // Launched by browser as Native Messaging Host
        let cfg = cfg_mgr.get().await;
        let proxy = HlsProxy::new(cfg.computer_ip.clone(), 8085, cfg.hls_buffer_secs);
        let mkv_mgr = Arc::new(MkvJobManager::new());

        if is_primary_instance {
            // First instance: start background services and register
            let _ = register_native_host();
            set_sleep_block(true);

            // Start the loopback echo endpoint (proxy binds on first cast)
            start_background_http(&cfg, &proxy).await;

            // Trigger DLNA background poller and throttled startup discovery
            start_dlna_poller(cfg_mgr.clone());
            auto_discover_dlna(cfg_mgr.clone()).await;

            // Tray icon lives next to the native messaging loop, exactly like
            // the Python build (native loop thread + tray on the main thread).
            tray::run_tray_thread(
                APP_NAME.to_string(),
                APP_VERSION.to_string(),
                cfg_mgr.clone(),
            );
        } else {
            // A tray instance already owns the services; still answer /echo
            // when that address is free (Python attempts it in every process).
            let _ = hls_proxy::start_echo_server().await;
        }

        // Run stdin/stdout native messaging event loop
        run_native_host_loop(cfg_mgr, proxy, mkv_mgr).await?;
    } else {
        // Launched directly by user in desktop environment
        if !is_primary_instance {
            eprintln!("[{}] An instance is already running.", APP_NAME);
            return Ok(());
        }

        println!("[{}] Starting background service v{}...", APP_NAME, APP_VERSION);
        let _ = register_native_host();
        set_sleep_block(true);

        let cfg = cfg_mgr.get().await;
        let proxy = HlsProxy::new(cfg.computer_ip.clone(), 8085, cfg.hls_buffer_secs);
        start_background_http(&cfg, &proxy).await;
        start_dlna_poller(cfg_mgr.clone());
        auto_discover_dlna(cfg_mgr.clone()).await;

        tray::run_tray_thread(
            APP_NAME.to_string(),
            APP_VERSION.to_string(),
            cfg_mgr.clone(),
        );

        println!("[{}] Ready — use the tray icon to open Settings or Quit.", APP_NAME);
        std::future::pending::<()>().await;
    }

    Ok(())
}
