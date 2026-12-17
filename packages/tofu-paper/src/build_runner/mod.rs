//! Shared hardened paper compiler for desktop and host builds.
//!
//! The modules were moved from the node's `commands::paper` authority so both
//! `tofu-node` and the server use one snapshot/compile/bundle implementation.
//! Desktop builds install a [`Supervisor`] backed by the node process
//! supervisor; host builds use the direct process-group runner.

pub mod audit;
pub mod bundle;
pub mod compiler;
pub mod contract;
pub mod process;
pub mod pyjson;
pub mod sources;
pub mod synctex;
pub mod toolchain;

#[cfg(test)]
mod tests;

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ChildStdout;
use std::sync::{Arc, OnceLock};

use serde_json::{json, Value};

/// A typed failure, reported as the Python node's `f'{type}: {message}'`.
#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    Build { code: String, message: String },
    Project(String),
    Os(String),
    Runtime(String),
    Value(String),
    Key(String),
}

impl Fault {
    pub fn build(code: &str, message: &str) -> Fault {
        Fault::Build {
            code: code.into(),
            message: message.chars().take(2000).collect(),
        }
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Fault::Build { code, .. } => Some(code),
            _ => None,
        }
    }

    fn parts(&self) -> (&'static str, &str) {
        match self {
            Fault::Build { message, .. } => ("BuildError", message),
            Fault::Project(message) => ("ProjectError", message),
            Fault::Os(message) => ("OSError", message),
            Fault::Runtime(message) => ("RuntimeError", message),
            Fault::Value(message) => ("ValueError", message),
            Fault::Key(message) => ("KeyError", message),
        }
    }

    pub fn python_text(&self) -> String {
        let (kind, message) = self.parts();
        format!("{kind}: {message}")
    }

    pub fn command_error(&self) -> String {
        let (kind, message) = self.parts();
        let message: String = message.chars().take(1000).collect();
        format!("{kind}: {message}")
    }
}

impl From<std::io::Error> for Fault {
    fn from(error: std::io::Error) -> Fault {
        Fault::Os(error.to_string())
    }
}

pub type Outcome<T> = Result<T, Fault>;
pub type Cancel<'a> = &'a (dyn Fn() -> bool + Sync);
pub type Emit<'a> = &'a dyn Fn(&str, String) -> Result<(), String>;

pub fn check_cancelled(cancel: Cancel) -> Outcome<()> {
    if cancel() {
        Err(Fault::build("cancelled", "Paper build cancelled"))
    } else {
        Ok(())
    }
}

pub fn relative_posix(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    })
}

pub fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn open_regular_nofollow_with_meta(
    path: &Path,
) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        std::fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to follow symbolic link",
            ));
        }
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
        std::fs::File::open(path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok((file, meta))
}

/// Open an existing regular file without following a final symlink or blocking
/// on FIFOs/devices.
pub(crate) fn open_regular_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    open_regular_nofollow_with_meta(path).map(|(file, _)| file)
}

fn reject_non_regular_write_target(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to write through symbolic link",
        )),
        Ok(meta) if meta.file_type().is_dir() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to overwrite directory",
        )),
        Ok(meta) if !meta.file_type().is_file() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to overwrite non-regular file",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Atomically write `bytes` to `path` through an owner-only sibling temporary
/// file without following symlinks or overwriting directories/non-regular files.
pub(crate) fn write_atomic_nofollow(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if path.file_name().is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target path must name a file",
        ));
    }
    reject_non_regular_write_target(path)?;
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.as_file_mut().write_all(bytes)?;
    staged.as_file().sync_all()?;
    reject_non_regular_write_target(path)?;
    staged.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Open an existing regular file via [`open_regular_nofollow`] and read at most
/// `max_bytes` without blindly pre-allocating `max_bytes`.
pub(crate) fn read_regular_nofollow_bounded(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    let (file, meta) = open_regular_nofollow_with_meta(path)?;
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if (buf.len() as u64) > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

/// Exclusively create a new owner-only (`0o600`) temporary file without
/// following symlinks.
pub(crate) fn create_private_temp_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(std::io::Error::from)?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// `shutil.which`-style expansion used by the toolchain search.
pub fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Resolve a path without following a final missing component, matching the
/// node's build binding semantics.
pub(crate) fn realpath(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    std::fs::canonicalize(&absolute).unwrap_or(absolute)
}

pub struct TemporaryDirectory {
    pub path: PathBuf,
}

impl TemporaryDirectory {
    pub fn create(parent: Option<&Path>) -> Outcome<Self> {
        let parent = parent
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        let path = parent.join(format!("tofu-paper-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        if std::fs::remove_dir_all(&self.path).is_err() {
            make_writable(&self.path);
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn make_writable(path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            make_writable(&entry.path());
        }
    }
    if !meta.file_type().is_symlink() {
        let mut permissions = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(path, permissions);
    }
}

/// Desktop process supervision supplied by `tofu-node`. When absent, host
/// builds use [`process::run_command`]'s direct process-group runner.
pub trait Supervisor: Send + Sync {
    fn spawn(
        &self,
        argv: &[String],
        cwd: &Path,
        envs: &[(String, String)],
    ) -> std::io::Result<std::process::Child>;
    fn read(&self, pipe: ChildStdout, sink: &mut dyn FnMut(usize, &[u8])) -> Option<Value>;
}

static SUPERVISOR: OnceLock<Arc<dyn Supervisor>> = OnceLock::new();

pub fn install_supervisor(supervisor: Arc<dyn Supervisor>) {
    let _ = SUPERVISOR.set(supervisor);
}

pub(crate) fn supervisor() -> Option<&'static Arc<dyn Supervisor>> {
    SUPERVISOR.get()
}

/// Freeze, compile and stream one project exactly as the desktop worker does.
pub fn build_streaming(
    project_root: &Path,
    main_file: &str,
    edited_file: &str,
    line: Option<i64>,
    needle: &str,
    owner_user_id: i64,
    document_id: &str,
    build_id: &str,
    engine: &str,
    cancel: Cancel,
    emit: Emit,
) -> Result<Value, String> {
    let fault = |fault: Fault| fault.python_text();
    let project = sources::canonical(project_root).map_err(|error| error.to_string())?;
    let main = sources::contained_path(&project, Path::new(main_file)).map_err(fault)?;
    let edited = sources::contained_path(&project, Path::new(edited_file)).map_err(fault)?;
    let edited = relative_posix(&project, &edited).unwrap_or_default();
    let temporary = TemporaryDirectory::create(None).map_err(fault)?;
    let snapshot =
        sources::snapshot_sources(&project, &main, &temporary.path.join("sources"), cancel)
            .map_err(fault)?;
    let identity = compiler::Identity {
        owner_user_id,
        document_id: document_id.to_owned(),
        build_id: build_id.to_owned(),
        engine: engine.to_owned(),
    };
    let build =
        compiler::compile_snapshot(&snapshot, &temporary.path.join("build"), &identity, cancel)
            .map_err(fault)?;
    let location =
        synctex::build_location(&build, &snapshot, &edited, line, needle).map_err(fault)?;
    let send = |stream: &str, data: String| -> Outcome<()> {
        emit(stream, data).map_err(|error| {
            if error.contains("exceeds") {
                Fault::Value(error)
            } else {
                Fault::Runtime(error)
            }
        })
    };
    bundle::iter_bundle(&build, location, cancel, &send).map_err(fault)?;
    send("paper-end", String::new()).map_err(fault)?;
    Ok(json!({"schema_version": 1, "build_id": build_id}))
}

/// One explicit-root build with verified artifact bytes.
pub struct ExplicitBuildResult {
    pub receipt: Value,
    pub artifacts: Vec<(String, Vec<u8>)>,
    /// In-process pagination diagnostics, never a transferable build artifact.
    pub aux_labels: String,
}

fn read_verified_artifact(path: &Path, row: &Value) -> Outcome<Vec<u8>> {
    let mut file = compiler::open_artifact_nofollow(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Err(Fault::build(
            "output_path",
            "Paper artifact must be a nonempty regular file",
        ));
    }
    if &compiler::artifact_metadata_from_bytes(path, &bytes) != row {
        return Err(Fault::build(
            "artifact_changed",
            "Paper artifact changed before transfer",
        ));
    }
    Ok(bytes)
}

fn read_aux_labels(aux: &Path) -> Outcome<String> {
    let mut file = match open_regular_nofollow(aux) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(err) => return Err(err.into()),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut aux_labels = String::new();
    for line in String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|line| line.starts_with(r"\newlabel{"))
    {
        aux_labels.push_str(line);
        aux_labels.push('\n');
    }
    Ok(aux_labels)
}

pub fn build_project_explicit(
    project_root: &Path,
    main_file: &str,
    owner_user_id: i64,
    document_id: &str,
    build_id: &str,
    engine: &str,
    cancel: Cancel,
) -> Outcome<ExplicitBuildResult> {
    check_cancelled(cancel)?;
    let project = sources::canonical(project_root)?;
    let main = sources::contained_path(&project, Path::new(main_file))?;
    let temporary = TemporaryDirectory::create(None)?;
    let snapshot =
        sources::snapshot_sources(&project, &main, &temporary.path.join("sources"), cancel)?;
    let identity = compiler::Identity {
        owner_user_id,
        document_id: document_id.to_owned(),
        build_id: build_id.to_owned(),
        engine: engine.to_owned(),
    };
    let build =
        compiler::compile_snapshot(&snapshot, &temporary.path.join("build"), &identity, cancel)?;
    check_cancelled(cancel)?;
    let mut artifacts = Vec::new();
    for row in build
        .receipt
        .get("artifacts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        check_cancelled(cancel)?;
        let name = row["name"].as_str().unwrap_or("");
        let path = build.directory.join(name);
        let bytes = read_verified_artifact(&path, row)?;
        artifacts.push((name.to_owned(), bytes));
    }
    let mut aux_labels = String::new();
    if build.receipt["status"] == "success" {
        let name = Path::new(&snapshot.main_file)
            .file_name()
            .ok_or_else(|| Fault::build("main_file", "Missing main file"))?;
        let aux = build
            .directory
            .join("output")
            .join(name)
            .with_extension("aux");
        aux_labels = read_aux_labels(&aux)?;
    }
    Ok(ExplicitBuildResult {
        receipt: Value::Object(build.receipt),
        artifacts,
        aux_labels,
    })
}

#[cfg(test)]
mod nofollow_tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn read_regular_nofollow_bounded_enforces_exact_and_sparse_limits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = dir.path().join("empty");
        std::fs::write(&empty, b"").expect("write empty");
        assert_eq!(
            read_regular_nofollow_bounded(&empty, 0).expect("empty"),
            b""
        );

        let exact = dir.path().join("exact");
        std::fs::write(&exact, b"abcd").expect("write exact");
        assert_eq!(
            read_regular_nofollow_bounded(&exact, 4).expect("exact limit"),
            b"abcd"
        );
        let over = read_regular_nofollow_bounded(&exact, 3).expect_err("limit + 1");
        assert_eq!(over.kind(), ErrorKind::InvalidData);
        assert!(over.raw_os_error().is_none());

        let sparse = dir.path().join("sparse");
        let file = std::fs::File::create(&sparse).expect("create sparse");
        file.set_len(64 * 1024 * 1024).expect("set_len");
        let sparse_err = read_regular_nofollow_bounded(&sparse, 1024).expect_err("sparse");
        assert_eq!(sparse_err.kind(), ErrorKind::InvalidData);

        let dir_err = open_regular_nofollow(dir.path()).expect_err("directory");
        assert_eq!(dir_err.kind(), ErrorKind::InvalidInput);
        assert!(dir_err.raw_os_error().is_none());

        let missing_err = open_regular_nofollow(&dir.path().join("missing")).expect_err("missing");
        assert_eq!(missing_err.kind(), ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn open_and_create_private_temp_file_reject_symlinks_and_fifo() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real.txt");
        std::fs::write(&real, b"keep").expect("write real");

        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        assert!(open_regular_nofollow(&link).is_err());

        let dangling = dir.path().join("dangling.txt");
        std::os::unix::fs::symlink(dir.path().join("nope"), &dangling).expect("dangling");
        assert!(open_regular_nofollow(&dangling).is_err());

        let fifo = dir.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let fifo_err = open_regular_nofollow(&fifo).expect_err("fifo");
        assert_eq!(fifo_err.kind(), ErrorKind::InvalidInput);
        assert!(fifo_err.raw_os_error().is_none());

        // create_private_temp_file sets mode 0o600 and refuses existing file / symlinks.
        let tmp = dir.path().join("private.tmp");
        let mut f = create_private_temp_file(&tmp).expect("create private");
        f.write_all(b"secret").expect("write");
        drop(f);
        let mode = std::fs::metadata(&tmp).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        assert_eq!(
            create_private_temp_file(&tmp).expect_err("existing").kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(
            create_private_temp_file(&link).expect_err("symlink").kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(
            create_private_temp_file(&dangling)
                .expect_err("dangling symlink")
                .kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&real).expect("read real"), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn read_verified_artifact_and_aux_labels_reject_symlink_and_fifo() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // Regular artifact larger than source_view_bytes is read completely (no arbitrary cap).
        let large_len = contract::limit("source_view_bytes") as usize + 64;
        let large_bytes = vec![b'P'; large_len];
        let pdf = root.join("document.pdf");
        std::fs::write(&pdf, &large_bytes).expect("write pdf");
        let row = compiler::artifact_metadata(&pdf).expect("artifact_metadata");
        assert_eq!(
            read_verified_artifact(&pdf, &row).expect("read pdf"),
            large_bytes
        );

        let mut wrong_row = row.clone();
        wrong_row["sha256"] = json!("0".repeat(64));
        assert_eq!(
            read_verified_artifact(&pdf, &wrong_row)
                .expect_err("mismatch")
                .code(),
            Some("artifact_changed")
        );

        let empty = root.join("empty.pdf");
        std::fs::write(&empty, b"").expect("write empty");
        assert_eq!(
            read_verified_artifact(&empty, &row)
                .expect_err("empty")
                .code(),
            Some("output_path")
        );

        let pdf_link = root.join("link.pdf");
        std::os::unix::fs::symlink(&pdf, &pdf_link).expect("symlink pdf");
        assert_eq!(
            read_verified_artifact(&pdf_link, &row)
                .expect_err("symlink pdf")
                .code(),
            Some("output_path")
        );

        let dangling = root.join("dangling.pdf");
        std::os::unix::fs::symlink(root.join("nope.pdf"), &dangling).expect("dangling");
        assert_eq!(
            read_verified_artifact(&dangling, &row)
                .expect_err("dangling pdf")
                .code(),
            Some("output_path")
        );

        let fifo = root.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let row_clone = row.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_verified_artifact(&fifo_clone, &row_clone));
        });
        let fifo_pdf_err = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res.expect_err("fifo pdf"),
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("read_verified_artifact blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert_eq!(fifo_pdf_err.code(), Some("output_path"));

        // Regular .aux larger than source_view_bytes is read completely (no arbitrary cap).
        let aux = root.join("main.aux");
        let mut aux_body = format!("{}\n", "%".repeat(large_len));
        aux_body.push_str(r"\newlabel{sec:a}{{1}{1}}");
        aux_body.push('\n');
        aux_body.push_str(r"\@writefile{toc}{ignored}");
        aux_body.push('\n');
        aux_body.push_str(r"\newlabel{sec:b}{{2}{3}}");
        aux_body.push('\n');
        std::fs::write(&aux, &aux_body).expect("write aux");
        assert_eq!(
            read_aux_labels(&aux).expect("read aux"),
            "\\newlabel{sec:a}{{1}{1}}\n\\newlabel{sec:b}{{2}{3}}\n"
        );
        assert_eq!(
            read_aux_labels(&root.join("missing.aux")).expect("missing aux"),
            ""
        );

        let aux_link = root.join("link.aux");
        std::os::unix::fs::symlink(&aux, &aux_link).expect("symlink aux");
        assert!(
            read_aux_labels(&aux_link).is_err(),
            "symlink .aux must be refused"
        );
        let aux_dangling = root.join("dangling.aux");
        std::os::unix::fs::symlink(root.join("nope.aux"), &aux_dangling).expect("dangling aux");
        assert!(
            read_aux_labels(&aux_dangling).is_err(),
            "dangling symlink .aux must be refused"
        );

        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_aux_labels(&fifo_clone));
        });
        let fifo_aux = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res,
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("read_aux_labels blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert!(fifo_aux.is_err(), "FIFO .aux must be refused");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_nofollow_refuses_symlinks_dirs_fifos_and_leaves_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // Reject paths without a file name and missing parents.
        assert_eq!(
            write_atomic_nofollow(Path::new(""), b"x")
                .expect_err("empty path")
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            write_atomic_nofollow(Path::new("/"), b"x")
                .expect_err("root path")
                .kind(),
            ErrorKind::InvalidInput
        );
        let missing_parent = root.join("no-such-dir").join("receipt.json");
        assert_eq!(
            write_atomic_nofollow(&missing_parent, b"{}")
                .expect_err("missing parent")
                .kind(),
            ErrorKind::NotFound
        );
        assert!(!missing_parent.exists());

        // Write and atomically replace a regular file; mode stays 0o600 with no temp residue.
        let ok_dir = root.join("ok");
        std::fs::create_dir(&ok_dir).expect("mkdir ok");
        let target = ok_dir.join("receipt.json");
        write_atomic_nofollow(&target, b"first").expect("initial write");
        assert_eq!(std::fs::read(&target).expect("read first"), b"first");
        let mode = std::fs::symlink_metadata(&target)
            .expect("lstat target")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        write_atomic_nofollow(&target, b"second").expect("replace write");
        assert_eq!(std::fs::read(&target).expect("read second"), b"second");
        let ok_entries: Vec<_> = std::fs::read_dir(&ok_dir)
            .expect("read_dir ok")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(ok_entries, vec!["receipt.json"]);

        // Refuse symlink, dangling symlink, directory, and FIFO without touching targets or leaving temp files.
        let victim = root.join("victim.json");
        std::fs::write(&victim, b"untouched").expect("write victim");
        let missing_victim = root.join("never.json");

        let ref_dir = root.join("refuse");
        std::fs::create_dir(&ref_dir).expect("mkdir refuse");
        let link = ref_dir.join("receipt.json");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");
        let dangling = ref_dir.join("sources.json");
        std::os::unix::fs::symlink(&missing_victim, &dangling).expect("dangling");
        let subdir = ref_dir.join("fonts.conf");
        std::fs::create_dir(&subdir).expect("mkdir subdir");
        let fifo = ref_dir.join("pipe.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");

        for bad in [&link, &dangling, &subdir, &fifo] {
            let err = write_atomic_nofollow(bad, b"overwrite").expect_err("must refuse");
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "bad path {bad:?}");
        }
        assert_eq!(std::fs::read(&victim).expect("read victim"), b"untouched");
        assert!(!missing_victim.exists());
        assert!(std::fs::symlink_metadata(&link)
            .expect("lstat link")
            .file_type()
            .is_symlink());
        assert!(std::fs::symlink_metadata(&dangling)
            .expect("lstat dangling")
            .file_type()
            .is_symlink());
        assert!(subdir.is_dir());
        let mut ref_entries: Vec<String> = std::fs::read_dir(&ref_dir)
            .expect("read_dir refuse")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        ref_entries.sort();
        assert_eq!(
            ref_entries,
            vec!["fonts.conf", "pipe.json", "receipt.json", "sources.json"]
        );
    }
}
