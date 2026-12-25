//! Portable TeX toolchain selection and the per-build font/cache environment
//! (`packages/tofu-paper/src`).
//!
//! Uses an explicitly configured TeX root (`TOFU_TEX_ROOT`, the variable the
//! Python node reads) or the TeX toolchain on PATH. Never installs packages
//! or changes the user's font configuration; the environment changes apply
//! only to the build's own processes.

use super::contract::limit;
use super::process::{run_command, Bounds};
use super::{check_cancelled, Cancel, Fault, Outcome};
use regex::Regex;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const ENGINES: &[&str] = &["pdflatex", "xelatex", "lualatex"];

/// Environment variables that confine kpathsea/TeX/BibTeX file I/O to the
/// current working tree and disable `\write18` shell execution. Single
/// authority shared by `prepare_toolchain`, `paper_studio`, and
/// `research_document`.
pub const TEX_SANDBOX_ENV: &[(&str, &str)] = &[
    ("openin_any", "p"),
    ("openout_any", "p"),
    ("shell_escape", "f"),
];

/// CLI flag disabling `\write18` shell execution on TeX engines.
pub const TEX_NO_SHELL_ESCAPE_FLAG: &str = "-no-shell-escape";

/// Bounded post-kill reap and pipe-drain grace window, matching
/// `tofu_core_rs::engine::tools::command::REAP_GRACE_MS` (`200 ms`).
/// (`tofu-paper` sits below `tofu-core-rs` in the workspace DAG.)
pub const SUBPROCESS_REAP_GRACE: Duration = Duration::from_millis(200);

/// Exit-polling slice mirroring `super::process::WAIT_SLICE` (`20 ms`).
const SUBPROCESS_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Contract-backed deadline for bounded TeX/BibTeX subprocesses
/// (`contracts/paper_build_v1.schema.json` `mcp_export_lease_seconds`).
pub fn tex_compile_timeout() -> Duration {
    Duration::from_secs(limit("mcp_export_lease_seconds"))
}

/// Contract-backed deadline for bounded paper helper subprocesses
/// (`pdftotext`, `pdffonts`, `pdftoppm`, read-only `git`;
/// `contracts/paper_build_v1.schema.json` `transfer_timeout_seconds`).
pub fn helper_subprocess_timeout() -> Duration {
    Duration::from_secs(limit("transfer_timeout_seconds"))
}

/// Contract-backed per-stream stdout/stderr capture ceiling for bounded paper
/// subprocesses (`contracts/paper_build_v1.schema.json` `transfer_window_bytes`).
pub fn subprocess_output_max_bytes() -> usize {
    usize::try_from(limit("transfer_window_bytes")).unwrap_or(usize::MAX)
}

/// Contract-backed per-stream ceiling for `pdftotext -bbox-layout` XML, which
/// emits per-word coordinates across full manuscripts
/// (`contracts/paper_build_v1.schema.json` `reader_page_canvas_bytes`).
pub fn bbox_xml_max_bytes() -> usize {
    usize::try_from(limit("reader_page_canvas_bytes")).unwrap_or(usize::MAX)
}

/// `latex_layout._FONT_FALLBACKS`.
const FONT_FALLBACKS: &[(&str, &str)] = &[
    ("Times New Roman", "TeX Gyre Termes"),
    ("Arial", "TeX Gyre Heros"),
    ("Helvetica", "TeX Gyre Heros"),
    ("Courier New", "TeX Gyre Cursor"),
    ("SimSun", "FandolSong"),
    ("NSimSun", "FandolSong"),
    ("SimHei", "FandolHei"),
    ("SimKai", "FandolKai"),
    ("KaiTi", "FandolKai"),
    ("SimFang", "FandolFang"),
    ("FangSong", "FandolFang"),
    ("Microsoft YaHei", "FandolHei"),
];

fn unicode_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(concat!(
            r"\\(?:usepackage|documentclass)\s*(?:\[[^\]]*\])?\s*",
            r"\{[^}]*(?:fontspec|xeCJK|unicode-math|ctex)"
        ))
        .expect("regex")
    })
}

fn program_pattern() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"(?im)^\s*%\s*!\s*TEX\s+program\s*=\s*(\w+)").expect("regex"))
}

pub(crate) struct Toolchain {
    pub latexmk: String,
    pub engine: String,
    pub version: String,
    /// Variables added to the node's environment for every build process.
    pub envs: Vec<(String, String)>,
}

/// `xml.sax.saxutils.escape`.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `latex_layout._fonts_conf_text`.
fn fonts_conf_text(workdir: &Path, cachedir: &Path, base: &str, texroot: Option<&Path>) -> String {
    let mut parts = vec![
        r#"<?xml version="1.0"?>"#.to_string(),
        r#"<!DOCTYPE fontconfig SYSTEM "fonts.dtd">"#.to_string(),
        "<fontconfig>".to_string(),
        format!(
            r#"  <include ignore_missing="yes">{}</include>"#,
            xml_escape(base)
        ),
        format!("  <dir>{}</dir>", xml_escape(&workdir.to_string_lossy())),
    ];
    if let Some(texroot) = texroot {
        for directory in [
            texroot.join("texmf-dist").join("fonts").join("opentype"),
            texroot.join("fonts"),
        ] {
            if directory.is_dir() {
                parts.push(format!(
                    "  <dir>{}</dir>",
                    xml_escape(&directory.to_string_lossy())
                ));
            }
        }
    }
    for (want, fallback) in FONT_FALLBACKS {
        parts.push(format!(
            concat!(
                r#"  <match target="pattern"><test qual="any" name="family"><string>{}</string></test>"#,
                r#"<edit name="family" mode="append"><string>{}</string></edit></match>"#
            ),
            xml_escape(want),
            xml_escape(fallback)
        ));
    }
    parts.push(format!(
        "  <cachedir>{}</cachedir>",
        xml_escape(&cachedir.to_string_lossy())
    ));
    parts.push("</fontconfig>".to_string());
    parts.join("\n") + "\n"
}

/// The `bin/<platform>` directory of a TeX root that holds latexmk.
fn tex_bin(texroot: &Path) -> Option<PathBuf> {
    let executable = if cfg!(windows) {
        "latexmk.exe"
    } else {
        "latexmk"
    };
    let platform = if cfg!(windows) {
        "windows".to_string()
    } else if cfg!(target_os = "macos") {
        "darwin".to_string()
    } else {
        format!("{}-linux", std::env::consts::ARCH)
    };
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(texroot.join("bin"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    candidates.sort();
    candidates.into_iter().find(|path| {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        path.join(executable).is_file()
            && (name.contains(&platform) || (platform == "windows" && name == "win32"))
    })
}

fn prepend(variable: &str, entry: &Path) -> String {
    let mut paths = vec![entry.to_path_buf()];
    if let Some(current) = std::env::var_os(variable) {
        paths.extend(std::env::split_paths(&current));
    }
    std::env::join_paths(paths)
        .unwrap_or_else(|_| OsString::from(entry))
        .to_string_lossy()
        .into_owned()
}

/// `toolchain.toolchain_environment`: the variables a build adds.
fn environment(workdir: &Path, scratch: &Path) -> Outcome<Vec<(String, String)>> {
    let mut envs = Vec::new();
    let texroot = std::env::var("TOFU_TEX_ROOT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| super::expand_user(&value));
    if let Some(texroot) = &texroot {
        if let Some(bin) = tex_bin(texroot) {
            envs.push(("PATH".to_string(), prepend("PATH", &bin)));
        }
        let syslib = texroot.join("syslib");
        if cfg!(unix) && syslib.is_dir() {
            envs.push((
                "LD_LIBRARY_PATH".to_string(),
                prepend("LD_LIBRARY_PATH", &syslib),
            ));
        }
    }
    std::fs::create_dir_all(scratch)?;
    let fonts = scratch.join("fonts.conf");
    let base = std::env::var("FONTCONFIG_FILE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/etc/fonts/fonts.conf".to_string());
    super::write_atomic_nofollow(
        &fonts,
        fonts_conf_text(
            workdir,
            &scratch.join("font-cache"),
            &base,
            texroot.as_deref(),
        )
        .as_bytes(),
    )?;
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    envs.extend([
        ("FONTCONFIG_FILE".to_string(), text(fonts)),
        ("TEXMFVAR".to_string(), text(scratch.join("texmf-var"))),
        (
            "TEXMFCONFIG".to_string(),
            text(scratch.join("texmf-config")),
        ),
        ("TEXMFOUTPUT".to_string(), text(scratch.to_path_buf())),
    ]);
    envs.extend(
        TEX_SANDBOX_ENV
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
    );
    Ok(envs)
}

fn is_executable(path: &Path) -> bool {
    tofu_bytes_util::is_executable_file(path)
}

/// `shutil.which(name, path=search)`.
fn which(name: &str, search: Option<&str>) -> Option<PathBuf> {
    let search = search
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"))?;
    let names: Vec<String> = if cfg!(windows) {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        pathext
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| format!("{name}{e}"))
            .collect()
    } else {
        vec![name.to_string()]
    };
    std::env::split_paths(&search).find_map(|directory| {
        names
            .iter()
            .map(|n| directory.join(n))
            .find(|candidate| is_executable(candidate))
    })
}

/// `str.splitlines()`.
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if boundary {
            lines.push(&text[start..index]);
            let mut end = index + c.len_utf8();
            if c == '\r' && chars.peek().map(|&(_, n)| n) == Some('\n') {
                chars.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn read_version_log(path: &Path) -> std::io::Result<String> {
    let file = super::open_regular_nofollow(path)?;
    let mut bytes = Vec::new();
    file.take(limit("toolchain_probe_bytes"))
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn prepare_toolchain(
    source_root: &Path,
    main_file: &str,
    scratch: &Path,
    requested_engine: &str,
    cancel: Cancel,
) -> Outcome<Toolchain> {
    check_cancelled(cancel)?;
    let main = source_root.join(main_file);
    let mut engine = requested_engine.to_string();
    if engine == "auto" {
        let bytes = super::read_regular_nofollow_bounded(
            &main,
            crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES as u64,
        )?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        engine = match program_pattern().captures(&text) {
            Some(hint) => hint[1].to_lowercase(),
            None if unicode_pattern().is_match(&text) => "xelatex".into(),
            None => "pdflatex".into(),
        };
    }
    if !ENGINES.contains(&engine.as_str()) {
        return Err(Fault::build(
            "engine",
            "Choose pdflatex, xelatex or lualatex",
        ));
    }
    let envs = environment(main.parent().unwrap_or(source_root), scratch)?;
    let search = envs
        .iter()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| value.as_str());
    let (Some(latexmk), Some(executable)) = (which("latexmk", search), which(&engine, search))
    else {
        return Err(Fault::build(
            "toolchain_missing",
            &format!("Install a TeX toolchain with latexmk and {engine}"),
        ));
    };
    let version_log = scratch.join("toolchain-version.log");
    let probe = run_command(
        &[
            executable.to_string_lossy().into_owned(),
            "--version".into(),
        ],
        source_root,
        &envs,
        &version_log,
        Bounds {
            timeout: Some(Duration::from_secs(limit("toolchain_probe_seconds"))),
            log_bytes: Some(limit("toolchain_probe_bytes")),
            inspect_output: None,
        },
        cancel,
    );
    let cannot_start = || Fault::build("toolchain_missing", &format!("Cannot start {engine}"));
    let version = match probe {
        Ok(0) => read_version_log(&version_log).map_err(|_| cannot_start()),
        Ok(_) | Err(Fault::Os(_)) => Err(cannot_start()),
        Err(fault) => Err(fault),
    };
    let _ = std::fs::remove_file(&version_log);
    let version = version?;
    let first = split_lines(&version)
        .first()
        .map(|line| line.to_string())
        .unwrap_or_else(|| engine.clone());
    Ok(Toolchain {
        latexmk: latexmk.to_string_lossy().into_owned(),
        engine,
        version: first.chars().take(512).collect(),
        envs,
    })
}

/// Apply [`TEX_SANDBOX_ENV`] (`openin_any=p`, `openout_any=p`, `shell_escape=f`)
/// to a TeX or BibTeX [`Command`]. When `workdir` is supplied, also pin
/// `TEXMFOUTPUT` to `workdir` so an inherited value cannot redirect output.
pub fn apply_tex_sandbox_env<'a>(
    command: &'a mut Command,
    workdir: Option<&Path>,
) -> &'a mut Command {
    for (key, value) in TEX_SANDBOX_ENV {
        command.env(key, value);
    }
    if let Some(dir) = workdir {
        command.env("TEXMFOUTPUT", dir);
    }
    command
}

/// Build a sandboxed non-interactive TeX engine command with
/// `-no-shell-escape`, paranoid kpathsea I/O env vars, `stdin` closed, and
/// `-- ./<tex_rel>` so the filename cannot be parsed as an option flag or a
/// TeX control sequence.
pub fn build_sandboxed_tex_command(engine: &str, workdir: &Path, tex_rel: &str) -> Command {
    let mut command = Command::new(engine);
    let target = if tex_rel.starts_with("./") {
        tex_rel.to_string()
    } else {
        format!("./{tex_rel}")
    };
    command
        .args([
            TEX_NO_SHELL_ESCAPE_FLAG,
            "-interaction=nonstopmode",
            "-halt-on-error",
            "--",
            &target,
        ])
        .current_dir(workdir)
        .stdin(Stdio::null());
    apply_tex_sandbox_env(&mut command, Some(workdir));
    command
}

/// Build a sandboxed `bibtex` command with paranoid kpathsea I/O env vars,
/// `stdin` closed, and `-- <stem>` so the auxiliary stem cannot be parsed as an
/// option flag.
pub fn build_sandboxed_bibtex_command(workdir: &Path, stem: &str) -> Command {
    let mut command = Command::new("bibtex");
    command
        .args(["--", stem])
        .current_dir(workdir)
        .stdin(Stdio::null());
    apply_tex_sandbox_env(&mut command, Some(workdir));
    command
}

/// Output returned by [`run_command_bounded`] / [`run_command_bounded_with_grace`].
#[derive(Debug, Clone)]
pub struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

fn read_pipe_bounded_and_drain<R: Read>(mut reader: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0_u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining > 0 {
                    let take = count.min(remaining);
                    out.extend_from_slice(&buf[..take]);
                    if count > take {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (out, truncated)
}

struct PipeReaderTask {
    handle: JoinHandle<()>,
    rx: mpsc::Receiver<(Vec<u8>, bool)>,
}

impl PipeReaderTask {
    fn spawn<R: Read + Send + 'static>(reader: R, max_bytes: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_pipe_bounded_and_drain(reader, max_bytes));
        });
        Self { handle, rx }
    }

    fn join_until(self, deadline: Instant, context: &str, label: &str) -> (Vec<u8>, bool) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let received = if remaining.is_zero() {
            self.rx.try_recv().map_err(|err| match err {
                mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
                mpsc::TryRecvError::Disconnected => mpsc::RecvTimeoutError::Disconnected,
            })
        } else {
            self.rx.recv_timeout(remaining)
        };
        match received {
            Ok(value) => {
                let _ = self.handle.join();
                value
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = self.handle.join();
                (Vec::new(), true)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                eprintln!(
                    "tofu-paper {context}: detached blocked {label} reader after reap grace elapsed"
                );
                drop(self.handle);
                (Vec::new(), true)
            }
        }
    }
}

fn kill_process_group_if_unix(child_id: u32) {
    #[cfg(unix)]
    if let Ok(raw) = i32::try_from(child_id) {
        if let Some(group) = rustix::process::Pid::from_raw(raw) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
    #[cfg(not(unix))]
    let _ = child_id;
}

/// Short Git probes often finish within one polling interval. On Linux, wait
/// for that specific child's exit without relying on pipe EOF or SIGCHLD
/// handlers. Child remains the only owner that collects the exit status.
fn wait_until_exit(child: &mut Child, deadline: Instant) -> std::io::Result<Option<ExitStatus>> {
    #[cfg(target_os = "linux")]
    let mut pidfd = rustix::process::pidfd_open(
        rustix::process::Pid::from_child(child),
        rustix::process::PidfdFlags::empty(),
    )
    .ok();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        if let Some(fd) = &pidfd {
            use rustix::event::{poll, PollFd, PollFlags, Timespec};
            if let Ok(timeout) = Timespec::try_from(remaining) {
                let mut fds = [PollFd::new(fd, PollFlags::IN)];
                match poll(&mut fds, Some(&timeout)) {
                    Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                    Ok(_) if fds[0].revents().contains(PollFlags::IN) => continue,
                    _ => {}
                }
            }
            // Older kernels and restricted processes can lack pidfd or ppoll.
            pidfd = None;
            continue;
        }
        std::thread::sleep(remaining.min(SUBPROCESS_POLL_INTERVAL));
    }
}

fn terminate_and_reap(child: &mut Child, reap_grace: Duration, context: &str) {
    let pid = child.id();
    kill_process_group_if_unix(pid);
    let _ = child.kill();
    if let Ok(None) = wait_until_exit(child, Instant::now() + reap_grace) {
        eprintln!(
            "tofu-paper {context}: child pid={pid} did not exit within {}ms after kill; leaving unreaped",
            reap_grace.as_millis()
        );
    }
}

/// Execute `command` with concurrent bounded stdout/stderr draining, a hard
/// wall-clock `timeout`, process-group kill + bounded reap on timeout, and
/// bounded pipe-reader joins (detaching wedged readers past `reap_grace`).
///
/// Preserves whatever `stdin` the caller already configured on `command`.
pub fn run_command_bounded_with_grace(
    command: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    reap_grace: Duration,
    context: &str,
) -> std::io::Result<BoundedOutput> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    let stdout_task = child
        .stdout
        .take()
        .map(|pipe| PipeReaderTask::spawn(pipe, max_stream_bytes));
    let stderr_task = child
        .stderr
        .take()
        .map(|pipe| PipeReaderTask::spawn(pipe, max_stream_bytes));

    let deadline = Instant::now() + timeout;
    let status = wait_until_exit(&mut child, deadline).and_then(|status| {
        status.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{context} timed out after {}ms", timeout.as_millis()),
            )
        })
    });
    if status.is_err() {
        terminate_and_reap(&mut child, reap_grace, context);
    }

    let drain_deadline = Instant::now() + reap_grace;
    match status {
        Ok(status) => {
            let (stdout, stdout_truncated) = stdout_task
                .map(|task| task.join_until(drain_deadline, context, "stdout"))
                .unwrap_or((Vec::new(), false));
            let (stderr, stderr_truncated) = stderr_task
                .map(|task| task.join_until(drain_deadline, context, "stderr"))
                .unwrap_or((Vec::new(), false));
            Ok(BoundedOutput {
                status,
                stdout,
                stderr,
                stdout_truncated,
                stderr_truncated,
            })
        }
        Err(err) => {
            if let Some(task) = stdout_task {
                let _ = task.join_until(drain_deadline, context, "stdout");
            }
            if let Some(task) = stderr_task {
                let _ = task.join_until(drain_deadline, context, "stderr");
            }
            Err(err)
        }
    }
}

/// Execute `command` with optional piped `stdin_bytes`, concurrent bounded
/// stdout/stderr draining, a hard wall-clock `timeout`, process-group kill +
/// bounded reap on timeout, and bounded pipe-reader/writer joins (detaching
/// wedged threads past `reap_grace`).
pub(crate) fn run_command_bounded_with_stdin(
    command: &mut Command,
    stdin_bytes: Vec<u8>,
    timeout: Duration,
    max_stream_bytes: usize,
    reap_grace: Duration,
    context: &str,
) -> std::io::Result<(BoundedOutput, bool)> {
    use std::io::Write as _;

    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    let stdin_task = child.stdin.take().map(|mut pipe| {
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let ok = pipe.write_all(&stdin_bytes).is_ok();
            drop(pipe);
            let _ = tx.send(ok);
        });
        (handle, rx)
    });
    let stdout_task = child
        .stdout
        .take()
        .map(|pipe| PipeReaderTask::spawn(pipe, max_stream_bytes));
    let stderr_task = child
        .stderr
        .take()
        .map(|pipe| PipeReaderTask::spawn(pipe, max_stream_bytes));

    let deadline = Instant::now() + timeout;
    let status = wait_until_exit(&mut child, deadline).and_then(|status| {
        status.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{context} timed out after {}ms", timeout.as_millis()),
            )
        })
    });
    if status.is_err() {
        terminate_and_reap(&mut child, reap_grace, context);
    } else {
        kill_process_group_if_unix(child.id());
    }

    let drain_deadline = Instant::now() + reap_grace;
    let stdin_ok = match stdin_task {
        Some((handle, rx)) => {
            let remaining = drain_deadline.saturating_duration_since(Instant::now());
            let res = if remaining.is_zero() {
                rx.try_recv().ok()
            } else {
                rx.recv_timeout(remaining).ok()
            };
            match res {
                Some(ok) => {
                    let _ = handle.join();
                    ok
                }
                None => {
                    drop(handle);
                    false
                }
            }
        }
        None => true,
    };
    match status {
        Ok(status) => {
            let (stdout, stdout_truncated) = stdout_task
                .map(|task| task.join_until(drain_deadline, context, "stdout"))
                .unwrap_or((Vec::new(), false));
            let (stderr, stderr_truncated) = stderr_task
                .map(|task| task.join_until(drain_deadline, context, "stderr"))
                .unwrap_or((Vec::new(), false));
            Ok((
                BoundedOutput {
                    status,
                    stdout,
                    stderr,
                    stdout_truncated,
                    stderr_truncated,
                },
                stdin_ok,
            ))
        }
        Err(err) => {
            if let Some(task) = stdout_task {
                let _ = task.join_until(drain_deadline, context, "stdout");
            }
            if let Some(task) = stderr_task {
                let _ = task.join_until(drain_deadline, context, "stderr");
            }
            Err(err)
        }
    }
}

/// Convenience wrapper over [`run_command_bounded_with_grace`] using
/// [`SUBPROCESS_REAP_GRACE`].
pub fn run_command_bounded(
    command: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    context: &str,
) -> std::io::Result<BoundedOutput> {
    run_command_bounded_with_grace(
        command,
        timeout,
        max_stream_bytes,
        SUBPROCESS_REAP_GRACE,
        context,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tex_bin_discovers_platform_directory_containing_latexmk() {
        let dir = tempfile::tempdir().unwrap();
        let arch_dir = dir
            .path()
            .join("bin")
            .join(format!("{}-linux", std::env::consts::ARCH));
        std::fs::create_dir_all(&arch_dir).unwrap();
        // Absent latexmk returns None.
        assert_eq!(tex_bin(dir.path()), None);
        std::fs::write(arch_dir.join("latexmk"), "#!/bin/sh\n").unwrap();
        assert_eq!(tex_bin(dir.path()), Some(arch_dir));
    }

    #[cfg(unix)]
    #[test]
    fn which_requires_executable_bit_and_respects_search_order() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();

        let non_exec = first.join("fake-tex");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        let exec = second.join("fake-tex");
        std::fs::write(&exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();

        let search = format!("{}:{}", first.display(), second.display());
        assert_eq!(which("fake-tex", Some(&search)), Some(exec));
        assert_eq!(which("missing-tex", Some(&search)), None);
    }

    #[test]
    fn fonts_conf_xml_escapes_paths_includes_texroot_fonts_and_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let texroot = dir.path().join("tex&root");
        let otf = texroot.join("texmf-dist/fonts/opentype");
        std::fs::create_dir_all(&otf).unwrap();
        let xml = fonts_conf_text(
            &dir.path().join("work<1>"),
            &dir.path().join("cache"),
            "/etc/fonts/fonts.conf",
            Some(&texroot),
        );
        assert!(xml.contains("work&lt;1&gt;"), "{xml}");
        assert!(
            xml.contains("tex&amp;root/texmf-dist/fonts/opentype"),
            "{xml}"
        );
        assert!(xml.contains("<string>Times New Roman</string>"));
        assert!(xml.contains("<string>FandolSong</string>"));
    }

    #[test]
    fn engine_detection_patterns_and_unicode_split_lines_work() {
        let cap = program_pattern()
            .captures("  % !TEX program = LuaLaTeX\n\\documentclass{article}")
            .unwrap();
        assert_eq!(cap[1].to_lowercase(), "lualatex");
        assert!(unicode_pattern().is_match("\\usepackage[UTF8]{ctex}"));
        assert!(unicode_pattern().is_match("\\usepackage{fontspec}"));
        assert!(!unicode_pattern().is_match("\\usepackage{amsmath}"));
        assert_eq!(split_lines("a\r\nb\rc\u{2028}d"), vec!["a", "b", "c", "d"]);
    }

    #[cfg(unix)]
    #[test]
    fn tex_command_builder_applies_sandbox_flags_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_sandboxed_tex_command("pdflatex", dir.path(), "main.tex");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().any(|a| a == "-no-shell-escape"),
            "missing -no-shell-escape: {args:?}"
        );
        assert!(
            args.windows(2).any(|w| w == ["--", "./main.tex"]),
            "expected '-- ./main.tex': {args:?}"
        );
        let envs: std::collections::HashMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs.get("openin_any"), Some(&Some("p".to_string())));
        assert_eq!(envs.get("openout_any"), Some(&Some("p".to_string())));
        assert_eq!(envs.get("shell_escape"), Some(&Some("f".to_string())));
        assert_eq!(
            envs.get("TEXMFOUTPUT"),
            Some(&Some(dir.path().to_string_lossy().into_owned()))
        );

        let bib = build_sandboxed_bibtex_command(dir.path(), "main");
        let bib_args: Vec<String> = bib
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(bib_args, vec!["--", "main"]);
        let bib_envs: std::collections::HashMap<String, Option<String>> = bib
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(bib_envs.get("openin_any"), Some(&Some("p".to_string())));
        assert_eq!(bib_envs.get("openout_any"), Some(&Some("p".to_string())));
        assert_eq!(bib_envs.get("shell_escape"), Some(&Some("f".to_string())));
    }

    #[cfg(unix)]
    #[test]
    fn bounded_wait_reports_exit_status_and_leaves_timeout_recovery_to_owner() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 13"])
            .spawn()
            .unwrap();
        let status = wait_until_exit(&mut child, Instant::now() + Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), Some(13));

        // Block on the parent's stdin pipe until the caller releases it.
        let mut blocked = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(wait_until_exit(&mut blocked, Instant::now())
            .unwrap()
            .is_none());
        drop(blocked.stdin.take());
        assert!(
            wait_until_exit(&mut blocked, Instant::now() + Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .success()
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_subprocess_kills_hung_child_and_caps_oversized_streams() {
        use std::time::Instant;

        let mut slow = Command::new("/bin/sleep");
        slow.arg("1");
        let start = Instant::now();
        let err = run_command_bounded(&mut slow, Duration::from_millis(50), 1024, "test_slow")
            .expect_err("hung child must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "hung child was not killed promptly: {:?}",
            start.elapsed()
        );

        let cap = 4096usize;
        let mut chatty = Command::new("/bin/sh");
        chatty.args([
            "-c",
            "dd if=/dev/zero bs=4096 count=32 2>/dev/null | tr '\\0' 'a'; \
             dd if=/dev/zero bs=4096 count=32 2>/dev/null | tr '\\0' 'b' >&2",
        ]);
        let out = run_command_bounded(&mut chatty, Duration::from_secs(5), cap, "test_chatty")
            .expect("chatty child must complete without deadlocking");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), cap);
        assert!(out.stdout_truncated);
        assert_eq!(out.stderr.len(), cap);
        assert!(out.stderr_truncated);

        // Exact-cap output is not marked truncated.
        let mut exact = Command::new("/bin/sh");
        exact.args(["-c", "head -c 4096 /dev/zero | tr '\\0' 'z'"]);
        let exact_out =
            run_command_bounded(&mut exact, Duration::from_secs(5), cap, "test_exact").unwrap();
        assert!(exact_out.status.success());
        assert_eq!(exact_out.stdout.len(), cap);
        assert!(!exact_out.stdout_truncated);

        // A detached descendant keeping stdout open does not wedge the caller past reap_grace.
        let mut wedged = Command::new("/bin/sh");
        wedged.args(["-c", "/bin/sleep 1 </dev/null 2>/dev/null &"]);
        let wedged_start = Instant::now();
        let wedged_out = run_command_bounded_with_grace(
            &mut wedged,
            Duration::from_secs(5),
            cap,
            Duration::from_millis(60),
            "test_wedged",
        )
        .expect("wedged reader must detach instead of hanging");
        assert!(
            wedged_start.elapsed() < Duration::from_millis(800),
            "wedged reader exceeded reap grace: {:?}",
            wedged_start.elapsed()
        );
        assert!(wedged_out.status.success());
        assert!(wedged_out.stdout_truncated);
    }

    #[cfg(unix)]
    #[test]
    fn toolchain_rejects_symlink_fifo_and_truncates_oversized_version_log() {
        fn finish_within<T: Send + 'static>(
            label: &str,
            f: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let _ = tx.send(f());
            });
            let value = rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| panic!("{label} blocked past 2s timeout"));
            let _ = handle.join();
            value
        }

        let dir = tempfile::tempdir().unwrap();
        let cap = limit("toolchain_probe_bytes") as usize;

        // Oversized version_log truncates at toolchain_probe_bytes without error.
        let big_log = dir.path().join("big-version.log");
        let mut payload = vec![b'A'; cap];
        payload.extend_from_slice(b"TAIL-SHOULD-NOT-BE-READ");
        std::fs::write(&big_log, &payload).unwrap();
        let text = read_version_log(&big_log).expect("oversized version_log must truncate");
        assert_eq!(text.len(), cap);
        assert!(!text.contains("TAIL"));

        let sparse_log = dir.path().join("sparse-version.log");
        {
            use std::io::Write as _;
            let mut file = std::fs::File::create(&sparse_log).unwrap();
            file.write_all(b"pdfTeX 3.14\n").unwrap();
            file.set_len((crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
                .unwrap();
        }
        let sparse_text =
            read_version_log(&sparse_log).expect("sparse oversized version_log must truncate");
        assert_eq!(sparse_text.len(), cap);
        assert!(sparse_text.starts_with("pdfTeX 3.14\n"));

        // Symlink and FIFO version_log are rejected without blocking.
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"secret-version").unwrap();
        let link_log = dir.path().join("link-version.log");
        std::os::unix::fs::symlink(&secret, &link_log).unwrap();
        assert!(
            read_version_log(&link_log).is_err(),
            "symlink version_log must be rejected"
        );

        let fifo_log = dir.path().join("fifo-version.log");
        let status = Command::new("mkfifo")
            .arg(&fifo_log)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let fifo_log_clone = fifo_log.clone();
        assert!(
            finish_within("read_version_log(fifo)", move || read_version_log(
                &fifo_log_clone
            ))
            .is_err(),
            "FIFO version_log must be rejected"
        );

        // prepare_toolchain(engine="auto") rejects symlink and FIFO main.tex.
        let real_tex = dir.path().join("real.tex");
        std::fs::write(&real_tex, "% !TEX program = bogus_engine\n").unwrap();
        let link_tex = dir.path().join("link.tex");
        std::os::unix::fs::symlink(&real_tex, &link_tex).unwrap();
        let scratch = dir.path().join("scratch");
        let sym_err = prepare_toolchain(dir.path(), "link.tex", &scratch, "auto", &|| false)
            .err()
            .expect("symlink main.tex must fail");
        assert!(
            matches!(sym_err, Fault::Os(_)),
            "expected Fault::Os for symlink main.tex, got {sym_err:?}"
        );

        let fifo_tex = dir.path().join("fifo.tex");
        let status = Command::new("mkfifo")
            .arg(&fifo_tex)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let root_clone = dir.path().to_path_buf();
        let scratch_clone = scratch.clone();
        let fifo_err = finish_within("prepare_toolchain(fifo.tex)", move || {
            prepare_toolchain(&root_clone, "fifo.tex", &scratch_clone, "auto", &|| false)
        })
        .err()
        .expect("FIFO main.tex must fail");
        assert!(
            matches!(fifo_err, Fault::Os(_)),
            "expected Fault::Os for FIFO main.tex, got {fifo_err:?}"
        );

        let oversized_tex = dir.path().join("oversized.tex");
        std::fs::File::create(&oversized_tex)
            .unwrap()
            .set_len((crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
            .unwrap();
        let over_err = prepare_toolchain(dir.path(), "oversized.tex", &scratch, "auto", &|| false)
            .err()
            .expect("oversized main.tex must fail");
        assert!(
            matches!(over_err, Fault::Os(_)),
            "expected Fault::Os for oversized main.tex, got {over_err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn environment_writes_fonts_conf_atomically_and_refuses_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workdir = dir.path().join("work");
        std::fs::create_dir_all(&workdir).expect("mkdir work");

        let victim = dir.path().join("victim.conf");
        std::fs::write(&victim, b"sentinel").expect("write victim");

        let scratch_link = dir.path().join("scratch-link");
        std::fs::create_dir_all(&scratch_link).expect("mkdir scratch-link");
        let fonts_link = scratch_link.join("fonts.conf");
        std::os::unix::fs::symlink(&victim, &fonts_link).expect("symlink fonts.conf");
        let err =
            environment(&workdir, &scratch_link).expect_err("symlink fonts.conf must be refused");
        assert!(matches!(err, Fault::Os(_)), "unexpected error: {err:?}");
        assert_eq!(std::fs::read(&victim).expect("read victim"), b"sentinel");
        assert!(std::fs::symlink_metadata(&fonts_link)
            .expect("lstat link")
            .file_type()
            .is_symlink());
        let entries: Vec<_> = std::fs::read_dir(&scratch_link)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec!["fonts.conf"]);

        let scratch_dangling = dir.path().join("scratch-dangling");
        std::fs::create_dir_all(&scratch_dangling).expect("mkdir scratch-dangling");
        let missing_target = dir.path().join("never-created.conf");
        std::os::unix::fs::symlink(&missing_target, scratch_dangling.join("fonts.conf"))
            .expect("dangling symlink");
        assert!(
            environment(&workdir, &scratch_dangling).is_err(),
            "dangling symlink fonts.conf must be refused"
        );
        assert!(!missing_target.exists());
        let dangling_entries: Vec<_> = std::fs::read_dir(&scratch_dangling)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(dangling_entries, vec!["fonts.conf"]);

        let scratch_ok = dir.path().join("scratch-ok");
        let envs = environment(&workdir, &scratch_ok).expect("valid environment");
        let fonts_path = scratch_ok.join("fonts.conf");
        assert!(envs
            .iter()
            .any(|(k, v)| k == "FONTCONFIG_FILE" && Path::new(v) == fonts_path));
        let xml = std::fs::read_to_string(&fonts_path).expect("read fonts.conf");
        assert!(xml.contains("<fontconfig>"));
        let ok_entries: Vec<_> = std::fs::read_dir(&scratch_ok)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(ok_entries, vec!["fonts.conf"]);
    }
}
