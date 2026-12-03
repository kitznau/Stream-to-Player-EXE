//! Windows 11 File Explorer context menu command for Stream to Player.
//!
//! Implements the packaged-shell extension contract described in
//! "Add a File Explorer context menu command to a packaged desktop app":
//! a COM in-proc server exposing `IExplorerCommand`, activated through the
//! `com:SurrogateServer` entry of the sparse MSIX package (see
//! `rust_app/package/AppxManifest.xml`).
//!
//! `Invoke` starts the installed `Stream-to-Player.exe` with the selected
//! video path. The executable already knows how to cast a local file
//! (`auto_cast_local_file` in `main.rs`), and hands the cast over to the
//! running tray instance through the HLS proxy session.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::{GUID, HRESULT, IUnknown_Vtbl, Interface, PWSTR};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_NOINTERFACE,
    E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree, IClassFactory_Vtbl};
use windows::Win32::UI::Shell::{
    IEnumExplorerCommand_Vtbl, IExplorerCommand, IExplorerCommand_Vtbl, IShellItemArray, ECF_DEFAULT,
    ECF_HASSUBCOMMANDS, ECS_DISABLED, ECS_ENABLED, ECS_HIDDEN, SIGDN_FILESYSPATH,
};

/// CLSID shared with `AppxManifest.xml` (`com:Class/@Id` and `desktop5:Verb/@Clsid`).
const CLSID_CAST_COMMAND: GUID = GUID::from_u128(0x7e3c1a5b_2d4f_4b9a_9c81_6f2e5a0d3b47);
/// Canonical name reported to the shell (stable, unrelated to the CLSID).
const CANONICAL_CAST_COMMAND: GUID = GUID::from_u128(0x7e3c1a5b_2d4f_4b9a_9c81_6f2e5a0d3b48);
const IID_IUNKNOWN: GUID = GUID::from_u128(0x0000_0000_0000_0000_c000_000000000046);

const MENU_TITLE: &str = "Cast Video";
const MENU_TOOLTIP: &str = "Play this video on the TV with Stream to Player";

/// Keep in sync with `is_video_file()` in `src/config.rs` and the
/// `desktop5:ItemType` list in `rust_app/package/AppxManifest.xml`.
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "3gp", "ts", "mts",
    "m2ts", "vob", "ogv", "divx", "xvid", "rm", "rmvb", "asf", "m2v", "m1v", "dv", "f4v",
];

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn co_pwstr(value: &str) -> Result<PWSTR, HRESULT> {
    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        let ptr = CoTaskMemAlloc(bytes) as *mut u16;
        if ptr.is_null() {
            return Err(E_OUTOFMEMORY);
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        Ok(PWSTR(ptr))
    }
}

/// Appends a line to `%TEMP%\stp_context_menu.log`. The handler runs inside the
/// shell's surrogate host, which has no console, so this file is the only place
/// to see what the shell actually asked for.
fn log(message: &str) {
    use std::io::Write;

    let Ok(temp) = std::env::var("TEMP") else {
        return;
    };
    let path = std::path::Path::new(&temp).join("stp_context_menu.log");

    // Keep the diagnostic log tiny; it is only meant for troubleshooting.
    if let Ok(metadata) = std::fs::metadata(&path) {
        if metadata.len() > 64 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }

    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{message}");
    }
}

fn is_video(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            let ext = ext.to_ascii_lowercase();
            VIDEO_EXTENSIONS.contains(&ext.as_str())
        })
        .unwrap_or(false)
}

/// Absolute path of the installed executable, written by the installer into
/// `HKCU\Software\StreamToPlayer`.
fn exe_path() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = winreg::RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu.open_subkey("Software\\StreamToPlayer").ok()?;

    if let Ok(value) = key.get_value::<String, _>("CastExe") {
        if !value.is_empty() && std::path::Path::new(&value).is_file() {
            return Some(value);
        }
    }

    let dir = key.get_value::<String, _>("InstallDir").ok()?;
    for name in ["Stream-to-Player.exe", "stream-to-player.exe"] {
        let candidate = std::path::Path::new(&dir).join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn launch_cast(exe: &str, file: &str) {
    launch(exe, &[file]);
}

fn launch_cast_to_device(exe: &str, file: &str, control_url: &str) {
    launch(exe, &["--device", control_url, file]);
}

fn launch(exe: &str, args: &[&str]) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut command = std::process::Command::new(exe);
    command.args(args);
    if let Some(dir) = std::path::Path::new(exe).parent() {
        command.current_dir(dir);
    }
    // The host is a console binary; do not flash a console window from Explorer
    // and do not inherit the surrogate host's handles.
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command.creation_flags(CREATE_NO_WINDOW);
    let _ = command.spawn();
}

/// One TV offered as a child of the "Cast Video" command.
#[derive(Clone)]
struct DeviceTarget {
    name: String,
    control_url: String,
}

/// Device list cached by the application on every DLNA discovery
/// (`%TEMP%\stream_to_player_devices.txt`, one `name<TAB>control URL` line per
/// TV). Reading a file keeps the menu instant: a live SSDP scan takes several
/// seconds and the shell expects `EnumSubCommands` to return immediately.
fn cached_devices() -> Vec<DeviceTarget> {
    let Ok(temp) = std::env::temp_dir().into_os_string().into_string() else {
        return Vec::new();
    };
    let path = std::path::Path::new(&temp).join("stream_to_player_devices.txt");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };

    let mut devices: Vec<DeviceTarget> = Vec::new();
    for line in text.lines() {
        let Some((name, control_url)) = line.split_once('\t') else {
            continue;
        };
        let name = name.trim();
        let control_url = control_url.trim();
        if control_url.is_empty() || devices.iter().any(|d| d.control_url == control_url) {
            continue;
        }
        devices.push(DeviceTarget {
            name: if name.is_empty() {
                control_url.to_string()
            } else {
                name.to_string()
            },
            control_url: control_url.to_string(),
        });
        if devices.len() == 8 {
            break;
        }
    }
    devices
}

/// Collects file-system paths of the selected items.
unsafe fn selected_paths(items: *mut c_void) -> Vec<String> {
    if items.is_null() {
        return Vec::new();
    }

    let Some(array) = IShellItemArray::from_raw_borrowed(&items) else {
        return Vec::new();
    };
    let mut paths = Vec::new();

    let count = array.GetCount().unwrap_or(0);
    for index in 0..count {
        let Ok(item) = array.GetItemAt(index) else {
            continue;
        };
        let Ok(name) = item.GetDisplayName(SIGDN_FILESYSPATH) else {
            continue;
        };
        let text = name.to_string().unwrap_or_default();
        CoTaskMemFree(Some(name.0 as *const c_void));
        if !text.is_empty() {
            paths.push(text);
        }
    }

    paths
}

// ---------------------------------------------------------------------------
// IExplorerCommand implementation
// ---------------------------------------------------------------------------

#[repr(C)]
struct CastCommand {
    vtbl: *const IExplorerCommand_Vtbl,
    refs: AtomicU32,
    /// `None` for the top-level "Cast Video" command, `Some(..)` for a child of
    /// the "Cast to" submenu.
    device: Option<DeviceTarget>,
}

impl CastCommand {
    fn new(device: Option<DeviceTarget>) -> Self {
        Self {
            vtbl: &CAST_VTABLE,
            refs: AtomicU32::new(1),
            device,
        }
    }
}

/// Stable canonical name for a device child. The shell identifies commands by
/// this GUID, so it must not change between menu openings.
fn device_canonical(control_url: &str) -> GUID {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in control_url.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let base = CANONICAL_CAST_COMMAND.to_u128();
    GUID::from_u128((base & !0xffff_ffff_ffff_ffff) | hash as u128)
}

unsafe fn cast_from(this: *mut c_void) -> &'static CastCommand {
    &*(this as *const CastCommand)
}

unsafe extern "system" fn cast_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }

    let requested = *iid;
    if requested == IID_IUNKNOWN || requested == <IExplorerCommand as Interface>::IID {
        *out = this;
        cast_add_ref(this);
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn cast_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    cast_from(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn cast_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let command = cast_from(this);
    let remaining = command.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if remaining == 0 {
        drop(Box::from_raw(this as *mut CastCommand));
    }
    remaining
}

unsafe extern "system" fn cast_get_title(
    this: *mut c_void,
    _items: *mut c_void,
    out: *mut PWSTR,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let title = match cast_from(this).device.as_ref() {
        Some(device) => device.name.clone(),
        None => MENU_TITLE.to_string(),
    };
    match co_pwstr(&title) {
        Ok(value) => {
            *out = value;
            S_OK
        }
        Err(error) => error,
    }
}

unsafe extern "system" fn cast_get_icon(
    _this: *mut c_void,
    _items: *mut c_void,
    out: *mut PWSTR,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // "<exe>,0" asks the shell to use the application icon.
    let icon = exe_path()
        .map(|exe| format!("{},0", exe))
        .unwrap_or_default();
    if icon.is_empty() {
        *out = PWSTR::null();
        return E_NOTIMPL;
    }
    match co_pwstr(&icon) {
        Ok(value) => {
            *out = value;
            S_OK
        }
        Err(error) => error,
    }
}

unsafe extern "system" fn cast_get_tooltip(
    this: *mut c_void,
    _items: *mut c_void,
    out: *mut PWSTR,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let tooltip = match cast_from(this).device.as_ref() {
        Some(device) => format!("Play this video on {}", device.name),
        None => MENU_TOOLTIP.to_string(),
    };
    match co_pwstr(&tooltip) {
        Ok(value) => {
            *out = value;
            S_OK
        }
        Err(error) => error,
    }
}

unsafe extern "system" fn cast_get_canonical_name(
    this: *mut c_void,
    out: *mut GUID,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    *out = match cast_from(this).device.as_ref() {
        Some(device) => device_canonical(&device.control_url),
        None => CANONICAL_CAST_COMMAND,
    };
    S_OK
}

unsafe extern "system" fn cast_get_state(
    _this: *mut c_void,
    items: *mut c_void,
    _ok_to_be_slow: BOOL,
    out: *mut u32,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }

    // The manifest registers the verb for every item (`Type="*"`), so the
    // command itself has to disappear for anything that is not a video file.
    let has_exe = exe_path().is_some();
    if items.is_null() {
        *out = if has_exe {
            ECS_ENABLED.0 as u32
        } else {
            ECS_DISABLED.0 as u32
        };
        return S_OK;
    }

    let videos = selected_paths(items)
        .iter()
        .filter(|path| is_video(path))
        .count();
    log(&format!("GetState videos={videos} exe={has_exe}"));

    *out = if videos == 0 {
        ECS_HIDDEN.0 as u32
    } else if has_exe {
        ECS_ENABLED.0 as u32
    } else {
        ECS_DISABLED.0 as u32
    };
    S_OK
}

unsafe extern "system" fn cast_invoke(
    this: *mut c_void,
    items: *mut c_void,
    _bind_ctx: *mut c_void,
) -> HRESULT {
    if items.is_null() {
        return E_INVALIDARG;
    }

    let Some(exe) = exe_path() else {
        log("Invoke: no executable configured");
        return E_FAIL;
    };

    let device = cast_from(this).device.clone();

    for path in selected_paths(items) {
        if is_video(&path) {
            match &device {
                Some(target) => {
                    log(&format!(
                        "Invoke: launching {exe} with {path} on {}",
                        target.name
                    ));
                    launch_cast_to_device(&exe, &path, &target.control_url);
                }
                None => {
                    log(&format!("Invoke: launching {exe} with {path}"));
                    launch_cast(&exe, &path);
                }
            }
            return S_OK;
        }
    }

    log("Invoke: no video in selection");
    S_OK
}

unsafe extern "system" fn cast_get_flags(this: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let flags = if cast_from(this).device.is_none() && !cached_devices().is_empty() {
        // Only the root advertises the device submenu; children are leaves.
        (ECF_DEFAULT.0 | ECF_HASSUBCOMMANDS.0) as u32
    } else {
        ECF_DEFAULT.0 as u32
    };
    *out = flags;
    S_OK
}

unsafe extern "system" fn cast_enum_sub_commands(
    _this: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    *out = std::ptr::null_mut();

    let devices = cached_devices();
    if devices.is_empty() {
        return E_NOTIMPL;
    }
    log(&format!("EnumSubCommands: {} device(s)", devices.len()));

    let enumerator = Box::new(CommandEnumerator {
        vtbl: &ENUM_VTABLE,
        refs: AtomicU32::new(1),
        devices,
        index: 0,
    });
    *out = Box::into_raw(enumerator) as *mut c_void;
    S_OK
}

// ---------------------------------------------------------------------------
// IEnumExplorerCommand implementation (items of the "Cast to" submenu)
// ---------------------------------------------------------------------------

#[repr(C)]
struct CommandEnumerator {
    vtbl: *const IEnumExplorerCommand_Vtbl,
    refs: AtomicU32,
    devices: Vec<DeviceTarget>,
    index: usize,
}

#[allow(clippy::mut_from_ref)]
unsafe fn enumerator_from(this: *mut c_void) -> &'static mut CommandEnumerator {
    &mut *(this as *mut CommandEnumerator)
}

unsafe extern "system" fn enum_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }

    if *iid == IID_IUNKNOWN
        || *iid == <windows::Win32::UI::Shell::IEnumExplorerCommand as Interface>::IID
    {
        *out = this;
        enum_add_ref(this);
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn enum_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    enumerator_from(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn enum_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let enumerator = enumerator_from(this);
    let remaining = enumerator.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if remaining == 0 {
        drop(Box::from_raw(this as *mut CommandEnumerator));
    }
    remaining
}

unsafe extern "system" fn enum_next(
    this: *mut c_void,
    count: u32,
    out: *mut *mut c_void,
    fetched: *mut u32,
) -> HRESULT {
    if this.is_null() || out.is_null() {
        return E_POINTER;
    }

    let enumerator = enumerator_from(this);
    let mut produced = 0u32;
    for slot in 0..count as usize {
        if enumerator.index >= enumerator.devices.len() {
            break;
        }
        let command = CastCommand::new(Some(enumerator.devices[enumerator.index].clone()));
        *out.add(slot) = Box::into_raw(Box::new(command)) as *mut c_void;
        enumerator.index += 1;
        produced += 1;
    }

    if !fetched.is_null() {
        *fetched = produced;
    }
    if produced == count {
        S_OK
    } else {
        S_FALSE
    }
}

unsafe extern "system" fn enum_skip(this: *mut c_void, count: u32) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    let enumerator = enumerator_from(this);
    let target = enumerator.index.saturating_add(count as usize);
    if target > enumerator.devices.len() {
        enumerator.index = enumerator.devices.len();
        return S_FALSE;
    }
    enumerator.index = target;
    S_OK
}

unsafe extern "system" fn enum_reset(this: *mut c_void) -> HRESULT {
    if this.is_null() {
        return E_POINTER;
    }
    enumerator_from(this).index = 0;
    S_OK
}

unsafe extern "system" fn enum_clone(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    if this.is_null() || out.is_null() {
        return E_POINTER;
    }
    *out = std::ptr::null_mut();
    let enumerator = enumerator_from(this);
    let clone = Box::new(CommandEnumerator {
        vtbl: &ENUM_VTABLE,
        refs: AtomicU32::new(1),
        devices: enumerator.devices.clone(),
        index: enumerator.index,
    });
    *out = Box::into_raw(clone) as *mut c_void;
    S_OK
}

static ENUM_VTABLE: IEnumExplorerCommand_Vtbl = IEnumExplorerCommand_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: enum_query_interface,
        AddRef: enum_add_ref,
        Release: enum_release,
    },
    Next: enum_next,
    Skip: enum_skip,
    Reset: enum_reset,
    Clone: enum_clone,
};

static CAST_VTABLE: IExplorerCommand_Vtbl = IExplorerCommand_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: cast_query_interface,
        AddRef: cast_add_ref,
        Release: cast_release,
    },
    GetTitle: cast_get_title,
    GetIcon: cast_get_icon,
    GetToolTip: cast_get_tooltip,
    GetCanonicalName: cast_get_canonical_name,
    GetState: cast_get_state,
    Invoke: cast_invoke,
    GetFlags: cast_get_flags,
    EnumSubCommands: cast_enum_sub_commands,
};

// ---------------------------------------------------------------------------
// IClassFactory implementation
// ---------------------------------------------------------------------------

#[repr(C)]
struct CastClassFactory {
    vtbl: *const IClassFactory_Vtbl,
    refs: AtomicU32,
}

unsafe fn factory_from(this: *mut c_void) -> &'static CastClassFactory {
    &*(this as *const CastClassFactory)
}

unsafe extern "system" fn factory_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }

    let requested = *iid;
    if requested == IID_IUNKNOWN
        || requested == <windows::Win32::System::Com::IClassFactory as Interface>::IID
    {
        *out = this;
        factory_add_ref(this);
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn factory_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    factory_from(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn factory_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let factory = factory_from(this);
    let remaining = factory.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if remaining == 0 {
        drop(Box::from_raw(this as *mut CastClassFactory));
    }
    remaining
}

unsafe extern "system" fn factory_create_instance(
    _this: *mut c_void,
    outer: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }

    let command = Box::new(CastCommand {
        vtbl: &CAST_VTABLE,
        refs: AtomicU32::new(1),
        device: None,
    });
    let raw = Box::into_raw(command) as *mut c_void;
    let hr = cast_query_interface(raw, iid, out);
    cast_release(raw);
    hr
}

unsafe extern "system" fn factory_lock_server(_this: *mut c_void, _lock: BOOL) -> HRESULT {
    S_OK
}

static FACTORY_VTABLE: IClassFactory_Vtbl = IClassFactory_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: factory_query_interface,
        AddRef: factory_add_ref,
        Release: factory_release,
    },
    CreateInstance: factory_create_instance,
    LockServer: factory_lock_server,
};

// ---------------------------------------------------------------------------
// COM exports
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if clsid.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    *out = std::ptr::null_mut();

    if *clsid != CLSID_CAST_COMMAND {
        log("DllGetClassObject: unknown CLSID");
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    log("DllGetClassObject: creating factory");

    let factory = Box::new(CastClassFactory {
        vtbl: &FACTORY_VTABLE,
        refs: AtomicU32::new(1),
    });
    let raw = Box::into_raw(factory) as *mut c_void;
    let hr = factory_query_interface(raw, iid, out);
    factory_release(raw);
    hr
}

#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    // The shell keeps the module loaded for the lifetime of the surrogate host.
    S_FALSE
}
