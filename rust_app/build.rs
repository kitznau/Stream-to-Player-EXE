//! Windows Resource Compilation Build Script
//!
//! Educational notes:
//! - Cargo build scripts (`build.rs`) run on the host system before compiling the crate.
//! - The `winres` crate invokes the Windows Resource Compiler (`rc.exe` in MSVC or `windres` in MinGW)
//!   to convert `.ico` files and version metadata into a `.res` / `.coff` object file.
//! - The linker subsequently incorporates this resource block directly into the final Portable Executable (PE),
//!   enabling Windows Explorer and taskbar icons without runtime filesystem dependencies.

#[cfg(windows)]
fn main() {
    let mut res = winres::WindowsResource::new();

    // Prefer icon in parent folder (EXE\icon.ico), fallback to current folder
    if std::path::Path::new(r"..\icon.ico").exists() {
        res.set_icon(r"..\icon.ico");
    } else if std::path::Path::new("icon.ico").exists() {
        res.set_icon("icon.ico");
    }

    res.set("ProductName", "Stream to Player");
    res.set("FileDescription", "Stream to Player Native Messaging Host");
    res.set("LegalCopyright", "Copyright (c) 2026");

    if let Err(e) = res.compile() {
        eprintln!("cargo:warning=Failed to compile Windows resources: {}", e);
    }
}

#[cfg(not(windows))]
fn main() {}
