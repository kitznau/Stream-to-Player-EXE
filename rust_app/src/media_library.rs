//! Native Windows Media library dialog
//!
//! This is the only configuration surface left in the app: the folders that the
//! built-in DLNA server shares with TVs and other control points. Cast targets
//! and network addresses are discovered automatically, and keep-alive playback
//! is always on, so there is nothing else to configure.
//!
//! Educational notes:
//! - The Python build used Tkinter. This Rust build is a single self-contained
//!   EXE, so the same form is drawn with native Win32 controls
//!   (STATIC / LISTBOX / BUTTON) instead of shipping a GUI toolkit.
//! - Layout is authored in 96-DPI logical units and scaled by the monitor DPI,
//!   so nothing gets clipped on 125 % / 150 % displays.
//! - `AdjustWindowRectEx` converts the desired *client* area into the outer
//!   window size, which is what made the old fixed-size window hide buttons
//!   behind the title bar.
//! - The window chrome (cards, separator) is painted in `WM_PAINT`; native
//!   GROUPBOX controls cannot be themed and looked dated.
//! - Buttons are owner-drawn (`BS_OWNERDRAW` + `WM_DRAWITEM`) so they get
//!   rounded corners, an accent "Close" and hover feedback without pulling in a
//!   UI toolkit. `SetWindowSubclass` supplies the mouse-leave notification that
//!   plain buttons do not send.
//! - Changes apply as soon as a folder is added or removed, so the dialog has
//!   no Save button: it only has a dismiss action.

use crate::config::ConfigManager;
use std::ffi::OsStr;
use std::future::Future;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

static WINDOW_OPEN: AtomicBool = AtomicBool::new(false);
static WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);
static DPI: AtomicU32 = AtomicU32::new(96);
static HOVER_ID: AtomicI32 = AtomicI32::new(0);
static LIBRARY_CFG: LazyLock<Mutex<Option<ConfigManager>>> = LazyLock::new(|| Mutex::new(None));
static FONTS: LazyLock<Mutex<Vec<isize>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static BRUSH_WHITE: AtomicIsize = AtomicIsize::new(0);
static BRUSH_BODY: AtomicIsize = AtomicIsize::new(0);
static MEDIA_LIST_HWND: AtomicIsize = AtomicIsize::new(0);
static MEDIA_EMPTY_HWND: AtomicIsize = AtomicIsize::new(0);
static MEDIA_ADD_HWND: AtomicIsize = AtomicIsize::new(0);
static MEDIA_REMOVE_HWND: AtomicIsize = AtomicIsize::new(0);
/// Height of the painted list frame in logical units. The card keeps a stable
/// size; folders beyond the visible rows scroll instead of growing it.
static MEDIA_LIST_FRAME_H: AtomicI32 = AtomicI32::new(218);
static MEDIA_SERVER_ONLINE: AtomicBool = AtomicBool::new(false);
static FONT_HEADING: AtomicIsize = AtomicIsize::new(0);
static FONT_BODY: AtomicIsize = AtomicIsize::new(0);
static FONT_SMALL: AtomicIsize = AtomicIsize::new(0);
static BRUSH_PILL_ON: AtomicIsize = AtomicIsize::new(0);
static BRUSH_PILL_OFF: AtomicIsize = AtomicIsize::new(0);
static BRUSH_SELECTED: AtomicIsize = AtomicIsize::new(0);
static WINDOW_ICONS: LazyLock<Mutex<Vec<isize>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Ports the media server may listen on (first free in this range).
const MEDIA_PORTS: std::ops::RangeInclusive<u16> = 8200..=8209;

const ID_STATUS: i32 = 103;
const ID_SEC_MEDIA: i32 = 15;
const ID_HINT_MEDIA: i32 = 16;
const ID_MEDIA_EMPTY: i32 = 18;
const ID_CLOSE: i32 = 200;
const ID_MEDIA_FOLDERS: i32 = 206;
const ID_ADD_FOLDER: i32 = 207;
const ID_REMOVE_FOLDER: i32 = 208;

const IDOK: i32 = 1;
const IDCANCEL: i32 = 2;

const WS_OVERLAPPED: u32 = 0x00000000;
const WS_CAPTION: u32 = 0x00C00000;
const WS_SYSMENU: u32 = 0x00080000;
const WS_VISIBLE: u32 = 0x10000000;
const WS_CHILD: u32 = 0x40000000;
const WS_TABSTOP: u32 = 0x00010000;
const BS_OWNERDRAW: u32 = 0x0000000B;
const SS_LEFT: u32 = 0x00000000;
const SS_CENTER: u32 = 0x00000001;
const SS_LEFTNOWORDWRAP: u32 = 0x0000000C;
const SS_CENTERIMAGE: u32 = 0x00000200;
const SS_ENDELLIPSIS: u32 = 0x00004000;
const WM_SETICON: u32 = 0x0080;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;
const DWMWA_BORDER_COLOR: u32 = 34;
const DWMWA_CAPTION_COLOR: u32 = 35;
const DWMWA_TEXT_COLOR: u32 = 36;

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_PAINT: u32 = 0x000F;
const WM_COMMAND: u32 = 0x0111;
/// Posted by the background server-state watcher: wParam 1 = online.
const WM_APP_SERVER_STATE: u32 = 0x8000 + 1;
const WM_DRAWITEM: u32 = 0x002B;
const WM_SETFONT: u32 = 0x0030;
const WM_GETFONT: u32 = 0x0031;
const WM_CTLCOLORSTATIC: u32 = 0x0138;
const WM_CTLCOLORLISTBOX: u32 = 0x0132;
const WM_MEASUREITEM: u32 = 0x002C;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_ERASEBKGND: u32 = 0x0014;
const LB_ADDSTRING: u32 = 0x0180;
const LB_GETTEXT: u32 = 0x0189;
const LB_GETCURSEL: u32 = 0x0188;
const LB_SETITEMHEIGHT: u32 = 0x01A0;
const LB_DELETESTRING: u32 = 0x0182;
const LB_GETCOUNT: u32 = 0x018B;
const LBN_SELCHANGE: u32 = 0x0001;
// Listbox styles
const LBS_NOTIFY: u32 = 0x0001;
const LBS_OWNERDRAWFIXED: u32 = 0x0010;
const LBS_HASSTRINGS: u32 = 0x0040;
const LBS_NOINTEGRALHEIGHT: u32 = 0x0100;
const WS_VSCROLL: u32 = 0x00200000;
const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;
const SW_HIDE: i32 = 0;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const SM_CXICON: i32 = 11;
const SM_CXSMICON: i32 = 49;
const IMAGE_ICON: u32 = 1;
const TRANSPARENT: i32 = 1;
const PS_SOLID: i32 = 0;
const NULL_BRUSH: i32 = 5;
const NULL_PEN: i32 = 8;

const WS_EX_COMPOSITED: u32 = 0x02000000;

const ODT_BUTTON: u32 = 4;
const ODT_LISTBOX: u32 = 2;
const ODS_SELECTED: u32 = 0x0001;
const ODS_DISABLED: u32 = 0x0004;
const ODS_FOCUS: u32 = 0x0010;
const DT_CENTER: u32 = 0x00000001;
const DT_LEFT: u32 = 0x00000000;
const DT_VCENTER: u32 = 0x00000004;
const DT_SINGLELINE: u32 = 0x00000020;
const DT_NOPREFIX: u32 = 0x00000800;
const DT_END_ELLIPSIS: u32 = 0x00008000;
const TME_LEAVE: u32 = 0x00000002;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_FRAMECHANGED: u32 = 0x0020;
const GWL_STYLE: i32 = -16;

// ── Palette (COLORREF = 0x00BBGGRR) ────────────────────────────────────────
const C_WHITE: u32 = 0x00FFFFFF;
const C_BODY: u32 = 0x00F9F7F6; // #F6F7F9 — page background
const C_CARD: u32 = 0x00FFFFFF; // card surface
const C_BORDER: u32 = 0x00F0EDEC; // #ECEDF0 — hairline border
const C_ACCENT: u32 = 0x00EB6325; // #2563EB
const C_ACCENT_HOVER: u32 = 0x00F6823B; // #3B82F6
const C_ACCENT_PRESS: u32 = 0x00D84E1D; // #1D4ED8
const C_TEXT: u32 = 0x00271811; // #111827
const C_LABEL: u32 = 0x00514137; // #374151
const C_MUTED: u32 = 0x0080726B; // #6B7280
const C_BTN: u32 = 0x00FFFFFF;
const C_BTN_HOVER: u32 = 0x00FBFAF9; // #F9FAFB
const C_BTN_PRESS: u32 = 0x00F6F4F3; // #F3F4F6
const C_BTN_BORDER: u32 = 0x00EBE7E5; // #E5E7EB
const C_SELECTED: u32 = 0x00FFF4EE; // #EEF4FF — soft accent wash for selected rows
const C_OK: u32 = 0x004AA316; // #16A34A
const C_OK_SOFT: u32 = 0x00EFF8E9; // #E9F8EF — running pill
const C_OK_BORDER: u32 = 0x00D9EBCD; // #CDEBD9
const C_OFF_SOFT: u32 = 0x00F6F4F3; // #F3F4F6 — idle pill
const C_DANGER: u32 = 0x002626DC; // #DC2626

// Win 11 Explorer folder, sampled from the system SIID_FOLDER icon.
const C_FOLDER_BACK: u32 = 0x001CB8F4; // #F4B81C — back panel + tab
const C_FOLDER_FRONT: u32 = 0x0072DAFF; // #FFDA72 — front panel

// ── Layout (96-DPI logical units) ──────────────────────────────────────────
// Network and cast-target details are discovered automatically, so the window
// only carries what the user can actually change: the shared-media library
// and the playback options, with the global actions in the footer.
const CLIENT_W: i32 = 760;

const PAGE_PAD: i32 = 20;
const CARD_W: i32 = CLIENT_W - PAGE_PAD * 2; // 720

const CARD_PAD: i32 = 16;
const MEDIA_IN_X: i32 = PAGE_PAD + CARD_PAD; // 36
const MEDIA_IN_W: i32 = CARD_W - CARD_PAD * 2; // 688

const MEDIA_Y: i32 = 20;
const MEDIA_H: i32 = 350;

const FOOTER_LINE_Y: i32 = MEDIA_Y + MEDIA_H + 16; // 386
const BTN_Y: i32 = FOOTER_LINE_Y + 10; // 396
const BTN_H: i32 = 40;

// Client height: the last button plus the same breathing room as the top.
const CLIENT_H: i32 = BTN_Y + BTN_H + 20; // 456

const MEDIA_LIST_Y: i32 = MEDIA_Y + 64; // 84
const MEDIA_ROW_H: i32 = 40;
const MEDIA_BTN_H: i32 = 36;
/// Rows fully visible in the list frame: `(218 - 16) / 40`.
const MEDIA_VISIBLE_ROWS: i32 = 5;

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
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct PAINTSTRUCT {
    hdc: isize,
    f_erase: i32,
    rc_paint: RECT,
    f_restore: i32,
    f_inc_update: i32,
    reserved: [u8; 32],
}

#[repr(C)]
struct DRAWITEMSTRUCT {
    ctl_type: u32,
    ctl_id: u32,
    item_id: u32,
    item_action: u32,
    item_state: u32,
    hwnd_item: isize,
    hdc: isize,
    rc_item: RECT,
    item_data: usize,
}

#[repr(C)]
struct MEASUREITEMSTRUCT {
    ctl_type: u32,
    ctl_id: u32,
    item_id: u32,
    item_width: u32,
    item_height: u32,
    item_data: usize,
}

#[repr(C)]
struct TRACKMOUSEEVENT {
    cb_size: u32,
    dw_flags: u32,
    hwnd_track: isize,
    dw_hover_time: u32,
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

#[link(name = "user32")]
extern "system" {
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
    fn DefWindowProcW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> isize;
    fn GetMessageW(lpMsg: *mut MSG, hWnd: isize, wMsgFilterMin: u32, wMsgFilterMax: u32) -> i32;
    fn IsDialogMessageW(hDlg: isize, lpMsg: *mut MSG) -> i32;
    fn TranslateMessage(lpMsg: *const MSG) -> i32;
    fn DispatchMessageW(lpMsg: *const MSG) -> isize;
    fn PostQuitMessage(nExitCode: i32);
    fn GetWindowTextW(hWnd: isize, lpString: *mut u16, nMaxCount: i32) -> i32;
    fn GetDlgItem(hDlg: isize, nIDDlgItem: i32) -> isize;
    fn GetDlgCtrlID(hWnd: isize) -> i32;
    fn GetSystemMetrics(nIndex: i32) -> i32;
    fn GetDpiForSystem() -> u32;
    fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    fn GetModuleHandleW(lpModuleName: *const u16) -> isize;
    fn ShowWindow(hWnd: isize, nCmdShow: i32) -> i32;
    fn FindWindowW(lpClassName: *const u16, lpWindowName: *const u16) -> isize;    fn UpdateWindow(hWnd: isize) -> i32;
    fn SetForegroundWindow(hWnd: isize) -> i32;
    fn LoadCursorW(hInstance: isize, lpCursorName: *const u16) -> isize;
    fn AdjustWindowRectEx(lpRect: *mut RECT, dwStyle: u32, bMenu: i32, dwExStyle: u32) -> i32;
    fn SendMessageW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> isize;
    fn SetBkMode(hdc: isize, mode: i32) -> i32;
    fn SetBkColor(hdc: isize, color: u32) -> u32;
    fn SetTextColor(hdc: isize, color: u32) -> u32;
    fn BeginPaint(hWnd: isize, lpPaint: *mut PAINTSTRUCT) -> isize;
    fn EndPaint(hWnd: isize, lpPaint: *const PAINTSTRUCT) -> i32;
    fn GetClientRect(hWnd: isize, lpRect: *mut RECT) -> i32;
    fn InvalidateRect(hWnd: isize, lpRect: *const RECT, bErase: i32) -> i32;
    fn FillRect(hdc: isize, lprc: *const RECT, hbr: isize) -> i32;
    fn DrawTextW(hdc: isize, lpchText: *const u16, cchText: i32, lprc: *mut RECT, format: u32) -> i32;
    fn TrackMouseEvent(lpEventTrack: *mut TRACKMOUSEEVENT) -> i32;
    fn SetWindowLongPtrW(hWnd: isize, nIndex: i32, dwNewLong: isize) -> isize;
    fn GetWindowLongPtrW(hWnd: isize, nIndex: i32) -> isize;
    fn EnableWindow(hWnd: isize, bEnable: i32) -> i32;
    fn DestroyIcon(hIcon: isize) -> i32;
    fn LoadImageW(
        hInst: isize,
        name: *const u16,
        uType: u32,
        cx: i32,
        cy: i32,
        fuLoad: u32,
    ) -> isize;
    fn IsWindow(hWnd: isize) -> i32;
    fn PostMessageW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> i32;
    fn SetWindowPos(
        hWnd: isize,
        hWndInsertAfter: isize,
        X: i32,
        Y: i32,
        cx: i32,
        cy: i32,
        uFlags: u32,
    ) -> i32;
}

#[link(name = "comctl32")]
extern "system" {
    fn SetWindowSubclass(
        hWnd: isize,
        pfnSubclass: unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize,
        uIdSubclass: usize,
        dwRefData: usize,
    ) -> i32;
    fn DefSubclassProc(hWnd: isize, uMsg: u32, wParam: usize, lParam: isize) -> isize;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateFontW(
        cHeight: i32,
        cWidth: i32,
        cEscapement: i32,
        cOrientation: i32,
        cWeight: i32,
        bItalic: u32,
        bUnderline: u32,
        bStrikeOut: u32,
        iCharSet: u32,
        iOutPrecision: u32,
        iClipPrecision: u32,
        iQuality: u32,
        iPitchAndFamily: u32,
        pszFaceName: *const u16,
    ) -> isize;
    fn CreateSolidBrush(color: u32) -> isize;
    fn CreatePen(style: i32, width: i32, color: u32) -> isize;
    fn SelectObject(hdc: isize, obj: isize) -> isize;
    fn RoundRect(hdc: isize, l: i32, t: i32, r: i32, b: i32, w: i32, h: i32) -> i32;
    fn Ellipse(hdc: isize, l: i32, t: i32, r: i32, b: i32) -> i32;
    fn GetStockObject(index: i32) -> isize;
    fn DeleteObject(ho: isize) -> i32;
    fn SHBrowseForFolderW(bi: *mut BROWSEINFOW) -> *const u8;
    fn SHGetPathFromIDListW(pidl: *const u8, buffer: *mut u16) -> i32;
    fn CoTaskMemFree(ptr: *const u8);
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: isize,
        dwAttribute: u32,
        pvAttribute: *const std::ffi::c_void,
        cbAttribute: u32,
    ) -> i32;
}

const IDC_ARROW: *const u16 = 32512 as *const u16;
const BIF_RETURNONLYFSDIRS: u32 = 0x0001;
const BIF_NEWDIALOGSTYLE: u32 = 0x0040;

#[repr(C)]
#[allow(non_snake_case)]
struct BROWSEINFOW {
    hwnd: isize,
    pidlRoot: *const u8,
    pszDisplayName: *mut u16,
    lpszTitle: *const u16,
    ulFlags: u32,
    lpfn: Option<unsafe extern "system" fn(hwnd: isize, u_msg: u32, l_param: usize, lp_data: isize) -> i32>,
    lParam: isize,
    iImage: i32,
}

static DPI_READY: AtomicBool = AtomicBool::new(false);

/// Enables per-monitor DPI awareness for the whole process.
///
/// This must run before the first window (tray icon included) is created,
/// otherwise Windows keeps the process DPI-unaware and every layout would be
/// bitmap-stretched on 125 % / 150 % displays.
pub fn init_dpi_awareness() {
    if DPI_READY.swap(true, Ordering::SeqCst) {
        return;
    }
    unsafe {
        let _ = SetProcessDpiAwarenessContext(-4); // PER_MONITOR_AWARE_V2
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

unsafe fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// True when something accepts connections on one of the media-server ports.
///
/// The Media library dialog can run in its own short-lived process, so it
/// cannot read the server state directly; a loopback connect is a cheap,
/// truthful probe. The probe runs on a helper thread, so the generous timeout
/// only guards against a loaded machine reporting a false "offline" and never
/// stalls painting.
fn media_server_running() -> bool {
    use std::net::{SocketAddr, TcpStream};

    // In the tray process the server state is authoritative and instant, so
    // skip the network probe entirely. The `--settings` helper process has no
    // server of its own and falls back to the loopback probe below.
    if crate::mediaserver::is_running() {
        return true;
    }

    MEDIA_PORTS.clone().any(|port| {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
    })
}

/// Gives the window the taskbar/alt-tab icon and a caption that matches the
/// light card palette instead of the default system chrome.
unsafe fn apply_window_chrome(hwnd: isize) {
    // `LoadImage` is asked for the exact caption sizes, so it picks (or
    // resamples to) the right frame of the multi-size ICO at any DPI.
    // `ExtractIconEx` would return the fixed 32 and 16 px pair and let GDI
    // stretch the wrong frame, which made the small icon look squashed.
    let module = GetModuleHandleW(std::ptr::null());
    if module != 0 {
        for (metric, icon_type) in [(SM_CXICON, ICON_BIG), (SM_CXSMICON, ICON_SMALL)] {
            let size = GetSystemMetrics(metric);
            if size <= 0 {
                continue;
            }
            let icon = LoadImageW(module, 1 as *const u16, IMAGE_ICON, size, size, 0);
            if icon != 0 {
                SendMessageW(hwnd, WM_SETICON, icon_type, icon);
                WINDOW_ICONS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(icon);
            }
        }
    }

    // DWMWA_* only exists on Windows 11; older systems reject it and keep the
    // default caption, which is fine.
    let caption: u32 = 0x00FAFAFA; // #FAFAFA
    let text: u32 = C_TEXT;
    let border: u32 = 0x00E5E5E5; // #E5E5E5
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_CAPTION_COLOR,
        &caption as *const u32 as *const std::ffi::c_void,
        4,
    );
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_TEXT_COLOR,
        &text as *const u32 as *const std::ffi::c_void,
        4,
    );
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        &border as *const u32 as *const std::ffi::c_void,
        4,
    );
}

/// Swaps the listbox for the empty-state hint when no folder is configured.
unsafe fn refresh_media_empty() {
    let list = MEDIA_LIST_HWND.load(Ordering::SeqCst);
    let empty = MEDIA_EMPTY_HWND.load(Ordering::SeqCst);
    if list == 0 || empty == 0 {
        return;
    }
    let count = SendMessageW(list, LB_GETCOUNT, 0, 0);
    let is_empty = count <= 0;
    ShowWindow(list, if is_empty { SW_HIDE } else { SW_SHOW });
    ShowWindow(empty, if is_empty { SW_SHOW } else { SW_HIDE });
}

/// Media-area geometry in logical units:
/// `(list frame height, action button top)`.
///
/// The card has a fixed height; folders beyond the visible rows scroll inside
/// the list frame instead of growing the window.
fn media_geometry() -> (i32, i32) {
    let btn_top = MEDIA_Y + MEDIA_H - CARD_PAD - MEDIA_BTN_H;
    let list_frame_h = btn_top - 16 - MEDIA_LIST_Y;
    (list_frame_h, btn_top)
}

/// Re-fits the media card after a folder was added or removed, then repaints.
unsafe fn layout_media_area(hwnd: isize) {
    let list = MEDIA_LIST_HWND.load(Ordering::SeqCst);
    let count = if list != 0 {
        SendMessageW(list, LB_GETCOUNT, 0, 0).max(0) as i32
    } else {
        0
    };
    let (list_frame_h, btn_top) = media_geometry();
    MEDIA_LIST_FRAME_H.store(list_frame_h, Ordering::SeqCst);

    // Past six folders the list needs a scrollbar; that is a style change, so
    // it only happens when the threshold is actually crossed.
    if list != 0 {
        let want = if count > MEDIA_VISIBLE_ROWS {
            WS_VSCROLL as isize
        } else {
            0
        };
        let style = GetWindowLongPtrW(list, GWL_STYLE);
        if (style & WS_VSCROLL as isize) != want {
            let new_style = if want != 0 {
                style | WS_VSCROLL as isize
            } else {
                style & !(WS_VSCROLL as isize)
            };
            SetWindowLongPtrW(list, GWL_STYLE, new_style);
            SetWindowPos(list, 0, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
        }
        SetWindowPos(
            list,
            0,
            scale(MEDIA_IN_X + 8),
            scale(MEDIA_LIST_Y + 8),
            scale(MEDIA_IN_W - 16),
            scale((list_frame_h - 16).max(MEDIA_ROW_H)),
            SWP_NOZORDER,
        );
    }

    let empty = MEDIA_EMPTY_HWND.load(Ordering::SeqCst);
    if empty != 0 {
        SetWindowPos(
            empty,
            0,
            scale(MEDIA_IN_X + 8),
            scale(MEDIA_LIST_Y + (list_frame_h - 40) / 2),
            scale(MEDIA_IN_W - 16),
            scale(40),
            SWP_NOZORDER,
        );
    }

    for (handle, x) in [
        (MEDIA_ADD_HWND.load(Ordering::SeqCst), MEDIA_IN_X),
        (MEDIA_REMOVE_HWND.load(Ordering::SeqCst), MEDIA_IN_X + 144),
    ] {
        if handle != 0 {
            SetWindowPos(
                handle,
                0,
                scale(x),
                scale(btn_top),
                scale(136),
                scale(MEDIA_BTN_H),
                SWP_NOZORDER,
            );
        }
    }

    InvalidateRect(hwnd, std::ptr::null(), 0);
}

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("media library runtime")
        .block_on(future)
}

/// Converts 96-DPI logical units to physical pixels for this monitor.
fn scale(value: i32) -> i32 {
    let dpi = DPI.load(Ordering::Relaxed) as i64;
    ((value as i64 * dpi + 48) / 96) as i32
}

/// Creates a Segoe UI font scaled for the current DPI. Height is negative = point size.
unsafe fn make_font(point_size: i32, bold: bool) -> isize {
    let dpi = DPI.load(Ordering::Relaxed) as i32;
    let height = -((point_size * dpi + 36) / 72);
    let face = to_wide("Segoe UI");
    let font = CreateFontW(
        height,
        0,
        0,
        0,
        if bold { 600 } else { 400 },
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        face.as_ptr(),
    );
    if font != 0 {
        FONTS.lock().unwrap_or_else(|e| e.into_inner()).push(font);
    }
    font
}

unsafe fn set_font(control: isize, font: isize) {
    if control != 0 && font != 0 {
        SendMessageW(control, WM_SETFONT, font as usize, 1);
    }
}

unsafe fn control(
    parent: isize,
    class: &str,
    text: &str,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    style: u32,
    font: isize,
) -> isize {
    let class_w = to_wide(class);
    let text_w = to_wide(text);
    let hwnd = CreateWindowExW(
        0,
        class_w.as_ptr(),
        text_w.as_ptr(),
        WS_CHILD | WS_VISIBLE | style,
        x,
        y,
        w,
        h,
        parent,
        id as isize,
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null_mut(),
    );
    set_font(hwnd, font);
    hwnd
}

/// Creates an owner-drawn button and hooks its mouse messages for hover state.
unsafe fn button(
    parent: isize,
    text: &str,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: isize,
) -> isize {
    let hwnd = control(parent, "BUTTON", text, id, x, y, w, h, WS_TABSTOP | BS_OWNERDRAW, font);
    SetWindowSubclass(hwnd, button_subclass, 1, 0);
    hwnd
}

unsafe extern "system" fn button_subclass(
    hwnd: isize,
    msg: u32,
    w_param: usize,
    l_param: isize,
    _id: usize,
    _data: usize,
) -> isize {
    match msg {
        WM_MOUSEMOVE => {
            let id = GetDlgCtrlID(hwnd);
            if HOVER_ID.swap(id, Ordering::SeqCst) != id {
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            // Plain buttons never report leaving, so ask for WM_MOUSELEAVE.
            let mut track = TRACKMOUSEEVENT {
                cb_size: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dw_flags: TME_LEAVE,
                hwnd_track: hwnd,
                dw_hover_time: 0,
            };
            TrackMouseEvent(&mut track);
        }
        WM_MOUSELEAVE => {
            HOVER_ID.store(0, Ordering::SeqCst);
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, w_param, l_param)
}

/// Opens (or focuses) the Media library dialog on its own thread.
pub fn open_media_library(cfg: ConfigManager) {
    if WINDOW_OPEN.load(Ordering::SeqCst) {
        // Already on screen — just bring it to the front.
        unsafe {
            SetForegroundWindow(WINDOW_HWND.load(Ordering::SeqCst));
        }
        return;
    }
    // A `--settings` process (browser launch, shortcut, deploy script) can own
    // the window while the tray lives in another process. Focus that window
    // instead of opening a duplicate copy.
    unsafe {
        let class = to_wide("StreamToPlayerMediaLibrary");
        let existing = FindWindowW(class.as_ptr(), std::ptr::null());
        if existing != 0 {
            ShowWindow(existing, SW_RESTORE);
            SetForegroundWindow(existing);
            return;
        }
    }
    std::thread::spawn(move || run_media_library_window(cfg));
}

/// Runs the Media library dialog on the calling thread and blocks until it closes.
pub fn run_media_library_window(cfg: ConfigManager) {
    if WINDOW_OPEN.swap(true, Ordering::SeqCst) {
        return;
    }
    *LIBRARY_CFG.lock().unwrap_or_else(|e| e.into_inner()) = Some(cfg.clone());

    let snapshot = block_on(cfg.get());
    unsafe {
        run_window(snapshot);
    }
}

/// Paints a rounded panel with a hairline border.
unsafe fn card(hdc: isize, l: i32, t: i32, r: i32, b: i32, radius: i32, fill: u32, border: u32) {
    let brush = CreateSolidBrush(fill);
    let pen = CreatePen(PS_SOLID, scale(1).max(1), border);
    let old_brush = SelectObject(hdc, brush);
    let old_pen = SelectObject(hdc, pen);
    let radius = scale(radius);
    RoundRect(hdc, l, t, r, b, radius, radius);
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    DeleteObject(brush);
    DeleteObject(pen);
}

/// Owner-draw handler for all buttons (accent primary + neutral secondary).
unsafe fn draw_button(dis: &DRAWITEMSTRUCT) {
    if dis.ctl_type != ODT_BUTTON {
        return;
    }
    let id = dis.ctl_id as i32;
    let primary = id == ID_CLOSE;
    let pressed = dis.item_state & ODS_SELECTED != 0;
    let hover = HOVER_ID.load(Ordering::SeqCst) == id;
    let disabled = dis.item_state & ODS_DISABLED != 0;

    let (fill, border, text) = if disabled {
        (C_BTN, C_BTN_BORDER, C_MUTED)
    } else if primary {
        let fill = if pressed {
            C_ACCENT_PRESS
        } else if hover {
            C_ACCENT_HOVER
        } else {
            C_ACCENT
        };
        (fill, fill, C_WHITE)
    } else {
        let fill = if pressed {
            C_BTN_PRESS
        } else if hover {
            C_BTN_HOVER
        } else {
            C_BTN
        };
        let text = if id == ID_REMOVE_FOLDER && hover && !disabled {
            C_DANGER
        } else {
            C_TEXT
        };
        (fill, C_BTN_BORDER, text)
    };

    let hdc = dis.hdc;
    let r = &dis.rc_item;
    SetBkMode(hdc, TRANSPARENT);

    card(hdc, r.left, r.top, r.right, r.bottom, 8, fill, border);

    // Keyboard focus ring, inset so it reads as a separate affordance.
    if dis.item_state & ODS_FOCUS != 0 && !pressed {
        let ring = if primary { C_WHITE } else { C_ACCENT };
        let brush = GetStockObject(NULL_BRUSH);
        let pen = CreatePen(PS_SOLID, scale(1).max(1), ring);
        let old_brush = SelectObject(hdc, brush);
        let old_pen = SelectObject(hdc, pen);
        let inset = scale(3);
        let radius = scale(9);
        RoundRect(
            hdc,
            r.left + inset,
            r.top + inset,
            r.right - inset,
            r.bottom - inset,
            radius,
            radius,
        );
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(pen);
    }

    let mut buf = [0u16; 128];
    let len = GetWindowTextW(dis.hwnd_item, buf.as_mut_ptr(), buf.len() as i32);
    let hfont = SendMessageW(dis.hwnd_item, WM_GETFONT, 0, 0) as isize;
    let old_font = if hfont != 0 {
        SelectObject(hdc, hfont)
    } else {
        0
    };

    SetTextColor(hdc, text);
    let mut rc = RECT {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    };
    DrawTextW(
        hdc,
        buf.as_ptr(),
        len,
        &mut rc,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );

    if old_font != 0 {
        SelectObject(hdc, old_font);
    }
}

/// Paints a 1-pixel rule without creating a control for it.
unsafe fn hline(hdc: isize, x1: i32, x2: i32, y: i32, color: u32) {
    let brush = CreateSolidBrush(color);
    let rc = RECT {
        left: x1,
        top: y,
        right: x2,
        bottom: y + scale(1).max(1),
    };
    FillRect(hdc, &rc, brush);
    DeleteObject(brush);
}

/// Owner-draw row for the shared-folder list: soft folder tile + path.
unsafe fn draw_folder_row(dis: &DRAWITEMSTRUCT) {
    let hdc = dis.hdc;
    let r = &dis.rc_item;

    let base = CreateSolidBrush(C_WHITE);
    FillRect(hdc, r, base);
    DeleteObject(base);

    if dis.item_state & ODS_SELECTED != 0 {
        let brush = CreateSolidBrush(C_SELECTED);
        let pen = CreatePen(PS_SOLID, 1, C_SELECTED);
        let old_brush = SelectObject(hdc, brush);
        let old_pen = SelectObject(hdc, pen);
        let inset = scale(3);
        let radius = scale(8);
        RoundRect(
            hdc,
            r.left + inset,
            r.top + scale(1),
            r.right - inset,
            r.bottom - scale(1),
            radius,
            radius,
        );
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(brush);
        DeleteObject(pen);
    }

    // Win 11 Explorer folder: deep-amber back panel with its tab, the
    // lighter front panel clipped over it, then the tab's lower half pulled
    // back on top so the front gets Explorer's notched top-left corner.
    // Colours are sampled from the system SIID_FOLDER icon.
    let mid = r.top + (r.bottom - r.top) / 2;
    let icon_size = scale(24);
    let ix = r.left + scale(9);
    let iy = mid - icon_size / 2;
    // The pen is suppressed so the geometry stays exact — a 1 px outline at
    // this size makes the glyph look like a blob.
    let null_pen = GetStockObject(NULL_PEN);
    let old_pen = SelectObject(hdc, null_pen);

    let back = CreateSolidBrush(C_FOLDER_BACK);
    let old_brush = SelectObject(hdc, back);
    RoundRect(
        hdc,
        ix + scale(1),
        iy + scale(4),
        ix + scale(22),
        iy + scale(19),
        scale(2),
        scale(2),
    );
    SelectObject(hdc, old_brush);
    DeleteObject(back);

    let front = CreateSolidBrush(C_FOLDER_FRONT);
    let old_brush = SelectObject(hdc, front);
    RoundRect(
        hdc,
        ix + scale(1),
        iy + scale(6),
        ix + scale(22),
        iy + scale(17),
        scale(2),
        scale(2),
    );
    SelectObject(hdc, old_brush);
    DeleteObject(front);

    let tab = CreateSolidBrush(C_FOLDER_BACK);
    let old_brush = SelectObject(hdc, tab);
    RoundRect(
        hdc,
        ix + scale(1),
        iy + scale(3),
        ix + scale(9),
        iy + scale(7),
        scale(2),
        scale(2),
    );
    // Square off the tab's bottom so it reads as the back panel showing
    // through, not as a separate chip.
    let notch = RECT {
        left: ix + scale(1),
        top: iy + scale(5),
        right: ix + scale(9),
        bottom: iy + scale(7),
    };
    FillRect(hdc, &notch, tab);
    SelectObject(hdc, old_brush);
    DeleteObject(tab);

    SelectObject(hdc, old_pen);

    let mut buf = [0u16; 512];
    let len = SendMessageW(
        dis.hwnd_item,
        LB_GETTEXT,
        dis.item_id as usize,
        buf.as_mut_ptr() as isize,
    );
    if len <= 0 {
        return;
    }

    SetBkMode(hdc, TRANSPARENT);
    let font = FONT_BODY.load(Ordering::SeqCst);
    let old_font = if font != 0 {
        SelectObject(hdc, font)
    } else {
        0
    };
    SetTextColor(hdc, C_TEXT);
    let mut rc = RECT {
        left: r.left + scale(42),
        top: r.top,
        right: r.right - scale(10),
        bottom: r.bottom,
    };
    DrawTextW(
        hdc,
        buf.as_ptr(),
        len as i32,
        &mut rc,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    if old_font != 0 {
        SelectObject(hdc, old_font);
    }
}

unsafe fn run_window(cfg: crate::config::AppConfig) {
    init_dpi_awareness();
    let dpi = GetDpiForSystem();
    DPI.store(if dpi >= 96 { dpi } else { 96 }, Ordering::Relaxed);

    // Surface brushes: the page background and the white card/header surface.
    BRUSH_WHITE.store(CreateSolidBrush(C_WHITE), Ordering::SeqCst);
    BRUSH_BODY.store(CreateSolidBrush(C_BODY), Ordering::SeqCst);

    let class_name = to_wide("StreamToPlayerMediaLibrary");
    let h_instance = GetModuleHandleW(std::ptr::null());

    let wnd_class = WNDCLASSEXW {
        cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfn_wnd_proc: media_library_window_proc,
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance,
        h_icon: 0,
        h_cursor: LoadCursorW(0, IDC_ARROW),
        h_br_background: BRUSH_BODY.load(Ordering::SeqCst),
        lpsz_menu_name: std::ptr::null(),
        lpsz_class_name: class_name.as_ptr(),
        h_icon_sm: 0,
    };
    RegisterClassExW(&wnd_class);

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE;

    // The caller asks for a *client* area; AdjustWindowRectEx adds the frame.
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: scale(CLIENT_W),
        bottom: scale(CLIENT_H),
    };
    AdjustWindowRectEx(&mut rect, style, 0, 0);
    let win_w = rect.right - rect.left;
    let win_h = rect.bottom - rect.top;

    let screen_w = GetSystemMetrics(SM_CXSCREEN);
    let screen_h = GetSystemMetrics(SM_CYSCREEN);
    let x = ((screen_w - win_w) / 2).max(0);
    let y = ((screen_h - win_h) / 2).max(0);

    let title = to_wide("Stream to Player - Media library");
    let hwnd = CreateWindowExW(
        WS_EX_COMPOSITED,
        class_name.as_ptr(),
        title.as_ptr(),
        style,
        x,
        y,
        win_w,
        win_h,
        0,
        0,
        h_instance,
        std::ptr::null_mut(),
    );
    if hwnd == 0 {
        WINDOW_OPEN.store(false, Ordering::SeqCst);
        return;
    }
    WINDOW_HWND.store(hwnd, Ordering::SeqCst);

    apply_window_chrome(hwnd);

    let font_heading = make_font(10, true);
    let font = make_font(9, false);
    let font_semibold = make_font(9, true);
    let font_small = make_font(8, false);

    FONT_HEADING.store(font_heading, Ordering::SeqCst);
    FONT_BODY.store(font, Ordering::SeqCst);
    FONT_SMALL.store(font_small, Ordering::SeqCst);

    BRUSH_PILL_ON.store(CreateSolidBrush(C_OK_SOFT), Ordering::SeqCst);
    BRUSH_PILL_OFF.store(CreateSolidBrush(C_OFF_SOFT), Ordering::SeqCst);
    BRUSH_SELECTED.store(CreateSolidBrush(C_SELECTED), Ordering::SeqCst);

    let s = scale;

    // ── Media library card ────────────────────────────────────────────────
    control(hwnd, "STATIC", "Media library", ID_SEC_MEDIA,
        s(MEDIA_IN_X), s(MEDIA_Y + 16), s(200), s(20), SS_LEFT, font_heading);
    control(hwnd, "STATIC", "Folders shared over DLNA.", ID_HINT_MEDIA,
        s(MEDIA_IN_X), s(MEDIA_Y + 36), s(320), s(18), SS_LEFT, font_small);

    // Live server state is painted as a pill in WM_PAINT.
    let online = media_server_running();
    MEDIA_SERVER_ONLINE.store(online, Ordering::SeqCst);

    let mut list_style = LBS_NOTIFY | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED;
    if cfg.media_folders.len() as i32 > MEDIA_VISIBLE_ROWS {
        list_style |= WS_VSCROLL;
    }
    let (list_frame_h, btn_top) = media_geometry();
    MEDIA_LIST_FRAME_H.store(list_frame_h, Ordering::SeqCst);

    let listbox = control(hwnd, "LISTBOX", "", ID_MEDIA_FOLDERS,
        s(MEDIA_IN_X + 8), s(MEDIA_LIST_Y + 8), s(MEDIA_IN_W - 16), s(list_frame_h - 16),
        list_style, font);
    SendMessageW(listbox, LB_SETITEMHEIGHT, 0, s(MEDIA_ROW_H) as isize);

    // Shown instead of the (empty) listbox until at least one folder is added.
    let empty_hint = control(hwnd, "STATIC", "No folders yet — add one below",
        ID_MEDIA_EMPTY,
        s(MEDIA_IN_X + 8), s(MEDIA_LIST_Y + (list_frame_h - 40) / 2),
        s(MEDIA_IN_W - 16), s(40),
        SS_CENTER | SS_CENTERIMAGE, font_small);

    let add_btn = button(hwnd, "Add folder", ID_ADD_FOLDER,
        s(MEDIA_IN_X), s(btn_top), s(136), s(MEDIA_BTN_H), font);
    let remove_btn = button(hwnd, "Remove", ID_REMOVE_FOLDER,
        s(MEDIA_IN_X + 144), s(btn_top), s(136), s(MEDIA_BTN_H), font);
    MEDIA_ADD_HWND.store(add_btn, Ordering::SeqCst);
    MEDIA_REMOVE_HWND.store(remove_btn, Ordering::SeqCst);

    for folder in &cfg.media_folders {
        SendMessageW(listbox, LB_ADDSTRING, 0, to_wide_null(folder).as_ptr() as isize);
    }
    MEDIA_LIST_HWND.store(listbox, Ordering::SeqCst);
    MEDIA_EMPTY_HWND.store(empty_hint, Ordering::SeqCst);
    refresh_media_empty();
    EnableWindow(remove_btn, 0);

    // ── Footer: hint + dismiss ────────────────────────────────────────────
    // Folder changes are written to the config immediately, so there is
    // nothing to save; the only footer action is closing the dialog.
    control(hwnd, "STATIC", "Changes apply immediately.", ID_STATUS,
        s(PAGE_PAD), s(BTN_Y + 10), s(330), s(20), SS_LEFTNOWORDWRAP | SS_ENDELLIPSIS, font_small);
    button(hwnd, "Close", ID_CLOSE, s(612), s(BTN_Y), s(128), s(BTN_H), font_semibold);

    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    SetForegroundWindow(hwnd);

    // Keep the "Server online/offline" pill honest while the window is open.
    // A loopback connect on the UI thread can miss its deadline while the
    // machine is busy and paint a false "offline", so the probe runs on a
    // helper thread and reports back through WM_APP_SERVER_STATE.
    {
        let watch_hwnd = hwnd;
        std::thread::spawn(move || {
            while WINDOW_OPEN.load(Ordering::SeqCst) && unsafe { IsWindow(watch_hwnd) } != 0 {
                let online = media_server_running();
                unsafe {
                    PostMessageW(watch_hwnd, WM_APP_SERVER_STATE, online as usize, 0);
                }
                // Poll roughly every two seconds, but stop promptly on close.
                for _ in 0..20 {
                    if !WINDOW_OPEN.load(Ordering::SeqCst)
                        || unsafe { IsWindow(watch_hwnd) } == 0
                    {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
    }

    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, 0, 0, 0) > 0 {
        // Tab navigation, Enter → default button, Esc → cancel.
        if IsDialogMessageW(hwnd, &mut msg) != 0 {
            continue;
        }
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe extern "system" fn media_library_window_proc(
    hwnd: isize,
    msg: u32,
    w_param: usize,
    l_param: isize,
) -> isize {
    match msg {
        WM_ERASEBKGND => {
            // Returning 1 (no background erase) prevents flicker on repaint.
            1
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);

            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);

            // Page background. The window caption already carries the app name,
            // so the old in-window branded header is gone.
            FillRect(hdc, &rc, BRUSH_BODY.load(Ordering::SeqCst));
            SetBkMode(hdc, TRANSPARENT);

            // Card.
            card(
                hdc,
                scale(PAGE_PAD),
                scale(MEDIA_Y),
                scale(PAGE_PAD + CARD_W),
                scale(MEDIA_Y + MEDIA_H),
                14,
                C_CARD,
                C_BORDER,
            );

            // Frame behind the media-folder listbox (the control itself is white).
            let list_frame_h = MEDIA_LIST_FRAME_H.load(Ordering::SeqCst);
            card(
                hdc,
                scale(MEDIA_IN_X),
                scale(MEDIA_LIST_Y),
                scale(MEDIA_IN_X + MEDIA_IN_W),
                scale(MEDIA_LIST_Y + list_frame_h),
                10,
                C_WHITE,
                C_BTN_BORDER,
            );

            // Server state pill.
            let online = MEDIA_SERVER_ONLINE.load(Ordering::SeqCst);
            let (pill_fill, pill_border, dot, label) = if online {
                (C_OK_SOFT, C_OK_BORDER, C_OK, "Server online")
            } else {
                (C_OFF_SOFT, C_BTN_BORDER, C_MUTED, "Server offline")
            };
            let pill_w = scale(108);
            let pill_h = scale(24);
            let pill_x = scale(PAGE_PAD + CARD_W - CARD_PAD) - pill_w;
            let pill_y = scale(MEDIA_Y + 14);
            card(
                hdc,
                pill_x,
                pill_y,
                pill_x + pill_w,
                pill_y + pill_h,
                12,
                pill_fill,
                pill_border,
            );
            let dot_brush = CreateSolidBrush(dot);
            let dot_pen = CreatePen(PS_SOLID, 1, dot);
            let old_brush = SelectObject(hdc, dot_brush);
            let old_pen = SelectObject(hdc, dot_pen);
            let dot_size = scale(6);
            let dot_x = pill_x + scale(12);
            let dot_y = pill_y + pill_h / 2 - dot_size / 2;
            Ellipse(hdc, dot_x, dot_y, dot_x + dot_size, dot_y + dot_size);
            SelectObject(hdc, old_brush);
            SelectObject(hdc, old_pen);
            DeleteObject(dot_brush);
            DeleteObject(dot_pen);

            SetBkMode(hdc, TRANSPARENT);
            let pill_font = FONT_SMALL.load(Ordering::SeqCst);
            let old_pill_font = if pill_font != 0 {
                SelectObject(hdc, pill_font)
            } else {
                0
            };
            SetTextColor(hdc, if online { C_OK } else { C_MUTED });
            let label_w = to_wide(label);
            let mut label_rc = RECT {
                left: pill_x + scale(24),
                top: pill_y,
                right: pill_x + pill_w - scale(8),
                bottom: pill_y + pill_h,
            };
            DrawTextW(
                hdc,
                label_w.as_ptr(),
                -1,
                &mut label_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            if old_pill_font != 0 {
                SelectObject(hdc, old_pill_font);
            }

            // Footer rule.
            hline(
                hdc,
                scale(PAGE_PAD),
                rc.right - scale(PAGE_PAD),
                scale(FOOTER_LINE_Y),
                C_BORDER,
            );

            EndPaint(hwnd, &ps);
            0
        }
        WM_DRAWITEM => {
            let dis = &*(l_param as *const DRAWITEMSTRUCT);
            if dis.ctl_type == ODT_LISTBOX && dis.ctl_id as i32 == ID_MEDIA_FOLDERS {
                draw_folder_row(dis);
            } else {
                draw_button(dis);
            }
            1
        }
        WM_MEASUREITEM => {
            let mis = &mut *(l_param as *mut MEASUREITEMSTRUCT);
            if mis.ctl_id as i32 == ID_MEDIA_FOLDERS {
                mis.item_height = scale(MEDIA_ROW_H) as u32;
                return 1;
            }
            0
        }
        WM_APP_SERVER_STATE => {
            let online = w_param != 0;
            let was = MEDIA_SERVER_ONLINE.swap(online, Ordering::SeqCst);
            if was != online {
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_COMMAND => {
            let id = (w_param & 0xFFFF) as i32;
            let code = (w_param >> 16) as u32;

            // Remove is only meaningful with a folder selected.
            if id == ID_MEDIA_FOLDERS && code == LBN_SELCHANGE {
                let sel = SendMessageW(GetDlgItem(hwnd, ID_MEDIA_FOLDERS), LB_GETCURSEL, 0, 0);
                EnableWindow(GetDlgItem(hwnd, ID_REMOVE_FOLDER), if sel >= 0 { 1 } else { 0 });
                return 0;
            }

            match id {
                ID_CLOSE | IDOK | IDCANCEL => {
                    DestroyWindow(hwnd);
                }
                ID_ADD_FOLDER => {
                    // Open folder selection dialog
                    let cfg_copy = {
                        let cfg = LIBRARY_CFG.lock().unwrap_or_else(|e| e.into_inner());
                        cfg.as_ref().map(|c| block_on(c.get())).unwrap_or_default()
                    };
                    
                    let mut buffer = [0u16; 260];
                    let title = to_wide_null("Select a folder with videos/audio");
                    let mut bi = BROWSEINFOW {
                        hwnd: hwnd,
                        pidlRoot: std::ptr::null(),
                        pszDisplayName: buffer.as_mut_ptr(),
                        lpszTitle: title.as_ptr(),
                        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
                        lpfn: None,
                        lParam: 0,
                        iImage: 0,
                    };
                    let pidl = SHBrowseForFolderW(&mut bi);
                    if !pidl.is_null() {
                        let path = SHGetPathFromIDListW(pidl, buffer.as_mut_ptr());
                        if path != 0 {
                            let folder_path = String::from_utf16_lossy(&buffer[..buffer.iter().position(|&c| c == 0).unwrap_or(260)]);
                            let list_box = GetDlgItem(hwnd, ID_MEDIA_FOLDERS);
                            // Add to listbox
                            SendMessageW(list_box, LB_ADDSTRING, 0, to_wide_null(&folder_path).as_ptr() as isize);
                            // Add to config
                            let cfg = LIBRARY_CFG.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(cfg) = &*cfg {
                                let mut updated_folders = cfg_copy.media_folders.clone();
                                updated_folders.push(folder_path.clone());
                                block_on(cfg.update(|c| {
                                    c.media_folders = updated_folders.clone();
                                })).unwrap_or(());
                            }
                            refresh_media_empty();
                            layout_media_area(hwnd);
                        }
                        CoTaskMemFree(pidl as *const _);
                    }
                }
                ID_REMOVE_FOLDER => {
                    let list_box = GetDlgItem(hwnd, ID_MEDIA_FOLDERS);
                    let selected = SendMessageW(list_box, LB_GETCURSEL, 0, 0);
                    if selected >= 0 {
                        // Remove from listbox
                        SendMessageW(list_box, LB_DELETESTRING, selected as usize, 0);
                        // Remove from config
                        let cfg = LIBRARY_CFG.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(cfg) = &*cfg {
                            let cfg_copy = block_on(cfg.get());
                            if selected < cfg_copy.media_folders.len() as isize {
                                let mut updated_folders = cfg_copy.media_folders.clone();
                                updated_folders.remove(selected as usize);
                                block_on(cfg.update(|c| {
                                    c.media_folders = updated_folders.clone();
                                })).unwrap_or(());
                            }
                        }
                    }
                    // Deleting clears the selection; Remove has nothing to act on.
                    let remaining = SendMessageW(list_box, LB_GETCURSEL, 0, 0);
                    EnableWindow(
                        GetDlgItem(hwnd, ID_REMOVE_FOLDER),
                        if remaining >= 0 { 1 } else { 0 },
                    );
                    refresh_media_empty();
                    layout_media_area(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CTLCOLORLISTBOX => {
            let hdc = w_param as isize;
            SetBkMode(hdc, TRANSPARENT);
            SetBkColor(hdc, C_WHITE);
            BRUSH_WHITE.load(Ordering::SeqCst)
        }
        WM_CTLCOLORSTATIC => {
            // wParam = HDC of the control, lParam = control HWND.
            let hdc = w_param as isize;
            let id = GetDlgCtrlID(l_param);
            SetBkMode(hdc, TRANSPARENT);
            match id {
                ID_HINT_MEDIA | ID_MEDIA_EMPTY | ID_STATUS => {
                    SetTextColor(hdc, C_MUTED)
                }
                ID_SEC_MEDIA => SetTextColor(hdc, C_TEXT),
                _ => SetTextColor(hdc, C_LABEL),
            };
            // Status sits on the page background; everything else sits on white.
            if id == ID_STATUS {
                BRUSH_BODY.load(Ordering::SeqCst)
            } else {
                BRUSH_WHITE.load(Ordering::SeqCst)
            }
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            WINDOW_HWND.store(0, Ordering::SeqCst);
            WINDOW_OPEN.store(false, Ordering::SeqCst);
            MEDIA_LIST_HWND.store(0, Ordering::SeqCst);
            MEDIA_EMPTY_HWND.store(0, Ordering::SeqCst);
            MEDIA_ADD_HWND.store(0, Ordering::SeqCst);
            MEDIA_REMOVE_HWND.store(0, Ordering::SeqCst);
            FONT_HEADING.store(0, Ordering::SeqCst);
            FONT_BODY.store(0, Ordering::SeqCst);
            FONT_SMALL.store(0, Ordering::SeqCst);
            *LIBRARY_CFG.lock().unwrap_or_else(|e| e.into_inner()) = None;
            for icon in WINDOW_ICONS.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
                DestroyIcon(icon);
            }
            for font in FONTS.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
                DeleteObject(font);
            }
            for brush in [
                BRUSH_WHITE.swap(0, Ordering::SeqCst),
                BRUSH_BODY.swap(0, Ordering::SeqCst),
                BRUSH_PILL_ON.swap(0, Ordering::SeqCst),
                BRUSH_PILL_OFF.swap(0, Ordering::SeqCst),
                BRUSH_SELECTED.swap(0, Ordering::SeqCst),
            ] {
                if brush != 0 {
                    DeleteObject(brush);
                }
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}


