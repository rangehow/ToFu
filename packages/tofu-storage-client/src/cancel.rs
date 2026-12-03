//! Cooperative cancellation of one call.
//!
//! No thread, timer or wire command: a caller sets the flag, and every socket
//! bound for an exchange is shut down so a blocked read returns. The pool
//! binds a session for the whole authenticated exchange — including the Hello
//! handshake, so a cold connect is cancellable too.

use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[derive(Default)]
pub struct Cancellation {
    cancelled: AtomicBool,
    bound: Mutex<Vec<(u64, TcpStream)>>,
    next: std::sync::atomic::AtomicU64,
}

impl Cancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        for (_, stream) in self.bound.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn bind(&self, stream: TcpStream) -> CancellationBinding<'_> {
        let token = self.next.fetch_add(1, Ordering::SeqCst);
        let mut bound = self.bound.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_cancelled() {
            let _ = stream.shutdown(Shutdown::Both);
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
