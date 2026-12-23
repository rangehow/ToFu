//! Windows Win32 kernel32 bindings and cross-platform path/process helpers.
//!
//! Kept self-contained behind `#[cfg(windows)]` so `tofu-manager` and
//! `tofu-cli` share one audited Win32 authority for Job Objects
//! (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), `CREATE_NO_WINDOW`, process
//! liveness/identity, `LockFileEx`/`UnlockFileEx`, volume/memory queries,
//! console Ctrl handling, and local/UTC civil time without MSVCRT ABI drift.

use std::path::{Path, PathBuf};

/// Strip the Windows verbatim drive prefix (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share` -> `\\server\share`) produced by
/// `std::fs::canonicalize`, leaving all other paths untouched.
pub fn normalize_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        normalize_windows_verbatim(path)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Pure helper usable in cross-platform tests on any host OS.
pub fn normalize_windows_verbatim(path: PathBuf) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path;
    };
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    path
}

/// `std::fs::canonicalize` with Windows `\\?\` verbatim drive normalization.
pub fn canonical_path(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_path(resolved)
}

/// Join a POSIX-style slash-separated relative path onto `base` component by
/// component so Windows verbatim (`\\?\`) paths never receive literal `/`
/// separators (which the NT kernel rejects with `ERROR_INVALID_NAME`).
pub fn join_posix_rel(base: &Path, relative: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for segment in relative.split('/') {
        if !segment.is_empty() && segment != "." {
            path.push(segment);
        }
    }
    path
}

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

/// Win32 `CREATE_NO_WINDOW` process creation flag.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Usable desktop monitor work area in logical DIP pixels (excluding taskbar/docks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Native outer-frame styling parameters applied to a standalone desktop app window
/// (Windows 11/10 DWM caption, border, text color, and dark/light frame mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowFrameStyle {
    pub caption_rgb: Option<(u8, u8, u8)>,
    pub text_rgb: Option<(u8, u8, u8)>,
    pub border_rgb: Option<(u8, u8, u8)>,
    pub dark_mode: bool,
}

impl WindowFrameStyle {
    /// Warm Tofu parchment light desktop frame matching `--bg-secondary: #F1EADC`.
    pub const TOFU_LIGHT: Self = Self {
        caption_rgb: Some((0xF1, 0xEA, 0xDC)),
        text_rgb: Some((0x2C, 0x26, 0x1D)),
        border_rgb: Some((0xD6, 0xC8, 0xAE)),
        dark_mode: false,
    };

    /// Crisp Light desktop frame matching `--bg-secondary: #ECEAE4`.
    pub const LIGHT: Self = Self {
        caption_rgb: Some((0xEC, 0xEA, 0xE4)),
        text_rgb: Some((0x27, 0x27, 0x32)),
        border_rgb: Some((0xC2, 0xBE, 0xB3)),
        dark_mode: false,
    };

    /// Warm Charcoal dark desktop frame matching `--bg-secondary: #1C1B18`.
    pub const DARK: Self = Self {
        caption_rgb: Some((0x1C, 0x1B, 0x18)),
        text_rgb: Some((0xF0, 0xE7, 0xD8)),
        border_rgb: Some((0x3A, 0x35, 0x2E)),
        dark_mode: true,
    };

    /// Walnut Office world frame matching `--studio-walnut: #22170F`.
    pub const WORLD_WALNUT: Self = Self {
        caption_rgb: Some((0x22, 0x17, 0x0F)),
        text_rgb: Some((0xFB, 0xF1, 0xDA)),
        border_rgb: Some((0x44, 0x30, 0x21)),
        dark_mode: true,
    };
}

/// Pack `(r, g, b)` into Win32 `COLORREF` (`0x00BBGGRR`).
pub const fn rgb_to_win32_colorref(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// Convert a physical or virtualized Win32 work-area rectangle and DPI to logical
/// 96-DPI DIP coordinates (matching Chromium `--window-size` / `--window-position`).
pub fn work_area_from_rect_and_dpi(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    dpi: i32,
) -> Option<WorkArea> {
    let raw_w = right.saturating_sub(left);
    let raw_h = bottom.saturating_sub(top);
    if raw_w <= 0 || raw_h <= 0 {
        return None;
    }
    let effective_dpi = if (72..=480).contains(&dpi) { dpi } else { 96 };
    let scale_down =
        |val: i32| -> i32 { ((i64::from(val) * 96) / i64::from(effective_dpi)) as i32 };
    let width = scale_down(raw_w);
    let height = scale_down(raw_h);
    if width < 320 || height < 240 {
        return None;
    }
    Some(WorkArea {
        x: scale_down(left),
        y: scale_down(top),
        width,
        height,
    })
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::process::Child;
    use std::ptr::{null, null_mut};

    pub type Handle = *mut c_void;
    pub type Bool = i32;

    pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    pub const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    pub const PROCESS_TERMINATE: u32 = 0x0001;
    pub const PROCESS_SET_QUOTA: u32 = 0x0100;
    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const STILL_ACTIVE: u32 = 259;
    pub const ERROR_ACCESS_DENIED: i32 = 5;
    pub const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    pub const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    pub const UNIX_EPOCH_FILETIME_100NS: u64 = 116_444_736_000_000_000;
    pub const ADVISORY_TAIL_LOCK_OFFSET: u32 = 0x7FFF_FFFF;

    pub const CTRL_C_EVENT: u32 = 0;
    pub const CTRL_BREAK_EVENT: u32 = 1;
    pub const CTRL_CLOSE_EVENT: u32 = 2;
    pub const CTRL_LOGOFF_EVENT: u32 = 5;
    pub const CTRL_SHUTDOWN_EVENT: u32 = 6;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct FileTime {
        pub low: u32,
        pub high: u32,
    }

    impl FileTime {
        pub fn as_u64(self) -> u64 {
            ((self.high as u64) << 32) | (self.low as u64)
        }

        pub fn from_u64(value: u64) -> Self {
            Self {
                low: value as u32,
                high: (value >> 32) as u32,
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct SystemTime {
        pub year: u16,
        pub month: u16,
        pub day_of_week: u16,
        pub day: u16,
        pub hour: u16,
        pub minute: u16,
        pub second: u16,
        pub milliseconds: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }

    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        state: u32,
        local_addr: u32,
        local_port: u32,
        remote_addr: u32,
        remote_port: u32,
        owning_pid: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcp6RowOwnerPid {
        local_addr: [u8; 16],
        local_scope_id: u32,
        local_port: u32,
        remote_addr: [u8; 16],
        remote_scope_id: u32,
        remote_port: u32,
        state: u32,
        owning_pid: u32,
    }

    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const MIB_TCP_STATE_LISTEN: u32 = 2;
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    const MB_SETFOREGROUND: u32 = 0x0001_0000;
    const SW_SHOWNORMAL: i32 = 1;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(security_attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: i32,
            info: *const c_void,
            info_length: u32,
        ) -> Bool;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> Bool;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> Bool;
        fn OpenProcess(desired_access: u32, inherit_handle: Bool, process_id: u32) -> Handle;
        fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> Bool;
        fn GetProcessTimes(
            process: Handle,
            creation_time: *mut FileTime,
            exit_time: *mut FileTime,
            kernel_time: *mut FileTime,
            user_time: *mut FileTime,
        ) -> Bool;
        fn QueryFullProcessImageNameW(
            process: Handle,
            flags: u32,
            exe_name: *mut u16,
            size: *mut u32,
        ) -> Bool;
        fn TerminateProcess(process: Handle, exit_code: u32) -> Bool;
        fn CloseHandle(handle: Handle) -> Bool;
        fn LockFileEx(
            file: Handle,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> Bool;
        fn UnlockFileEx(
            file: Handle,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> Bool;
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available: *mut u64,
            total_bytes: *mut u64,
            total_free_bytes: *mut u64,
        ) -> Bool;
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> Bool;
        fn FileTimeToSystemTime(file_time: *const FileTime, system_time: *mut SystemTime) -> Bool;
        fn SystemTimeToFileTime(system_time: *const SystemTime, file_time: *mut FileTime) -> Bool;
        fn SystemTimeToTzSpecificLocalTime(
            tz_info: *const c_void,
            universal_time: *const SystemTime,
            local_time: *mut SystemTime,
        ) -> Bool;
        fn TzSpecificLocalTimeToSystemTime(
            tz_info: *const c_void,
            local_time: *const SystemTime,
            universal_time: *mut SystemTime,
        ) -> Bool;
        fn SetConsoleCtrlHandler(
            handler: Option<extern "system" fn(u32) -> Bool>,
            add: Bool,
        ) -> Bool;
        fn GetStdHandle(std_handle: u32) -> Handle;
        fn SetStdHandle(std_handle: u32, handle: Handle) -> Bool;
        fn AttachConsole(process_id: u32) -> Bool;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *const c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: Handle,
        ) -> Handle;
        fn GetFileInformationByHandle(
            file: Handle,
            information: *mut ByHandleFileInformation,
        ) -> Bool;
        fn CreateMutexW(
            security_attributes: *const c_void,
            initial_owner: Bool,
            name: *const u16,
        ) -> Handle;
        fn GetUserDefaultLocaleName(locale_name: *mut u16, count: i32) -> i32;
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            table: *mut c_void,
            size: *mut u32,
            order: Bool,
            address_family: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: Handle, text: *const u16, caption: *const u16, utype: u32) -> i32;
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut c_void,
            f_win_ini: u32,
        ) -> Bool;
        fn GetDC(hwnd: Handle) -> Handle;
        fn ReleaseDC(hwnd: Handle, hdc: Handle) -> i32;
        fn EnumWindows(callback: extern "system" fn(Handle, isize) -> Bool, lparam: isize) -> Bool;
        fn GetWindowThreadProcessId(hwnd: Handle, process_id: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: Handle) -> Bool;
        fn GetWindow(hwnd: Handle, cmd: u32) -> Handle;
        fn GetWindowRect(hwnd: Handle, rect: *mut Rect) -> Bool;
        fn LoadImageW(
            hinst: Handle,
            name: *const u16,
            image_type: u32,
            cx: i32,
            cy: i32,
            load_flags: u32,
        ) -> Handle;
        fn SendMessageW(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> isize;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetDeviceCaps(hdc: Handle, index: i32) -> i32;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: Handle,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: Handle,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
        fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    const SPI_GETWORKAREA: u32 = 0x0030;
    const LOGPIXELSX: i32 = 88;
    const GW_OWNER: u32 = 4;
    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;
    const IMAGE_ICON: u32 = 1;
    const LR_LOADFROMFILE: u32 = 0x0000_0010;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    const DWMWA_TEXT_COLOR: u32 = 36;
    const DWMWCP_ROUND: u32 = 2;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            subkey: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            sam_desired: u32,
            security_attributes: *const c_void,
            result: *mut isize,
            disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    const HKEY_CURRENT_USER: isize = -2147483647_isize; // 0x80000001
    const KEY_SET_VALUE: u32 = 0x0002;
    const KEY_CREATE_SUB_KEY: u32 = 0x0004;
    const REG_SZ: u32 = 1;

    /// An owned Win32 Job Object configured with
    /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Closing or dropping this handle
    /// guarantees Windows terminates every assigned child and descendant,
    /// eliminating orphan process trees even if the parent crashes.
    #[derive(Debug)]
    pub struct ProcessJob {
        handle: Handle,
    }

    // SAFETY: Win32 job object handles are thread-safe kernel handles.
    unsafe impl Send for ProcessJob {}
    unsafe impl Sync for ProcessJob {}

    impl ProcessJob {
        pub fn new() -> io::Result<Self> {
            // SAFETY: null security attributes and anonymous name create an unshared job.
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    CloseHandle(handle);
                }
                return Err(err);
            }
            Ok(Self { handle })
        }

        pub fn assign_child(&self, child: &Child) -> io::Result<()> {
            let proc_handle = child.as_raw_handle() as Handle;
            if proc_handle.is_null() {
                return Err(io::Error::other("child process handle is null"));
            }
            // SAFETY: both handles are valid kernel handles.
            if unsafe { AssignProcessToJobObject(self.handle, proc_handle) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
            // SAFETY: opens process with quota + terminate rights for job assignment.
            let proc_handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
            if proc_handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(proc_handle);
            }
            if ok == 0 {
                return Err(err);
            }
            Ok(())
        }

        pub fn terminate(&self, exit_code: u32) {
            // SAFETY: `self.handle` is a valid owned job handle.
            unsafe {
                TerminateJobObject(self.handle, exit_code);
            }
        }
    }

    impl Drop for ProcessJob {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is owned exclusively by this struct.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = null_mut();
            }
        }
    }

    /// Process-wide Win32 Job Object for managed children owned by this process.
    pub fn process_job() -> Option<&'static ProcessJob> {
        static JOB: std::sync::OnceLock<Option<ProcessJob>> = std::sync::OnceLock::new();
        JOB.get_or_init(|| ProcessJob::new().ok()).as_ref()
    }

    /// Best-effort assignment of a spawned child into the process-wide Job Object.
    pub fn assign_to_process_job(child: &Child) {
        if let Some(job) = process_job() {
            let _ = job.assign_child(child);
        }
    }

    pub fn pid_is_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        // SAFETY: queries process exit code via limited-information handle.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
        }
        let mut exit_code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        unsafe {
            CloseHandle(handle);
        }
        ok != 0 && exit_code == STILL_ACTIVE
    }

    pub fn process_start_ticks(pid: u32) -> Option<i64> {
        if pid == 0 {
            return None;
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok =
            unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            return None;
        }
        i64::try_from(creation.as_u64()).ok().filter(|v| *v > 0)
    }

    pub fn process_start_epoch(pid: u32) -> Option<f64> {
        let ticks = process_start_ticks(pid)? as u64;
        let since_unix = ticks.checked_sub(UNIX_EPOCH_FILETIME_100NS)?;
        Some(since_unix as f64 / 10_000_000.0)
    }

    pub fn process_image_path(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; 4096];
        let mut len = buffer.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..len as usize]))
    }

    pub fn terminate_pid(pid: u32, exit_code: u32) -> bool {
        if pid == 0 {
            return false;
        }
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let ok = unsafe { TerminateProcess(handle, exit_code) };
        unsafe {
            CloseHandle(handle);
        }
        ok != 0
    }

    pub fn lock_file_at(
        file: &File,
        offset: u32,
        exclusive: bool,
        nonblocking: bool,
    ) -> io::Result<()> {
        let mut flags = 0u32;
        if exclusive {
            flags |= LOCKFILE_EXCLUSIVE_LOCK;
        }
        if nonblocking {
            flags |= LOCKFILE_FAIL_IMMEDIATELY;
        }
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset,
            offset_high: 0,
            event: null_mut(),
        };
        // SAFETY: `file` is a valid open Windows file handle; `overlapped` lives across the call.
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as Handle,
                flags,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn unlock_file_at(file: &File, offset: u32) -> io::Result<()> {
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset,
            offset_high: 0,
            event: null_mut(),
        };
        // SAFETY: `file` is a valid open Windows file handle; `overlapped` lives across the call.
        let ok = unsafe { UnlockFileEx(file.as_raw_handle() as Handle, 0, 1, 0, &mut overlapped) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn lock_file(file: &File, exclusive: bool, nonblocking: bool) -> io::Result<()> {
        lock_file_at(file, 0, exclusive, nonblocking)
    }

    pub fn unlock_file(file: &File) -> io::Result<()> {
        unlock_file_at(file, 0)
    }

    pub fn lock_file_advisory_tail(
        file: &File,
        exclusive: bool,
        nonblocking: bool,
    ) -> io::Result<()> {
        lock_file_at(file, ADVISORY_TAIL_LOCK_OFFSET, exclusive, nonblocking)
    }

    pub fn unlock_file_advisory_tail(file: &File) -> io::Result<()> {
        unlock_file_at(file, ADVISORY_TAIL_LOCK_OFFSET)
    }

    pub fn disk_capacity_bytes(path: &Path) -> (Option<u64>, Option<u64>) {
        let mut current = path.to_path_buf();
        loop {
            let wide: Vec<u16> = current
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut free_avail = 0u64;
            let mut total = 0u64;
            let mut total_free = 0u64;
            // SAFETY: NUL-terminated UTF-16 path and valid output pointers.
            let ok = unsafe {
                GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_avail, &mut total, &mut total_free)
            };
            if ok != 0 {
                return (Some(total), Some(free_avail));
            }
            if !current.pop() {
                return (None, None);
            }
        }
    }

    pub fn host_memory_bytes() -> (Option<u64>, Option<u64>) {
        let mut status = MemoryStatusEx {
            length: std::mem::size_of::<MemoryStatusEx>() as u32,
            memory_load: 0,
            total_phys: 0,
            avail_phys: 0,
            total_page_file: 0,
            avail_page_file: 0,
            total_virtual: 0,
            avail_virtual: 0,
            avail_extended_virtual: 0,
        };
        // SAFETY: `status` is initialized with its exact byte size.
        if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
            return (None, None);
        }
        (
            Some(status.total_phys),
            Some(status.avail_phys.min(status.total_phys)),
        )
    }

    pub fn utc_system_time(epoch_seconds: i64) -> Option<SystemTime> {
        let ticks = if epoch_seconds >= 0 {
            UNIX_EPOCH_FILETIME_100NS
                .checked_add((epoch_seconds as u64).checked_mul(10_000_000)?)?
        } else {
            UNIX_EPOCH_FILETIME_100NS
                .checked_sub(epoch_seconds.unsigned_abs().checked_mul(10_000_000)?)?
        };
        let ft = FileTime::from_u64(ticks);
        let mut st = SystemTime::default();
        if unsafe { FileTimeToSystemTime(&ft, &mut st) } == 0 {
            return None;
        }
        Some(st)
    }

    /// Return `(local_system_time, utc_offset_seconds)` for a Unix timestamp.
    pub fn local_system_time(epoch_seconds: i64) -> Option<(SystemTime, i64)> {
        let utc_st = utc_system_time(epoch_seconds)?;
        let mut local_st = SystemTime::default();
        if unsafe { SystemTimeToTzSpecificLocalTime(null(), &utc_st, &mut local_st) } == 0 {
            return None;
        }
        let mut utc_ft = FileTime::default();
        let mut local_ft = FileTime::default();
        let offset = if unsafe { SystemTimeToFileTime(&utc_st, &mut utc_ft) } != 0
            && unsafe { SystemTimeToFileTime(&local_st, &mut local_ft) } != 0
        {
            (local_ft.as_u64() as i128 - utc_ft.as_u64() as i128) / 10_000_000
        } else {
            0
        };
        Some((local_st, offset as i64))
    }

    /// Convert a local civil timestamp to Unix epoch seconds (Windows counterpart of `mktime`).
    pub fn local_to_epoch_seconds(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Option<i64> {
        let local_st = SystemTime {
            year: u16::try_from(year).ok()?,
            month: u16::try_from(month).ok()?,
            day_of_week: 0,
            day: u16::try_from(day).ok()?,
            hour: u16::try_from(hour).ok()?,
            minute: u16::try_from(minute).ok()?,
            second: u16::try_from(second).ok()?,
            milliseconds: 0,
        };
        let mut utc_st = SystemTime::default();
        if unsafe { TzSpecificLocalTimeToSystemTime(null(), &local_st, &mut utc_st) } == 0 {
            return None;
        }
        let mut utc_ft = FileTime::default();
        if unsafe { SystemTimeToFileTime(&utc_st, &mut utc_ft) } == 0 {
            return None;
        }
        Some(((utc_ft.as_u64() as i128 - UNIX_EPOCH_FILETIME_100NS as i128) / 10_000_000) as i64)
    }

    pub fn install_ctrl_handler(handler: extern "system" fn(u32) -> Bool) -> bool {
        // SAFETY: installs a valid `extern "system"` console control handler.
        unsafe { SetConsoleCtrlHandler(Some(handler), 1) != 0 }
    }

    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            algorithm: *mut c_void,
            buffer: *mut u8,
            buffer_len: u32,
            flags: u32,
        ) -> i32;
    }

    pub fn fill_random_bytes(buf: &mut [u8]) -> io::Result<()> {
        let len = u32::try_from(buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "random buffer too large"))?;
        // SAFETY: `buf` is valid writable memory of `len` bytes; null algorithm
        // with `BCRYPT_USE_SYSTEM_PREFERRED_RNG` uses the OS CSPRNG.
        let status = unsafe {
            BCryptGenRandom(
                null_mut(),
                buf.as_mut_ptr(),
                len,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "BCryptGenRandom failed with NTSTATUS 0x{:08x}",
                status as u32
            )))
        }
    }

    fn valid_handle(handle: Handle) -> bool {
        !handle.is_null() && handle as isize != -1
    }

    fn open_console_device(name: &str) -> Option<Handle> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated and all other arguments are valid
        // constant flags for opening a console device.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        valid_handle(handle).then_some(handle)
    }

    /// Give a GUI-subsystem CLI invocation usable std handles when a parent
    /// console exists (cmd.exe / PowerShell). Launched from Explorer or an
    /// installer there is no parent console and no window is allocated.
    pub fn ensure_console_handles() {
        let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        let stdin = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if valid_handle(stdout) && valid_handle(stderr) && valid_handle(stdin) {
            return;
        }
        // SAFETY: attaching to the parent process's console is a standard
        // console setup call; failure simply means there is no parent console.
        if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
            if !valid_handle(stdin) {
                if let Some(handle) = open_console_device("CONIN$") {
                    unsafe {
                        SetStdHandle(STD_INPUT_HANDLE, handle);
                    }
                }
            }
            if !valid_handle(stdout) {
                if let Some(handle) = open_console_device("CONOUT$") {
                    unsafe {
                        SetStdHandle(STD_OUTPUT_HANDLE, handle);
                    }
                }
            }
            if !valid_handle(stderr) {
                if let Some(handle) = open_console_device("CONOUT$") {
                    unsafe {
                        SetStdHandle(STD_ERROR_HANDLE, handle);
                    }
                }
            }
        }
        // Even without a console, redirected std handles remain usable.
    }

    /// True when `STD_ERROR_HANDLE` already refers to `file`, so a file sink
    /// need not mirror the same line to stderr a second time.
    pub fn stderr_is_file(file: &File) -> bool {
        let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        if !valid_handle(stderr) {
            return false;
        }
        let mut left = ByHandleFileInformation::default();
        let mut right = ByHandleFileInformation::default();
        // SAFETY: both handles are valid for the duration of the call and the
        // output structures are writable.
        let ok = unsafe {
            GetFileInformationByHandle(stderr, &mut left) != 0
                && GetFileInformationByHandle(file.as_raw_handle() as Handle, &mut right) != 0
        };
        ok && left.volume_serial_number == right.volume_serial_number
            && left.file_index_high == right.file_index_high
            && left.file_index_low == right.file_index_low
    }

    fn collect_tcp_listener_pids_family(
        address_family: u32,
        port: u16,
        pids: &mut Vec<i64>,
    ) -> bool {
        let mut size: u32 = 0;
        // SAFETY: null table with zero size asks for the required buffer size.
        let first = unsafe {
            GetExtendedTcpTable(
                null_mut(),
                &mut size,
                0,
                address_family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if first != ERROR_INSUFFICIENT_BUFFER && first != 0 {
            return false;
        }
        if size < std::mem::size_of::<u32>() as u32 {
            return true;
        }
        let words = (size as usize).div_ceil(std::mem::size_of::<u32>());
        let mut buffer = vec![0u32; words];
        // SAFETY: `buffer` is writable for `size` bytes and properly aligned.
        let status = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut size,
                0,
                address_family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status != 0 {
            return false;
        }
        let bytes = (size as usize).min(buffer.len() * std::mem::size_of::<u32>());
        if bytes < std::mem::size_of::<u32>() {
            return true;
        }
        // SAFETY: first DWORD is dwNumEntries in MIB_TCP{,6}TABLE_OWNER_PID.
        let entries = unsafe { *buffer.as_ptr() } as usize;
        let table = buffer.as_ptr().cast::<u8>();
        if address_family == AF_INET6 {
            let row_size = std::mem::size_of::<MibTcp6RowOwnerPid>();
            for index in 0..entries {
                let offset = std::mem::size_of::<u32>() + index * row_size;
                if offset + row_size > bytes {
                    break;
                }
                // SAFETY: bounds checked above; read_unaligned copies the row layout.
                let row = unsafe {
                    std::ptr::read_unaligned(table.add(offset).cast::<MibTcp6RowOwnerPid>())
                };
                if row.state != MIB_TCP_STATE_LISTEN || row.owning_pid == 0 {
                    continue;
                }
                let local_port = u16::from_be((row.local_port & 0xFFFF) as u16);
                if local_port == port {
                    pids.push(i64::from(row.owning_pid));
                }
            }
        } else {
            let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
            for index in 0..entries {
                let offset = std::mem::size_of::<u32>() + index * row_size;
                if offset + row_size > bytes {
                    break;
                }
                // SAFETY: bounds checked above; read_unaligned copies the row layout.
                let row = unsafe {
                    std::ptr::read_unaligned(table.add(offset).cast::<MibTcpRowOwnerPid>())
                };
                if row.state != MIB_TCP_STATE_LISTEN || row.owning_pid == 0 {
                    continue;
                }
                let local_port = u16::from_be((row.local_port & 0xFFFF) as u16);
                if local_port == port {
                    pids.push(i64::from(row.owning_pid));
                }
            }
        }
        true
    }

    /// PIDs listening on IPv4 or IPv6 TCP `port` (`GetExtendedTcpTable`),
    /// matching Linux `/proc/net/tcp{,6}` attribution for worker port conflict
    /// checks.
    pub fn tcp_listener_pids(port: u16) -> Option<Vec<i64>> {
        let mut pids = Vec::new();
        let v4_ok = collect_tcp_listener_pids_family(AF_INET, port, &mut pids);
        let v6_ok = collect_tcp_listener_pids_family(AF_INET6, port, &mut pids);
        if !v4_ok && !v6_ok {
            return None;
        }
        pids.sort_unstable();
        pids.dedup();
        Some(pids)
    }

    fn collect_tcp_listening_ports_for_pid_family(
        address_family: u32,
        target_pid: u32,
        ports: &mut Vec<u16>,
    ) -> bool {
        let mut size: u32 = 0;
        let first = unsafe {
            GetExtendedTcpTable(
                null_mut(),
                &mut size,
                0,
                address_family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if first != ERROR_INSUFFICIENT_BUFFER && first != 0 {
            return false;
        }
        if size < std::mem::size_of::<u32>() as u32 {
            return true;
        }
        let words = (size as usize).div_ceil(std::mem::size_of::<u32>());
        let mut buffer = vec![0u32; words];
        let status = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut size,
                0,
                address_family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status != 0 {
            return false;
        }
        let bytes = (size as usize).min(buffer.len() * std::mem::size_of::<u32>());
        if bytes < std::mem::size_of::<u32>() {
            return true;
        }
        let entries = unsafe { *buffer.as_ptr() } as usize;
        let table = buffer.as_ptr().cast::<u8>();
        if address_family == AF_INET6 {
            let row_size = std::mem::size_of::<MibTcp6RowOwnerPid>();
            for index in 0..entries {
                let offset = std::mem::size_of::<u32>() + index * row_size;
                if offset + row_size > bytes {
                    break;
                }
                let row = unsafe {
                    std::ptr::read_unaligned(table.add(offset).cast::<MibTcp6RowOwnerPid>())
                };
                if row.state == MIB_TCP_STATE_LISTEN && row.owning_pid == target_pid {
                    let local_port = u16::from_be((row.local_port & 0xFFFF) as u16);
                    if local_port > 0 {
                        ports.push(local_port);
                    }
                }
            }
        } else {
            let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
            for index in 0..entries {
                let offset = std::mem::size_of::<u32>() + index * row_size;
                if offset + row_size > bytes {
                    break;
                }
                let row = unsafe {
                    std::ptr::read_unaligned(table.add(offset).cast::<MibTcpRowOwnerPid>())
                };
                if row.state == MIB_TCP_STATE_LISTEN && row.owning_pid == target_pid {
                    let local_port = u16::from_be((row.local_port & 0xFFFF) as u16);
                    if local_port > 0 {
                        ports.push(local_port);
                    }
                }
            }
        }
        true
    }

    /// TCP ports currently in `LISTEN` state owned by `pid` (IPv4 + IPv6).
    /// Allows `tofu-manager` to reconcile an adopted worker's real port on
    /// Windows where child process argv/env cannot be read like `/proc/<pid>`.
    pub fn tcp_listening_ports_for_pid(pid: u32) -> Option<Vec<u16>> {
        if pid == 0 {
            return Some(Vec::new());
        }
        let mut ports = Vec::new();
        let v4_ok = collect_tcp_listening_ports_for_pid_family(AF_INET, pid, &mut ports);
        let v6_ok = collect_tcp_listening_ports_for_pid_family(AF_INET6, pid, &mut ports);
        if !v4_ok && !v6_ok {
            return None;
        }
        ports.sort_unstable();
        ports.dedup();
        Some(ports)
    }

    /// An owned Win32 named mutex handle (used by `Tofu.exe` so the Inno Setup
    /// installer `AppMutex` detects a live instance cleanly during upgrades).
    pub struct NamedMutex {
        handle: Handle,
    }

    // SAFETY: Win32 mutex handles are kernel objects safe to close on drop.
    unsafe impl Send for NamedMutex {}
    unsafe impl Sync for NamedMutex {}

    impl NamedMutex {
        pub fn create(name: &str) -> io::Result<Self> {
            let wide = wide_nul(name);
            // SAFETY: NUL-terminated UTF-16 mutex name.
            let handle = unsafe { CreateMutexW(null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }
    }

    impl Drop for NamedMutex {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is owned exclusively by this struct.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = null_mut();
            }
        }
    }

    /// Active Windows user locale tag (e.g. `zh-CN`, `en-US`).
    pub fn user_locale_name() -> Option<String> {
        let mut buffer = [0u16; 85];
        // SAFETY: `buffer` is valid writable memory of length 85 UTF-16 units.
        let written = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
        (written > 1).then(|| String::from_utf16_lossy(&buffer[..written as usize - 1]))
    }

    /// Open a local file or directory path via `ShellExecuteW("open", path)`
    /// without flashing a console window.
    pub fn open_path_native(path: &Path) -> io::Result<()> {
        let op_w = wide_nul("open");
        let path_w: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `op_w` and `path_w` are NUL-terminated UTF-16 strings.
        let code = unsafe {
            ShellExecuteW(
                null_mut(),
                op_w.as_ptr(),
                path_w.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        if code > 32 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "ShellExecuteW failed to open {} (code {code})",
                path.display()
            )))
        }
    }

    fn wide_nul(text: &str) -> Vec<u16> {
        text.chars()
            .map(|ch| if ch == '\0' { ' ' } else { ch })
            .collect::<String>()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Display a native Win32 modal error dialog so a GUI-subsystem launcher
    /// (`Tofu.exe`) never exits silently with zero feedback when startup fails.
    pub fn show_error_dialog_native(title: &str, message: &str) {
        let title_w = wide_nul(title);
        let message_w = wide_nul(message);
        // SAFETY: both buffers are NUL-terminated UTF-16 strings alive for the
        // duration of the blocking `MessageBoxW` call.
        unsafe {
            MessageBoxW(
                null_mut(),
                message_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }

    /// Open an `http://` or `https://` URL in the user's default browser via
    /// `ShellExecuteW`, avoiding `rundll32.exe` subprocesses.
    pub fn open_url_native(url: &str) -> io::Result<()> {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to open non-HTTP(S) URL",
            ));
        }
        let op_w = wide_nul("open");
        let url_w = wide_nul(url);
        // SAFETY: `op_w` and `url_w` are NUL-terminated UTF-16 strings.
        // Per Win32 docs, `ShellExecuteW` returns an HINSTANCE > 32 on success.
        let code = unsafe {
            ShellExecuteW(
                null_mut(),
                op_w.as_ptr(),
                url_w.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        if code > 32 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "ShellExecuteW failed to open URL (code {code})"
            )))
        }
    }

    fn reg_set_sz(subkey: &str, name: Option<&str>, value: &str) -> io::Result<()> {
        let subkey_w = wide_nul(subkey);
        let mut hkey: isize = 0;
        // SAFETY: `subkey_w` is NUL-terminated UTF-16; `hkey` receives the opened handle.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                null(),
                0,
                KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
                null(),
                &mut hkey,
                null_mut(),
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        let name_w = name.map(wide_nul);
        let value_w = wide_nul(value);
        let byte_len = u32::try_from(value_w.len() * std::mem::size_of::<u16>())
            .map_err(|_| io::Error::other("registry string too large"))?;
        // SAFETY: `hkey` is an open registry key handle; `value_w` is valid for `byte_len` bytes.
        let set_status = unsafe {
            RegSetValueExW(
                hkey,
                name_w.as_ref().map_or(null(), |w| w.as_ptr()),
                0,
                REG_SZ,
                value_w.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        unsafe {
            RegCloseKey(hkey);
        }
        if set_status != 0 {
            return Err(io::Error::from_raw_os_error(set_status));
        }
        Ok(())
    }

    /// Idempotently register a per-user custom URL protocol handler
    /// (`HKCU\Software\Classes\<scheme>`) pointing to `exe_path` without
    /// requiring Administrator privileges or spawning external tools.
    pub fn register_url_protocol_hkcu(scheme: &str, exe_path: &Path) -> io::Result<()> {
        let clean = scheme.trim().to_ascii_lowercase();
        if clean.is_empty()
            || !clean.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || c == '+' || c == '-' || c == '.'
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid URL protocol scheme",
            ));
        }
        let exe_norm = super::normalize_windows_verbatim(exe_path.to_path_buf());
        let exe_str = exe_norm.to_string_lossy();
        let root_key = format!(r"Software\Classes\{clean}");
        reg_set_sz(&root_key, None, "URL:Tofu Protocol")?;
        reg_set_sz(&root_key, Some("URL Protocol"), "")?;
        reg_set_sz(
            &format!(r"{root_key}\DefaultIcon"),
            None,
            &format!("\"{exe_str}\",0"),
        )?;
        reg_set_sz(
            &format!(r"{root_key}\shell\open\command"),
            None,
            &format!("\"{exe_str}\" \"%1\""),
        )?;
        Ok(())
    }

    /// Bind this Windows process to Tofu's explicit Application User Model ID
    /// so taskbar grouping, shortcuts, and notifications share one identity.
    pub fn set_app_user_model_id_native(app_id: &str) {
        if app_id.trim().is_empty() {
            return;
        }
        let wide = wide_nul(app_id);
        // SAFETY: NUL-terminated UTF-16 AppUserModelID string.
        let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(wide.as_ptr()) };
    }

    /// Query the primary monitor's usable work area (excluding the taskbar)
    /// normalized into 96-DPI logical DIPs regardless of process DPI awareness.
    pub fn primary_work_area_dip_native() -> Option<super::WorkArea> {
        let mut rect = Rect::default();
        // SAFETY: `rect` is a valid writable Win32 RECT for SPI_GETWORKAREA.
        if unsafe {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                (&mut rect as *mut Rect).cast::<c_void>(),
                0,
            )
        } == 0
        {
            return None;
        }
        let dpi = unsafe {
            let dc = GetDC(null_mut());
            if dc.is_null() {
                96
            } else {
                let px = GetDeviceCaps(dc, LOGPIXELSX);
                ReleaseDC(null_mut(), dc);
                px
            }
        };
        super::work_area_from_rect_and_dpi(rect.left, rect.top, rect.right, rect.bottom, dpi)
    }

    struct EnumPidState {
        target_pid: u32,
        found_hwnd: Handle,
    }

    extern "system" fn find_top_window_for_pid(hwnd: Handle, lparam: isize) -> Bool {
        if lparam == 0 {
            return 0;
        }
        // SAFETY: `lparam` points to `EnumPidState` living on the caller's stack
        // for the synchronous duration of `EnumWindows`.
        let state = unsafe { &mut *(lparam as *mut EnumPidState) };
        let mut pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid != state.target_pid {
            return 1;
        }
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        if !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null() {
            return 1;
        }
        let mut rect = Rect::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return 1;
        }
        if rect.right - rect.left < 160 || rect.bottom - rect.top < 120 {
            return 1;
        }
        state.found_hwnd = hwnd;
        0
    }

    fn apply_dwm_frame_to_hwnd(hwnd: Handle, style: super::WindowFrameStyle) {
        let dark: Bool = if style.dark_mode { 1 } else { 0 };
        let corner: u32 = DWMWCP_ROUND;
        // SAFETY: all attributes pass exact 4-byte Win32 scalar values for `hwnd`.
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const Bool).cast::<c_void>(),
                std::mem::size_of::<Bool>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&corner as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            if let Some((r, g, b)) = style.caption_rgb {
                let color = super::rgb_to_win32_colorref(r, g, b);
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_CAPTION_COLOR,
                    (&color as *const u32).cast::<c_void>(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
            if let Some((r, g, b)) = style.text_rgb {
                let color = super::rgb_to_win32_colorref(r, g, b);
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TEXT_COLOR,
                    (&color as *const u32).cast::<c_void>(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
            if let Some((r, g, b)) = style.border_rgb {
                let color = super::rgb_to_win32_colorref(r, g, b);
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_BORDER_COLOR,
                    (&color as *const u32).cast::<c_void>(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
        }
    }

    fn apply_window_icon_from_ico(hwnd: Handle, ico_path: &Path) {
        let norm = super::normalize_windows_verbatim(ico_path.to_path_buf());
        let wide: Vec<u16> = norm
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated UTF-16; returned HICONs remain owned
        // for the lifetime of this launcher process while the app window uses them.
        unsafe {
            let big = LoadImageW(
                null_mut(),
                wide.as_ptr(),
                IMAGE_ICON,
                32,
                32,
                LR_LOADFROMFILE,
            );
            if !big.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_BIG, big as isize);
            }
            let small = LoadImageW(
                null_mut(),
                wide.as_ptr(),
                IMAGE_ICON,
                16,
                16,
                LR_LOADFROMFILE,
            );
            if !small.is_null() {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small as isize);
            }
        }
    }

    /// Asynchronously locate the visible top-level window created by `pid` and
    /// polish its native Win32 outer frame (Windows 11 DWM rounded corners,
    /// caption/border/text colors, dark/light mode, and crisp `tofu.ico` icon).
    pub fn style_app_window_for_pid_native(
        pid: u32,
        icon_path: Option<std::path::PathBuf>,
        style: super::WindowFrameStyle,
    ) {
        if pid == 0 {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("tofu-win-frame-polish".into())
            .spawn(move || {
                for _ in 0..80 {
                    let mut state = EnumPidState {
                        target_pid: pid,
                        found_hwnd: null_mut(),
                    };
                    // SAFETY: `state` lives on this stack frame for `EnumWindows`.
                    unsafe {
                        EnumWindows(
                            find_top_window_for_pid,
                            (&mut state as *mut EnumPidState) as isize,
                        );
                    }
                    if !state.found_hwnd.is_null() {
                        apply_dwm_frame_to_hwnd(state.found_hwnd, style);
                        if let Some(ref ico) = icon_path {
                            if ico.is_file() {
                                apply_window_icon_from_ico(state.found_hwnd, ico);
                            }
                        }
                        return;
                    }
                    if !pid_is_alive(pid) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(75));
                }
            });
    }
}

#[cfg(windows)]
pub use imp::*;

/// Best-effort per-user URL protocol registration (Windows HKCU; no-op on
/// Unix where macOS `Info.plist` / Linux `.desktop` own registration).
pub fn ensure_url_protocol_registered(scheme: &str, exe_path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        imp::register_url_protocol_hkcu(scheme, exe_path)
    }
    #[cfg(not(windows))]
    {
        let _ = (scheme, exe_path);
        Ok(())
    }
}

/// Show a native Win32 error dialog on Windows (no-op on non-Windows targets).
pub fn show_error_dialog(title: &str, message: &str) {
    #[cfg(windows)]
    {
        imp::show_error_dialog_native(title, message);
    }
    #[cfg(not(windows))]
    {
        let _ = (title, message);
    }
}

/// Bind this process to an explicit Windows AppUserModelID (no-op on Unix).
pub fn set_app_user_model_id(app_id: &str) {
    #[cfg(windows)]
    {
        imp::set_app_user_model_id_native(app_id);
    }
    #[cfg(not(windows))]
    {
        let _ = app_id;
    }
}

/// Return the primary monitor's usable work area in logical DIPs on Windows
/// (`None` on Unix where desktop shells use proportional defaults).
pub fn primary_work_area_dip() -> Option<WorkArea> {
    #[cfg(windows)]
    {
        imp::primary_work_area_dip_native()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Best-effort native Windows outer-frame styling (DWM caption/border/corners +
/// Tofu icon) for a newly spawned standalone desktop app window (no-op on Unix).
pub fn style_app_window_for_pid(pid: u32, icon_path: Option<PathBuf>, style: WindowFrameStyle) {
    #[cfg(windows)]
    {
        imp::style_app_window_for_pid_native(pid, icon_path, style);
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, icon_path, style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn win32_colorref_and_dpi_work_area_math_are_exact() {
        assert_eq!(rgb_to_win32_colorref(0xF1, 0xEA, 0xDC), 0x00DC_EAF1);
        assert_eq!(rgb_to_win32_colorref(0x22, 0x17, 0x0F), 0x000F_1722);
        // 1920x1080 @ 150% DPI (144) with 60px taskbar -> 1280x680 DIP work area.
        assert_eq!(
            work_area_from_rect_and_dpi(0, 0, 1920, 1020, 144),
            Some(WorkArea {
                x: 0,
                y: 0,
                width: 1280,
                height: 680,
            })
        );
        // DPI-unaware 96 DPI already returns logical DIPs unchanged.
        assert_eq!(
            work_area_from_rect_and_dpi(0, 0, 1536, 816, 96),
            Some(WorkArea {
                x: 0,
                y: 0,
                width: 1536,
                height: 816,
            })
        );
        assert_eq!(work_area_from_rect_and_dpi(0, 0, 0, 0, 96), None);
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
