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
        if &compiler::artifact_metadata(&path)? != row {
            return Err(Fault::build(
                "artifact_changed",
                "Paper artifact changed before transfer",
            ));
        }
        let bytes = std::fs::read(&path)?;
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
        if aux.symlink_metadata().is_ok_and(|m| m.is_file()) {
            let bytes = std::fs::read(aux)?;
            for line in String::from_utf8_lossy(&bytes)
                .lines()
                .filter(|line| line.starts_with(r"\newlabel{"))
            {
                aux_labels.push_str(line);
                aux_labels.push('\n');
            }
        }
    }
    Ok(ExplicitBuildResult {
        receipt: Value::Object(build.receipt),
        artifacts,
        aux_labels,
    })
}
