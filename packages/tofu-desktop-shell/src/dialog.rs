//! Cross-platform native OS modal error dialogs and file/directory openers.

use std::io;
use std::path::Path;
#[cfg(not(windows))]
use std::process::{Command, Stdio};

#[cfg(not(any(windows, target_os = "macos")))]
fn program_on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
}

/// Show a native OS modal error dialog across Windows, macOS, and Linux.
pub fn show_native_error_dialog(title: &str, message: &str) {
    #[cfg(windows)]
    {
        crate::windows::show_error_dialog(title, message);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display alert (item 1 of argv) message (item 2 of argv) as critical",
                "-e",
                "end run",
                title,
                message,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if program_on_path("zenity") {
            let _ = Command::new("zenity")
                .args([
                    "--error",
                    "--width=520",
                    &format!("--title={title}"),
                    &format!("--text={message}"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        } else if program_on_path("kdialog") {
            let _ = Command::new("kdialog")
                .args(["--title", title, "--error", message])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// Open a local file or directory with the OS default handler.
pub fn open_path_native(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::open_path_native(path)
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
    }
}
