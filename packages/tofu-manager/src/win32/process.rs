//! Win32 Job Objects, process identity/liveness/termination, named mutexes, and OS CSPRNG.

use super::time::{FileTime, UNIX_EPOCH_FILETIME_100NS};
use std::ffi::c_void;
use std::io;
use std::os::windows::io::AsRawHandle;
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
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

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
    fn CreateMutexW(
        security_attributes: *const c_void,
        initial_owner: Bool,
        name: *const u16,
    ) -> Handle;
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(algorithm: *mut c_void, buffer: *mut u8, buffer_len: u32, flags: u32)
        -> i32;
}

pub(crate) fn wide_nul(text: &str) -> Vec<u16> {
    text.chars()
        .map(|ch| if ch == '\0' { ' ' } else { ch })
        .collect::<String>()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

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
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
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

/// An owned Win32 named mutex handle (used by `Tofu.exe` so the Inno Setup
/// installer detects a live instance cleanly during upgrades).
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
