//! Win32 file locking, file handle identity, disk capacity, and host memory queries.

use super::console::valid_handle;
use super::process::{Bool, Handle};
use super::time::FileTime;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;

pub const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
pub const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
pub const ADVISORY_TAIL_LOCK_OFFSET: u32 = 0x7FFF_FFFF;
const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;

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

#[link(name = "kernel32")]
extern "system" {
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
    fn GetStdHandle(std_handle: u32) -> Handle;
    fn GetFileInformationByHandle(file: Handle, information: *mut ByHandleFileInformation) -> Bool;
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

pub fn lock_file_advisory_tail(file: &File, exclusive: bool, nonblocking: bool) -> io::Result<()> {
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

/// Return `(volume_serial_number, file_index, number_of_links)` for an
/// open Windows file handle via `GetFileInformationByHandle`.
pub fn file_identity(file: &File) -> Option<(u64, u64, u64)> {
    let mut info = ByHandleFileInformation::default();
    // SAFETY: `file` holds a live handle and `info` is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as Handle, &mut info) } == 0 {
        return None;
    }
    let ino = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
    Some((
        info.volume_serial_number as u64,
        ino,
        info.number_of_links as u64,
    ))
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
