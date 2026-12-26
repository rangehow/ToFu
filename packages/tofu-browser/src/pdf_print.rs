//! Self-contained HTML printing in a disposable, network-isolated Chromium.
//! The caller owns cancellation; only a private DevTools pipe carries HTML/PDF.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

/// The artifact PDF deadline retained from the original browser worker.
pub const PRINT_TIMEOUT: Duration = Duration::from_secs(30);
const MILLIMETRES_PER_INCH: f64 = 25.4;
const SLIDE_SCALE: f64 = 1.5;
const EDITOR_SLIDE_SCALE: f64 = 2.0;
pub(crate) const SLIDE_MAX_EDGE: u32 = 4096;
pub(crate) const SLIDE_MAX_DEVICE_PIXELS: u64 = 9_000_000;
pub(crate) const SLIDE_MAX_PNG_BYTES: usize = 32 * 1024 * 1024;

/// Validate viewport edges and device scale factor against `SLIDE_MAX_EDGE`
/// and `SLIDE_MAX_DEVICE_PIXELS` without float-to-u64 saturation or wrap.
pub(crate) fn validate_viewport_bounds(width: u32, height: u32, raw_scale: f64) -> io::Result<f64> {
    if !(1..=SLIDE_MAX_EDGE).contains(&width) || !(1..=SLIDE_MAX_EDGE).contains(&height) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("viewport {width}x{height} exceeds safe edge bounds"),
        ));
    }
    if !raw_scale.is_finite() || raw_scale <= 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("viewport scale {raw_scale} must be finite and positive"),
        ));
    }
    // For any width, height >= 1, device pixel count is at least scale^2, so
    // any scale exceeding sqrt(SLIDE_MAX_DEVICE_PIXELS) necessarily exceeds
    // the device-pixel limit and must be rejected before float-to-u64 casts.
    let max_scale = (SLIDE_MAX_DEVICE_PIXELS as f64).sqrt();
    if raw_scale > max_scale {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "viewport {width}x{height} (scale {raw_scale}) exceeds safe device pixel bounds"
            ),
        ));
    }
    let scaled_w = (f64::from(width) * raw_scale).ceil();
    let scaled_h = (f64::from(height) * raw_scale).ceil();
    if !scaled_w.is_finite()
        || !scaled_h.is_finite()
        || scaled_w <= 0.0
        || scaled_h <= 0.0
        || scaled_w > SLIDE_MAX_DEVICE_PIXELS as f64
        || scaled_h > SLIDE_MAX_DEVICE_PIXELS as f64
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "viewport {width}x{height} (scale {raw_scale}) exceeds safe device pixel bounds"
            ),
        ));
    }
    let dw = scaled_w as u64;
    let dh = scaled_h as u64;
    if dw == 0 || dh == 0 || dw.saturating_mul(dh) > SLIDE_MAX_DEVICE_PIXELS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "viewport {width}x{height} (scale {raw_scale}) exceeds safe device pixel bounds"
            ),
        ));
    }
    Ok(raw_scale)
}

pub struct SlideCapture {
    pub png_base64: String,
    pub links: Value,
}

/// One self-contained HTML capture specification for [`PdfPrint::capture_html_batch`].
pub struct HtmlCaptureItem {
    pub html: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub omit_background: bool,
}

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
    if let Some(path) = env::var_os("PATH") {
        if let Some(found) = [
            "chrome-headless-shell",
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
        }) {
            return Some(found);
        }
    }
    ["/usr/local/bin/chrome-headless-shell", "/opt/chrome/chrome"]
        .iter()
        .map(PathBuf::from)
        .find(|file| file.is_file())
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
        self.run(executable, deadline, profile_root, launch, |mut browser| {
            let session = browser.isolated_page()?;
            browser.set_content(&session, html)?;
            browser.print(&session)
        })
    }

    pub fn capture_slide(
        self,
        executable: &Path,
        html: String,
        width: u32,
        height: u32,
    ) -> io::Result<SlideCapture> {
        self.capture_scaled_slide(executable, html, width, height, SLIDE_SCALE, false)
    }

    /// The editor's retained page preview contract uses twice the CSS size.
    pub fn capture_editor_slide(
        self,
        executable: &Path,
        html: String,
        width: u32,
        height: u32,
    ) -> io::Result<SlideCapture> {
        self.capture_scaled_slide(executable, html, width, height, EDITOR_SLIDE_SCALE, true)
    }

    /// Render a batch of self-contained HTML documents (slides, vector titles,
    /// lower-thirds, or broadcast subtitles) inside ONE disposable network-isolated
    /// Chromium session, returning decoded PNG byte buffers in order.
    pub fn capture_html_batch(
        self,
        executable: &Path,
        items: &[HtmlCaptureItem],
    ) -> io::Result<Vec<Vec<u8>>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut scales = Vec::with_capacity(items.len());
        for item in items {
            scales.push(validate_viewport_bounds(
                item.width,
                item.height,
                item.scale,
            )?);
        }
        let budget = PRINT_TIMEOUT + Duration::from_secs((items.len() as u64).saturating_mul(5));
        self.run(
            executable,
            Instant::now() + budget,
            &env::temp_dir(),
            isolated_command,
            |mut browser| {
                let session = browser.isolated_page()?;
                let mut out = Vec::with_capacity(items.len());
                for (item, scale) in items.iter().zip(scales) {
                    browser.call(
                        Some(&session),
                        "Emulation.setDeviceMetricsOverride",
                        json!({
                            "width": item.width,
                            "height": item.height,
                            "deviceScaleFactor": scale,
                            "mobile": false,
                        }),
                    )?;
                    if item.omit_background {
                        browser.call(
                            Some(&session),
                            "Emulation.setDefaultBackgroundColorOverride",
                            json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } }),
                        )?;
                    } else {
                        browser.call(
                            Some(&session),
                            "Emulation.setDefaultBackgroundColorOverride",
                            json!({}),
                        )?;
                    }
                    browser.set_content(&session, item.html.clone())?;
                    let capture = browser.capture_slide(&session, false)?;
                    let png = STANDARD
                        .decode(&capture.png_base64)
                        .map_err(|_| protocol_error())?;
                    out.push(png);
                }
                Ok(out)
            },
        )
    }

    fn capture_scaled_slide(
        self,
        executable: &Path,
        html: String,
        width: u32,
        height: u32,
        scale: f64,
        require_decodable_images: bool,
    ) -> io::Result<SlideCapture> {
        let scale = validate_viewport_bounds(width, height, scale)?;
        self.run(
            executable,
            Instant::now() + PRINT_TIMEOUT,
            &env::temp_dir(),
            isolated_command,
            |mut browser| {
                let session = browser.isolated_page()?;
                browser.call(
                    Some(&session),
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width":width,"height":height,"deviceScaleFactor":scale,"mobile":false,
                    }),
                )?;
                browser.set_content(&session, html)?;
                browser.capture_slide(&session, require_decodable_images)
            },
        )
    }

    pub(crate) fn run<T>(
        self,
        executable: &Path,
        deadline: Instant,
        profile_root: &Path,
        launch: impl FnOnce(&Path, &Path) -> io::Result<Command>,
        render: impl FnOnce(DevTools) -> io::Result<T>,
    ) -> io::Result<T> {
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
                    match crate::cdp_pipe::read_nul_frame_bounded(
                        &mut pipe,
                        &mut bytes,
                        crate::cdp_pipe::MAX_CDP_FRAME_BYTES,
                    ) {
                        Ok(true) if bytes.is_empty() => continue,
                        Ok(true) => {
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
            let result = render(DevTools {
                send,
                events: self.events,
                deadline,
                next_id: 0,
            });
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

pub(crate) fn isolated_command(executable: &Path, profile: &Path) -> io::Result<Command> {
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

pub(crate) struct DevTools {
    send: Sender<Vec<u8>>,
    events: Receiver<Event>,
    deadline: Instant,
    next_id: u64,
}

pub(crate) fn protocol_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Chromium print protocol unavailable",
    )
}

impl DevTools {
    pub(crate) fn call(
        &mut self,
        session: Option<&Value>,
        method: &str,
        params: Value,
    ) -> io::Result<Value> {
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

    pub(crate) fn isolated_page(&mut self) -> io::Result<Value> {
        let target = self.call(None, "Target.createTarget", json!({"url":"about:blank"}))?;
        let session = self.call(
            None,
            "Target.attachToTarget",
            json!({"targetId":target["targetId"],"flatten":true}),
        )?;
        let session_id = &session["sessionId"];
        let session = Some(session_id);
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
        Ok(session_id.clone())
    }

    pub(crate) fn set_content(&mut self, session: &Value, html: String) -> io::Result<()> {
        let session = Some(session);
        let frames = self.call(session, "Page.getFrameTree", json!({}))?;
        self.call(
            session,
            "Page.setDocumentContent",
            json!({"frameId":frames["frameTree"]["frame"]["id"],"html":html}),
        )?;
        self.check_location(session)
    }

    pub(crate) fn check_location(&mut self, session: Option<&Value>) -> io::Result<()> {
        let frames = self.call(session, "Page.getFrameTree", json!({}))?;
        if frames["frameTree"]["frame"]["url"] != "about:blank" {
            return Err(protocol_error());
        }
        Ok(())
    }

    fn print(&mut self, session: &Value) -> io::Result<Vec<u8>> {
        let session = Some(session);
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
        self.check_location(session)?;
        let data = result["data"].as_str().ok_or_else(protocol_error)?;
        let pdf = STANDARD.decode(data).map_err(|_| protocol_error())?;
        if !pdf.starts_with(b"%PDF-") {
            return Err(protocol_error());
        }
        Ok(pdf)
    }

    fn capture_slide(
        &mut self,
        session: &Value,
        require_decodable_images: bool,
    ) -> io::Result<SlideCapture> {
        let session = Some(session);
        // This expression is fixed by the renderer. It contains no input;
        // document scripts remain disabled and all file/network URLs blocked.
        let layout = self.call(
            session,
            "Runtime.evaluate",
            json!({
                "expression":r#"(async () => {
                await document.fonts.ready;
                const images = await Promise.allSettled(Array.from(document.images, image => image.decode()));
                const width = innerWidth, height = innerHeight;
                const links = Array.from(document.querySelectorAll('a[href]')).flatMap(anchor =>
                    Array.from(anchor.getClientRects(), rect => ({
                        href: anchor.getAttribute('href'), x: rect.x / width, y: rect.y / height,
                        w: rect.width / width, h: rect.height / height
                    })).filter(rect => rect.w > 0 && rect.h > 0));
                return {links, hasInvalidImages: images.some(image => image.status === 'rejected')};
            })()"#,
                "awaitPromise":true,"returnByValue":true,
            }),
        )?;
        let result = &layout["result"]["value"];
        let links = result["links"].clone();
        if !links.is_array() || (require_decodable_images && result["hasInvalidImages"] != false) {
            return Err(protocol_error());
        }
        let capture = self.call(
            session,
            "Page.captureScreenshot",
            json!({
                "format":"png","fromSurface":true,
            }),
        )?;
        self.check_location(session)?;
        let data = capture["data"].as_str().ok_or_else(protocol_error)?;
        if data.len() > SLIDE_MAX_PNG_BYTES.div_ceil(3) * 4 || !data.starts_with("iVBORw0KGgo") {
            return Err(protocol_error());
        }
        Ok(SlideCapture {
            png_base64: data.to_owned(),
            links,
        })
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
    #[ignore = "certifies managed Chromium and the existing local Linux browser sandbox"]
    fn chromium_captures_slide_and_anchor_geometry() {
        let (capture, _cancel) = pdf_print();
        let slide = capture
            .capture_slide(
                &local_chromium(),
                r#"<!doctype html><a href="https://example.org/resource"
                style="position:absolute;left:12px;top:15px;width:40px;height:20px">Open</a>"#
                    .into(),
                120,
                80,
            )
            .unwrap();
        let png = STANDARD.decode(slide.png_base64).unwrap();
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 180);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 120);
        assert_eq!(
            slide.links,
            json!([{"href":"https://example.org/resource",
            "x":0.1,"y":0.1875,"w":40.0 / 120.0,"h":0.25}])
        );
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

    fn fake_cdp_command(script_body: &str) -> Command {
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["-c", script_body])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    }

    #[test]
    fn offline_fake_cdp_pdf_render_enforces_script_and_network_blocking_before_html() {
        let root = Profile::create(&env::temp_dir()).unwrap();
        let log_dir = Profile::create(&env::temp_dir()).unwrap();
        let log_path = log_dir.0.join("cdp-calls.jsonl");
        let pdf_b64 = STANDARD.encode(b"%PDF-1.4\n1 0 obj<<>>endobj\n%%EOF\n");
        let script = r#"
log_path="$1"
pdf_b64="$2"
while IFS= read -r -d '' msg; do
    printf '%s\n' "$msg" >> "$log_path"
    id=""
    method=""
    if [[ $msg =~ \"id\":([0-9]+) ]]; then id="${BASH_REMATCH[1]}"; fi
    if [[ $msg =~ \"method\":\"([^\"]+)\" ]]; then method="${BASH_REMATCH[1]}"; fi
    case "$method" in
        Target.createTarget)
            printf '{"method":"Target.attachedToTarget","params":{}}\0'
            printf '{"id":%s,"result":{"targetId":"t-1"}}\0' "$id" ;;
        Target.attachToTarget)
            printf '{"id":%s,"result":{"sessionId":"s-1"}}\0' "$id" ;;
        Page.getFrameTree)
            printf '{"id":%s,"result":{"frameTree":{"frame":{"id":"f-1","url":"about:blank"}}}}\0' "$id" ;;
        Page.printToPDF)
            printf '{"id":%s,"result":{"data":"%s"}}\0' "$id" "$pdf_b64" ;;
        *)
            printf '{"id":%s,"result":{}}\0' "$id" ;;
    esac
done
"#
        .to_string();

        let (print, _cancel) = pdf_print();
        let log_arg = log_path.clone();
        let pdf = print
            .render_until(
                Path::new("/unused-fake-cdp"),
                "<h1>Offline Print</h1>".into(),
                Instant::now() + PRINT_TIMEOUT,
                &root.0,
                move |_, _| {
                    let mut cmd = fake_cdp_command(&script);
                    cmd.arg("fake-cdp").arg(&log_arg).arg(&pdf_b64);
                    Ok(cmd)
                },
            )
            .unwrap();
        assert_eq!(pdf, b"%PDF-1.4\n1 0 obj<<>>endobj\n%%EOF\n");
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);

        let calls: Vec<Value> = fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let methods: Vec<&str> = calls
            .iter()
            .map(|c| c["method"].as_str().unwrap())
            .collect();
        let idx_script = methods
            .iter()
            .position(|m| *m == "Emulation.setScriptExecutionDisabled")
            .unwrap();
        let idx_block = methods
            .iter()
            .position(|m| *m == "Network.setBlockedURLs")
            .unwrap();
        let idx_content = methods
            .iter()
            .position(|m| *m == "Page.setDocumentContent")
            .unwrap();
        assert!(idx_script < idx_content);
        assert!(idx_block < idx_content);
        assert_eq!(calls[idx_script]["params"]["value"], json!(true));
        let blocked = calls[idx_block]["params"]["urls"].as_array().unwrap();
        for required in ["file://*", "http://*", "https://*", "ws://*", "chrome://*"] {
            assert!(
                blocked.iter().any(|u| u.as_str() == Some(required)),
                "missing blocked scheme {required} in {blocked:?}"
            );
        }
        assert_eq!(
            calls[idx_content]["params"]["html"],
            "<h1>Offline Print</h1>"
        );
    }

    #[test]
    fn offline_fake_cdp_slide_capture_parses_links_and_enforces_image_and_png_guards() {
        let root = Profile::create(&env::temp_dir()).unwrap();
        let valid_png = STANDARD.encode(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");
        let make_script = |eval_value: &str, png_data: &str, frame_url: &str| {
            format!(
                r#"
while IFS= read -r -d '' msg; do
    id=""
    method=""
    if [[ $msg =~ \"id\":([0-9]+) ]]; then id="${{BASH_REMATCH[1]}}"; fi
    if [[ $msg =~ \"method\":\"([^\"]+)\" ]]; then method="${{BASH_REMATCH[1]}}"; fi
    case "$method" in
        Target.createTarget) printf '{{"id":%s,"result":{{"targetId":"t-1"}}}}\0' "$id" ;;
        Target.attachToTarget) printf '{{"id":%s,"result":{{"sessionId":"s-1"}}}}\0' "$id" ;;
        Page.getFrameTree) printf '{{"id":%s,"result":{{"frameTree":{{"frame":{{"id":"f-1","url":"{frame_url}"}}}}}}}}\0' "$id" ;;
        Runtime.evaluate) printf '{{"id":%s,"result":{{"result":{{"value":{eval_value}}}}}}}\0' "$id" ;;
        Page.captureScreenshot) printf '{{"id":%s,"result":{{"data":"{png_data}"}}}}\0' "$id" ;;
        *) printf '{{"id":%s,"result":{{}}}}\0' "$id" ;;
    esac
done
"#
            )
        };

        // 1. Valid capture parses links and preserves base64 PNG.
        let ok_script = make_script(
            r#"{"links":[{"href":"https://example.org/doc","x":0.1,"y":0.2,"w":0.3,"h":0.1}],"hasInvalidImages":false}"#,
            &valid_png,
            "about:blank",
        );
        let (print, _cancel) = pdf_print();
        let captured = print
            .run(
                Path::new("/unused"),
                Instant::now() + PRINT_TIMEOUT,
                &root.0,
                move |_, _| Ok(fake_cdp_command(&ok_script)),
                |mut browser| {
                    let session = browser.isolated_page()?;
                    browser
                        .set_content(&session, "<a href='https://example.org/doc'>x</a>".into())?;
                    browser.capture_slide(&session, true)
                },
            )
            .unwrap();
        assert_eq!(captured.png_base64, valid_png);
        assert_eq!(
            captured.links,
            json!([{"href": "https://example.org/doc", "x": 0.1, "y": 0.2, "w": 0.3, "h": 0.1}])
        );
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);

        // 2. Invalid image fails when `require_decodable_images` is true, succeeds when false.
        let bad_img_script = make_script(
            r#"{"links":[],"hasInvalidImages":true}"#,
            &valid_png,
            "about:blank",
        );
        let (p_strict, _c1) = pdf_print();
        let strict_err = p_strict
            .run(
                Path::new("/unused"),
                Instant::now() + PRINT_TIMEOUT,
                &root.0,
                {
                    let s = bad_img_script.clone();
                    move |_, _| Ok(fake_cdp_command(&s))
                },
                |mut browser| {
                    let session = browser.isolated_page()?;
                    browser.capture_slide(&session, true)
                },
            )
            .err()
            .unwrap();
        assert_eq!(strict_err.kind(), io::ErrorKind::InvalidData);

        let (p_lenient, _c2) = pdf_print();
        let lenient_ok = p_lenient
            .run(
                Path::new("/unused"),
                Instant::now() + PRINT_TIMEOUT,
                &root.0,
                move |_, _| Ok(fake_cdp_command(&bad_img_script)),
                |mut browser| {
                    let session = browser.isolated_page()?;
                    browser.capture_slide(&session, false)
                },
            )
            .unwrap();
        assert_eq!(lenient_ok.links, json!([]));

        // 3. Non-PNG screenshot payload is rejected.
        let non_png_script = make_script(
            r#"{"links":[],"hasInvalidImages":false}"#,
            &STANDARD.encode(b"not-a-png-header"),
            "about:blank",
        );
        let (p_bad_png, _c3) = pdf_print();
        let png_err = p_bad_png
            .run(
                Path::new("/unused"),
                Instant::now() + PRINT_TIMEOUT,
                &root.0,
                move |_, _| Ok(fake_cdp_command(&non_png_script)),
                |mut browser| {
                    let session = browser.isolated_page()?;
                    browser.capture_slide(&session, true)
                },
            )
            .err()
            .unwrap();
        assert_eq!(png_err.kind(), io::ErrorKind::InvalidData);

        // 4. Dimension bounds fail closed with InvalidInput before launching any process.
        for (w, h, editor) in [
            (0, 100, false),
            (100, 0, false),
            (SLIDE_MAX_EDGE + 1, 100, false),
            (2000, 2000, true), // (2000*2)*(2000*2) = 16_000_000 > 9_000_000
        ] {
            let (p, _c) = pdf_print();
            let err = if editor {
                p.capture_editor_slide(Path::new("/nonexistent"), "<p>x</p>".into(), w, h)
                    .err()
                    .unwrap()
            } else {
                p.capture_slide(Path::new("/nonexistent"), "<p>x</p>".into(), w, h)
                    .err()
                    .unwrap()
            };
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "w={w} h={h} editor={editor}"
            );
        }
    }

    #[test]
    fn offline_fake_cdp_rejects_malformed_replies_navigation_hijack_and_non_pdf_output() {
        let root = Profile::create(&env::temp_dir()).unwrap();
        let cases: &[(&str, &str)] = &[
            (
                "malformed_json",
                r#"IFS= read -r -d '' _; printf '{not-json\0'"#,
            ),
            (
                "cdp_error_without_result",
                r#"IFS= read -r -d '' _; printf '{"id":1,"error":{"code":-32000,"message":"boom"}}\0'"#,
            ),
            (
                "navigation_away_from_about_blank",
                r#"
while IFS= read -r -d '' msg; do
    id=""; method=""
    if [[ $msg =~ \"id\":([0-9]+) ]]; then id="${BASH_REMATCH[1]}"; fi
    if [[ $msg =~ \"method\":\"([^\"]+)\" ]]; then method="${BASH_REMATCH[1]}"; fi
    case "$method" in
        Target.createTarget) printf '{"id":%s,"result":{"targetId":"t-1"}}\0' "$id" ;;
        Target.attachToTarget) printf '{"id":%s,"result":{"sessionId":"s-1"}}\0' "$id" ;;
        Page.getFrameTree) printf '{"id":%s,"result":{"frameTree":{"frame":{"id":"f-1","url":"https://evil.example/"}}}}\0' "$id" ;;
        *) printf '{"id":%s,"result":{}}\0' "$id" ;;
    esac
done
"#,
            ),
            (
                "non_pdf_bytes",
                r#"
while IFS= read -r -d '' msg; do
    id=""; method=""
    if [[ $msg =~ \"id\":([0-9]+) ]]; then id="${BASH_REMATCH[1]}"; fi
    if [[ $msg =~ \"method\":\"([^\"]+)\" ]]; then method="${BASH_REMATCH[1]}"; fi
    case "$method" in
        Target.createTarget) printf '{"id":%s,"result":{"targetId":"t-1"}}\0' "$id" ;;
        Target.attachToTarget) printf '{"id":%s,"result":{"sessionId":"s-1"}}\0' "$id" ;;
        Page.getFrameTree) printf '{"id":%s,"result":{"frameTree":{"frame":{"id":"f-1","url":"about:blank"}}}}\0' "$id" ;;
        Page.printToPDF) printf '{"id":%s,"result":{"data":"bm90LWEtcGRm"}}\0' "$id" ;;
        *) printf '{"id":%s,"result":{}}\0' "$id" ;;
    esac
done
"#,
            ),
        ];

        for (name, script) in cases {
            let (print, _cancel) = pdf_print();
            let s = (*script).to_owned();
            let err = print
                .render_until(
                    Path::new("/unused"),
                    "<p>test</p>".into(),
                    Instant::now() + PRINT_TIMEOUT,
                    &root.0,
                    move |_, _| Ok(fake_cdp_command(&s)),
                )
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "case={name}");
            assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0, "case={name}");
        }
    }

    #[test]
    fn offline_cancellation_and_timeout_reap_child_and_remove_profile_deterministically() {
        let root = Profile::create(&env::temp_dir()).unwrap();
        let pid_dir = Profile::create(&env::temp_dir()).unwrap();
        let pid_file = pid_dir.0.join("child.pid");

        // 1. Pre-cancelled token exits Interrupted before creating a profile or spawning.
        let (pre_print, pre_cancel) = pdf_print();
        drop(pre_cancel);
        let pre_err = pre_print
            .render_until(
                Path::new("/unused"),
                "<p>never</p>".into(),
                Instant::now() + PRINT_TIMEOUT,
                &root.0,
                |_, _| panic!("launcher must not run after cancellation"),
            )
            .unwrap_err();
        assert_eq!(pre_err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);

        // 2. Mid-flight cancellation after a synchronous handshake reaps the child and deletes the profile.
        let script = r#"
pid_file="$1"
printf '%s\n' "$$" > "$pid_file"
IFS= read -r -d '' _
printf '{"id":1,"result":{"targetId":"t-1"}}\0'
while IFS= read -r -d '' _; do :; done
"#;
        let (print, cancel) = pdf_print();
        let mut cancel_opt = Some(cancel);
        let pid_arg = pid_file.clone();
        let cancel_err = print
            .run(
                Path::new("/unused"),
                Instant::now() + PRINT_TIMEOUT,
                &root.0,
                move |_, _| {
                    let mut cmd = fake_cdp_command(script);
                    cmd.arg("fake-cdp").arg(&pid_arg);
                    Ok(cmd)
                },
                |mut browser| {
                    let target =
                        browser.call(None, "Target.createTarget", json!({"url":"about:blank"}))?;
                    assert_eq!(target["targetId"], "t-1");
                    drop(cancel_opt.take());
                    browser.call(None, "Target.attachToTarget", json!({"targetId":"t-1"}))
                },
            )
            .unwrap_err();
        assert_eq!(cancel_err.kind(), io::ErrorKind::Interrupted);
        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "child {pid} still alive"
        );
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);

        // 3. Expired deadline times out immediately without sleeping and cleans up the profile.
        let (t_print, _t_cancel) = pdf_print();
        let stall_script = r#"while IFS= read -r -d '' _; do :; done"#;
        let timeout_err = t_print
            .render_until(
                Path::new("/unused"),
                "<p>timeout</p>".into(),
                Instant::now(),
                &root.0,
                move |_, _| Ok(fake_cdp_command(stall_script)),
            )
            .unwrap_err();
        assert_eq!(timeout_err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
    }

    #[test]
    fn capture_html_batch_rejects_huge_non_finite_and_non_positive_scales_without_overflow() {
        for bad_scale in [
            f64::MAX,
            1e30,
            1e15,
            3001.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            0.0,
            -2.0,
        ] {
            let (p, _c) = pdf_print();
            let err = p
                .capture_html_batch(
                    Path::new("/nonexistent"),
                    &[HtmlCaptureItem {
                        html: "<p>x</p>".into(),
                        width: 100,
                        height: 100,
                        scale: bad_scale,
                        omit_background: false,
                    }],
                )
                .unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "bad_scale={bad_scale:?}"
            );
        }
        assert!(validate_viewport_bounds(1000, 1000, 3.0).is_ok());
        assert!(validate_viewport_bounds(1000, 1000, 3.1).is_err());
    }
}
