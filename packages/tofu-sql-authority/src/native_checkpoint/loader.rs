//! Sealed `memfd_create` + SHA-256 + `dlopen` C ABI v3 library loader
//! (`lib/native_binary/__init__.py::_seal` + `native_checkpoint.py`).

use std::ffi::{c_void, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::ABI_VERSION;

pub type CheckpointCallbackFn = unsafe extern "C" fn(
    context: *mut c_void,
    request: *const u8,
    request_length: usize,
    response: *mut u8,
    response_capacity: usize,
    response_length: *mut usize,
) -> u32;

pub type AbiVersionFn = unsafe extern "C" fn() -> u32;

pub type OpenFn = unsafe extern "C" fn(
    tenant: u64,
    owner: u64,
    document_bytes: usize,
    identity_bytes: usize,
    callback: CheckpointCallbackFn,
    context: *mut c_void,
    handle: *mut u64,
) -> u32;

pub type ControlFn = unsafe extern "C" fn(
    handle: u64,
    operation: *const u8,
    operation_length: usize,
    request: *const u8,
    request_length: usize,
    deadline_unix_ms: u64,
    response: *mut u8,
    response_capacity: usize,
    response_length: *mut usize,
) -> u32;

pub type CloseFn = unsafe extern "C" fn(handle: u64) -> u32;

pub type ValidateHandoffFn = unsafe extern "C" fn(
    tenant: u64,
    owner: u64,
    document_bytes: usize,
    identity_bytes: usize,
    request: *const u8,
    request_length: usize,
    observations: *const u8,
    observations_length: usize,
) -> u32;

pub type GoalTransactionFn = unsafe extern "C" fn(
    tenant: u64,
    owner: u64,
    document_bytes: usize,
    identity_bytes: usize,
    request: *const u8,
    request_length: usize,
    callback: CheckpointCallbackFn,
    context: *mut c_void,
    response: *mut u8,
    response_capacity: usize,
    response_length: *mut usize,
) -> u32;

#[derive(Clone, Copy)]
pub struct LoadedSymbols {
    pub abi_version: AbiVersionFn,
    pub open: OpenFn,
    pub control: ControlFn,
    pub close: CloseFn,
    pub validate_handoff: ValidateHandoffFn,
    pub goal_transaction: GoalTransactionFn,
}

/// Owns the `dlopen` handle and the sealed `memfd` backing image.
/// Unloaded explicitly via `unload()` ONLY after the native close barrier succeeds.
pub struct LoadedLibraryHandle {
    dl_handle: *mut c_void,
    _image_fd: OwnedFd,
}

// Guarded by Mutex<Option<LoadedLibraryHandle>> and only unloaded once active == 0.
unsafe impl Send for LoadedLibraryHandle {}
unsafe impl Sync for LoadedLibraryHandle {}

impl LoadedLibraryHandle {
    pub fn unload(self) -> Result<(), String> {
        let rc = unsafe { libc::dlclose(self.dl_handle) };
        drop(self._image_fd);
        if rc != 0 {
            return Err("native SQL checkpoint dlclose failed".into());
        }
        Ok(())
    }
}

fn write_all_fd(fd: libc::c_int, mut slice: &[u8]) -> Result<(), String> {
    while !slice.is_empty() {
        let written = unsafe { libc::write(fd, slice.as_ptr().cast::<c_void>(), slice.len()) };
        if written < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err("native executable copy failed".into());
        }
        if written == 0 {
            return Err("native executable copy failed".into());
        }
        slice = &slice[written as usize..];
    }
    Ok(())
}

/// Verify then seal the exact regular ELF bytes executed, preventing TOCTOU path replacement.
pub fn seal_image(binary: &Path, expected_sha256: &str, limit: usize) -> Result<OwnedFd, String> {
    let memfd_name = CString::new("tofu-native").expect("static name");
    let raw_image = unsafe { libc::memfd_create(memfd_name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if raw_image < 0 {
        return Err("native sealed execution is unavailable".into());
    }
    let image_fd = unsafe { OwnedFd::from_raw_fd(raw_image) };

    let c_path =
        CString::new(binary.as_os_str().as_bytes()).map_err(|_| "native executable path contains NUL".to_owned())?;
    let raw_source = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if raw_source < 0 {
        return Err(format!("native executable open failed: {}", std::io::Error::last_os_error()));
    }
    let source_fd = unsafe { OwnedFd::from_raw_fd(raw_source) };

    let mut stat_buf = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(source_fd.as_raw_fd(), stat_buf.as_mut_ptr()) } != 0 {
        return Err("native executable stat failed".into());
    }
    let info = unsafe { stat_buf.assume_init() };
    if (info.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err("native executable source must be a regular file".into());
    }
    if info.st_size < 0 || (info.st_size as u64) > (limit as u64) {
        return Err("native executable byte budget exceeded".into());
    }

    let mut hasher = Sha256::new();
    let mut total: usize = 0;
    let mut magic = [0u8; 4];
    let mut magic_len: usize = 0;
    let mut buffer = [0u8; 65_536];

    loop {
        let count = unsafe { libc::read(source_fd.as_raw_fd(), buffer.as_mut_ptr().cast::<c_void>(), buffer.len()) };
        if count < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err("native executable read failed".into());
        }
        if count == 0 {
            break;
        }
        let chunk = &buffer[..count as usize];
        if magic_len < 4 {
            let need = (4 - magic_len).min(chunk.len());
            magic[magic_len..magic_len + need].copy_from_slice(&chunk[..need]);
            magic_len += need;
            if magic_len == 4 && &magic != b"\x7fELF" {
                return Err("native executable must be an ELF artifact".into());
            }
        }
        total = total.checked_add(chunk.len()).ok_or_else(|| "native executable byte budget exceeded".to_owned())?;
        if total > limit {
            return Err("native executable byte budget exceeded".into());
        }
        hasher.update(chunk);
        write_all_fd(image_fd.as_raw_fd(), chunk)?;
    }
    drop(source_fd);

    if magic_len < 4 || &magic != b"\x7fELF" {
        return Err("native executable must be an ELF artifact".into());
    }
    if hex::encode(hasher.finalize()) != expected_sha256 {
        return Err("native executable checksum differs".into());
    }
    let all_seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    if unsafe { libc::fcntl(image_fd.as_raw_fd(), libc::F_ADD_SEALS, all_seals) } != 0 {
        return Err("native executable sealing failed".into());
    }
    Ok(image_fd)
}

unsafe fn lookup_symbol(handle: *mut c_void, name: &str) -> Result<*mut c_void, String> {
    let c_name = CString::new(name).expect("symbol name");
    let ptr = libc::dlsym(handle, c_name.as_ptr());
    if ptr.is_null() {
        return Err(format!("native SQL checkpoint symbol missing: {name}"));
    }
    Ok(ptr)
}

pub fn load_library(
    binary: &Path,
    expected_sha256: &str,
    limit: usize,
) -> Result<(LoadedSymbols, LoadedLibraryHandle), String> {
    let image_fd = seal_image(binary, expected_sha256, limit)?;
    let fd_path = CString::new(format!("/proc/self/fd/{}", image_fd.as_raw_fd())).expect("fd path");
    let dl_handle = unsafe { libc::dlopen(fd_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if dl_handle.is_null() {
        return Err("native SQL checkpoint dlopen failed".into());
    }
    let resolved = unsafe {
        (|| -> Result<LoadedSymbols, String> {
            let abi_version: AbiVersionFn =
                std::mem::transmute(lookup_symbol(dl_handle, "tofu_checkpoint_storage_abi_version")?);
            let open: OpenFn = std::mem::transmute(lookup_symbol(dl_handle, "tofu_checkpoint_storage_open")?);
            let control: ControlFn = std::mem::transmute(lookup_symbol(dl_handle, "tofu_checkpoint_storage_control")?);
            let close: CloseFn = std::mem::transmute(lookup_symbol(dl_handle, "tofu_checkpoint_storage_close")?);
            let validate_handoff: ValidateHandoffFn =
                std::mem::transmute(lookup_symbol(dl_handle, "tofu_checkpoint_storage_validate_handoff")?);
            let goal_transaction: GoalTransactionFn =
                std::mem::transmute(lookup_symbol(dl_handle, "tofu_checkpoint_storage_goal_transaction")?);
            if abi_version() != ABI_VERSION {
                return Err("native SQL checkpoint ABI differs".into());
            }
            Ok(LoadedSymbols { abi_version, open, control, close, validate_handoff, goal_transaction })
        })()
    };
    match resolved {
        Ok(symbols) => Ok((symbols, LoadedLibraryHandle { dl_handle, _image_fd: image_fd })),
        Err(error) => {
            unsafe {
                libc::dlclose(dl_handle);
            }
            drop(image_fd);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn seal_rejects_non_elf_bad_hash_oversize_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let bad_elf = dir.path().join("not-elf.so");
        fs::write(&bad_elf, b"not-an-elf-binary").unwrap();
        let digest = hex::encode(Sha256::digest(b"not-an-elf-binary"));
        assert!(seal_image(&bad_elf, &digest, 1024).unwrap_err().contains("ELF"));

        let fake_elf = dir.path().join("fake.so");
        let bytes = b"\x7fELFfake-payload";
        fs::write(&fake_elf, bytes).unwrap();
        let good_digest = hex::encode(Sha256::digest(bytes));
        assert!(seal_image(&fake_elf, &"0".repeat(64), 1024).unwrap_err().contains("checksum"));
        assert!(seal_image(&fake_elf, &good_digest, 4).unwrap_err().contains("budget"));
        assert!(seal_image(dir.path(), &good_digest, 1024).unwrap_err().contains("regular file"));

        let sealed = seal_image(&fake_elf, &good_digest, 1024).unwrap();
        let seals = unsafe { libc::fcntl(sealed.as_raw_fd(), libc::F_GET_SEALS) };
        let expected_seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
        assert_eq!(seals & expected_seals, expected_seals);
    }
}
