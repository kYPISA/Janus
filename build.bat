@echo off
setlocal
cd /d "%~dp0"

where cargo >nul 2>nul || (echo Install Rust from https://rustup.rs and reopen the terminal. & exit /b 1)
where python >nul 2>nul || (echo Packaging requires Python 3.10 or newer. & exit /b 1)

if not defined CARGO_TARGET_DIR set "CARGO_TARGET_DIR=target"
set "TARGET=x86_64-pc-windows-msvc"
set "RUSTFLAGS=%RUSTFLAGS% -Ctarget-feature=+crt-static"
set "RELEASE=%CARGO_TARGET_DIR%\%TARGET%\release"

rem Build separately because the executable and library share a PDB name.
cargo build --target %TARGET% --release --locked --lib || exit /b 1
cargo build --target %TARGET% --release --locked --bin janus || exit /b 1
python -B tools\package.py --platform windows --bin-dir "%RELEASE%" || exit /b 1
