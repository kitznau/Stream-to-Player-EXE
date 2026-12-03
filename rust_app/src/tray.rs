//! Native Windows System Tray (Notification Area) Implementation
//!
//! Educational notes:
//! - Implements a native Win32 system tray icon using `Shell_NotifyIconW` from `shell32.dll`.
//! - Creates a message-only hidden window (`HWND_MESSAGE`) that intercepts mouse interaction
//!   events dispatched by the Windows shell tray area.
//! - On right-click (`WM_RBUTTONUP`), tracks a dynamic Win32 popup context menu (`TrackPopupMenu`)
//!   supporting options: Version info, "Register in Firefox", and "Quit".
//! - Uses direct Windows FFI bindings to avoid crate version conflicts and ensure minimal binary footprint.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::process::Command;
use std::sync::OnceLock;

pub const WM_TRAY_ICON: u32 = 0x8000 + 1; // WM_APP + 1
pub const ID_TRAY_APP_TITLE: usize = 1001;
pub const ID_TRAY_REGISTER: usize = 1002;
pub const ID_TRAY_QUIT: usize = 1003;
pub const ID_TRAY_SETTINGS: usize = 1004;
pub const ID_TRAY_PLAYER: usize = 1005;
pub const ID_TRAY_PROXY: usize = 1006;
pub const ID_TRAY_AUTOSTART: usize = 1007;
pub const ID_TRAY_DLNA: usize = 1009;
pub const ID_TRAY_REMUX: usize = 1010;
pub const ID_TRAY_TV: usize = 1011;

const MF_CHECKED: u32 = 0x00000008;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const MB_YESNO: u32 = 0x00000004;
const MB_ICONQUESTION: u32 = 0x00000020;
const IDYES: i32 = 6;

static APP_TITLE: OnceLock<String> = OnceLock::new();

#[repr(C)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
struct MSG {
    hwnd: isize,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: POINT,
}

#[repr(C)]
struct WNDCLASSEXW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: isize,
    h_icon: isize,
    h_cursor: isize,
    h_br_background: isize,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: isize,
}

#[repr(C)]
struct NOTIFYICONDATAW {
    cb_size: u32,
    h_wnd: isize,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: isize,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
}

const NIM_ADD: u32 = 0x00000000;
const NIM_DELETE: u32 = 0x00000002;
const NIF_MESSAGE: u32 = 0x00000001;
const NIF_ICON: u32 = 0x00000002;
const NIF_TIP: u32 = 0x00000004;

const WM_DESTROY: u32 = 0x0002;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_COMMAND: u32 = 0x0111;

const MF_STRING: u32 = 0x00000000;
const MF_DISABLED: u32 = 0x00000002;
const MF_SEPARATOR: u32 = 0x00000800;
const TPM_RIGHTBUTTON: u32 = 0x0002;
const TPM_BOTTOMALIGN: u32 = 0x0020;

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(dwMessage: u32, lpData: *const NOTIFYICONDATAW) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn CreatePopupMenu() -> isize;
    fn AppendMenuW(hMenu: isize, uFlags: u32, uIDNewItem: usize, lpNewItem: *const u16) -> i32;
    fn TrackPopupMenu(hMenu: isize, uFlags: u32, x: i32, y: i32, nReserved: i32, hWnd: isize, prcRect: *const std::ffi::c_void) -> i32;
    fn DestroyMenu(hMenu: isize) -> i32;
    fn GetCursorPos(lpPoint: *mut POINT) -> i32;
    fn SetForegroundWindow(hWnd: isize) -> i32;
    fn PostMessageW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> i32;
    fn PostQuitMessage(nExitCode: i32);
    fn DefWindowProcW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> isize;
    fn RegisterClassExW(lpWndClass: *const WNDCLASSEXW) -> u16;
    fn CreateWindowExW(
        dwExStyle: u32,
        lpClassName: *const u16,
        lpWindowName: *const u16,
        dwStyle: u32,
        X: i32,
        Y: i32,
        nWidth: i32,
        nHeight: i32,
        hWndParent: isize,
        hMenu: isize,
        hInstance: isize,
        lpParam: *mut std::ffi::c_void,
    ) -> isize;
    fn DestroyWindow(hWnd: isize) -> i32;
    fn GetMessageW(lpMsg: *mut MSG, hWnd: isize, wMsgFilterMin: u32, wMsgFilterMax: u32) -> i32;
    fn TranslateMessage(lpMsg: *const MSG) -> i32;
    fn DispatchMessageW(lpMsg: *const MSG) -> isize;
    fn LoadIconW(hInstance: isize, lpIconName: *const u16) -> isize;
    fn GetModuleHandleW(lpModuleName: *const u16) -> isize;
    fn MessageBoxW(hWnd: isize, lpText: *const u16, lpCaption: *const u16, uType: u32) -> i32;
}

static CONFIG: OnceLock<crate::config::ConfigManager> = OnceLock::new();

/// Reads the cached config synchronously (the tray is not async).
fn read_config() -> Option<crate::config::AppConfig> {
    let cfg = CONFIG.get()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    Some(rt.block_on(cfg.get()))
}

/// Persists the "Firefox registered" flag after a successful registration.
fn mark_firefox_registered() {
    if let Some(cfg) = CONFIG.get() {
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                let _ = rt.block_on(cfg.update(|c| c.firefox_registered = true));
            }
        });
    }
}

/// Terminates every running copy of this executable (matches the Python tray quit).
fn kill_all_copies() -> ! {
    crate::set_sleep_block(false);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(name) = exe.file_name() {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = Command::new("taskkill")
                    .args(["/F", "/IM"])
                    .arg(name)
                    .creation_flags(0x08000000)
                    .status();
            }
        }
    }
    std::process::exit(0);
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// One informational tray row. The tab right-aligns the state column, so the
/// menu reads like a small status table instead of ragged sentences.
fn tray_status_line(active: bool, label: &str, active_text: &str, idle_text: &str) -> Vec<u16> {
    let marker = if active { "●" } else { "○" };
    let state = if active { active_text } else { idle_text };
    // Menu text treats '&' as an accelerator prefix; renderer names may
    // contain it, so double it to keep the literal ampersand.
    let label = label.replace('&', "&&");
    let state = state.replace('&', "&&");
    to_wide_null(&format!("{} {}\t{}", marker, label, state))
}

/// True while something is playing or converting, i.e. a quit that would
/// interrupt visible work.
fn playback_busy() -> bool {
    let beacon = crate::status::snapshot();
    crate::native_host::any_player_running()
        || beacon.players
        || crate::hls_proxy::proxy_session_active()
        || beacon.proxy_session
        || crate::mkv_remux::remux_active()
        || beacon.remux
}

/// Asks before an exit that would kill active playback or a remux job.
unsafe fn confirm_quit(hwnd: isize) -> bool {
    let text = to_wide_null("Playback is active. Stop it and quit Stream to Player?");
    let caption = to_wide_null("Stream to Player");
    MessageBoxW(
        hwnd,
        text.as_ptr(),
        caption.as_ptr(),
        MB_YESNO | MB_ICONQUESTION,
    ) == IDYES
}

unsafe extern "system" fn tray_window_proc(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize {
    match msg {
        WM_TRAY_ICON => {
            let event = (l_param & 0xFFFF) as u32;

            // A left double-click is the usual shortcut to the main window.
            if event == WM_LBUTTONDBLCLK {
                if let Some(cfg) = CONFIG.get() {
                    crate::settings::open_settings(cfg.clone());
                }
                return 0;
            }

            if event == WM_RBUTTONUP {
                let h_menu = CreatePopupMenu();
                if h_menu != 0 {
                    let title_text = APP_TITLE
                        .get()
                        .cloned()
                        .unwrap_or_else(|| "Stream to Player".to_string());
                    let title_wide = to_wide_null(&title_text);
                    // The player/proxy may live in a separate native-host process,
                    // so combine the local registry with the shared heartbeat beacon.
                    let beacon = crate::status::snapshot();
                    let player_active =
                        crate::native_host::any_player_running() || beacon.players;
                    let proxy_session =
                        crate::hls_proxy::proxy_session_active() || beacon.proxy_session;
                    let proxy_server = crate::hls_proxy::proxy_active() || beacon.proxy_server;
                    let dlna_server = crate::mediaserver::is_running() || beacon.dlna;
                    let remux_active = crate::mkv_remux::remux_active() || beacon.remux;

                    let cfg = read_config();
                    let registered = cfg
                        .as_ref()
                        .map(|c| c.firefox_registered)
                        .unwrap_or(false);
                    let tv_name = cfg
                        .as_ref()
                        .map(|c| {
                            if !c.dlna_friendly_name.trim().is_empty() {
                                c.dlna_friendly_name.trim().to_string()
                            } else {
                                c.dlna_host.trim().to_string()
                            }
                        })
                        .unwrap_or_default();
                    // Long renderer names would otherwise stretch the whole menu.
                    let tv_label = if tv_name.chars().count() > 28 {
                        let mut s: String = tv_name.chars().take(27).collect();
                        s.push('…');
                        s
                    } else {
                        tv_name
                    };
                    let tv_wide = tray_status_line(
                        !tv_label.is_empty(),
                        "TV",
                        &tv_label,
                        "not selected",
                    );

                    let player_wide =
                        tray_status_line(player_active, "Player", "playing", "idle");

                    // The listener and the HLS session are one subsystem; a
                    // single row avoids the old "Proxy idle / Server ready"
                    // contradiction. The dot reflects the listener, the text
                    // distinguishes an idle server from an active stream.
                    let proxy_port = crate::hls_proxy::proxy_port();
                    let proxy_text = if proxy_session {
                        match proxy_port {
                            Some(p) => format!("streaming · :{p}"),
                            None => "streaming".to_string(),
                        }
                    } else if proxy_server {
                        match proxy_port {
                            Some(p) => format!("idle · :{p}"),
                            None => "idle".to_string(),
                        }
                    } else {
                        "off".to_string()
                    };
                    let proxy_wide = tray_status_line(
                        proxy_session || proxy_server,
                        "Proxy",
                        &proxy_text,
                        "off",
                    );

                    let dlna_text = if dlna_server {
                        match crate::mediaserver::http_port() {
                            Some(p) => format!("ready · :{p}"),
                            None => "ready".to_string(),
                        }
                    } else {
                        "off".to_string()
                    };
                    let dlna_wide =
                        tray_status_line(dlna_server, "DLNA", &dlna_text, "off");

                    let autostart_enabled = crate::firefox::is_autostart_enabled();
                    let autostart_wide = to_wide_null("Start with Windows");
                    let autostart_flags = MF_STRING
                        | if autostart_enabled { MF_CHECKED } else { 0 };
                    let settings_wide = to_wide_null("Settings...");
                    let register_wide = to_wide_null("Register in Firefox");
                    let quit_wide = to_wide_null("Quit");

                    AppendMenuW(h_menu, MF_STRING | MF_DISABLED, ID_TRAY_APP_TITLE, title_wide.as_ptr());
                    AppendMenuW(h_menu, MF_SEPARATOR, 0, std::ptr::null());
                    AppendMenuW(h_menu, MF_STRING | MF_DISABLED, ID_TRAY_TV, tv_wide.as_ptr());
                    AppendMenuW(h_menu, MF_STRING | MF_DISABLED, ID_TRAY_PLAYER, player_wide.as_ptr());
                    AppendMenuW(h_menu, MF_STRING | MF_DISABLED, ID_TRAY_PROXY, proxy_wide.as_ptr());
                    AppendMenuW(h_menu, MF_STRING | MF_DISABLED, ID_TRAY_DLNA, dlna_wide.as_ptr());
                    if remux_active {
                        let remux_wide =
                            tray_status_line(true, "Remux", "working", "idle");
                        AppendMenuW(h_menu, MF_STRING | MF_DISABLED, ID_TRAY_REMUX, remux_wide.as_ptr());
                    }
                    AppendMenuW(h_menu, MF_SEPARATOR, 0, std::ptr::null());
                    AppendMenuW(h_menu, autostart_flags, ID_TRAY_AUTOSTART, autostart_wide.as_ptr());
                    AppendMenuW(h_menu, MF_STRING, ID_TRAY_SETTINGS, settings_wide.as_ptr());
                    if !registered {
                        AppendMenuW(h_menu, MF_STRING, ID_TRAY_REGISTER, register_wide.as_ptr());
                    }
                    AppendMenuW(h_menu, MF_SEPARATOR, 0, std::ptr::null());
                    AppendMenuW(h_menu, MF_STRING, ID_TRAY_QUIT, quit_wide.as_ptr());

                    let mut pt = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut pt);
                    SetForegroundWindow(hwnd);
                    TrackPopupMenu(h_menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null());
                    PostMessageW(hwnd, 0, 0, 0);
                    DestroyMenu(h_menu);
                }
            }
            0
        }
        WM_COMMAND => {
            let cmd_id = w_param & 0xFFFF;
            if cmd_id == ID_TRAY_SETTINGS {
                if let Some(cfg) = CONFIG.get() {
                    crate::settings::open_settings(cfg.clone());
                }
            } else if cmd_id == ID_TRAY_AUTOSTART {
                let enabled = crate::firefox::is_autostart_enabled();
                let _ = crate::firefox::set_autostart(!enabled);
            } else if cmd_id == ID_TRAY_REGISTER {
                if crate::firefox::register_native_host().is_ok() {
                    mark_firefox_registered();
                }
            } else if cmd_id == ID_TRAY_QUIT {
                if !playback_busy() || confirm_quit(hwnd) {
                    DestroyWindow(hwnd);
                }
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

/// Spawns and manages the Win32 message loop and tray icon in a dedicated OS thread.
pub fn run_tray_thread(
    app_name: String,
    app_version: String,
    cfg_mgr: crate::config::ConfigManager,
) {
    let _ = APP_TITLE.set(format!("{} v{}", app_name, app_version));
    let _ = CONFIG.set(cfg_mgr);

    std::thread::spawn(move || unsafe {
        let class_name = to_wide_null("StreamToPlayerTrayClass");
        let h_instance = GetModuleHandleW(std::ptr::null());

        // Load application icon compiled into the binary
        let h_icon = LoadIconW(h_instance, 1 as _);

        let wnd_class = WNDCLASSEXW {
            cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfn_wnd_proc: tray_window_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance,
            h_icon,
            h_cursor: 0,
            h_br_background: 0,
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: h_icon,
        };

        RegisterClassExW(&wnd_class);

        // HWND_MESSAGE (-3) creates a message-only hidden window
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            -3,
            0,
            h_instance,
            std::ptr::null_mut(),
        );

        if hwnd == 0 {
            return;
        }

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cb_size = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.h_wnd = hwnd;
        nid.u_id = 1;
        nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.u_callback_message = WM_TRAY_ICON;
        nid.h_icon = h_icon;

        let tooltip_text = format!("{} v{}", app_name, app_version);
        let tooltip_wide = to_wide_null(&tooltip_text);
        for (i, &ch) in tooltip_wide.iter().enumerate().take(nid.sz_tip.len() - 1) {
            nid.sz_tip[i] = ch;
        }

        Shell_NotifyIconW(NIM_ADD, &nid);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        Shell_NotifyIconW(NIM_DELETE, &nid);
        kill_all_copies();
    });
}
