//! Stream Cargo test targets via `--no-run --message-format=json` and execute
//! every produced test binary concurrently as soon as it links.
//!
//! Standard `cargo test` compiles crates in parallel but waits for the whole
//! build before running test binaries strictly one after another, leaving most
//! cores idle and serializing `fsync`-heavy tests on disk-backed `$TMPDIR`.
//! This runner preserves `cargo test` semantics (`CARGO_MANIFEST_DIR`, `CARGO_PKG_NAME`,
//! crate working directory, `CARGO_BIN_EXE_*`, `--no-fail-fast`, and pass-through
//! `--` libtest arguments) while:
//! - streaming each test executable onto worker threads as soon as Cargo emits
//!   its `compiler-artifact` line;
//! - pipelining multiple Cargo build groups separated by `--then` (so a second
//!   feature-isolated group such as `-p tofu-db` compiles while the first
//!   group's tests execute); and
//! - placing ephemeral test scratch under a private Linux `/dev/shm` `tmpfs`
//!   directory when available (keeping `CARGO_TARGET_DIR` off `/dev/shm` and
//!   automatically running `tofu-db::lib`'s `fastpath::` tests on the caller's
//!   real-disk `$TMPDIR` because native fastpath rejects `tmpfs` by design).

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

static RAM_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
const TIMINGS_CACHE_FILE: &str = ".tofu-test-timings.json";

#[derive(Clone, Debug, PartialEq, Eq)]
struct TestBinary {
    pkg_name: String,
    kind: String,
    label: String,
    executable: PathBuf,
    manifest_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArtifactEvent {
    Bin { name: String, executable: PathBuf },
    Test(TestBinary),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedArgs {
    help: bool,
    with_server_test_authority: bool,
    groups: Vec<Vec<String>>,
    test_args: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TestInvocation {
    pkg_name: String,
    label: String,
    executable: PathBuf,
    manifest_dir: PathBuf,
    use_ram_tmp: bool,
    extra_args: Vec<String>,
}

struct BinaryOutcome {
    label: String,
    ok: bool,
    status_code: Option<i32>,
    elapsed: Duration,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct RamTempDir {
    path: PathBuf,
    under_dev: bool,
}

impl Drop for RamTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ScheduledJob {
    estimated_ms: u64,
    seq: usize,
    invocation: TestInvocation,
    ram_sub: Option<PathBuf>,
    bin_env: BTreeMap<String, PathBuf>,
    cert_env: Option<PathBuf>,
}

impl PartialEq for ScheduledJob {
    fn eq(&self, other: &Self) -> bool {
        self.estimated_ms == other.estimated_ms && self.seq == other.seq
    }
}

impl Eq for ScheduledJob {}

impl PartialOrd for ScheduledJob {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScheduledJob {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // Longest-Processing-Time-first (LPT) priority; break ties FIFO.
        self.estimated_ms
            .cmp(&other.estimated_ms)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

struct SchedulerState {
    ready: BinaryHeap<ScheduledJob>,
    free_slots: usize,
    closed: bool,
    outcomes: Vec<BinaryOutcome>,
}

struct ThreadScheduler {
    hw_threads: usize,
    auto_test_threads: bool,
    state: Mutex<SchedulerState>,
    wake: Condvar,
}

/// An early Cargo read, spawn or metadata error must wake idle workers
/// before the thread scope waits for them.
struct Producer<'a>(&'a ThreadScheduler);

impl Drop for Producer<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl ThreadScheduler {
    fn new(hw_threads: usize, auto_test_threads: bool) -> Self {
        let hw_threads = hw_threads.max(1);
        Self {
            hw_threads,
            auto_test_threads,
            state: Mutex::new(SchedulerState {
                ready: BinaryHeap::new(),
                free_slots: hw_threads,
                closed: false,
                outcomes: Vec::new(),
            }),
            wake: Condvar::new(),
        }
    }

    fn enqueue(&self, job: ScheduledJob) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ready.push(job);
        self.wake.notify_one();
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.wake.notify_all();
    }

    fn next_job(&self) -> Option<(ScheduledJob, usize)> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(top) = state.ready.peek() {
                if state.free_slots > 0 {
                    let _ = top;
                    let job = state.ready.pop().expect("peeked ready job");
                    let alloc = if self.auto_test_threads {
                        compute_thread_allocation(
                            self.hw_threads,
                            state.free_slots,
                            state.ready.len(),
                        )
                    } else {
                        1
                    };
                    state.free_slots = state.free_slots.saturating_sub(alloc);
                    return Some((job, alloc));
                }
            } else if state.closed {
                return None;
            }
            state = self.wake.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn run_job(
        &self,
        job: &ScheduledJob,
        alloc: usize,
        report: impl FnOnce(&BinaryOutcome),
        invoke: impl FnOnce() -> BinaryOutcome + std::panic::UnwindSafe,
    ) {
        let start = Instant::now();
        let mut outcome = std::panic::catch_unwind(invoke).unwrap_or_else(|_| BinaryOutcome {
            label: job.invocation.label.clone(),
            ok: false,
            status_code: None,
            elapsed: start.elapsed(),
            stdout: Vec::new(),
            stderr: b"test-parallel worker panicked while running the test binary\n".to_vec(),
        });
        // Do not lose a completed failure to a later build error or interrupted sibling.
        if !outcome.ok {
            report(&outcome);
        }
        // Keep timings and status, not every completed binary’s captured streams.
        outcome.stdout = Vec::new();
        outcome.stderr = Vec::new();
        self.finish_job(alloc, outcome);
    }

    fn finish_job(&self, alloc: usize, outcome: BinaryOutcome) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.free_slots = (state.free_slots + alloc).min(self.hw_threads);
        state.outcomes.push(outcome);
        self.wake.notify_all();
    }

    fn take_outcomes(&self) -> Vec<BinaryOutcome> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.outcomes)
    }
}

/// Partition available hardware threads across currently queued test binaries so
/// many concurrent binaries never oversubscribe libtest threads while tail
/// binaries expand automatically to saturate idle cores.
pub(crate) fn compute_thread_allocation(
    hw_threads: usize,
    free_slots: usize,
    waiting_others: usize,
) -> usize {
    let hw = hw_threads.max(1);
    let free = free_slots.max(1);
    let demand = 1usize.saturating_add(waiting_others);
    (hw / demand).max(1).min(free)
}

fn caller_sets_test_threads(test_args: &[String]) -> bool {
    if std::env::var_os("RUST_TEST_THREADS").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    test_args
        .iter()
        .any(|arg| arg == "--test-threads" || arg.starts_with("--test-threads="))
}

#[derive(Default)]
struct PackageBinReadiness {
    names_by_id: HashMap<String, String>,
    /// Required `[[bin]]` target names per package manifest directory.
    required_by_dir: HashMap<PathBuf, HashSet<String>>,
    produced_bins: HashSet<String>,
    waiting_by_dir: HashMap<PathBuf, Vec<TestBinary>>,
    metadata_loaded: bool,
}

impl PackageBinReadiness {
    fn from_map(required_by_dir: HashMap<PathBuf, HashSet<String>>) -> Self {
        Self {
            required_by_dir,
            metadata_loaded: true,
            ..Self::default()
        }
    }

    fn is_ready(&self, manifest_dir: &Path) -> bool {
        if !self.metadata_loaded {
            return false;
        }
        let key = normalize_manifest_dir(manifest_dir);
        let Some(required) = self
            .required_by_dir
            .get(&key)
            .or_else(|| self.required_by_dir.get(manifest_dir))
        else {
            return false;
        };
        required.iter().all(|bin| self.produced_bins.contains(bin))
    }

    fn record_bin(&mut self, bin_name: &str) -> Vec<TestBinary> {
        self.produced_bins.insert(bin_name.to_owned());
        if !self.metadata_loaded || self.waiting_by_dir.is_empty() {
            return Vec::new();
        }
        let ready_dirs: Vec<PathBuf> = self
            .waiting_by_dir
            .keys()
            .filter(|dir| self.is_ready(dir))
            .cloned()
            .collect();
        let mut released = Vec::new();
        for dir in ready_dirs {
            if let Some(items) = self.waiting_by_dir.remove(&dir) {
                released.extend(items);
            }
        }
        released
    }

    fn defer(&mut self, binary: TestBinary) {
        self.waiting_by_dir
            .entry(normalize_manifest_dir(&binary.manifest_dir))
            .or_default()
            .push(binary);
    }

    fn drain_remaining(&mut self) -> Vec<TestBinary> {
        let mut out = Vec::new();
        for (_, items) in self.waiting_by_dir.drain() {
            out.extend(items);
        }
        out
    }
}

fn normalize_manifest_dir(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn load_package_bins(root: &Path, cargo: &std::ffi::OsStr) -> PackageBinReadiness {
    let output = Command::new(cargo)
        .current_dir(root)
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = output else {
        return PackageBinReadiness::default();
    };
    if !out.status.success() {
        return PackageBinReadiness::default();
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&out.stdout) else {
        return PackageBinReadiness::default();
    };
    let Some(packages) = doc.get("packages").and_then(Value::as_array) else {
        return PackageBinReadiness::default();
    };
    let mut map = HashMap::new();
    let mut names = HashMap::new();
    for pkg in packages {
        if let (Some(id), Some(name)) = (pkg["id"].as_str(), pkg["name"].as_str()) {
            names.insert(id.to_owned(), name.to_owned());
        }
        let Some(manifest_path) = pkg.get("manifest_path").and_then(Value::as_str) else {
            continue;
        };
        let Some(dir) = Path::new(manifest_path).parent() else {
            continue;
        };
        let mut bins = HashSet::new();
        if let Some(targets) = pkg.get("targets").and_then(Value::as_array) {
            for target in targets {
                let is_bin = target
                    .get("kind")
                    .and_then(Value::as_array)
                    .is_some_and(|kinds| kinds.iter().any(|k| k.as_str() == Some("bin")));
                if is_bin {
                    if let Some(name) = target.get("name").and_then(Value::as_str) {
                        bins.insert(name.to_owned());
                    }
                }
            }
        }
        map.insert(normalize_manifest_dir(dir), bins);
    }
    let mut readiness = PackageBinReadiness::from_map(map);
    readiness.names_by_id = names;
    readiness
}

fn timings_cache_path(root: &Path) -> PathBuf {
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    target_dir.join(TIMINGS_CACHE_FILE)
}

fn load_timings_cache(path: &Path) -> HashMap<String, u64> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
        return HashMap::new();
    };
    map.into_iter()
        .filter_map(|(k, v)| v.as_u64().map(|ms| (k, ms)))
        .collect()
}

fn save_timings_cache(path: &Path, existing: &HashMap<String, u64>, outcomes: &[BinaryOutcome]) {
    let mut merged: BTreeMap<String, Value> = existing
        .iter()
        .map(|(k, &v)| (k.clone(), Value::from(v)))
        .collect();
    for outcome in outcomes {
        let ms = outcome.elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
        merged.insert(outcome.label.clone(), Value::from(ms.max(1)));
    }
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let tmp = parent.join(format!("{TIMINGS_CACHE_FILE}.tmp-{}", std::process::id()));
    let Ok(bytes) = serde_json::to_vec(&Value::Object(merged.into_iter().collect())) else {
        return;
    };
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub fn run(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let parsed = parse_cli_args(args)?;
    if parsed.help {
        println!(
            "usage: tofu-xtask test-parallel [--with-server-test-authority] \
             [cargo test args...] [--then <cargo test args...>] [-- <libtest args...>]\n\
             Streams test binaries from `cargo test --locked --offline --no-run` and runs\n\
             every produced test executable concurrently with hardware-sized thread budgets,\n\
             LPT scheduling, per-crate integration streaming, and --no-fail-fast reporting."
        );
        return Ok(ExitCode::SUCCESS);
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let ram_tmp = create_ram_temp_dir();
    let started = Instant::now();
    let output_lock = Mutex::new(());
    let hw_threads = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    let auto_test_threads = !caller_sets_test_threads(&parsed.test_args);
    let cache_path = timings_cache_path(root);
    let prior_timings = load_timings_cache(&cache_path);
    let mut readiness = load_package_bins(root, &cargo);
    let mut cert_bin = std::env::var_os("TOFUDB_CERTIFICATION_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let mut seen_execs: HashSet<PathBuf> = HashSet::new();
    let mut bin_exes: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut invocation_seq = 0usize;
    let mut build_failure: Option<ExitCode> = None;

    let scheduler = ThreadScheduler::new(hw_threads, auto_test_threads);
    let mut workers_spawned = 0usize;

    std::thread::scope(|scope| -> Result<(), String> {
        let _producer = Producer(&scheduler);
        let scheduler_ref = &scheduler;
        let test_args_ref = parsed.test_args.as_slice();
        let output_lock_ref = &output_lock;

        let mut ensure_worker = |desired: usize| {
            while workers_spawned < desired.min(hw_threads) {
                workers_spawned += 1;
                scope.spawn(move || {
                    while let Some((job, alloc)) = scheduler_ref.next_job() {
                        let injected_threads = scheduler_ref.auto_test_threads.then_some(alloc);
                        scheduler_ref.run_job(
                            &job,
                            alloc,
                            |failure| {
                                let _ = report_failure(failure, &mut io::stderr().lock());
                            },
                            || {
                                execute_invocation(
                                    &job.invocation,
                                    test_args_ref,
                                    injected_threads,
                                    &job.bin_env,
                                    job.cert_env.as_deref(),
                                    job.ram_sub.as_deref(),
                                    output_lock_ref,
                                )
                            },
                        );
                    }
                });
            }
        };

        let mut enqueue_binary =
            |binary: &TestBinary, bin_exes: &BTreeMap<String, PathBuf>, cert_bin: Option<&Path>| {
                let invocations = plan_invocations(
                    binary,
                    test_args_ref,
                    ram_tmp.is_some(),
                    ram_tmp.as_ref().is_some_and(|guard| guard.under_dev),
                );
                let default_est = if is_lib_kind(&binary.kind) { 0 } else { 1 };
                for invocation in invocations {
                    let seq = invocation_seq;
                    invocation_seq += 1;
                    let ram_sub = if invocation.use_ram_tmp {
                        ram_tmp.as_ref().and_then(|guard| {
                            let dir = guard.path.join(format!("b{seq}"));
                            std::fs::create_dir(&dir).ok().map(|()| dir)
                        })
                    } else {
                        None
                    };
                    let estimated_ms = prior_timings
                        .get(&invocation.label)
                        .copied()
                        .unwrap_or(default_est);
                    scheduler_ref.enqueue(ScheduledJob {
                        estimated_ms,
                        seq,
                        invocation,
                        ram_sub,
                        bin_env: bin_exes.clone(),
                        cert_env: cert_bin.map(Path::to_path_buf),
                    });
                    ensure_worker(invocation_seq);
                }
            };

        for group_args in &parsed.groups {
            if parsed.with_server_test_authority
                && cert_bin.is_none()
                && !group_builds_tofu_db_only(group_args)
            {
                cert_bin = Some(crate::native_proof::server_test_authority(root)?);
            }

            let mut build = Command::new(&cargo);
            build
                .current_dir(root)
                .args([
                    "test",
                    "--locked",
                    "--offline",
                    "--no-run",
                    "--message-format=json-render-diagnostics",
                ])
                .args(group_args)
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            let mut child = build
                .spawn()
                .map_err(|error| format!("could not start cargo test --no-run: {error}"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "cargo test --no-run did not expose stdout pipe".to_owned())?;
            let reader = BufReader::new(stdout);
            for line_res in reader.lines() {
                let line = line_res
                    .map_err(|error| format!("reading cargo JSON output failed: {error}"))?;
                let Some(event) = parse_artifact_line(&line, &readiness.names_by_id) else {
                    continue;
                };
                match event {
                    ArtifactEvent::Bin { name, executable } => {
                        if name == "tofu-db"
                            && parsed.with_server_test_authority
                            && cert_bin.is_none()
                        {
                            cert_bin = Some(executable.clone());
                        }
                        bin_exes.insert(name.clone(), executable);
                        for ready_test in readiness.record_bin(&name) {
                            enqueue_binary(&ready_test, &bin_exes, cert_bin.as_deref());
                        }
                    }
                    ArtifactEvent::Test(binary) => {
                        if !seen_execs.insert(binary.executable.clone()) {
                            continue;
                        }
                        if is_lib_kind(&binary.kind) || readiness.is_ready(&binary.manifest_dir) {
                            enqueue_binary(&binary, &bin_exes, cert_bin.as_deref());
                        } else {
                            readiness.defer(binary);
                        }
                    }
                }
            }
            let status = child
                .wait()
                .map_err(|error| format!("waiting for cargo test --no-run failed: {error}"))?;
            if !status.success() {
                build_failure = Some(ExitCode::from(
                    status
                        .code()
                        .and_then(|code| u8::try_from(code).ok())
                        .unwrap_or(1),
                ));
                break;
            }
            for binary in readiness.drain_remaining() {
                enqueue_binary(&binary, &bin_exes, cert_bin.as_deref());
            }
        }

        Ok(())
    })?;
    let outcomes = scheduler.take_outcomes();
    if outcomes.len() != invocation_seq {
        return Err(format!(
            "test-parallel collected {} outcomes for {invocation_seq} scheduled invocations",
            outcomes.len()
        ));
    }

    if !outcomes.is_empty() {
        save_timings_cache(&cache_path, &prior_timings, &outcomes);
    }

    if let Some(code) = build_failure {
        return Ok(code);
    }

    if outcomes.is_empty() {
        println!("test-parallel: no test executables produced");
        return Ok(ExitCode::SUCCESS);
    }

    let total = outcomes.len();
    let failed: Vec<&BinaryOutcome> = outcomes.iter().filter(|o| !o.ok).collect();

    let scratch_mode = match &ram_tmp {
        Some(guard) => format!(
            "tmpfs={}",
            guard
                .path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| guard.path.display().to_string())
        ),
        None => "disk-tmpdir".to_owned(),
    };
    println!(
        "test-parallel: {} passed, {} failed across {total} test runs in {:.2}s ({scratch_mode}, cores={hw_threads})",
        total - failed.len(),
        failed.len(),
        started.elapsed().as_secs_f64()
    );
    if failed.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

fn is_lib_kind(kind: &str) -> bool {
    matches!(
        kind,
        "lib" | "rlib" | "cdylib" | "dylib" | "staticlib" | "proc-macro"
    )
}

fn report_failure(item: &BinaryOutcome, out: &mut impl Write) -> io::Result<()> {
    writeln!(
        out,
        "\n=== FAILED {} (exit={:?}, {:.2}s) ===",
        item.label,
        item.status_code,
        item.elapsed.as_secs_f64()
    )?;
    out.write_all(&item.stdout)?;
    out.write_all(&item.stderr)
}

// Strip live routing only from the test child. Keep build tools, explicit test
// authorities and per-binary scratch independent of the launching server.
fn isolate_test_process(cmd: &mut Command) {
    for key in [
        "TOFU_DATA_DIR",
        "TOFU_PROJECT_PATH",
        "TOFU_STORAGE_PROJECT_ROOT",
        "TOFU_STORAGE_PARENT_PID",
        "TOFU_STORAGE_TOKEN",
        "TOFU_SUPERVISOR_PORT",
        "TOFU_SUPERVISOR_HOST",
        "TOFU_SUPERVISOR_PROJECTS",
        "TOFU_SUPERVISOR_OWNER_PID",
        "TOFU_MANAGED_BY",
        "TOFU_SERVER_WORKER",
        "TOFU_RUNTIME_GENERATION",
    ] {
        cmd.env_remove(key);
    }
}

// Scratch may live inside the calling checkout. Preserve pre-existing ceilings
// while letting fixture repos below the scratch root discover their own .git.
fn bound_git_discovery(cmd: &mut Command, scratch: &Path) {
    let inherited = std::env::var_os("GIT_CEILING_DIRECTORIES");
    let paths = std::iter::once(scratch.to_path_buf())
        .chain(inherited.iter().flat_map(std::env::split_paths));
    if let Ok(ceilings) = std::env::join_paths(paths) {
        cmd.env("GIT_CEILING_DIRECTORIES", ceilings);
    }
}

fn execute_invocation(
    invocation: &TestInvocation,
    test_args: &[String],
    injected_test_threads: Option<usize>,
    bin_exes: &BTreeMap<String, PathBuf>,
    cert_bin: Option<&Path>,
    ram_tmpdir: Option<&Path>,
    output_lock: &Mutex<()>,
) -> BinaryOutcome {
    let begin = Instant::now();
    let mut cmd = Command::new(&invocation.executable);
    isolate_test_process(&mut cmd);
    bound_git_discovery(&mut cmd, ram_tmpdir.unwrap_or(&std::env::temp_dir()));
    cmd.current_dir(&invocation.manifest_dir)
        .env("CARGO_MANIFEST_DIR", &invocation.manifest_dir)
        .env("CARGO_PKG_NAME", &invocation.pkg_name)
        .args(&invocation.extra_args);
    if let Some(threads) = injected_test_threads {
        cmd.arg("--test-threads").arg(threads.to_string());
    }
    cmd.args(test_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = ram_tmpdir {
        cmd.env("TMPDIR", dir).env("TEMP", dir).env("TMP", dir);
    }
    if let Some(path) = cert_bin {
        cmd.env("TOFUDB_CERTIFICATION_BIN", path);
    }
    for (name, path) in bin_exes {
        cmd.env(format!("CARGO_BIN_EXE_{name}"), path);
    }
    let outcome = match cmd.output() {
        Ok(result) => BinaryOutcome {
            label: invocation.label.clone(),
            ok: result.status.success(),
            status_code: result.status.code(),
            elapsed: begin.elapsed(),
            stdout: result.stdout,
            stderr: result.stderr,
        },
        Err(error) => BinaryOutcome {
            label: invocation.label.clone(),
            ok: false,
            status_code: None,
            elapsed: begin.elapsed(),
            stdout: Vec::new(),
            stderr: format!(
                "failed to spawn {}: {error}\n",
                invocation.executable.display()
            )
            .into_bytes(),
        },
    };
    if let Some(dir) = ram_tmpdir {
        let _ = std::fs::remove_dir_all(dir);
    }
    let _guard = output_lock.lock().unwrap_or_else(|e| e.into_inner());
    let tag = if outcome.ok { "ok  " } else { "FAIL" };
    println!(
        "  [{tag}] {:<56} ({:.2}s)",
        outcome.label,
        outcome.elapsed.as_secs_f64()
    );
    outcome
}

fn parse_cli_args(args: &[String]) -> Result<ParsedArgs, String> {
    let (before_dd, test_args) = if let Some(pos) = args.iter().position(|arg| arg == "--") {
        (&args[..pos], args[pos + 1..].to_vec())
    } else {
        (args, Vec::new())
    };
    if before_dd
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        return Ok(ParsedArgs {
            help: true,
            with_server_test_authority: false,
            groups: Vec::new(),
            test_args,
        });
    }

    let mut with_server_test_authority = false;
    let mut groups: Vec<Vec<String>> = vec![Vec::new()];
    for arg in before_dd {
        match arg.as_str() {
            "--with-server-test-authority" => with_server_test_authority = true,
            "--then" => {
                if groups.last().is_some_and(Vec::is_empty) {
                    return Err("test-parallel: empty cargo group before --then".into());
                }
                groups.push(Vec::new());
            }
            _ => groups
                .last_mut()
                .expect("non-empty groups")
                .push(arg.clone()),
        }
    }
    if groups.len() > 1 && groups.last().is_some_and(Vec::is_empty) {
        return Err("test-parallel: trailing --then without cargo arguments".into());
    }
    Ok(ParsedArgs {
        help: false,
        with_server_test_authority,
        groups,
        test_args,
    })
}

fn group_builds_tofu_db_only(group_args: &[String]) -> bool {
    let mut saw_tofu_db = false;
    let mut iter = group_args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--workspace" => return false,
            "-p" | "--package" => match iter.next().map(String::as_str) {
                Some("tofu-db") => saw_tofu_db = true,
                _ => return false,
            },
            other if other.starts_with("--package=") => {
                if other == "--package=tofu-db" {
                    saw_tofu_db = true;
                } else {
                    return false;
                }
            }
            _ => {}
        }
    }
    saw_tofu_db
}

fn has_positional_test_filter(test_args: &[String]) -> bool {
    let mut skip_next = false;
    for arg in test_args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            arg.as_str(),
            "--skip"
                | "--test-threads"
                | "--format"
                | "--color"
                | "--logfile"
                | "--shuffle-seed"
                | "-Z"
        ) {
            skip_next = true;
            continue;
        }
        if !arg.starts_with('-') {
            return true;
        }
    }
    false
}

fn plan_invocations(
    binary: &TestBinary,
    test_args: &[String],
    has_ram_tmp: bool,
    ram_under_dev: bool,
) -> Vec<TestInvocation> {
    let job = |suffix: &str, use_ram_tmp, extra_args| TestInvocation {
        pkg_name: binary.pkg_name.clone(),
        label: format!("{}{suffix}", binary.label),
        executable: binary.executable.clone(),
        manifest_dir: binary.manifest_dir.clone(),
        use_ram_tmp,
        extra_args,
    };
    if !has_ram_tmp {
        return vec![job("", false, Vec::new())];
    }
    // The project folder routes reject paths under /dev. TofuDB fastpath
    // certification requires real disk, including filtered runs.
    let db_lib = binary.pkg_name == "tofu-db" && is_lib_kind(&binary.kind);
    if (ram_under_dev && binary.label.contains("::native_routes_wave5 "))
        || (db_lib && has_positional_test_filter(test_args))
    {
        return vec![job(" (disk)", false, Vec::new())];
    }
    if db_lib {
        return vec![
            job("", true, vec!["--skip".to_owned(), "fastpath::".to_owned()]),
            job("::fastpath (disk)", false, vec!["fastpath::".to_owned()]),
        ];
    }
    vec![job("", true, Vec::new())]
}

fn parse_artifact_line(line: &str, names: &HashMap<String, String>) -> Option<ArtifactEvent> {
    if line.trim().is_empty() {
        return None;
    }
    let item: Value = serde_json::from_str(line).ok()?;
    if item.get("reason").and_then(Value::as_str) != Some("compiler-artifact") {
        return None;
    }
    let executable = item
        .get("executable")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let is_test = item
        .pointer("/profile/test")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let target_name = item
        .pointer("/target/name")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let target_kinds: Vec<&str> = item
        .pointer("/target/kind")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    if !is_test {
        return target_kinds.contains(&"bin").then(|| ArtifactEvent::Bin {
            name: target_name.to_owned(),
            executable: PathBuf::from(executable),
        });
    }
    let manifest_dir = item
        .get("manifest_path")
        .and_then(Value::as_str)
        .and_then(|path| Path::new(path).parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let pkg_name = item
        .get("package_id")
        .and_then(Value::as_str)
        .and_then(|id| names.get(id).map(String::as_str))
        .or_else(|| manifest_dir.file_name()?.to_str())
        .unwrap_or("crate")
        .to_owned();
    let kind = target_kinds.first().copied().unwrap_or("test").to_owned();
    let label = if is_lib_kind(&kind) {
        format!("{pkg_name}::lib")
    } else {
        format!("{pkg_name}::{target_name} ({kind})")
    };
    Some(ArtifactEvent::Test(TestBinary {
        pkg_name,
        kind,
        label,
        executable: PathBuf::from(executable),
        manifest_dir,
    }))
}

#[cfg(target_os = "linux")]
fn mountinfo_has_rw_tmpfs(mountinfo: &str, target_mount: &str) -> bool {
    let mut matched = false;
    for line in mountinfo.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        let mut prefix = before.split_whitespace();
        let mount_point = prefix.nth(4);
        let mount_opts = prefix.next();
        if mount_point != Some(target_mount) {
            continue;
        }
        let fs_type = after.split_whitespace().next();
        let is_rw = mount_opts.is_some_and(|opts| opts.split(',').any(|opt| opt == "rw"));
        matched = fs_type == Some("tmpfs") && is_rw;
    }
    matched
}

#[cfg(target_os = "linux")]
fn select_ram_tmpfs_root(
    mountinfo: &str,
    xdg_runtime_dir: Option<&str>,
) -> Option<(PathBuf, bool)> {
    // Prefer a writable `tmpfs` outside `/dev` (such as `$XDG_RUNTIME_DIR` ->
    // `/run/user/<uid>`) so routes that forbid `/dev` as a system prefix still
    // run on RAM tmpfs; fall back to `/dev/shm` on headless/CI hosts.
    if let Some(dir) = xdg_runtime_dir
        .map(str::trim)
        .filter(|dir| !dir.is_empty() && dir.starts_with('/') && !dir.starts_with("/dev"))
    {
        let normalized = dir.trim_end_matches('/');
        if !normalized.is_empty() && mountinfo_has_rw_tmpfs(mountinfo, normalized) {
            return Some((PathBuf::from(normalized), false));
        }
    }
    if mountinfo_has_rw_tmpfs(mountinfo, "/dev/shm") {
        return Some((PathBuf::from("/dev/shm"), true));
    }
    None
}

#[cfg(target_os = "linux")]
fn create_ram_temp_dir() -> Option<RamTempDir> {
    use std::os::unix::fs::DirBuilderExt;

    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
    let (base, under_dev) = select_ram_tmpfs_root(&mountinfo, xdg.as_deref())?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = RAM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("tofu-test-{pid}-{seq}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => {
                return Some(RamTempDir {
                    path: candidate,
                    under_dev,
                })
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn create_ram_temp_dir() -> Option<RamTempDir> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_groups_authority_flag_and_pass_through_args() {
        let args: Vec<String> = vec![
            "--with-server-test-authority",
            "-p",
            "tofu-db",
            "--then",
            "--workspace",
            "--exclude",
            "tofu-db",
            "--",
            "--nocapture",
            "landing",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_cli_args(&args).unwrap();
        assert!(!parsed.help);
        assert!(parsed.with_server_test_authority);
        assert_eq!(
            parsed.groups,
            vec![
                vec!["-p".to_owned(), "tofu-db".to_owned()],
                vec![
                    "--workspace".to_owned(),
                    "--exclude".to_owned(),
                    "tofu-db".to_owned()
                ]
            ]
        );
        assert_eq!(parsed.test_args, vec!["--nocapture", "landing"]);
        assert!(group_builds_tofu_db_only(&parsed.groups[0]));
        assert!(!group_builds_tofu_db_only(&parsed.groups[1]));
    }

    #[test]
    fn rejects_empty_groups_around_then() {
        let leading: Vec<String> = vec!["--then".into(), "-p".into(), "tofu-db".into()];
        let leading_err = parse_cli_args(&leading).unwrap_err();
        assert_eq!(
            leading_err,
            "test-parallel: empty cargo group before --then"
        );

        let trailing: Vec<String> = vec!["-p".into(), "tofu-db".into(), "--then".into()];
        let trailing_err = parse_cli_args(&trailing).unwrap_err();
        assert_eq!(
            trailing_err,
            "test-parallel: trailing --then without cargo arguments"
        );
    }

    #[test]
    #[cfg(unix)]
    fn spawned_test_receives_the_cargo_package_name_even_in_a_nested_directory() {
        let binary = TestBinary {
            pkg_name: "tofu-front-host".into(),
            kind: "lib".into(),
            label: "tofu-front-host::lib".into(),
            executable: "/bin/sh".into(),
            manifest_dir: std::env::current_dir().unwrap(),
        };
        let jobs = plan_invocations(&binary, &[], false, false);
        let result = execute_invocation(
            &jobs[0],
            &["-c".into(), r#"printf %s "$CARGO_PKG_NAME""#.into()],
            None,
            &BTreeMap::new(),
            None,
            None,
            &Mutex::new(()),
        );
        assert!(result.ok);
        assert_eq!(result.stdout, binary.pkg_name.as_bytes());
    }

    #[test]
    fn nested_scratch_does_not_adopt_outer_checkout_but_keeps_fixture_repos() {
        let outer = tempfile::tempdir().unwrap();
        let scratch = outer.path().join("scratch");
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let init = |dir: &Path| {
            assert!(Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir)
                .status()
                .unwrap()
                .success())
        };
        init(outer.path());
        let probe = || {
            let mut git = Command::new("git");
            bound_git_discovery(&mut git, &scratch);
            git.current_dir(&project)
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .unwrap()
        };
        assert!(!probe().status.success());
        init(&project);
        assert!(probe().status.success());
    }

    #[test]
    fn parses_artifact_events_from_cargo_json_lines() {
        let names = HashMap::from([("opaque-id".into(), "tofu-front-host".into())]);
        let parse = |line: &str| parse_artifact_line(line, &names);
        let bin_line = "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-sql-authority/Cargo.toml\",\"target\":{\"name\":\"tofu-sql-authority\",\"kind\":[\"bin\"]},\"profile\":{\"test\":false},\"executable\":\"/repo/target/debug/tofu-sql-authority\"}";
        assert_eq!(
            parse(bin_line),
            Some(ArtifactEvent::Bin {
                name: "tofu-sql-authority".into(),
                executable: PathBuf::from("/repo/target/debug/tofu-sql-authority"),
            })
        );

        let lib_line = "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-db/Cargo.toml\",\"target\":{\"name\":\"tofu_db\",\"kind\":[\"lib\"]},\"profile\":{\"test\":true},\"executable\":\"/repo/target/debug/deps/tofu_db-111\"}";
        assert_eq!(
            parse(lib_line),
            Some(ArtifactEvent::Test(TestBinary {
                pkg_name: "tofu-db".into(),
                kind: "lib".into(),
                label: "tofu-db::lib".into(),
                executable: PathBuf::from("/repo/target/debug/deps/tofu_db-111"),
                manifest_dir: PathBuf::from("/repo/packages/tofu-db"),
            }))
        );

        let nested = lib_line
            .replace("tofu-db/Cargo.toml", "tofu-front-rs/host/Cargo.toml")
            .replacen('{', r#"{"package_id":"opaque-id","#, 1);
        let Some(ArtifactEvent::Test(host)) = parse(&nested) else {
            panic!("expected host artifact")
        };
        assert_eq!(host.pkg_name, "tofu-front-host");

        let test_line = "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/repo/packages/tofu-sql-authority/Cargo.toml\",\"target\":{\"name\":\"pg_wire_v3\",\"kind\":[\"test\"]},\"profile\":{\"test\":true},\"executable\":\"/repo/target/debug/deps/pg_wire_v3-222\"}";
        assert_eq!(
            parse(test_line),
            Some(ArtifactEvent::Test(TestBinary {
                pkg_name: "tofu-sql-authority".into(),
                kind: "test".into(),
                label: "tofu-sql-authority::pg_wire_v3 (test)".into(),
                executable: PathBuf::from("/repo/target/debug/deps/pg_wire_v3-222"),
                manifest_dir: PathBuf::from("/repo/packages/tofu-sql-authority"),
            }))
        );

        assert_eq!(
            parse("{\"reason\":\"build-finished\",\"success\":true}"),
            None
        );
    }

    #[test]
    fn splits_tofudb_lib_fastpath_onto_real_disk_when_ram_tmpfs_is_active() {
        let binary = TestBinary {
            pkg_name: "tofu-db".into(),
            kind: "rlib".into(),
            label: "tofu-db::lib".into(),
            executable: PathBuf::from("/repo/target/debug/deps/tofu_db-111"),
            manifest_dir: PathBuf::from("/repo/packages/tofu-db"),
        };
        let split = plan_invocations(&binary, &["--nocapture".into()], true, false);
        assert_eq!(split.len(), 2);
        assert!(split[0].use_ram_tmp);
        assert_eq!(split[0].extra_args, vec!["--skip", "fastpath::"]);
        assert!(!split[1].use_ram_tmp);
        assert_eq!(split[1].extra_args, vec!["fastpath::"]);

        let filtered = plan_invocations(&binary, &["fastpath::durable".into()], true, false);
        assert_eq!(filtered.len(), 1);
        assert!(!filtered[0].use_ram_tmp);
        assert!(filtered[0].extra_args.is_empty());

        let disk_only = plan_invocations(&binary, &[], false, false);
        assert_eq!(disk_only.len(), 1);
        assert!(!disk_only[0].use_ram_tmp);

        let wave5 = TestBinary {
            pkg_name: "host".into(),
            kind: "test".into(),
            label: "host::native_routes_wave5 (test)".into(),
            executable: PathBuf::from("/repo/target/debug/deps/native_routes_wave5-111"),
            manifest_dir: PathBuf::from("/repo/packages/tofu-front-rs/host"),
        };
        let wave5_on_dev = plan_invocations(&wave5, &[], true, true);
        assert_eq!(wave5_on_dev.len(), 1);
        assert!(!wave5_on_dev[0].use_ram_tmp);
        let wave5_on_run = plan_invocations(&wave5, &[], true, false);
        assert_eq!(wave5_on_run.len(), 1);
        assert!(wave5_on_run[0].use_ram_tmp);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detects_rw_tmpfs_mounts_from_mountinfo() {
        let info = "\
22 1 0:21 / /dev/shm rw,nosuid,nodev shared:4 - tmpfs tmpfs rw,inode64
23 1 8:1 / /tmp rw,relatime shared:5 - ext4 /dev/sda1 rw
24 1 0:22 / /ro-shm ro,nosuid shared:6 - tmpfs tmpfs ro
25 1 0:23 / /run/user/1000 rw,nosuid,nodev shared:7 - tmpfs tmpfs rw
";
        assert!(mountinfo_has_rw_tmpfs(info, "/dev/shm"));
        assert!(!mountinfo_has_rw_tmpfs(info, "/tmp"));
        assert!(!mountinfo_has_rw_tmpfs(info, "/ro-shm"));
        assert_eq!(
            select_ram_tmpfs_root(info, Some("/run/user/1000")),
            Some((PathBuf::from("/run/user/1000"), false))
        );
        assert_eq!(
            select_ram_tmpfs_root(info, None),
            Some((PathBuf::from("/dev/shm"), true))
        );
    }

    #[test]
    fn thread_allocation_balances_parallel_binaries_and_saturates_tail() {
        // 96 cores with 100 queued binaries: 1 thread each so 96 binaries run at once.
        assert_eq!(compute_thread_allocation(96, 96, 99), 1);
        // 96 cores with 4 binaries total (1 current + 3 waiting): 24 threads each.
        assert_eq!(compute_thread_allocation(96, 96, 3), 24);
        // Tail binary with 0 waiting and 64 free slots gets all 64 free slots.
        assert_eq!(compute_thread_allocation(96, 64, 0), 64);
        // Never returns 0 even on 1-core hosts.
        assert_eq!(compute_thread_allocation(1, 1, 10), 1);
    }

    #[test]
    fn child_tests_drop_live_routes_but_keep_test_authorities() {
        let mut cmd = Command::new("test-fixture");
        cmd.env("TOFU_DATA_DIR", "live")
            .env("TOFU_SUPERVISOR_PORT", "1")
            .env("TOFU_TEST_SQL_AUTHORITY_BIN", "fixture");
        isolate_test_process(&mut cmd);
        let env: BTreeMap<_, _> = cmd.get_envs().collect();
        for key in [
            "TOFU_DATA_DIR",
            "TOFU_SUPERVISOR_PORT",
            "TOFU_STORAGE_TOKEN",
            "TOFU_PROJECT_PATH",
        ] {
            assert_eq!(env.get(std::ffi::OsStr::new(key)), Some(&None));
        }
        assert_eq!(
            env[std::ffi::OsStr::new("TOFU_TEST_SQL_AUTHORITY_BIN")],
            Some(std::ffi::OsStr::new("fixture"))
        );
    }

    #[test]
    fn failed_binary_reports_both_streams_without_waiting_for_suite() {
        let mut log = Vec::new();
        let failure = BinaryOutcome {
            label: "probe".into(),
            ok: false,
            status_code: Some(101),
            elapsed: std::time::Duration::ZERO,
            stdout: b"assertion\n".to_vec(),
            stderr: b"detail\n".to_vec(),
        };
        report_failure(&failure, &mut log).unwrap();
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("FAILED probe"));
        assert!(text.ends_with("assertion\ndetail\n"));
    }

    #[test]
    fn detects_caller_test_threads_flag() {
        assert!(caller_sets_test_threads(&[
            "--test-threads".into(),
            "4".into()
        ]));
        assert!(caller_sets_test_threads(&["--test-threads=2".into()]));
        if std::env::var_os("RUST_TEST_THREADS").is_none() {
            assert!(!caller_sets_test_threads(&["--nocapture".into()]));
        }
    }

    #[test]
    fn a_panicking_runner_returns_its_slots_and_records_a_failed_invocation() {
        let scheduler = ThreadScheduler::new(1, true);
        scheduler.enqueue(ScheduledJob {
            estimated_ms: 0,
            seq: 0,
            invocation: TestInvocation {
                pkg_name: "tofu-xtask".into(),
                label: "fault-injection".into(),
                executable: PathBuf::new(),
                manifest_dir: PathBuf::new(),
                use_ram_tmp: false,
                extra_args: vec![],
            },
            ram_sub: None,
            bin_env: BTreeMap::new(),
            cert_env: None,
        });
        scheduler.close();
        let (job, alloc) = scheduler.next_job().unwrap();
        let mut log = Vec::new();
        scheduler.run_job(
            &job,
            alloc,
            |failure| report_failure(failure, &mut log).unwrap(),
            || panic!("runner fault"),
        );
        assert!(String::from_utf8(log).unwrap().contains("worker panicked"));
        let outcomes = scheduler.take_outcomes();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].label, job.invocation.label);
        assert!(!outcomes[0].ok);
        assert!(outcomes[0].stderr.is_empty());
        assert_eq!(scheduler.state.lock().unwrap().free_slots, 1);
    }

    #[test]
    fn scheduler_closes_before_join_on_producer_error() {
        let scheduler = ThreadScheduler::new(1, true);
        let fail = || -> Result<(), &'static str> {
            let _producer = Producer(&scheduler);
            Err("cargo stream interrupted")
        };
        assert!(fail().is_err());
        assert!(scheduler.state.lock().unwrap().closed);
        assert!(scheduler.next_job().is_none());
    }

    #[test]
    fn scheduler_dispatches_longest_estimated_jobs_first() {
        let sched = ThreadScheduler::new(16, true);
        let mk = |label: &str, est: u64, seq: usize| ScheduledJob {
            estimated_ms: est,
            seq,
            invocation: TestInvocation {
                pkg_name: "tofu-xtask".into(),
                label: label.into(),
                executable: PathBuf::from("/bin/true"),
                manifest_dir: PathBuf::from("/tmp"),
                use_ram_tmp: false,
                extra_args: Vec::new(),
            },
            ram_sub: None,
            bin_env: BTreeMap::new(),
            cert_env: None,
        };
        sched.enqueue(mk("fast", 50, 0));
        sched.enqueue(mk("slow", 12_000, 1));
        sched.enqueue(mk("medium", 800, 2));
        sched.close();

        let (j1, a1) = sched.next_job().unwrap();
        assert_eq!(j1.invocation.label, "slow");
        assert_eq!(a1, 5); // 16 / (1 + 2) = 5
        sched.finish_job(
            a1,
            BinaryOutcome {
                label: j1.invocation.label,
                ok: true,
                status_code: Some(0),
                elapsed: Duration::from_millis(10),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        );

        let (j2, a2) = sched.next_job().unwrap();
        assert_eq!(j2.invocation.label, "medium");
        assert_eq!(a2, 8); // 16 / (1 + 1) = 8
        sched.finish_job(
            a2,
            BinaryOutcome {
                label: j2.invocation.label,
                ok: true,
                status_code: Some(0),
                elapsed: Duration::from_millis(5),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        );

        let (j3, a3) = sched.next_job().unwrap();
        assert_eq!(j3.invocation.label, "fast");
        assert_eq!(a3, 16); // tail binary gets all 16 cores
        sched.finish_job(
            a3,
            BinaryOutcome {
                label: j3.invocation.label,
                ok: true,
                status_code: Some(0),
                elapsed: Duration::from_millis(1),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        );
        assert!(sched.next_job().is_none());
        assert_eq!(sched.take_outcomes().len(), 3);
    }

    #[test]
    fn package_bin_readiness_streams_lib_only_and_releases_on_bin_link() {
        let mut required = HashMap::new();
        let lib_only_dir = PathBuf::from("/repo/packages/tofu-contracts");
        let bin_pkg_dir = PathBuf::from("/repo/packages/tofu-cli");
        required.insert(lib_only_dir.clone(), HashSet::new());
        required.insert(bin_pkg_dir.clone(), HashSet::from(["tofu".to_owned()]));
        let mut readiness = PackageBinReadiness::from_map(required);

        // Library-only package has zero bin deps -> ready immediately!
        assert!(readiness.is_ready(&lib_only_dir));
        // Package with `tofu` bin waits until `tofu` links.
        assert!(!readiness.is_ready(&bin_pkg_dir));
        let cli_test = TestBinary {
            pkg_name: "tofu-cli".into(),
            kind: "test".into(),
            label: "tofu-cli::integration (test)".into(),
            executable: PathBuf::from("/repo/target/debug/deps/integration-1"),
            manifest_dir: bin_pkg_dir.clone(),
        };
        readiness.defer(cli_test.clone());
        assert!(readiness.record_bin("unrelated-bin").is_empty());
        let released = readiness.record_bin("tofu");
        assert_eq!(released, vec![cli_test]);
        assert!(readiness.is_ready(&bin_pkg_dir));
        assert!(readiness.drain_remaining().is_empty());
    }

    #[test]
    fn timings_cache_persists_and_merges_durations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TIMINGS_CACHE_FILE);
        assert!(load_timings_cache(&path).is_empty());
        let existing = HashMap::from([("old::lib".to_owned(), 42u64)]);
        let outcomes = vec![BinaryOutcome {
            label: "new::integration (test)".into(),
            ok: true,
            status_code: Some(0),
            elapsed: Duration::from_millis(1234),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }];
        save_timings_cache(&path, &existing, &outcomes);
        let reloaded = load_timings_cache(&path);
        assert_eq!(reloaded.get("old::lib"), Some(&42));
        assert_eq!(reloaded.get("new::integration (test)"), Some(&1234));

        // Corrupt cache file gracefully degrades to empty map.
        std::fs::write(&path, b"{corrupt").unwrap();
        assert!(load_timings_cache(&path).is_empty());
    }

    #[test]
    fn help_flag_package_bins_and_unloaded_readiness_work() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        assert_eq!(run(&["--help".into()], root).unwrap(), ExitCode::SUCCESS);
        assert!(timings_cache_path(root).ends_with(TIMINGS_CACHE_FILE));

        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let readiness = load_package_bins(root, &cargo);
        assert!(readiness.is_ready(&root.join("packages/tofu-contracts")));
        assert!(!readiness.is_ready(&root.join("packages/tofu-project")));

        let mut unloaded = PackageBinReadiness::default();
        assert!(!unloaded.is_ready(&root.join("packages/tofu-contracts")));
        let dummy = TestBinary {
            pkg_name: "tofu-xtask".into(),
            kind: "test".into(),
            label: "tofu-xtask::smoke (test)".into(),
            executable: PathBuf::from("/bin/true"),
            manifest_dir: root.join("packages/tofu-xtask"),
        };
        unloaded.defer(dummy.clone());
        assert!(unloaded.record_bin("tofu-xtask").is_empty());
        assert_eq!(unloaded.drain_remaining(), vec![dummy]);
    }
}
