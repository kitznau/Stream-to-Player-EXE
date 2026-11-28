//! Firefox Native Messaging Registration & VLC Detection
//!
//! Educational notes:
//! - Firefox Native Messaging requires a JSON manifest defining the executable path,
//!   communication protocol (`stdio`), and permitted extension UUIDs.
//! - On Windows, Mozilla Firefox locates native messaging hosts via the registry key:
//!   `HKEY_CURRENT_USER\Software\Mozilla\NativeMessagingHosts\<host_name>`
//!   pointing to the absolute path of the manifest JSON file.
//! - Uses the `winreg` crate for idiomatic and safe Windows Registry interaction.

use serde::Serialize;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MANIFEST_NAME: &str = "stream_player_opener";
pub const EXTENSION_UUID: &str = "{a1b2c3d4-e5f6-7890-abcd-ef1234569000}";

#[derive(Serialize)]
struct NativeManifest {
    name: &'static str,
    description: &'static str,
    path: String,
    #[serde(rename = "type")]
    msg_type: &'static str,
    allowed_extensions: Vec<&'static str>,
}

/// Registers the native host manifest on disk and registers it in the Windows Registry.
pub fn register_native_host() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let current_exe = std::env::current_exe()?;
    let base_dir = current_exe
        .parent()
        .ok_or("Cannot determine parent directory")?;
    let manifest_path = base_dir.join(format!("{}.json", MANIFEST_NAME));

    let manifest = NativeManifest {
        name: MANIFEST_NAME,
        description: "Stream to Player native host",
        path: current_exe.to_string_lossy().to_string(),
        msg_type: "stdio",
        allowed_extensions: vec![EXTENSION_UUID],
    };

    // 1. Serialize manifest file to disk with proper formatting
    let json_bytes = serde_json::to_vec_pretty(&manifest)?;
    let mut file = File::create(&manifest_path)?;
    file.write_all(&json_bytes)?;

    // 2. Register manifest in Windows Registry under HKEY_CURRENT_USER
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_WRITE};
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let subkey_path = format!(r"Software\Mozilla\NativeMessagingHosts\{}", MANIFEST_NAME);
        let (key, _) = hkcu.create_subkey_with_flags(&subkey_path, KEY_WRITE)?;

        let manifest_str = manifest_path.to_string_lossy().to_string();
        key.set_value("", &manifest_str)?;
    }

    Ok(manifest_path)
}

/// Probes Windows Registry and common filesystem locations for VLC player.
pub fn detect_vlc_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
        use winreg::RegKey;

        for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            let root = RegKey::predef(hive);
            if let Ok(key) = root.open_subkey_with_flags(r"SOFTWARE\VideoLAN\VLC", KEY_READ) {
                if let Ok(dir_str) = key.get_value::<String, _>("InstallDir") {
                    let cand = Path::new(&dir_str).join("vlc.exe");
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
    }

    // Common standard installation directories fallback
    let candidates = [
        r"C:\Program Files\VideoLAN\VLC\vlc.exe",
        r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe",
    ];

    for path_str in candidates {
        let p = PathBuf::from(path_str);
        if p.is_file() {
            return Some(p);
        }
    }

    None
}

/// Checks whether Windows Autostart (Run key in registry) is enabled for this application.
pub fn is_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", KEY_READ) {
            return key.get_value::<String, _>(crate::APP_NAME).is_ok();
        }
    }
    false
}

/// Enables or disables Windows Autostart by writing/removing the executable path in the registry.
pub fn set_autostart(enable: bool) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
        use winreg::RegKey;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu.create_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", KEY_SET_VALUE)?;
        if enable {
            let current_exe = std::env::current_exe()?;
            let exe_str = current_exe.to_string_lossy().to_string();
            key.set_value(crate::APP_NAME, &format!("\"{}\"", exe_str))?;
        } else {
            let _ = key.delete_value(crate::APP_NAME);
        }
    }
    Ok(())
}
