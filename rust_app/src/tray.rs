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
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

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
const MF_OWNERDRAW: u32 = 0x00000100;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const NIN_KEYSELECT: u32 = 0x0401;
const WM_MEASUREITEM: u32 = 0x002C;
const WM_DRAWITEM: u32 = 0x002B;
const ODT_MENU: u32 = 1;
const ODS_SELECTED: u32 = 0x0001;
const MB_YESNO: u32 = 0x00000004;
const MB_ICONQUESTION: u32 = 0x00000020;
const IDYES: i32 = 6;

// Owner-drawn menu surface, authored in 96-DPI logical units.
const MENU_W: i32 = 312;
const MENU_HEADER_H: i32 = 40;
const MENU_STATUS_H: i32 = 28;
const MENU_ACTION_H: i32 = 32;
const MENU_SEP_H: i32 = 7;
const MENU_BOTTOM_PAD: i32 = 4;

// Palette (COLORREF = 0x00BBGGRR), matching the settings window.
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
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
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

#[derive(Clone, Copy, PartialEq)]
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
    fn MessageBoxW(hWnd: isize, lpText: *const u16, lpCaption: *const u16, uType: u32) -> i32;
    fn GetDpiForSystem() -> u32;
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
        ID_TRAY_SETTINGS => draw_glyph(hdc, '\u{E713}', x, y, size, color),
        ID_TRAY_REGISTER => draw_glyph(hdc, '\u{E774}', x, y, size, color),
        ID_TRAY_QUIT => draw_glyph(hdc, '\u{E7E8}', x, y, size, color),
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
    let pad = scale(16);
    let mid = rect.top + (rect.bottom - rect.top) / 2;
    draw_status_dot(hdc, rect.left + pad + scale(4), mid, row.dot);

    // The label keeps its natural width; a long media title is ellipsized
    // instead of squeezing "Media server" into an unreadable stub.
    let label_w = text_width(hdc, MENU_FONT_BODY.load(Ordering::Relaxed), &row.label);
    let max_detail = (rect.right - rect.left - pad * 2 - scale(18) - label_w - scale(10))
        .max(scale(48));
    let detail_w = text_width(hdc, MENU_FONT_SMALL.load(Ordering::Relaxed), &row.detail)
        .min(scale(204))
        .min(max_detail);
    let detail_left = rect.right - pad - detail_w;
    let label_left = rect.left + pad + scale(18);
    let label_right = (detail_left - scale(10)).max(label_left);
    draw_text(
        hdc,
        &row.label,
        RECT {
            left: label_left,
            top: rect.top,
            right: label_right,
            bottom: rect.bottom,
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
            top: rect.top,
            right: rect.right - pad,
            bottom: rect.bottom,
        },
        MENU_FONT_SMALL.load(Ordering::Relaxed),
        C_MUTED,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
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
    let icon_y = rect.top + ((rect.bottom - rect.top) - icon_size) / 2;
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

    if row.checked {
        let check_size = scale(14);
        draw_glyph(
            hdc,
            '\u{E73E}',
            rect.right - scale(16) - check_size,
            rect.top + ((rect.bottom - rect.top) - check_size) / 2,
            check_size,
            C_ACCENT,
        );
    }
}

unsafe fn draw_menu_row(dis: &DRAWITEMSTRUCT) {
    let index = dis.item_data.saturating_sub(1);
    let rows = MENU_ROWS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(row) = rows.get(index) else {
        return;
    };

    fill_rect(dis.hdc, &dis.rc_item, C_WHITE);
    match row.kind {
        RowKind::Header => draw_menu_header(dis.hdc, &dis.rc_item),
        RowKind::Status => draw_menu_status(dis.hdc, &dis.rc_item, row),
        RowKind::Action => {
            let selected = dis.item_state & ODS_SELECTED != 0;
            draw_menu_action(dis.hdc, &dis.rc_item, row, selected);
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
    rows.push(MenuRow {
        kind: RowKind::Status,
        id: ID_TRAY_TV,
        label: "TV target".to_string(),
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
    rows.push(MenuRow {
        kind: RowKind::Action,
        id: ID_TRAY_SETTINGS,
        label: "Settings...".to_string(),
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
    }
    rows.push(MenuRow {
        kind: RowKind::Separator,
        id: 0,
        label: String::new(),
        detail: String::new(),
        dot: DotKind::Idle,
        checked: false,
    });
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
unsafe fn build_tray_menu() -> (isize, isize) {
    let h_menu = CreatePopupMenu();
    if h_menu == 0 {
        return (0, 0);
    }

    *MENU_ROWS.lock().unwrap_or_else(|e| e.into_inner()) = build_menu_rows();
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

    let rows = MENU_ROWS.lock().unwrap_or_else(|e| e.into_inner());
    for (index, row) in rows.iter().enumerate() {
        let mut flags = MF_OWNERDRAW;
        if row.kind != RowKind::Action {
            flags |= MF_DISABLED;
        }
        if row.checked {
            flags |= MF_CHECKED;
        }
        AppendMenuW(h_menu, flags, row.id, (index + 1) as *const u16);
    }
    (h_menu, background)
}

unsafe fn show_tray_menu(hwnd: isize) {
    let (h_menu, background) = build_tray_menu();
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
    if background != 0 {
        DeleteObject(background);
    }
    MENU_ROWS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    destroy_menu_fonts();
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
                    crate::settings::open_settings(cfg.clone());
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
                let index = measure.item_data.saturating_sub(1);
                let rows = MENU_ROWS.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(row) = rows.get(index) {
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
