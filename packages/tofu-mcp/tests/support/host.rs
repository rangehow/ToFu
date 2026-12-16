//! Isolated subprocess launcher for `tofu-mcp` integration tests.
//!
//! Re-execs the test binary itself (`--exact __tofu_mcp_host_child --ignored`)
//! over a private loopback TCP socket so tests exercise full subprocess
//! environment isolation (`env_clear`, `SSL_CERT_FILE`, `PATH`, clean EOF
//! drain) while `packages/tofu-mcp` stays a library crate and production
//! builds link `tofu-mcp-host` exclusively as a `tofu-server` multicall
//! hardlink.

use std::ffi::OsString;
use std::io::{self, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, Command, ExitStatus, Stdio};

pub const ENV_ADDR: &str = "TOFU_MCP_TEST_HOST_ADDR";
pub const ENV_ARGS: &str = "TOFU_MCP_TEST_HOST_ARGS";

pub struct HostWriter(TcpStream);

impl Write for HostWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for HostWriter {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Write);
    }
}

pub struct SpawnedHost {
    child: Child,
    writer: Option<HostWriter>,
    reader: Option<TcpStream>,
}

impl SpawnedHost {
    pub fn take_io(&mut self) -> (HostWriter, TcpStream) {
        (
            self.writer.take().expect("host writer already taken"),
            self.reader.take().expect("host reader already taken"),
        )
    }

    #[allow(dead_code)]
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    #[allow(dead_code)]
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }
}

impl Drop for SpawnedHost {
    fn drop(&mut self) {
        self.writer.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn spawn_host(
    args: &[OsString],
    clear_env: bool,
    envs: &[(&str, OsString)],
    remove_envs: &[&str],
) -> SpawnedHost {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mcp test host socket");
    let addr = listener.local_addr().expect("mcp test host local addr");
    let encoded_args: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let encoded_json = serde_json::to_string(&encoded_args).expect("serialize mcp test host args");
    let exe = std::env::current_exe().expect("current test executable");
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "__tofu_mcp_host_child", "--ignored"]);
    if clear_env {
        cmd.env_clear();
    }
    for key in remove_envs {
        cmd.env_remove(key);
    }
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.env(ENV_ADDR, addr.to_string())
        .env(ENV_ARGS, encoded_json)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let child = cmd.spawn().expect("spawn mcp test host child");
    let (stream, _) = listener.accept().expect("accept mcp test host child");
    let reader = stream.try_clone().expect("clone mcp test host stream");
    SpawnedHost {
        child,
        writer: Some(HostWriter(stream)),
        reader: Some(reader),
    }
}

pub fn run_child_from_env() {
    let addr = std::env::var(ENV_ADDR).expect("TOFU_MCP_TEST_HOST_ADDR");
    let raw_args = std::env::var(ENV_ARGS).expect("TOFU_MCP_TEST_HOST_ARGS");
    let parsed: Vec<String> =
        serde_json::from_str(&raw_args).expect("parse TOFU_MCP_TEST_HOST_ARGS");
    let args: Vec<OsString> = parsed.into_iter().map(OsString::from).collect();
    let code = tofu_mcp::host_cli::run_from_args_over_tcp(&addr, &args);
    assert_eq!(code, std::process::ExitCode::SUCCESS);
}
