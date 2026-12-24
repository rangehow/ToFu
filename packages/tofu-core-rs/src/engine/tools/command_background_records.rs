//! Restart-surviving source records for explicit local background commands.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, UNIX_EPOCH};

use crate::engine::resident::{ActiveTurnRegistry, RecoveredBackgroundObservation};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::{read_regular_nofollow_bounded, replace_json_atomically};
use tofu_process_identity::checkpoint_writer;
use tofu_storage_client::{StorageBackend, StorageV2Client};
use tofu_tasks::background::{is_background_command_id, shlex_quote, wrap_for_record};

const FORMAT: &str = "tofu.native-background/v1";
const RECORD: &str = "record.json";
const WAKE_READY: &str = "wake_ready.json";
const STOP_READY: &str = "stop_ready";
const STOP_REQUESTED: &str = "stop_requested";
const STOP_SUPPRESS_WAKE: &str = "stop_suppressed";

fn is_false(value: &bool) -> bool {
    !value
}

fn records_root(data_root: &Path) -> PathBuf {
    data_root.join("background_commands")
}

fn private_directory(path: &Path, recursive: bool) -> io::Result<()> {
    DirBuilder::new()
        .mode(0o700)
        .recursive(recursive)
        .create(path)
}

fn backend_label(storage: &StorageV2Client) -> &'static str {
    match storage.backend() {
        StorageBackend::TofuDb => "tofudb",
        StorageBackend::Sqlite => "sqlite",
        StorageBackend::Postgres => "postgres",
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Source {
    format: String,
    backend: String,
    owner_user_id: u64,
    tenant_id: Option<u64>,
    command_id: String,
    conversation: String,
    command: String,
    started_at_ms: u64,
    launcher: Value,
    child: Value,
    #[serde(default)]
    stop_protocol: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pipe_capture: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wake_attempt: Option<String>,
}

pub(super) struct Record {
    path: PathBuf,
    source: Source,
    armed: bool,
}

impl Record {
    pub(super) fn dir(&self) -> &Path {
        &self.path
    }

    pub(super) fn supervisor_identity(&self) -> &Value {
        &self.source.child
    }

    pub(super) fn started_at_ms(&self) -> u64 {
        self.source.started_at_ms
    }

    pub(super) fn create(
        data_root: &Path,
        storage: &StorageV2Client,
        conversation: &str,
        command_id: &str,
        command: &str,
        wake_attempt: Option<&str>,
    ) -> io::Result<Self> {
        let launcher = checkpoint_writer::capture()
            .ok_or_else(|| io::Error::other("cannot identify the background command launcher"))?;
        let root = records_root(&fs::canonicalize(data_root)?);
        private_directory(&root, true)?;
        let path = root.join(command_id);
        private_directory(&path, false)?;
        Ok(Self {
            path,
            armed: false,
            source: Source {
                format: FORMAT.into(),
                backend: backend_label(storage).into(),
                owner_user_id: storage.owner_id(),
                tenant_id: storage.tenant_id(),
                command_id: command_id.into(),
                conversation: conversation.into(),
                command: command.into(),
                started_at_ms: crate::engine::resident::now_unix_ms(),
                launcher,
                child: Value::Null,
                stop_protocol: true,
                pipe_capture: false,
                wake_attempt: wake_attempt.map(str::to_owned),
            },
        })
    }

    pub(super) fn shell(&self) -> io::Result<String> {
        let path_text = |name| {
            self.path
                .join(name)
                .into_os_string()
                .into_string()
                .map_err(|_| io::Error::other("background command record path is not UTF-8"))
        };
        let temporary_exit = path_text(".exit_code")?;
        let exit = path_text("exit_code")?;
        let execution = format!("exec /bin/sh -c {}", shlex_quote(&self.source.command));
        let wrapped = wrap_for_record(
            &execution,
            &path_text("stdout.log")?,
            &path_text("stderr.log")?,
            &temporary_exit,
        );
        // The parent writes the byte only after recording this exact child identity.
        // EOF before that bar prevents the user's command from entering at all.
        let temporary_exit = shlex_quote(&temporary_exit);
        let exit = shlex_quote(&exit);
        let ready = shlex_quote(&path_text(STOP_READY)?);
        let requested = shlex_quote(&path_text(STOP_REQUESTED)?);
        let grace = super::command::REAP_GRACE_MS as f64 / 1000.0;
        // The supervisor itself anchors its process group throughout escalation.
        // The resident sends USR1 only through the verified supervisor's pidfd.
        Ok(format!(
            "IFS= read -r tofu_launch || exit 125\nunset tofu_launch\nexec </dev/null\n\
             tofu_stop() {{\n  trap '' TERM USR1\n  : > {requested}\n  kill -s TERM 0\n  /bin/sleep {grace}\n  kill -s KILL 0\n}}\n\
             trap tofu_stop USR1\n( {wrapped} && /bin/mv {temporary_exit} {exit} ) &\n\
             tofu_child=$!\n: > {ready}\nwait \"$tofu_child\"\ntofu_result=$?\ntrap '' USR1\nexit \"$tofu_result\"",
        ))
    }

    pub(super) fn arm(&mut self, pid: u32) -> io::Result<()> {
        let group = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
        if group <= 1
            || unsafe { libc::getsid(group) } != group
            || unsafe { libc::getpgid(group) } != group
        {
            return Err(io::Error::other(
                "the background supervisor has no private process group",
            ));
        }
        self.source.child = checkpoint_writer::capture_pid(pid)
            .ok_or_else(|| io::Error::other("cannot identify the background command child"))?;
        replace_json_atomically(&self.path.join(RECORD), &self.source)?;
        File::open(&self.path)?.sync_all()?;
        File::open(self.path.parent().expect("record root"))?.sync_all()?;
        self.armed = true;
        Ok(())
    }

    pub(super) fn prepare_handoff(&mut self, pid: u32) -> io::Result<()> {
        self.source.stop_protocol = false;
        self.source.pipe_capture = true;
        self.arm(pid)?;
        // A timed-out or cancelled foreground handoff still owns the child.
        // The caller explicitly accepts this record at the actual transfer.
        self.armed = false;
        Ok(())
    }

    pub(super) fn accept_handoff(&mut self) {
        self.armed = true;
    }

    pub(super) fn captures_handoff(&self) -> bool {
        self.source.pipe_capture
    }

    pub(super) fn stage_handoff_result(
        &self,
        storage: &StorageV2Client,
        outcome: &super::command::CommandOutcome,
    ) -> io::Result<()> {
        let payload = super::command_background::receipt_payload(
            storage.owner_id(),
            &self.source.conversation,
            &self.source.command_id,
            &self.source.command,
            outcome,
            self.completion_timestamp(),
        );
        replace_json_atomically(&self.path.join("completion.json"), &payload)?;
        File::open(&self.path)?.sync_all()
    }

    pub(super) fn discard_unstaged_handoff(&self) -> io::Result<bool> {
        if !self.captures_handoff() || self.path.join("completion.json").try_exists()? {
            return Ok(false);
        }
        fs::remove_dir_all(&self.path)?;
        Ok(true)
    }

    pub(super) fn discard(mut self) {
        self.armed = false;
    }

    pub(super) fn logged_exit(&self) -> Option<i32> {
        let mut text = String::new();
        File::open(self.path.join("exit_code"))
            .ok()?
            .take(4)
            .read_to_string(&mut text)
            .ok()?;
        text.parse::<u8>().map(i32::from).ok()
    }

    fn completion_timestamp(&self) -> u64 {
        fs::metadata(self.path.join("exit_code"))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|timestamp| timestamp.duration_since(UNIX_EPOCH).ok())
            .and_then(|duration| u64::try_from(duration.as_millis()).ok())
            .unwrap_or_else(crate::engine::resident::now_unix_ms)
    }

    fn bounded_output(&self, file: &str) -> io::Result<String> {
        let mut bytes = Vec::new();
        let limit = super::command::MAX_CAPTURE_BYTES;
        File::open(self.path.join(file))?
            .take((limit + 1) as u64)
            .read_to_end(&mut bytes)?;
        let truncated = bytes.len() > limit;
        bytes.truncate(limit);
        let mut result = String::from_utf8_lossy(&bytes).into_owned();
        if truncated {
            result.push_str("\n[output truncated]");
        }
        Ok(result)
    }

    pub(super) fn publish(
        self,
        storage: &StorageV2Client,
        observed: Option<std::process::ExitStatus>,
        timed_out: bool,
    ) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::ExitStatusExt;
        let guard = OpenOptions::new()
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.path.join("publish.lock"))?;
        if unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(error);
        }
        if self.is_wake_suppressed() {
            let _ = fs::remove_dir_all(&self.path);
            return Ok(());
        }
        let code = self.logged_exit();
        let signal = observed.and_then(|status| status.signal());
        let interrupted =
            code.is_none() && self.source.stop_protocol && self.path.join(STOP_REQUESTED).is_file();
        // The wrapper returns the status of writing its sentinel. Only the
        // sentinel records the command's exit code. A locally reaped signal
        // is also evidence; an absent sentinel after restart is not.
        let output = |file| match self.bounded_output(file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && code.is_none() => {
                Ok(String::new())
            }
            value => value,
        };
        let payload = match read_regular_nofollow_bounded(
            &self.path.join("completion.json"),
            MAX_FRAME_BODY_BYTES,
        ) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if code.is_none() && signal.is_none() && !interrupted {
                    // The supervisor/child is already proven exited with no
                    // publishable completion sentinel. Retire the dead journal
                    // directory so it never leaks on disk or permanently blocks
                    // `drive_wakes` via `pending`.
                    let _ = fs::remove_dir_all(&self.path);
                    return Ok(());
                }
                // Completion can race a timeout near the sentinel rename.
                let outcome = super::command::CommandOutcome {
                    exit_code: code,
                    signal: if code.is_some() { None } else { signal },
                    timed_out: code.is_none() && timed_out,
                    cancelled: false,
                    interrupted,
                    backgrounded: false,
                    background_command_id: None,
                    error_kind: None,
                    stdout: output("stdout.log")?,
                    stderr: output("stderr.log")?,
                    pid: None,
                };
                let prepared = super::command_background::receipt_payload(
                    storage.owner_id(),
                    &self.source.conversation,
                    &self.source.command_id,
                    &self.source.command,
                    &outcome,
                    self.completion_timestamp(),
                );
                replace_json_atomically(&self.path.join("completion.json"), &prepared)?;
                prepared
            }
            Err(error) => return Err(error),
        };
        if payload["conv_id"] != self.source.conversation
            || payload["user_id"] != self.source.owner_user_id
            || payload["queue_id"] != format!("background:{}", self.source.command_id)
            || payload["kind"] != "background_receipt"
            || payload["message"]["_backgroundCommand"] != self.source.command_id
        {
            return Err(io::Error::other(
                "background completion scope differs from source",
            ));
        }
        super::command_background::publish_receipt(storage, &payload)
            .map_err(|error| io::Error::other(error.code))?;
        if self.source.wake_attempt.is_some() {
            replace_json_atomically(&self.path.join(WAKE_READY), &true)?;
            File::open(&self.path)?.sync_all()?;
            // The authority now owns the complete, redacted receipt.
            for name in ["stdout.log", "stderr.log", "completion.json"] {
                let _ = fs::remove_file(self.path.join(name));
            }
            Ok(())
        } else {
            fs::remove_dir_all(&self.path)
        }
    }

    fn wake_ready(&self) -> bool {
        self.path.join(WAKE_READY).is_file()
    }

    fn is_wake_suppressed(&self) -> bool {
        self.path.join(STOP_SUPPRESS_WAKE).is_file()
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        if !self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub(super) fn request_stop(
    data_root: &Path,
    storage: &StorageV2Client,
    conversation: &str,
    command_id: &str,
    identity: &Value,
) -> io::Result<bool> {
    if !is_background_command_id(&Value::String(command_id.to_owned())) {
        return Ok(false);
    }
    let path = records_root(data_root).join(command_id);
    if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
        return Ok(false);
    }
    let source = match read_regular_nofollow_bounded(&path.join(RECORD), MAX_FRAME_BODY_BYTES) {
        Ok(bytes) => serde_json::from_slice::<Source>(&bytes)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if source.format != FORMAT
        || !source.stop_protocol
        || source.backend != backend_label(storage)
        || source.owner_user_id != storage.owner_id()
        || source.tenant_id != storage.tenant_id()
        || source.conversation != conversation
        || source.command_id != command_id
        || &source.child != identity
    {
        return Ok(false);
    }
    let record = Record {
        path,
        source,
        armed: true,
    };
    if record.logged_exit().is_some()
        || record.wake_ready()
        || fs::symlink_metadata(record.path.join("completion.json"))
            .is_ok_and(|metadata| metadata.file_type().is_file())
        || !fs::symlink_metadata(record.path.join(STOP_READY))
            .is_ok_and(|metadata| metadata.file_type().is_file())
    {
        return Ok(false);
    }
    checkpoint_writer::request_supervisor_stop(identity)
}

/// Stop every persisted background command record owned by `(storage.owner_id(), conversation)`
/// and suppress post-exit wake admission so an explicitly stopped conversation is never
/// auto-revived by its own terminated or previously queued background commands.
pub(in crate::engine) fn stop_conversation_records(
    data_root: &Path,
    storage: &StorageV2Client,
    conversation: &str,
) -> usize {
    if conversation.is_empty() {
        return 0;
    }
    let mut stopped = 0usize;
    for record in owned_records(&records_root(data_root), storage) {
        if record.source.conversation != conversation {
            continue;
        }
        let _ = replace_json_atomically(&record.path.join(STOP_SUPPRESS_WAKE), &true);
        let was_wake_ready = record.wake_ready();
        if was_wake_ready {
            let _ = fs::remove_file(record.path.join(WAKE_READY));
        }
        let already_exited = record.logged_exit().is_some()
            || fs::symlink_metadata(record.path.join("completion.json"))
                .is_ok_and(|metadata| metadata.file_type().is_file());
        if !already_exited
            && record.source.stop_protocol
            && checkpoint_writer::request_supervisor_stop(&record.source.child).unwrap_or(false)
        {
            stopped += 1;
        }
        if already_exited || was_wake_ready {
            let _ = fs::remove_dir_all(&record.path);
        }
    }
    stopped
}

/// Remove local `data/background_commands/<command_id>` journal directories
/// once storage has atomically acknowledged their durable `background_receipt`
/// rows. Validates strict `(format, backend, owner, tenant, conversation,
/// command_id)` ownership before deleting anything, and ignores missing dirs
/// (replay-safe).
pub(in crate::engine) fn remove_acknowledged_records(
    data_root: &Path,
    storage: &StorageV2Client,
    conversation: &str,
    command_ids: &[String],
) {
    if conversation.is_empty() || command_ids.is_empty() {
        return;
    }
    let root = records_root(data_root);
    let backend = backend_label(storage);
    for command_id in command_ids {
        if !is_background_command_id(&Value::String(command_id.clone())) {
            continue;
        }
        let path = root.join(command_id);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let Ok(bytes) = read_regular_nofollow_bounded(&path.join(RECORD), MAX_FRAME_BODY_BYTES)
        else {
            continue;
        };
        let Ok(source) = serde_json::from_slice::<Source>(&bytes) else {
            continue;
        };
        if source.format == FORMAT
            && source.backend == backend
            && source.owner_user_id == storage.owner_id()
            && source.tenant_id == storage.tenant_id()
            && source.conversation == conversation
            && source.command_id == *command_id
        {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn owned_records(root: &Path, storage: &StorageV2Client) -> Vec<Record> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !is_background_command_id(&Value::String(name.clone()))
                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                return None;
            }
            let path = entry.path();
            let bytes =
                read_regular_nofollow_bounded(&path.join(RECORD), MAX_FRAME_BODY_BYTES).ok()?;
            let source = serde_json::from_slice::<Source>(&bytes).ok()?;
            (source.format == FORMAT
                && source.backend == backend_label(storage)
                && source.owner_user_id == storage.owner_id()
                && source.tenant_id == storage.tenant_id()
                && source.command_id == name
                && !source.conversation.is_empty())
            .then_some(Record {
                path,
                source,
                armed: true,
            })
        })
        .collect()
}

pub(in crate::engine) fn drive_wakes(
    data_root: &Path,
    storage: &StorageV2Client,
    shutdown: &AtomicBool,
    conversation: Option<&str>,
) {
    if shutdown.load(Ordering::SeqCst) {
        return;
    }
    let mut ready: BTreeMap<String, Vec<Record>> = BTreeMap::new();
    let mut pending = BTreeSet::new();
    for record in owned_records(&records_root(data_root), storage) {
        if conversation.is_some_and(|conversation| conversation != record.source.conversation) {
            continue;
        }
        if record.is_wake_suppressed() {
            let _ = fs::remove_dir_all(&record.path);
            continue;
        }
        if record.wake_ready() {
            ready
                .entry(record.source.conversation.clone())
                .or_default()
                .push(record);
        } else {
            pending.insert(record.source.conversation.clone());
        }
    }
    for (conversation, records) in ready {
        if shutdown.load(Ordering::SeqCst) || pending.contains(&conversation) {
            continue;
        }
        let mut launches = BTreeMap::new();
        let mut launch_starts_ms = BTreeMap::new();
        for record in &records {
            if let Some(attempt) = record.source.wake_attempt.as_ref() {
                let queue_id = format!("background:{}", record.source.command_id);
                launches.insert(queue_id.clone(), attempt.clone());
                launch_starts_ms.insert(queue_id, record.source.started_at_ms);
            }
        }
        if launches.is_empty() {
            continue;
        }
        match super::command_background_wake::admit_with_starts(
            storage,
            &conversation,
            &launches,
            &launch_starts_ms,
        ) {
            Ok(true) => {
                for record in records {
                    let _ = fs::remove_dir_all(&record.path);
                }
            }
            Ok(false) => {}
            Err(error) => eprintln!("background command batch wake failed ({})", error.code),
        }
    }
}

pub(in crate::engine) fn recover(
    data_root: &Path,
    storage: Arc<StorageV2Client>,
    shutdown: Arc<AtomicBool>,
    registry: Arc<ActiveTurnRegistry>,
) -> JoinHandle<()> {
    let data_root = data_root.to_path_buf();
    thread::spawn(move || {
        let mut workers = Vec::new();
        for record in owned_records(&records_root(&data_root), &storage) {
            if record.wake_ready()
                || checkpoint_writer::quiescent(&record.source.launcher) != Ok(true)
            {
                continue;
            }
            let storage = Arc::clone(&storage);
            let shutdown = Arc::clone(&shutdown);
            let registry = Arc::clone(&registry);
            let data_root = data_root.clone();
            workers.push(thread::spawn(move || {
                let conversation = record.source.conversation.clone();
                if record.recover_result(&storage, &shutdown, &registry) {
                    drive_wakes(&data_root, &storage, &shutdown, Some(&conversation));
                }
            }));
        }
        drive_wakes(&data_root, &storage, &shutdown, None);
        for worker in workers {
            let _ = worker.join();
        }
    })
}

impl Record {
    fn observe_if_live(
        &self,
        registry: &ActiveTurnRegistry,
        storage: &StorageV2Client,
    ) -> Option<RecoveredBackgroundObservation> {
        if self.logged_exit().is_some() || self.path.join("completion.json").is_file() {
            return None;
        }
        let identity = &self.source.child;
        let pid = u32::try_from(identity["pid"].as_u64()?).ok()?;
        if checkpoint_writer::capture_pid(pid).as_ref() != Some(identity)
            || checkpoint_writer::quiescent(identity) != Ok(false)
        {
            return None;
        }
        registry.observe_recovered_background_command(
            self.source.owner_user_id,
            &self.source.conversation,
            &self.source.command_id,
            &self.source.command,
            pid,
            self.source.started_at_ms,
            identity,
            crate::engine::resident::BackgroundCommandScope::from_storage(storage)?,
        )
    }

    fn recover_result(
        self,
        storage: &StorageV2Client,
        shutdown: &AtomicBool,
        registry: &ActiveTurnRegistry,
    ) -> bool {
        // Pipe capture belonged to the previous resident. Only an actual
        // staged outcome can participate in completion recovery.
        match self.discard_unstaged_handoff() {
            Ok(true) => return true,
            Ok(false) => {}
            Err(error) => {
                eprintln!(
                    "background handoff {} journal cleanup failed ({error})",
                    self.source.command_id
                );
                return false;
            }
        }
        let observation = self.observe_if_live(registry, storage);
        while !shutdown.load(Ordering::SeqCst) {
            let finished =
                self.logged_exit().is_some() || self.path.join("completion.json").is_file();
            if !finished {
                match checkpoint_writer::quiescent(&self.source.child) {
                    Ok(false) => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Ok(true) => {}
                    Err(checkpoint_writer::Error::Storage)
                        if self.source.stop_protocol
                            && self.path.join(STOP_REQUESTED).is_file() =>
                    {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => {
                        eprintln!(
                            "background command {} process identity is unavailable ({error:?})",
                            self.source.command_id,
                        );
                        return false;
                    }
                }
            }
            // Recheck the sentinel after proving the shell exited.
            if let Some(observation) = &observation {
                observation.mark_exited();
            }
            let name = self.source.command_id.clone();
            return match self.publish(storage, None, false) {
                Ok(()) => true,
                Err(error) => {
                    eprintln!("background command {name} recovery publication failed ({error})");
                    false
                }
            };
        }
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;
    use tofu_storage_client::ClientConfig;

    fn test_storage() -> StorageV2Client {
        StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, &[7u8; 32], 7, Some(1))).unwrap()
    }

    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    fn run_nonblocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(value) => {
                let _ = handle.join();
                value
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                panic!("{label}: worker thread panicked on FIFO");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                let _ = handle.join();
                panic!("{label}: blocked on FIFO");
            }
        }
    }

    fn source_json(command_id: &str) -> String {
        serde_json::to_string(&serde_json::json!({
            "format": FORMAT,
            "backend": "tofudb",
            "owner_user_id": 7,
            "tenant_id": 1,
            "command_id": command_id,
            "conversation": "conv-w33",
            "command": "true",
            "started_at_ms": 1u64,
            "launcher": {},
            "child": {"pid": 999999u64},
            "stop_protocol": true,
        }))
        .unwrap()
    }

    #[test]
    fn record_reads_refuse_symlink_fifo_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = records_root(dir.path());
        let command_id = "bg_0123456789ab";
        let record_dir = root.join(command_id);
        std::fs::create_dir_all(&record_dir).unwrap();
        let record_path = record_dir.join(RECORD);
        let outside = dir.path().join("outside-record.json");
        std::fs::write(&outside, source_json(command_id)).unwrap();
        symlink(&outside, &record_path).unwrap();
        let storage = test_storage();
        assert!(
            owned_records(&root, &storage).is_empty(),
            "symlinked record must be ignored"
        );
        assert!(
            request_stop(
                dir.path(),
                &storage,
                "conv-w33",
                command_id,
                &serde_json::json!({"pid": 999999u64}),
            )
            .is_err(),
            "symlinked record must fail closed in request_stop"
        );

        std::fs::remove_file(&record_path).unwrap();
        make_fifo(&record_path);
        let fifo_root = root.clone();
        let records = run_nonblocking(&record_path, "background record", move || {
            owned_records(&fifo_root, &test_storage())
        });
        assert!(records.is_empty(), "FIFO record must be ignored");

        std::fs::remove_file(&record_path).unwrap();
        let oversized = format!(
            "{}{}",
            source_json(command_id),
            " ".repeat(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES)
        );
        std::fs::write(&record_path, oversized).unwrap();
        assert!(
            owned_records(&root, &storage).is_empty(),
            "oversized record must be ignored"
        );
        assert!(
            request_stop(
                dir.path(),
                &storage,
                "conv-w33",
                command_id,
                &serde_json::json!({"pid": 999999u64}),
            )
            .is_err(),
            "oversized record must fail closed in request_stop"
        );
    }

    #[test]
    fn publish_retires_dead_record_without_completion_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let root = records_root(dir.path());
        let command_id = "bg_abcdef012345";
        let record_dir = root.join(command_id);
        std::fs::create_dir_all(&record_dir).unwrap();
        let source: Source = serde_json::from_str(&source_json(command_id)).unwrap();
        replace_json_atomically(&record_dir.join(RECORD), &source).unwrap();
        let record = Record {
            path: record_dir.clone(),
            source,
            armed: true,
        };
        let storage = test_storage();
        record
            .publish(&storage, None, false)
            .expect("dead unpublishable record must retire cleanly");
        assert!(
            !record_dir.exists(),
            "dead record directory without exit_code/signal/stop must be removed so drive_wakes never wedges"
        );
    }

    #[test]
    fn remove_acknowledged_records_enforces_owner_and_conversation_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = records_root(dir.path());
        let storage = test_storage();
        let write_rec = |cmd_id: &str, conv: &str, owner: u64| {
            let rec_dir = root.join(cmd_id);
            std::fs::create_dir_all(&rec_dir).unwrap();
            let raw = serde_json::json!({
                "format": FORMAT,
                "backend": "tofudb",
                "owner_user_id": owner,
                "tenant_id": 1,
                "command_id": cmd_id,
                "conversation": conv,
                "command": "true",
                "started_at_ms": 1u64,
                "launcher": {},
                "child": {"pid": 999999u64},
                "stop_protocol": true,
            });
            replace_json_atomically(&rec_dir.join(RECORD), &raw).unwrap();
            rec_dir
        };
        let owned = write_rec("bg_111111111111", "conv-a", 7);
        let other_conv = write_rec("bg_222222222222", "conv-b", 7);
        let other_owner = write_rec("bg_333333333333", "conv-a", 9);

        remove_acknowledged_records(
            dir.path(),
            &storage,
            "conv-a",
            &[
                "bg_111111111111".into(),
                "bg_222222222222".into(),
                "bg_333333333333".into(),
                "../escape".into(),
            ],
        );
        assert!(!owned.exists(), "acknowledged owned record must be removed");
        assert!(
            other_conv.exists(),
            "record in another conversation must stay untouched"
        );
        assert!(
            other_owner.exists(),
            "record owned by another user must stay untouched"
        );
    }
}
