//! Native Windows Settings Window
//!
//! Educational notes:
//! - The Python build used Tkinter. This Rust build is a single self-contained
//!   EXE, so the same form is drawn with native Win32 controls
//!   (STATIC / EDIT / BUTTON) instead of shipping a GUI toolkit.
//! - Layout is authored in 96-DPI logical units and scaled by the monitor DPI,
//!   so nothing gets clipped on 125 % / 150 % displays.
//! - `AdjustWindowRectEx` converts the desired *client* area into the outer
//!   window size, which is what made the old fixed-size window hide buttons
//!   behind the title bar.
//! - The window chrome (header, cards, separator) is painted in `WM_PAINT`;
//!   native GROUPBOX controls cannot be themed and looked dated.
//! - Buttons are owner-drawn (`BS_OWNERDRAW` + `WM_DRAWITEM`) so they get
//!   rounded corners, an accent "Save" and hover feedback without pulling in a
//!   UI toolkit. `SetWindowSubclass` supplies the mouse-leave notification that
//!   plain buttons do not send.
//! - Composition follows the usual Windows dialog rules: secondary utilities
//!   on the left, dismiss + primary action on the right, primary right-most.
//! - `IsDialogMessageW` adds normal dialog behaviour: Tab moves between fields
//!   and Enter activates Save.
//! - "Find TV" runs SSDP discovery on a worker thread so the window stays
//!   responsive, then updates the fields and the status line.

use crate::config::{detect_lan_ip, ConfigManager};
use crate::dlna::DiscoveredDevice;
use std::ffi::OsStr;
use std::future::Future;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};

static WINDOW_OPEN: AtomicBool = AtomicBool::new(false);
static WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);
static DPI: AtomicU32 = AtomicU32::new(96);
static HOVER_ID: AtomicI32 = AtomicI32::new(0);
static FOCUS_ID: AtomicI32 = AtomicI32::new(0);
static SETTINGS_CFG: LazyLock<Mutex<Option<ConfigManager>>> = LazyLock::new(|| Mutex::new(None));
static FONTS: LazyLock<Mutex<Vec<isize>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static BRUSH_WHITE: AtomicIsize = AtomicIsize::new(0);
static BRUSH_BODY: AtomicIsize = AtomicIsize::new(0);
static KEEP_ALIVE_HWND: AtomicIsize = AtomicIsize::new(0);

const ID_IP: i32 = 100;
const ID_DLNA_HOST: i32 = 101;
const ID_DLNA_PORT: i32 = 102;
const ID_STATUS: i32 = 103;
const ID_DEVICE: i32 = 104;
const ID_HINT: i32 = 12;
const ID_SEC_NET: i32 = 13;
const ID_SEC_TV: i32 = 14;
const ID_SAVE: i32 = 200;
const ID_AUTO_IP: i32 = 201;
const ID_FIND_TV: i32 = 202;
const ID_REGISTER: i32 = 203;
const ID_AUTOSTART: i32 = 205;
const ID_KEEP_ALIVE: i32 = 210;

// TV Selection Window IDs
const ID_TV_LIST: i32 = 300;
const ID_TV_SELECT: i32 = 301;
const ID_TV_CANCEL: i32 = 302;

const IDOK: i32 = 1;
const IDCANCEL: i32 = 2;

const WS_OVERLAPPED: u32 = 0x00000000;
const WS_CAPTION: u32 = 0x00C00000;
const WS_SYSMENU: u32 = 0x00080000;
const WS_VISIBLE: u32 = 0x10000000;
const WS_CHILD: u32 = 0x40000000;
const WS_TABSTOP: u32 = 0x00010000;
const BS_OWNERDRAW: u32 = 0x0000000B;
const BS_AUTOCHECKBOX: u32 = 0x00000003;
const ES_AUTOHSCROLL: u32 = 0x0080;
const SS_LEFT: u32 = 0x00000000;

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_PAINT: u32 = 0x000F;
const WM_COMMAND: u32 = 0x0111;
const WM_DRAWITEM: u32 = 0x002B;
const WM_SETFONT: u32 = 0x0030;
const WM_GETFONT: u32 = 0x0031;
const WM_CTLCOLORSTATIC: u32 = 0x0138;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_ERASEBKGND: u32 = 0x0014;
const LB_ADDSTRING: u32 = 0x0180;
// Listbox styles
const LBS_NOTIFY: u32 = 0x0001;
const WS_VSCROLL: u32 = 0x00200000;
const WS_BORDER: u32 = 0x00800000;
const EM_SETSEL: u32 = 0x00B1;
const EM_SETMARGINS: u32 = 0x00D3;
const EC_LEFTMARGIN: usize = 0x0001;
const EC_RIGHTMARGIN: usize = 0x0002;
const EN_SETFOCUS: u32 = 0x0100;
const EN_KILLFOCUS: u32 = 0x0200;
const SW_SHOW: i32 = 5;
const SW_HIDE: i32 = 0;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const MB_ICONERROR: u32 = 0x00000010;
const MB_OK: u32 = 0x00000000;
const TRANSPARENT: i32 = 1;
const PS_SOLID: i32 = 0;
const NULL_BRUSH: i32 = 5;

const WS_EX_COMPOSITED: u32 = 0x02000000;

const ODT_BUTTON: u32 = 4;
const ODS_SELECTED: u32 = 0x0001;
const ODS_FOCUS: u32 = 0x0010;
const DT_CENTER: u32 = 0x00000001;
const DT_VCENTER: u32 = 0x00000004;
const DT_SINGLELINE: u32 = 0x00000020;
const TME_LEAVE: u32 = 0x00000002;

// ── Palette (COLORREF = 0x00BBGGRR) ────────────────────────────────────────
const C_WHITE: u32 = 0x00FFFFFF;
const C_BODY: u32 = 0x00F8F6F5; // #F5F6F8 — page background
const C_CARD: u32 = 0x00FFFFFF; // card / header surface
const C_BORDER: u32 = 0x00EBE7E5; // #E5E7EB — hairline border
const C_ACCENT: u32 = 0x00EB6F1F; // #1F6FEB
const C_ACCENT_HOVER: u32 = 0x00F6823B; // #3B82F6
const C_ACCENT_PRESS: u32 = 0x00CC5F1A; // #1A5FCC
const C_TEXT: u32 = 0x00241F1B; // #1B1F24
const C_LABEL: u32 = 0x00544B44; // #444B54
const C_MUTED: u32 = 0x008A8078; // #78808A
const C_BTN: u32 = 0x00FFFFFF;
const C_BTN_HOVER: u32 = 0x00F6F4F3; // #F3F4F6
const C_BTN_PRESS: u32 = 0x00EFEBE9; // #E9EBEF
const C_BTN_BORDER: u32 = 0x00DFD8D3; // #D3D8DF

// ── Layout (96-DPI logical units) ──────────────────────────────────────────
const CLIENT_W: i32 = 560;
const CLIENT_H: i32 = 360;
const CARD_X: i32 = 20;
const CARD_W: i32 = 520;
const CARD1_Y: i32 = 16;
const CARD1_H: i32 = 114;
const CARD2_Y: i32 = 142;
const CARD2_H: i32 = 130;
const LABEL_X: i32 = 36;
const FIELD_X: i32 = 176;
const FIELD_R: i32 = 524;
const BTN_Y: i32 = 316;
const BTN_H: i32 = 36;

/// Input boxes: (control id, x, y, width, height) in 96-DPI units.
/// The visible rounded frame is painted by the parent; the EDIT itself is a
/// borderless strip centred inside it, because a single-line EDIT always draws
/// its text at the very top of its own client area.
const FIELD_BOXES: [(i32, i32, i32, i32, i32); 3] = [
    (ID_IP, FIELD_X, CARD1_Y + 40, FIELD_R - FIELD_X, 28),
    (ID_DLNA_HOST, FIELD_X, CARD1_Y + 76, 170, 28),
    (ID_DLNA_PORT, 404, CARD1_Y + 76, FIELD_R - 404, 28),
];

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
struct TRACKMOUSEEVENT {
    cb_size: u32,
    dw_flags: u32,
    hwnd_track: isize,
    dw_hover_time: u32,
}

#[repr(C)]
struct TEXTMETRICW {
    tm_height: i32,
    tm_ascent: i32,
    tm_descent: i32,
    tm_internal_leading: i32,
    tm_external_leading: i32,
    tm_ave_char_width: i32,
    tm_max_char_width: i32,
    tm_weight: i32,
    tm_overhang: i32,
    tm_digitized_aspect_x: i32,
    tm_digitized_aspect_y: i32,
    tm_first_char: u16,
    tm_last_char: u16,
    tm_default_char: u16,
    tm_break_char: u16,
    tm_italic: u8,
    tm_underlined: u8,
    tm_struck_out: u8,
    tm_pitch_and_family: u8,
    tm_char_set: u8,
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
    fn SetWindowTextW(hWnd: isize, lpString: *const u16) -> i32;
    fn GetWindowTextW(hWnd: isize, lpString: *mut u16, nMaxCount: i32) -> i32;
    fn GetDlgItem(hDlg: isize, nIDDlgItem: i32) -> isize;
    fn GetDlgCtrlID(hWnd: isize) -> i32;
    fn GetSystemMetrics(nIndex: i32) -> i32;
    fn GetDpiForSystem() -> u32;
    fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    fn MessageBoxW(hWnd: isize, lpText: *const u16, lpCaption: *const u16, uType: u32) -> i32;
    fn GetModuleHandleW(lpModuleName: *const u16) -> isize;
    fn ShowWindow(hWnd: isize, nCmdShow: i32) -> i32;
    fn UpdateWindow(hWnd: isize) -> i32;
    fn SetForegroundWindow(hWnd: isize) -> i32;
    fn LoadCursorW(hInstance: isize, lpCursorName: *const u16) -> isize;
    fn AdjustWindowRectEx(lpRect: *mut RECT, dwStyle: u32, bMenu: i32, dwExStyle: u32) -> i32;
    fn SendMessageW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> isize;
    fn SetBkMode(hdc: isize, mode: i32) -> i32;
    fn SetTextColor(hdc: isize, color: u32) -> u32;
    fn BeginPaint(hWnd: isize, lpPaint: *mut PAINTSTRUCT) -> isize;
    fn EndPaint(hWnd: isize, lpPaint: *const PAINTSTRUCT) -> i32;
    fn GetClientRect(hWnd: isize, lpRect: *mut RECT) -> i32;
    fn InvalidateRect(hWnd: isize, lpRect: *const RECT, bErase: i32) -> i32;
    fn FillRect(hdc: isize, lprc: *const RECT, hbr: isize) -> i32;
    fn DrawTextW(hdc: isize, lpchText: *const u16, cchText: i32, lprc: *mut RECT, format: u32) -> i32;
    fn TrackMouseEvent(lpEventTrack: *mut TRACKMOUSEEVENT) -> i32;
    fn SetFocus(hWnd: isize) -> isize;
    fn GetWindowTextLengthW(hWnd: isize) -> i32;
    fn GetDC(hWnd: isize) -> isize;
    fn ReleaseDC(hWnd: isize, hdc: isize) -> i32;
    fn GetWindowRect(hWnd: isize, lpRect: *mut RECT) -> i32;
    fn GetParent(hWnd: isize) -> isize;
    fn SetWindowLongPtrW(hWnd: isize, nIndex: i32, dwNewLong: isize) -> isize;
    fn GetWindowLongPtrW(hWnd: isize, nIndex: i32) -> isize;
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
    fn GetStockObject(index: i32) -> isize;
    fn GetTextMetricsW(hdc: isize, lptm: *mut TEXTMETRICW) -> i32;
    fn DeleteObject(ho: isize) -> i32;
}

const IDC_ARROW: *const u16 = 32512 as *const u16;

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

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("settings runtime")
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
        FONTS.lock().unwrap().push(font);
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

/// Measures the pixel height of a font, used to size borderless EDIT strips.
unsafe fn text_height(font: isize) -> i32 {
    let dc = GetDC(0);
    if dc == 0 {
        return scale(16);
    }
    let old = SelectObject(dc, font);
    let mut tm: TEXTMETRICW = std::mem::zeroed();
    let ok = GetTextMetricsW(dc, &mut tm);
    SelectObject(dc, old);
    ReleaseDC(0, dc);
    if ok != 0 && tm.tm_height > 0 {
        tm.tm_height
    } else {
        scale(16)
    }
}

/// Creates an input field: a borderless EDIT strip, vertically centred, with
/// horizontal text margins. The rounded frame is painted by the parent.
unsafe fn field(
    parent: isize,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: isize,
    line_h: i32,
) -> isize {
    let edge = scale(1) + 1;
    let edit_h = line_h.max(scale(12));
    let edit_y = y + (h - edit_h) / 2;
    let edit = control(
        parent,
        "EDIT",
        "",
        id,
        x + edge,
        edit_y,
        w - 2 * edge,
        edit_h,
        WS_TABSTOP | ES_AUTOHSCROLL,
        font,
    );
    let pad = scale(9) as isize;
    let margins = pad | (pad << 16);
    SendMessageW(
        edit,
        EM_SETMARGINS,
        EC_LEFTMARGIN | EC_RIGHTMARGIN,
        margins,
    );
    edit
}

/// Creates a native auto-checkbox. Pass `visible=false` to hide it initially.
unsafe fn checkbox(
    parent: isize,
    text: &str,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: isize,
    visible: bool,
) -> isize {
    let style = if visible {
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX
    } else {
        WS_CHILD | WS_TABSTOP | BS_AUTOCHECKBOX
    };
    let hwnd = CreateWindowExW(
        0,
        to_wide("BUTTON").as_ptr(),
        to_wide(text).as_ptr(),
        style,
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

unsafe fn text_of(hwnd: isize) -> String {
    if hwnd == 0 {
        return String::new();
    }
    let mut buf = [0u16; 1024];
    let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    String::from_utf16_lossy(&buf[..len.max(0) as usize])
}

unsafe fn set_text(hwnd: isize, value: &str) {
    if hwnd != 0 {
        let wide = to_wide(value);
        SetWindowTextW(hwnd, wide.as_ptr());
    }
}

fn message_box(hwnd: isize, text: &str, caption: &str) {
    let text_w = to_wide(text);
    let caption_w = to_wide(caption);
    unsafe {
        MessageBoxW(hwnd, text_w.as_ptr(), caption_w.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

/// Opens (or focuses) the settings window on its own thread.
pub fn open_settings(cfg: ConfigManager) {
    if WINDOW_OPEN.load(Ordering::SeqCst) {
        // Already on screen — just bring it to the front.
        unsafe {
            SetForegroundWindow(WINDOW_HWND.load(Ordering::SeqCst));
        }
        return;
    }
    std::thread::spawn(move || run_settings_window(cfg));
}

/// Runs the settings window on the calling thread and blocks until it closes.
pub fn run_settings_window(cfg: ConfigManager) {
    if WINDOW_OPEN.swap(true, Ordering::SeqCst) {
        return;
    }
    *SETTINGS_CFG.lock().unwrap() = Some(cfg.clone());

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
    let primary = id == ID_SAVE;
    let pressed = dis.item_state & ODS_SELECTED != 0;
    let hover = HOVER_ID.load(Ordering::SeqCst) == id;

    let (fill, border, text) = if primary {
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
        (fill, C_BTN_BORDER, C_TEXT)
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

unsafe fn run_window(cfg: crate::config::AppConfig) {
    init_dpi_awareness();
    let dpi = GetDpiForSystem();
    DPI.store(if dpi >= 96 { dpi } else { 96 }, Ordering::Relaxed);

    // Surface brushes: the page background and the white card/header surface.
    BRUSH_WHITE.store(CreateSolidBrush(C_WHITE), Ordering::SeqCst);
    BRUSH_BODY.store(CreateSolidBrush(C_BODY), Ordering::SeqCst);

    let class_name = to_wide("StreamToPlayerSettings");
    let h_instance = GetModuleHandleW(std::ptr::null());

    let wnd_class = WNDCLASSEXW {
        cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfn_wnd_proc: settings_window_proc,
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

    let title = to_wide("Stream to Player");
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

    let font = make_font(9, false);
    let font_semibold = make_font(9, true);
    let font_small = make_font(8, false);

    let s = scale;
    let field_w = s(FIELD_R) - s(FIELD_X);
    let line_h = text_height(font);

    // ── Network card ──────────────────────────────────────────────────────
    control(hwnd, "STATIC", "Network", ID_SEC_NET,
        s(LABEL_X), s(CARD1_Y + 12), s(200), s(18), SS_LEFT, font_semibold);

    control(hwnd, "STATIC", "Computer IP", 0,
        s(LABEL_X), s(CARD1_Y + 44), s(132), s(22), SS_LEFT, font);
    let ip_edit = field(hwnd, ID_IP, s(FIELD_X), s(CARD1_Y + 40), field_w, s(28), font, line_h);

    control(hwnd, "STATIC", "DLNA IP", 0,
        s(LABEL_X), s(CARD1_Y + 80), s(132), s(22), SS_LEFT, font);
    let host_edit = field(hwnd, ID_DLNA_HOST, s(FIELD_X), s(CARD1_Y + 76), s(170), s(28), font, line_h);

    control(hwnd, "STATIC", "Port", 0,
        s(364), s(CARD1_Y + 80), s(36), s(22), SS_LEFT, font);
    let port_edit = field(hwnd, ID_DLNA_PORT, s(404), s(CARD1_Y + 76), s(FIELD_R - 404), s(28), font, line_h);

    // ── TV card ───────────────────────────────────────────────────────────
    control(hwnd, "STATIC", "TV", ID_SEC_TV,
        s(LABEL_X), s(CARD2_Y + 12), s(200), s(18), SS_LEFT, font_semibold);
    control(hwnd, "STATIC", "Device", 0,
        s(LABEL_X), s(CARD2_Y + 40), s(132), s(22), SS_LEFT, font);
    control(hwnd, "STATIC", "", ID_DEVICE,
        s(FIELD_X), s(CARD2_Y + 40), field_w, s(22), SS_LEFT, font);
    control(hwnd, "STATIC", "Find TV scans the local network for DLNA renderers.",
        ID_HINT, s(LABEL_X), s(CARD2_Y + 62), s(FIELD_R - LABEL_X), s(18), SS_LEFT, font_small);

    // Play-proxy mode checkboxes — hidden until a TV is configured, then shown.
    let tv_configured = !cfg.dlna_friendly_name.is_empty();
    let keep_alive_box = checkbox(
        hwnd,
        "Keep-alive playback (ping playlist every 15 s)",
        ID_KEEP_ALIVE,
        s(LABEL_X), s(CARD2_Y + 88), s(FIELD_R - LABEL_X), s(22),
        font, tv_configured,
    );
    KEEP_ALIVE_HWND.store(keep_alive_box, Ordering::SeqCst);
    // Set initial check state from config.
    let keep_alive = cfg.keep_alive_playback;
    SendMessageW(keep_alive_box, 0x00F1, if keep_alive { 1 } else { 0 }, 0); // BM_SETCHECK

    // ── Footer: status + actions ──────────────────────────────────────────
    control(hwnd, "STATIC", "", ID_STATUS,
        s(CARD_X), s(290), s(CARD_W), s(18), SS_LEFT, font_small);

    // Secondary utilities on the left, primary action on the right.
    let autostart_label = if crate::firefox::is_autostart_enabled() {
        "Startup: ON"
    } else {
        "Startup: OFF"
    };

    button(hwnd, "Auto IP", ID_AUTO_IP, s(CARD_X), s(BTN_Y), s(80), s(BTN_H), font);
    button(hwnd, "Find TV", ID_FIND_TV, s(CARD_X + 86), s(BTN_Y), s(80), s(BTN_H), font);
    button(hwnd, "Register", ID_REGISTER, s(CARD_X + 172), s(BTN_Y), s(80), s(BTN_H), font);
    button(hwnd, autostart_label, ID_AUTOSTART, s(CARD_X + 258), s(BTN_Y), s(96), s(BTN_H), font);
    button(hwnd, "Save", ID_SAVE, s(CARD_X + 456), s(BTN_Y), s(64), s(BTN_H), font_semibold);

    set_text(ip_edit, &cfg.computer_ip);
    set_text(host_edit, &cfg.dlna_host);
    set_text(
        port_edit,
        &cfg.dlna_port.map(|p| p.to_string()).unwrap_or_default(),
    );
    set_text(
        GetDlgItem(hwnd, ID_DEVICE),
        if cfg.dlna_friendly_name.is_empty() {
            "No TV configured yet"
        } else {
            &cfg.dlna_friendly_name
        },
    );

    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    SetForegroundWindow(hwnd);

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

unsafe extern "system" fn settings_window_proc(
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

            // Page background.
            FillRect(hdc, &rc, BRUSH_BODY.load(Ordering::SeqCst));

            // Cards.
            let left = scale(CARD_X);
            let right = scale(CARD_X + CARD_W);
            card(hdc, left, scale(CARD1_Y), right, scale(CARD1_Y + CARD1_H), 12, C_CARD, C_BORDER);
            card(hdc, left, scale(CARD2_Y), right, scale(CARD2_Y + CARD2_H), 12, C_CARD, C_BORDER);

            // Input frames (the EDIT strips themselves are borderless children).
            let focused = FOCUS_ID.load(Ordering::SeqCst);
            for (id, x, y, w, h) in FIELD_BOXES {
                let border = if focused == id { C_ACCENT } else { C_BTN_BORDER };
                card(
                    hdc,
                    scale(x),
                    scale(y),
                    scale(x + w),
                    scale(y + h),
                    6,
                    C_WHITE,
                    border,
                );
            }

            EndPaint(hwnd, &ps);
            0
        }
        WM_DRAWITEM => {
            draw_button(&*(l_param as *const DRAWITEMSTRUCT));
            1
        }
        WM_LBUTTONDOWN => {
            // Clicking the painted frame (outside the thin EDIT strip) should
            // still focus the field, like any normal input box.
            let px = (l_param as i32 & 0xFFFF) as i16 as i32;
            let py = ((l_param as i32 >> 16) & 0xFFFF) as i16 as i32;
            for (id, x, y, w, h) in FIELD_BOXES {
                if px >= scale(x)
                    && px <= scale(x + w)
                    && py >= scale(y)
                    && py <= scale(y + h)
                {
                    let edit = GetDlgItem(hwnd, id);
                    if edit != 0 {
                        SetFocus(edit);
                        let len = GetWindowTextLengthW(edit);
                        SendMessageW(edit, EM_SETSEL, len as usize, len as isize);
                    }
                    break;
                }
            }
            0
        }
        WM_COMMAND => {
            let id = (w_param & 0xFFFF) as i32;
            let code = (w_param >> 16) as u32;

            // Focus ring for the input frames.
            if code == EN_SETFOCUS {
                FOCUS_ID.store(id, Ordering::SeqCst);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }
            if code == EN_KILLFOCUS {
                if FOCUS_ID.load(Ordering::SeqCst) == id {
                    FOCUS_ID.store(0, Ordering::SeqCst);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                return 0;
            }

            match id {
                ID_SAVE | IDOK => save_settings(hwnd),
                ID_AUTO_IP => {
                    let ip = detect_lan_ip();
                    set_text(GetDlgItem(hwnd, ID_IP), &ip);
                    set_text(
                        GetDlgItem(hwnd, ID_STATUS),
                        &format!("IP detected: {}", ip),
                    );
                }
                ID_FIND_TV => find_tv(hwnd),
                ID_REGISTER => register(hwnd),
                ID_AUTOSTART => {
                    let enabled = crate::firefox::is_autostart_enabled();
                    match crate::firefox::set_autostart(!enabled) {
                        Ok(()) => {
                            let new_state = !enabled;
                            let btn_text = if new_state { "Startup: ON" } else { "Startup: OFF" };
                            set_text(GetDlgItem(hwnd, ID_AUTOSTART), btn_text);
                            let status = if new_state {
                                "Windows autostart enabled"
                            } else {
                                "Windows autostart disabled"
                            };
                            set_text(GetDlgItem(hwnd, ID_STATUS), status);
                        }
                        Err(e) => {
                            message_box(hwnd, &format!("Autostart error: {}", e), "Autostart Error");
                        }
                    }
                }
                IDCANCEL => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CTLCOLORSTATIC => {
            // wParam = HDC of the control, lParam = control HWND.
            let hdc = w_param as isize;
            let id = GetDlgCtrlID(l_param);
            SetBkMode(hdc, TRANSPARENT);
            match id {
                ID_HINT | ID_STATUS => SetTextColor(hdc, C_MUTED),
                ID_SEC_NET | ID_SEC_TV => SetTextColor(hdc, C_TEXT),
                _ => SetTextColor(hdc, C_LABEL),
            };
            // Status sits on the page background; everything else on a card.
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
            *SETTINGS_CFG.lock().unwrap() = None;
            for font in FONTS.lock().unwrap().drain(..) {
                DeleteObject(font);
            }
            for brush in [
                BRUSH_WHITE.swap(0, Ordering::SeqCst),
                BRUSH_BODY.swap(0, Ordering::SeqCst),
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

unsafe fn register(hwnd: isize) {
    match crate::firefox::register_native_host() {
        Ok(path) => {
            if let Some(cfg) = SETTINGS_CFG.lock().unwrap().clone() {
                let _ = block_on(cfg.update(|c| c.firefox_registered = true));
            }
            set_text(
                GetDlgItem(hwnd, ID_STATUS),
                &format!("Firefox registered: {}", path.display()),
            );
        }
        Err(e) => set_text(
            GetDlgItem(hwnd, ID_STATUS),
            &format!("Registration failed: {}", e),
        ),
    }
}

unsafe fn save_settings(hwnd: isize) {
    let ip = text_of(GetDlgItem(hwnd, ID_IP)).trim().to_string();
    let host = text_of(GetDlgItem(hwnd, ID_DLNA_HOST)).trim().to_string();
    let port_raw = text_of(GetDlgItem(hwnd, ID_DLNA_PORT)).trim().to_string();

    let port = if port_raw.is_empty() {
        None
    } else {
        match port_raw.parse::<u16>() {
            Ok(p) => Some(p),
            Err(_) => {
                message_box(hwnd, "Ports must be integers.", "Error");
                return;
            }
        }
    };

    let cfg = SETTINGS_CFG.lock().unwrap().clone();
    let Some(cfg) = cfg else {
        return;
    };
    let keep_alive = SendMessageW(KEEP_ALIVE_HWND.load(Ordering::SeqCst), 0x00F0, 0, 0) != 0; // BM_GETCHECK
    match block_on(cfg.update(|c| {
        c.computer_ip = ip;
        c.dlna_host = host;
        c.dlna_port = port;
        c.keep_alive_playback = keep_alive;
    })) {
        Ok(_) => {
            set_text(GetDlgItem(hwnd, ID_STATUS), "Saved");
            // Close window after successful save
            DestroyWindow(hwnd);
        }
        Err(e) => message_box(hwnd, &format!("Save error: {}", e), "Save error"),
    }
}

unsafe fn find_tv(hwnd: isize) {
    set_text(GetDlgItem(hwnd, ID_STATUS), "Searching for TV...");
    let cfg = SETTINGS_CFG.lock().unwrap().clone();
    let Some(cfg) = cfg else {
        return;
    };
    std::thread::spawn(move || {
        let devices = block_on(crate::dlna::discover_all_dlna(&cfg));
        match devices {
            Ok(devices) => {
                if devices.is_empty() {
                    let text = "No TV devices found";
                    let snapshot = block_on(cfg.get());
                    unsafe {
                        let hwnd = hwnd as isize;
                        set_text(GetDlgItem(hwnd, ID_STATUS), text);
                        set_text(GetDlgItem(hwnd, ID_IP), &snapshot.computer_ip);
                        set_text(GetDlgItem(hwnd, ID_DLNA_HOST), &snapshot.dlna_host);
                        set_text(
                            GetDlgItem(hwnd, ID_DLNA_PORT),
                            &snapshot.dlna_port.map(|p| p.to_string()).unwrap_or_default(),
                        );
                        set_text(
                            GetDlgItem(hwnd, ID_DEVICE),
                            if snapshot.dlna_friendly_name.is_empty() {
                                "No TV configured yet"
                            } else {
                                &snapshot.dlna_friendly_name
                            },
                        );
                    }
                } else if devices.len() == 1 {
                    // Single device found - apply it directly
                    let device = &devices[0];
                    let _ = block_on(cfg.update(|c| {
                        c.dlna_control_url = device.control_url.clone();
                        c.dlna_friendly_name = device.friendly_name.clone();
                        c.dlna_host = device.host.clone();
                        c.dlna_port = device.port;
                        c.dlna_last_discovered = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs_f64();
                    }));
                    let text = format!("Found: {}", device.friendly_name);
                    let snapshot = block_on(cfg.get());
                    unsafe {
                        let hwnd = hwnd as isize;
                        set_text(GetDlgItem(hwnd, ID_STATUS), &text);
                        set_text(GetDlgItem(hwnd, ID_IP), &snapshot.computer_ip);
                        set_text(GetDlgItem(hwnd, ID_DLNA_HOST), &snapshot.dlna_host);
                        set_text(
                            GetDlgItem(hwnd, ID_DLNA_PORT),
                            &snapshot.dlna_port.map(|p| p.to_string()).unwrap_or_default(),
                        );
                        set_text(
                            GetDlgItem(hwnd, ID_DEVICE),
                            if snapshot.dlna_friendly_name.is_empty() {
                                "No TV configured yet"
                            } else {
                                &snapshot.dlna_friendly_name
                            },
                        );
                    }
                } else {
                    // Multiple devices found - show selection window
                    let text = format!("Found {} TV devices", devices.len());
                    let snapshot = block_on(cfg.get());
                    unsafe {
                        let hwnd = hwnd as isize;
                        set_text(GetDlgItem(hwnd, ID_STATUS), &text);
                        set_text(GetDlgItem(hwnd, ID_IP), &snapshot.computer_ip);
                        set_text(GetDlgItem(hwnd, ID_DLNA_HOST), &snapshot.dlna_host);
                        set_text(
                            GetDlgItem(hwnd, ID_DLNA_PORT),
                            &snapshot.dlna_port.map(|p| p.to_string()).unwrap_or_default(),
                        );
                        set_text(
                            GetDlgItem(hwnd, ID_DEVICE),
                            if snapshot.dlna_friendly_name.is_empty() {
                                "No TV configured yet"
                            } else {
                                &snapshot.dlna_friendly_name
                            },
                        );
                        // Show TV selection window
                        show_tv_selection_window(hwnd, cfg.clone(), devices);
                    }
                }
            }
            Err(e) => {
                let text = format!("Error: {}", e);
                let snapshot = block_on(cfg.get());
                unsafe {
                    let hwnd = hwnd as isize;
                    set_text(GetDlgItem(hwnd, ID_STATUS), &text);
                    set_text(GetDlgItem(hwnd, ID_IP), &snapshot.computer_ip);
                    set_text(GetDlgItem(hwnd, ID_DLNA_HOST), &snapshot.dlna_host);
                    set_text(
                        GetDlgItem(hwnd, ID_DLNA_PORT),
                        &snapshot.dlna_port.map(|p| p.to_string()).unwrap_or_default(),
                    );
                    set_text(
                        GetDlgItem(hwnd, ID_DEVICE),
                        if snapshot.dlna_friendly_name.is_empty() {
                            "No TV configured yet"
                        } else {
                            &snapshot.dlna_friendly_name
                        },
                    );
                }
            }
        }

        // Show/hide play-proxy checkboxes based on whether a TV is configured.
        let snapshot = block_on(cfg.get());
        let show_boxes = !snapshot.dlna_friendly_name.is_empty();
        unsafe {
            let ka = KEEP_ALIVE_HWND.load(Ordering::SeqCst);
            if ka != 0 {
                ShowWindow(ka, if show_boxes { SW_SHOW } else { SW_HIDE });
            }
        }
    });
}

// TV Selection Window
unsafe fn show_tv_selection_window(parent_hwnd: isize, _cfg: ConfigManager, devices: Vec<DiscoveredDevice>) {
    init_dpi_awareness();
    let dpi = GetDpiForSystem();
    DPI.store(if dpi >= 96 { dpi } else { 96 }, Ordering::Relaxed);

    let class_name = to_wide("StreamToPlayerTVSelect");
    let h_instance = GetModuleHandleW(std::ptr::null());

    let wnd_class = WNDCLASSEXW {
        cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfn_wnd_proc: tv_selection_window_proc,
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

    const SEL_CLIENT_W: i32 = 500;
    const SEL_CLIENT_H: i32 = 400;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: scale(SEL_CLIENT_W),
        bottom: scale(SEL_CLIENT_H),
    };
    AdjustWindowRectEx(&mut rect, style, 0, 0);
    let win_w = rect.right - rect.left;
    let win_h = rect.bottom - rect.top;

    // Center on parent window
    let mut parent_rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetWindowRect(parent_hwnd, &mut parent_rect);
    let x = parent_rect.left + (parent_rect.right - parent_rect.left - win_w) / 2;
    let y = parent_rect.top + (parent_rect.bottom - parent_rect.top - win_h) / 2;

    let title = to_wide("Select TV Device");
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        style,
        x,
        y,
        win_w,
        win_h,
        parent_hwnd,
        0,
        h_instance,
        std::ptr::null_mut(),
    );
    if hwnd == 0 {
        return;
    }

    // Store devices in window user data
    let devices_box = Box::new(devices);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(devices_box) as isize);

    let font = make_font(9, false);
    let font_semibold = make_font(9, true);

    let s = scale;
    
    // List box for devices
    let list_box = control(
        hwnd, "LISTBOX", "", ID_TV_LIST,
        s(20), s(20), s(460), s(300),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_VSCROLL | WS_BORDER | LBS_NOTIFY,
        font,
    );

    // Add devices to list
    let devices_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Vec<DiscoveredDevice>;
    if !devices_ptr.is_null() {
        let devices = unsafe { &*devices_ptr };
        for (i, device) in devices.iter().enumerate() {
            let display = if device.friendly_name.is_empty() {
                format!("{} ({}:{})", device.location_url, device.host, device.port.unwrap_or(0))
            } else {
                format!("{} ({}:{})", device.friendly_name, device.host, device.port.unwrap_or(0))
            };
            let wide = to_wide(&display);
            SendMessageW(list_box, LB_ADDSTRING, i as usize, wide.as_ptr() as isize);
        }
    }

    // Buttons
    button(hwnd, "Select", ID_TV_SELECT, s(20), s(330), s(100), s(BTN_H), font_semibold);
    button(hwnd, "Cancel", ID_TV_CANCEL, s(380), s(330), s(100), s(BTN_H), font);

    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    SetForegroundWindow(hwnd);
}

const GWLP_USERDATA: i32 = -21;

// TV Selection Window Procedure
unsafe extern "system" fn tv_selection_window_proc(
    hwnd: isize,
    msg: u32,
    w_param: usize,
    l_param: isize,
) -> isize {
    match msg {
        WM_COMMAND => {
            let id = (w_param & 0xFFFF) as i32;
            let code = (w_param >> 16) as u32;

            match id {
                ID_TV_SELECT => {
                    if code == 0x0001 { // LBN_DBLCLK
                        // Double-click on list item - select it
                        select_tv_device(hwnd);
                    } else {
                        // Button clicked
                        select_tv_device(hwnd);
                    }
                }
                ID_TV_CANCEL | IDCANCEL => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            // Clean up devices vector
            let devices_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Vec<DiscoveredDevice>;
            if !devices_ptr.is_null() {
                let _ = Box::from_raw(devices_ptr);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

unsafe fn select_tv_device(hwnd: isize) {
    let list_box = GetDlgItem(hwnd, ID_TV_LIST);
    let sel = SendMessageW(list_box, 0x0188, 0, 0) as usize; // LB_GETCURSEL
    if sel == usize::MAX {
        return; // No selection
    }

    let devices_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Vec<DiscoveredDevice>;
    if devices_ptr.is_null() {
        return;
    }
    let devices = &*devices_ptr;
    if sel >= devices.len() {
        return;
    }

    let device = &devices[sel];
    
    // Get the config manager from the parent window
    if let Some(cfg) = SETTINGS_CFG.lock().unwrap().clone() {
        let _ = block_on(cfg.update(|c| {
            c.dlna_control_url = device.control_url.clone();
            c.dlna_friendly_name = device.friendly_name.clone();
            c.dlna_host = device.host.clone();
            c.dlna_port = device.port;
            c.dlna_last_discovered = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
        }));
        
        // Update parent window UI
        let parent_hwnd = GetParent(hwnd);
        if parent_hwnd != 0 {
            let snapshot = block_on(cfg.get());
            unsafe {
                set_text(GetDlgItem(parent_hwnd, ID_DEVICE), &snapshot.dlna_friendly_name);
                set_text(GetDlgItem(parent_hwnd, ID_STATUS), &format!("Selected: {}", device.friendly_name));
                set_text(GetDlgItem(parent_hwnd, ID_DLNA_HOST), &snapshot.dlna_host);
                set_text(
                    GetDlgItem(parent_hwnd, ID_DLNA_PORT),
                    &snapshot.dlna_port.map(|p| p.to_string()).unwrap_or_default(),
                );
            }
        }
    }

    DestroyWindow(hwnd);
}
