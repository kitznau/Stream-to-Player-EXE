//! Persistent diagnostics for the background app.
//!
//! The release binary is built as a Windows GUI subsystem executable, so
//! `stderr` is discarded and a panic would otherwise leave no trace. This
//! module installs a panic hook plus a last-chance native exception filter,
//! and exposes a tiny append-only log that the cast/proxy lifecycle uses.
//!
//! Logs live next to the other per-user state in `%TEMP%`:
//! - `stream_to_player.log`      — normal lifecycle and panic messages
//! - `stream_to_player_crash.log` — native exception records

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_LOCK: Mutex<()> = Mutex::new(());

fn log_path() -> PathBuf {
    std::env::temp_dir().join("stream_to_player.log")
}

fn crash_path() -> PathBuf {
    std::env::temp_dir().join("stream_to_player_crash.log")
}

/// UTC timestamp like `2026-12-06 14:05:09.123`.
fn timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as i64;
    let millis = now.subsec_millis();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as i64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millis:03}Z"
    )
}

/// Appends one timestamped line to the diagnostic log.
pub fn log_line(message: &str) {
    // `unwrap_or_else` keeps a poisoned mutex from turning logging into a
    // second panic; the log is best-effort.
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if let Ok(meta) = std::fs::metadata(log_path()) {
        if meta.len() > 4 * 1024 * 1024 {
            let _ = std::fs::remove_file(log_path());
        }
    }

    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        let _ = writeln!(file, "[{}] {}", timestamp(), message);
    }
}

/// Writes a native crash record without taking the log mutex (the faulting
/// thread may already hold it).
fn write_crash(message: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crash_path())
    {
        let _ = writeln!(file, "[{}] {}", timestamp(), message);
    }
}

/// Installs the panic hook and the native exception filter. Idempotent.
pub fn install_crash_handlers() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_string()
            };
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "<unknown>".to_string());
            let thread = std::thread::current()
                .name()
                .unwrap_or("<unnamed>")
                .to_string();

            log_line(&format!(
                "PANIC thread='{thread}' at {location}: {message}"
            ));
            // The binary is stripped, but the backtrace still gives ordered
            // frame addresses that can be matched against a PDB if needed.
            let backtrace = std::backtrace::Backtrace::force_capture();
            log_line(&format!("PANIC backtrace:\n{backtrace}"));

            previous(info);
        }));

        install_native_filter();
    });
}

#[cfg(windows)]
fn install_native_filter() {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        SetUnhandledExceptionFilter, EXCEPTION_POINTERS,
    };

    unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        if !info.is_null() {
            let record = unsafe { (*info).ExceptionRecord };
            if !record.is_null() {
                let code = unsafe { (*record).ExceptionCode };
                let address = unsafe { (*record).ExceptionAddress } as usize;
                write_crash(&format!(
                    "NATIVE CRASH code=0x{code:08X} address=0x{address:X}"
                ));
            }
        }
        // EXCEPTION_CONTINUE_SEARCH: let Windows Error Reporting run too.
        0
    }

    unsafe {
        SetUnhandledExceptionFilter(Some(filter));
    }
}

#[cfg(not(windows))]
fn install_native_filter() {}
