//! Windows Win32 kernel/process/filesystem/network/time bindings for
//! `tofu-manager` and `tofu-cli`.
//!
//! Desktop GUI / windowing / DWM / ShellExecute / MessageBox / HKCU URL
//! protocol primitives live separately in `packages/tofu-desktop-shell/` so
//! supervisor kernel primitives and Windows desktop chrome evolve independently.

#[cfg(windows)]
pub mod console;
#[cfg(windows)]
pub mod fs;
#[cfg(windows)]
pub mod net;
#[cfg(windows)]
pub mod process;
#[cfg(windows)]
pub mod time;

#[cfg(windows)]
pub use console::*;
#[cfg(windows)]
pub use fs::*;
#[cfg(windows)]
pub use net::*;
#[cfg(windows)]
pub use process::*;
#[cfg(windows)]
pub use time::*;

/// Pure cross-platform Windows verbatim-path normalization and component-wise
/// POSIX relative joins owned by the leaf crate `tofu-bytes-util`.
pub use tofu_bytes_util::path_norm::{
    canonical_path, join_posix_rel, normalize_path, normalize_windows_verbatim,
};

/// Win32 `CREATE_NO_WINDOW` process creation flag.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Append the platform executable suffix (`.exe` on Windows, empty on Unix)
/// unless `name` already carries it.
pub fn exe_name(name: &str) -> String {
    let suffix = std::env::consts::EXE_SUFFIX;
    if suffix.is_empty()
        || name
            .get(name.len().saturating_sub(suffix.len())..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
    {
        name.to_owned()
    } else {
        format!("{name}{suffix}")
    }
}

/// Configure a background/managed child command so Windows never flashes a
/// console window (`CREATE_NO_WINDOW`). No-op on Unix.
pub fn configure_background_command(command: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn normalizes_windows_verbatim_drive_and_unc_paths() {
        assert_eq!(
            normalize_windows_verbatim(PathBuf::from(r"\\?\C:\Users\Alice\Tofu")),
            PathBuf::from(r"C:\Users\Alice\Tofu")
        );
        assert_eq!(
            normalize_windows_verbatim(PathBuf::from(r"\\?\UNC\fileserver\share\Tofu")),
            PathBuf::from(r"\\fileserver\share\Tofu")
        );
        assert_eq!(
            normalize_windows_verbatim(PathBuf::from("/srv/tofu")),
            PathBuf::from("/srv/tofu")
        );
    }

    #[test]
    fn join_posix_rel_pushes_each_segment_without_literal_slashes() {
        let base = Path::new("/srv/tofu");
        let joined = join_posix_rel(base, "static/vite/./assets/main-abc.js");
        assert_eq!(
            joined,
            PathBuf::from("/srv/tofu")
                .join("static")
                .join("vite")
                .join("assets")
                .join("main-abc.js")
        );
        let win_base = Path::new(r"C:\Users\Alice\Tofu");
        let win_joined = join_posix_rel(win_base, "projections/tofudb-search");
        assert_eq!(
            win_joined,
            PathBuf::from(r"C:\Users\Alice\Tofu")
                .join("projections")
                .join("tofudb-search")
        );
    }

    #[test]
    fn exe_name_avoids_duplicate_suffix() {
        if cfg!(windows) {
            assert_eq!(exe_name("tofu-server"), "tofu-server.exe");
            assert_eq!(exe_name("tofu-server.exe"), "tofu-server.exe");
            assert_eq!(exe_name("TOFU.EXE"), "TOFU.EXE");
        } else {
            assert_eq!(exe_name("tofu-server"), "tofu-server");
        }
    }

    #[cfg(windows)]
    #[test]
    fn tcp_listener_pids_finds_this_process_listener() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();
        let pids = tcp_listener_pids(port).expect("query tcp table");
        assert!(
            pids.contains(&i64::from(std::process::id())),
            "expected own pid in {pids:?}"
        );
        let ports = tcp_listening_ports_for_pid(std::process::id()).expect("query ports by pid");
        assert!(ports.contains(&port), "expected {port} in {ports:?}");
    }
}
