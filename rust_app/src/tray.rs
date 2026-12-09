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
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

pub const WM_TRAY_ICON: u32 = 0x8000 + 1; // WM_APP + 1
pub const ID_TRAY_APP_TITLE: usize = 1001;
pub const ID_TRAY_REGISTER: usize = 1002;
pub const ID_TRAY_QUIT: usize = 1003;
pub const ID_TRAY_PLAYER: usize = 1005;
pub const ID_TRAY_PROXY: usize = 1006;
pub const ID_TRAY_AUTOSTART: usize = 1007;
pub const ID_TRAY_DLNA: usize = 1009;
pub const ID_TRAY_REMUX: usize = 1010;
pub const ID_TRAY_TV: usize = 1011;
/// First command id of the dynamically built "Switch TV" rows.
const ID_TRAY_TV_BASE: usize = 3000;
/// Upper bound on listed TVs (keeps the popup usable on busy networks).
const ID_TRAY_TV_MAX: usize = 12;

const MF_CHECKED: u32 = 0x00000008;
const MF_OWNERDRAW: u32 = 0x00000100;
const WM_INITMENUPOPUP: u32 = 0x0117;
const MF_POPUP: u32 = 0x00000010;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const NIN_KEYSELECT: u32 = 0x0401;
const WM_MEASUREITEM: u32 = 0x002C;
const WM_DRAWITEM: u32 = 0x002B;
const ODT_MENU: u32 = 1;
const ODS_SELECTED: u32 = 0x0001;

// Exit confirmation, rendered by the native Windows task dialog so it matches
// the rest of Windows 11 (rounded corners, system typography, standard buttons).
const TDF_ALLOW_DIALOG_CANCELLATION: u32 = 0x0008;
const TDF_SIZE_TO_CONTENT: u32 = 0x0100_0000;
const TD_WARNING_ICON: isize = 0xFFFF;
const CONFIRM_BUTTON_EXIT: i32 = 101;
const CONFIRM_BUTTON_CANCEL: i32 = 102;
const TDN_CREATED: u32 = 0;
const WM_SETICON: u32 = 0x0080;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;
const HWND_TOPMOST: isize = -1;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const MB_YESNO: u32 = 0x0000_0004;
const MB_ICONWARNING: u32 = 0x0000_0030;
const IDYES: i32 = 6;

// Owner-drawn menu surface, authored in 96-DPI logical units.
const MENU_W: i32 = 312;
const MENU_HEADER_H: i32 = 40;
const MENU_STATUS_H: i32 = 28;
const MENU_ACTION_H: i32 = 32;
const MENU_SEP_H: i32 = 7;
const MENU_BOTTOM_PAD: i32 = 4;

// Palette (COLORREF = 0x00BBGGRR), matching the Media library dialog.
const C_WHITE: u32 = 0x00FFFFFF;
const C_TEXT: u32 = 0x00271811; // #111827
const C_MUTED: u32 = 0x0080726B; // #6B7280
const C_BORDER: u32 = 0x00F0EDEC; // #ECEDF0
const C_ACCENT: u32 = 0x00EB6325; // #2563EB
const C_ACCENT_SOFT: u32 = 0x00FFF4EE; // #EEF4FF
const C_OK: u32 = 0x004AA316; // #16A34A
const C_OK_SOFT: u32 = 0x00EFF8E9; // #E9F8EF
const C_WARN: u32 = 0x000677D9; // #D97706
const C_WARN_SOFT: u32 = 0x00E9F3FE; // #FEF3E9
const C_OFF: u32 = 0x00AFA39C; // #9CA3AF
const C_OFF_SOFT: u32 = 0x00F6F4F3; // #F3F4F6
const C_DANGER: u32 = 0x002626DC; // #DC2626
const C_DANGER_SOFT: u32 = 0x00F2F2FE; // #FEF2F2

const TRANSPARENT: i32 = 1;
const PS_SOLID: i32 = 0;
const NULL_PEN: i32 = 8;
const IMAGE_ICON: u32 = 1;
const DI_NORMAL: u32 = 3;
const MIM_BACKGROUND: u32 = 0x00000002;
const MIM_STYLE: u32 = 0x00000010;
const MNS_NOCHECK: u32 = 0x80000000;

const DT_CENTER: u32 = 0x00000001;
const DT_RIGHT: u32 = 0x00000002;
const DT_VCENTER: u32 = 0x00000004;
const DT_SINGLELINE: u32 = 0x00000020;
const DT_NOPREFIX: u32 = 0x00000800;
const DT_END_ELLIPSIS: u32 = 0x00008000;

static APP_NAME: OnceLock<String> = OnceLock::new();
static APP_VERSION: OnceLock<String> = OnceLock::new();
static MENU_DPI: AtomicU32 = AtomicU32::new(96);
static MENU_ICON: AtomicIsize = AtomicIsize::new(0);
static MENU_FONT_TITLE: AtomicIsize = AtomicIsize::new(0);
static MENU_FONT_BODY: AtomicIsize = AtomicIsize::new(0);
static MENU_FONT_SMALL: AtomicIsize = AtomicIsize::new(0);
static MENU_FONT_ICON: AtomicIsize = AtomicIsize::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct SIZE {
    cx: i32,
    cy: i32,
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
struct MENUINFO {
    cb_size: u32,
    f_mask: u32,
    dw_style: u32,
    cy_max: u32,
    hbr_back: isize,
    dw_context_help_id: u32,
    dw_menu_data: usize,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum RowKind {
    Header,
    Status,
    Separator,
    Action,
    Spacer,
}

#[derive(Clone, Copy)]
enum DotKind {
    Active,
    Busy,
    Working,
    Idle,
}

#[derive(Clone)]
struct MenuRow {
    kind: RowKind,
    id: usize,
    label: String,
    detail: String,
    dot: DotKind,
    checked: bool,
}

impl MenuRow {
    fn height(&self) -> i32 {
        match self.kind {
            RowKind::Header => MENU_HEADER_H,
            RowKind::Status => MENU_STATUS_H,
            RowKind::Separator => MENU_SEP_H,
            RowKind::Action => MENU_ACTION_H,
            RowKind::Spacer => MENU_BOTTOM_PAD,
        }
    }
}

static MENU_ROWS: LazyLock<Mutex<Vec<MenuRow>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// A TV the tray can switch to, resolved from the cached discovery list.
#[derive(Clone)]
struct TvTarget {
    id: usize,
    name: String,
    control_url: String,
    host: String,
    port: Option<u16>,
}

/// Targets behind the dynamic "Switch TV" rows of the currently open menu.
static TV_TARGETS: LazyLock<Mutex<Vec<TvTarget>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// Submenu owned by the "Cast target" row while the menu is open; `WM_INITMENUPOPUP`
/// uses it to start a discovery sweep when the row is clicked.
static TV_SUBMENU: AtomicIsize = AtomicIsize::new(0);
static TV_RESCAN_RUNNING: AtomicBool = AtomicBool::new(false);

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

#[repr(C, packed(1))]
struct TASKDIALOG_BUTTON {
    n_button_id: i32,
    psz_button_text: *const u16,
}

/// Mirrors `TASKDIALOGCONFIG` from `commctrl.h`. The icon fields are unions of
/// `HICON`/`PCWSTR`, both pointer-sized, so a single `isize` is exact. The
/// header packs this struct to one byte (unlike most Win32 structs), hence the
/// explicit `packed(1)`; without it `cbSize` and every offset are wrong and
/// `TaskDialogIndirect` fails with `E_INVALIDARG`.
#[repr(C, packed(1))]
struct TASKDIALOGCONFIG {
    cb_size: u32,
    hwnd_parent: isize,
    h_instance: isize,
    dw_flags: u32,
    dw_common_buttons: u32,
    psz_window_title: *const u16,
    h_main_icon: isize,
    psz_main_instruction: *const u16,
    psz_content: *const u16,
    c_buttons: u32,
    p_buttons: *const TASKDIALOG_BUTTON,
    n_default_button: i32,
    c_radio_buttons: u32,
    p_radio_buttons: *const TASKDIALOG_BUTTON,
    n_default_radio_button: i32,
    psz_verification_text: *const u16,
    psz_expanded_information: *const u16,
    psz_expanded_control_text: *const u16,
    psz_collapsed_control_text: *const u16,
    h_footer_icon: isize,
    psz_footer: *const u16,
    pf_callback: Option<
        unsafe extern "system" fn(isize, u32, usize, isize, isize) -> i32,
    >,
    lp_callback_data: isize,
    cx_width: u32,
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

const MF_DISABLED: u32 = 0x00000002;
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
    fn TrackPopupMenu(
        hMenu: isize,
        uFlags: u32,
        x: i32,
        y: i32,
        nReserved: i32,
        hWnd: isize,
        prcRect: *const std::ffi::c_void,
    ) -> i32;
    fn DestroyMenu(hMenu: isize) -> i32;
    fn GetCursorPos(lpPoint: *mut POINT) -> i32;
    fn SetForegroundWindow(hWnd: isize) -> i32;
    fn BringWindowToTop(hWnd: isize) -> i32;
    fn SendMessageW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> isize;
    fn SetWindowPos(
        hWnd: isize,
        hWndInsertAfter: isize,
        X: i32,
        Y: i32,
        cx: i32,
        cy: i32,
        uFlags: u32,
    ) -> i32;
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
    fn LoadImageW(
        hInstance: isize,
        name: *const u16,
        type_: u32,
        cx: i32,
        cy: i32,
        load: u32,
    ) -> isize;
    fn GetModuleHandleW(lpModuleName: *const u16) -> isize;
    fn GetDpiForSystem() -> u32;
    fn MessageBoxW(hWnd: isize, lpText: *const u16, lpCaption: *const u16, uType: u32) -> i32;
    fn SetMenuInfo(hMenu: isize, lpcmi: *const MENUINFO) -> i32;
    fn CreateFontW(
        nHeight: i32,
        nWidth: i32,
        nEscapement: i32,
        nOrientation: i32,
        fnWeight: i32,
        fdwItalic: u32,
        fdwUnderline: u32,
        fdwStrikeOut: u32,
        fdwCharSet: u32,
        fdwOutputPrecision: u32,
        fdwClipPrecision: u32,
        fdwQuality: u32,
        fdwPitchAndFamily: u32,
        lpszFace: *const u16,
    ) -> isize;
    fn DeleteObject(object: isize) -> i32;
    fn SelectObject(hdc: isize, object: isize) -> isize;
    fn GetStockObject(index: i32) -> isize;
    fn CreateSolidBrush(color: u32) -> isize;
    fn CreatePen(style: i32, width: i32, color: u32) -> isize;
    fn FillRect(hdc: isize, rect: *const RECT, brush: isize) -> i32;
    fn RoundRect(hdc: isize, l: i32, t: i32, r: i32, b: i32, w: i32, h: i32) -> i32;
    fn Ellipse(hdc: isize, l: i32, t: i32, r: i32, b: i32) -> i32;
    fn SetBkMode(hdc: isize, mode: i32) -> i32;
    fn SetTextColor(hdc: isize, color: u32) -> u32;
    fn DrawTextW(hdc: isize, text: *const u16, count: i32, rect: *mut RECT, format: u32) -> i32;
    fn GetTextExtentPoint32W(hdc: isize, text: *const u16, count: i32, size: *mut SIZE) -> i32;
    fn DrawIconEx(
        hdc: isize,
        x: i32,
        y: i32,
        icon: isize,
        cx: i32,
        cy: i32,
        istep: u32,
        flicker_brush: isize,
        flags: u32,
    ) -> i32;
}

#[link(name = "comctl32")]
extern "system" {
    fn TaskDialogIndirect(
        pTaskConfig: *const TASKDIALOGCONFIG,
        pnButton: *mut i32,
        pnRadioButton: *mut i32,
        pfVerificationFlagChecked: *mut i32,
    ) -> i32;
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
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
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

/// Converts 96-DPI logical units to physical pixels for the tray menu.
fn scale(value: i32) -> i32 {
    let dpi = MENU_DPI.load(Ordering::Relaxed) as i64;
    ((value as i64 * dpi + 48) / 96) as i32
}

unsafe fn fill_rect(hdc: isize, rect: &RECT, color: u32) {
    let brush = CreateSolidBrush(color);
    if brush != 0 {
        FillRect(hdc, rect, brush);
        DeleteObject(brush);
    }
}

unsafe fn fill_ellipse(hdc: isize, rect: &RECT, color: u32) {
    let brush = CreateSolidBrush(color);
    let pen = GetStockObject(NULL_PEN);
    if brush != 0 {
        let old_brush = SelectObject(hdc, brush);
        let old_pen = SelectObject(hdc, pen);
        Ellipse(hdc, rect.left, rect.top, rect.right, rect.bottom);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(brush);
    }
}

unsafe fn round_rect_fill(hdc: isize, l: i32, t: i32, r: i32, b: i32, radius: i32, color: u32) {
    let brush = CreateSolidBrush(color);
    let pen = CreatePen(PS_SOLID, 1, color);
    if brush != 0 && pen != 0 {
        let old_brush = SelectObject(hdc, brush);
        let old_pen = SelectObject(hdc, pen);
        RoundRect(hdc, l, t, r, b, radius, radius);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
    }
    if brush != 0 {
        DeleteObject(brush);
    }
    if pen != 0 {
        DeleteObject(pen);
    }
}

unsafe fn make_menu_font(point_size: i32, weight: i32, face: &str) -> isize {
    let dpi = MENU_DPI.load(Ordering::Relaxed) as i32;
    let height = -((point_size * dpi + 36) / 72);
    let face_w = to_wide_null(face);
    CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        1, // DEFAULT_CHARSET
        0,
        0,
        5, // CLEARTYPE_QUALITY
        0,
        face_w.as_ptr(),
    )
}

unsafe fn ensure_menu_fonts() {
    if MENU_FONT_BODY.load(Ordering::Relaxed) == 0 {
        MENU_FONT_TITLE.store(make_menu_font(10, 600, "Segoe UI"), Ordering::Relaxed);
        MENU_FONT_BODY.store(make_menu_font(9, 400, "Segoe UI"), Ordering::Relaxed);
        MENU_FONT_SMALL.store(make_menu_font(8, 400, "Segoe UI"), Ordering::Relaxed);
        MENU_FONT_ICON.store(
            make_menu_font(11, 400, "Segoe MDL2 Assets"),
            Ordering::Relaxed,
        );
    }
}

unsafe fn destroy_menu_fonts() {
    for slot in [
        &MENU_FONT_TITLE,
        &MENU_FONT_BODY,
        &MENU_FONT_SMALL,
        &MENU_FONT_ICON,
    ] {
        let font = slot.swap(0, Ordering::Relaxed);
        if font != 0 {
            DeleteObject(font);
        }
    }
}

unsafe fn draw_text(hdc: isize, text: &str, mut rect: RECT, font: isize, color: u32, format: u32) {
    if text.is_empty() {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let font = if font != 0 {
        font
    } else {
        GetStockObject(17) // DEFAULT_GUI_FONT
    };
    let old_font = SelectObject(hdc, font);
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, color);
    DrawTextW(
        hdc,
        wide.as_ptr(),
        wide.len() as i32,
        &mut rect,
        format | DT_NOPREFIX,
    );
    SelectObject(hdc, old_font);
}

unsafe fn text_width(hdc: isize, font: isize, text: &str) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let font = if font != 0 { font } else { GetStockObject(17) };
    let old_font = SelectObject(hdc, font);
    let mut size = SIZE { cx: 0, cy: 0 };
    GetTextExtentPoint32W(hdc, wide.as_ptr(), wide.len() as i32, &mut size);
    SelectObject(hdc, old_font);
    size.cx
}

unsafe fn draw_glyph(hdc: isize, glyph: char, x: i32, y: i32, size: i32, color: u32) {
    let font = MENU_FONT_ICON.load(Ordering::Relaxed);
    let buf = [glyph as u16];
    let mut rect = RECT {
        left: x,
        top: y,
        right: x + size,
        bottom: y + size,
    };
    let font = if font != 0 { font } else { GetStockObject(17) };
    let old_font = SelectObject(hdc, font);
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, color);
    DrawTextW(
        hdc,
        buf.as_ptr(),
        1,
        &mut rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    SelectObject(hdc, old_font);
}

unsafe fn draw_status_dot(hdc: isize, cx: i32, cy: i32, dot: DotKind) {
    let (core, halo) = match dot {
        DotKind::Active => (C_OK, C_OK_SOFT),
        DotKind::Busy => (C_ACCENT, C_ACCENT_SOFT),
        DotKind::Working => (C_WARN, C_WARN_SOFT),
        DotKind::Idle => (C_OFF, C_OFF_SOFT),
    };
    let halo_d = scale(13).max(4);
    let core_d = scale(7).max(3);
    let halo_rect = RECT {
        left: cx - halo_d / 2,
        top: cy - halo_d / 2,
        right: cx + (halo_d + 1) / 2,
        bottom: cy + (halo_d + 1) / 2,
    };
    let core_rect = RECT {
        left: cx - core_d / 2,
        top: cy - core_d / 2,
        right: cx + (core_d + 1) / 2,
        bottom: cy + (core_d + 1) / 2,
    };
    fill_ellipse(hdc, &halo_rect, halo);
    fill_ellipse(hdc, &core_rect, core);
}

unsafe fn draw_action_icon(hdc: isize, id: usize, x: i32, y: i32, size: i32, color: u32) {
    match id {
        ID_TRAY_REGISTER => draw_glyph(hdc, '\u{E774}', x, y, size, color),
        ID_TRAY_QUIT => draw_glyph(hdc, '\u{E7E8}', x, y, size, color),
        id if (ID_TRAY_TV_BASE..ID_TRAY_TV_BASE + ID_TRAY_TV_MAX).contains(&id) => {
            draw_glyph(hdc, '\u{E7F4}', x, y, size, color)
        }
        _ => {}
    }
}

unsafe fn draw_menu_header(hdc: isize, rect: &RECT) {
    let icon_size = scale(24);
    // Slightly left of the old 16 px inset, but still clear of the menu edge.
    let icon_x = rect.left + scale(12);
    let icon_y = rect.top + ((rect.bottom - rect.top) - icon_size) / 2;
    let icon = MENU_ICON.load(Ordering::Relaxed);
    if icon != 0 {
        DrawIconEx(
            hdc, icon_x, icon_y, icon, icon_size, icon_size, 0, 0, DI_NORMAL,
        );
    } else {
        round_rect_fill(
            hdc,
            icon_x,
            icon_y,
            icon_x + icon_size,
            icon_y + icon_size,
            scale(6),
            C_ACCENT,
        );
        draw_text(
            hdc,
            "S",
            RECT {
                left: icon_x,
                top: icon_y,
                right: icon_x + icon_size,
                bottom: icon_y + icon_size,
            },
            MENU_FONT_TITLE.load(Ordering::Relaxed),
            C_WHITE,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }

    let text_x = icon_x + icon_size + scale(8);
    let title = APP_NAME
        .get()
        .cloned()
        .unwrap_or_else(|| "Stream to Player".to_string());
    let version = APP_VERSION
        .get()
        .map(|v| format!("v{v}"))
        .unwrap_or_default();
    // The version sits on the title line, flush with the right edge, instead
    // of taking a second line under the product name.
    let version_right = rect.right - scale(16);
    let version_width = text_width(
        hdc,
        MENU_FONT_SMALL.load(Ordering::Relaxed),
        &version,
    );
    let version_left = version_right - version_width;
    draw_text(
        hdc,
        &title,
        RECT {
            left: text_x,
            top: rect.top,
            right: version_left - scale(10),
            bottom: rect.bottom,
        },
        MENU_FONT_TITLE.load(Ordering::Relaxed),
        C_TEXT,
        DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    draw_text(
        hdc,
        &version,
        RECT {
            left: version_left,
            top: rect.top,
            right: version_right,
            bottom: rect.bottom,
        },
        MENU_FONT_SMALL.load(Ordering::Relaxed),
        C_MUTED,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );
}

unsafe fn draw_menu_status(hdc: isize, rect: &RECT, row: &MenuRow) {
    draw_menu_status_shifted(hdc, rect, row, 0);
}

/// Vertical centre of the glyphs drawn by a single-line `DT_VCENTER` call.
///
/// `DrawText` centres the whole line box (ascent plus descent) in the
/// rectangle; the capital letters' optical centre is the row centre itself.
/// Icons are placed there so they sit on the same line as the label.
fn text_mid(rect: &RECT) -> i32 {
    rect.top + (rect.bottom - rect.top) / 2
}

/// Draws a status row, nudging only the text by `text_dy`.
///
/// The status dot follows the same line as the text; the Cast target row uses
/// the shift to line its label up with the submenu arrow, which Windows draws
/// centred on the item rectangle while `DrawText` centres the whole line box
/// (ascent plus descent), leaving the glyphs a couple of pixels lower.
unsafe fn draw_menu_status_shifted(hdc: isize, rect: &RECT, row: &MenuRow, text_dy: i32) {
    let pad = scale(16);
    // Every icon shares one centre line (x = 24): header logo, status dots and
    // action glyphs. Labels start at x = 40, an 8 px gap after the 16 px icons.
    let mid = text_mid(rect) + text_dy;
    draw_status_dot(hdc, rect.left + scale(24), mid, row.dot);

    // The label keeps its natural width; a long media title is ellipsized
    // instead of squeezing "Media server" into an unreadable stub.
    let label_w = text_width(hdc, MENU_FONT_BODY.load(Ordering::Relaxed), &row.label);
    let max_detail = (rect.right - rect.left - pad * 2 - scale(18) - label_w - scale(10))
        .max(scale(48));
    let detail_w = text_width(hdc, MENU_FONT_SMALL.load(Ordering::Relaxed), &row.detail)
        .min(scale(204))
        .min(max_detail);
    let detail_left = rect.right - pad - detail_w;
    let label_left = rect.left + scale(40);
    let label_right = (detail_left - scale(10)).max(label_left);
    draw_text(
        hdc,
        &row.label,
        RECT {
            left: label_left,
            top: rect.top + text_dy,
            right: label_right,
            bottom: rect.bottom + text_dy,
        },
        MENU_FONT_BODY.load(Ordering::Relaxed),
        C_TEXT,
        DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    draw_text(
        hdc,
        &row.detail,
        RECT {
            left: detail_left,
            top: rect.top + text_dy,
            right: rect.right - pad,
            bottom: rect.bottom + text_dy,
        },
        MENU_FONT_SMALL.load(Ordering::Relaxed),
        C_MUTED,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
}

unsafe fn draw_menu_tv_target(hdc: isize, rect: &RECT, row: &MenuRow, selected: bool) {
    // Same layout as the other status rows: label on the left, the active TV
    // name right aligned against the menu's inner edge. Only when the submenu
    // arrow is actually shown (two or more TVs) is the text lifted a couple of
    // pixels so it lines up with the system-drawn arrow, which is centred on
    // the item rectangle.
    let has_submenu = TV_TARGETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len()
        >= 2;
    let text_dy = if has_submenu { -scale(2) } else { 0 };

    if selected {
        // Centre the wash on the glyphs, not on the raw item rectangle.
        // `DrawText` centres the whole line box, but the capitals sit about
        // one logical pixel above that centre, so the pill is nudged by
        // `text_dy` plus that offset (i.e. half the nudge) to look centred at
        // 100 % and at 150-200 %, where the text itself is lifted to line up
        // with the submenu arrow.
        let pill_dy = if has_submenu { -scale(1) } else { 0 };
        let (l, t, r, b) = (
            rect.left + scale(6),
            rect.top + scale(2) + pill_dy,
            rect.right - scale(6),
            rect.bottom - scale(2) + pill_dy,
        );
        round_rect_fill(hdc, l, t, r, b, scale(7), C_ACCENT_SOFT);
    }

    draw_menu_status_shifted(hdc, rect, row, text_dy);
}

unsafe fn draw_menu_action(hdc: isize, rect: &RECT, row: &MenuRow, selected: bool) {
    let quit = row.id == ID_TRAY_QUIT;
    if selected {
        let (l, t, r, b) = (
            rect.left + scale(6),
            rect.top + scale(2),
            rect.right - scale(6),
            rect.bottom - scale(2),
        );
        round_rect_fill(
            hdc,
            l,
            t,
            r,
            b,
            scale(7),
            if quit { C_DANGER_SOFT } else { C_ACCENT_SOFT },
        );
    }

    let icon_size = scale(16);
    let icon_x = rect.left + scale(16);
    let icon_y = text_mid(rect) - icon_size / 2;
    let icon_color = if quit && selected {
        C_DANGER
    } else if selected || row.checked {
        C_ACCENT
    } else {
        C_MUTED
    };
    draw_action_icon(hdc, row.id, icon_x, icon_y, icon_size, icon_color);

    let label_x = icon_x + icon_size + scale(8);
    let label_right = rect.right - scale(16) - if row.checked { scale(22) } else { 0 };
    draw_text(
        hdc,
        &row.label,
        RECT {
            left: label_x,
            top: rect.top,
            right: label_right,
            bottom: rect.bottom,
        },
        MENU_FONT_BODY.load(Ordering::Relaxed),
        if quit && selected { C_DANGER } else { C_TEXT },
        DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
}



/// Resolves the row behind an owner-draw item.
///
/// Ordinary rows pass `index + 1` as their item data. A popup item's data is
/// replaced by the submenu handle (or zero), so anything outside the model is
/// the TV row.
fn menu_row_for_item_data(data: usize) -> Option<MenuRow> {
    let rows = MENU_ROWS.lock().unwrap_or_else(|e| e.into_inner());
    if data >= 1 && data <= rows.len() {
        rows.get(data - 1).cloned()
    } else {
        rows.iter().find(|r| r.id == ID_TRAY_TV).cloned()
    }
}

unsafe fn draw_menu_row(dis: &DRAWITEMSTRUCT) {
    let Some(row) = menu_row_for_item_data(dis.item_data) else {
        return;
    };
    let row = &row;

    fill_rect(dis.hdc, &dis.rc_item, C_WHITE);
    match row.kind {
        RowKind::Header => draw_menu_header(dis.hdc, &dis.rc_item),
        RowKind::Status => {
            // Status rows are normally inert, but "Media server" is clickable
            // (it opens the Media library), so it needs the same hover wash as
            // the action rows to advertise that.
            if row.id == ID_TRAY_DLNA && dis.item_state & ODS_SELECTED != 0 {
                let (l, t, r, b) = (
                    dis.rc_item.left + scale(6),
                    dis.rc_item.top + scale(2),
                    dis.rc_item.right - scale(6),
                    dis.rc_item.bottom - scale(2),
                );
                round_rect_fill(dis.hdc, l, t, r, b, scale(7), C_ACCENT_SOFT);
            }
            draw_menu_status(dis.hdc, &dis.rc_item, row)
        }
        RowKind::Action => {
            let selected = dis.item_state & ODS_SELECTED != 0;
            // Special handling for the Cast target row
            if row.id == ID_TRAY_TV {
                draw_menu_tv_target(dis.hdc, &dis.rc_item, row, selected);
            } else {
                draw_menu_action(dis.hdc, &dis.rc_item, row, selected);
            }
        }
        RowKind::Separator => {
            let y = dis.rc_item.top + (dis.rc_item.bottom - dis.rc_item.top) / 2;
            fill_rect(
                dis.hdc,
                &RECT {
                    left: dis.rc_item.left + scale(12),
                    top: y,
                    right: dis.rc_item.right - scale(12),
                    bottom: y + scale(1).max(1),
                },
                C_BORDER,
            );
        }
        RowKind::Spacer => {}
    }
}

/// Collapses newlines and repeated spaces so a media title stays on one line.
fn clean_title(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Adds one TV to `targets` unless the same control URL is already listed.
fn push_tv(targets: &mut Vec<TvTarget>, name: &str, control_url: &str) {
    let url = control_url.trim();
    if url.is_empty() || targets.iter().any(|t| t.control_url == url) {
        return;
    }
    let (host, port) = match reqwest::Url::parse(url) {
        Ok(parsed) => (
            parsed.host_str().unwrap_or_default().to_string(),
            parsed.port(),
        ),
        Err(_) => (String::new(), None),
    };
    let label = name.trim();
    targets.push(TvTarget {
        id: ID_TRAY_TV_BASE + targets.len(),
        name: if label.is_empty() {
            url.to_string()
        } else {
            label.to_string()
        },
        control_url: url.to_string(),
        host,
        port,
    });
}

/// TVs offered by the tray: the cached discovery list plus the saved target.
fn tv_targets(cfg: Option<&crate::config::AppConfig>) -> Vec<TvTarget> {
    let path = std::env::temp_dir().join("stream_to_player_devices.txt");
    let mut targets: Vec<TvTarget> = Vec::new();

    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            if targets.len() >= ID_TRAY_TV_MAX {
                break;
            }
            if let Some((name, url)) = line.split_once('\t') {
                push_tv(&mut targets, name, url);
            }
        }
    }

    // The saved target must stay selectable even before a discovery run.
    if let Some(cfg) = cfg {
        let url = cfg.dlna_control_url.trim();
        if !url.is_empty() {
            let name = if cfg.dlna_friendly_name.trim().is_empty() {
                cfg.dlna_host.trim()
            } else {
                cfg.dlna_friendly_name.trim()
            };
            push_tv(&mut targets, name, url);
        }
    }

    targets.truncate(ID_TRAY_TV_MAX);
    targets
}

/// Builds the menu model from live state. The owner-draw callbacks look rows up
/// by their index, so the model must stay alive until `TrackPopupMenu` returns.
fn build_menu_rows() -> Vec<MenuRow> {
    let beacon = crate::status::snapshot();
    let player_active = crate::native_host::any_player_running() || beacon.players;
    let proxy_session = crate::hls_proxy::proxy_session_active() || beacon.proxy_session;
    let proxy_server = crate::hls_proxy::proxy_active() || beacon.proxy_server;
    let dlna_server = crate::mediaserver::is_running() || beacon.dlna;
    let remux_active = crate::mkv_remux::remux_active() || beacon.remux;
    // Green only when the TV actually answered a SOAP request (the poller
    // refreshes this every minute, the cast keepalive every ten seconds).
    let tv_link = crate::dlna::is_dlna_available() || beacon.tv_link;
    // Prefer the in-process value: the beacon can lag by up to two seconds.
    let playback_title = {
        let local = crate::status::playback_title();
        if local.is_empty() {
            clean_title(&beacon.playback_title)
        } else {
            clean_title(&local)
        }
    };
    let stream_title = {
        let local = crate::status::stream_title();
        if local.is_empty() {
            clean_title(&beacon.stream_title)
        } else {
            clean_title(&local)
        }
    };

    let cfg = read_config();
    let registered = cfg.as_ref().map(|c| c.firefox_registered).unwrap_or(false);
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
    let lan_ip = cfg
        .as_ref()
        .map(|c| c.computer_ip.trim().to_string())
        .filter(|ip| !ip.is_empty())
        .unwrap_or_else(crate::config::detect_lan_ip);
    let folder_count = cfg.as_ref().map(|c| c.media_folders.len()).unwrap_or(0);
    let folder_text = match folder_count {
        0 => "no folders".to_string(),
        1 => "1 folder".to_string(),
        n => format!("{n} folders"),
    };

    let mut rows = Vec::with_capacity(10);
    rows.push(MenuRow {
        kind: RowKind::Header,
        id: ID_TRAY_APP_TITLE,
        label: String::new(),
        detail: String::new(),
        dot: DotKind::Idle,
        checked: false,
    });
    rows.push(MenuRow {
        kind: RowKind::Separator,
        id: 0,
        label: String::new(),
        detail: String::new(),
        dot: DotKind::Idle,
        checked: false,
    });

    let (tv_detail, tv_dot) = if tv_name.is_empty() {
        ("not selected".to_string(), DotKind::Idle)
    } else if tv_link {
        (tv_name, DotKind::Active)
    } else {
        (tv_name, DotKind::Idle)
    };

    // Cast target row: shows the active TV; hovering opens the TV list.
    let tvs = tv_targets(cfg.as_ref());
    *TV_TARGETS.lock().unwrap_or_else(|e| e.into_inner()) = tvs.clone();

    rows.push(MenuRow {
        kind: RowKind::Action,
        id: ID_TRAY_TV,
        label: "Cast target".to_string(),
        detail: tv_detail,
        dot: tv_dot,
        checked: false,
    });

    rows.push(MenuRow {
        kind: RowKind::Status,
        id: ID_TRAY_PLAYER,
        label: "Playback".to_string(),
        detail: if player_active {
            if playback_title.is_empty() {
                "playing".to_string()
            } else {
                playback_title
            }
        } else {
            "nothing playing".to_string()
        },
        dot: if player_active {
            DotKind::Busy
        } else {
            DotKind::Idle
        },
        checked: false,
    });

    // The listener and the HLS session are one subsystem; a single row avoids
    // the old "Proxy idle / Server ready" contradiction. The dot reflects the
    // listener, the text distinguishes an idle server from an active stream.
    let proxy_port = crate::hls_proxy::proxy_port();
    let (proxy_detail, proxy_dot) = if proxy_session {
        let detail = if stream_title.is_empty() {
            match proxy_port {
                Some(p) => format!("streaming · {lan_ip}:{p}"),
                None => "streaming".to_string(),
            }
        } else {
            stream_title
        };
        (detail, DotKind::Busy)
    } else if proxy_server {
        (
            match proxy_port {
                Some(p) => format!("ready · {lan_ip}:{p}"),
                None => "ready".to_string(),
            },
            DotKind::Active,
        )
    } else {
        ("off".to_string(), DotKind::Idle)
    };
    rows.push(MenuRow {
        kind: RowKind::Status,
        id: ID_TRAY_PROXY,
        label: "Streaming".to_string(),
        detail: proxy_detail,
        dot: proxy_dot,
        checked: false,
    });

    let (dlna_detail, dlna_dot) = if dlna_server {
        (
            match crate::mediaserver::http_port() {
                Some(p) => format!("{folder_text} · {lan_ip}:{p}"),
                None => folder_text,
            },
            DotKind::Active,
        )
    } else {
        ("off".to_string(), DotKind::Idle)
    };
    rows.push(MenuRow {
        kind: RowKind::Status,
        id: ID_TRAY_DLNA,
        label: "Media server".to_string(),
        detail: dlna_detail,
        dot: dlna_dot,
        checked: false,
    });
    if remux_active {
        rows.push(MenuRow {
            kind: RowKind::Status,
            id: ID_TRAY_REMUX,
            label: "Remux".to_string(),
            detail: "working".to_string(),
            dot: DotKind::Working,
            checked: false,
        });
    }

    rows.push(MenuRow {
        kind: RowKind::Separator,
        id: 0,
        label: String::new(),
        detail: String::new(),
        dot: DotKind::Idle,
        checked: false,
    });
    if !registered {
        rows.push(MenuRow {
            kind: RowKind::Action,
            id: ID_TRAY_REGISTER,
            label: "Register in Firefox".to_string(),
            detail: String::new(),
            dot: DotKind::Idle,
            checked: false,
        });
        rows.push(MenuRow {
            kind: RowKind::Separator,
            id: 0,
            label: String::new(),
            detail: String::new(),
            dot: DotKind::Idle,
            checked: false,
        });
    }
    rows.push(MenuRow {
        kind: RowKind::Action,
        id: ID_TRAY_QUIT,
        label: "Exit".to_string(),
        detail: String::new(),
        dot: DotKind::Idle,
        checked: false,
    });
    // A small breathing room under the last action; a full side inset reads
    // as an empty strip at this menu height.
    rows.push(MenuRow {
        kind: RowKind::Spacer,
        id: 0,
        label: String::new(),
        detail: String::new(),
        dot: DotKind::Idle,
        checked: false,
    });
    rows
}

/// Creates the popup menu and the white background brush it owns.
/// Returns (main_menu, background_brush, tv_submenu_or_zero)
unsafe fn build_tray_menu() -> (isize, isize, isize) {
    let h_menu = CreatePopupMenu();
    if h_menu == 0 {
        return (0, 0, 0);
    }

    let rows = build_menu_rows();
    *MENU_ROWS.lock().unwrap_or_else(|e| e.into_inner()) = rows.clone();
    ensure_menu_fonts();

    let background = CreateSolidBrush(C_WHITE);
    let info = MENUINFO {
        cb_size: std::mem::size_of::<MENUINFO>() as u32,
        f_mask: MIM_BACKGROUND | MIM_STYLE,
        dw_style: MNS_NOCHECK,
        cy_max: 0,
        hbr_back: background,
        dw_context_help_id: 0,
        dw_menu_data: 0,
    };
    SetMenuInfo(h_menu, &info);

    let mut tv_submenu: isize = 0;
    TV_SUBMENU.store(0, Ordering::SeqCst);

    for (index, row) in rows.iter().enumerate() {
        let mut flags = MF_OWNERDRAW;
        // Status rows are informational; the media server row is the one
        // exception because a click opens the Media library dialog.
        if row.kind != RowKind::Action && row.id != ID_TRAY_DLNA {
            flags |= MF_DISABLED;
        }
        if row.checked {
            flags |= MF_CHECKED;
        }

        // The TV row owns a real submenu so Windows opens it beside the main
        // menu on hover and keeps the parent menu visible while it is shown.
        if row.id == ID_TRAY_TV {
            let tvs = TV_TARGETS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if tvs.len() >= 2 {
                tv_submenu = CreatePopupMenu();
                if tv_submenu != 0 {
                    let sub_info = MENUINFO {
                        cb_size: std::mem::size_of::<MENUINFO>() as u32,
                        f_mask: MIM_BACKGROUND,
                        dw_style: 0,
                        cy_max: 0,
                        hbr_back: background,
                        dw_context_help_id: 0,
                        dw_menu_data: 0,
                    };
                    SetMenuInfo(tv_submenu, &sub_info);

                    let current_url = read_config()
                        .map(|c| c.dlna_control_url.trim().to_string())
                        .unwrap_or_default();
                    for tv in tvs.iter() {
                        let mut sub_flags = 0u32;
                        if tv.control_url == current_url {
                            sub_flags |= MF_CHECKED;
                        }
                        let label = to_wide_null(&tv.name);
                        AppendMenuW(tv_submenu, sub_flags, tv.id, label.as_ptr());
                    }

                    flags |= MF_POPUP;
                    AppendMenuW(
                        h_menu,
                        flags,
                        tv_submenu as usize,
                        (index + 1) as *const u16,
                    );
                    TV_SUBMENU.store(tv_submenu, Ordering::SeqCst);
                    continue;
                }
            }
        }

        AppendMenuW(h_menu, flags, row.id, (index + 1) as *const u16);
    }
    (h_menu, background, tv_submenu)
}

unsafe fn show_tray_menu(hwnd: isize) {
    let (h_menu, background, tv_submenu) = build_tray_menu();
    if h_menu == 0 {
        return;
    }

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(
        h_menu,
        TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, 0, 0, 0);
    DestroyMenu(h_menu);
    if tv_submenu != 0 {
        DestroyMenu(tv_submenu);
    }
    TV_SUBMENU.store(0, Ordering::SeqCst);
    if background != 0 {
        DeleteObject(background);
    }
    MENU_ROWS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    destroy_menu_fonts();
}

/// Runs a full SSDP sweep in the background.
///
/// A click on "Cast target" is the manual refresh: it rewrites the cached TV
/// list, so the next time the menu opens the submenu reflects what is actually
/// on the LAN. A cast in progress is not touched.
fn request_tv_rescan() {
    if TV_RESCAN_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(cfg_mgr) = CONFIG.get().cloned() else {
        TV_RESCAN_RUNNING.store(false, Ordering::SeqCst);
        return;
    };
    std::thread::spawn(move || {
        crate::logging::log_line("tray: forced TV rescan");
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => match rt.block_on(crate::dlna::discover_all_dlna(&cfg_mgr)) {
                Ok(devices) => crate::logging::log_line(&format!(
                    "tray: forced TV rescan found {} device(s)",
                    devices.len()
                )),
                Err(e) => crate::logging::log_line(&format!(
                    "tray: forced TV rescan failed: {e}"
                )),
            },
            Err(e) => crate::logging::log_line(&format!(
                "tray: forced TV rescan runtime failed: {e}"
            )),
        }
        TV_RESCAN_RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Persists a newly selected TV and, when a cast is live, moves it there.
///
/// The tray runs on a plain thread, so the config write and the DLNA handover
/// happen on a short-lived runtime of their own.
fn switch_tv(id: usize) {
    let target = TV_TARGETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|t| t.id == id)
        .cloned();
    let Some(target) = target else {
        return;
    };
    let Some(cfg_mgr) = CONFIG.get().cloned() else {
        return;
    };

    let old = read_config()
        .map(|c| c.dlna_control_url)
        .unwrap_or_default();
    if old == target.control_url {
        return;
    }

    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };

        rt.block_on(async move {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            let chosen = target.clone();
            cfg_mgr
                .update(|c| {
                    c.dlna_control_url = chosen.control_url.clone();
                    c.dlna_friendly_name = chosen.name.clone();
                    if !chosen.host.is_empty() {
                        c.dlna_host = chosen.host.clone();
                    }
                    if chosen.port.is_some() {
                        c.dlna_port = chosen.port;
                    }
                    c.dlna_last_discovered = now;
                })
                .await
                .ok();

            crate::logging::log_line(&format!(
                "tray: switch TV -> '{}' {}",
                target.name, target.control_url
            ));

            if crate::hls_proxy::proxy_session_active() {
                if let Some(proxy_url) = crate::hls_proxy::current_proxy_url() {
                    let title = crate::status::stream_title();
                    let title = if title.trim().is_empty() {
                        "Video".to_string()
                    } else {
                        title
                    };
                    if !old.is_empty() {
                        let _ = crate::dlna::dlna_stop_target(&old).await;
                        crate::dlna::stop_keepalive_for_target(&old).await;
                    }
                    let result = crate::dlna::dlna_cast(
                        &cfg_mgr,
                        proxy_url,
                        &title,
                        Some(&target.control_url),
                    )
                    .await;
                    let ok = result
                        .get("success")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    crate::logging::log_line(&format!("tray: switch cast success={ok}"));
                }
            } else {
                let _ = crate::dlna::check_dlna_availability(&target.control_url).await;
            }
        });
    });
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

/// Brings the task dialog to the foreground and keeps it there for the short
/// lifetime of the confirmation, even when the tray menu was dismissed by a
/// click that did not hand our process the foreground lock.
unsafe extern "system" fn confirm_callback(
    hwnd: isize,
    msg: u32,
    _w_param: usize,
    _l_param: isize,
    _data: isize,
) -> i32 {
    if msg == TDN_CREATED {
        // The task dialog reuses the main icon for its title bar; swap in the
        // application icon so the caption matches the Media library dialog.
        let icon = LoadIconW(GetModuleHandleW(std::ptr::null()), 1 as *const u16);
        if icon != 0 {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG, icon);
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL, icon);
        }
        SetForegroundWindow(hwnd);
        BringWindowToTop(hwnd);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );
    }
    0
}

/// Asks before an exit that would kill active playback or a remux job.
///
/// Uses the native Windows task dialog (Common Controls v6), so the prompt has
/// the same rounded, light chrome as the rest of Windows 11 instead of a
/// custom-drawn look-alike.
unsafe fn confirm_quit(_hwnd: isize) -> bool {
    let title = to_wide_null("Stream to Player");
    let instruction = to_wide_null("Exit Stream to Player?");
    let content = to_wide_null(
        "Playback is active. Stopping it will end the current cast and close the app.",
    );
    let exit_text = to_wide_null("Exit");
    let cancel_text = to_wide_null("Cancel");

    let buttons = [
        TASKDIALOG_BUTTON {
            n_button_id: CONFIRM_BUTTON_EXIT,
            psz_button_text: exit_text.as_ptr(),
        },
        TASKDIALOG_BUTTON {
            n_button_id: CONFIRM_BUTTON_CANCEL,
            psz_button_text: cancel_text.as_ptr(),
        },
    ];

    let config = TASKDIALOGCONFIG {
        cb_size: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        hwnd_parent: 0,
        h_instance: GetModuleHandleW(std::ptr::null()),
        dw_flags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT,
        dw_common_buttons: 0,
        psz_window_title: title.as_ptr(),
        h_main_icon: TD_WARNING_ICON,
        psz_main_instruction: instruction.as_ptr(),
        psz_content: content.as_ptr(),
        c_buttons: buttons.len() as u32,
        p_buttons: buttons.as_ptr(),
        // Enter and the initial focus both resolve to the safe choice.
        n_default_button: CONFIRM_BUTTON_CANCEL,
        c_radio_buttons: 0,
        p_radio_buttons: std::ptr::null(),
        n_default_radio_button: 0,
        psz_verification_text: std::ptr::null(),
        psz_expanded_information: std::ptr::null(),
        psz_expanded_control_text: std::ptr::null(),
        psz_collapsed_control_text: std::ptr::null(),
        h_footer_icon: 0,
        psz_footer: std::ptr::null(),
        pf_callback: Some(confirm_callback),
        lp_callback_data: 0,
        cx_width: 0,
    };

    let mut button: i32 = CONFIRM_BUTTON_CANCEL;
    let hr = TaskDialogIndirect(
        &config,
        &mut button,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    );
    crate::logging::log_line(&format!(
        "confirm: task dialog hr=0x{:08X} button={button}",
        hr as u32
    ));
    if hr >= 0 {
        return button == CONFIRM_BUTTON_EXIT;
    }

    // Pre-Vista fallback: keep the confirmation usable even without
    // Common Controls v6.
    let text = to_wide_null("Playback is active. Stop it and quit Stream to Player?");
    MessageBoxW(0, text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONWARNING) == IDYES
}
unsafe extern "system" fn tray_window_proc(
    hwnd: isize,
    msg: u32,
    w_param: usize,
    l_param: isize,
) -> isize {
    match msg {
        WM_TRAY_ICON => {
            let event = (l_param & 0xFFFF) as u32;

            // A left double-click is the usual shortcut to the main window.
            if event == WM_LBUTTONDBLCLK {
                if let Some(cfg) = CONFIG.get() {
                    crate::media_library::open_media_library(cfg.clone());
                }
                return 0;
            }

            // Right-click, or Enter on a keyboard-focused tray icon.
            if event == WM_RBUTTONUP || event == NIN_KEYSELECT {
                show_tray_menu(hwnd);
            }
            0
        }
        WM_MEASUREITEM => {
            let measure = &mut *(l_param as *mut MEASUREITEMSTRUCT);
            if measure.ctl_type == ODT_MENU {
                if let Some(row) = menu_row_for_item_data(measure.item_data) {
                    measure.item_width = scale(MENU_W) as u32;
                    measure.item_height = scale(row.height()) as u32;
                }
            }
            1
        }
        WM_DRAWITEM => {
            let draw = &*(l_param as *const DRAWITEMSTRUCT);
            if draw.ctl_type == ODT_MENU {
                draw_menu_row(draw);
            }
            1
        }
        WM_INITMENUPOPUP => {
            // Opening the Cast target submenu is the multi-TV form of the
            // manual refresh; keep it in the background so the menu stays
            // responsive.
            let submenu = TV_SUBMENU.load(Ordering::SeqCst);
            if submenu != 0 && w_param as isize == submenu {
                request_tv_rescan();
            }
            0
        }
        WM_COMMAND => {
            let cmd_id = w_param & 0xFFFF;
            if cmd_id == ID_TRAY_DLNA {
                // "Media server" is clickable and opens the shared-folder
                // library; everything else on that row is live status.
                if let Some(cfg) = CONFIG.get() {
                    crate::media_library::open_media_library(cfg.clone());
                }
            } else if cmd_id == ID_TRAY_AUTOSTART {
                let enabled = crate::firefox::is_autostart_enabled();
                let _ = crate::firefox::set_autostart(!enabled);
            } else if cmd_id == ID_TRAY_REGISTER {
                if crate::firefox::register_native_host().is_ok() {
                    mark_firefox_registered();
                }
            } else if cmd_id == ID_TRAY_TV {
                // With one TV there is no submenu, so the click lands here:
                // force a fresh SSDP sweep. With two or more TVs the submenu
                // opens instead and WM_INITMENUPOPUP runs the same sweep.
                request_tv_rescan();
            } else if (ID_TRAY_TV_BASE..ID_TRAY_TV_BASE + ID_TRAY_TV_MAX).contains(&cmd_id) {
                switch_tv(cmd_id);
            } else if cmd_id == ID_TRAY_QUIT {
                crate::logging::log_line(&format!(
                    "tray: quit requested busy={}",
                    playback_busy()
                ));
                if !playback_busy() || confirm_quit(hwnd) {
                    crate::logging::log_line("tray: exiting");
                    DestroyWindow(hwnd);
                } else {
                    crate::logging::log_line("tray: quit cancelled");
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
    let _ = APP_NAME.set(app_name.clone());
    let _ = APP_VERSION.set(app_version.clone());
    let _ = CONFIG.set(cfg_mgr);

    std::thread::spawn(move || unsafe {
        let dpi = GetDpiForSystem();
        MENU_DPI.store(if dpi == 0 { 96 } else { dpi }, Ordering::Relaxed);
        let class_name = to_wide_null("StreamToPlayerTrayClass");
        let h_instance = GetModuleHandleW(std::ptr::null());

        // Load application icon compiled into the binary
        let h_icon = LoadIconW(h_instance, 1 as _);
        // The header draws the icon 1:1 at 24 logical pixels; ask Windows for
        // that exact size instead of stretching the 32 px tray icon.
        let menu_icon = LoadImageW(
            h_instance,
            1 as *const u16,
            IMAGE_ICON,
            scale(24),
            scale(24),
            0,
        );
        MENU_ICON.store(
            if menu_icon != 0 { menu_icon } else { h_icon },
            Ordering::Relaxed,
        );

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

        let atom = RegisterClassExW(&wnd_class);
        crate::logging::log_line(&format!(
            "tray: RegisterClassExW atom={atom} err={:?}",
            std::io::Error::last_os_error()
        ));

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
            crate::logging::log_line(&format!(
                "tray: CreateWindowExW failed: {:?}",
                std::io::Error::last_os_error()
            ));
            return;
        }
        crate::logging::log_line(&format!("tray: message window hwnd={hwnd}"));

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
