@echo off
setlocal
cd /d "%~dp0"

where cargo >nul 2>nul
if errorlevel 1 (
    echo [build] cargo not found. Install Rust from https://rustup.rs and reopen the terminal.
    exit /b 1
)

echo [build] cargo build --release
cargo build --release
if errorlevel 1 (
    echo [build] Build FAILED.
    exit /b 1
)

if not exist build mkdir build
copy /Y "target\release\janus.exe" "build\janus.exe" >nul || goto :copyfail
if exist "target\release\janus.dll" copy /Y "target\release\janus.dll" "build\janus.dll" >nul
if exist "target\release\janus.dll.lib" copy /Y "target\release\janus.dll.lib" "build\janus.lib" >nul
copy /Y "include\janus_lib.h" "build\janus_lib.h" >nul

echo [build] Done. Files in %CD%\build:
dir /b build
exit /b 0

:copyfail
echo [build] Could not copy build artifacts.
exit /b 1
