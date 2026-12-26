use super::*;

fn access() -> SshAccess {
    SshAccess {
        host: "gpu.example.com".into(),
        port: 2222,
        user: "dev".into(),
        known_hosts: "/home/owner/.ssh/known_hosts".into(),
        identity: Some("/home/owner/.ssh/id_ed25519".into()),
        host_key_sha256: "SHA256:abcdefghijklmnop".into(),
        connect_timeout_s: 15,
        proxy_jump: None,
        control_persist_s: None,
    }
}

#[test]
fn argv_pins_host_key_and_batch_mode() {
    // A long host TMPDIR can legitimately disable multiplexing. Run the
    // positive case in a private working directory with a short socket
    // path, without changing the environment of concurrent tests.
    #[cfg(unix)]
    if std::env::var_os("TOFU_TEST_SSH_ARGV_CHILD").is_none() {
        use std::os::unix::fs::PermissionsExt;

        let cwd = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let result = Command::new(std::env::current_exe().unwrap())
            .current_dir(cwd.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env("TMPDIR", ".")
            .env("TOFU_TEST_SSH_ARGV_CHILD", "1")
            .args([
                "--exact",
                &format!("{module}::argv_pins_host_key_and_batch_mode"),
            ])
            .status()
            .unwrap();
        assert!(result.success());
        let uid = rustix::process::getuid().as_raw();
        assert!(cwd.path().join(format!("tofu-ssh-ctl-{uid}")).is_dir());
        return;
    }
    let command = build_command(
        &access(),
        &RemoteOp::ReadFile {
            path: "/projects/backend/src/main.py".into(),
        },
    )
    .unwrap();
    let joined = command.argv.join(" ");
    assert!(joined.contains("BatchMode=yes"));
    assert!(joined.contains("StrictHostKeyChecking=yes"));
    assert!(joined.contains("UserKnownHostsFile=/home/owner/.ssh/known_hosts"));
    assert!(joined.contains("GlobalKnownHostsFile=/dev/null"));
    assert!(joined.contains("-p 2222"));
    assert!(joined.contains("dev@gpu.example.com"));
    #[cfg(unix)]
    {
        assert!(joined.contains("ControlMaster=auto"));
        assert!(joined.contains("ControlPersist=120"));
        assert!(joined.contains("ControlPath="));
    }
    assert!(command.argv.last().unwrap().starts_with("sh -c '"));

    // ProxyJump bastion & explicit GPU discovery telemetry parsing
    let mut via_bastion = access();
    via_bastion.proxy_jump = Some("ops@bastion.internal:2200".into());
    via_bastion.control_persist_s = Some(0);
    let bastion_cmd = build_command(
        &via_bastion,
        &RemoteOp::ReadFile {
            path: "/projects/backend/src/main.py".into(),
        },
    )
    .unwrap();
    let bastion_joined = bastion_cmd.argv.join(" ");
    assert!(bastion_joined.contains("-J ops@bastion.internal:2200"));
    assert!(!bastion_joined.contains("ControlMaster=auto"));

    let parsed = parse_discovery_output(
        NodeId::parse("ssh-gpu-1").unwrap(),
        "GPU Box",
        "os=linux\narch=x86_64\ncpus=32\nmem_kb=134217728\ntool=nvidia-smi\ngpu=NVIDIA H100 80GB|81920|65536\n",
        1_700_000_000.0,
        300.0,
    )
    .unwrap();
    let acc = &parsed.compute.as_ref().unwrap().accelerators;
    assert_eq!(acc.len(), 1);
    assert_eq!(acc[0].model.as_deref(), Some("NVIDIA H100 80GB"));
    assert_eq!(acc[0].memory_gib_per_device, Some(80.0));
    assert_eq!(
        parsed.dynamic_state.as_ref().unwrap().accelerator_free_gib,
        Some(64.0)
    );
}

#[test]
fn a_known_host_requires_the_registered_fingerprint_before_connecting() {
    let trust = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        trust.path(),
        "[gpu.example.com]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n",
    ).unwrap();
    let mut access = access();
    access.known_hosts = trust.path().to_str().unwrap().into();
    let node = NodeId::parse("gpu").unwrap();
    let transport = SshTransport::new(
        access.clone(),
        RootPath::parse("/registered").unwrap(),
        node.clone(),
        ResourceId::parse("workspace").unwrap(),
        "gpu:workspace",
    )
    .unwrap();
    let read = transport.run(
        &RemoteOp::ReadFile {
            path: "/registered/data".into(),
        },
        None,
    );
    assert!(
        matches!(read, Err(TransportError::Refused { detail }) if detail.contains("registered SSH fingerprint"))
    );
    let result = discover_host(access, node, "GPU");
    assert!(
        matches!(result, Err(TransportError::Refused { detail }) if detail.contains("registered SSH fingerprint"))
    );
}

#[test]
fn operands_are_base64_and_cannot_escape_the_script() {
    let hostile = "/tmp/x'; rm -rf ~; echo '";
    let command = build_command(
        &access(),
        &RemoteOp::Grep {
            root: "/projects".into(),
            pattern: hostile.into(),
        },
    )
    .unwrap();
    let remote = command.argv.last().unwrap();
    assert!(!remote.contains("rm -rf"), "{remote}");
    assert!(remote.contains("sh -c '"));
    // Exactly one script wrapper: base64 operands contain no quotes.
    assert_eq!(remote.matches('\'').count(), 2);
}

#[test]
fn a_write_body_travels_on_stdin() {
    let command = write_command(
        &access(),
        &RemoteOp::WriteFile {
            path: "/projects/backend/a.py".into(),
            expected_sha256: Some("a".repeat(64)),
        },
        b"print('hello')",
    )
    .unwrap();
    assert_eq!(command.stdin.as_deref(), Some(&b"print('hello')"[..]));
    assert!(command.argv.last().unwrap().contains("cat >"));
}

#[test]
fn exit_codes_map_to_receipt_classes() {
    assert!(matches!(
        map_exit(EXIT_VERSION_CONFLICT, "version_conflict abc", false),
        Err(TransportError::VersionConflict {
            current_digest: Some(_)
        })
    ));
    assert!(matches!(
        map_exit(EXIT_NOT_FOUND, "", false),
        Err(TransportError::NotSent {
            retryable: false,
            ..
        })
    ));
    assert!(matches!(
        map_exit(EXIT_WRITE_FAILED, "", false),
        Err(TransportError::ExecutedThenFailed { .. })
    ));
    assert!(map_exit(1, "", true).is_ok());
}

#[test]
fn a_path_outside_the_registered_root_is_refused() {
    let root = RootPath::parse("/projects/backend").unwrap();
    assert_eq!(checked_path(&root, "/projects/backend/src/main.py"), Ok(()));
    for bad in [
        "/projects/frontend/src/main.ts",
        "/projects/backend-evil/main.py",
        "/projects/backend/../etc/passwd",
    ] {
        let err = checked_path(&root, bad).expect_err(&format!("{bad} must be refused"));
        assert_eq!(err.code, codes::PATH_ESCAPE, "{bad}");
    }
}

#[cfg(unix)]
fn run_script(script: &str, args: &[String], stdin: Option<&[u8]>) -> (i32, String, String) {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg("tofu-fabric")
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(body) = stdin {
        child.stdin.as_mut().unwrap().write_all(body).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[cfg(unix)]
#[test]
fn the_write_script_refuses_a_symlink_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("real.txt");
    let link = dir.path().join("link.txt");
    std::fs::write(&target, b"one").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let (code, _stdout, stderr) = run_script(
        WRITE_SCRIPT,
        &[
            BASE64.encode(link.to_string_lossy().as_bytes()),
            BASE64.encode(b""),
        ],
        Some(b"two"),
    );
    assert_eq!(code, EXIT_BAD_ARGUMENT, "{stderr}");
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read(&target).unwrap(), b"one");
}

#[cfg(unix)]
#[test]
fn the_write_script_is_atomic_versioned_and_conflict_safe() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("main.py");
    std::fs::write(&target, b"one").unwrap();
    let digest = format!("{:x}", Sha256::digest(std::fs::read(&target).unwrap()));
    let path_arg = BASE64.encode(target.to_string_lossy().as_bytes());

    let (code, _stdout, stderr) = run_script(
        WRITE_SCRIPT,
        &[path_arg.clone(), BASE64.encode(digest.as_bytes())],
        Some(b"two"),
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(std::fs::read(&target).unwrap(), b"two");

    // The old digest is now stale: refuse without touching the file.
    let (code, _stdout, stderr) = run_script(
        WRITE_SCRIPT,
        &[path_arg.clone(), BASE64.encode(digest.as_bytes())],
        Some(b"three"),
    );
    assert_eq!(code, EXIT_VERSION_CONFLICT, "{stderr}");
    assert_eq!(std::fs::read(&target).unwrap(), b"two");

    // create-new against an existing file conflicts.
    let (code, _stdout, _stderr) =
        run_script(WRITE_SCRIPT, &[path_arg, BASE64.encode(b"")], Some(b"four"));
    assert_eq!(code, EXIT_VERSION_CONFLICT);
    assert_eq!(std::fs::read(&target).unwrap(), b"two");
}

#[cfg(unix)]
#[test]
fn the_stat_read_and_grep_scripts_work_on_a_real_directory() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("notes.txt");
    std::fs::write(&target, b"alpha\nbeta\n").unwrap();
    let path_arg = BASE64.encode(target.to_string_lossy().as_bytes());

    let (code, stdout, stderr) = run_script(STAT_SCRIPT, std::slice::from_ref(&path_arg), None);
    assert_eq!(code, 0, "{stderr}");
    let fields: Vec<&str> = stdout.split_whitespace().collect();
    assert_eq!(fields.len(), 3, "{stdout}");
    assert_eq!(fields[0].len(), 64);
    assert_eq!(fields[1], "11");

    let (code, stdout, stderr) = run_script(READ_SCRIPT, &[path_arg], None);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "alpha\nbeta\n");

    let (code, stdout, stderr) = run_script(
        GREP_SCRIPT,
        &[
            BASE64.encode(dir.path().to_string_lossy().as_bytes()),
            BASE64.encode(b"beta"),
        ],
        None,
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("beta"), "{stdout}");
}

#[test]
fn a_windows_root_needs_a_native_node() {
    let error = SshTransport::new(
        access(),
        RootPath::parse(r"C:\projects").unwrap(),
        NodeId::parse("backend-server").unwrap(),
        ResourceId::parse("backend").unwrap(),
        "fs-backend",
    )
    .unwrap_err();
    assert_eq!(error.code, codes::INVALID);
}

#[cfg(unix)]
#[test]
fn discovery_list_and_find_scripts_work_without_tofu_client() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.py"), b"print(1)\n").unwrap();
    let (code, stdout, stderr) = run_script(
        LIST_DIR_SCRIPT,
        &[BASE64.encode(dir.path().to_string_lossy().as_bytes())],
        None,
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("app.py"), "{stdout}");

    let (code, stdout, stderr) = run_script(
        FIND_FILES_SCRIPT,
        &[
            BASE64.encode(dir.path().to_string_lossy().as_bytes()),
            BASE64.encode(b"*.py"),
        ],
        None,
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("app.py"), "{stdout}");

    let (code, stdout, stderr) = run_script(DISCOVER_SCRIPT, &[], None);
    assert_eq!(code, 0, "{stderr}");
    let manifest = parse_discovery_output(
        NodeId::parse("ssh-box").unwrap(),
        "SSH Box",
        &stdout,
        1000.0,
        300.0,
    )
    .unwrap();
    assert_eq!(manifest.node.id.as_str(), "ssh-box");
    assert_eq!(
        manifest.inventory.discovery_source,
        crate::discovery::DiscoverySource::Ssh
    );
    assert_eq!(
        manifest.inventory.discovery_state,
        crate::discovery::DiscoveryState::Basic
    );
    assert!(manifest.protocol.is_none());
}

#[cfg(unix)]
#[test]
fn the_real_discovery_script_can_emit_all_empty_headers_and_parser_rejects_them() {
    let empty_path = tempfile::tempdir().unwrap();
    let child = Command::new("/bin/sh")
        .arg("-c")
        .arg(DISCOVER_SCRIPT)
        .arg("tofu-fabric")
        .env("PATH", empty_path.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout, "os=\narch=\ncpus=\nmem_kb=\n", "{stdout:?}");
    assert!(
        parse_discovery_output(
            NodeId::parse("ssh-box").unwrap(),
            "SSH Box",
            &stdout,
            1000.0,
            300.0,
        )
        .is_err(),
        "empty recognized headers must not become a fresh manifest"
    );
}

#[test]
fn observed_storage_ignores_zero_or_inverted_df_capacities() {
    let node = NodeId::parse("ssh-box").unwrap();
    let roots = vec![RootProjection {
        resource_id: Some(ResourceId::parse("data-root").unwrap()),
        name: "Data".into(),
        path: "/srv/data".into(),
        filesystem_id: None,
        read_only: true,
        capabilities: Default::default(),
    }];
    for output in [
        "storage=0 7 0 0\n",
        "storage=0 7 100 200\n",
        "storage=0 7\n",
        "storage=0 unknown 0 0\n",
    ] {
        let storage = observed_storage(&node, &roots, output).unwrap();
        assert_eq!(storage.roots.len(), 1, "{output}");
        assert_eq!(storage.disk_total_gib, None, "{output}");
        assert_eq!(storage.disk_free_gib, None, "{output}");
    }
    let known_zero = observed_storage(&node, &roots, "storage=0 7 2097152 0\n").unwrap();
    assert_eq!(known_zero.disk_total_gib, Some(2.0));
    assert_eq!(known_zero.disk_free_gib, Some(0.0));
}

#[cfg(unix)]
#[test]
fn control_dir_refuses_symlink_and_permissive_mode_and_scopes_to_uid() {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    let uid = rustix::process::getuid().as_raw();
    let expected_name = format!("tofu-ssh-ctl-{uid}");

    // Fresh UID-scoped 0700 directory when XDG_RUNTIME_DIR is absent.
    let fresh_tmp = tempfile::tempdir().unwrap();
    let resolved = resolve_ssh_control_dir_with_limit(None, fresh_tmp.path(), uid, 256)
        .unwrap()
        .expect("fresh dir must resolve");
    let resolved_path = std::path::PathBuf::from(&resolved);
    assert_eq!(resolved_path, fresh_tmp.path().join(&expected_name));
    let meta = std::fs::symlink_metadata(&resolved_path).unwrap();
    assert!(meta.is_dir());
    assert_eq!(meta.uid(), uid);
    assert_eq!(meta.mode() & 0o777, 0o700);

    // Pre-existing symlink at the ControlMaster dir path fails closed.
    let sym_tmp = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    symlink(target.path(), sym_tmp.path().join(&expected_name)).unwrap();
    assert!(
        resolve_ssh_control_dir_with_limit(None, sym_tmp.path(), uid, 256).is_err(),
        "symlinked ControlMaster dir must be refused"
    );

    // Pre-existing 0755 directory fails closed.
    let open_tmp = tempfile::tempdir().unwrap();
    let open_dir = open_tmp.path().join(&expected_name);
    std::fs::create_dir(&open_dir).unwrap();
    std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        resolve_ssh_control_dir_with_limit(None, open_tmp.path(), uid, 256).is_err(),
        "0755 ControlMaster dir must be refused"
    );

    // Regular file at target path fails closed.
    let file_tmp = tempfile::tempdir().unwrap();
    std::fs::write(file_tmp.path().join(&expected_name), b"not-a-dir").unwrap();
    assert!(
        resolve_ssh_control_dir_with_limit(None, file_tmp.path(), uid, 256).is_err(),
        "regular file at ControlMaster dir must be refused"
    );

    // Wrong expected UID fails closed.
    let other_uid = uid.checked_add(1).unwrap_or(0);
    let wrong_owner_tmp = tempfile::tempdir().unwrap();
    let wrong_dir = wrong_owner_tmp
        .path()
        .join(format!("tofu-ssh-ctl-{other_uid}"));
    std::fs::create_dir(&wrong_dir).unwrap();
    std::fs::set_permissions(&wrong_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        resolve_ssh_control_dir_with_limit(None, wrong_owner_tmp.path(), other_uid, 256).is_err(),
        "directory owned by another UID must be refused"
    );

    // Valid 0700 XDG_RUNTIME_DIR is preferred and creates <xdg>/tofu-ssh-ctl.
    let xdg_tmp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(xdg_tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let fallback_tmp = tempfile::tempdir().unwrap();
    let xdg_resolved = resolve_ssh_control_dir_with_limit(
        Some(xdg_tmp.path().as_os_str()),
        fallback_tmp.path(),
        uid,
        256,
    )
    .unwrap()
    .expect("xdg dir must resolve");
    assert_eq!(
        std::path::PathBuf::from(&xdg_resolved),
        xdg_tmp.path().join("tofu-ssh-ctl")
    );

    // Symlink inside valid XDG_RUNTIME_DIR is never used: falls back to a verified
    // UID-scoped dir when available, and fails closed with Err if no safe fallback fits.
    let xdg_poison = tempfile::tempdir().unwrap();
    std::fs::set_permissions(xdg_poison.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let xdg_poison_ctl = xdg_poison.path().join("tofu-ssh-ctl");
    symlink(target.path(), &xdg_poison_ctl).unwrap();
    assert!(
        ensure_private_dir(&xdg_poison_ctl, uid).is_err(),
        "symlinked xdg/tofu-ssh-ctl must fail verification directly"
    );
    let from_fb_after_poison = resolve_ssh_control_dir_with_limit(
        Some(xdg_poison.path().as_os_str()),
        fallback_tmp.path(),
        uid,
        256,
    )
    .unwrap()
    .expect("verified UID-scoped fallback must resolve");
    assert_eq!(
        std::path::PathBuf::from(&from_fb_after_poison),
        fallback_tmp.path().join(&expected_name)
    );
    let xdg_poison_len = xdg_poison_ctl.as_os_str().as_encoded_bytes().len();
    let long_fb = tempfile::tempdir().unwrap();
    let long_fb_dir = long_fb.path().join("z".repeat(40));
    std::fs::create_dir(&long_fb_dir).unwrap();
    assert!(
        resolve_ssh_control_dir_with_limit(
            Some(xdg_poison.path().as_os_str()),
            &long_fb_dir,
            uid,
            xdg_poison_len,
        )
        .is_err(),
        "symlinked xdg/tofu-ssh-ctl must fail closed when fallback does not fit"
    );
    assert!(
        resolve_ssh_control_dir_with_limit(
            Some(xdg_poison.path().as_os_str()),
            sym_tmp.path(),
            uid,
            256,
        )
        .is_err(),
        "symlinked xdg/tofu-ssh-ctl and symlinked fallback must fail closed"
    );

    // Symlinked or 0755 XDG_RUNTIME_DIR itself is ignored in favor of fallback.
    let xdg_bad_parent = tempfile::tempdir().unwrap();
    let xdg_link = xdg_bad_parent.path().join("xdg-link");
    symlink(xdg_tmp.path(), &xdg_link).unwrap();
    let fb_after_link = tempfile::tempdir().unwrap();
    let from_fb = resolve_ssh_control_dir_with_limit(
        Some(xdg_link.as_os_str()),
        fb_after_link.path(),
        uid,
        256,
    )
    .unwrap()
    .expect("fallback after symlinked XDG must resolve");
    assert_eq!(
        std::path::PathBuf::from(&from_fb),
        fb_after_link.path().join(&expected_name)
    );

    let xdg_wide = tempfile::tempdir().unwrap();
    std::fs::set_permissions(xdg_wide.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let fb_after_wide = tempfile::tempdir().unwrap();
    let from_fb2 = resolve_ssh_control_dir_with_limit(
        Some(xdg_wide.path().as_os_str()),
        fb_after_wide.path(),
        uid,
        256,
    )
    .unwrap()
    .expect("fallback after 0755 XDG must resolve");
    assert_eq!(
        std::path::PathBuf::from(&from_fb2),
        fb_after_wide.path().join(&expected_name)
    );

    // Relative XDG_RUNTIME_DIR is ignored in favor of fallback.
    let fb_after_rel = tempfile::tempdir().unwrap();
    let from_fb3 = resolve_ssh_control_dir_with_limit(
        Some(std::ffi::OsStr::new("relative/runtime")),
        fb_after_rel.path(),
        uid,
        256,
    )
    .unwrap()
    .expect("fallback after relative XDG must resolve");
    assert_eq!(
        std::path::PathBuf::from(&from_fb3),
        fb_after_rel.path().join(&expected_name)
    );

    // Exact sun_path directory budget boundary: fits at exact length, disabled at length - 1.
    let bound_tmp = tempfile::tempdir().unwrap();
    let bound_candidate = bound_tmp.path().join(&expected_name);
    let exact_len = bound_candidate.as_os_str().as_encoded_bytes().len();
    assert_eq!(
        resolve_ssh_control_dir_with_limit(None, bound_tmp.path(), uid, exact_len - 1).unwrap(),
        None
    );
    assert!(!bound_candidate.exists());
    assert_eq!(
        resolve_ssh_control_dir_with_limit(None, bound_tmp.path(), uid, exact_len).unwrap(),
        Some(bound_candidate.to_string_lossy().into_owned())
    );

    // Overlong path exceeding POSIX sun_path budget disables ControlMaster cleanly.
    let deep_tmp = tempfile::tempdir().unwrap();
    let deep = deep_tmp.path().join("a".repeat(80));
    std::fs::create_dir(&deep).unwrap();
    assert_eq!(
        resolve_ssh_control_dir_from(None, &deep, uid).unwrap(),
        None,
        "oversized ControlPath must cleanly disable ControlMaster"
    );
    assert!(!deep.join(&expected_name).exists());
}

#[cfg(unix)]
#[test]
fn ssh_keygen_lookup_is_bounded_in_time_and_bytes() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let make_stub = |name: &str, body: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };

    // Hanging stub times out cleanly.
    let pid_file = dir.path().join("hang.pid");
    let hang = make_stub(
        "hang.sh",
        &format!("echo $$ > '{}'; exec sleep 5", pid_file.display()),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let hang_clone = hang.clone();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(run_ssh_keygen_lookup(
            hang_clone.as_os_str(),
            "example.com",
            "/dev/null",
            Duration::from_millis(80),
            4096,
        ));
    });
    let res = rx.recv_timeout(Duration::from_millis(900));
    if res.is_err() {
        if let Ok(raw) = std::fs::read_to_string(&pid_file) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let _ = Command::new("kill")
                    .args(["-9", pid])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    let outcome = res.expect("run_ssh_keygen_lookup hung past timeout");
    let _ = handle.join();
    assert_eq!(
        outcome.expect_err("expected timeout error").kind(),
        std::io::ErrorKind::TimedOut
    );

    // Chatty stub exceeding max_bytes fails closed instead of buffering unboundedly.
    let chatty = make_stub(
        "chatty.sh",
        "dd if=/dev/zero bs=1024 count=16 2>/dev/null | tr '\\0' 'k'",
    );
    let err = run_ssh_keygen_lookup(
        chatty.as_os_str(),
        "example.com",
        "/dev/null",
        Duration::from_secs(5),
        4096,
    )
    .expect_err("expected oversized output refusal");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    // Normal stub passes and receives null stdin (cat exits immediately at EOF).
    let ok_stub = make_stub(
        "ok.sh",
        "cat >/dev/null; printf 'example.com ssh-ed25519 AA\\n'",
    );
    let out = run_ssh_keygen_lookup(
        ok_stub.as_os_str(),
        "example.com",
        "/dev/null",
        Duration::from_secs(5),
        4096,
    )
    .unwrap();
    assert_eq!(out, b"example.com ssh-ed25519 AA\n");

    // Exit 1 (host not found) returns empty bytes; exit 2 (error) fails closed.
    let absent = make_stub("absent.sh", "exit 1");
    let empty = run_ssh_keygen_lookup(
        absent.as_os_str(),
        "example.com",
        "/dev/null",
        Duration::from_secs(5),
        4096,
    )
    .unwrap();
    assert!(empty.is_empty());

    let broken = make_stub("broken.sh", "exit 2");
    assert!(run_ssh_keygen_lookup(
        broken.as_os_str(),
        "example.com",
        "/dev/null",
        Duration::from_secs(5),
        4096,
    )
    .is_err());
}

#[cfg(unix)]
fn pinned_test_access(dir: &std::path::Path) -> SshAccess {
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    use sha2::{Digest, Sha256};

    const PUBKEY_B64: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let raw_key = BASE64.decode(PUBKEY_B64).unwrap();
    let fp = format!(
        "SHA256:{}",
        STANDARD_NO_PAD.encode(Sha256::digest(&raw_key))
    );
    let known = dir.join("known_hosts");
    std::fs::write(
        &known,
        format!("[gpu.example.com]:2222 ssh-ed25519 {PUBKEY_B64}\n"),
    )
    .unwrap();
    let mut cfg = access();
    cfg.known_hosts = known.to_string_lossy().into_owned();
    cfg.host_key_sha256 = fp;
    cfg.control_persist_s = Some(0);
    cfg
}

#[cfg(unix)]
#[test]
fn pin_host_creates_private_0700_dir_and_0600_known_hosts_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let pinned = pin_host(pinned_test_access(dir.path())).unwrap();
    let known_path = std::path::PathBuf::from(&pinned.access.known_hosts);
    assert_eq!(
        known_path.file_name().and_then(|n| n.to_str()),
        Some("known_hosts")
    );
    let trust_dir = known_path.parent().unwrap().to_path_buf();
    assert!(
        trust_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("tofu-ssh-trust-"),
        "unexpected trust dir {}",
        trust_dir.display()
    );
    let dir_meta = std::fs::symlink_metadata(&trust_dir).unwrap();
    assert!(dir_meta.is_dir());
    assert_eq!(dir_meta.permissions().mode() & 0o7777, 0o700);
    let file_meta = std::fs::symlink_metadata(&known_path).unwrap();
    assert!(file_meta.is_file());
    assert!(!file_meta.file_type().is_symlink());
    assert_eq!(file_meta.permissions().mode() & 0o7777, 0o600);

    drop(pinned);
    assert!(!known_path.exists());
    assert!(!trust_dir.exists());
}

#[cfg(unix)]
#[test]
fn ssh_transport_run_drains_output_concurrently_with_large_stdin() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    const CHILD_ENV: &str = "TOFU_TEST_SSH_RUN_BIDIR_CHILD";
    const OUT_BYTES: usize = 128 * 1024;
    const IN_BYTES: usize = 512 * 1024;

    if std::env::var_os(CHILD_ENV).is_some() {
        let dir = tempfile::tempdir().unwrap();
        let transport = SshTransport::new(
            pinned_test_access(dir.path()),
            RootPath::parse("/registered").unwrap(),
            NodeId::parse("gpu").unwrap(),
            ResourceId::parse("workspace").unwrap(),
            "gpu:workspace",
        )
        .unwrap();
        let body = vec![b'x'; IN_BYTES];
        let (code, stdout, stderr) = transport
            .run(
                &RemoteOp::WriteFile {
                    path: "/registered/big.bin".into(),
                    expected_sha256: None,
                },
                Some(&body),
            )
            .expect("bidirectional ssh run must succeed without deadlock");
        assert_eq!(code, 0);
        assert_eq!(stdout.len(), OUT_BYTES);
        assert_eq!(stderr.len(), OUT_BYTES);
        return;
    }

    let shim_dir = tempfile::tempdir().unwrap();
    let pid_file = shim_dir.path().join("ssh.pid");
    let shim = shim_dir.path().join("ssh");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\necho $$ > '{}'\ndd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'o'\ndd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'e' >&2\ncat >/dev/null\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut paths = vec![shim_dir.path().to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = Command::new(std::env::current_exe().unwrap())
        .env(CHILD_ENV, "1")
        .env("PATH", std::env::join_paths(paths).unwrap())
        .args([
            "--exact",
            &format!("{module}::ssh_transport_run_drains_output_concurrently_with_large_stdin"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = raw.trim().parse::<i32>() {
                    if let Some(pid) = rustix::process::Pid::from_raw(pid) {
                        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                    }
                }
            }
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let status = status.expect("SshTransport::run deadlocked on large stdin + stdout/stderr");
    assert!(status.success(), "child test exited with {status}");
}

#[cfg(unix)]
#[test]
fn bounded_runner_handles_large_stdin_timeout_reap_and_runaway_output() {
    use std::time::Duration;

    // 1. Concurrent echo of 512 KiB (> Linux 64 KiB pipe buffer) never deadlocks.
    let payload = vec![b'z'; 512 * 1024];
    let cat = Command::new("cat");
    let echoed = run_command_bounded(
        cat,
        StdinSource::Bytes(payload.clone()),
        StreamCapture::Unbounded,
        StreamCapture::Bounded(4096),
        Some(Duration::from_secs(5)),
    )
    .map_err(BoundedRunError::into_io)
    .unwrap();
    assert!(echoed.status.success());
    assert_eq!(echoed.stdout, payload);
    assert!(!echoed.stdout_truncated);
    assert!(echoed.stdin_error.is_none());

    // 2. Timeout kills AND reaps the child while this parent is still alive.
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("sleep.pid");
    let mut hang = Command::new("sh");
    hang.args([
        "-c",
        &format!("echo $$ > '{}'; exec sleep 30", pid_file.display()),
    ]);
    let err = run_command_bounded(
        hang,
        StdinSource::Null,
        StreamCapture::Bounded(4096),
        StreamCapture::Bounded(4096),
        Some(Duration::from_millis(250)),
    )
    .err()
    .expect("hanging child must time out")
    .into_io();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    let raw_pid = std::fs::read_to_string(&pid_file).unwrap();
    let pid = rustix::process::Pid::from_raw(raw_pid.trim().parse::<i32>().unwrap()).unwrap();
    assert_eq!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH),
        "timed-out child pid {} was left alive or un-reaped",
        pid.as_raw_nonzero()
    );

    // 3. Runaway stdout and stderr are capped and drained without OOM.
    let mut flood = Command::new("sh");
    flood.args([
        "-c",
        "dd if=/dev/zero bs=1024 count=256 2>/dev/null; dd if=/dev/zero bs=1024 count=256 >&2 2>/dev/null",
    ]);
    let capped = run_command_bounded(
        flood,
        StdinSource::Null,
        StreamCapture::Bounded(4096),
        StreamCapture::Bounded(4096),
        Some(Duration::from_secs(5)),
    )
    .map_err(BoundedRunError::into_io)
    .unwrap();
    assert!(capped.status.success());
    assert_eq!(capped.stdout.len(), 4096);
    assert!(capped.stdout_truncated);
    assert_eq!(capped.stderr.len(), 4096);
    assert!(capped.stderr_truncated);

    // 4. KillOnDropChild kills and reaps on drop without waiting for sleep.
    let drop_pid_file = dir.path().join("drop.pid");
    let mut sleeper = Command::new("sh");
    sleeper.args([
        "-c",
        &format!("echo $$ > '{}'; exec sleep 30", drop_pid_file.display()),
    ]);
    let guard = KillOnDropChild::new(
        sleeper
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let wait_pid_deadline = std::time::Instant::now() + Duration::from_secs(2);
    let drop_pid = loop {
        if let Ok(raw) = std::fs::read_to_string(&drop_pid_file) {
            if let Ok(n) = raw.trim().parse::<i32>() {
                if let Some(pid) = rustix::process::Pid::from_raw(n) {
                    break pid;
                }
            }
        }
        assert!(std::time::Instant::now() < wait_pid_deadline);
        std::thread::sleep(Duration::from_millis(5));
    };
    drop(guard);
    assert_eq!(
        rustix::process::test_kill_process(drop_pid),
        Err(rustix::io::Errno::SRCH)
    );
}

#[cfg(unix)]
#[test]
fn ssh_transport_preserves_version_conflict_on_large_write_and_rejects_oversized_stat() {
    use std::os::unix::fs::PermissionsExt;

    const CHILD_ENV: &str = "TOFU_TEST_SSH_RUN_POLICY_CHILD";
    const MODE_ENV: &str = "TOFU_TEST_SSH_RUN_POLICY_MODE";

    if let Some(mode) = std::env::var_os(CHILD_ENV).and_then(|_| std::env::var(MODE_ENV).ok()) {
        let dir = tempfile::tempdir().unwrap();
        let transport = SshTransport::new(
            pinned_test_access(dir.path()),
            RootPath::parse("/registered").unwrap(),
            NodeId::parse("gpu").unwrap(),
            ResourceId::parse("workspace").unwrap(),
            "gpu:workspace",
        )
        .unwrap();
        match mode.as_str() {
            "conflict" => {
                let body = vec![b'y'; 512 * 1024];
                let err = transport
                    .write("/registered/a.txt", None, &body)
                    .unwrap_err();
                assert!(matches!(
                    err,
                    TransportError::VersionConflict {
                        current_digest: Some(ref d)
                    } if d == "deadbeef"
                ));
            }
            "oversized-stat" => {
                let err = transport.stat("/registered/a.txt").unwrap_err();
                assert!(matches!(
                    err,
                    TransportError::Unknown { ref detail } if detail.contains("byte limit")
                ));
            }
            other => panic!("unexpected mode {other}"),
        }
        return;
    }

    let module = module_path!().split_once("::").unwrap().1;
    let test_name = format!(
        "{module}::ssh_transport_preserves_version_conflict_on_large_write_and_rejects_oversized_stat"
    );
    let kib = (crate::workspace_file::HARD_READ_MAX_BYTES / 1024) + 16;
    for (mode, script) in [
        (
            "conflict",
            "#!/bin/sh\nprintf 'version_conflict deadbeef' >&2\nexit 42\n".to_string(),
        ),
        (
            "oversized-stat",
            format!("#!/bin/sh\ndd if=/dev/zero bs=1024 count={kib} 2>/dev/null\n"),
        ),
    ] {
        let shim_dir = tempfile::tempdir().unwrap();
        let shim = shim_dir.path().join("ssh");
        std::fs::write(&shim, script).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut paths = vec![shim_dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let output = Command::new(std::env::current_exe().unwrap())
            .env(CHILD_ENV, "1")
            .env(MODE_ENV, mode)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .args(["--exact", &test_name])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mode {mode} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn map_exit_distinguishes_command_failure() {
    let result = map_exit(127, "command not found", false);
    assert!(
        matches!(result, Err(TransportError::ExecutedThenFailed { .. })),
        "exit 127 should be ExecutedThenFailed"
    );
}

#[test]
fn map_exit_distinguishes_remote_error() {
    let result = map_exit(91, "some remote error", false);
    assert!(
        matches!(result, Err(TransportError::ExecutedThenFailed { .. })),
        "exit 91 should be ExecutedThenFailed"
    );
}

#[test]
fn map_exit_success_zero_cards() {
    let result = map_exit(0, "", false);
    assert!(result.is_ok(), "exit 0 should always be Ok");
}

#[test]
fn parse_discovery_output_basic_state() {
    use crate::discovery::{DiscoverySource, DiscoveryState};
    let manifest = parse_discovery_output(
        NodeId::parse("ssh-box").unwrap(),
        "SSH Box",
        "os=linux\narch=x86_64\ncpus=4\nmem_kb=8192\n",
        1_700_000_000.0,
        300.0,
    )
    .unwrap();
    assert_eq!(manifest.inventory.discovery_state, DiscoveryState::Basic);
    assert_eq!(manifest.inventory.discovery_source, DiscoverySource::Ssh);
}
