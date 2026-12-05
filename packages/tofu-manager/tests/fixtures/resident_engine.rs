//! A standalone native fixture for the manager's fork and lease contracts.
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

static STOPPED: AtomicBool = AtomicBool::new(false);
const POLL: Duration = Duration::from_millis(10);

// The resident manager's fixture runs on Linux and handles SIGTERM.
extern "C" {
    fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
}

extern "C" fn terminate(_: i32) {
    STOPPED.store(true, Ordering::Relaxed);
}

fn field<'a>(document: &'a str, name: &str) -> &'a str {
    let prefix = format!("\"{name}\": ");
    document
        .lines()
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("missing {name}"))
        .trim_end_matches(',')
        .trim_matches('"')
}

fn publish(path: &Path, starting: &str, state: &str) -> io::Result<()> {
    let next = starting.replacen(
        "\"state\": \"starting\"",
        &format!("\"state\": \"{state}\""),
        1,
    );
    assert_ne!(next, starting);
    let temporary = path.with_extension("fixture.tmp");
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    output.write_all(next.as_bytes())?;
    output.sync_all()?;
    fs::rename(temporary, path)
}

fn main() {
    let mut argv = env::args().skip(1);
    let mode = argv.next().unwrap();
    if mode == "hold-lease" {
        let lease: i32 = argv.next().unwrap().parse().unwrap();
        let _lease = unsafe { File::from_raw_fd(lease) };
        let gate = PathBuf::from(argv.next().unwrap());
        let deadline = Instant::now() + Duration::from_secs(20);
        while !gate.is_file() {
            assert!(Instant::now() < deadline, "test did not release the lease");
            thread::sleep(POLL);
        }
        return;
    }
    assert_eq!(mode, "serve");
    let mut args = BTreeMap::new();
    while let Some(flag) = argv.next() {
        args.insert(flag, argv.next().unwrap());
    }
    let state = Path::new(&args["--state-file"]);
    let manager_fd = args["--manager-fd"].parse().unwrap();
    let lease_fd = args["--lease-fd"].parse().unwrap();
    let manager = unsafe { File::from_raw_fd(manager_fd) };
    let lease = unsafe { File::from_raw_fd(lease_fd) };

    // A first read must see the exact identity before this process ever publishes.
    let starting = fs::read_to_string(state).unwrap();
    assert_eq!(field(&starting, "format"), "tofu.execution-service/v1");
    assert_eq!(field(&starting, "implementation"), "rust");
    assert_eq!(field(&starting, "state"), "starting");
    assert_eq!(field(&starting, "serviceId"), args["--service-id"]);
    assert_eq!(field(&starting, "pid"), process::id().to_string());
    assert_eq!(field(&starting, "managerPid"), args["--manager-pid"]);
    assert_eq!(
        field(&starting, "managerStartTime"),
        args["--manager-start"]
    );
    let pipe = manager.metadata().unwrap();
    assert!(pipe.file_type().is_fifo());
    assert_eq!(field(&starting, "device"), pipe.dev().to_string());
    assert_eq!(field(&starting, "inode"), pipe.ino().to_string());
    assert!(lease.metadata().unwrap().is_file());

    // Model a fork that retained the open file description past the engine's exit.
    let _holder = Command::new(env::current_exe().unwrap())
        .arg("hold-lease")
        .arg(lease_fd.to_string())
        .arg(state.with_file_name("release-engine-lease"))
        .spawn()
        .unwrap();
    const SIGTERM: i32 = 15;
    assert_ne!(unsafe { signal(SIGTERM, terminate) }, usize::MAX);
    let (closed, events) = mpsc::channel();
    thread::spawn(move || {
        io::copy(&mut &manager, &mut io::sink()).unwrap();
        let _ = closed.send(());
    });
    publish(state, &starting, "ready").unwrap();

    while !STOPPED.load(Ordering::Relaxed) {
        match events.recv_timeout(POLL) {
            Ok(()) => {
                fs::remove_file(state).unwrap();
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("manager watch failed"),
        }
    }
    publish(state, &starting, "stopped").unwrap();
}
