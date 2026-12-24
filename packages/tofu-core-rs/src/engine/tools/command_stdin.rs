//! Foreground command input. The pipe owner keeps probing and writing outside
//! the HTTP request. Only the command holding a registered request receives it.

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};

use crate::engine::cancel::CancelToken;

pub(crate) enum StdinInput {
    Line(String),
    Eof,
}

struct PendingInput {
    occurrence: Arc<()>,
    sender: mpsc::Sender<StdinInput>,
    turn_cancel: CancelToken,
    interrupt: CancelToken,
    on_wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
pub(crate) struct CommandStdinRegistry {
    pending: Mutex<HashMap<(u64, String), PendingInput>>,
}

impl CommandStdinRegistry {
    pub(super) fn open(
        self: &Arc<Self>,
        owner: u64,
        id: String,
        turn_cancel: &CancelToken,
        interrupt: &CancelToken,
        on_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Option<StdinWaiter> {
        let (sender, receiver) = mpsc::channel();
        let key = (owner, id);
        let mut live = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let std::collections::hash_map::Entry::Vacant(entry) = live.entry(key.clone()) else {
            return None;
        };
        let occurrence = Arc::new(());
        entry.insert(PendingInput {
            occurrence: Arc::clone(&occurrence),
            sender,
            turn_cancel: turn_cancel.clone(),
            interrupt: interrupt.clone(),
            on_wake,
        });
        Some(StdinWaiter {
            registry: Arc::clone(self),
            key,
            occurrence,
            receiver,
        })
    }

    pub(crate) fn respond(&self, owner: u64, id: &str, input: StdinInput) -> bool {
        let mut live = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some(request) = live.remove(&(owner, id.to_owned())) else {
            return false;
        };
        drop(live);
        let delivered = !request.turn_cancel.is_cancelled()
            && !request.interrupt.is_cancelled()
            && request.sender.send(input).is_ok();
        if delivered {
            if let Some(wake) = request.on_wake {
                wake();
            }
        }
        delivered
    }
}

pub(super) struct StdinWaiter {
    registry: Arc<CommandStdinRegistry>,
    key: (u64, String),
    occurrence: Arc<()>,
    receiver: mpsc::Receiver<StdinInput>,
}

impl StdinWaiter {
    fn id(&self) -> &str {
        &self.key.1
    }
}

impl Drop for StdinWaiter {
    fn drop(&mut self) {
        let mut pending = self
            .registry
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending
            .get(&self.key)
            .is_some_and(|request| Arc::ptr_eq(&request.occurrence, &self.occurrence))
        {
            pending.remove(&self.key);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io::{self, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::process::ChildStdin;
    use std::thread;

    #[derive(Debug, PartialEq, Eq)]
    enum Reader {
        None,
        Interactive,
        StreamConsumer,
        Unavailable,
    }

    // Commands historically treated as data readers. An inherited stdin pipe
    // must give them EOF without opening a question in the conversation.
    fn stream_consumer(name: &str) -> bool {
        matches!(
            name,
            "rg" | "grep"
                | "egrep"
                | "fgrep"
                | "ag"
                | "ack"
                | "sort"
                | "uniq"
                | "wc"
                | "head"
                | "tail"
                | "cat"
                | "tac"
                | "rev"
                | "awk"
                | "gawk"
                | "mawk"
                | "sed"
                | "tr"
                | "cut"
                | "paste"
                | "join"
                | "xargs"
                | "tee"
                | "comm"
                | "diff"
                | "patch"
                | "jq"
                | "yq"
                | "csvtool"
                | "column"
                | "md5sum"
                | "sha256sum"
                | "sha1sum"
                | "base64"
                | "less"
                | "more"
                | "bat"
                | "hexdump"
                | "xxd"
                | "od"
                | "perl"
                | "ruby"
        )
    }

    fn fd_zero_read(syscall: &str) -> bool {
        let mut fields = syscall.split_ascii_whitespace();
        let Some(number) = fields
            .next()
            .and_then(|value| value.parse::<libc::c_long>().ok())
        else {
            return false;
        };
        matches!(number, libc::SYS_read | libc::SYS_readv)
            && fields
                .next()
                .and_then(|value| u64::from_str_radix(value.trim_start_matches("0x"), 16).ok())
                == Some(0)
    }

    fn scan_readers(root: u32, pipe: u64) -> Reader {
        let mut processes = vec![root];
        let mut visited = std::collections::HashSet::new();
        let mut result = Reader::None;
        while let Some(pid) = processes.pop() {
            if !visited.insert(pid) {
                continue;
            }
            let Ok(threads) = fs::read_dir(format!("/proc/{pid}/task")) else {
                continue;
            };
            for thread in threads.flatten() {
                let task = thread.path();
                if let Ok(children) = fs::read_to_string(task.join("children")) {
                    processes.extend(
                        children
                            .split_ascii_whitespace()
                            .filter_map(|word| word.parse::<u32>().ok()),
                    );
                }
                let same_pipe =
                    fs::metadata(task.join("fd/0")).is_ok_and(|metadata| metadata.ino() == pipe);
                if !same_pipe {
                    continue;
                }
                let reading = match fs::read_to_string(task.join("syscall")) {
                    Ok(syscall) => fd_zero_read(&syscall),
                    Err(error)
                        if pid == root && error.kind() == io::ErrorKind::PermissionDenied =>
                    {
                        return Reader::Unavailable;
                    }
                    Err(_) => false,
                };
                if reading {
                    let comm = fs::read_to_string(task.join("comm")).unwrap_or_default();
                    if !stream_consumer(comm.trim()) {
                        return Reader::Interactive;
                    }
                    result = Reader::StreamConsumer;
                }
            }
        }
        result
    }

    // Procfs can stall. This thread owns only the immutable probe identity;
    // dropping the pipe owner closes its channel even with a sample in flight.
    struct Probe {
        request: mpsc::Sender<()>,
        samples: mpsc::Receiver<Reader>,
        measuring: bool,
    }

    impl Probe {
        fn start(pid: u32, pipe: u64, on_wake: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
            let (request, requests) = mpsc::channel();
            let (results, samples) = mpsc::channel();
            thread::Builder::new()
                .name("command-stdin-probe".into())
                .spawn(move || {
                    while requests.recv().is_ok() {
                        let sample = scan_readers(pid, pipe);
                        let notify = !matches!(sample, Reader::None);
                        if results.send(sample).is_err() {
                            break;
                        }
                        if notify {
                            on_wake();
                        }
                    }
                })
                .ok()?;
            Some(Self {
                request,
                samples,
                measuring: false,
            })
        }

        fn sample(&mut self) -> Result<Option<Reader>, mpsc::TryRecvError> {
            if !self.measuring {
                self.request
                    .send(())
                    .map_err(|_| mpsc::TryRecvError::Disconnected)?;
                self.measuring = true;
            }
            match self.samples.try_recv() {
                Ok(reader) => {
                    self.measuring = false;
                    Ok(Some(reader))
                }
                Err(mpsc::TryRecvError::Empty) => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    pub(in crate::engine::tools) struct CommandInput {
        pipe: ChildStdin,
        pid: u32,
        ino: u64,
        on_wake: Arc<dyn Fn() + Send + Sync>,
        probe: Option<Probe>,
        awaiting_prompt: bool,
        next_id: u64,
        waiting: Option<StdinWaiter>,
        confirmation: Option<mpsc::Receiver<bool>>,
        bytes: Vec<u8>,
        written: usize,
    }

    impl CommandInput {
        pub(in crate::engine::tools) fn start(
            pipe: ChildStdin,
            pid: u32,
            on_wake: Arc<dyn Fn() + Send + Sync>,
        ) -> io::Result<Self> {
            let fd = pipe.as_raw_fd();
            // SAFETY: both calls use the live descriptor owned by ChildStdin.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags == -1
                || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
            {
                return Err(io::Error::last_os_error());
            }
            let ino = fs::metadata(format!("/proc/self/fd/{fd}"))?.ino();
            Ok(Self {
                pipe,
                pid,
                ino,
                on_wake,
                probe: None,
                awaiting_prompt: false,
                next_id: 0,
                waiting: None,
                confirmation: None,
                bytes: Vec::new(),
                written: 0,
            })
        }

        pub(in crate::engine::tools) fn is_waiting(&self) -> bool {
            self.awaiting_prompt || self.waiting.is_some() || !self.bytes.is_empty()
        }

        /// Draining an observed prompt and receiving human input both wake
        /// the foreground loop directly. Confirmation and writes need polling.
        pub(in crate::engine::tools) fn can_park(&self) -> bool {
            self.awaiting_prompt
                || (self.waiting.is_some() && self.confirmation.is_none() && self.bytes.is_empty())
        }

        fn pipe_empty(&self) -> bool {
            let mut pending: libc::c_int = 0;
            // SAFETY: ioctl writes a c_int to the supplied live stack address.
            let result =
                unsafe { libc::ioctl(self.pipe.as_raw_fd(), libc::FIONREAD, &mut pending) };
            result == 0 && pending == 0
        }

        /// Returns false when the caller must close the pipe.
        pub(in crate::engine::tools) fn tick(
            &mut self,
            events: &mut super::super::command::CommandInputEvents<'_>,
            cancel: &CancelToken,
            interrupt: &CancelToken,
        ) -> bool {
            if let Some(confirmation) = &self.confirmation {
                match confirmation.try_recv() {
                    Ok(true) => self.confirmation = None,
                    Err(mpsc::TryRecvError::Empty) => return true,
                    Ok(false) | Err(mpsc::TryRecvError::Disconnected) => return false,
                }
            }
            if let Some(waiter) = &self.waiting {
                let reply = match waiter.receiver.try_recv() {
                    Ok(reply) => reply,
                    Err(mpsc::TryRecvError::Empty) => return true,
                    Err(mpsc::TryRecvError::Disconnected) => return false,
                };
                (events.publish)(
                    "stdin_resolved",
                    serde_json::json!({"stdinId": waiter.id()}),
                );
                self.waiting = None;
                match reply {
                    StdinInput::Eof => return false,
                    StdinInput::Line(line) => {
                        self.bytes = line.into_bytes();
                        if self.bytes.last() != Some(&b'\n') {
                            self.bytes.push(b'\n');
                        }
                    }
                }
            }

            if !self.bytes.is_empty() {
                match self.pipe.write(&self.bytes[self.written..]) {
                    Ok(0) => return false,
                    Ok(count) => self.written += count,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        return true
                    }
                    Err(_) => return false,
                }
                if self.written == self.bytes.len() {
                    self.bytes.clear();
                    self.written = 0;
                }
                return true;
            }

            if !self.pipe_empty() {
                return true;
            }
            let probe = match self.probe.as_mut() {
                Some(probe) => probe,
                None => {
                    let Some(started) = Probe::start(self.pid, self.ino, Arc::clone(&self.on_wake))
                    else {
                        return false;
                    };
                    self.probe.insert(started)
                }
            };
            let sample = if self.awaiting_prompt {
                Ok(Some(Reader::Interactive))
            } else {
                probe.sample()
            };
            match sample {
                Ok(Some(Reader::StreamConsumer | Reader::Unavailable)) | Err(_) => false,
                Ok(Some(Reader::Interactive)) if self.pipe_empty() => {
                    let Some(prompt) = (events.take_prompt)() else {
                        self.awaiting_prompt = true;
                        return true;
                    };
                    self.awaiting_prompt = false;
                    self.next_id += 1;
                    let digest =
                        Sha256::digest(format!("{}:{}", events.operation_id, self.next_id));
                    let id = format!("stdin_{digest:x}");
                    let Some(waiter) = events.registry.open(
                        events.owner,
                        id.clone(),
                        cancel,
                        interrupt,
                        Some(Arc::clone(&self.on_wake)),
                    ) else {
                        return false;
                    };
                    let Some(confirmation) = (events.publish)(
                        "stdin_request",
                        serde_json::json!({"stdinId": id, "prompt":prompt}),
                    ) else {
                        return false;
                    };
                    match confirmation.try_recv() {
                        Ok(true) => self.confirmation = None,
                        Err(mpsc::TryRecvError::Empty) => self.confirmation = Some(confirmation),
                        Ok(false) | Err(mpsc::TryRecvError::Disconnected) => return false,
                    }
                    self.waiting = Some(waiter);
                    true
                }
                Ok(_) => true,
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use linux::CommandInput;
