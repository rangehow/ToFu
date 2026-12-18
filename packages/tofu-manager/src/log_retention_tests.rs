use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

fn temp_dir(label: &str) -> PathBuf {
    let seq = ROTATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tofu-manager-log-retention-{label}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn local_epoch(year: i32, month: i32, day: i32, hour: i32, min: i32) -> f64 {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = min;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    unsafe { libc::mktime(&mut tm) as f64 }
}

fn set_mtime(path: &Path, epoch: f64) {
    let secs = epoch.floor() as libc::time_t;
    let times = [
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        },
    ];
    let c_path = path_cstring(path).unwrap();
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat failed: {}", io::Error::last_os_error());
}

#[test]
fn stream_policy_defaults_and_bounds_match_log_policy() {
    assert_eq!(
        stream_max_bytes_from_raw(SERVER_CONSOLE_DEFAULT_MAX_BYTES, None),
        32 * MIB
    );
    assert_eq!(
        stream_max_bytes_from_raw(SERVER_MANAGER_DEFAULT_MAX_BYTES, None),
        8 * MIB
    );
    assert_eq!(
        stream_max_bytes_from_raw(SERVER_MANAGER_DEFAULT_MAX_BYTES, Some("invalid")),
        8 * MIB
    );
    assert_eq!(
        stream_max_bytes_from_raw(SERVER_MANAGER_DEFAULT_MAX_BYTES, Some("10")),
        MIB
    );
    assert_eq!(
        stream_max_bytes_from_raw(
            SERVER_MANAGER_DEFAULT_MAX_BYTES,
            Some("99999999999999999999999999999999999999999")
        ),
        GIB
    );
    assert_eq!(stream_backup_count_from_raw(3, None), 3);
    assert_eq!(stream_backup_count_from_raw(3, Some("0")), 1);
    assert_eq!(stream_backup_count_from_raw(3, Some("999")), 64);
    assert_eq!(stream_backup_count_from_raw(3, Some("  5 ")), 5);
    assert_eq!(
        stream_defaults("native_storage_host"),
        Some((
            NATIVE_STORAGE_HOST_DEFAULT_MAX_BYTES,
            NATIVE_STORAGE_HOST_DEFAULT_BACKUPS
        ))
    );
}

#[test]
fn private_directory_and_file_hardening_never_follow_symlinks() {
    let dir = temp_dir("modes");
    let logs = dir.join("logs");
    assert!(!ensure_private_log_directory(&logs).unwrap());
    assert_eq!(
        fs::metadata(&logs).unwrap().permissions().mode() & 0o7777,
        0o700
    );

    fs::set_permissions(&logs, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(ensure_private_log_directory(&logs).unwrap());
    assert_eq!(
        fs::metadata(&logs).unwrap().permissions().mode() & 0o7777,
        0o700
    );

    let target = logs.join("server-console.log");
    assert!(!ensure_private_log_file(&target, true).unwrap());
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    fs::write(&target, b"keep-me\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o664)).unwrap();
    assert!(ensure_private_log_file(&target, false).unwrap());
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    assert_eq!(fs::read(&target).unwrap(), b"keep-me\n");

    // Symlink log target is refused and its destination is untouched.
    let outside = dir.join("outside.log");
    fs::write(&outside, b"owner data").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
    let linked = logs.join("linked.log");
    symlink(&outside, &linked).unwrap();
    assert!(ensure_private_log_file(&linked, true).is_err());
    assert_eq!(
        fs::metadata(&outside).unwrap().permissions().mode() & 0o7777,
        0o644
    );

    // Symlink log directory is refused.
    let real_dir = dir.join("real-dir");
    fs::create_dir(&real_dir).unwrap();
    let linked_dir = dir.join("linked-dir");
    symlink(&real_dir, &linked_dir).unwrap();
    assert!(ensure_private_log_directory(&linked_dir).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn copytruncate_preserves_descriptor_tail_boundaries_and_private_mode() {
    let dir = temp_dir("copytruncate");
    let path = dir.join("server-console.log");
    let mut writer = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    let payload = "old-line\n".repeat(300);
    writer.write_all(payload.as_bytes()).unwrap();
    let before_ino = fs::metadata(&path).unwrap().ino();

    assert!(copytruncate_if_oversize(&path, 1024, 2, crate::timing::now()).unwrap());
    assert_eq!(fs::metadata(&path).unwrap().ino(), before_ino);
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    writer.write_all(b"new-line\n").unwrap();
    drop(writer);

    assert_eq!(fs::read(&path).unwrap(), b"new-line\n");
    let backup = dir.join("server-console.log.1");
    let backup_meta = fs::metadata(&backup).unwrap();
    assert!(backup_meta.len() > 0 && backup_meta.len() <= 1024);
    assert_eq!(backup_meta.permissions().mode() & 0o7777, 0o600);

    // Exact line-boundary start keeps the first line.
    let boundary = dir.join("boundary.log");
    fs::write(&boundary, b"old-line\nkeep-one\nkeep-two\n").unwrap();
    assert!(copytruncate_if_oversize(&boundary, 18, 1, crate::timing::now()).unwrap());
    assert_eq!(
        fs::read(dir.join("boundary.log.1")).unwrap(),
        b"keep-one\nkeep-two\n"
    );

    // Incomplete trailing record is excluded.
    let trailing = dir.join("trailing.log");
    fs::write(
        &trailing,
        b"old-record\nkeep-complete\ncredential-tail-fragment",
    )
    .unwrap();
    assert!(copytruncate_if_oversize(&trailing, 40, 1, crate::timing::now()).unwrap());
    assert_eq!(
        fs::read(dir.join("trailing.log.1")).unwrap(),
        b"keep-complete\n"
    );

    // Unbounded partial record with no newline drops cleanly to empty .1 and truncated active.
    let partial = dir.join("partial.log");
    fs::write(&partial, vec![b'x'; 200]).unwrap();
    assert!(copytruncate_if_oversize(&partial, 100, 1, crate::timing::now()).unwrap());
    assert_eq!(fs::read(&partial).unwrap(), b"");
    assert_eq!(fs::read(dir.join("partial.log.1")).unwrap(), b"");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn numbered_copytruncate_grows_instead_of_dropping_todays_backup() {
    let dir = temp_dir("today");
    let now = local_epoch(2026, 11, 12, 19, 38);
    let active = dir.join("server-console.log");
    let backup1 = dir.join("server-console.log.1");
    let backup2 = dir.join("server-console.log.2");
    let backup3 = dir.join("server-console.log.3");

    fs::write(&active, "a".repeat(299) + "\n").unwrap();
    set_mtime(&active, now);
    fs::write(&backup1, "b".repeat(99) + "\n").unwrap();
    set_mtime(&backup1, local_epoch(2026, 11, 12, 9, 0));

    assert!(copytruncate_if_oversize(&active, 200, 1, now).unwrap());
    assert_eq!(fs::metadata(&backup2).unwrap().len(), 100);
    assert!(backup1.is_file());

    // An older-than-today backup at slot 3 IS dropped on the next rollover.
    fs::write(&backup3, "c".repeat(99) + "\n").unwrap();
    set_mtime(&backup3, local_epoch(2026, 11, 11, 9, 0));
    fs::write(&active, "d".repeat(299) + "\n").unwrap();
    set_mtime(&active, now);

    assert!(copytruncate_if_oversize(&active, 200, 1, now).unwrap());
    assert_eq!(fs::metadata(&backup3).unwrap().len(), 100);
    assert!(fs::read(&backup3).unwrap().starts_with(b"b"));
    assert!(!dir.join("server-console.log.4").exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn maintain_manager_logs_secures_streams_and_reports_nonfatal_failures() {
    let dir = temp_dir("maintain");
    let logs = dir.join("logs");
    let failures = maintain_manager_logs(&logs);
    assert!(failures.is_empty(), "failures={failures:?}");
    assert_eq!(
        fs::metadata(&logs).unwrap().permissions().mode() & 0o7777,
        0o700
    );
    for name in [
        "server-console.log",
        "server-manager.log",
        "native-storage-host.log",
    ] {
        let path = logs.join(name);
        assert!(path.is_file());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }

    // Replace server-console.log with a symlink: failure is reported for
    // server_console while server_manager still succeeds.
    let outside = dir.join("outside.log");
    fs::write(&outside, b"x").unwrap();
    fs::remove_file(logs.join("server-console.log")).unwrap();
    symlink(&outside, logs.join("server-console.log")).unwrap();
    let failures = maintain_manager_logs(&logs);
    assert_eq!(failures.len(), 1, "failures={failures:?}");
    assert!(
        failures[0].contains("stream=server_console"),
        "{failures:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn native_storage_host_stream_rotates_keeping_prior_generation() {
    let dir = temp_dir("storage-rotation");
    let logs = dir.join("logs");
    let path = logs.join("native-storage-host.log");
    assert!(!maintain_stream_log(&path, "native_storage_host").unwrap());
    let prior = "{\"level\":\"info\",\"message\":\"prior-generation\"}\n";
    let existing = format!("{}\n{prior}", "x".repeat(2048));
    fs::write(&path, existing.as_bytes()).unwrap();

    assert!(copytruncate_if_oversize(
        &path,
        1024,
        NATIVE_STORAGE_HOST_DEFAULT_BACKUPS,
        crate::timing::now()
    )
    .unwrap());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    let backup = logs.join("native-storage-host.log.1");
    let backed_up = fs::read_to_string(&backup).unwrap();
    assert!(
        backed_up.contains("prior-generation"),
        "prior generation must survive"
    );
    assert!(backed_up.ends_with(prior));
    assert_eq!(
        fs::metadata(&backup).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    let _ = fs::remove_dir_all(&dir);
}
#[test]
fn backup_shift_errors_surface_and_preserve_active_log() {
    let dir = temp_dir("shift-fail");
    let path = dir.join("server-console.log");
    fs::write(&path, "a".repeat(400) + "\n").unwrap();
    fs::write(dir.join("server-console.log.1"), "b".repeat(100) + "\n").unwrap();
    let blocker = dir.join("server-console.log.2");
    fs::create_dir(&blocker).unwrap();
    fs::write(blocker.join("keep"), b"x").unwrap();
    let error = copytruncate_if_oversize(&path, 100, 2, crate::timing::now()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("server-console.log.1"), "{message}");
    assert!(message.contains("server-console.log.2"), "{message}");
    assert_eq!(fs::metadata(&path).unwrap().len(), 401);
    let _ = fs::remove_dir_all(&dir);
}
