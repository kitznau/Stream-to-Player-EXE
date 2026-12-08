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
mod dlna;
mod firefox;
mod hls_proxy;
mod logging;
mod mediaserver;
mod mkv_remux;
mod native_host;
mod media_library;
mod status;
mod subtitles;
mod tray;

use config::{is_video_file, ConfigManager};
use dlna::{auto_discover_dlna, start_device_cache_refresh, start_dlna_poller};
use firefox::register_native_host;
use hls_proxy::HlsProxy;
use mkv_remux::MkvJobManager;
use native_host::run_native_host_loop;
use std::path::Path;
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
async fn start_background_http(_cfg: &config::AppConfig, proxy: &HlsProxy) {
    // Always start the proxy - it handles /echo, /proxy, /start_session, /stop_session
    // The proxy binds to 0.0.0.0:port and serves all endpoints
    let _ = proxy.start().await;
}

/// Handles auto-casting a local video file to the TV.
///
/// The proxy is supplied by the caller: the primary instance passes its own
/// always-on listener, while a helper (Explorer context menu) passes a handle
/// connected to that primary. A helper must never bind the port itself,
/// because it exits as soon as the cast has been announced.
async fn auto_cast_local_file(
    cfg_mgr: &ConfigManager,
    proxy: &HlsProxy,
    file_path: &Path,
    device_override: Option<&str>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let cfg = cfg_mgr.get().await;
    let target = device_override
        .map(str::to_string)
        .unwrap_or_else(|| cfg.dlna_control_url.clone());

    // Check if DLNA is configured
    if target.is_empty() {
        logging::log_line("cast: no TV configured");
        eprintln!("[{}] No TV configured. Pick a TV from the tray menu.", APP_NAME);
        return Ok(());
    }

    // Get the LAN IP for the proxy URL
    let lan_ip = &cfg.computer_ip;
    if lan_ip.is_empty() || lan_ip == "127.0.0.1" || lan_ip.eq_ignore_ascii_case("localhost") {
        logging::log_line("cast: no valid LAN IP configured");
        eprintln!("[{}] No valid LAN IP configured in config.json.", APP_NAME);
        return Ok(());
    }

    logging::log_line(&format!(
        "cast: file={:?} target={} lan={}",
        file_path, target, lan_ip
    ));

    // Always tear down the previous stream first. Some renderers ignore a new
    // SetAVTransportURI while the old one is still playing, so the TV must see
    // an explicit Stop before the new media is announced.
    let _ = dlna::dlna_stop_target(&target).await;
    dlna::stop_keepalive_for_target(&target).await;

    // Create a file:// URL for the local file
    let file_url = format!("file://{}", file_path.to_string_lossy().replace('\\', "/"));

    // Start a new proxy session for this file
    proxy.new_session(&file_url, None).await;
    hls_proxy::set_proxy_session(true);

    // Get the proxy URL for the file
    let proxy_url = proxy.url_for(&file_url).await;
    logging::log_line(&format!("cast: proxy_url={}", proxy_url));

    // Cast to TV
    let title = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Video");

    // Publish the name immediately so the tray shows it while the TV buffers.
    proxy.set_title(Some(title)).await;

    let result = dlna::dlna_cast(cfg_mgr, proxy_url, title, Some(&target)).await;

    if result.get("success").and_then(|v| v.as_bool()).unwrap_or(false) {
        logging::log_line(&format!("cast: started '{}'", title));
        println!("[{}] Started casting '{}' to TV", APP_NAME, title);
    } else {
        let error = result
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown error");
        logging::log_line(&format!("cast: failed '{}': {}", title, error));
        proxy.set_title(None).await;
        eprintln!("[{}] Failed to cast: {}", APP_NAME, error);
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Capture panics/native faults before any window or runtime thread exists.
    logging::install_crash_handlers();

    // Must run before the tray window exists so the process is DPI-aware.
    media_library::init_dpi_awareness();

    let cfg_mgr = ConfigManager::load();
    let is_native_pipe = is_stdin_pipe();

    // Collect command-line arguments (skip the program name)
    let args: Vec<String> = std::env::args().skip(1).collect();

    // `--device "<control URL>"` is emitted by the Explorer "Cast Video" submenu
    // so a specific TV can be used without changing the saved configuration.
    let mut device_override: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--device" && index + 1 < args.len() {
            device_override = Some(args[index + 1].clone());
            index += 2;
        } else {
            index += 1;
        }
    }
    let device_override = device_override.as_deref();
    
    // Check for video file arguments (not starting with --)
    let video_files: Vec<&str> = args.iter()
        .filter(|a| !a.starts_with("--"))
        .filter(|a| is_video_file(Path::new(a)))
        .map(|s| s.as_str())
        .collect();
    
    // If video files provided, auto-cast them to TV
    if !video_files.is_empty() {
        // Start background services if needed
        let mutex_name = format!("Global\\{}", APP_NAME);
        let mutex_handle = acquire_single_instance_mutex(&mutex_name);
        let is_primary_instance = mutex_handle.is_some();

        logging::log_line(&format!(
            "startup(video): primary={} device={:?} files={:?}",
            is_primary_instance, device_override, video_files
        ));

        let proxy = HlsProxy::new(cfg_mgr.get().await.computer_ip.clone(), 8085);

        if is_primary_instance {
            let _ = register_native_host();
            set_sleep_block(true);

            let cfg = cfg_mgr.get().await;
            start_background_http(&cfg, &proxy).await;
            start_dlna_poller(cfg_mgr.clone());
            auto_discover_dlna(cfg_mgr.clone()).await;
            // Keep the context-menu device list fresh without user action.
            start_device_cache_refresh(cfg_mgr.clone());
            // Share the configured video folders with the LAN.
            mediaserver::start(cfg_mgr.clone());
            // The tray reads the cross-process beacon. A context-menu helper
            // can become the primary, so it must publish its state too.
            status::start_heartbeat();
        } else if let Err(e) = proxy.connect_primary().await {
            logging::log_line(&format!(
                "startup(video): cannot reach the primary proxy: {e}"
            ));
            eprintln!("[{}] {}", APP_NAME, e);
        }

        // Cast each video file. Only do so when there is a live listener to
        // serve it: either our own (primary) or the primary we just connected to.
        if proxy.is_running().await {
            for file_path in video_files {
                let path = Path::new(file_path);
                if path.exists() {
                    if let Err(e) =
                        auto_cast_local_file(&cfg_mgr, &proxy, path, device_override).await
                    {
                        logging::log_line(&format!(
                            "cast: error for '{}': {e}",
                            file_path
                        ));
                        eprintln!("[{}] Error casting '{}': {}", APP_NAME, file_path, e);
                    }
                } else {
                    logging::log_line(&format!("cast: file not found: {}", file_path));
                    eprintln!("[{}] File not found: {}", APP_NAME, file_path);
                }
            }
        }

        if !is_primary_instance {
            // A running instance owns the proxy and keeps the cast alive, so this
            // helper process (for example the one started by the Explorer context
            // menu command) can exit immediately.
            return Ok(());
        }

        // This process serves the cast, so keep it alive and expose the tray
        // icon that lets the user stop it.
        tray::run_tray_thread(
            APP_NAME.to_string(),
            APP_VERSION.to_string(),
            cfg_mgr.clone(),
        );
        println!("[{}] Casting — use the tray icon to stop.", APP_NAME);
        std::future::pending::<()>().await;
    }

    // `stream-to-player.exe --settings` opens the Media library dialog directly
    // (handy from a shortcut, and it does not start the background services).
    if std::env::args().any(|a| a.eq_ignore_ascii_case("--settings")) {
        // Run on a plain thread: the dialog code drives its own small runtime,
        // which is not allowed inside the async main runtime.
        let handle = std::thread::spawn(move || media_library::run_media_library_window(cfg_mgr));
        let _ = handle.join();
        return Ok(());
    }

    let mutex_name = format!("Global\\{}", APP_NAME);
    let mutex_handle = acquire_single_instance_mutex(&mutex_name);
    let is_primary_instance = mutex_handle.is_some();

    if is_native_pipe {
        // Launched by browser as Native Messaging Host
        let cfg = cfg_mgr.get().await;
        let proxy = HlsProxy::new(cfg.computer_ip.clone(), 8085);
        let mkv_mgr = Arc::new(MkvJobManager::new());

        logging::log_line(&format!(
            "startup(native-host): primary={is_primary_instance} lan={}",
            cfg.computer_ip
        ));

        if is_primary_instance {
            // First instance: start background services and register
            let _ = register_native_host();
            set_sleep_block(true);

            // Start the loopback echo endpoint (proxy binds on first cast)
            start_background_http(&cfg, &proxy).await;

            // Trigger DLNA background poller and throttled startup discovery
            start_dlna_poller(cfg_mgr.clone());
            auto_discover_dlna(cfg_mgr.clone()).await;
            start_device_cache_refresh(cfg_mgr.clone());
            mediaserver::start(cfg_mgr.clone());

            // Only the primary owns the services and the proxy, so only it may
            // publish the cross-process beacon.
            status::start_heartbeat();

            // Tray icon lives next to the native messaging loop, exactly like
            // the Python build (native loop thread + tray on the main thread).
            tray::run_tray_thread(
                APP_NAME.to_string(),
                APP_VERSION.to_string(),
                cfg_mgr.clone(),
            );
        } else {
            // A tray instance already owns the services and the proxy (port
            // 8085). Forward this host's session requests to it; without this
            // the proxy stays in local mode and the browser's casts never reach
            // the live listener.
            if let Err(e) = proxy.connect_primary().await {
                logging::log_line(&format!(
                    "startup(native-host): cannot reach the primary proxy: {e}"
                ));
                eprintln!("[{}] {}", APP_NAME, e);
            }
        }

        // Run stdin/stdout native messaging event loop
        run_native_host_loop(cfg_mgr, proxy, mkv_mgr).await?;
    } else {
        // Launched directly by user in desktop environment
        if !is_primary_instance {
            logging::log_line("startup(desktop): another instance is already running");
            eprintln!("[{}] An instance is already running.", APP_NAME);
            return Ok(());
        }

        logging::log_line(&format!(
            "startup(desktop): primary=true version={APP_VERSION}"
        ));
        println!("[{}] Starting background service v{}...", APP_NAME, APP_VERSION);
        let _ = register_native_host();
        set_sleep_block(true);

        let cfg = cfg_mgr.get().await;
        let proxy = HlsProxy::new(cfg.computer_ip.clone(), 8085);
        start_background_http(&cfg, &proxy).await;

        start_dlna_poller(cfg_mgr.clone());
        auto_discover_dlna(cfg_mgr.clone()).await;
        start_device_cache_refresh(cfg_mgr.clone());
        mediaserver::start(cfg_mgr.clone());
        status::start_heartbeat();

        tray::run_tray_thread(
            APP_NAME.to_string(),
            APP_VERSION.to_string(),
            cfg_mgr.clone(),
        );

        println!("[{}] Ready — use the tray icon for the media library or Quit.", APP_NAME);
        std::future::pending::<()>().await;
    }

    Ok(())
}
