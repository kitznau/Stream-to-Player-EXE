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
static MEDIA_LIST_HWND: AtomicIsize = AtomicIsize::new(0);
static MEDIA_EMPTY_HWND: AtomicIsize = AtomicIsize::new(0);
static MEDIA_ADD_HWND: AtomicIsize = AtomicIsize::new(0);
static MEDIA_REMOVE_HWND: AtomicIsize = AtomicIsize::new(0);
/// Height of the painted list frame and of the whole media card, in logical
/// units. Both follow the folder count so the card never shows a mostly empty
/// box for a short list.
static MEDIA_LIST_FRAME_H: AtomicI32 = AtomicI32::new(256);
static MEDIA_CARD_H: AtomicI32 = AtomicI32::new(400);
static MEDIA_SERVER_ONLINE: AtomicBool = AtomicBool::new(false);
static TV_CONFIGURED: AtomicBool = AtomicBool::new(false);
static KEEP_ALIVE_ON: AtomicBool = AtomicBool::new(false);
static WINDOW_ICON_BIG: AtomicIsize = AtomicIsize::new(0);
/// Header-band icon, extracted at the exact size it is drawn at (see
/// `apply_window_chrome`) so it never gets bitmap-stretched.
static WINDOW_ICON_HEADER: AtomicIsize = AtomicIsize::new(0);
static FONT_TITLE: AtomicIsize = AtomicIsize::new(0);
static FONT_HEADING: AtomicIsize = AtomicIsize::new(0);
static FONT_BODY: AtomicIsize = AtomicIsize::new(0);
static FONT_SMALL: AtomicIsize = AtomicIsize::new(0);
static BRUSH_FIELD: AtomicIsize = AtomicIsize::new(0);
static BRUSH_PILL_ON: AtomicIsize = AtomicIsize::new(0);
static BRUSH_PILL_OFF: AtomicIsize = AtomicIsize::new(0);
static BRUSH_SELECTED: AtomicIsize = AtomicIsize::new(0);
static WINDOW_ICONS: LazyLock<Mutex<Vec<isize>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Ports the media server may listen on (first free in this range).
const MEDIA_PORTS: std::ops::RangeInclusive<u16> = 8200..=8209;

const ID_IP: i32 = 100;
const ID_DLNA_HOST: i32 = 101;
const ID_DLNA_PORT: i32 = 102;
const ID_STATUS: i32 = 103;
const ID_DEVICE: i32 = 104;
const ID_SEC_NET: i32 = 13;
const ID_SEC_TV: i32 = 14;
const ID_SEC_MEDIA: i32 = 15;
const ID_HINT_MEDIA: i32 = 16;
const ID_MEDIA_EMPTY: i32 = 18;
const ID_SAVE: i32 = 200;
const ID_AUTO_IP: i32 = 201;
const ID_FIND_TV: i32 = 202;
const ID_REGISTER: i32 = 203;
const ID_AUTOSTART: i32 = 205;
const ID_MEDIA_FOLDERS: i32 = 206;
const ID_ADD_FOLDER: i32 = 207;
const ID_REMOVE_FOLDER: i32 = 208;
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
const ES_AUTOHSCROLL: u32 = 0x0080;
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
const WM_TIMER: u32 = 0x0113;
const WM_DRAWITEM: u32 = 0x002B;
const WM_SETFONT: u32 = 0x0030;
const WM_GETFONT: u32 = 0x0031;
const WM_CTLCOLORSTATIC: u32 = 0x0138;
const WM_CTLCOLORLISTBOX: u32 = 0x0132;
const WM_CTLCOLOREDIT: u32 = 0x0133;
const WM_MEASUREITEM: u32 = 0x002C;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_KEYUP: u32 = 0x0101;
const WM_ERASEBKGND: u32 = 0x0014;
const LB_ADDSTRING: u32 = 0x0180;
const LB_GETTEXT: u32 = 0x0189;
const LB_SETCURSEL: u32 = 0x0186;
const LB_GETCURSEL: u32 = 0x0188;
const LB_SETITEMHEIGHT: u32 = 0x01A0;
const LB_SETTOPINDEX: u32 = 0x0197;
const LB_DELETESTRING: u32 = 0x0182;
const LB_GETCOUNT: u32 = 0x018B;
const LBN_DBLCLK: u32 = 0x0002;
const LBN_SELCHANGE: u32 = 0x0001;
// Listbox styles
const LBS_NOTIFY: u32 = 0x0001;
const LBS_OWNERDRAWFIXED: u32 = 0x0010;
const LBS_HASSTRINGS: u32 = 0x0040;
const LBS_NOINTEGRALHEIGHT: u32 = 0x0100;
const WS_VSCROLL: u32 = 0x00200000;
const WS_CLIPCHILDREN: u32 = 0x02000000;
const WS_POPUP: u32 = 0x80000000;
const WS_EX_DLGMODALFRAME: u32 = 0x00000001;
const BS_DEFPUSHBUTTON: u32 = 0x00000001;
const WM_APP_FOUND_TV: u32 = 0x8000 + 1;
/// `DM_GETDEFID` / `DC_HASDEFID`: lets `IsDialogMessageW` route Enter to the
/// default button even though this window is not a real dialog class.
const DM_GETDEFID: u32 = 0x0400;
const DC_HASDEFID: usize = 0x534B;
const EM_SETSEL: u32 = 0x00B1;
const EM_SETMARGINS: u32 = 0x00D3;
const EC_LEFTMARGIN: usize = 0x0001;
const EC_RIGHTMARGIN: usize = 0x0002;
const EN_SETFOCUS: u32 = 0x0100;
const EN_KILLFOCUS: u32 = 0x0200;
const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;
const SW_HIDE: i32 = 0;
const GWLP_USERDATA: i32 = -21;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const MB_ICONERROR: u32 = 0x00000010;
const MB_OK: u32 = 0x00000000;
const TRANSPARENT: i32 = 1;
const PS_SOLID: i32 = 0;
const NULL_BRUSH: i32 = 5;
const NULL_PEN: i32 = 8;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const HALFTONE: i32 = 4;
const SRCCOPY: u32 = 0x00CC0020;
/// Supersampling factor for the owner-drawn switch: GDI cannot antialias, so
/// the pill is rendered at this multiple and downscaled with HALFTONE.
const TOGGLE_SS: i32 = 4;

const WS_EX_COMPOSITED: u32 = 0x02000000;

const ODT_BUTTON: u32 = 4;
const ODT_LISTBOX: u32 = 2;
const ODS_SELECTED: u32 = 0x0001;
const ODS_DISABLED: u32 = 0x0004;
const ODS_FOCUS: u32 = 0x0010;
const DT_CENTER: u32 = 0x00000001;
const DT_LEFT: u32 = 0x00000000;
const DT_RIGHT: u32 = 0x00000002;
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
const C_FIELD: u32 = 0x00F8F7F7; // #F7F7F8 — input surface
const C_FIELD_BORDER: u32 = 0x00E9E7E7; // #E7E7E9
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
const C_TRACK_OFF: u32 = 0x00E1D5CB; // #CBD5E1 — switch track off
const C_DANGER: u32 = 0x002626DC; // #DC2626

// Win 11 Explorer folder, sampled from the system SIID_FOLDER icon.
const C_FOLDER_BACK: u32 = 0x001CB8F4; // #F4B81C — back panel + tab
const C_FOLDER_FRONT: u32 = 0x0072DAFF; // #FFDA72 — front panel

// ── Layout (96-DPI logical units) ──────────────────────────────────────────
// A branded header sits above a two-column dashboard: network + TV on the
// left, the shared-media library on the right. Contextual actions live inside
// their own card, so the footer only carries global state and the save action.
const CLIENT_W: i32 = 760;
const CLIENT_H: i32 = 584;

const HEADER_H: i32 = 76;
const PAGE_PAD: i32 = 24;

const LEFT_X: i32 = 24;
const LEFT_W: i32 = 392;
const RIGHT_X: i32 = 436;
const RIGHT_W: i32 = 300;

const NET_Y: i32 = 96;
const NET_H: i32 = 186;
const TV_Y: i32 = 298;
const TV_H: i32 = 188;
const MEDIA_Y: i32 = 96;

const CARD_PAD: i32 = 16;
const LEFT_IN_X: i32 = LEFT_X + CARD_PAD; // 40
const LEFT_IN_R: i32 = LEFT_X + LEFT_W - CARD_PAD; // 400
const RIGHT_IN_X: i32 = RIGHT_X + CARD_PAD; // 452
const RIGHT_IN_W: i32 = RIGHT_W - CARD_PAD * 2; // 268

const FOOTER_LINE_Y: i32 = 512;
const BTN_Y: i32 = 524;
const BTN_H: i32 = 40;
// Once Register is hidden, Startup slides here so the two remaining footer
// buttons stay an 8 px-tight, right-aligned cluster (Save starts at 608).
const AUTOSTART_REGISTERED_X: i32 = 468;

const MEDIA_LIST_Y: i32 = 160;
const MEDIA_ROW_H: i32 = 40;
const MEDIA_BTN_H: i32 = 36;

// TV picker (96-DPI logical units). The dialog mirrors the settings window:
// body-coloured page, white rounded card, two-line device rows. There is no
// separate title block — the window caption already says "Select TV" — and the
// height follows the number of renderers, capped with a scrollbar.
const TV_CLIENT_W: i32 = 480;
const TV_CARD_X: i32 = 16;
const TV_CARD_Y: i32 = 16;
const TV_CARD_W: i32 = 448;
const TV_CARD_PAD: i32 = 16;
const TV_LIST_X: i32 = TV_CARD_X + TV_CARD_PAD;
const TV_LIST_Y: i32 = TV_CARD_Y + TV_CARD_PAD;
const TV_LIST_W: i32 = TV_CARD_W - TV_CARD_PAD * 2;
const TV_ROW_H: i32 = 52;
const TV_MAX_ROWS: i32 = 5;
const TV_BTN_W: i32 = 96;
const TV_FOOTER_GAP: i32 = 12;

/// Card height for `rows` visible device rows: list plus equal inner padding.
fn tv_card_height(rows: i32) -> i32 {
    rows * TV_ROW_H + TV_CARD_PAD * 2
}

/// Input boxes: (control id, x, y, width, height) in 96-DPI units.
/// The visible rounded frame is painted by the parent; the EDIT itself is a
/// borderless strip centred inside it, because a single-line EDIT always draws
/// its text at the very top of its own client area.
const FIELD_BOXES: [(i32, i32, i32, i32, i32); 3] = [
    (ID_IP, 40, NET_Y + 76, 300, 32),
    (ID_DLNA_HOST, 40, NET_Y + 138, 210, 32),
    (ID_DLNA_PORT, 258, NET_Y + 138, 84, 32),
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
#[allow(non_snake_case)]
struct BITMAPINFOHEADER {
    biSize: u32,
    biWidth: i32,
    biHeight: i32,
    biPlanes: u16,
    biBitCount: u16,
    biCompression: u32,
    biSizeImage: u32,
    biXPelsPerMeter: i32,
    biYPelsPerMeter: i32,
    biClrUsed: u32,
    biClrImportant: u32,
}

#[repr(C)]
struct BITMAPINFO {
    bmi_header: BITMAPINFOHEADER,
    bmi_colors: [u32; 1],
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
    fn SetFocus(hWnd: isize) -> isize;
    fn GetFocus() -> isize;
    fn GetWindowTextLengthW(hWnd: isize) -> i32;
    fn GetDC(hWnd: isize) -> isize;
    fn ReleaseDC(hWnd: isize, hdc: isize) -> i32;
    fn GetWindowRect(hWnd: isize, lpRect: *mut RECT) -> i32;
    fn SetWindowLongPtrW(hWnd: isize, nIndex: i32, dwNewLong: isize) -> isize;
    fn GetWindowLongPtrW(hWnd: isize, nIndex: i32) -> isize;
    fn PostMessageW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> i32;
    fn EnableWindow(hWnd: isize, bEnable: i32) -> i32;
    fn IsWindow(hWnd: isize) -> i32;
    fn DestroyIcon(hIcon: isize) -> i32;
    /// Extracts an icon from a file at a specific pixel size; used for the
    /// header mark, which must not be scaled up from the 32 px system frame.
    fn PrivateExtractIconsW(
        lpszFile: *const u16,
        nIconIndex: u32,
        cxDesired: i32,
        cyDesired: i32,
        phicon: *mut isize,
        piconid: *mut u32,
        nIcons: u32,
        flags: u32,
    ) -> u32;
    fn DrawIconEx(
        hdc: isize,
        xLeft: i32,
        yTop: i32,
        hIcon: isize,
        cxWidth: i32,
        cyWidth: i32,
        istepIfAniCur: u32,
        hbrFlickerFreeDraw: isize,
        diFlags: u32,
    ) -> i32;
    fn SetTimer(
        hWnd: isize,
        nIDEvent: usize,
        uElapse: u32,
        lpTimerFunc: Option<unsafe extern "system" fn(isize, u32, usize, u32)>,
    ) -> usize;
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
    fn GetTextMetricsW(hdc: isize, lptm: *mut TEXTMETRICW) -> i32;
    fn DeleteObject(ho: isize) -> i32;
    fn CreateCompatibleDC(hdc: isize) -> isize;
    fn DeleteDC(hdc: isize) -> i32;
    fn CreateDIBSection(
        hdc: isize,
        pbmi: *const BITMAPINFO,
        usage: u32,
        ppv_bits: *mut *mut std::ffi::c_void,
        h_section: isize,
        offset: u32,
    ) -> isize;
    fn SetStretchBltMode(hdc: isize, mode: i32) -> i32;
    fn StretchBlt(
        hdc_dest: isize,
        x_dest: i32,
        y_dest: i32,
        w_dest: i32,
        h_dest: i32,
        hdc_src: isize,
        x_src: i32,
        y_src: i32,
        w_src: i32,
        h_src: i32,
        rop: u32,
    ) -> i32;
    fn SHBrowseForFolderW(bi: *mut BROWSEINFOW) -> *const u8;
    fn SHGetPathFromIDListW(pidl: *const u8, buffer: *mut u16) -> i32;
    fn CoTaskMemFree(ptr: *const u8);
}

#[link(name = "shell32")]
extern "system" {
    /// Extracts the icon embedded in the EXE by `build.rs` (via `winres`).
    fn ExtractIconExW(
        szFileName: *const u16,
        nIconIndex: i32,
        phiconLarge: *mut isize,
        phiconSmall: *mut isize,
        nIcons: u32,
    ) -> u32;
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
/// The settings window can run in its own short-lived process, so it cannot
/// read the server state directly; a loopback connect is a cheap, truthful
/// probe. Closed loopback ports fail immediately, so the 80 ms budget is only
/// paid on the port that is actually listening.
fn media_server_running() -> bool {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    MEDIA_PORTS.clone().any(|port| {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        TcpStream::connect_timeout(&addr, Duration::from_millis(80)).is_ok()
    })
}

/// Gives the window the taskbar/alt-tab icon and a caption that matches the
/// light card palette instead of the default system chrome.
unsafe fn apply_window_chrome(hwnd: isize) {
    if let Ok(exe) = std::env::current_exe() {
        let path = to_wide(&exe.to_string_lossy());
        let mut large = 0isize;
        let mut small = 0isize;
        if ExtractIconExW(path.as_ptr(), 0, &mut large, &mut small, 1) > 0 {
            if large != 0 {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG, large);
                WINDOW_ICON_BIG.store(large, Ordering::SeqCst);
                WINDOW_ICONS.lock().unwrap().push(large);
            }
            if small != 0 {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small);
                WINDOW_ICONS.lock().unwrap().push(small);
            }
        }

        // The header draws its mark at a fixed art-box size, so ask for the
        // icon at exactly that size. `ExtractIconExW` only hands back the
        // 32 px system frame, which looked blurry once blown up to 44+ px;
        // `PrivateExtractIconsW` picks the matching 48 px frame from the
        // multi-resolution icon instead, giving a 1:1 draw.
        let icon_size = scale(48);
        let mut header = 0isize;
        let mut icon_id = 0u32;
        if PrivateExtractIconsW(
            path.as_ptr(),
            0,
            icon_size,
            icon_size,
            &mut header,
            &mut icon_id,
            1,
            0,
        ) > 0
            && header != 0
        {
            WINDOW_ICON_HEADER.store(header, Ordering::SeqCst);
            WINDOW_ICONS.lock().unwrap().push(header);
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

/// Media-area geometry in logical units for a given folder count:
/// `(list frame height, action button top, whole card height)`.
///
/// The list shows one row per folder, capped at six, so the card hugs its
/// content instead of reserving space for a list that may never fill it.
fn media_geometry(folder_count: i32) -> (i32, i32, i32) {
    let rows = folder_count.clamp(1, 6);
    let list_frame_h = rows * MEDIA_ROW_H + 16;
    let btn_top = MEDIA_LIST_Y + list_frame_h + 16;
    let media_card_h = btn_top + MEDIA_BTN_H + 16 - MEDIA_Y;
    (list_frame_h, btn_top, media_card_h)
}

/// Re-fits the media card after a folder was added or removed, then repaints.
unsafe fn layout_media_area(hwnd: isize) {
    let list = MEDIA_LIST_HWND.load(Ordering::SeqCst);
    let count = if list != 0 {
        SendMessageW(list, LB_GETCOUNT, 0, 0).max(0) as i32
    } else {
        0
    };
    let (list_frame_h, btn_top, media_card_h) = media_geometry(count);
    MEDIA_LIST_FRAME_H.store(list_frame_h, Ordering::SeqCst);
    MEDIA_CARD_H.store(media_card_h, Ordering::SeqCst);

    // Past six folders the list needs a scrollbar; that is a style change, so
    // it only happens when the threshold is actually crossed.
    if list != 0 {
        let want = if count > 6 { WS_VSCROLL as isize } else { 0 };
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
            scale(RIGHT_IN_X + 8),
            scale(MEDIA_LIST_Y + 8),
            scale(RIGHT_IN_W - 16),
            scale((list_frame_h - 16).max(MEDIA_ROW_H)),
            SWP_NOZORDER,
        );
    }

    let empty = MEDIA_EMPTY_HWND.load(Ordering::SeqCst);
    if empty != 0 {
        SetWindowPos(
            empty,
            0,
            scale(RIGHT_IN_X + 8),
            scale(MEDIA_LIST_Y + (list_frame_h - 40) / 2),
            scale(RIGHT_IN_W - 16),
            scale(40),
            SWP_NOZORDER,
        );
    }

    for (handle, x) in [
        (MEDIA_ADD_HWND.load(Ordering::SeqCst), RIGHT_IN_X),
        (MEDIA_REMOVE_HWND.load(Ordering::SeqCst), RIGHT_IN_X + 138),
    ] {
        if handle != 0 {
            SetWindowPos(
                handle,
                0,
                scale(x),
                scale(btn_top),
                scale(130),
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

/// Same as [`button`] but marked as the default button, so Enter activates it
/// through `IsDialogMessageW` in the modal TV picker.
unsafe fn default_button(
    parent: isize,
    text: &str,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: isize,
) -> isize {
    let hwnd = control(
        parent,
        "BUTTON",
        text,
        id,
        x,
        y,
        w,
        h,
        WS_TABSTOP | BS_OWNERDRAW | BS_DEFPUSHBUTTON,
        font,
    );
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
        WM_LBUTTONUP => {
            if GetDlgCtrlID(hwnd) == ID_KEEP_ALIVE {
                let now = !KEEP_ALIVE_ON.load(Ordering::SeqCst);
                KEEP_ALIVE_ON.store(now, Ordering::SeqCst);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
        }
        WM_KEYUP => {
            if GetDlgCtrlID(hwnd) == ID_KEEP_ALIVE && w_param == 0x20 {
                let now = !KEEP_ALIVE_ON.load(Ordering::SeqCst);
                KEEP_ALIVE_ON.store(now, Ordering::SeqCst);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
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

/// Reads the current text of a control.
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
    // A `--settings` process (browser launch, shortcut, deploy script) can own
    // the window while the tray lives in another process. Focus that window
    // instead of opening a duplicate copy.
    unsafe {
        let class = to_wide("StreamToPlayerSettings");
        let existing = FindWindowW(class.as_ptr(), std::ptr::null());
        if existing != 0 {
            ShowWindow(existing, SW_RESTORE);
            SetForegroundWindow(existing);
            return;
        }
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
    crate::dlna::seed_device_cache(&snapshot);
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
    if id == ID_KEEP_ALIVE {
        draw_toggle(dis);
        return;
    }
    let primary = id == ID_SAVE || id == ID_TV_SELECT;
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

/// Paints the pill and knob directly into `hdc` (no antialiasing).
///
/// Only used as a fallback when the supersampling surface cannot be created.
unsafe fn draw_toggle_direct(
    hdc: isize,
    r: &RECT,
    track: u32,
    knob_color: u32,
    margin: i32,
    on: bool,
) {
    let height = r.bottom - r.top;
    let radius = height.max(1);
    let brush = CreateSolidBrush(track);
    let pen = CreatePen(PS_SOLID, 1, track);
    let old_brush = SelectObject(hdc, brush);
    let old_pen = SelectObject(hdc, pen);
    RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    DeleteObject(brush);
    DeleteObject(pen);

    let d = height - margin * 2;
    if d > 0 {
        let kx = if on { r.right - margin - d } else { r.left + margin };
        let ky = r.top + margin;
        let knob = CreateSolidBrush(knob_color);
        let pen = CreatePen(PS_SOLID, 1, knob_color);
        let old_brush = SelectObject(hdc, knob);
        let old_pen = SelectObject(hdc, pen);
        Ellipse(hdc, kx, ky, kx + d, ky + d);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(knob);
        DeleteObject(pen);
    }
}

/// Custom on/off switch drawn in the place of the old checkbox.
unsafe fn draw_toggle(dis: &DRAWITEMSTRUCT) {
    let hdc = dis.hdc;
    let r = &dis.rc_item;
    let on = KEEP_ALIVE_ON.load(Ordering::SeqCst);
    let enabled = dis.item_state & ODS_DISABLED == 0;

    let w = r.right - r.left;
    let h = r.bottom - r.top;
    if w <= 0 || h <= 0 {
        return;
    }

    let track = if !enabled {
        C_OFF_SOFT
    } else if on {
        C_ACCENT
    } else {
        C_TRACK_OFF
    };
    let knob_color = if enabled { C_WHITE } else { C_BTN_BORDER };
    let margin = scale(3);

    // GDI's RoundRect/Ellipse produce hard, staircase edges at the 24 px
    // control size. Render the switch into a 4x top-down DIB and downscale it
    // with HALFTONE so the pill and the knob get proper antialiasing.
    let ss = TOGGLE_SS;
    let sw = w * ss;
    let sh = h * ss;
    let bmi = BITMAPINFO {
        bmi_header: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: sw,
            biHeight: -sh, // top-down: row 0 is the top of the surface
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmi_colors: [0],
    };

    let mem = CreateCompatibleDC(hdc);
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let dib = if mem != 0 {
        CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0)
    } else {
        0
    };

    if mem == 0 || dib == 0 {
        if mem != 0 {
            DeleteDC(mem);
        }
        draw_toggle_direct(hdc, r, track, knob_color, margin, on);
        return;
    }

    let old_bitmap = SelectObject(mem, dib);

    // The owner-draw button never gets a system face, so the whole surface is
    // primed with the card colour; that also gives the downscale clean pixels
    // around the rounded ends.
    let area = RECT {
        left: 0,
        top: 0,
        right: sw,
        bottom: sh,
    };
    let backdrop = CreateSolidBrush(C_CARD);
    FillRect(mem, &area, backdrop);
    DeleteObject(backdrop);

    let null_pen = GetStockObject(NULL_PEN);

    // A true pill: the corner ellipse is as tall as the track, so its radius
    // is exactly half the height and the ends are semicircles.
    let brush = CreateSolidBrush(track);
    let old_brush = SelectObject(mem, brush);
    let old_pen = SelectObject(mem, null_pen);
    RoundRect(mem, 0, 0, sw, sh, sh, sh);
    SelectObject(mem, old_brush);
    SelectObject(mem, old_pen);
    DeleteObject(brush);

    let m = margin * ss;
    let d = sh - m * 2;
    if d > 0 {
        // Concentric with the pill's end cap: the ring stays the same width
        // all the way around the knob.
        let kx = if on { sw - m - d } else { m };
        let ky = m;
        let knob = CreateSolidBrush(knob_color);
        let old_brush = SelectObject(mem, knob);
        let old_pen = SelectObject(mem, null_pen);
        Ellipse(mem, kx, ky, kx + d, ky + d);
        SelectObject(mem, old_brush);
        SelectObject(mem, old_pen);
        DeleteObject(knob);
    }

    let old_mode = SetStretchBltMode(hdc, HALFTONE);
    StretchBlt(hdc, r.left, r.top, w, h, mem, 0, 0, sw, sh, SRCCOPY);
    SetStretchBltMode(hdc, old_mode);

    SelectObject(mem, old_bitmap);
    DeleteObject(dib);
    DeleteDC(mem);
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

    apply_window_chrome(hwnd);

    let font_title = make_font(13, true);
    let font_heading = make_font(10, true);
    let font = make_font(9, false);
    let font_semibold = make_font(9, true);
    let font_small = make_font(8, false);

    FONT_TITLE.store(font_title, Ordering::SeqCst);
    FONT_HEADING.store(font_heading, Ordering::SeqCst);
    FONT_BODY.store(font, Ordering::SeqCst);
    FONT_SMALL.store(font_small, Ordering::SeqCst);

    BRUSH_FIELD.store(CreateSolidBrush(C_FIELD), Ordering::SeqCst);
    BRUSH_PILL_ON.store(CreateSolidBrush(C_OK_SOFT), Ordering::SeqCst);
    BRUSH_PILL_OFF.store(CreateSolidBrush(C_OFF_SOFT), Ordering::SeqCst);
    BRUSH_SELECTED.store(CreateSolidBrush(C_SELECTED), Ordering::SeqCst);

    let s = scale;
    let line_h = text_height(font);

    let tv_configured = !cfg.dlna_friendly_name.is_empty();
    TV_CONFIGURED.store(tv_configured, Ordering::SeqCst);
    KEEP_ALIVE_ON.store(cfg.keep_alive_playback, Ordering::SeqCst);

    // ── Network card ──────────────────────────────────────────────────────
    control(hwnd, "STATIC", "Network", ID_SEC_NET,
        s(LEFT_IN_X), s(NET_Y + 16), s(200), s(20), SS_LEFT, font_heading);
    control(hwnd, "STATIC", "How this computer is reached on the LAN.", 0,
        s(LEFT_IN_X), s(NET_Y + 36), s(320), s(18), SS_LEFT, font_small);

    control(hwnd, "STATIC", "Computer IP", 0,
        s(LEFT_IN_X), s(NET_Y + 58), s(200), s(18), SS_LEFT, font);
    let ip_edit = field(hwnd, ID_IP, s(40), s(NET_Y + 76), s(300), s(32), font, line_h);
    button(hwnd, "Detect", ID_AUTO_IP, s(LEFT_IN_R - 52), s(NET_Y + 76), s(52), s(32), font);

    control(hwnd, "STATIC", "DLNA host", 0,
        s(LEFT_IN_X), s(NET_Y + 120), s(200), s(18), SS_LEFT, font);
    control(hwnd, "STATIC", "Port", 0,
        s(258), s(NET_Y + 120), s(84), s(18), SS_LEFT, font);
    let host_edit = field(hwnd, ID_DLNA_HOST, s(40), s(NET_Y + 138), s(210), s(32), font, line_h);
    let port_edit = field(hwnd, ID_DLNA_PORT, s(258), s(NET_Y + 138), s(84), s(32), font, line_h);

    // ── TV card ───────────────────────────────────────────────────────────
    control(hwnd, "STATIC", "Television", ID_SEC_TV,
        s(LEFT_IN_X), s(TV_Y + 16), s(200), s(20), SS_LEFT, font_heading);
    control(hwnd, "STATIC", "Cast target discovered on your network.", 0,
        s(LEFT_IN_X), s(TV_Y + 36), s(320), s(18), SS_LEFT, font_small);
    control(hwnd, "STATIC", "Device", 0,
        s(LEFT_IN_X), s(TV_Y + 58), s(200), s(18), SS_LEFT, font);
    control(hwnd, "STATIC", "", ID_DEVICE,
        s(56), s(TV_Y + 80), s(216), s(32), SS_LEFT | SS_CENTERIMAGE, font_semibold);
    button(hwnd, "Find TV", ID_FIND_TV, s(LEFT_IN_R - 104), s(TV_Y + 76), s(104), s(40), font);

    control(hwnd, "STATIC", "Keep-alive playback", 0,
        s(LEFT_IN_X), s(TV_Y + 128), s(280), s(20), SS_LEFT, font);
    control(hwnd, "STATIC", "Ping the playlist every 15 s to hold the session.", 0,
        s(LEFT_IN_X), s(TV_Y + 148), s(300), s(16), SS_LEFT, font_small);
    let keep_alive_box = button(hwnd, "", ID_KEEP_ALIVE,
        s(356), s(TV_Y + 134), s(44), s(24), font);
    KEEP_ALIVE_HWND.store(keep_alive_box, Ordering::SeqCst);
    EnableWindow(keep_alive_box, if tv_configured { 1 } else { 0 });

    // ── Media library card ────────────────────────────────────────────────
    control(hwnd, "STATIC", "Media library", ID_SEC_MEDIA,
        s(RIGHT_IN_X), s(MEDIA_Y + 16), s(160), s(20), SS_LEFT, font_heading);
    control(hwnd, "STATIC", "Folders shared over DLNA.", ID_HINT_MEDIA,
        s(RIGHT_IN_X), s(MEDIA_Y + 36), s(160), s(18), SS_LEFT, font_small);

    // Live server state is painted as a pill in WM_PAINT.
    let online = media_server_running();
    MEDIA_SERVER_ONLINE.store(online, Ordering::SeqCst);

    let mut list_style = LBS_NOTIFY | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED;
    if cfg.media_folders.len() > 6 {
        list_style |= WS_VSCROLL;
    }
    let (list_frame_h, btn_top, media_card_h) = media_geometry(cfg.media_folders.len() as i32);
    MEDIA_LIST_FRAME_H.store(list_frame_h, Ordering::SeqCst);
    MEDIA_CARD_H.store(media_card_h, Ordering::SeqCst);

    let listbox = control(hwnd, "LISTBOX", "", ID_MEDIA_FOLDERS,
        s(RIGHT_IN_X + 8), s(MEDIA_LIST_Y + 8), s(RIGHT_IN_W - 16), s(list_frame_h - 16),
        list_style, font);
    SendMessageW(listbox, LB_SETITEMHEIGHT, 0, s(MEDIA_ROW_H) as isize);

    // Shown instead of the (empty) listbox until at least one folder is added.
    let empty_hint = control(hwnd, "STATIC", "No folders yet — add one below",
        ID_MEDIA_EMPTY,
        s(RIGHT_IN_X + 8), s(MEDIA_LIST_Y + (list_frame_h - 40) / 2),
        s(RIGHT_IN_W - 16), s(40),
        SS_CENTER | SS_CENTERIMAGE, font_small);

    let add_btn = button(hwnd, "Add folder", ID_ADD_FOLDER,
        s(RIGHT_IN_X), s(btn_top), s(130), s(MEDIA_BTN_H), font);
    let remove_btn = button(hwnd, "Remove", ID_REMOVE_FOLDER,
        s(RIGHT_IN_X + 138), s(btn_top), s(130), s(MEDIA_BTN_H), font);
    MEDIA_ADD_HWND.store(add_btn, Ordering::SeqCst);
    MEDIA_REMOVE_HWND.store(remove_btn, Ordering::SeqCst);

    for folder in &cfg.media_folders {
        SendMessageW(listbox, LB_ADDSTRING, 0, to_wide_null(folder).as_ptr() as isize);
    }
    MEDIA_LIST_HWND.store(listbox, Ordering::SeqCst);
    MEDIA_EMPTY_HWND.store(empty_hint, Ordering::SeqCst);
    refresh_media_empty();
    EnableWindow(remove_btn, 0);

    // ── Footer: global status + primary action ────────────────────────────
    // Single-line with an ellipsis: long messages ("Firefox registered:
    // C:\...") used to wrap, and the second line was clipped away — which is
    // what made the status line look glitched.
    control(hwnd, "STATIC", "", ID_STATUS,
        s(PAGE_PAD), s(533), s(330), s(18), SS_LEFTNOWORDWRAP | SS_ENDELLIPSIS, font_small);

    let autostart_label = if crate::firefox::is_autostart_enabled() {
        "Startup: ON"
    } else {
        "Startup: OFF"
    };
    button(hwnd, autostart_label, ID_AUTOSTART, s(356), s(BTN_Y), s(132), s(BTN_H), font);
    button(hwnd, "Register", ID_REGISTER, s(496), s(BTN_Y), s(104), s(BTN_H), font);
    button(hwnd, "Save changes", ID_SAVE, s(608), s(BTN_Y), s(128), s(BTN_H), font_semibold);
    // Registering the native host is a one-shot task: once it has happened
    // the button only clutters the footer, so hide it right away.
    if cfg.firefox_registered {
        mark_registered_footer(hwnd);
    }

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
    // Keep the "Server running/offline" line honest while the window is open.
    SetTimer(hwnd, 1, 3000, None);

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

            // Branded header band.
            let header = RECT {
                left: 0,
                top: 0,
                right: rc.right,
                bottom: scale(HEADER_H),
            };
            FillRect(hdc, &header, BRUSH_WHITE.load(Ordering::SeqCst));
            hline(
                hdc,
                rc.left,
                rc.right,
                scale(HEADER_H) - scale(1).max(1),
                C_BORDER,
            );

            // App mark + wordmark. The header icon is extracted at exactly
            // this art-box size, so the blit is 1:1 and stays crisp.
            let icon = WINDOW_ICON_HEADER.load(Ordering::SeqCst);
            let icon = if icon != 0 {
                icon
            } else {
                WINDOW_ICON_BIG.load(Ordering::SeqCst)
            };
            if icon != 0 {
                DrawIconEx(
                    hdc,
                    scale(PAGE_PAD),
                    scale(16),
                    icon,
                    scale(48),
                    scale(48),
                    0,
                    0,
                    3,
                );
            } else {
                let tile = CreateSolidBrush(C_ACCENT);
                let pen = CreatePen(PS_SOLID, 1, C_ACCENT);
                let old_brush = SelectObject(hdc, tile);
                let old_pen = SelectObject(hdc, pen);
                RoundRect(
                    hdc,
                    scale(PAGE_PAD),
                    scale(16),
                    scale(PAGE_PAD + 48),
                    scale(64),
                    scale(13),
                    scale(13),
                );
                SelectObject(hdc, old_brush);
                SelectObject(hdc, old_pen);
                DeleteObject(tile);
                DeleteObject(pen);
            }

            SetBkMode(hdc, TRANSPARENT);
            let old_font = SelectObject(hdc, FONT_TITLE.load(Ordering::SeqCst));
            SetTextColor(hdc, C_TEXT);
            let title = to_wide("Stream to Player");
            let mut title_rc = RECT {
                left: scale(PAGE_PAD + 58),
                top: scale(14),
                right: rc.right - scale(180),
                bottom: scale(42),
            };
            DrawTextW(
                hdc,
                title.as_ptr(),
                -1,
                &mut title_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            SelectObject(hdc, FONT_SMALL.load(Ordering::SeqCst));
            SetTextColor(hdc, C_MUTED);
            let subtitle = to_wide("Settings");
            let mut subtitle_rc = RECT {
                left: scale(PAGE_PAD + 58),
                top: scale(40),
                right: rc.right - scale(180),
                bottom: scale(60),
            };
            DrawTextW(
                hdc,
                subtitle.as_ptr(),
                -1,
                &mut subtitle_rc,
                DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
            );

            // Version on the far right.
            let version = to_wide(&format!("Version {}", env!("CARGO_PKG_VERSION")));
            let mut version_rc = RECT {
                left: scale(CLIENT_W - 200),
                top: scale(28),
                right: scale(CLIENT_W - PAGE_PAD),
                bottom: scale(46),
            };
            DrawTextW(
                hdc,
                version.as_ptr(),
                -1,
                &mut version_rc,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            if old_font != 0 {
                SelectObject(hdc, old_font);
            }

            // Cards.
            card(
                hdc,
                scale(LEFT_X),
                scale(NET_Y),
                scale(LEFT_X + LEFT_W),
                scale(NET_Y + NET_H),
                14,
                C_CARD,
                C_BORDER,
            );
            card(
                hdc,
                scale(LEFT_X),
                scale(TV_Y),
                scale(LEFT_X + LEFT_W),
                scale(TV_Y + TV_H),
                14,
                C_CARD,
                C_BORDER,
            );
            card(
                hdc,
                scale(RIGHT_X),
                scale(MEDIA_Y),
                scale(RIGHT_X + RIGHT_W),
                scale(MEDIA_Y + MEDIA_CARD_H.load(Ordering::SeqCst)),
                14,
                C_CARD,
                C_BORDER,
            );

            // Input frames (the EDIT strips themselves are borderless children).
            let focused = FOCUS_ID.load(Ordering::SeqCst);
            for (id, x, y, w, h) in FIELD_BOXES {
                let border = if focused == id { C_ACCENT } else { C_FIELD_BORDER };
                card(
                    hdc,
                    scale(x),
                    scale(y),
                    scale(x + w),
                    scale(y + h),
                    8,
                    C_WHITE,
                    border,
                );
            }

            // Field-like surface behind the TV device name.
            card(
                hdc,
                scale(40),
                scale(TV_Y + 76),
                scale(288),
                scale(TV_Y + 116),
                8,
                C_FIELD,
                C_FIELD_BORDER,
            );

            // Frame behind the media-folder listbox (the control itself is white).
            let list_frame_h = MEDIA_LIST_FRAME_H.load(Ordering::SeqCst);
            card(
                hdc,
                scale(RIGHT_IN_X),
                scale(MEDIA_LIST_Y),
                scale(RIGHT_IN_X + RIGHT_IN_W),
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
            let pill_x = scale(RIGHT_X + RIGHT_W - CARD_PAD) - pill_w;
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
        WM_APP_FOUND_TV => {
            // The discovery thread hands the heap-allocated result over here.
            let ptr = l_param as *mut Result<Vec<DiscoveredDevice>, String>;
            if !ptr.is_null() {
                let result = *Box::from_raw(ptr);
                devices_found(hwnd, result);
            }
            0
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
        WM_TIMER => {
            if w_param == 1 {
                let online = media_server_running();
                let was = MEDIA_SERVER_ONLINE.swap(online, Ordering::SeqCst);
                if was != online {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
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

            // Remove is only meaningful with a folder selected.
            if id == ID_MEDIA_FOLDERS && code == LBN_SELCHANGE {
                let sel = SendMessageW(GetDlgItem(hwnd, ID_MEDIA_FOLDERS), LB_GETCURSEL, 0, 0);
                EnableWindow(GetDlgItem(hwnd, ID_REMOVE_FOLDER), if sel >= 0 { 1 } else { 0 });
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
                ID_ADD_FOLDER => {
                    // Open folder selection dialog
                    let cfg_copy = {
                        let cfg = SETTINGS_CFG.lock().unwrap();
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
                            let cfg = SETTINGS_CFG.lock().unwrap();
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
                        let cfg = SETTINGS_CFG.lock().unwrap();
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
                IDCANCEL => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CTLCOLOREDIT => {
            // The EDIT strips sit on white field frames painted by the parent.
            let hdc = w_param as isize;
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, C_TEXT);
            BRUSH_WHITE.load(Ordering::SeqCst)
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
                ID_SEC_NET | ID_SEC_TV | ID_SEC_MEDIA | ID_DEVICE => SetTextColor(hdc, C_TEXT),
                _ => SetTextColor(hdc, C_LABEL),
            };
            // Status sits on the page background; the device name sits on the
            // grey value field painted in WM_PAINT, so it must blend with it.
            if id == ID_STATUS {
                BRUSH_BODY.load(Ordering::SeqCst)
            } else if id == ID_DEVICE {
                BRUSH_FIELD.load(Ordering::SeqCst)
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
            KEEP_ALIVE_HWND.store(0, Ordering::SeqCst);
            WINDOW_ICON_BIG.store(0, Ordering::SeqCst);
            WINDOW_ICON_HEADER.store(0, Ordering::SeqCst);
            FONT_TITLE.store(0, Ordering::SeqCst);
            FONT_HEADING.store(0, Ordering::SeqCst);
            FONT_BODY.store(0, Ordering::SeqCst);
            FONT_SMALL.store(0, Ordering::SeqCst);
            *SETTINGS_CFG.lock().unwrap() = None;
            for icon in WINDOW_ICONS.lock().unwrap().drain(..) {
                DestroyIcon(icon);
            }
            for font in FONTS.lock().unwrap().drain(..) {
                DeleteObject(font);
            }
            for brush in [
                BRUSH_WHITE.swap(0, Ordering::SeqCst),
                BRUSH_BODY.swap(0, Ordering::SeqCst),
                BRUSH_FIELD.swap(0, Ordering::SeqCst),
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

/// Hides the Register button (its job is done) and slides Startup next to
/// Save so the footer keeps its tight right-aligned cluster.
unsafe fn mark_registered_footer(hwnd: isize) {
    let register = GetDlgItem(hwnd, ID_REGISTER);
    if register != 0 {
        ShowWindow(register, SW_HIDE);
    }
    let autostart = GetDlgItem(hwnd, ID_AUTOSTART);
    if autostart != 0 {
        SetWindowPos(
            autostart,
            0,
            scale(AUTOSTART_REGISTERED_X),
            scale(BTN_Y),
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER,
        );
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
            mark_registered_footer(hwnd);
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
    let keep_alive = KEEP_ALIVE_ON.load(Ordering::SeqCst);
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
    // Discovery takes a few seconds; keep the user from stacking searches.
    EnableWindow(GetDlgItem(hwnd, ID_FIND_TV), 0);
    let cfg = SETTINGS_CFG.lock().unwrap().clone();
    let Some(cfg) = cfg else {
        // Nothing to search with — never leave the button stuck disabled.
        set_text(GetDlgItem(hwnd, ID_STATUS), "No configuration");
        EnableWindow(GetDlgItem(hwnd, ID_FIND_TV), 1);
        return;
    };
    std::thread::spawn(move || {
        let result = block_on(crate::dlna::discover_all_dlna(&cfg)).map_err(|e| e.to_string());
        // The result is handed back to the UI thread: windows must only be
        // created and touched by the thread that owns their message loop.
        let payload = Box::into_raw(Box::new(result));
        let posted = unsafe { PostMessageW(hwnd, WM_APP_FOUND_TV, 0, payload as isize) };
        if posted == 0 {
            // The settings window is gone; reclaim the payload instead of leaking.
            unsafe { drop(Box::from_raw(payload)); }
        }
    });
}

/// Handles the discovery result on the settings UI thread.
unsafe fn devices_found(hwnd: isize, result: Result<Vec<DiscoveredDevice>, String>) {
    let status = GetDlgItem(hwnd, ID_STATUS);
    EnableWindow(GetDlgItem(hwnd, ID_FIND_TV), 1);

    let devices = match result {
        Ok(devices) => devices,
        Err(error) => {
            set_text(status, &format!("Search failed: {error}"));
            return;
        }
    };

    // SSDP can report the same renderer through several description URLs, so
    // collapse by control URL before deciding whether a picker is needed.
    let mut unique: Vec<DiscoveredDevice> = Vec::new();
    for device in devices {
        if !unique.iter().any(|d| d.control_url == device.control_url) {
            unique.push(device);
        }
    }

    match unique.len() {
        0 => set_text(status, "No TV devices found"),
        1 => apply_tv_device(hwnd, &unique[0], "Found"),
        _ => {
            // The search is over while the modal picker is open, so say so
            // instead of leaving "Searching for TV..." on screen.
            set_text(status, &format!("Found {} TV devices", unique.len()));
            let current = match SETTINGS_CFG.lock().unwrap().clone() {
                Some(cfg) => block_on(cfg.get()).dlna_control_url,
                None => String::new(),
            };
            match show_tv_selection_dialog(hwnd, &unique, &current) {
                Some(index) => apply_tv_device(hwnd, &unique[index], "Selected"),
                None => set_text(
                    status,
                    &format!("Found {} TV devices, none selected", unique.len()),
                ),
            }
        }
    }
}

/// Persists a discovered device and mirrors it into the dialog fields.
unsafe fn apply_tv_device(hwnd: isize, device: &DiscoveredDevice, verb: &str) {
    let Some(cfg) = SETTINGS_CFG.lock().unwrap().clone() else {
        return;
    };
    let name = device.friendly_name.clone();
    let control_url = device.control_url.clone();
    let host = device.host.clone();
    let port = device.port;

    let updated = block_on(cfg.update(|c| {
        c.dlna_control_url = control_url;
        c.dlna_friendly_name = name.clone();
        c.dlna_host = host;
        c.dlna_port = port;
        c.dlna_last_discovered = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
    }));

    match updated {
        Ok(()) => {
            let snapshot = block_on(cfg.get());
            refresh_device_fields(hwnd, &snapshot);
            let label = if snapshot.dlna_friendly_name.is_empty() {
                "device"
            } else {
                &snapshot.dlna_friendly_name
            };
            set_text(GetDlgItem(hwnd, ID_STATUS), &format!("{verb}: {label}"));
        }
        Err(error) => set_text(
            GetDlgItem(hwnd, ID_STATUS),
            &format!("Could not save the TV selection: {error}"),
        ),
    }
}

/// Mirrors the TV part of the configuration into the settings window.
unsafe fn refresh_device_fields(hwnd: isize, snapshot: &crate::config::AppConfig) {
    set_text(
        GetDlgItem(hwnd, ID_DEVICE),
        if snapshot.dlna_friendly_name.is_empty() {
            "No TV configured yet"
        } else {
            &snapshot.dlna_friendly_name
        },
    );
    set_text(GetDlgItem(hwnd, ID_DLNA_HOST), &snapshot.dlna_host);
    set_text(
        GetDlgItem(hwnd, ID_DLNA_PORT),
        &snapshot.dlna_port.map(|p| p.to_string()).unwrap_or_default(),
    );

    // Play-proxy options only make sense once a TV is configured.
    let keep_alive = KEEP_ALIVE_HWND.load(Ordering::SeqCst);
    if keep_alive != 0 {
        ShowWindow(
            keep_alive,
            if snapshot.dlna_friendly_name.is_empty() {
                SW_HIDE
            } else {
                SW_SHOW
            },
        );
    }
}

// ── TV selection dialog ────────────────────────────────────────────────────

/// State shared between the modal picker and its window procedure.
struct TvSelectionState {
    devices: Vec<DiscoveredDevice>,
    current: String,
    selected: Option<usize>,
    rows: i32,
    font_name: isize,
    font_meta: isize,
}

/// Shows the modal TV picker on the calling (UI) thread and returns the chosen
/// index. The caller owns `devices`; the dialog copies them into its state so
/// the owner-draw rows can read names/hosts while the window is alive.
unsafe fn show_tv_selection_dialog(
    owner: isize,
    devices: &[DiscoveredDevice],
    current_control_url: &str,
) -> Option<usize> {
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
    // Re-running "Find TV" reuses the class; that failure is expected.
    RegisterClassExW(&wnd_class);

    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;

    // Only as many rows as there are devices (capped), so two TVs produce a
    // compact window instead of a mostly empty list.
    let rows = (devices.len() as i32).clamp(1, TV_MAX_ROWS);
    let list_h = rows * TV_ROW_H;
    let card_h = tv_card_height(rows);
    let footer_y = TV_CARD_Y + card_h + TV_FOOTER_GAP;
    let client_h = footer_y + BTN_H + TV_CARD_PAD;

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: scale(TV_CLIENT_W),
        bottom: scale(client_h),
    };
    AdjustWindowRectEx(&mut rect, style, 0, WS_EX_DLGMODALFRAME);
    let win_w = rect.right - rect.left;
    let win_h = rect.bottom - rect.top;

    let mut owner_rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    GetWindowRect(owner, &mut owner_rect);
    let max_x = (GetSystemMetrics(SM_CXSCREEN) - win_w).max(0);
    let max_y = (GetSystemMetrics(SM_CYSCREEN) - win_h).max(0);
    let x = (owner_rect.left + (owner_rect.right - owner_rect.left - win_w) / 2).clamp(0, max_x);
    let y = (owner_rect.top + (owner_rect.bottom - owner_rect.top - win_h) / 2).clamp(0, max_y);

    let title = to_wide("Select TV");
    let hwnd = CreateWindowExW(
        WS_EX_COMPOSITED | WS_EX_DLGMODALFRAME,
        class_name.as_ptr(),
        title.as_ptr(),
        style,
        x,
        y,
        win_w,
        win_h,
        owner,
        0,
        h_instance,
        std::ptr::null_mut(),
    );
    if hwnd == 0 {
        return None;
    }

    let state = Box::new(TvSelectionState {
        devices: devices.to_vec(),
        current: current_control_url.to_string(),
        selected: None,
        rows,
        font_name: make_font(9, true),
        font_meta: make_font(8, false),
    });
    let state_ptr = Box::into_raw(state);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

    let font = make_font(9, false);
    let font_semibold = make_font(9, true);

    // ── Device list (owner-drawn rows) ────────────────────────────────────
    // The client height matches the content exactly (rows × item height), so
    // the list never overflows its rows — a 2 px shortfall was enough to show
    // a scrollbar with nothing to scroll. The bar only appears once the device
    // count exceeds the capped row count.
    let scroll_style = if devices.len() as i32 > TV_MAX_ROWS {
        WS_VSCROLL
    } else {
        0
    };
    let list = control(
        hwnd,
        "LISTBOX",
        "",
        ID_TV_LIST,
        scale(TV_LIST_X),
        scale(TV_LIST_Y),
        scale(TV_LIST_W),
        scale(list_h),
        WS_TABSTOP
            | scroll_style
            | LBS_NOTIFY
            | LBS_OWNERDRAWFIXED
            | LBS_HASSTRINGS
            | LBS_NOINTEGRALHEIGHT,
        font,
    );
    SendMessageW(list, LB_SETITEMHEIGHT, 0, scale(TV_ROW_H) as isize);

    let mut preselect = 0;
    for (index, device) in devices.iter().enumerate() {
        let name = if device.friendly_name.is_empty() {
            device.location_url.as_str()
        } else {
            device.friendly_name.as_str()
        };
        // Single-line text is what UI Automation and screen readers announce;
        // the two-line visual layout is produced by the owner-draw handler.
        let label = match device.port {
            Some(port) => format!("{name} ({}:{port})", device.host),
            None => format!("{name} ({})", device.host),
        };
        if device.control_url == current_control_url {
            preselect = index;
        }
        let wide = to_wide(&label);
        SendMessageW(list, LB_ADDSTRING, 0, wide.as_ptr() as isize);
    }
    SendMessageW(list, LB_SETCURSEL, preselect, 0);
    SendMessageW(list, LB_SETTOPINDEX, preselect.saturating_sub(1), 0);

    // ── Footer ────────────────────────────────────────────────────────────
    default_button(
        hwnd,
        "Select",
        ID_TV_SELECT,
        scale(TV_CLIENT_W - TV_CARD_X - TV_BTN_W),
        scale(TV_CARD_Y + tv_card_height(rows) + TV_FOOTER_GAP),
        scale(TV_BTN_W),
        scale(BTN_H),
        font_semibold,
    );
    button(
        hwnd,
        "Cancel",
        ID_TV_CANCEL,
        scale(TV_CLIENT_W - TV_CARD_X - TV_BTN_W - 8 - TV_BTN_W),
        scale(TV_CARD_Y + tv_card_height(rows) + TV_FOOTER_GAP),
        scale(TV_BTN_W),
        scale(BTN_H),
        font,
    );

    // Modal: the owner must not be interacted with while the picker is open.
    EnableWindow(owner, 0);
    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    SetForegroundWindow(hwnd);
    SetFocus(list);

    let mut msg: MSG = std::mem::zeroed();
    while IsWindow(hwnd) != 0 && GetMessageW(&mut msg, 0, 0, 0) > 0 {
        if IsDialogMessageW(hwnd, &mut msg) != 0 {
            continue;
        }
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    EnableWindow(owner, 1);
    SetForegroundWindow(owner);

    let state = Box::from_raw(state_ptr);
    state.selected
}

/// Paints one device row: name on the first line, endpoint on the second.
unsafe fn draw_tv_row(hwnd: isize, dis: &DRAWITEMSTRUCT) {
    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TvSelectionState;
    if state_ptr.is_null() {
        return;
    }
    let state = &*state_ptr;
    let index = dis.item_id as usize;
    let hdc = dis.hdc;
    let r = &dis.rc_item;

    // Never leave stale pixels behind, even for an item without a device.
    let base = CreateSolidBrush(C_WHITE);
    FillRect(hdc, r, base);
    DeleteObject(base);

    if index >= state.devices.len() {
        return;
    }
    let device = &state.devices[index];
    let selected = dis.item_state & ODS_SELECTED != 0;

    if selected {
        let fill = CreateSolidBrush(C_SELECTED);
        let pen = CreatePen(PS_SOLID, scale(1).max(1), C_SELECTED);
        let old_brush = SelectObject(hdc, fill);
        let old_pen = SelectObject(hdc, pen);
        let inset = scale(4);
        let radius = scale(8);
        RoundRect(
            hdc,
            r.left + inset,
            r.top + scale(2),
            r.right - inset,
            r.bottom - scale(2),
            radius,
            radius,
        );
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(fill);
        DeleteObject(pen);
    }

    SetBkMode(hdc, TRANSPARENT);

    let name = if device.friendly_name.is_empty() {
        device.location_url.as_str()
    } else {
        device.friendly_name.as_str()
    };
    let name_w = to_wide(name);

    let mut meta = match device.port {
        Some(port) => format!("{}:{port}", device.host),
        None => device.host.clone(),
    };
    if device.control_url == state.current {
        meta.push_str("   •   Current device");
    }
    let meta_w = to_wide(&meta);

    let pad = scale(14);
    let is_current = device.control_url == state.current;

    let old_font = SelectObject(hdc, state.font_name);
    SetTextColor(hdc, C_TEXT);
    let mut name_rc = RECT {
        left: r.left + pad,
        top: r.top + scale(8),
        right: r.right - pad,
        bottom: r.top + scale(29),
    };
    DrawTextW(
        hdc,
        name_w.as_ptr(),
        -1,
        &mut name_rc,
        DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    SelectObject(hdc, state.font_meta);
    SetTextColor(hdc, if is_current { C_ACCENT } else { C_MUTED });
    let mut meta_rc = RECT {
        left: r.left + pad,
        top: r.top + scale(27),
        right: r.right - pad,
        bottom: r.bottom - scale(7),
    };
    DrawTextW(
        hdc,
        meta_w.as_ptr(),
        -1,
        &mut meta_rc,
        DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    if old_font != 0 {
        SelectObject(hdc, old_font);
    }
}

// TV Selection Window Procedure
unsafe extern "system" fn tv_selection_window_proc(
    hwnd: isize,
    msg: u32,
    w_param: usize,
    l_param: isize,
) -> isize {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);

            let state = Box::leak(Box::from_raw(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TvSelectionState));
            let rows = state.rows;

            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            FillRect(hdc, &rc, BRUSH_BODY.load(Ordering::SeqCst));

            card(
                hdc,
                scale(TV_CARD_X),
                scale(TV_CARD_Y),
                scale(TV_CARD_X + TV_CARD_W),
                scale(TV_CARD_Y + tv_card_height(rows)),
                12,
                C_CARD,
                C_BORDER,
            );

            // Frame around the list: accent while it owns the keyboard.
            let list = GetDlgItem(hwnd, ID_TV_LIST);
            let border = if list != 0 && GetFocus() == list {
                C_ACCENT
            } else {
                C_BTN_BORDER
            };
            card(
                hdc,
                scale(TV_LIST_X),
                scale(TV_LIST_Y),
                scale(TV_LIST_X + TV_LIST_W),
                scale(TV_LIST_Y + rows * TV_ROW_H),
                8,
                C_WHITE,
                border,
            );

            EndPaint(hwnd, &ps);
            0
        }
        WM_MEASUREITEM => {
            let mis = &mut *(l_param as *mut MEASUREITEMSTRUCT);
            if mis.ctl_id as i32 == ID_TV_LIST {
                mis.item_height = scale(TV_ROW_H) as u32;
                return 1;
            }
            0
        }
        WM_DRAWITEM => {
            let dis = &*(l_param as *const DRAWITEMSTRUCT);
            if dis.ctl_id as i32 == ID_TV_LIST {
                draw_tv_row(hwnd, dis);
            } else {
                draw_button(dis);
            }
            1
        }
        WM_CTLCOLORLISTBOX => {
            let hdc = w_param as isize;
            SetBkMode(hdc, TRANSPARENT);
            SetBkColor(hdc, C_WHITE);
            BRUSH_WHITE.load(Ordering::SeqCst)
        }
        WM_CTLCOLORSTATIC => {
            let hdc = w_param as isize;
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, C_TEXT);
            BRUSH_WHITE.load(Ordering::SeqCst)
        }
        WM_COMMAND => {
            let id = (w_param & 0xFFFF) as i32;
            let code = (w_param >> 16) as u32;

            match id {
                ID_TV_SELECT => {
                    select_tv_device(hwnd);
                    0
                }
                ID_TV_CANCEL | IDCANCEL => {
                    DestroyWindow(hwnd);
                    0
                }
                // Double-click on a list row selects it right away.
                ID_TV_LIST if code == LBN_DBLCLK => {
                    select_tv_device(hwnd);
                    0
                }
                _ => 0,
            }
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        // MAKELRESULT: the ID is the LOW word, DC_HASDEFID the HIGH word.
        DM_GETDEFID => ((DC_HASDEFID as isize) << 16) | ID_TV_SELECT as isize,
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

unsafe fn select_tv_device(hwnd: isize) {
    let list_box = GetDlgItem(hwnd, ID_TV_LIST);
    let selected = SendMessageW(list_box, LB_GETCURSEL, 0, 0);
    if selected < 0 {
        return; // Nothing chosen yet.
    }

    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TvSelectionState;
    if state_ptr.is_null() {
        return;
    }
    (*state_ptr).selected = Some(selected as usize);
    DestroyWindow(hwnd);
}
