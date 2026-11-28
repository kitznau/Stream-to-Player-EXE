@echo off
setlocal enabledelayedexpansion

:: ============================================================================
:: Stream-to-Player Quick Release Build Script
::
:: Educational notes:
:: - Checks if the Rust toolchain (cargo) is available in PATH.
:: - Compiles the project with maximum optimizations and LTO (--release).
:: - Automatically copies the resulting binary with embedded icon to the parent folder.
:: ============================================================================

title Building Stream-to-Player (Release)...

echo [1/3] Checking Rust toolchain...
where cargo >nul 2>nul
if %errorlevel% neq 0 (
    echo [ERROR] 'cargo' not found in PATH. Please install Rust from https://rustup.rs/
    pause
    exit /b 1
)

echo [2/3] Compiling optimized release binary with embedded icon...
cargo build --release
if %errorlevel% neq 0 (
    echo [ERROR] Build failed. Review compiler messages above.
    pause
    exit /b %errorlevel%
)

echo [3/3] Deploying binary...
set "TARGET_EXE=target\release\stream-to-player.exe"
set "DEST_EXE=..\Stream-to-Player.exe"

if exist "%TARGET_EXE%" (
    copy /y "%TARGET_EXE%" "%DEST_EXE%" >nul
    echo.
    echo ============================================================
    echo SUCCESS: Built and deployed to:
    echo %cd%\%DEST_EXE%
    echo ============================================================
) else (
    echo [WARNING] Binary created at %TARGET_EXE%, but failed to copy to parent directory.
)

echo.
pause
