//! Entrypoint for the unified `tofu` CLI binary.
//!
//! On Windows the binary uses the GUI subsystem so `Tofu.exe` never allocates a
//! console window when opened from Explorer or an installer. CLI invocations
//! still work because `ensure_console_handles` attaches to a parent console
//! (cmd.exe/PowerShell) or keeps inherited handles when output is redirected.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    tofu_manager::win32::ensure_console_handles();
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(tofu_cli::run(&args));
}
