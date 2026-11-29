//! Native DLNA Renderer Chooser
//!
//! Educational notes:
//! - When SSDP reports more than one MediaRenderer the user has to pick which
//!   device to cast to. The Python build simply took the first hit; this module
//!   presents a small native Win32 dialog instead.
//! - A standard `LISTBOX` is used (no owner-drawing) because it already gives
//!   keyboard navigation, double-click activation and smooth scrolling for
//!   free, which is exactly what a device picker needs.
//! - The dialog is modal to the caller by running its own message loop on a
//!   dedicated thread. `choose_device` blocks until the user confirms/cancels.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

static CHOOSER_OPEN: AtomicBool = AtomicBool::new(false);
static DEVICES: LazyLock<Mutex<Vec<String>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static SELECTED: LazyLock<Mutex<Option<usize>>> = LazyLock::new(|| Mutex::new(None));

const CLIENT_W: i32 = 420;
const CLIENT_H: i32 = 286;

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
    fn GetDlgItem(hDlg: isize, nIDDlgItem: i32) -> isize;
    fn GetSystemMetrics(nIndex: i32) -> i32;
    fn GetDpiForSystem() -> u32;
    fn GetModuleHandleW(lpModuleName: *const u16) -> isize;
    fn ShowWindow(hWnd: isize, nCmdShow: i32) -> i32;
    fn UpdateWindow(hWnd: isize) -> i32;
    fn SetForegroundWindow(hWnd: isize) -> i32;
    fn LoadCursorW(hInstance: isize, lpCursorName: *const u16) -> isize;
    fn AdjustWindowRectEx(lpRect: *mut RECT, dwStyle: u32, bMenu: i32, dwExStyle: u32) -> i32;
    fn SendMessageW(hWnd: isize, Msg: u32, wParam: usize, lParam: isize) -> isize;
    fn SetBkMode(hdc: isize, mode: i32) -> i32;
    fn BeginPaint(hWnd: isize, lpPaint: *mut PAINTSTRUCT) -> isize;
    fn EndPaint(hWnd: isize, lpPaint: *const PAINTSTRUCT) -> i32;
    fn GetClientRect(hWnd: isize, lpRect: *mut RECT) -> i32;
    fn FillRect(hdc: isize, lprc: *const RECT, hbr: isize) -> i32;
    fn SetFocus(hWnd: isize) -> isize;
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
    fn GetStockObject(index: i32) -> isize;
    fn DeleteObject(ho: isize) -> i32;
}

const IDC_ARROW: *const u16 = 32512 as *const u16;

const WS_OVERLAPPED: u32 = 0x00000000;
const WS_CAPTION: u32 = 0x00C00000;
const WS_SYSMENU: u32 = 0x00080000;
const WS_VISIBLE: u32 = 0x10000000;
const WS_CHILD: u32 = 0x40000000;
const WS_TABSTOP: u32 = 0x00010000;
const WS_BORDER: u32 = 0x00800000;
const WS_VSCROLL: u32 = 0x00200000;
const LBS_NOTIFY: u32 = 0x00000001;
const SS_LEFT: u32 = 0x00000000;
const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_PAINT: u32 = 0x000F;
const WM_COMMAND: u32 = 0x0111;
const WM_CTLCOLORSTATIC: u32 = 0x0138;
const WM_SETFONT: u32 = 0x0030;
const SW_SHOW: i32 = 5;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;

const IDOK: i32 = 1;
const IDCANCEL: i32 = 2;
const ID_LABEL: i32 = 100;
const ID_LIST: i32 = 101;
const ID_INFO: i32 = 102;

const LB_ADDSTRING: u32 = 0x0180;
const LB_SETCURSEL: u32 = 0x0186;
const LB_GETCURSEL: u32 = 0x0188;
const LBN_DBLCLK: u32 = 2;
const WHITE_BRUSH: i32 = 0;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn scale(value: i32, dpi: u32) -> i32 {
    ((value as i64 * dpi as i64 + 48) / 96) as i32
}

unsafe fn create_child(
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
    if font != 0 {
        SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
    }
    hwnd
}

unsafe extern "system" fn chooser_proc(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let brush = CreateSolidBrush(0x00FFFFFF);
            FillRect(hdc, &rc, brush);
            DeleteObject(brush);
            EndPaint(hwnd, &ps);
            0
        }
        WM_COMMAND => {
            let id = (w_param & 0xFFFF) as i32;
            let code = (w_param >> 16) as u32;
            if id == IDOK || (id == ID_LIST && code == LBN_DBLCLK) {
                let list = GetDlgItem(hwnd, ID_LIST);
                let sel = SendMessageW(list, LB_GETCURSEL, 0, 0);
                if sel >= 0 {
                    *SELECTED.lock().unwrap() = Some(sel as usize);
                    DestroyWindow(hwnd);
                }
            } else if id == IDCANCEL {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_CTLCOLORSTATIC => {
            // Blend the label text into the white dialog surface.
            let hdc = w_param as isize;
            SetBkMode(hdc, 1);
            GetStockObject(WHITE_BRUSH)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

/// Shows a modal device picker and blocks until the user chooses.
///
/// Returns the selected index, or `None` when cancelled. Only one chooser can
/// be open at a time; a second concurrent call returns `None` immediately.
pub fn choose_device(devices: &[String]) -> Option<usize> {
    if devices.is_empty() || CHOOSER_OPEN.swap(true, Ordering::SeqCst) {
        return None;
    }
    *DEVICES.lock().unwrap() = devices.to_vec();
    *SELECTED.lock().unwrap() = None;

    let dpi = unsafe { GetDpiForSystem() }.max(96);
    let s = |v: i32| scale(v, dpi);

    unsafe {
        let class_name = to_wide("StreamToPlayerDeviceChooser");
        let h_instance = GetModuleHandleW(std::ptr::null());

        let wnd_class = WNDCLASSEXW {
            cb_size: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfn_wnd_proc: chooser_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance,
            h_icon: 0,
            h_cursor: LoadCursorW(0, IDC_ARROW),
            h_br_background: 0,
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: 0,
        };
        RegisterClassExW(&wnd_class);

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: s(CLIENT_W),
            bottom: s(CLIENT_H),
        };
        AdjustWindowRectEx(&mut rect, style, 0, 0);
        let win_w = rect.right - rect.left;
        let win_h = rect.bottom - rect.top;
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let x = ((screen_w - win_w) / 2).max(0);
        let y = ((screen_h - win_h) / 2).max(0);

        let title = to_wide("Select DLNA Renderer");
        let hwnd = CreateWindowExW(
            0,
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
            CHOOSER_OPEN.store(false, Ordering::SeqCst);
            return None;
        }

        let face = to_wide("Segoe UI");
        let height = -((9 * dpi as i32 + 36) / 72);
        let font = CreateFontW(height, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
        let bold = CreateFontW(height, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());

        create_child(hwnd, "STATIC", "More than one DLNA renderer was found. Choose the TV to cast to:",
            ID_LABEL, s(18), s(16), s(CLIENT_W - 36), s(20), SS_LEFT, font);
        let list = create_child(hwnd, "LISTBOX", "", ID_LIST,
            s(18), s(44), s(CLIENT_W - 36), s(160),
            WS_BORDER | WS_VSCROLL | WS_TABSTOP | LBS_NOTIFY, font);
        create_child(hwnd, "STATIC", "Double-click a device or press OK.",
            ID_INFO, s(18), s(212), s(CLIENT_W - 36), s(18), SS_LEFT, font);

        for name in DEVICES.lock().unwrap().iter() {
            let wide = to_wide(name);
            SendMessageW(list, LB_ADDSTRING, 0, wide.as_ptr() as isize);
        }
        SendMessageW(list, LB_SETCURSEL, 0, 0);

        // Standard push buttons are fine here; the picker is transient.
        create_child(hwnd, "BUTTON", "Cancel", IDCANCEL,
            s(CLIENT_W - 196), s(CLIENT_H - 52), s(84), s(32),
            WS_TABSTOP | 0x00000000, font);
        create_child(hwnd, "BUTTON", "OK", IDOK,
            s(CLIENT_W - 104), s(CLIENT_H - 52), s(84), s(32),
            WS_TABSTOP | 0x00000001, bold);

        SetFocus(list);
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        SetForegroundWindow(hwnd);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &mut msg) != 0 {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        DeleteObject(font);
        DeleteObject(bold);
    }

    CHOOSER_OPEN.store(false, Ordering::SeqCst);
    *SELECTED.lock().unwrap()
}
