//! Only the local Docker daemon may materialize an approved stateless OCI service.

use serde_json::Value;
use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tofu_core_rs::engine::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT;
use tofu_front_host::routes::{
    execution::{AUXILIARY_TIMEOUT_SECS, MAX_AUXILIARY_RESPONSE_BYTES},
    resource_oci_runtime::{
        valid_change_id, OciRuntime, OciRuntimeFailure, OciService, OciServiceSpec,
    },
};
use tokio::io::{AsyncRead, AsyncReadExt};

// Docker's localhost publication isolation starts with this engine release.
const LOOPBACK_PRIVATE_ENGINE: u32 = 28;
const DOCKER_COMMAND_TIMEOUT: Duration = DEFAULT_DOMAIN_CLI_TIMEOUT;
const DOCKER_PULL_TIMEOUT: Duration = Duration::from_secs(AUXILIARY_TIMEOUT_SECS);
const DOCKER_MAX_OUTPUT_BYTES: usize = MAX_AUXILIARY_RESPONSE_BYTES;
// Matches `tofu_core_rs::engine::tools::command::REAP_GRACE_MS` (200 ms, crate-private).
const DOCKER_REAP_GRACE: Duration = Duration::from_millis(200);

async fn read_pipe_bounded_and_drain<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(out);
        }
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining > 0 {
            out.extend_from_slice(&buf[..n.min(remaining)]);
        }
    }
}

#[derive(Default)]
pub(crate) struct DockerRuntime {
    inflight: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl DockerRuntime {
    fn lock(&self, change: &str) -> Result<Arc<tokio::sync::Mutex<()>>, OciRuntimeFailure> {
        let mut inflight = self
            .inflight
            .lock()
            .map_err(|_| OciRuntimeFailure::Unavailable)?;
        inflight.retain(|_, lock| lock.strong_count() != 0);
        let lock = inflight
            .get(change)
            .and_then(Weak::upgrade)
            .unwrap_or_default();
        inflight.insert(change.into(), Arc::downgrade(&lock));
        Ok(lock)
    }
}

struct Docker {
    #[cfg(all(test, unix))]
    executable: PathBuf,
    socket: PathBuf,
}

impl Docker {
    fn local() -> Result<Self, OciRuntimeFailure> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            let rootless = std::env::var_os("XDG_RUNTIME_DIR")
                .map(|dir| PathBuf::from(dir).join("docker.sock"));
            let system = PathBuf::from("/var/run/docker.sock");
            let socket = rootless
                .into_iter()
                .chain([system])
                .find(|path| {
                    path.is_absolute()
                        && path
                            .metadata()
                            .is_ok_and(|metadata| metadata.file_type().is_socket())
                })
                .ok_or(OciRuntimeFailure::Unavailable)?;
            Ok(Self {
                #[cfg(test)]
                executable: PathBuf::from("docker"),
                socket,
            })
        }
        #[cfg(not(unix))]
        Err(OciRuntimeFailure::Unavailable)
    }

    async fn run(&self, arguments: &[&str]) -> Result<std::process::Output, OciRuntimeFailure> {
        self.run_with_timeout(arguments, DOCKER_COMMAND_TIMEOUT)
            .await
    }

    async fn run_with_timeout(
        &self,
        arguments: &[&str],
        timeout: Duration,
    ) -> Result<std::process::Output, OciRuntimeFailure> {
        self.run_with_limits(arguments, timeout, DOCKER_MAX_OUTPUT_BYTES)
            .await
    }

    async fn run_with_limits(
        &self,
        arguments: &[&str],
        timeout: Duration,
        max_output_bytes: usize,
    ) -> Result<std::process::Output, OciRuntimeFailure> {
        let socket = format!("unix://{}", self.socket.display());
        #[cfg(all(test, unix))]
        let executable = self.executable.as_os_str();
        #[cfg(not(all(test, unix)))]
        let executable = std::ffi::OsStr::new("docker");
        let mut child = tokio::process::Command::new(executable)
            .args(["--host", &socket])
            .args(arguments)
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_TLS")
            .env_remove("DOCKER_TLS_VERIFY")
            .env_remove("DOCKER_CERT_PATH")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| OciRuntimeFailure::Unavailable)?;
        let stdout = child.stdout.take().ok_or(OciRuntimeFailure::Unavailable)?;
        let stderr = child.stderr.take().ok_or(OciRuntimeFailure::Unavailable)?;
        let outcome = tokio::time::timeout(timeout, async {
            let (stdout, stderr) = tokio::try_join!(
                read_pipe_bounded_and_drain(stdout, max_output_bytes),
                read_pipe_bounded_and_drain(stderr, max_output_bytes),
            )?;
            let status = child.wait().await?;
            Ok::<_, std::io::Error>(std::process::Output {
                status,
                stdout,
                stderr,
            })
        })
        .await;
        match outcome {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(_)) | Err(_) => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(DOCKER_REAP_GRACE, child.wait()).await;
                Err(OciRuntimeFailure::Unavailable)
            }
        }
    }

    async fn check_server(&self) -> Result<(), OciRuntimeFailure> {
        let output = self
            .run(&["version", "--format", "{{.Server.Version}}"])
            .await?;
        if !output.status.success() {
            return Err(OciRuntimeFailure::Unavailable);
        }
        let compatible = std::str::from_utf8(&output.stdout)
            .ok()
            .and_then(|version| version.trim().split_once('.'))
            .and_then(|(major, _)| major.parse::<u32>().ok())
            .is_some_and(|major| major >= LOOPBACK_PRIVATE_ENGINE);
        if !compatible {
            return Err(OciRuntimeFailure::UnsupportedEngine);
        }
        Ok(())
    }

    async fn inspect(&self, name: &str) -> Result<Option<Value>, OciRuntimeFailure> {
        let output = self
            .run(&["container", "inspect", "--format", "{{json .}}", name])
            .await?;
        if output.status.success() {
            return serde_json::from_slice(&output.stdout)
                .map(Some)
                .map_err(|_| OciRuntimeFailure::Unavailable);
        }
        // Prove absence without interpreting Docker's localized error text.
        let filter = format!("name=^/{name}$");
        let listed = self
            .run(&[
                "container",
                "ls",
                "--all",
                "--filter",
                &filter,
                "--format",
                "{{.ID}}",
            ])
            .await?;
        if listed.status.success() && listed.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        Err(OciRuntimeFailure::Unavailable)
    }

    async fn admit_image(&self, image: &str) -> Result<(), OciRuntimeFailure> {
        let args = [
            "image",
            "inspect",
            "--format",
            "{{json .Config.Volumes}}",
            image,
        ];
        let local = self.run(&args).await?;
        let output = if local.status.success() {
            local
        } else {
            let pull = self
                .run_with_timeout(&["image", "pull", "--quiet", image], DOCKER_PULL_TIMEOUT)
                .await?;
            if !pull.status.success() {
                return Err(OciRuntimeFailure::ImageUnavailable);
            }
            self.run(&args).await?
        };
        if !output.status.success() {
            return Err(OciRuntimeFailure::ImageUnavailable);
        }
        let volumes: Value =
            serde_json::from_slice(&output.stdout).map_err(|_| OciRuntimeFailure::Unavailable)?;
        if volumes.is_null()
            || volumes
                .as_object()
                .is_some_and(|volumes| volumes.is_empty())
        {
            Ok(())
        } else {
            Err(OciRuntimeFailure::ImageDeclaresVolumes)
        }
    }

    async fn ensure(
        &self,
        owner: u64,
        change: &str,
        spec: &OciServiceSpec,
    ) -> Result<OciService, OciRuntimeFailure> {
        self.check_server().await?;
        let name = format!("tofu-{change}");
        let owner_label = format!("com.tofu.resources.owner={owner}");
        let change_label = format!("com.tofu.resources.change={change}");
        let port = format!("127.0.0.1::{}/tcp", spec.container_port);
        let container = match self.inspect(&name).await? {
            Some(container) => container,
            None => {
                self.admit_image(&spec.image).await?;
                // A lost create reply is settled by inspecting this exact name.
                let _ = self
                    .run(&[
                        "container",
                        "create",
                        "--name",
                        &name,
                        "--label",
                        &owner_label,
                        "--label",
                        &change_label,
                        "--read-only",
                        "--network",
                        "bridge",
                        "--tmpfs",
                        "/tmp",
                        "--cap-drop",
                        "ALL",
                        "--security-opt",
                        "no-new-privileges",
                        "--publish",
                        &port,
                        "--pull",
                        "never",
                        &spec.image,
                    ])
                    .await;
                self.inspect(&name)
                    .await?
                    .ok_or(OciRuntimeFailure::Unavailable)?
            }
        };
        let identity = validate_container(&container, owner, change, spec)?;
        if container["State"]["Status"] == "created" {
            // Start the exact ID. A status other than created is evidence it
            // may already have been entered and must not be started again.
            let _ = self.run(&["container", "start", &identity]).await;
        }
        let live = self
            .inspect(&name)
            .await?
            .ok_or(OciRuntimeFailure::Unavailable)?;
        if validate_container(&live, owner, change, spec)? != identity {
            return Err(OciRuntimeFailure::ContainerConflict);
        }
        let state = live["State"]["Status"].as_str();
        if matches!(state, Some("exited" | "dead" | "removing")) {
            return Err(OciRuntimeFailure::ContainerExited);
        }
        if state != Some("running") {
            return Err(OciRuntimeFailure::Unavailable);
        }
        let host_port = bound_port(&live, spec.container_port)?;
        Ok(OciService {
            container_id: identity,
            host_port,
        })
    }
}

fn validate_container(
    container: &Value,
    owner: u64,
    change: &str,
    spec: &OciServiceSpec,
) -> Result<String, OciRuntimeFailure> {
    let labels = &container["Config"]["Labels"];
    let owned = labels["com.tofu.resources.owner"] == Value::String(owner.to_string())
        && labels["com.tofu.resources.change"] == change;
    let name = format!("/tofu-{change}");
    let host = &container["HostConfig"];
    let authorized_ports = host["PortBindings"].as_object().is_some_and(|ports| {
        ports.len() == 1
            && ports
                .get(&format!("{}/tcp", spec.container_port))
                .and_then(Value::as_array)
                .is_some_and(|bindings| bindings.len() == 1 && bindings[0]["HostIp"] == "127.0.0.1")
    });
    let no_persistent_mounts = container["Mounts"]
        .as_array()
        .is_some_and(|mounts| mounts.iter().all(|mount| mount["Type"] == "tmpfs"));
    if !owned
        || container["Name"] != name
        || container["Config"]["Image"] != spec.image
        || host["ReadonlyRootfs"] != true
        || host["Privileged"] != false
        || host["PublishAllPorts"] != false
        || host["NetworkMode"] != "bridge"
        || !authorized_ports
        || !no_persistent_mounts
    {
        return Err(OciRuntimeFailure::ContainerConflict);
    }
    container["Id"]
        .as_str()
        .filter(|id| {
            id.len() == 64
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .map(str::to_owned)
        .ok_or(OciRuntimeFailure::ContainerConflict)
}

fn bound_port(container: &Value, private_port: u16) -> Result<u16, OciRuntimeFailure> {
    let bindings = container["NetworkSettings"]["Ports"][format!("{private_port}/tcp")]
        .as_array()
        .filter(|bindings| bindings.len() == 1)
        .ok_or(OciRuntimeFailure::ContainerConflict)?;
    let binding = &bindings[0];
    if binding["HostIp"] != "127.0.0.1" {
        return Err(OciRuntimeFailure::ContainerConflict);
    }
    binding["HostPort"]
        .as_str()
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port > 0)
        .ok_or(OciRuntimeFailure::ContainerConflict)
}

impl OciRuntime for DockerRuntime {
    fn ensure<'a>(
        &'a self,
        owner: u64,
        change: &'a str,
        spec: &'a OciServiceSpec,
    ) -> Pin<Box<dyn Future<Output = Result<OciService, OciRuntimeFailure>> + Send + 'a>> {
        Box::pin(async move {
            if owner == 0
                || !valid_change_id(change)
                || spec.normalize().as_ref().ok() != Some(spec)
            {
                return Err(OciRuntimeFailure::ContainerConflict);
            }
            let lock = self.lock(change)?;
            let _held = lock.lock().await;
            Docker::local()?.ensure(owner, change, spec).await
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[tokio::test]
    async fn docker_recovers_a_lost_start_reply_and_reuses_the_same_container() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("docker-fixture");
        let change = "rch-0123456789abcdef0123456789abcdef";
        let spec = OciServiceSpec {
            name: "Metrics".into(),
            image: format!(
                "registry.example.test/tools/metrics@sha256:{}",
                "b".repeat(64)
            ),
            container_port: 8080,
            readiness_path: "/health".into(),
        };
        let container = "a".repeat(64);
        let inspection = json!({
            "Id":container, "Name":format!("/tofu-{change}"),
            "Config":{"Image":spec.image,"Labels":{"com.tofu.resources.owner":"7","com.tofu.resources.change":change}},
            "HostConfig":{"ReadonlyRootfs":true,"Privileged":false,"PublishAllPorts":false,
                "NetworkMode":"bridge","PortBindings":{"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":""}]}},
            "Mounts":[],
            "NetworkSettings":{"Ports":{"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":"41001"}]}},
            "State":{"Status":"running"}
        });
        let mut created = inspection.clone();
        created["State"]["Status"] = json!("created");
        fs::write(binary.with_extension("running"), inspection.to_string()).unwrap();
        fs::write(binary.with_extension("created"), created.to_string()).unwrap();
        fs::write(&binary, r#"#!/bin/sh
test "$1" = "--host" && test "$2" = "unix:///tofu-fixture.sock" || exit 8
shift 2
case "$1/$2" in
version/*) printf '28.2.0\n' ;;
container/inspect)
  test -f "$0.state" || exit 1
  cat "$0.$(cat "$0.state")"
  ;;
container/ls) ;;
image/inspect) printf 'null\n' ;;
container/create)
  case "$*" in
    *'--read-only --network bridge --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges --publish 127.0.0.1::8080/tcp --pull never registry.example.test/tools/metrics@sha256:'*) ;;
    *) exit 8 ;;
  esac
  printf c >> "$0.commands"
  printf created > "$0.state"
  ;;
container/start)
  test "$3" = aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa || exit 8
  printf s >> "$0.commands"
  printf running > "$0.state"
  exit 1
  ;;
*) exit 8 ;;
esac
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();

        let docker = Docker {
            executable: binary.clone(),
            socket: PathBuf::from("/tofu-fixture.sock"),
        };
        let first = docker.ensure(7, change, &spec).await.unwrap();
        let second = docker.ensure(7, change, &spec).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(first.readiness(&spec), "http://127.0.0.1:41001/health");
        assert_eq!(fs::read(binary.with_extension("commands")).unwrap(), b"cs");
        assert!(matches!(
            docker.ensure(8, change, &spec).await,
            Err(OciRuntimeFailure::ContainerConflict)
        ));
    }

    #[tokio::test]
    async fn docker_run_times_out_and_kills_hung_child() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("docker-hang");
        let pidfile = directory.path().join("docker.pid");
        fs::write(
            &binary,
            format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 5\n",
                pidfile.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();

        let docker = Docker {
            executable: binary,
            socket: PathBuf::from("/tofu-fixture.sock"),
        };
        let timed = tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            docker.run_with_limits(&["version"], std::time::Duration::from_millis(80), 1024),
        )
        .await;
        let recorded_pid = fs::read_to_string(&pidfile).ok();
        let result = match timed {
            Ok(result) => result,
            Err(_) => {
                if let Some(pid) = recorded_pid
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    let _ = std::process::Command::new("kill")
                        .args(["-9", pid])
                        .status();
                }
                panic!("run_with_limits did not time out hung docker child promptly");
            }
        };
        assert!(matches!(result, Err(OciRuntimeFailure::Unavailable)));
        if let Some(pid) = recorded_pid
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let alive = std::process::Command::new("kill")
                .args(["-0", pid])
                .status()
                .is_ok_and(|s| s.success());
            assert!(!alive, "hung docker pid {pid} survived timeout");
        }
    }

    #[tokio::test]
    async fn docker_run_caps_oversized_output_without_deadlocking() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("docker-chatty");
        fs::write(
            &binary,
            "#!/bin/sh\n(dd if=/dev/zero bs=4096 count=32 2>/dev/null) &\n(dd if=/dev/zero bs=4096 count=32 2>/dev/null) >&2 &\nwait\n",
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();

        let docker = Docker {
            executable: binary,
            socket: PathBuf::from("/tofu-fixture.sock"),
        };
        let output = docker
            .run_with_limits(&["version"], std::time::Duration::from_secs(5), 64)
            .await
            .expect("chatty docker child should exit cleanly");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 64);
        assert_eq!(output.stderr.len(), 64);
    }
}
