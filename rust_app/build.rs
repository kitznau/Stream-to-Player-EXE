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

    // Common Controls v6 is what makes the modern `TaskDialogIndirect` API
    // available; without this manifest comctl32 v5 is loaded and the exit
    // confirmation would fall back to the classic MessageBox look.
    res.set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#,
    );

    if let Err(e) = res.compile() {
        eprintln!("cargo:warning=Failed to compile Windows resources: {}", e);
    }
}

#[cfg(not(windows))]
fn main() {}
