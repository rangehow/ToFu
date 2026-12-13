//! Shared Linux process-death evidence for abandoned journal recovery.
//! Captured boot/PID-namespace/start identity belongs to the storage owner.
//! Missing/inaccessible evidence refuses; elapsed time never grants takeover.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Storage,
}

use serde_json::{json, Value};
use std::io;

#[cfg(target_os = "linux")]
fn kernel_scope() -> io::Result<(String, u64)> {
    use std::os::unix::fs::MetadataExt;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let boot = boot.trim().to_owned();
    // NSpid is expressed from the mounted procfs view through the caller's
    // namespace. A parent-namespace procfs view cannot prove PID identity here.
    let status = std::fs::read_to_string("/proc/self/status")?;
    let pids = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .ok_or_else(|| io::Error::other("PID namespace view unavailable"))?;
    let pids: Vec<_> = pids.split_whitespace().collect();
    if pids.len() != 1 || pids[0].parse::<u32>().ok() != Some(std::process::id()) {
        return Err(io::Error::other(
            "procfs PID view differs from the caller namespace",
        ));
    }
    let namespace = std::fs::metadata("/proc/self/ns/pid")?.ino();
    if boot.is_empty() || namespace == 0 {
        return Err(io::Error::other(
            "checkpoint writer kernel scope unavailable",
        ));
    }
    Ok((boot, namespace))
}

/// Returns (state, num_threads, start_ticks) from one /proc/<pid>/stat line.
fn process_stat(raw: &str) -> io::Result<(&str, u64, u64)> {
    // comm may contain spaces or parentheses; the final ')' closes field 2.
    let (_, fields) = raw
        .rsplit_once(')')
        .ok_or_else(|| io::Error::other("malformed process stat"))?;
    let mut fields = fields.split_whitespace();
    let state = fields
        .next()
        .ok_or_else(|| io::Error::other("missing process state"))?;
    let threads = fields
        .nth(16)
        .ok_or_else(|| io::Error::other("missing process thread count"))?
        .parse::<u64>()
        .map_err(io::Error::other)?;
    let start = fields
        .nth(1)
        .ok_or_else(|| io::Error::other("missing process start"))?
        .parse::<u64>()
        .map_err(io::Error::other)?;
    if start == 0 {
        return Err(io::Error::other("invalid process start"));
    }
    Ok((state, threads, start))
}

pub fn capture() -> Option<Value> {
    capture_pid(std::process::id())
}

/// Capture a local child identity before releasing its execution gate.
pub fn capture_pid(pid: u32) -> Option<Value> {
    #[cfg(target_os = "linux")]
    {
        if pid == 0 {
            return None;
        }
        let (boot, namespace) = kernel_scope().ok()?;
        let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        if raw.split_whitespace().next()?.parse::<u32>().ok()? != pid {
            return None;
        }
        let (_, _, start) = process_stat(&raw).ok()?;
        Some(json!({"boot_id":boot,"pid_namespace":namespace,
                    "pid":pid,"start_ticks":start}))
    }
    #[cfg(target_os = "macos")]
    {
        macos_capture_pid(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_boot_id() -> Option<String> {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut tv as *mut libc::timeval).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || tv.tv_sec <= 0 {
        return None;
    }
    Some(format!("macos-boot-{}-{}", tv.tv_sec, tv.tv_usec))
}

#[cfg(target_os = "macos")]
fn macos_pid_start_us(pid: u32) -> Option<u64> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if ret != size {
        return None;
    }
    let start_us = info
        .pbi_start_tvsec
        .saturating_mul(1_000_000)
        .saturating_add(info.pbi_start_tvusec);
    (start_us > 0).then_some(start_us)
}

#[cfg(target_os = "macos")]
fn macos_capture_pid(pid: u32) -> Option<Value> {
    let boot = macos_boot_id()?;
    let start = macos_pid_start_us(pid)?;
    Some(json!({
        "boot_id": boot,
        "pid_namespace": 1u64,
        "pid": pid,
        "start_ticks": start,
    }))
}

#[cfg(target_os = "macos")]
fn macos_quiescent(identity: &Value) -> Result<bool, Error> {
    let boot = macos_boot_id().ok_or(Error::Storage)?;
    if identity["boot_id"].as_str() != Some(boot.as_str()) {
        return Ok(false);
    }
    let pid = identity["pid"]
        .as_u64()
        .filter(|p| *p > 0 && *p <= i32::MAX as u64)
        .ok_or(Error::Invalid)?;
    let start = identity["start_ticks"]
        .as_u64()
        .filter(|s| *s > 0)
        .ok_or(Error::Invalid)?;
    match macos_pid_start_us(pid as u32) {
        Some(live_start) => Ok(live_start != start),
        None => {
            if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
                match io::Error::last_os_error().raw_os_error() {
                    Some(libc::ESRCH) => Ok(true),
                    Some(libc::EPERM) => Ok(false),
                    _ => Err(Error::Storage),
                }
            } else {
                Ok(false)
            }
        }
    }
}

pub fn quiescent(identity: &Value) -> Result<bool, Error> {
    quiescent_with(identity, true)
}

/// Notify the exact Linux command supervisor named by a captured identity.
/// The descriptor pins the process across verification and notification.
#[cfg(target_os = "linux")]
pub fn request_supervisor_stop(identity: &Value) -> io::Result<bool> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let Some(pid) = identity["pid"]
        .as_u64()
        .and_then(|pid| libc::pid_t::try_from(pid).ok())
        .filter(|pid| *pid > 0)
    else {
        return Ok(false);
    };
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    // SAFETY: pidfd_open returned a newly owned descriptor.
    let process = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    if capture_pid(pid as u32).as_ref() != Some(identity)
        || unsafe { libc::getsid(pid) } != pid
        || unsafe { libc::getpgid(pid) } != pid
    {
        return Ok(false);
    }
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            process.as_raw_fd(),
            libc::SIGUSR1,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

/// Adapt the historical Research action owner to the same local kernel proof.
/// Identities outside the original hostname, boot and PID namespace are left
/// to the owner of their retirement evidence.
pub fn legacy_research_writer_quiescent(identity: &Value) -> Result<bool, Error> {
    #[cfg(target_os = "linux")]
    {
        let Some(host) = identity["host"].as_str() else {
            return Err(Error::Invalid);
        };
        if host != kernel_hostname()? {
            return Ok(false);
        }
        let number = |field| {
            identity[field]
                .as_str()
                .and_then(|v| {
                    v.parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0 && n.to_string() == v)
                })
                .ok_or(Error::Invalid)
        };
        quiescent(&json!({
            "boot_id": identity["boot"], "pid_namespace": number("pid_namespace")?,
            "pid": identity["pid"], "start_ticks": number("started")?,
        }))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = identity;
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
fn kernel_hostname() -> Result<String, Error> {
    // Linux caps hostnames at 64 bytes. Preserve the kernel bytewise identity.
    let mut buffer = [0u8; 65];
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if status != 0 {
        return Err(Error::Storage);
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(Error::Storage)?;
    let host = std::str::from_utf8(&buffer[..end]).map_err(|_| Error::Storage)?;
    Ok(host.to_owned())
}

fn quiescent_with(identity: &Value, use_pidfd: bool) -> Result<bool, Error> {
    #[cfg(target_os = "linux")]
    {
        linux_quiescent(identity, use_pidfd, |pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
        })
    }
    #[cfg(target_os = "macos")]
    {
        let _ = use_pidfd;
        macos_quiescent(identity)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (identity, use_pidfd);
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
fn linux_quiescent(
    identity: &Value,
    use_pidfd: bool,
    read_stat: impl FnOnce(u64) -> io::Result<String>,
) -> Result<bool, Error> {
    let (boot, namespace) = kernel_scope().map_err(|_| Error::Storage)?;
    if identity["boot_id"].as_str() != Some(boot.as_str())
        || identity["pid_namespace"].as_u64() != Some(namespace)
    {
        return Ok(false);
    }
    let pid = identity["pid"]
        .as_u64()
        .filter(|p| *p > 0 && *p <= i32::MAX as u64)
        .ok_or(Error::Invalid)?;
    let start = identity["start_ticks"]
        .as_u64()
        .filter(|s| *s > 0)
        .ok_or(Error::Invalid)?;
    // pidfd bypasses procfs hidepid: ENOENT from a hidden /proc directory
    // alone is never death evidence. Poll waits for the entire thread group
    // to exit, rather than trusting a zombie group leader's stat state.
    use std::os::fd::{FromRawFd, OwnedFd};
    let raw_fd = if use_pidfd {
        unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) }
    } else {
        -1
    };
    let process = if raw_fd >= 0 {
        let process = unsafe { OwnedFd::from_raw_fd(raw_fd as libc::c_int) };
        if pidfd_exited(&process)? {
            return Ok(true);
        }
        Some(process)
    } else {
        if use_pidfd {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => return Ok(true),
                // Linux before 5.3 lacks pidfd_open.
                Some(libc::ENOSYS) => {}
                _ => return Err(Error::Storage),
            }
        }
        // kill(2) existence is kernel evidence that hidepid cannot hide.
        if !signal_target_exists(pid as libc::pid_t)? {
            return Ok(true);
        }
        None
    };
    let stat = read_stat(pid).and_then(|raw| {
        let (state, threads, current_start) = process_stat(&raw)?;
        // A recycled PID proves that the captured process is gone.
        // Without pidfd, a zombie leader proves group exit only after
        // its kernel thread count drops to the leader itself.
        Ok(current_start != start
            || (process.is_none() && matches!(state, "Z" | "X") && threads <= 1))
    });
    match stat {
        Ok(exited) => Ok(exited),
        Err(error) => {
            // A task can exit after the first poll and while procfs is
            // serving its stat file. Only the same pinned descriptor can
            // distinguish that race from an unavailable procfs witness.
            if let Some(process) = process.as_ref() {
                if pidfd_exited(process)? {
                    return Ok(true);
                }
            }
            if error.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(Error::Storage)
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn pidfd_exited(process: &std::os::fd::OwnedFd) -> Result<bool, Error> {
    use std::os::fd::AsRawFd;
    let mut event = libc::pollfd {
        fd: process.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut event, 1, 0) } < 0 {
        return Err(Error::Storage);
    }
    Ok(event.revents & libc::POLLIN != 0)
}

#[cfg(target_os = "linux")]
fn signal_target_exists(pid: libc::pid_t) -> Result<bool, Error> {
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(true);
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(Error::Storage),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn process_exit_during_procfs_read_is_proved_with_the_same_pidfd() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let identity = capture_pid(child.id()).unwrap();
        let observed = linux_quiescent(&identity, true, |_| {
            child.kill().unwrap();
            child.wait().unwrap();
            Err(io::Error::from_raw_os_error(libc::ESRCH))
        });
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(observed, Ok(true));
    }
    #[test]
    fn stat_handles_parentheses_and_rejects_malformed_or_zero_start_lines() {
        let pad16 = vec!["0"; 16].join(" ");
        let nested_comm = format!("23 (worker (name) ) extra) Z {pad16} 3 0 456 0");
        assert_eq!(process_stat(&nested_comm).unwrap(), ("Z", 3, 456));

        let max_start = format!("99 (a b c) R {pad16} 1 0 {} 0", u64::MAX);
        assert_eq!(process_stat(&max_start).unwrap(), ("R", 1, u64::MAX));

        assert_eq!(
            process_stat("23 worker S 0").unwrap_err().to_string(),
            "malformed process stat"
        );
        assert_eq!(
            process_stat("23 (worker)").unwrap_err().to_string(),
            "missing process state"
        );
        assert_eq!(
            process_stat("23 (worker) S 0").unwrap_err().to_string(),
            "missing process thread count"
        );
        assert!(
            process_stat(&format!("23 (worker) S {pad16} notanumber 0 456"))
                .unwrap_err()
                .to_string()
                .contains("invalid digit")
        );
        assert_eq!(
            process_stat(&format!("23 (worker) S {pad16} 2 0"))
                .unwrap_err()
                .to_string(),
            "missing process start"
        );
        assert!(process_stat(&format!("23 (worker) S {pad16} 2 0 badstart"))
            .unwrap_err()
            .to_string()
            .contains("invalid digit"));
        assert_eq!(
            process_stat(&format!("23 (worker) S {pad16} 2 0 0"))
                .unwrap_err()
                .to_string(),
            "invalid process start"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn invalid_identities_return_typed_invalid_error_and_capture_rejects_pid_zero() {
        assert_eq!(capture_pid(0), None);
        let identity = capture().unwrap();

        for mut bad in [
            {
                let mut v = identity.clone();
                v["pid"] = json!(0);
                v
            },
            {
                let mut v = identity.clone();
                v["pid"] = json!((i32::MAX as u64) + 1);
                v
            },
            {
                let mut v = identity.clone();
                v["start_ticks"] = json!(0);
                v
            },
            {
                let mut v = identity.clone();
                v["pid"] = json!("not-a-number");
                v
            },
        ] {
            for use_pidfd in [true, false] {
                assert_eq!(
                    quiescent_with(&bad, use_pidfd),
                    Err(Error::Invalid),
                    "expected Error::Invalid for {bad}"
                );
            }
            bad["start_ticks"] = json!(null);
            assert_eq!(quiescent(&bad), Err(Error::Invalid));
        }

        let host = kernel_hostname().unwrap();
        assert_eq!(
            legacy_research_writer_quiescent(&json!({})),
            Err(Error::Invalid)
        );
        // Leading zero in decimal string is rejected by canonical integer roundtrip.
        let leading_zero = json!({
            "host": host,
            "boot": identity["boot_id"],
            "pid_namespace": format!("0{}", identity["pid_namespace"]),
            "pid": identity["pid"],
            "started": identity["start_ticks"].as_u64().unwrap().to_string(),
        });
        assert_eq!(
            legacy_research_writer_quiescent(&leading_zero),
            Err(Error::Invalid)
        );
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn live_writer_foreign_kernel_and_pid_namespace_do_not_grant_recovery() {
        let identity = capture().unwrap();
        for use_pidfd in [true, false] {
            assert_eq!(quiescent_with(&identity, use_pidfd), Ok(false));
            let mut foreign = identity.clone();
            foreign["boot_id"] = json!("other-boot");
            assert_eq!(quiescent_with(&foreign, use_pidfd), Ok(false));
            foreign = identity.clone();
            foreign["pid_namespace"] = json!(0);
            assert_eq!(quiescent_with(&foreign, use_pidfd), Ok(false));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn legacy_research_writer_requires_the_original_hostname() {
        let writer = capture().unwrap();
        let mut legacy = json!({
            "host":kernel_hostname().unwrap(),
            "boot":writer["boot_id"],
            "pid_namespace":writer["pid_namespace"].as_u64().unwrap().to_string(),
            "pid":writer["pid"],
            "started":writer["start_ticks"].as_u64().unwrap().to_string(),
        });
        assert_eq!(legacy_research_writer_quiescent(&legacy), Ok(false));
        legacy["started"] = json!((writer["start_ticks"].as_u64().unwrap() + 1).to_string());
        assert_eq!(legacy_research_writer_quiescent(&legacy), Ok(true));
        legacy["host"] = json!(format!("other-{}", legacy["host"].as_str().unwrap()));
        assert_eq!(legacy_research_writer_quiescent(&legacy), Ok(false));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn writer_crash_child() {
        let Ok(path) = std::env::var("TOFU_CHECKPOINT_WRITER_TEST_READY") else {
            return;
        };
        let path = std::path::PathBuf::from(path);
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, serde_json::to_vec(&capture().unwrap()).unwrap()).unwrap();
        if std::env::var_os("TOFU_CHECKPOINT_WRITER_TEST_EXIT_LEADER").is_some() {
            extern "C" fn exit_calling_thread(_: libc::c_int) {
                unsafe { libc::syscall(libc::SYS_exit, 0) };
            }
            // Only the group leader exits; this test thread keeps the group alive.
            unsafe {
                libc::signal(
                    libc::SIGUSR1,
                    exit_calling_thread as *const () as libc::sighandler_t,
                );
                let pid = libc::getpid();
                assert_eq!(libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR1), 0);
            }
        }
        std::fs::rename(temporary, path).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    #[cfg(target_os = "linux")]
    struct Child(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(target_os = "linux")]
    fn spawn_writer(ready: &std::path::Path, exit_leader: bool) -> (Child, Value) {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "checkpoint_writer::tests::writer_crash_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_WRITER_TEST_READY", ready)
            .stdout(std::process::Stdio::null());
        if exit_leader {
            command.env("TOFU_CHECKPOINT_WRITER_TEST_EXIT_LEADER", "1");
        }
        let mut child = Child(command.spawn().unwrap());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready.exists() {
            assert!(child.0.try_wait().unwrap().is_none());
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let identity = serde_json::from_slice(&std::fs::read(ready).unwrap()).unwrap();
        (child, identity)
    }

    #[cfg(target_os = "linux")]
    fn wait_until_quiescent(identity: &Value, use_pidfd: bool) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !quiescent_with(identity, use_pidfd).unwrap() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn pidfd_requires_real_exit_and_distinguishes_a_recycled_pid_identity() {
        let directory = tempfile::tempdir().unwrap();
        let (mut child, identity) = spawn_writer(&directory.path().join("ready"), false);
        let mut recycled = identity.clone();
        recycled["start_ticks"] = json!(identity["start_ticks"].as_u64().unwrap() + 1);
        for use_pidfd in [true, false] {
            assert_eq!(quiescent_with(&identity, use_pidfd), Ok(false));
            assert_eq!(quiescent_with(&recycled, use_pidfd), Ok(true));
        }
        child.0.kill().unwrap();
        // An exited but unreaped process is observed through its pidfd too.
        for use_pidfd in [true, false] {
            wait_until_quiescent(&identity, use_pidfd);
        }
        child.0.wait().unwrap();
        for use_pidfd in [true, false] {
            assert_eq!(quiescent_with(&identity, use_pidfd), Ok(true));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn zombie_leader_with_live_threads_is_not_writer_death() {
        let directory = tempfile::tempdir().unwrap();
        let (mut child, identity) = spawn_writer(&directory.path().join("ready"), true);
        let stat_path = format!("/proc/{}/stat", child.0.id());
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let raw = std::fs::read_to_string(&stat_path).unwrap();
            let (state, threads, _) = process_stat(&raw).unwrap();
            if state == "Z" {
                assert!(
                    threads > 1,
                    "the writer's surviving thread must keep its group alive"
                );
                break;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for use_pidfd in [true, false] {
            assert_eq!(quiescent_with(&identity, use_pidfd), Ok(false));
        }
        child.0.kill().unwrap();
        for use_pidfd in [true, false] {
            wait_until_quiescent(&identity, use_pidfd);
        }
        child.0.wait().unwrap();
        for use_pidfd in [true, false] {
            assert_eq!(quiescent_with(&identity, use_pidfd), Ok(true));
        }
    }
}
