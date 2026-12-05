//! Self-contained HTML printing in a disposable, network-isolated Chromium.
//! The caller owns cancellation; only a private DevTools pipe carries HTML/PDF.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

/// The artifact PDF deadline retained from the original browser worker.
pub const PRINT_TIMEOUT: Duration = Duration::from_secs(30);
const MILLIMETRES_PER_INCH: f64 = 25.4;

pub fn managed_chromium(project_root: &Path) -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(override_path) = env::var("PLAYWRIGHT_BROWSERS_PATH") {
        let path = override_path.trim();
        if !path.is_empty() && path != "0" {
            roots.push(PathBuf::from(path));
        }
    }
    roots.push(project_root.join(".tofu-install-cache/ms-playwright"));
    if let Some(home) = env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".cache/ms-playwright"));
    }
    if let Some(browser) = roots.iter().find_map(|root| chromium_in_cache(root)) {
        return Some(browser);
    }
    let path = env::var_os("PATH")?;
    [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    ]
    .iter()
    .find_map(|name| {
        env::split_paths(&path)
            .map(|directory| directory.join(name))
            .find(|file| file.is_file())
    })
}

fn chromium_in_cache(root: &Path) -> Option<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return None;
    };
    let mut entries: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort_unstable();
    for path in entries.into_iter().rev() {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let executables: &[&str] = if name.starts_with("chromium_headless_shell-") {
            &[
                "chrome-headless-shell-linux64/chrome-headless-shell",
                "chrome-linux/headless_shell",
            ]
        } else if name.starts_with("chromium-") {
            &["chrome-linux/chrome"]
        } else {
            continue;
        };
        if let Some(executable) = executables
            .iter()
            .map(|file| path.join(file))
            .find(|file| file.is_file())
        {
            return Some(executable);
        }
    }
    None
}

enum Event {
    Reply(Value),
    Disconnected,
    Cancel,
}

/// Hold for the lifetime of a print consumer. Dropping it stops the process
/// even when the consumer's HTTP request future has been cancelled.
pub struct CancelPdfPrint(Sender<Event>);

impl Drop for CancelPdfPrint {
    fn drop(&mut self) {
        let _ = self.0.send(Event::Cancel);
    }
}

pub struct PdfPrint {
    sender: Sender<Event>,
    events: Receiver<Event>,
}

pub fn pdf_print() -> (PdfPrint, CancelPdfPrint) {
    let (sender, events) = mpsc::channel();
    (
        PdfPrint {
            sender: sender.clone(),
            events,
        },
        CancelPdfPrint(sender),
    )
}

impl PdfPrint {
    /// The callers dispatch this to an admitted blocking lane. On return all
    /// browser processes, pipe readers/writers and the profile are retired.
    pub fn render(self, executable: &Path, html: String) -> io::Result<Vec<u8>> {
        self.render_until(
            executable,
            html,
            Instant::now() + PRINT_TIMEOUT,
            &env::temp_dir(),
            isolated_command,
        )
    }

    fn render_until(
        self,
        executable: &Path,
        html: String,
        deadline: Instant,
        profile_root: &Path,
        launch: impl FnOnce(&Path, &Path) -> io::Result<Command>,
    ) -> io::Result<Vec<u8>> {
        if matches!(self.events.try_recv(), Ok(Event::Cancel)) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let profile = Profile::create(profile_root)?;
        let mut command = launch(executable, &profile.0)?;
        let mut child = OwnedChild(command.spawn()?);
        let input = child.0.stdin.take().ok_or_else(protocol_error)?;
        let output = child.0.stdout.take().ok_or_else(protocol_error)?;
        let (send, commands) = mpsc::channel::<Vec<u8>>();
        thread::scope(|scope| {
            let reader = self.sender.clone();
            scope.spawn(move || {
                let mut pipe = BufReader::new(output);
                loop {
                    let mut bytes = Vec::new();
                    match pipe.read_until(0, &mut bytes) {
                        Ok(size) if size > 1 && bytes.pop() == Some(0) => {
                            let Ok(value) = serde_json::from_slice(&bytes) else {
                                break;
                            };
                            if reader.send(Event::Reply(value)).is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                let _ = reader.send(Event::Disconnected);
            });
            let writer = self.sender;
            scope.spawn(move || {
                let mut pipe = input;
                for bytes in commands {
                    if pipe.write_all(&bytes).is_err() {
                        let _ = writer.send(Event::Disconnected);
                        break;
                    }
                }
            });
            // Dispose the PID namespace before joining threads which may be
            // waiting for Chrome's pipe. Drop covers unwinding as well.
            let result = DevTools {
                send,
                events: self.events,
                deadline,
                next_id: 0,
            }
            .print(html);
            drop(child);
            result
        })
    }
}

struct Profile(PathBuf);

impl Profile {
    fn create(root: &Path) -> io::Result<Self> {
        let path = root.join(format!("tofu-chromium-print-{}", uuid::Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        // unshare is the child we own. Its death kills Chromium, PID 1 in an
        // exclusive namespace; Linux then retires all of Chrome's descendants.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn isolated_launcher() -> io::Result<Command> {
    if !cfg!(target_os = "linux") {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let apparmor =
        match fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") {
            Ok(value) => value.trim() == "1",
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
    let mut command = if apparmor {
        let mut command = Command::new("/usr/bin/aa-exec");
        command.args(["-p", "chrome", "--", "/usr/bin/unshare"]);
        command
    } else {
        Command::new("/usr/bin/unshare")
    };
    command.env_clear().env("PATH", "/usr/bin:/bin").args([
        "--user",
        "--map-auto",
        "--map-current-user",
        "--net",
        "--pid",
        "--fork",
        "--kill-child",
        "--",
    ]);
    Ok(command)
}

fn isolated_command(executable: &Path, profile: &Path) -> io::Result<Command> {
    let mut command = isolated_launcher()?;
    let executable = executable.canonicalize()?;
    let mut profile_arg = std::ffi::OsString::from("--user-data-dir=");
    profile_arg.push(profile);
    command
        .args([
            "/bin/sh",
            "-c",
            // Only a static script duplicates stdio into Chrome's pipe fds.
            // Binary and switches are separate argv, and HTML never enters argv.
            "exec \"$@\" 3<&0 4>&1 </dev/null >/dev/null",
            "tofu-browser",
        ])
        .arg(executable)
        .args([
            "--remote-debugging-pipe",
            "--headless",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--no-proxy-server",
            "--disable-breakpad",
        ])
        .arg(profile_arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(command)
}

struct DevTools {
    send: Sender<Vec<u8>>,
    events: Receiver<Event>,
    deadline: Instant,
    next_id: u64,
}

fn protocol_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Chromium print protocol unavailable",
    )
}

impl DevTools {
    fn call(&mut self, session: Option<&Value>, method: &str, params: Value) -> io::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let mut command = json!({"id":id,"method":method,"params":params});
        if let Some(session) = session {
            command["sessionId"] = session.clone();
        }
        let mut bytes = serde_json::to_vec(&command).map_err(|_| protocol_error())?;
        bytes.push(0);
        self.send.send(bytes).map_err(|_| protocol_error())?;
        loop {
            let remain = self
                .deadline
                .checked_duration_since(Instant::now())
                .ok_or(io::ErrorKind::TimedOut)?;
            match self.events.recv_timeout(remain) {
                Ok(Event::Reply(mut value)) if value["id"] == id => {
                    return value
                        .get_mut("result")
                        .map(Value::take)
                        .ok_or_else(protocol_error);
                }
                Ok(Event::Reply(_)) => (),
                Ok(Event::Cancel) => return Err(io::ErrorKind::Interrupted.into()),
                Ok(Event::Disconnected) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(protocol_error())
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(io::ErrorKind::TimedOut.into()),
            }
        }
    }

    fn print(mut self, html: String) -> io::Result<Vec<u8>> {
        let target = self.call(None, "Target.createTarget", json!({"url":"about:blank"}))?;
        let session = self.call(
            None,
            "Target.attachToTarget",
            json!({"targetId":target["targetId"],"flatten":true}),
        )?;
        let session = Some(&session["sessionId"]);
        self.call(
            session,
            "Emulation.setScriptExecutionDisabled",
            json!({"value":true}),
        )?;
        self.call(session, "Network.enable", json!({}))?;
        // The kernel namespace already blocks host/external network. The
        // browser additionally excludes local files and privileged schemes.
        self.call(session, "Network.setBlockedURLs", json!({
            "urls":["file://*","http://*","https://*","ftp://*","ws://*","wss://*","chrome://*","chrome-extension://*","devtools://*"],
        }))?;
        let frames = self.call(session, "Page.getFrameTree", json!({}))?;
        self.call(
            session,
            "Page.setDocumentContent",
            json!({"frameId":frames["frameTree"]["frame"]["id"],"html":html}),
        )?;
        let frames = self.call(session, "Page.getFrameTree", json!({}))?;
        if frames["frameTree"]["frame"]["url"] != "about:blank" {
            return Err(protocol_error());
        }
        let margin = 14.0 / MILLIMETRES_PER_INCH;
        let result = self.call(
            session,
            "Page.printToPDF",
            json!({
                "printBackground":true,
                "paperWidth":210.0/MILLIMETRES_PER_INCH,
                "paperHeight":297.0/MILLIMETRES_PER_INCH,
                "marginTop":margin,"marginBottom":margin,"marginLeft":margin,"marginRight":margin,
            }),
        )?;
        let frames = self.call(session, "Page.getFrameTree", json!({}))?;
        if frames["frameTree"]["frame"]["url"] != "about:blank" {
            return Err(protocol_error());
        }
        let data = result["data"].as_str().ok_or_else(protocol_error)?;
        let pdf = STANDARD.decode(data).map_err(|_| protocol_error())?;
        if !pdf.starts_with(b"%PDF-") {
            return Err(protocol_error());
        }
        Ok(pdf)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn local_chromium() -> PathBuf {
        managed_chromium(Path::new("."))
            .expect("install managed Chromium before running the print certification")
    }

    #[test]
    fn preserves_both_managed_chromium_cache_layouts_and_precedence() {
        let root = Profile::create(&env::temp_dir()).unwrap();
        let legacy = root
            .0
            .join("chromium_headless_shell-1234/chrome-linux/headless_shell");
        let current = root.0.join(
            "chromium_headless_shell-1255/chrome-headless-shell-linux64/chrome-headless-shell",
        );
        let unexpected = root.0.join("arbitrary-9999/chrome-linux/chrome");
        for candidate in [&legacy, &current, &unexpected] {
            fs::create_dir_all(candidate.parent().unwrap()).unwrap();
            fs::write(candidate, []).unwrap();
        }
        assert_eq!(chromium_in_cache(&root.0), Some(current.clone()));
        fs::remove_file(current).unwrap();
        assert_eq!(chromium_in_cache(&root.0), Some(legacy));
    }

    #[test]
    fn failed_isolation_never_renders_and_retires_its_profile() {
        let root = Profile::create(&env::temp_dir()).unwrap();
        let (print, _cancel) = pdf_print();
        let result = print.render_until(
            Path::new("/unused-chromium"),
            "<p>Must not be rendered</p>".into(),
            Instant::now() + PRINT_TIMEOUT,
            &root.0,
            |_, _| Err(io::ErrorKind::PermissionDenied.into()),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
        let (print, _cancel) = pdf_print();
        let result = print.render_until(
            Path::new("/unused-chromium"),
            "<p>Must not be sent to an unisolated browser</p>".into(),
            Instant::now() + PRINT_TIMEOUT,
            &root.0,
            |_, _| {
                let mut rejected = Command::new("/usr/bin/unshare");
                rejected
                    .args(["--net", "--tofu-invalid-namespace-flag", "--", "/bin/false"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                Ok(rejected)
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
        let command = isolated_command(Path::new("/bin/false"), &root.0).unwrap();
        let args: Vec<_> = command.get_args().collect();
        for required in ["--net", "--pid", "--kill-child", "--remote-debugging-pipe"] {
            assert!(args.iter().any(|arg| *arg == required), "{args:?}");
        }
        assert!(!args.iter().any(|arg| *arg == "--no-sandbox"));
    }

    #[test]
    #[ignore = "certifies local Linux network and PID namespace support"]
    fn actual_print_launcher_uses_private_network_and_pid_namespaces() {
        for namespace in ["net", "pid"] {
            let proc_entry = format!("/proc/self/ns/{namespace}");
            let host_path = fs::read_link(&proc_entry).unwrap();
            let child = isolated_launcher()
                .unwrap()
                .args(["/usr/bin/readlink", &proc_entry])
                .output()
                .unwrap();
            assert!(child.status.success(), "{child:?}");
            let child_path = std::str::from_utf8(&child.stdout).unwrap().trim();
            assert_ne!(host_path.to_str().unwrap(), child_path);
        }
    }

    #[test]
    #[ignore = "certifies the installed Chromium, util-linux namespace support and pdftotext"]
    fn chromium_prints_a4_without_script_or_external_resources() {
        let profile_root = Profile::create(&env::temp_dir()).unwrap();
        let fixture_root = Profile::create(&env::temp_dir()).unwrap();
        let host_resource = fixture_root.0.join("blocked-file.html");
        fs::write(&host_resource, "<p>Unapproved file contents</p>").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let html = format!(
            r#"<!doctype html><html><head><title>Print safety</title><style>
            body {{ background-image: url('http://{address}/style') }}
            </style></head><body><h1>Printed reference</h1>
            <script>document.body.innerText = "Unapproved script contents";</script>
            <img src="http://{address}/image">
            <iframe src="file://{}"></iframe></body></html>"#,
            host_resource.display()
        );

        let (print, _cancel) = pdf_print();
        let pdf = print
            .render_until(
                &local_chromium(),
                html,
                Instant::now() + PRINT_TIMEOUT,
                &profile_root.0,
                isolated_command,
            )
            .unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read_dir(&profile_root.0).unwrap().count(), 0);

        let output_file = fixture_root.0.join("printed.pdf");
        fs::write(&output_file, pdf).unwrap();
        let text = Command::new("pdftotext")
            .arg(&output_file)
            .arg("-")
            .output()
            .unwrap();
        assert!(text.status.success());
        let extracted = String::from_utf8(text.stdout).unwrap();
        assert!(extracted.contains("Printed reference"), "{extracted}");
        assert!(!extracted.contains("Unapproved"), "{extracted}");
        let details = Command::new("pdfinfo").arg(output_file).output().unwrap();
        assert!(details.status.success());
        assert!(String::from_utf8(details.stdout)
            .unwrap()
            .lines()
            .any(|line| line.starts_with("Page size:") && line.contains("(A4)")));
    }

    fn browser_processes(root: &Path) -> Vec<PathBuf> {
        let prefix = format!("--user-data-dir={}/", root.display());
        fs::read_dir("/proc")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let process = entry.path();
                let args = fs::read(process.join("cmdline")).ok()?;
                let mut args = args.split(|byte| *byte == 0);
                let name = args.next()?;
                if !name.ends_with(b"chrome-headless-shell")
                    && !name.ends_with(b"chrome")
                    && !name.ends_with(b"chromium")
                {
                    return None;
                }
                args.any(|arg| arg.starts_with(prefix.as_bytes()))
                    .then_some(process)
            })
            .collect()
    }

    #[test]
    #[ignore = "certifies termination of the installed Chromium in its isolated PID namespace"]
    fn cancellation_kills_the_chromium_process_and_removes_its_profile() {
        let root = Profile::create(&env::temp_dir()).unwrap();
        let path = root.0.clone();
        let inspect = path.clone();
        let (print, cancel) = pdf_print();
        let thread = thread::spawn(move || {
            print.render_until(
                &local_chromium(),
                "<p>Restarted printing.</p>".repeat(15_000),
                Instant::now() + PRINT_TIMEOUT,
                &path,
                isolated_command,
            )
        });

        let ready_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if !browser_processes(&inspect).is_empty() {
                break;
            }
            assert!(Instant::now() < ready_deadline, "Chromium never launched");
            thread::sleep(Duration::from_millis(10));
        }
        drop(cancel);
        assert_eq!(
            thread.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(browser_processes(&root.0).is_empty());
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
    }

    #[test]
    #[ignore = "certifies timeout cleanup with installed Chromium and namespace support"]
    fn print_timeout_removes_the_profile_and_chromium() {
        let root = Profile::create(&env::temp_dir()).unwrap();
        let (print, _cancel) = pdf_print();
        let result = print.render_until(
            &local_chromium(),
            "<p>Print deadline</p>".repeat(15_000),
            Instant::now() + Duration::from_millis(100),
            &root.0,
            isolated_command,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(browser_processes(&root.0).is_empty());
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
    }
}
