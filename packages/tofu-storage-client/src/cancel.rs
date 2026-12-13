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
use std::sync::Mutex;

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
        for (_, stream) in self.bound.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            stream.shutdown();
        }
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
