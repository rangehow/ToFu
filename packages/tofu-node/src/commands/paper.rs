//! Device paper builds (`paper_resolve`, `paper_build`, `paper_build_cancel`):
//! the port of `packages/tofu-node/src` and the device side of
//! `packages/tofu-paper/src/builds` it uses.
//!
//! Commands resolve this node's declared share roots again (`project::resolve`);
//! no Home path is accepted. The frozen snapshot, latexmk policy, SyncTeX and
//! bounded bundle live in `tofu_paper::build_runner`, shared with the host executor;
//! desktop builds install the node's process supervisor there so cancellation
//! still retires the whole process tree.

use crate::util::Stop;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use tofu_paper::build_runner::{
    bundle, check_cancelled, compiler, contract, relative_posix, sources, synctex, Cancel, Emit,
    Fault, Outcome, Supervisor, TemporaryDirectory,
};

struct NodeSupervisor;

impl Supervisor for NodeSupervisor {
    fn spawn(
        &self,
        argv: &[String],
        cwd: &Path,
        envs: &[(String, String)],
    ) -> std::io::Result<std::process::Child> {
        crate::commands::exec::spawn_supervised_argv(argv, cwd, envs)
    }

    fn read(&self, pipe: ChildStdout, sink: &mut dyn FnMut(usize, &[u8])) -> Option<Value> {
        crate::commands::exec::read_supervised(pipe, |index, bytes| sink(index, bytes))
    }
}

fn param_str<'a>(params: &'a Value, key: &str) -> &'a str {
    params.get(key).and_then(Value::as_str).unwrap_or("")
}

fn resolve_document(params: &Value) -> Outcome<Value> {
    contract::validate(params, "PaperDesktopResolveV1")?;
    let (root, candidate) =
        super::project::resolve(params, params.get("path")).map_err(Fault::Project)?;
    let main = sources::resolve_main(&root, &candidate, param_str(params, "main_file"))?;
    let root = sources::canonical(&root).map_err(|_| sources::outside())?;
    let project = match param_str(params, "project_path") {
        "" => main.parent().map(Path::to_path_buf).unwrap_or_default(),
        project_path => sources::contained_path(&root, Path::new(project_path))?,
    };
    if !project.is_dir() {
        return Err(Fault::build(
            "project_root",
            "Choose a paper source directory",
        ));
    }
    let main = sources::contained_path(&project, &main)?;
    let edited = sources::contained_path(&project, &candidate)?;
    let document = json!({
        "schema_version": 1,
        "project_path": relative_posix(&root, &project).unwrap_or_default(),
        "main_file": relative_posix(&project, &main).unwrap_or_default(),
        "edited_file": relative_posix(&project, &edited).unwrap_or_default(),
    });
    contract::validate(&document, "PaperDesktopDocumentV1")?;
    Ok(document)
}

pub fn resolve(params: &Value) -> Value {
    resolve_document(params).unwrap_or_else(|fault| json!({"error": fault.python_text()}))
}

/// paper_build_v1 `x-resource-limits.desktop_connection_seconds`.
pub fn desktop_connection_seconds() -> u64 {
    contract::limit("desktop_connection_seconds")
}

/// Whether the link heard from its Home recently enough to keep building.
pub type Connected = Arc<dyn Fn() -> bool + Send + Sync>;

/// One admitted build's stop condition (`_paper._Cancellation`).
struct Cancellation {
    local: AtomicBool,
    stop: Stop,
    connected: Connected,
}

impl Cancellation {
    fn is_set(&self) -> bool {
        self.local.load(Ordering::SeqCst) || self.stop.is_set() || !(self.connected)()
    }
}

#[derive(Default)]
struct Pending {
    builds: HashMap<String, Arc<Cancellation>>,
    closing: bool,
}

/// Owns the paper builds of one link (admission, cancellation, close).
pub struct PaperBuildWorker {
    stop: Stop,
    connected: Connected,
    temporary_parent: Option<PathBuf>,
    pending: Mutex<Pending>,
    settled: Condvar,
}

impl PaperBuildWorker {
    pub fn new(stop: Stop, connected: Connected) -> Self {
        tofu_paper::build_runner::install_supervisor(Arc::new(NodeSupervisor));
        Self {
            stop,
            connected,
            temporary_parent: None,
            pending: Mutex::new(Pending::default()),
            settled: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Admit a build id before its thread starts; false when stopping or owned.
    pub fn admit(&self, command_id: &str) -> bool {
        let mut pending = self.lock();
        if pending.builds.contains_key(command_id) || pending.closing || self.stop.is_set() {
            return false;
        }
        pending.builds.insert(
            command_id.to_string(),
            Arc::new(Cancellation {
                local: AtomicBool::new(false),
                stop: self.stop.clone(),
                connected: self.connected.clone(),
            }),
        );
        true
    }

    pub fn cancel(&self, command_id: &str) {
        if let Some(control) = self.lock().builds.get(command_id) {
            control.local.store(true, Ordering::SeqCst);
        }
    }

    pub fn release(&self, command_id: &str) {
        self.lock().builds.remove(command_id);
        self.settled.notify_all();
    }

    /// Run one admitted build, streaming its bundle through `emit`; always
    /// releases the id. `Err` is the command's error text.
    pub fn execute(&self, command_id: &str, params: &Value, emit: Emit) -> Result<Value, String> {
        let outcome = self.build(command_id, params, emit);
        self.release(command_id);
        outcome.map_err(|fault| fault.command_error())
    }

    fn build(&self, command_id: &str, params: &Value, emit: Emit) -> Outcome<Value> {
        contract::validate(params, "PaperDesktopBuildV1")?;
        let build_id = param_str(params, "build_id");
        if build_id != command_id {
            return Err(Fault::build(
                "build_identity",
                "Paper command and build identities differ",
            ));
        }
        let control = self
            .lock()
            .builds
            .get(command_id)
            .cloned()
            .ok_or_else(|| Fault::Key(super::project::py_repr(command_id)))?;
        let is_set = move || control.is_set();
        let cancel: Cancel = &is_set;
        check_cancelled(cancel)?;
        let (_, project) =
            super::project::resolve(params, params.get("project_path")).map_err(Fault::Project)?;
        let project = sources::canonical(&project).map_err(|_| sources::outside())?;
        let main = sources::contained_path(&project, Path::new(param_str(params, "main_file")))?;
        let edited =
            sources::contained_path(&project, Path::new(param_str(params, "edited_file")))?;
        let edited = relative_posix(&project, &edited).unwrap_or_default();
        let temporary = TemporaryDirectory::create(self.temporary_parent.as_deref())?;
        let snapshot =
            sources::snapshot_sources(&project, &main, &temporary.path.join("sources"), cancel)?;
        let identity = compiler::Identity {
            owner_user_id: params["owner_user_id"].as_i64().unwrap_or(0),
            document_id: param_str(params, "document_id").into(),
            build_id: build_id.into(),
            engine: params
                .get("engine")
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .into(),
        };
        let build = compiler::compile_snapshot(
            &snapshot,
            &temporary.path.join("build"),
            &identity,
            cancel,
        )?;
        check_cancelled(cancel)?;
        let location = synctex::build_location(
            &build,
            &snapshot,
            &edited,
            params.get("line").and_then(Value::as_i64),
            param_str(params, "needle"),
        )?;
        let send = |stream: &str, data: String| -> Outcome<()> {
            if cancel() {
                return Err(Fault::Runtime(
                    "Desktop transfer cancelled before delivery".into(),
                ));
            }
            emit(stream, data).map_err(|error| {
                if error.contains("exceeds") {
                    Fault::Value(error)
                } else {
                    Fault::Runtime(error)
                }
            })
        };
        bundle::iter_bundle(&build, location, cancel, &send)?;
        send("paper-end", String::new())?;
        Ok(json!({"schema_version": 1, "build_id": build_id}))
    }

    /// Cancel every pending build and wait until they settle.
    pub fn close(&self) {
        let mut pending = self.lock();
        pending.closing = true;
        for control in pending.builds.values() {
            control.local.store(true, Ordering::SeqCst);
        }
        while !pending.builds.is_empty() {
            pending = self
                .settled
                .wait(pending)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}
