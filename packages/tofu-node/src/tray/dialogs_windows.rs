//! Windows-only native dialogs for the system tray (`MessageBoxW`, PowerShell input/folder pickers).

use super::dialogs::answered;
use std::process::Command;
use tofu_desktop_shell::configure_background_command;
use tofu_desktop_shell::windows::wide_nul;

pub(super) fn prompt(title: &str, text: &str) -> Option<String> {
    let script = "Add-Type -AssemblyName Microsoft.VisualBasic; \
        [Console]::OutputEncoding = [Text.Encoding]::UTF8; \
        $r = [Microsoft.VisualBasic.Interaction]::InputBox($env:TOFU_DIALOG_TEXT, $env:TOFU_DIALOG_TITLE, ''); \
        if ($r -eq '') { exit 1 } else { Write-Output $r }";
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("TOFU_DIALOG_TEXT", text)
        .env("TOFU_DIALOG_TITLE", title);
    configure_background_command(&mut c);
    answered(&mut c)
}

pub(super) fn alert(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND,
    };
    let title_w = wide_nul(title);
    let text_w = wide_nul(text);
    // SAFETY: NUL-terminated UTF-16 strings alive for the blocking call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
        );
    }
}

pub(super) fn pick_folder(title: &str, text: &str) -> Option<String> {
    let script = "Add-Type -AssemblyName System.Windows.Forms; \
        [Console]::OutputEncoding = [Text.Encoding]::UTF8; \
        $dlg = New-Object System.Windows.Forms.FolderBrowserDialog; \
        $dlg.Description = $env:TOFU_DIALOG_TEXT; \
        if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $dlg.SelectedPath } else { exit 1 }";
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
        .env("TOFU_DIALOG_TEXT", text);
    configure_background_command(&mut c);
    if let Some(selected) = answered(&mut c).filter(|s| !s.is_empty()) {
        return Some(selected);
    }
    prompt(title, text)
}

pub(super) fn notify_info(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND,
    };
    let title_w = wide_nul(title);
    let text_w = wide_nul(text);
    // SAFETY: NUL-terminated UTF-16 strings alive for the blocking call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
        );
    }
}
