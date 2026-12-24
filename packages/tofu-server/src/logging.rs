//! Minimal structured logging for the composition process.
//!
//! The server needs one bounded, dependency-free sink that is safe to call from
//! startup, request-gate and shutdown paths. It writes one line per event to
//! stderr and, when the binary supplies an explicit path, appends the same line
//! to that file. Failures to write never abort the server: stderr is the
//! operator channel, not a durable product store.
//!
//! Log verbosity is operational only. It never gates a capability or changes a
//! response.

use std::fmt::Write as _;
#[cfg(not(target_os = "linux"))]
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_front_host::{RequestErrorLog, RequestErrorRecord};

/// Bounded queue capacity for HTTP error records handed off from request
/// threads (log invariant 1: bounded non-blocking queue, durable I/O off-thread).
const REQUEST_ERROR_QUEUE_CAPACITY: usize = 1024;

/// Non-blocking sender that hands HTTP error records to the existing logger
/// receiver. Queue-full drops are counted and reported on the next accepted
/// record (one recovery checkpoint, never one log per drop).
struct RequestErrorLogger {
    tx: tokio::sync::mpsc::Sender<RequestErrorRecord>,
    dropped: AtomicU64,
}

impl RequestErrorLog for RequestErrorLogger {
    fn record(&self, mut record: RequestErrorRecord) {
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            record.dropped_since_last = dropped;
        }
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(record)) = self.tx.try_send(record)
        {
            self.dropped.fetch_add(
                record.dropped_since_last.saturating_add(1),
                Ordering::Relaxed,
            );
        }
    }
}

/// Build the HTTP error-record sender and its receiver future. The receiver
/// writes one structured line per record through the existing [`Logger`].
pub fn request_error_log(
    logger: Arc<Logger>,
) -> (
    Arc<dyn RequestErrorLog>,
    impl std::future::Future<Output = ()> + Send + 'static,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(REQUEST_ERROR_QUEUE_CAPACITY);
    let sink = Arc::new(RequestErrorLogger {
        tx,
        dropped: AtomicU64::new(0),
    });
    let receiver = async move {
        while let Some(record) = rx.recv().await {
            let level = if record.status >= 500 {
                LogLevel::Error
            } else {
                LogLevel::Warn
            };
            let mut fields = vec![
                ("request_id", record.request_id),
                ("method", record.method),
                ("route", record.route),
                ("status", record.status.to_string()),
                ("error_code", record.error_code),
                ("error_kind", record.error_kind),
                ("error_message", record.error_message),
            ];
            if record.dropped_since_last > 0 {
                fields.push(("dropped_since_last", record.dropped_since_last.to_string()));
            }
            logger.event(level, "http.request_error", &fields);
        }
    };
    (sink, receiver)
}

/// Supported verbosity levels, ordered from most to least verbose.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "debug" | "trace" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

struct FileSink {
    path: PathBuf,
    file: Mutex<std::fs::File>,
    write_failed: AtomicBool,
}

/// One process logger. Cloneable through `Arc`.
pub struct Logger {
    level: LogLevel,
    file: Option<FileSink>,
}

impl Logger {
    /// Build a logger. `file` is explicit (the binary's `--log-file`); absent
    /// means stderr only. An explicit file that cannot be opened is a startup
    /// error, never a silent downgrade.
    pub fn new(level: LogLevel, file: Option<&Path>) -> std::io::Result<Arc<Self>> {
        let file = match file {
            Some(path) => Some(FileSink {
                path: path.to_path_buf(),
                file: Mutex::new(open_log_file_nofollow(path)?),
                write_failed: AtomicBool::new(false),
            }),
            None => None,
        };
        Ok(Arc::new(Self { level, file }))
    }

    pub fn level(&self) -> LogLevel {
        self.level
    }

    /// Log one event with structured, non-secret fields.
    pub fn event(&self, level: LogLevel, event: &str, fields: &[(&str, String)]) {
        if level < self.level {
            return;
        }
        let mut line = String::with_capacity(96);
        let _ = write!(
            line,
            "ts={} level={} event={}",
            epoch_seconds(),
            level,
            event
        );
        for (key, value) in fields {
            let _ = write!(line, " {key}={}", quote_if_needed(value));
        }
        line.push('\n');
        let _ = std::io::stderr().write_all(line.as_bytes());
        if let Some(sink) = &self.file {
            let result = match sink.file.lock() {
                Ok(mut file) => file.write_all(line.as_bytes()).and_then(|()| file.flush()),
                Err(_) => Err(std::io::Error::other("log file lock poisoned")),
            };
            match result {
                Ok(()) => sink.write_failed.store(false, Ordering::Relaxed),
                Err(error) => {
                    if !sink.write_failed.swap(true, Ordering::Relaxed) {
                        let diagnostic = file_write_failure_line(&sink.path, &error);
                        let _ = std::io::stderr().write_all(diagnostic.as_bytes());
                        if !diagnostic.ends_with('\n') {
                            let _ = std::io::stderr().write_all(b"\n");
                        }
                    }
                }
            }
        }
    }

    pub fn info(&self, event: &str, fields: &[(&str, String)]) {
        self.event(LogLevel::Info, event, fields);
    }

    pub fn warn(&self, event: &str, fields: &[(&str, String)]) {
        self.event(LogLevel::Warn, event, fields);
    }

    pub fn error(&self, event: &str, fields: &[(&str, String)]) {
        self.event(LogLevel::Error, event, fields);
    }

    /// Path of the explicit log file, when one was opened. Used by the boot
    /// report so the operator can see where the auxiliary sink lives.
    pub fn file_path(&self) -> Option<&Path> {
        self.file.as_ref().map(|sink| sink.path.as_path())
    }
}

impl std::fmt::Debug for Logger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Logger")
            .field("level", &self.level)
            .field("file", &self.file.as_ref().map(|sink| &sink.path))
            .finish()
    }
}

pub(crate) fn file_write_failure_line(path: &Path, error: &std::io::Error) -> String {
    format!(
        "event=log.write_failed path={} error={error}",
        path.display()
    )
}

fn open_log_file_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(target_os = "linux")]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        open(
            path,
            OFlags::CREATE
                | OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map(std::fs::File::from)
        .map_err(std::io::Error::from)?
    };
    #[cfg(not(target_os = "linux"))]
    let file = {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "log file path is not a regular file",
                ));
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "log file path is not a regular file",
        ));
    }
    Ok(file)
}

fn epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn quote_if_needed(value: &str) -> String {
    if value.is_empty() {
        return "\"\"".to_owned();
    }
    if value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(byte, b'.' | b'_' | b'-' | b'/' | b':' | b'@' | b'+')
    }) {
        return value.to_owned();
    }
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_write_failure_line_names_path_and_error() {
        let line = file_write_failure_line(
            Path::new("/tmp/logs/app.log"),
            &std::io::Error::new(std::io::ErrorKind::StorageFull, "no space"),
        );
        assert!(line.contains("event=log.write_failed"), "{line}");
        assert!(line.contains("path=/tmp/logs/app.log"), "{line}");
        assert!(line.contains("error=no space"), "{line}");
    }

    #[test]
    fn levels_parse_and_order() {
        assert_eq!(LogLevel::parse("debug"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("WARNING"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("error"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("nope"), None);
        assert!(LogLevel::Debug < LogLevel::Info);
        assert!(LogLevel::Warn < LogLevel::Error);
    }

    #[test]
    fn values_with_spaces_are_json_quoted() {
        assert_eq!(quote_if_needed("plain-value"), "plain-value");
        assert_eq!(quote_if_needed("two words"), "\"two words\"");
        assert_eq!(quote_if_needed(""), "\"\"");
    }

    #[test]
    fn explicit_file_sink_is_reported() {
        let path = std::env::temp_dir().join(format!("tofu-server-log-{}.log", std::process::id()));
        let logger = Logger::new(LogLevel::Info, Some(&path)).expect("open log file");
        logger.info("test.event", &[("answer", "42".to_owned())]);
        assert_eq!(logger.file_path(), Some(path.as_path()));
        let text = std::fs::read_to_string(&path).expect("log file exists");
        assert!(text.contains("event=test.event"), "{text}");
        assert!(text.contains("answer=42"), "{text}");
        let _ = std::fs::remove_file(path);
    }

    #[cfg(unix)]
    #[test]
    fn explicit_file_sink_rejects_symlink_fifo_and_uses_mode_0600() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");

        // Existing symlink target must not be appended to or clobbered.
        let victim = dir.path().join("victim.log");
        std::fs::write(&victim, b"original\n").expect("write victim");
        let existing_link = dir.path().join("existing.log");
        symlink(&victim, &existing_link).expect("symlink existing");
        assert!(
            Logger::new(LogLevel::Info, Some(&existing_link)).is_err(),
            "existing symlink log file must be rejected"
        );
        assert_eq!(std::fs::read(&victim).expect("read victim"), b"original\n");

        // Dangling symlink target must not be created.
        let missing = dir.path().join("missing.log");
        let dangling_link = dir.path().join("dangling.log");
        symlink(&missing, &dangling_link).expect("symlink dangling");
        assert!(
            Logger::new(LogLevel::Info, Some(&dangling_link)).is_err(),
            "dangling symlink log file must be rejected"
        );
        assert!(!missing.exists());

        // FIFO with no reader must be rejected immediately without blocking.
        let fifo = dir.path().join("sink.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let fifo_clone = fifo.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(Logger::new(LogLevel::Info, Some(&fifo_clone)).map(|_| ()));
        });
        let res = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res,
            Err(_) => {
                #[cfg(target_os = "linux")]
                let _unblock = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                panic!("Logger::new blocked on FIFO without reader");
            }
        };
        assert!(
            res.is_err(),
            "FIFO log file without reader must be rejected"
        );

        // FIFO with an active reader must also be rejected via post-open is_file().
        #[cfg(target_os = "linux")]
        {
            let _reader = rustix::fs::open(
                &fifo,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .expect("open fifo reader");
            assert!(
                Logger::new(LogLevel::Info, Some(&fifo)).is_err(),
                "FIFO log file with reader must be rejected"
            );
        }

        // Fresh regular log file is created with mode 0o600 and appends cleanly.
        let regular = dir.path().join("server.log");
        let logger = Logger::new(LogLevel::Info, Some(&regular)).expect("open regular log");
        let mode = std::fs::symlink_metadata(&regular)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        logger.info("first", &[]);
        drop(logger);
        let reopened = Logger::new(LogLevel::Info, Some(&regular)).expect("reopen regular log");
        reopened.info("second", &[]);
        let text = std::fs::read_to_string(&regular).expect("read log");
        assert!(text.contains("event=first"), "{text}");
        assert!(text.contains("event=second"), "{text}");
    }
}
