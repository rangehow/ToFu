//! Unix (macOS `osascript` & Linux `zenity`/`kdialog`) dialogs for the system tray.

use super::dialogs::answered;
use crate::log;
use std::process::Command;

fn found(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

pub(super) fn prompt(title: &str, text: &str) -> Option<String> {
    if cfg!(target_os = "macos") {
        return answered(Command::new("osascript").args([
            "-e",
            "on run argv",
            "-e",
            "text returned of (display dialog (item 1 of argv) default answer \"\" with title (item 2 of argv))",
            "-e",
            "end run",
            text,
            title,
        ]));
    }
    if found("zenity") {
        return answered(Command::new("zenity").args([
            "--entry",
            "--width=520",
            &format!("--title={title}"),
            &format!("--text={text}"),
        ]));
    }
    if found("kdialog") {
        return answered(Command::new("kdialog").args(["--title", title, "--inputbox", text]));
    }
    log::warn("no input dialog program (zenity or kdialog) is installed");
    None
}

pub(super) fn alert(title: &str, text: &str) {
    let mut command = if cfg!(target_os = "macos") {
        let mut c = Command::new("osascript");
        c.args([
            "-e",
            "on run argv",
            "-e",
            "display alert (item 2 of argv) message (item 1 of argv)",
            "-e",
            "end run",
            text,
            title,
        ]);
        c
    } else if found("zenity") {
        let mut c = Command::new("zenity");
        c.args([
            "--error",
            "--width=520",
            &format!("--title={title}"),
            &format!("--text={text}"),
        ]);
        c
    } else if found("kdialog") {
        let mut c = Command::new("kdialog");
        c.args(["--title", title, "--error", text]);
        c
    } else {
        log::warn(&format!("{title}: {text}"));
        return;
    };
    let _ = answered(&mut command);
}

pub(super) fn pick_folder(title: &str, text: &str) -> Option<String> {
    if cfg!(target_os = "macos") {
        if let Some(selected) = answered(Command::new("osascript").args([
            "-e",
            "on run argv",
            "-e",
            "POSIX path of (choose folder with prompt (item 1 of argv))",
            "-e",
            "end run",
            text,
        ]))
        .filter(|s| !s.is_empty())
        {
            return Some(selected);
        }
        return prompt(title, text);
    }
    if found("zenity") {
        return answered(Command::new("zenity").args([
            "--file-selection",
            "--directory",
            &format!("--title={title}"),
        ]));
    }
    if found("kdialog") {
        return answered(Command::new("kdialog").args([
            "--title",
            title,
            "--getexistingdirectory",
        ]));
    }
    prompt(title, text)
}

pub(super) fn notify_info(title: &str, text: &str) {
    let mut command = if cfg!(target_os = "macos") {
        let mut c = Command::new("osascript");
        c.args([
            "-e",
            "on run argv",
            "-e",
            "display dialog (item 1 of argv) with title (item 2 of argv) buttons {\"OK\"} default button \"OK\"",
            "-e",
            "end run",
            text,
            title,
        ]);
        c
    } else if found("zenity") {
        let mut c = Command::new("zenity");
        c.args([
            "--info",
            "--width=480",
            &format!("--title={title}"),
            &format!("--text={text}"),
        ]);
        c
    } else if found("kdialog") {
        let mut c = Command::new("kdialog");
        c.args(["--title", title, "--msgbox", text]);
        c
    } else {
        log::info(&format!("{title}: {text}"));
        return;
    };
    let _ = answered(&mut command);
}
