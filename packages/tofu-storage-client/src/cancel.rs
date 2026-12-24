//! Cooperative cancellation of one call.
//!
//! No thread, timer or wire command: a caller sets the flag, and every socket
//! bound for an exchange is shut down so a blocked read returns. The pool
//! binds a session for the whole authenticated exchange — including the Hello
//! handshake, so a cold connect is cancellable too.

use std::net::{Shutdown, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Socket handle that [`Cancellation`] can shut down to wake a blocked read.
pub enum InterruptSocket {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl InterruptSocket {
    fn shutdown(&self) {
        match self {
            Self::Tcp(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }
}

impl From<TcpStream> for InterruptSocket {
    fn from(stream: TcpStream) -> Self {
        Self::Tcp(stream)
    }
}

#[cfg(unix)]
impl From<UnixStream> for InterruptSocket {
    fn from(stream: UnixStream) -> Self {
        Self::Unix(stream)
    }
}

#[derive(Default)]
pub struct Cancellation {
    cancelled: AtomicBool,
    bound: Mutex<Vec<(u64, InterruptSocket)>>,
    backoff: Condvar,
    next: std::sync::atomic::AtomicU64,
    #[cfg(feature = "async")]
    notify: tokio::sync::Notify,
}

impl Cancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        #[cfg(feature = "async")]
        self.notify.notify_waiters();
        let bound = self.bound.lock().unwrap_or_else(|p| p.into_inner());
        self.backoff.notify_all();
        for (_, stream) in bound.iter() {
            stream.shutdown();
        }
    }

    /// Use the socket registration lock to close the check-to-park race.
    pub(crate) fn wait_for_retry(&self, pause: Duration) {
        let bound = self.bound.lock().unwrap_or_else(|p| p.into_inner());
        drop(
            self.backoff
                .wait_timeout_while(bound, pause, |_| !self.is_cancelled()),
        );
    }

    #[cfg(feature = "async")]
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn bind(&self, stream: impl Into<InterruptSocket>) -> CancellationBinding<'_> {
        let stream = stream.into();
        let token = self.next.fetch_add(1, Ordering::SeqCst);
        let mut bound = self.bound.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_cancelled() {
            stream.shutdown();
        }
        bound.push((token, stream));
        CancellationBinding { owner: self, token }
    }
}

pub struct CancellationBinding<'a> {
    owner: &'a Cancellation,
    token: u64,
}

impl Drop for CancellationBinding<'_> {
    fn drop(&mut self) {
        self.owner
            .bound
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(token, _)| *token != self.token);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{mpsc, Arc};

    use super::*;

    #[test]
    fn cancel_sets_flag_idempotently_and_wakes_bound_tcp_reader() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).expect("connect");
        let (_server, _) = listener.accept().expect("accept");

        let cancel = Arc::new(Cancellation::new());
        assert!(!cancel.is_cancelled());

        let mut reader = client.try_clone().expect("clone tcp");
        let _binding = cancel.bind(client);

        let (started_tx, started_rx) = mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut buf = [0u8; 8];
            reader.read(&mut buf)
        });
        started_rx.recv().unwrap();

        cancel.cancel();
        cancel.cancel(); // idempotent repeat
        assert!(cancel.is_cancelled());

        // Shutdown wakes the blocked read with EOF (0 bytes) or an error, never hanging.
        match reader_thread.join().unwrap() {
            Ok(0) | Err(_) => {}
            Ok(n) => panic!("unexpected {n} bytes read from shutdown socket"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn bind_after_cancel_shuts_down_immediately_and_drop_unbinds() {
        // 1. Binding to an already-cancelled token shuts down the socket immediately.
        let (a, mut b) = UnixStream::pair().expect("unix pair");
        let cancel = Cancellation::new();
        cancel.cancel();
        let _binding = cancel.bind(a);
        let mut buf = [0u8; 4];
        assert_eq!(b.read(&mut buf).expect("peer sees EOF"), 0);

        // 2. Dropping a binding before cancel leaves the socket alive.
        let (c, mut d) = UnixStream::pair().expect("unix pair");
        let fresh = Cancellation::new();
        let mut writer = c.try_clone().expect("clone unix");
        let binding = fresh.bind(c);
        drop(binding);
        fresh.cancel();
        writer
            .write_all(b"ok")
            .expect("unbound socket stays writable");
        let mut out = [0u8; 2];
        d.read_exact(&mut out).expect("peer reads written bytes");
        assert_eq!(&out, b"ok");
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_cancelled_wakes_multiple_waiters_and_returns_immediately_after_cancel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let cancel = Arc::new(Cancellation::new());
            let (ready_tx, mut ready_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handles = Vec::new();
            for idx in 0..3usize {
                let c = Arc::clone(&cancel);
                let tx = ready_tx.clone();
                handles.push(tokio::spawn(async move {
                    tx.send(idx).unwrap();
                    c.cancelled().await;
                    idx
                }));
            }
            for _ in 0..3 {
                ready_rx.recv().await.unwrap();
            }
            // Yield so every spawned task registers on Notify before cancel fires.
            tokio::task::yield_now().await;
            cancel.cancel();
            let mut results = Vec::new();
            for h in handles {
                results.push(h.await.unwrap());
            }
            assert_eq!(results, vec![0, 1, 2]);
            // Already-cancelled fast path resolves immediately.
            cancel.cancelled().await;
        });
    }
}
