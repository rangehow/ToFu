//! Run and reap the native QEMU runtime qualification probes.

use super::host_paths::{
    op_child_storage_environment, private_temporary_root_inner, validate_host_path_inner,
    HostPathContext,
};
use super::qemu::{
    diskless_preflight_arguments, op_qemu_parse_accelerators, op_qemu_parse_probe,
    op_qemu_parse_version, op_qemu_preflight_timeout, op_qemu_probe_plan, op_qemu_qmp_validate,
    op_qemu_read_process_security, op_qemu_resolve_executable, qemu_unavailable,
};
use crate::error::{OpsError, OpsResult};
use rustix::fs::OFlags;
use rustix::process::{
    chroot, geteuid, getpid, getppid, getuid, kill_process_group, set_parent_process_death_signal,
    Pid, Signal,
};
use rustix::thread::set_no_new_privs;
use serde_json::{json, Value};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::os::unix::net::{SocketAddr, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

const COMMAND_DEADLINE: Duration = Duration::from_secs(10);
const CAPABILITY_DEADLINE: Duration = Duration::from_secs(5);
const START_POLL: Duration = Duration::from_millis(25);
const NAMESPACES: &[&str] = &["user", "net", "pid", "ipc", "uts"];
const QMP_SOCKET: &str = "qmp.sock";

fn message(context: &str, error: impl std::fmt::Display) -> OpsError {
    qemu_unavailable(format!("{context}: {error}"))
}

fn require_unprivileged() -> OpsResult<()> {
    if getuid().is_root() || geteuid().is_root() {
        return Err(qemu_unavailable("Host root execution is forbidden"));
    }
    Ok(())
}

fn host_context(checkout: &Path) -> OpsResult<HostPathContext> {
    let checkout_root = checkout
        .canonicalize()
        .map_err(|error| message("Checkout root", error))?;
    HostPathContext::from_payload(&json!({
        "checkout_root": checkout_root,
        "euid": geteuid().as_raw(),
        "home": env::var("HOME").unwrap_or_default(),
        "allow_private_local_roots": env::var("ROOTLESS_VM_ALLOW_PRIVATE_LOCAL_ROOTS").unwrap_or_default(),
        "local_scratch": env::var("TOFU_EVAL_LOCAL_SCRATCH").unwrap_or_default(),
        "tmpdir_set": env::var_os("ROOTLESS_VM_TMPDIR").is_some(),
        "tmpdir": env::var("ROOTLESS_VM_TMPDIR").unwrap_or_default(),
        "eval_root_set": env::var_os("TOFU_EVAL_ROOT").is_some(),
        "eval_root": env::var("TOFU_EVAL_ROOT").unwrap_or_default(),
    }))
}

/// Validate a bootstrap prefix before the script creates or downloads anything.
pub fn validate_bootstrap_path(checkout: &Path, prefix: &str) -> OpsResult<Value> {
    require_unprivileged()?;
    if Path::new(prefix)
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(qemu_unavailable("Bootstrap prefix must not contain '..'"));
    }
    let root = validate_host_path_inner(prefix, &host_context(checkout)?)?;
    Ok(json!(root))
}

/// Reuse the host scratch authority for the build's private environment.
pub fn prepare_bootstrap_storage(checkout: &Path, prefix: &str) -> OpsResult<Value> {
    validate_bootstrap_path(checkout, prefix)?;
    let ctx = host_context(checkout)?;
    op_child_storage_environment(&json!({
        "checkout_root": ctx.checkout_root, "euid": ctx.euid, "home": ctx.home,
        "allow_private_local_roots": ctx.allow_private_local_roots, "owner_root": prefix,
    }))
}

fn executable(value: Option<&str>, variable: &str, default: &str) -> OpsResult<PathBuf> {
    let configured = env::var(variable).ok();
    let candidate = value
        .or(configured.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or(default);
    let mut found = None;
    if !candidate.contains('/') {
        for directory in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
            let path = directory.join(candidate);
            if rustix::fs::access(&path, rustix::fs::Access::EXEC_OK).is_ok() && path.is_file() {
                found = Some(path);
                break;
            }
        }
    }
    let result = op_qemu_resolve_executable(&json!({
        "candidate": candidate, "which_resolved": found, "env_name": variable,
        "home": env::var("HOME").unwrap_or_default(),
    }))?;
    Ok(PathBuf::from(
        result["path"].as_str().expect("executable path"),
    ))
}

struct Scratch(PathBuf);

impl Scratch {
    fn create(parent: &Path) -> OpsResult<Self> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| message("QEMU probe creation time", error))?
            .as_nanos();
        let path = parent.join(format!("qp-{:x}-{nonce:x}", getpid().as_raw_pid()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|error| message("Private QEMU probe directory", error))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn remaining(deadline: Instant) -> OpsResult<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|time| !time.is_zero())
        .ok_or_else(|| qemu_unavailable("QEMU probe deadline expired"))
}

struct Probe(Child);

impl Probe {
    fn wait(&mut self, deadline: Instant) -> OpsResult<ExitStatus> {
        loop {
            if let Some(status) = self
                .0
                .try_wait()
                .map_err(|error| message("QEMU probe wait", error))?
            {
                return Ok(status);
            }
            thread::sleep(remaining(deadline)?.min(START_POLL));
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            if let Some(group) = Pid::from_raw(self.0.id() as i32) {
                let _ = kill_process_group(group, Signal::KILL);
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn command(program: &Path, scratch: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(scratch)
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", scratch)
        .env("TMPDIR", scratch)
        .env("TMP", scratch)
        .env("TEMP", scratch)
        .env("XDG_CACHE_HOME", scratch)
        .env("XDG_CONFIG_HOME", scratch)
        .env("XDG_DATA_HOME", scratch)
        .env("XDG_STATE_HOME", scratch)
        .process_group(0)
        .stdin(Stdio::null());
    cmd
}

fn create_private_capture_file(path: &Path) -> io::Result<(File, File)> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32);
    let writer = opts.open(path)?;
    let reader = writer.try_clone()?;
    Ok((writer, reader))
}

fn read_handle_bounded(handle: &mut File, max_bytes: usize) -> io::Result<Vec<u8>> {
    handle.seek(SeekFrom::Start(0))?;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut bytes = Vec::new();
    handle.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("probe output exceeded {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

fn capture(
    program: &Path,
    args: &[&str],
    input: Option<&str>,
    scratch: &Path,
    name: &str,
    budget: Duration,
) -> OpsResult<Value> {
    let output = scratch.join(format!("{name}.stdout"));
    let errors = scratch.join(format!("{name}.stderr"));
    let create =
        |path: &Path| create_private_capture_file(path).map_err(|error| message(name, error));
    let (stdout_file, mut stdout_reader) = create(&output)?;
    let (stderr_file, mut stderr_reader) = create(&errors)?;
    let mut cmd = command(program, scratch);
    cmd.args(args)
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = Probe(cmd.spawn().map_err(|error| message(name, error))?);
    let deadline = Instant::now() + budget;
    if let Some(input) = input {
        child
            .0
            .stdin
            .take()
            .expect("probe stdin")
            .write_all(input.as_bytes())
            .map_err(|error| message(name, error))?;
    }
    let status = child.wait(deadline)?;
    let read = |handle: &mut File| -> OpsResult<String> {
        let bytes = read_handle_bounded(handle, MAX_FRAME_BODY_BYTES)
            .map_err(|error| message(name, error))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    Ok(json!({
        "kind": name, "returncode": status.code().unwrap_or(-1),
        "stdout": read(&mut stdout_reader)?, "stderr": read(&mut stderr_reader)?,
    }))
}

fn capability(qemu: &Path, scratch: &Path, name: &str) -> OpsResult<bool> {
    let plan = op_qemu_probe_plan(&json!({"kind": name, "qemu": qemu}))?;
    let args: Vec<_> = plan["argv"]
        .as_array()
        .expect("QEMU probe command")
        .iter()
        .skip(1)
        .map(|value| value.as_str().expect("QEMU argument"))
        .collect();
    let observed = capture(
        qemu,
        &args,
        plan["stdin"].as_str(),
        scratch,
        name,
        CAPABILITY_DEADLINE,
    )?;
    let mut greeting = false;
    let mut capabilities = false;
    let mut quit = false;
    for line in observed["stdout"].as_str().unwrap_or_default().lines() {
        let Ok(frame) = serde_json::from_str::<Value>(line) else {
            return Ok(false);
        };
        greeting |= frame["QMP"].is_object();
        if frame.get("return").is_some() && frame.get("error").is_none() {
            capabilities |= frame["id"] == "capabilities";
            quit |= frame["id"] == "quit";
        }
    }
    Ok(observed["returncode"] == 0 && greeting && capabilities && quit)
}

fn namespace_ids() -> OpsResult<Vec<String>> {
    NAMESPACES
        .iter()
        .map(|name| {
            fs::read_link(Path::new("/proc/self/ns").join(name))
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(|error| message("Reading Linux namespace identity", error))
        })
        .collect()
}

fn check_confinement(unshare: &Path, cli: &Path, scratch: &Path) -> OpsResult<()> {
    let identities = namespace_ids()?.join(",");
    let jail = scratch.join("jail");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&jail)
        .map_err(|error| message("Confinement probe jail", error))?;
    let observed = capture(
        unshare,
        &[
            "--propagation",
            "unchanged",
            "--user",
            "--map-root-user",
            "--net",
            "--pid",
            "--fork",
            "--kill-child=KILL",
            "--ipc",
            "--uts",
            "--",
            cli.to_str()
                .ok_or_else(|| qemu_unavailable("Runtime CLI path must be UTF-8"))?,
            "rootless-vm",
            "--confinement-probe",
            jail.to_str()
                .ok_or_else(|| qemu_unavailable("Probe path must be UTF-8"))?,
            &identities,
        ],
        None,
        scratch,
        "host_confinement",
        COMMAND_DEADLINE,
    )?;
    if op_qemu_parse_probe(&observed)?["ok"] != true {
        return Err(qemu_unavailable(format!(
            "Unprivileged user/net/PID namespace confinement is unavailable: {}",
            observed["stderr"].as_str().unwrap_or_default().trim(),
        )));
    }
    Ok(())
}

/// Internal helper invoked as namespace PID 1. It never launches guest code.
pub fn confinement_probe(jail: &Path, expected: &str) -> OpsResult<()> {
    let expected: Vec<_> = expected.split(',').collect();
    let actual = namespace_ids()?;
    if getpid().as_raw_pid() != 1
        || !geteuid().is_root()
        || expected.len() != actual.len()
        || expected
            .iter()
            .zip(&actual)
            .any(|(previous, current)| *previous == current)
    {
        return Err(qemu_unavailable(
            "Confinement probe is outside its private namespaces",
        ));
    }
    if !jail
        .symlink_metadata()
        .map_err(|error| message("Probe jail", error))?
        .is_dir()
        || fs::read_dir(jail)
            .map_err(|error| message("Probe jail", error))?
            .next()
            .is_some()
    {
        return Err(qemu_unavailable(
            "Confinement probe requires a real empty jail",
        ));
    }
    chroot(jail).map_err(|error| message("Probe chroot", error))?;
    env::set_current_dir("/").map_err(|error| message("Probe chroot directory", error))?;
    println!("confined");
    Ok(())
}

/// Execute only the diskless qualification command with a supervisor and NNP.
pub fn exec_diskless_probe(qemu: &Path, supervisor: i32) -> OpsResult<()> {
    require_unprivileged()?;
    let supervisor = Pid::from_raw(supervisor)
        .filter(|pid| pid.as_raw_pid() > 1)
        .ok_or_else(|| qemu_unavailable("QEMU probe supervisor is missing"))?;
    if getppid() != Some(supervisor) {
        return Err(qemu_unavailable(
            "QEMU probe supervisor exited before launch",
        ));
    }
    set_no_new_privs(true).map_err(|error| message("QEMU probe no_new_privs", error))?;
    set_parent_process_death_signal(Some(Signal::KILL))
        .map_err(|error| message("QEMU probe parent-death signal", error))?;
    if getppid() != Some(supervisor) {
        return Err(qemu_unavailable("QEMU probe supervisor exited before exec"));
    }
    let error = Command::new(qemu)
        .args(diskless_preflight_arguments(QMP_SOCKET))
        .exec();
    Err(message("Executing diskless QEMU", error))
}

fn frame(client: &mut BufReader<UnixStream>, deadline: Instant) -> OpsResult<String> {
    let mut line = Vec::new();
    loop {
        client
            .get_ref()
            .set_read_timeout(Some(remaining(deadline)?))
            .map_err(|error| message("QMP deadline", error))?;
        let buffer = client
            .fill_buf()
            .map_err(|error| message("QMP read", error))?;
        if buffer.is_empty() {
            return Err(qemu_unavailable(
                "QMP closed before delivering a complete frame",
            ));
        }
        let end = buffer
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| index + 1);
        let count = end.unwrap_or(buffer.len());
        if line.len().saturating_add(count) > MAX_FRAME_BODY_BYTES {
            return Err(qemu_unavailable(format!(
                "QMP frame exceeded {MAX_FRAME_BODY_BYTES} bytes"
            )));
        }
        line.extend_from_slice(&buffer[..count]);
        client.consume(count);
        if end.is_some() {
            return String::from_utf8(line).map_err(|error| message("QMP frame encoding", error));
        }
    }
}

fn request(
    client: &mut BufReader<UnixStream>,
    deadline: Instant,
    operation: &str,
    id: &str,
) -> OpsResult<Value> {
    client
        .get_ref()
        .set_write_timeout(Some(remaining(deadline)?))
        .map_err(|error| message("QMP deadline", error))?;
    let bytes = format!("{}\r\n", json!({"execute":operation,"id":id}));
    client
        .get_mut()
        .write_all(bytes.as_bytes())
        .map_err(|error| message("QMP request", error))?;
    loop {
        let response = op_qemu_qmp_validate(&json!({
            "kind": "response", "line": frame(client, deadline)?,
            "command": operation, "request_id": id,
        }))?;
        if response["matched"] == true {
            return response["response"]
                .get("return")
                .cloned()
                .ok_or_else(|| qemu_unavailable(format!("QMP {operation} reply has no result")));
        }
    }
}

fn exchange(stream: UnixStream, deadline: Instant) -> OpsResult<Value> {
    let mut client = BufReader::new(stream);
    let greeting = frame(&mut client, deadline)?;
    request(&mut client, deadline, "qmp_capabilities", "capabilities")?;
    let status = request(&mut client, deadline, "query-status", "status")?;
    if status["running"].as_bool() != Some(false) {
        return Err(qemu_unavailable("QMP did not confirm a stopped runtime"));
    }
    let negotiated = op_qemu_qmp_validate(&json!({
        "kind":"greeting_and_status","greeting_line":greeting,"status":status,
    }))?;
    request(&mut client, deadline, "quit", "quit")?;
    Ok(negotiated["qmp_version"].clone())
}

fn check_diskless(qemu: &Path, cli: &Path, scratch: &Path) -> OpsResult<(Value, Value)> {
    let socket = scratch.join(QMP_SOCKET);
    let address = SocketAddr::from_pathname(&socket)
        .map_err(|error| message("Private QMP socket path", error))?;
    let timeout = op_qemu_preflight_timeout(&json!({
        "raw":env::var("TOFU_QMP_START_TIMEOUT_SEC").unwrap_or_default()
    }))?["timeout"]
        .as_f64()
        .expect("QMP timeout");
    let deadline = Duration::try_from_secs_f64(timeout)
        .ok()
        .and_then(|duration| Instant::now().checked_add(duration))
        .ok_or_else(|| qemu_unavailable("Invalid QEMU probe timeout"))?;
    let errors = scratch.join("qmp.stderr");
    let (stderr_file, mut error_reader) = create_private_capture_file(&errors)
        .map_err(|error| message("QMP diagnostic file", error))?;
    let mut child = Probe(
        command(cli, scratch)
            .args(["rootless-vm", "--diskless-probe"])
            .arg(qemu)
            .arg(getpid().as_raw_pid().to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .map_err(|error| message("Launching diskless QEMU", error))?,
    );
    let stream = loop {
        if let Some(status) = child
            .0
            .try_wait()
            .map_err(|error| message("QEMU probe wait", error))?
        {
            let details = match read_handle_bounded(&mut error_reader, MAX_FRAME_BODY_BYTES) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(error) => format!("QMP diagnostic file: {error}"),
            };
            return Err(qemu_unavailable(format!(
                "QEMU exited during preflight {status}: {}",
                details.trim()
            )));
        }
        if socket
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_socket())
        {
            match UnixStream::connect_addr(&address) {
                Ok(stream) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => (),
                Err(error) => return Err(message("Private QMP socket connect", error)),
            }
        }
        thread::sleep(remaining(deadline)?.min(START_POLL));
    };
    let security = op_qemu_read_process_security(&json!({"pid":child.0.id()}))?;
    op_qemu_qmp_validate(&json!({
        "kind":"validate_security","seccomp":security["seccomp"],
        "no_new_privileges":security["no_new_privileges"],
    }))?;
    if !security["caps"]
        .as_str()
        .is_some_and(|value| !value.is_empty() && value.bytes().all(|byte| byte == b'0'))
    {
        return Err(qemu_unavailable(
            "QEMU probe retains effective capabilities",
        ));
    }
    let version = exchange(stream, deadline)?;
    let status = child.wait(deadline)?;
    if !status.success() {
        return Err(qemu_unavailable(format!(
            "QEMU did not exit cleanly after QMP quit: {status}"
        )));
    }
    Ok((version, security))
}

/// Qualify a trusted diskless runtime using actual Linux and QMP observations.
pub fn doctor(checkout: &Path, qemu: Option<&str>, qemu_img: Option<&str>) -> OpsResult<Value> {
    require_unprivileged()?;
    let unshare = executable(None, "ROOTLESS_VM_UNSHARE", "unshare")?;
    let qemu = executable(qemu, "ROOTLESS_VM_QEMU", "qemu-system-x86_64")?;
    if qemu_img.is_some() {
        executable(qemu_img, "ROOTLESS_VM_QEMU_IMG", "qemu-img")?;
    }
    let cli =
        env::current_exe().map_err(|error| message("Resolving the native runtime CLI", error))?;
    let scratch = Scratch::create(&private_temporary_root_inner(
        None,
        &host_context(checkout)?,
    )?)?;
    check_confinement(&unshare, &cli, &scratch.0)?;
    let version = op_qemu_parse_version(&capture(
        &qemu,
        &["--version"],
        None,
        &scratch.0,
        "version",
        COMMAND_DEADLINE,
    )?)?;
    let accelerators = op_qemu_parse_accelerators(&capture(
        &qemu,
        &["-accel", "help"],
        None,
        &scratch.0,
        "accelerators",
        COMMAND_DEADLINE,
    )?)?;
    if !capability(&qemu, &scratch.0, "sandbox")? {
        return Err(qemu_unavailable(
            "QEMU cannot launch with its seccomp sandbox",
        ));
    }
    let network = capability(&qemu, &scratch.0, "user_network")?;
    let (qmp_version, security) = check_diskless(&qemu, &cli, &scratch.0)?;
    if version["version"] != qmp_version {
        return Err(qemu_unavailable("QEMU command and QMP version differ"));
    }
    Ok(json!({
        "ok":true,"qemu_path":qemu,"version":version["version"],
        "accelerators":accelerators["accelerators"],"qmp_version":qmp_version,
        "uid":geteuid().as_raw(),"effective_capabilities":security["caps"],
        "seccomp_mode":security["seccomp"],"no_new_privileges":security["no_new_privileges"],
        "host_confinement":true,"qemu_sandbox":true,"user_network":network,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GREETING: &[u8] = b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":11,\"minor\":1,\"micro\":0}},\"capabilities\":[]}}\r\n";

    #[test]
    fn qmp_reads_the_matching_replies_and_drains_the_runtime() {
        let (client, peer) = UnixStream::pair().unwrap();
        let responder = thread::spawn(move || {
            let mut peer = BufReader::new(peer);
            peer.get_mut().write_all(GREETING).unwrap();
            for (command, id, reply) in [
                ("qmp_capabilities", "capabilities", json!({})),
                (
                    "query-status",
                    "status",
                    json!({"running":false,"status":"prelaunch"}),
                ),
                ("quit", "quit", json!({})),
            ] {
                let mut line = String::new();
                peer.read_line(&mut line).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&line).unwrap(),
                    json!({"execute":command,"id":id})
                );
                writeln!(peer.get_mut(), "{}", json!({"event":"RESET"})).unwrap();
                writeln!(peer.get_mut(), "{}", json!({"id":"different","return":{}})).unwrap();
                write!(peer.get_mut(), "{}\r\n", json!({"id":id,"return":reply})).unwrap();
            }
        });
        assert_eq!(
            exchange(client, Instant::now() + CAPABILITY_DEADLINE).unwrap(),
            json!([11, 1, 0])
        );
        responder.join().unwrap();
    }

    #[test]
    fn qmp_refuses_a_matching_error_and_an_incomplete_frame() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(GREETING).unwrap();
        peer.write_all(b"{\"id\":\"capabilities\",\"error\":{\"desc\":\"probe refused\"}}\r\n")
            .unwrap();
        let error = exchange(client, Instant::now() + CAPABILITY_DEADLINE).unwrap_err();
        assert!(error.to_json_string().contains("probe refused"));

        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"{\"QMP\":").unwrap();
        let error = frame(&mut BufReader::new(client), Instant::now() + START_POLL).unwrap_err();
        assert!(error.to_json_string().contains("QMP"));
    }

    #[test]
    fn helper_refuses_host_namespace_and_unknown_supervisor() {
        assert!(confinement_probe(Path::new("/"), &namespace_ids().unwrap().join(",")).is_err());
        assert!(exec_diskless_probe(Path::new("/nonexistent"), 1).is_err());
    }

    fn test_scratch(label: &str) -> Scratch {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = env::temp_dir().join(format!(
            "tofu-np-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Scratch(dir)
    }

    #[test]
    fn capture_reads_original_fd_across_path_swap_and_sets_private_mode() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = test_scratch("capture-swap");
        let decoy = scratch.0.join("decoy");
        fs::write(&decoy, b"decoy-secret").unwrap();

        let observed = capture(
            Path::new("/bin/sh"),
            &[
                "-c",
                "printf 'original'; printf 'diag' >&2; rm -f swap.stdout; ln -s decoy swap.stdout",
            ],
            None,
            &scratch.0,
            "swap",
            COMMAND_DEADLINE,
        )
        .unwrap();

        assert_eq!(observed["stdout"], json!("original"));
        assert_eq!(observed["stderr"], json!("diag"));
        let stderr_mode = fs::symlink_metadata(scratch.0.join("swap.stderr"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(stderr_mode, 0o600);
    }

    #[test]
    fn read_handle_bounded_survives_path_swap_unlink_and_enforces_limits() {
        use rustix::io::{fcntl_getfd, FdFlags};
        use std::os::unix::fs::{symlink, PermissionsExt};

        let scratch = test_scratch("bounded");
        let path = scratch.0.join("probe.out");
        let (mut writer, mut reader) = create_private_capture_file(&path).unwrap();

        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(fcntl_getfd(&reader).unwrap().contains(FdFlags::CLOEXEC));
        assert_eq!(
            create_private_capture_file(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );

        let link = scratch.0.join("preplanted.out");
        symlink(scratch.0.join("missing-target"), &link).unwrap();
        assert_eq!(
            create_private_capture_file(&link).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let preplanted_stdout = scratch.0.join("blocked.stdout");
        symlink(scratch.0.join("missing-target"), &preplanted_stdout).unwrap();
        assert!(capture(
            Path::new("/bin/sh"),
            &["-c", ":"],
            None,
            &scratch.0,
            "blocked",
            COMMAND_DEADLINE,
        )
        .is_err());

        assert!(read_handle_bounded(&mut reader, 0).unwrap().is_empty());

        writer.write_all(b"hello").unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"swapped-payload").unwrap();

        assert_eq!(read_handle_bounded(&mut reader, 10).unwrap(), b"hello");
        assert_eq!(read_handle_bounded(&mut reader, 5).unwrap(), b"hello");

        let too_big = read_handle_bounded(&mut reader, 4).unwrap_err();
        assert_eq!(too_big.kind(), io::ErrorKind::InvalidData);
        assert!(too_big.to_string().contains("exceeded 4 bytes"));
        assert_eq!(
            read_handle_bounded(&mut reader, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        fs::remove_file(&path).unwrap();
        assert_eq!(read_handle_bounded(&mut reader, 5).unwrap(), b"hello");

        writer.set_len(MAX_FRAME_BODY_BYTES as u64).unwrap();
        assert_eq!(
            read_handle_bounded(&mut reader, MAX_FRAME_BODY_BYTES)
                .unwrap()
                .len(),
            MAX_FRAME_BODY_BYTES
        );
        writer
            .set_len((MAX_FRAME_BODY_BYTES as u64).saturating_add(1))
            .unwrap();
        let over_frame = read_handle_bounded(&mut reader, MAX_FRAME_BODY_BYTES).unwrap_err();
        assert_eq!(over_frame.kind(), io::ErrorKind::InvalidData);
        assert!(over_frame
            .to_string()
            .contains(&format!("exceeded {MAX_FRAME_BODY_BYTES} bytes")));
    }

    #[test]
    fn qmp_frame_reader_rejects_oversized_line_beyond_max_frame_body_bytes() {
        let (mut writer, reader) = UnixStream::pair().expect("unix stream pair");
        let handle = thread::spawn(move || {
            let chunk = vec![b'x'; 64 * 1024];
            let mut written = 0usize;
            while written <= MAX_FRAME_BODY_BYTES + chunk.len() {
                if writer.write_all(&chunk).is_err() {
                    break;
                }
                written += chunk.len();
            }
        });
        let mut buf = BufReader::new(reader);
        let err = frame(&mut buf, Instant::now() + Duration::from_secs(5))
            .expect_err("oversized QMP frame must fail");
        assert!(
            err.message
                .contains(&format!("exceeded {MAX_FRAME_BODY_BYTES} bytes")),
            "unexpected error: {}",
            err.message
        );
        drop(buf);
        let _ = handle.join();
    }
}
