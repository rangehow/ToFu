//! Demand-created numeric-loopback acceptor for authenticated storage.v2 connections.
//!
//! The accept loop owns no storage semantics. It enforces network locality,
//! socket and connection lifetimes, then delegates each admitted stream to the
//! storage.v2 connection loop while locking the authority for one request only.

use std::io::{self, BufReader, IoSlice, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::authority::AuthorityDatabase;
use crate::authority_gc::AuthorityGarbageCollectionBudget;
use crate::generated_storage_v2::{
    MAX_ACCEPT_POLL_MILLISECONDS, MAX_CONNECTION_REUSE_TARGET, MAX_CONNECTION_STACK_BYTES,
    MAX_IO_TIMEOUT_MILLISECONDS, MAX_SESSION_IDLE_TIMEOUT_MILLISECONDS, MIN_CONNECTION_STACK_BYTES,
};
use crate::server::{
    serve_connection_multiplexed, ConnectionMetrics, DispatchWorkerPool, FrameAdmissionBudget,
    OwnedStorageV2Stores, StorageV2Authenticator, StorageV2Stores, DEFAULT_SESSION_IDLE_TIMEOUT,
};
use crate::turn_search_projection::TurnSearchProjection;

/// Read end of the inherited, nonblocking, empty parent-liveness pipe.
///
/// The parent keeps its write end open and never writes bytes. EOF is the only
/// normal shutdown signal, so credentials and control messages cannot leak
/// through this lifecycle channel.
#[derive(Debug)]
pub struct ParentLease<R> {
    reader: R,
}

impl<R: Read> ParentLease<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    pub fn poll_alive(&mut self) -> io::Result<bool> {
        let mut byte = [0_u8; 1];
        loop {
            match self.reader.read(&mut byte) {
                Ok(0) => return Ok(false),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "storage.v2 parent lease pipe must remain empty",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(error) => return Err(error),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopbackListenerConfig {
    /// Initial worker-registry allocation hint, never an active count quota.
    pub initial_connection_reservations: usize,
    /// Mid-frame socket I/O bound: once the first byte of a frame arrives the
    /// rest must land inside this budget, bounding a wedged peer. Between
    /// frames the same socket timeout marks an *idle* session instead.
    pub io_timeout: Duration,
    /// Budget for retiring a session that stays idle between frames. Healthy
    /// pooled client sessions idle far longer than `io_timeout`, so idle
    /// waits re-arm until this budget lapses; the close then happens at a
    /// frame boundary, where the peer observes a clean EOF.
    pub idle_timeout: Duration,
    pub accept_poll_interval: Duration,
    pub connection_stack_bytes: usize,
}

impl Default for LoopbackListenerConfig {
    fn default() -> Self {
        Self {
            initial_connection_reservations: MAX_CONNECTION_REUSE_TARGET,
            io_timeout: Duration::from_secs(30),
            idle_timeout: DEFAULT_SESSION_IDLE_TIMEOUT,
            accept_poll_interval: Duration::from_millis(25),
            connection_stack_bytes: 1024 * 1024,
        }
    }
}

impl LoopbackListenerConfig {
    fn validate(self) -> io::Result<Self> {
        if self.initial_connection_reservations == 0
            || self.initial_connection_reservations > MAX_CONNECTION_REUSE_TARGET
        {
            return Err(invalid_input("invalid storage.v2 connection capacity"));
        }
        if self.io_timeout.is_zero()
            || self.io_timeout > Duration::from_millis(MAX_IO_TIMEOUT_MILLISECONDS)
        {
            return Err(invalid_input("invalid storage.v2 socket I/O timeout"));
        }
        if self.idle_timeout < self.io_timeout
            || self.idle_timeout > Duration::from_millis(MAX_SESSION_IDLE_TIMEOUT_MILLISECONDS)
        {
            return Err(invalid_input("invalid storage.v2 session idle timeout"));
        }
        if self.accept_poll_interval.is_zero()
            || self.accept_poll_interval > Duration::from_millis(MAX_ACCEPT_POLL_MILLISECONDS)
        {
            return Err(invalid_input("invalid storage.v2 accept poll interval"));
        }
        if !(MIN_CONNECTION_STACK_BYTES..=MAX_CONNECTION_STACK_BYTES)
            .contains(&self.connection_stack_bytes)
        {
            return Err(invalid_input("invalid storage.v2 connection stack size"));
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopbackListenerMetrics {
    pub accepted_connections: u64,
    pub rejected_connections: u64,
    pub completed_connections: u64,
    pub failed_connections: u64,
    pub active_connections: usize,
    pub peak_active_connections: usize,
    pub request_frames: u64,
    pub response_frames: u64,
}

#[derive(Debug, Default)]
struct ListenerState {
    metrics: LoopbackListenerMetrics,
}

#[derive(Clone, Debug)]
pub struct LoopbackListenerObserver {
    shared: Arc<Mutex<ListenerState>>,
}

impl LoopbackListenerObserver {
    pub fn metrics(&self) -> io::Result<LoopbackListenerMetrics> {
        self.shared
            .lock()
            .map(|state| state.metrics)
            .map_err(|_| io::Error::other("storage.v2 listener metrics are poisoned"))
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn current_uid() -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata("/proc/self")?.uid())
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn current_uid() -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "current UID lookup without /proc/self is unsupported",
    ))
}

#[cfg(unix)]
fn verify_private_unix_dir(dir: &Path, require_rwx: bool) -> io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unix socket parent is not a directory",
        ));
    }
    if meta.uid() != current_uid()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unix socket directory is not owned by the current user",
        ));
    }
    let mode_ok = if require_rwx {
        meta.mode() & 0o777 == 0o700
    } else {
        meta.mode() & 0o077 == 0
    };
    if !mode_ok {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unix socket directory must be mode 0700",
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn ensure_private_unix_dir_inner(dir: &Path, allow_tighten_existing: bool) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    let created = match builder.create(dir) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error),
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unix socket parent is not a directory",
        ));
    }
    if meta.uid() != current_uid()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unix socket directory is not owned by the current user",
        ));
    }
    if created || (allow_tighten_existing && meta.mode() & 0o777 != 0o700) {
        if created && meta.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unix socket directory must be mode 0700",
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    verify_private_unix_dir(dir, true)?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn ensure_private_unix_dir(dir: &Path) -> io::Result<()> {
    ensure_private_unix_dir_inner(dir, false)
}

#[cfg(unix)]
fn temp_dir_ancestry(parent: &Path) -> Option<PathBuf> {
    let temp = std::env::temp_dir();
    if parent != temp && parent.starts_with(&temp) {
        return Some(temp);
    }
    let canonical_temp = std::fs::canonicalize(&temp).ok()?;
    if parent != canonical_temp && parent.starts_with(&canonical_temp) {
        return Some(canonical_temp);
    }
    None
}

#[cfg(unix)]
fn verify_temp_intermediate_ancestors(temp_root: &Path, parent: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let rel = parent
        .strip_prefix(temp_root)
        .map_err(|_| invalid_input("Unix socket parent escaped temp_dir"))?;
    let components: Vec<_> = rel.components().collect();
    if components
        .iter()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(invalid_input(
            "Unix socket parent must not contain traversal",
        ));
    }
    if components.len() <= 1 {
        return Ok(());
    }
    let uid = current_uid()?;
    let mut cursor = temp_root.to_path_buf();
    for component in &components[..components.len() - 1] {
        cursor.push(component);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&cursor)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unix socket ancestor under temp_dir must be owned and non-writable by others",
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Debug)]
struct UnixSocketGuard(PathBuf);

#[cfg(unix)]
impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::FileTypeExt;
        if std::fs::symlink_metadata(&self.0).is_ok_and(|meta| meta.file_type().is_socket()) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[derive(Debug)]
pub struct LoopbackServer {
    listener: TcpListener,
    #[cfg(unix)]
    unix_listener: Option<UnixListener>,
    #[cfg(unix)]
    unix_socket_path: Option<UnixSocketGuard>,
    config: LoopbackListenerConfig,
    shared: Arc<Mutex<ListenerState>>,
}

impl LoopbackServer {
    pub fn bind(address: SocketAddr, config: LoopbackListenerConfig) -> io::Result<Self> {
        if !address.ip().is_loopback() {
            return Err(invalid_input(
                "storage.v2 listener requires a numeric loopback address",
            ));
        }
        let config = config.validate()?;
        let listener = bind_with_port_recovery(
            address,
            TcpListener::bind,
            || {
                #[cfg(target_os = "linux")]
                {
                    std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
                        .ok()
                        .and_then(|value| parse_ephemeral_port_range(&value))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    None
                }
            },
            || uuid::Uuid::new_v4().as_u128() as u32,
        )?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            #[cfg(unix)]
            unix_listener: None,
            #[cfg(unix)]
            unix_socket_path: None,
            config,
            shared: Arc::default(),
        })
    }

    /// Attach a local `AF_UNIX` stream listener (`0600` mode, same-UID peer
    /// credential verification) alongside loopback TCP so local clients bypass
    /// the TCP loopback stack and ephemeral port pool.
    #[cfg(unix)]
    pub fn with_unix_socket(mut self, path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if let Some(temp_root) = temp_dir_ancestry(parent) {
                verify_temp_intermediate_ancestors(&temp_root, parent)?;
                // Verify non-symlink, same-UID ownership, and tighten a
                // pre-existing user-owned temp dir (e.g. `tempfile::tempdir()`)
                // to `0700` via the `O_NOFOLLOW` descriptor before `bind()`;
                // `daemon.rs` additionally enforces strict refusal on existing
                // non-`0700` `tofu-db-{uid}-{short_id}` directories first.
                ensure_private_unix_dir_inner(parent, true)?;
            } else {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(parent)?;
                let opened = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(parent)?;
                if !opened.metadata()?.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Unix socket parent is not a directory",
                    ));
                }
            }
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(invalid_input("refusing to bind Unix socket over a symlink"));
                }
                if !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "refusing to replace non-socket entry at Unix socket path",
                    ));
                }
                std::fs::remove_file(&path)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let unix = UnixListener::bind(&path)?;
        let guard = UnixSocketGuard(path);
        std::fs::set_permissions(&guard.0, std::fs::Permissions::from_mode(0o600))?;
        unix.set_nonblocking(true)?;
        self.unix_listener = Some(unix);
        self.unix_socket_path = Some(guard);
        Ok(self)
    }

    /// Bound `AF_UNIX` socket path, if attached.
    #[cfg(unix)]
    pub fn unix_socket_path(&self) -> Option<&Path> {
        self.unix_socket_path.as_ref().map(|g| g.0.as_path())
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn observer(&self) -> LoopbackListenerObserver {
        LoopbackListenerObserver {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn run(
        self,
        database: Arc<Mutex<AuthorityDatabase>>,
        authenticator: Arc<StorageV2Authenticator>,
        frame_budget: FrameAdmissionBudget,
        parent_lease_alive: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<LoopbackListenerMetrics> {
        self.run_with_search(
            database,
            None,
            authenticator,
            frame_budget,
            parent_lease_alive,
        )
    }

    pub fn run_with_search(
        self,
        database: Arc<Mutex<AuthorityDatabase>>,
        search_projection: Option<Arc<Mutex<TurnSearchProjection>>>,
        authenticator: Arc<StorageV2Authenticator>,
        frame_budget: FrameAdmissionBudget,
        parent_lease_alive: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<LoopbackListenerMetrics> {
        self.run_with_search_and_gc_budget(
            database,
            search_projection,
            authenticator,
            frame_budget,
            AuthorityGarbageCollectionBudget::conservative(),
            None,
            crate::control_ops::ControlObservers::default(),
            std::sync::Arc::new(crate::rotation_barrier::RotationBarrier::new()),
            parent_lease_alive,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_with_search_and_gc_budget(
        self,
        database: Arc<Mutex<AuthorityDatabase>>,
        search_projection: Option<Arc<Mutex<TurnSearchProjection>>>,
        authenticator: Arc<StorageV2Authenticator>,
        frame_budget: FrameAdmissionBudget,
        authority_gc_budget: AuthorityGarbageCollectionBudget,
        wal_barrier: Option<crate::wal::WalBarrier>,
        control_observers: crate::control_ops::ControlObservers,
        rotation_barrier: std::sync::Arc<crate::rotation_barrier::RotationBarrier>,
        parent_lease_alive: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<LoopbackListenerMetrics> {
        self.run_with_published_queries(
            database,
            search_projection,
            authenticator,
            frame_budget,
            authority_gc_budget,
            wal_barrier,
            control_observers,
            rotation_barrier,
            None,
            parent_lease_alive,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_with_published_queries(
        mut self,
        database: Arc<Mutex<AuthorityDatabase>>,
        search_projection: Option<Arc<Mutex<TurnSearchProjection>>>,
        authenticator: Arc<StorageV2Authenticator>,
        frame_budget: FrameAdmissionBudget,
        authority_gc_budget: AuthorityGarbageCollectionBudget,
        wal_barrier: Option<crate::wal::WalBarrier>,
        control_observers: crate::control_ops::ControlObservers,
        rotation_barrier: std::sync::Arc<crate::rotation_barrier::RotationBarrier>,
        published_queries: Option<crate::authority::PublishedQueryView>,
        mut parent_lease_alive: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<LoopbackListenerMetrics> {
        let mut workers = Vec::with_capacity(self.config.initial_connection_reservations);
        let mut terminal_error = None;
        let stopping = Arc::new(AtomicBool::new(false));
        let (authority_admission, worker_control) = {
            let guard = database
                .lock()
                .map_err(|_| io::Error::other("authority poisoned"))?;
            (guard.authority_admission(), guard.worker_control.clone())
        };
        let checkpoint_control = crate::daemon_checkpoint::DaemonCheckpointControl::new(
            database.clone(),
            authenticator.scope(),
            stopping.clone(),
        );
        let published_search = search_projection
            .as_ref()
            .map(|projection| {
                let guard = projection
                    .lock()
                    .map_err(|_| io::Error::other("search projection poisoned"))?;
                let view = guard.published_view();
                if let Some(queries) = &published_queries {
                    view.configure_cache_capacity(queries.query_cache_capacity());
                }
                Ok::<_, io::Error>(view)
            })
            .transpose()?;
        let owned_stores = {
            let mut stores = StorageV2Stores::new(&database, search_projection.as_deref())
                .with_authority_gc_budget(authority_gc_budget)
                .with_authority_admission(authority_admission)
                .with_control_observers(control_observers)
                .with_checkpoint_control(checkpoint_control)
                .with_worker_control(Arc::clone(&worker_control), authenticator.scope())
                .with_rotation_barrier(rotation_barrier);
            if let Some(view) = published_queries {
                stores = stores.with_published_queries(view);
            }
            if let Some(view) = published_search {
                stores = stores.with_published_search(view);
            }
            if let Some(barrier) = wal_barrier {
                stores = stores.with_wal_barrier(barrier);
            }
            Arc::new(OwnedStorageV2Stores::new(
                Arc::clone(&database),
                search_projection.clone(),
                stores.into_bindings(),
            ))
        };
        let dispatch_pool =
            DispatchWorkerPool::new(self.config.connection_stack_bytes, self.config.idle_timeout);
        loop {
            match parent_lease_alive() {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    terminal_error = Some(error);
                    break;
                }
            }
            if let Err(error) = reap_finished_workers(&mut workers) {
                terminal_error = Some(error);
                break;
            }
            // Release reconstructible burst registry storage once every
            // owned connection has finished; active workers are never evicted.
            if workers.is_empty()
                && workers.capacity() > self.config.initial_connection_reservations
            {
                workers.shrink_to(self.config.initial_connection_reservations);
            }
            let mut accepted_any = false;
            match accept_connection(|| self.listener.accept()) {
                Ok(Some((stream, peer))) => {
                    accepted_any = true;
                    if !peer.ip().is_loopback() {
                        if let Err(error) = record_rejection(&self.shared) {
                            terminal_error = Some(error);
                            break;
                        }
                        continue;
                    }
                    let ownership = match ConnectionOwnership::acquire(&self.shared) {
                        Ok(ownership) => ownership,
                        Err(error) => {
                            terminal_error = Some(error);
                            break;
                        }
                    };
                    if let Err(error) = configure_stream(&stream, self.config.io_timeout) {
                        terminal_error = Some(error);
                        break;
                    }
                    let socket = ConnectionSocket::Tcp(Arc::new(stream));
                    match spawn_connection_worker(
                        socket,
                        ownership,
                        &self.config,
                        &owned_stores,
                        &authenticator,
                        &frame_budget,
                        &dispatch_pool,
                        &stopping,
                    ) {
                        Ok(worker) => workers.push(worker),
                        Err(error) => {
                            terminal_error = Some(error);
                            break;
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    terminal_error = Some(error);
                    break;
                }
            }
            #[cfg(unix)]
            if let Some(ref unix_listener) = self.unix_listener {
                match accept_connection(|| unix_listener.accept()) {
                    Ok(Some((stream, _peer))) => {
                        accepted_any = true;
                        if !verify_unix_peer_same_uid(&stream) {
                            if let Err(error) = record_rejection(&self.shared) {
                                terminal_error = Some(error);
                                break;
                            }
                            continue;
                        }
                        let ownership = match ConnectionOwnership::acquire(&self.shared) {
                            Ok(ownership) => ownership,
                            Err(error) => {
                                terminal_error = Some(error);
                                break;
                            }
                        };
                        if let Err(error) = configure_unix_stream(&stream, self.config.io_timeout) {
                            terminal_error = Some(error);
                            break;
                        }
                        let socket = ConnectionSocket::Unix(Arc::new(stream));
                        match spawn_connection_worker(
                            socket,
                            ownership,
                            &self.config,
                            &owned_stores,
                            &authenticator,
                            &frame_budget,
                            &dispatch_pool,
                            &stopping,
                        ) {
                            Ok(worker) => workers.push(worker),
                            Err(error) => {
                                terminal_error = Some(error);
                                break;
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        terminal_error = Some(error);
                        break;
                    }
                }
            }
            if !accepted_any {
                #[cfg(unix)]
                let wait_res = wait_for_connection_dual(
                    &self.listener,
                    self.unix_listener.as_ref(),
                    self.config.accept_poll_interval,
                );
                #[cfg(not(unix))]
                let wait_res =
                    wait_for_connection(&self.listener, self.config.accept_poll_interval);
                if let Err(error) = wait_res {
                    terminal_error = Some(error);
                    break;
                }
            }
        }
        let observer = self.observer();
        #[cfg(unix)]
        {
            drop(self.unix_listener.take());
            drop(self.unix_socket_path.take());
        }
        drop(self.listener);
        stopping.store(true, Ordering::Release);
        worker_control.close();
        // Waking a blocked read does not interrupt an admitted commit or its
        // response write. Every worker still joins before authority teardown.
        for connection in &workers {
            if let Err(error) = connection.socket.shutdown(Shutdown::Read) {
                if error.kind() != io::ErrorKind::NotConnected && terminal_error.is_none() {
                    terminal_error = Some(error);
                }
            }
        }
        for connection in workers {
            if connection.worker.join().is_err() && terminal_error.is_none() {
                terminal_error = Some(io::Error::other("storage.v2 connection worker panicked"));
            }
        }
        dispatch_pool.close_and_join();
        if let Some(error) = terminal_error {
            return Err(error);
        }
        observer.metrics()
    }

    pub fn run_with_parent_lease<R: Read>(
        self,
        database: Arc<Mutex<AuthorityDatabase>>,
        authenticator: Arc<StorageV2Authenticator>,
        frame_budget: FrameAdmissionBudget,
        mut parent_lease: ParentLease<R>,
    ) -> io::Result<LoopbackListenerMetrics> {
        self.run(database, authenticator, frame_budget, || {
            parent_lease.poll_alive()
        })
    }
}

// Readiness wakes immediately for new connections on either loopback TCP or
// optional `AF_UNIX`. The timeout only bounds parent-lease observation; it
// must not become a per-request latency floor.
#[cfg(all(unix, test))]
fn wait_for_connection(listener: &TcpListener, timeout: Duration) -> io::Result<()> {
    wait_for_connection_dual(listener, None, timeout)
}

#[cfg(unix)]
fn wait_for_connection_dual(
    listener: &TcpListener,
    unix_listener: Option<&UnixListener>,
    timeout: Duration,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut descriptors = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: unix_listener.map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let nfds = if unix_listener.is_some() { 2 } else { 1 };
    let milliseconds = timeout.as_millis().max(1).min(i32::MAX as u128) as i32;
    // SAFETY: initialized pollfd array, live borrowed sockets, bounded timeout.
    let result = unsafe { libc::poll(descriptors.as_mut_ptr(), nfds, milliseconds) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn configure_unix_stream(stream: &UnixStream, timeout: Duration) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))
}

#[cfg(unix)]
fn verify_unix_peer_same_uid(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let my_uid = unsafe { libc::geteuid() };
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: valid fd and aligned ucred buffer.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
                &mut len,
            )
        };
        rc == 0 && cred.uid == my_uid
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd"))]
    {
        let mut euid: libc::uid_t = u32::MAX;
        let mut egid: libc::gid_t = u32::MAX;
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        rc == 0 && euid == my_uid
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd"
    )))]
    {
        let _ = (stream, my_uid);
        true
    }
}

struct ArcTcpWriter(Arc<TcpStream>);

impl Write for ArcTcpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        (&*self.0).write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

#[cfg(unix)]
struct ArcUnixWriter(Arc<UnixStream>);

#[cfg(unix)]
impl Write for ArcUnixWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        (&*self.0).write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

/// Fixed `storage.v2` 4-byte big-endian body length prefix
/// (`tofu_contracts::storage_protocol::read_frame_or_idle_with_buffer_plan`).
const FRAME_LENGTH_PREFIX_BYTES: usize = std::mem::size_of::<u32>();
/// Fixed `storage.v2` 4-byte CRC32C trailer following every frame body.
const FRAME_CRC32C_TRAILER_BYTES: u64 = std::mem::size_of::<u32>() as u64;

/// Buffered `storage.v2` frame reader that reclaims the calling
/// `tofu-db-v2-connection` thread's mimalloc heap right before blocking on the
/// next frame's first byte, once all buffered pipelined frames are drained and
/// no lock or frame decode buffer is held.
struct ReclaimingFrameReader<R> {
    inner: BufReader<R>,
    header: [u8; FRAME_LENGTH_PREFIX_BYTES],
    header_len: usize,
    remaining_frame_bytes: u64,
    completed_frame: bool,
    seen_frame: bool,
}

impl<R: Read> ReclaimingFrameReader<R> {
    fn new(reader: R) -> Self {
        Self {
            inner: BufReader::new(reader),
            header: [0_u8; FRAME_LENGTH_PREFIX_BYTES],
            header_len: 0,
            remaining_frame_bytes: 0,
            completed_frame: false,
            seen_frame: false,
        }
    }

    fn at_frame_boundary(&self) -> bool {
        self.header_len == 0 && self.remaining_frame_bytes == 0
    }

    fn note_bytes(&mut self, bytes: &[u8]) {
        let mut offset = 0;
        while offset < bytes.len() {
            if self.remaining_frame_bytes > 0 {
                let available = (bytes.len() - offset) as u64;
                let consume = self.remaining_frame_bytes.min(available) as usize;
                self.remaining_frame_bytes -= consume as u64;
                offset += consume;
                if self.remaining_frame_bytes == 0 {
                    self.completed_frame = true;
                    self.seen_frame = true;
                }
            } else {
                let needed = FRAME_LENGTH_PREFIX_BYTES - self.header_len;
                let take = needed.min(bytes.len() - offset);
                self.header[self.header_len..self.header_len + take]
                    .copy_from_slice(&bytes[offset..offset + take]);
                self.header_len += take;
                offset += take;
                if self.header_len == FRAME_LENGTH_PREFIX_BYTES {
                    let body_len = u64::from(u32::from_be_bytes(self.header));
                    self.header_len = 0;
                    // Zero-length or oversized frames are rejected immediately
                    // by the caller, which closes the connection without
                    // calling `read` again.
                    self.remaining_frame_bytes = body_len + FRAME_CRC32C_TRAILER_BYTES;
                }
            }
        }
    }
}

impl<R: Read> Read for ReclaimingFrameReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !buf.is_empty()
            && self.at_frame_boundary()
            && self.inner.buffer().is_empty()
            && (self.completed_frame || (self.seen_frame && crate::has_pending_allocator_reclaim()))
        {
            self.completed_frame = false;
            crate::reclaim_thread_allocator_on_park();
        }
        let read = self.inner.read(buf)?;
        self.note_bytes(&buf[..read]);
        Ok(read)
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_connection_worker(
    socket: ConnectionSocket,
    ownership: ConnectionOwnership,
    config: &LoopbackListenerConfig,
    owned_stores: &Arc<OwnedStorageV2Stores>,
    authenticator: &Arc<StorageV2Authenticator>,
    frame_budget: &FrameAdmissionBudget,
    dispatch_pool: &Arc<DispatchWorkerPool>,
    stopping: &Arc<AtomicBool>,
) -> io::Result<ConnectionWorker> {
    let worker_socket = socket.clone();
    let idle_timeout = config.idle_timeout;
    let owned_stores = Arc::clone(owned_stores);
    let authenticator = Arc::clone(authenticator);
    let frame_budget = frame_budget.clone();
    let dispatch_pool = Arc::clone(dispatch_pool);
    let connection_stopping = Arc::clone(stopping);
    let worker = thread::Builder::new()
        .name("tofu-db-v2-connection".to_owned())
        .stack_size(config.connection_stack_bytes)
        .spawn(move || {
            let result = match worker_socket {
                ConnectionSocket::Tcp(ref tcp) => {
                    let mut reader = ReclaimingFrameReader::new(tcp.as_ref());
                    let writer = ArcTcpWriter(Arc::clone(tcp));
                    let wake_socket = Arc::clone(tcp);
                    serve_connection_multiplexed(
                        &mut reader,
                        writer,
                        owned_stores,
                        &authenticator,
                        &frame_budget,
                        &dispatch_pool,
                        idle_timeout,
                        current_unix_milliseconds,
                        &connection_stopping,
                        move || {
                            let _ = wake_socket.shutdown(Shutdown::Read);
                        },
                    )
                }
                #[cfg(unix)]
                ConnectionSocket::Unix(ref unix) => {
                    let mut reader = ReclaimingFrameReader::new(unix.as_ref());
                    let writer = ArcUnixWriter(Arc::clone(unix));
                    let wake_socket = Arc::clone(unix);
                    serve_connection_multiplexed(
                        &mut reader,
                        writer,
                        owned_stores,
                        &authenticator,
                        &frame_budget,
                        &dispatch_pool,
                        idle_timeout,
                        current_unix_milliseconds,
                        &connection_stopping,
                        move || {
                            let _ = wake_socket.shutdown(Shutdown::Read);
                        },
                    )
                }
            };
            ownership.finish(result);
        })?;
    Ok(ConnectionWorker { socket, worker })
}

#[derive(Clone)]
enum ConnectionSocket {
    Tcp(Arc<TcpStream>),
    #[cfg(unix)]
    Unix(Arc<UnixStream>),
}

impl ConnectionSocket {
    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(how),
            #[cfg(unix)]
            Self::Unix(s) => s.shutdown(how),
        }
    }
}

#[cfg(not(unix))]
fn wait_for_connection(_listener: &TcpListener, timeout: Duration) -> io::Result<()> {
    thread::sleep(timeout);
    Ok(())
}

fn configure_stream(stream: &TcpStream, timeout: Duration) -> io::Result<()> {
    // Winsock accept inherits the listener's nonblocking mode. Workers
    // require a blocking stream with deadlines, including for the first
    // handshake byte; otherwise a scheduling gap closes the connection.
    #[cfg(windows)]
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))
}

/// One accept observation; the outer loop owns parent checks and polling.
fn accept_connection<T>(accept: impl FnOnce() -> io::Result<T>) -> io::Result<Option<T>> {
    match accept() {
        Ok(connection) => Ok(Some(connection)),
        // An interrupted accept or a peer that reset/aborted before accept
        // says nothing about authority health. Return to the outer loop so
        // parent liveness and existing workers still make progress.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn current_unix_milliseconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(u64::MAX)
}

struct ConnectionWorker {
    socket: ConnectionSocket,
    worker: JoinHandle<()>,
}

fn reap_finished_workers(workers: &mut Vec<ConnectionWorker>) -> io::Result<()> {
    let mut index = 0;
    while index < workers.len() {
        if workers[index].worker.is_finished() {
            let worker = workers.swap_remove(index);
            worker
                .worker
                .join()
                .map_err(|_| io::Error::other("storage.v2 connection worker panicked"))?;
        } else {
            index += 1;
        }
    }
    Ok(())
}

fn record_rejection(shared: &Arc<Mutex<ListenerState>>) -> io::Result<()> {
    let mut state = shared
        .lock()
        .map_err(|_| io::Error::other("storage.v2 listener metrics are poisoned"))?;
    state.metrics.rejected_connections = state.metrics.rejected_connections.saturating_add(1);
    Ok(())
}

struct ConnectionOwnership {
    shared: Arc<Mutex<ListenerState>>,
    finished: bool,
}

impl ConnectionOwnership {
    fn acquire(shared: &Arc<Mutex<ListenerState>>) -> io::Result<Self> {
        let mut state = shared
            .lock()
            .map_err(|_| io::Error::other("storage.v2 listener metrics are poisoned"))?;
        state.metrics.active_connections += 1;
        state.metrics.accepted_connections = state.metrics.accepted_connections.saturating_add(1);
        state.metrics.peak_active_connections = state
            .metrics
            .peak_active_connections
            .max(state.metrics.active_connections);
        drop(state);
        Ok(Self {
            shared: Arc::clone(shared),
            finished: false,
        })
    }

    fn finish(mut self, result: io::Result<ConnectionMetrics>) {
        if let Ok(mut state) = self.shared.lock() {
            state.metrics.active_connections = state.metrics.active_connections.saturating_sub(1);
            match result {
                Ok(connection) => {
                    state.metrics.completed_connections =
                        state.metrics.completed_connections.saturating_add(1);
                    state.metrics.request_frames = state
                        .metrics
                        .request_frames
                        .saturating_add(connection.request_frames);
                    state.metrics.response_frames = state
                        .metrics
                        .response_frames
                        .saturating_add(connection.response_frames);
                }
                Err(_) => {
                    state.metrics.failed_connections =
                        state.metrics.failed_connections.saturating_add(1);
                }
            }
            self.finished = true;
        }
    }
}

impl Drop for ConnectionOwnership {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let Ok(mut state) = self.shared.lock() else {
            return;
        };
        state.metrics.active_connections = state.metrics.active_connections.saturating_sub(1);
        state.metrics.failed_connections = state.metrics.failed_connections.saturating_add(1);
    }
}

const MAX_PORT_RECOVERY_ATTEMPTS: u32 = 128;

fn parse_ephemeral_port_range(value: &str) -> Option<(u16, u16)> {
    let mut parts = value.split_whitespace();
    let low: u16 = parts.next()?.parse().ok()?;
    let high: u16 = parts.next()?.parse().ok()?;
    (low >= 1024 && low <= high && parts.next().is_none()).then_some((low, high))
}

/// An occupied outbound ephemeral range need not occupy loopback server ports.
/// Retain the first successfully bound socket: there is no probe/rebind race.
fn bind_with_port_recovery<T>(
    address: SocketAddr,
    mut bind: impl FnMut(SocketAddr) -> io::Result<T>,
    range: impl FnOnce() -> Option<(u16, u16)>,
    seed: impl FnOnce() -> u32,
) -> io::Result<T> {
    let first_error = match bind(address) {
        Ok(listener) => return Ok(listener),
        Err(error) if address.port() == 0 && error.kind() == io::ErrorKind::AddrInUse => error,
        Err(error) => return Err(error),
    };
    let Some((low, high)) = range() else {
        return Err(first_error);
    };
    if low < 1024 || low > high {
        return Err(first_error);
    }
    let below = u32::from(low) - 1024;
    let available = below + u32::from(u16::MAX - high);
    if available == 0 {
        return Err(first_error);
    }
    let start = seed() % available;
    for offset in 0..MAX_PORT_RECOVERY_ATTEMPTS.min(available) {
        let rank = (start + offset) % available;
        let port = if rank < below {
            1024 + rank
        } else {
            u32::from(high) + 1 + rank - below
        };
        let candidate = SocketAddr::new(address.ip(), port as u16);
        match bind(candidate) {
            Ok(listener) => {
                eprintln!(
                    "{{\"event\":\"loopback_port_recovery\",\"port\":{port},\"attempts\":{}}}",
                    offset + 1
                );
                return Ok(listener);
            }
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => continue,
            Err(error) => return Err(error),
        }
    }
    Err(first_error)
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
    use crate::protocol::{read_frame, write_frame, Hello, Message, Request, PROTOCOL_VERSION};
    use crate::semantic::AuthenticatedScope;
    use serde_json::{json, Value};
    use std::io::Write;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn automatic_port_shortage_recovers_outside_the_kernel_range() {
        for range in [(32768, 60999), (1024, 65533), (1026, 65535)] {
            for seed in [0, 1, u32::MAX] {
                let mut calls = Vec::new();
                let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
                let chosen = bind_with_port_recovery(
                    address,
                    |candidate| {
                        calls.push(candidate);
                        if candidate.port() == 0 {
                            Err(io::ErrorKind::AddrInUse.into())
                        } else {
                            Ok(candidate)
                        }
                    },
                    || Some(range),
                    || seed,
                )
                .unwrap();
                assert_eq!(chosen.ip(), address.ip());
                assert!(chosen.port() >= 1024);
                assert!(chosen.port() < range.0 || chosen.port() > range.1);
                assert_eq!(calls.len(), 2);
                assert_eq!(calls.last(), Some(&chosen));
            }
        }
    }

    #[test]
    fn successful_or_explicit_port_binding_never_reads_a_recovery_policy() {
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        assert_eq!(
            bind_with_port_recovery(address, |_| Ok(17), || panic!(), || panic!()).unwrap(),
            17
        );
        let explicit = SocketAddr::new(address.ip(), 12000);
        let error = bind_with_port_recovery::<()>(
            explicit,
            |_| Err(io::Error::new(io::ErrorKind::AddrInUse, "explicit owner")),
            || panic!(),
            || panic!(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert_eq!(error.to_string(), "explicit owner");
        for code in [13, 24, 99] {
            let error = bind_with_port_recovery::<()>(
                address,
                |_| Err(io::Error::from_raw_os_error(code)),
                || panic!(),
                || panic!(),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(code));
        }
    }

    #[test]
    fn port_recovery_is_bounded_unique_and_never_steals_an_occupied_listener() {
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        for range in [(32768, 60999), (1024, 65533), (1026, 65535), (1024, 65535)] {
            let mut calls = Vec::new();
            let error = bind_with_port_recovery::<()>(
                address,
                |candidate| {
                    calls.push(candidate);
                    Err(io::Error::new(io::ErrorKind::AddrInUse, "occupied"))
                },
                || Some(range),
                || u32::MAX,
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
            assert_eq!(error.to_string(), "occupied");
            assert!(calls.len() <= 1 + MAX_PORT_RECOVERY_ATTEMPTS as usize);
            let mut distinct = calls.clone();
            distinct.sort();
            distinct.dedup();
            assert_eq!(distinct.len(), calls.len());
            for candidate in calls.iter().skip(1) {
                assert!(candidate.port() >= 1024);
                assert!(candidate.port() < range.0 || candidate.port() > range.1);
            }
        }
    }

    #[test]
    fn port_recovery_preserves_non_collision_errors_and_unknown_os_policy() {
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let mut calls = 0;
        let error = bind_with_port_recovery::<()>(
            address,
            |_| {
                calls += 1;
                Err(io::Error::from(if calls == 1 {
                    io::ErrorKind::AddrInUse
                } else {
                    io::ErrorKind::PermissionDenied
                }))
            },
            || Some((32768, 60999)),
            || 0,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 2);
        assert_eq!(
            bind_with_port_recovery::<()>(
                address,
                |_| Err(io::ErrorKind::AddrInUse.into()),
                || None,
                || panic!()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::AddrInUse
        );
        assert_eq!(
            parse_ephemeral_port_range("32768\t60999\n"),
            Some((32768, 60999))
        );
        for invalid in [
            "",
            "0 65535",
            "65535 1024",
            "32768",
            "32768 60999 1",
            "32768 65536",
        ] {
            assert_eq!(parse_ephemeral_port_range(invalid), None);
        }
    }

    struct TestParentLease {
        alive: Arc<AtomicBool>,
    }

    impl Read for TestParentLease {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            if self.alive.load(Ordering::Acquire) {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            } else {
                Ok(0)
            }
        }
    }

    fn config() -> LoopbackListenerConfig {
        LoopbackListenerConfig {
            initial_connection_reservations: 2,
            io_timeout: Duration::from_millis(200),
            idle_timeout: Duration::from_secs(2),
            accept_poll_interval: Duration::from_millis(2),
            connection_stack_bytes: 1024 * 1024,
        }
    }

    #[test]
    fn transient_accept_failure_preserves_listener_and_next_connection() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        for kind in [
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
        ] {
            let outcome = accept_connection::<(TcpStream, SocketAddr)>(|| Err(kind.into()));
            assert!(
                matches!(outcome, Ok(None)),
                "one peer/interrupt ended the listener: {outcome:?}"
            );
            let client = TcpStream::connect(address).unwrap();
            let (accepted, _) = accept_connection(|| listener.accept()).unwrap().unwrap();
            assert_eq!(accepted.peer_addr().unwrap(), client.local_addr().unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn accepted_stream_waits_for_the_first_byte_on_windows() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut accepted, _) = listener.accept().unwrap();
        // Drive the inherited Winsock mode explicitly, even if a future
        // stdlib or compatibility layer normalizes it during accept.
        accepted.set_nonblocking(true).unwrap();
        configure_stream(&accepted, config().io_timeout).unwrap();
        let error = accepted.read_exact(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn fatal_accept_failure_is_preserved_without_spinning() {
        let error = accept_connection::<()>(|| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "listener unavailable",
            ))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "listener unavailable");
    }

    fn egress_request() -> Message {
        Message::Request(Request {
            correlation_id: [2; 16],
            deadline_unix_ms: current_unix_milliseconds() + 5_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: None,
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: "desktop.egress_agent.get".to_owned(),
            payload: serde_json::to_vec(&json!({"owner_user_id": 11})).unwrap(),
        })
    }

    fn start_server(
        config: LoopbackListenerConfig,
        directory: &tempfile::TempDir,
    ) -> (
        SocketAddr,
        Arc<AtomicBool>,
        JoinHandle<io::Result<LoopbackListenerMetrics>>,
    ) {
        start_server_with_frame_budget(config, directory, FrameAdmissionBudget::maximum())
    }

    fn start_server_with_frame_budget(
        config: LoopbackListenerConfig,
        directory: &tempfile::TempDir,
        frame_budget: FrameAdmissionBudget,
    ) -> (
        SocketAddr,
        Arc<AtomicBool>,
        JoinHandle<io::Result<LoopbackListenerMetrics>>,
    ) {
        let database = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(directory.path()).unwrap(),
        ));
        let authenticator = Arc::new(
            StorageV2Authenticator::new(
                &[9; crate::protocol::AUTH_TOKEN_BYTES],
                AuthenticatedScope {
                    owner_id: 11,
                    tenant_id: Some(7),
                },
            )
            .unwrap(),
        );
        let server =
            LoopbackServer::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), config)
                .unwrap();
        let address = server.local_addr().unwrap();
        let parent_alive = Arc::new(AtomicBool::new(true));
        let parent_lease = ParentLease::new(TestParentLease {
            alive: Arc::clone(&parent_alive),
        });
        let worker = thread::spawn(move || {
            server.run_with_parent_lease(database, authenticator, frame_budget, parent_lease)
        });
        (address, parent_alive, worker)
    }

    fn hello_acknowledged(client: &mut TcpStream) {
        write_frame(client, &hello()).unwrap();
        let Message::Response(acknowledgement) = read_frame(client).unwrap() else {
            panic!("listener did not acknowledge Hello");
        };
        assert_eq!(acknowledgement.status, 0);
    }

    fn raw_swarm_request(
        client: &mut TcpStream,
        operation: &str,
        mut payload: serde_json::Value,
        command_id: Option<&str>,
    ) -> crate::protocol::Response {
        payload["user_id"] = json!(11);
        write_frame(
            client,
            &Message::Request(Request {
                correlation_id: [2; 16],
                deadline_unix_ms: current_unix_milliseconds() + 5_000,
                owner_id: 11,
                tenant_id: Some(7),
                command_id: command_id.map(str::to_owned),
                schema_id: STORAGE_SCHEMA_VERSION,
                operation: operation.to_owned(),
                payload: serde_json::to_vec(&payload).unwrap(),
            }),
        )
        .unwrap();
        let Message::Response(response) = read_frame(client).unwrap() else {
            panic!("missing response for {operation}");
        };
        assert_eq!(response.correlation_id, [2; 16]);
        response
    }

    #[test]
    fn raw_swarm_wire_fences_exact_lifecycle_without_legacy_mutations() {
        let directory = tempfile::tempdir().unwrap();
        let (address, parent_alive, worker) = start_server(config(), &directory);
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        hello_acknowledged(&mut client);
        let mut send =
            |operation, payload, id| raw_swarm_request(&mut client, operation, payload, id);
        let ok = |response: crate::protocol::Response| -> serde_json::Value {
            assert_eq!(response.status, 0, "{response:?}");
            serde_json::from_slice(&response.payload).unwrap()
        };
        let seed = json!({"swarm_key":"shared", "task_id":"current", "specs":[],
                          "config":{"user_id":11}, "now_ms":100});
        let checkpoint = json!({"swarm_key":"shared", "agent_id":"worker", "status":"completed",
                               "messages":[], "result":{"final_answer":"original"}, "now_ms":200});
        let key = json!({"swarm_key":"shared"});
        let delivery = json!({"swarm_key":"shared", "agent_ids":["worker"]});
        assert_eq!(
            ok(send("swarm.session.save", seed.clone(), Some("seed"))),
            json!({"saved":true})
        );
        ok(send(
            "swarm.agent.save",
            checkpoint.clone(),
            Some("checkpoint"),
        ));
        let before = ok(send("swarm.session.get", key.clone(), None));
        assert_eq!(before["task_id"], "current");
        assert_eq!(before["agents"][0]["delivered"], false);

        let conflict = |response: crate::protocol::Response| {
            assert_eq!(
                response.error_code.as_deref(),
                Some("database_conflict"),
                "{response:?}"
            );
            assert!(!response.retryable);
        };
        // Exact save modes naming a replacement run are fenced on the live
        // legacy session, exactly as in the SQL authority.
        for mode in ["launch", "update", "roster"] {
            let mut exact = seed.clone();
            exact["save_mode"] = json!(mode);
            exact["task_id"] = json!("replacement");
            exact["now_ms"] = json!(300);
            conflict(send("swarm.session.save", exact, Some(mode)));
        }
        // A stale run id changes nothing on terminate.
        assert_eq!(
            ok(send(
                "swarm.session.terminate",
                json!({"swarm_key":"shared", "run_id":"stale", "now_ms":300}),
                Some("stale-terminate"),
            )),
            json!({"changed":false})
        );
        // Stale checkpoint writers are refused without touching the agent.
        for (operation, mut payload) in [
            ("swarm.agent.save", checkpoint),
            (
                "swarm.agent.append",
                json!({"swarm_key":"shared", "agent_id":"worker"}),
            ),
            (
                "swarm.agent.checkpoint.mark",
                json!({"swarm_key":"shared", "agent_id":"worker"}),
            ),
        ] {
            payload["run_id"] = json!("stale");
            conflict(send(operation, payload, Some(operation)));
        }
        let mut exact_delivery = delivery.clone();
        exact_delivery["task_id"] = json!("stale");
        assert_eq!(
            ok(send(
                "swarm.agents.mark_delivered",
                exact_delivery,
                Some("stale-delivery"),
            )),
            json!({"changed":0})
        );
        // delete_exact/lifecycle.get without a full run identity are protocol
        // errors; they no longer fall through to unknown-operation admission.
        for (operation, command) in [
            ("swarm.session.delete_exact", Some("delete-exact")),
            ("swarm.session.lifecycle.get", None),
        ] {
            let response = send(operation, key.clone(), command);
            assert_eq!(
                response.error_code.as_deref(),
                Some("database_protocol_error"),
                "{response:?}"
            );
            assert!(!response.retryable);
        }
        assert_eq!(ok(send("swarm.session.get", key.clone(), None)), before);

        let mut acknowledge = delivery.clone();
        acknowledge["task_id"] = json!("stale");
        assert_eq!(
            ok(send(
                "swarm.agents.acknowledge_results",
                acknowledge,
                Some("old-ack")
            )),
            json!({"acknowledged":false,"changed":0})
        );
        // Reuse the refused command's ID: it must not have left a receipt.
        assert_eq!(
            ok(send(
                "swarm.agents.mark_delivered",
                delivery,
                Some("delivery")
            )),
            json!({"changed":1})
        );
        assert_eq!(
            ok(send("swarm.session.get", key, None))["agents"][0]["delivered"],
            true
        );
        drop(client);
        parent_alive.store(false, Ordering::Release);
        worker.join().unwrap().unwrap();
    }

    fn hello() -> Message {
        Message::Hello(Hello {
            correlation_id: [1; 16],
            minimum_version: PROTOCOL_VERSION,
            maximum_version: PROTOCOL_VERSION,
            schema_ids: vec![STORAGE_SCHEMA_VERSION],
            auth_token: [9; crate::protocol::AUTH_TOKEN_BYTES],
        })
    }

    #[cfg(unix)]
    #[test]
    fn accept_readiness_wakes_before_lease_poll_deadline() {
        let listener = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            config(),
        )
        .unwrap()
        .listener;
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let connector = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            TcpStream::connect(address).unwrap()
        });
        let started = std::time::Instant::now();
        wait_for_connection(&listener, Duration::from_secs(1)).unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        listener.accept().unwrap();
        connector.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn idle_accept_readiness_returns_for_parent_lease_check() {
        let listener = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            config(),
        )
        .unwrap()
        .listener;
        let started = std::time::Instant::now();
        wait_for_connection(&listener, Duration::from_millis(20)).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(15));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn partial_request_frames_exceed_retired_count_without_blocking_another_query() {
        let directory = tempfile::tempdir().unwrap();
        let budget = FrameAdmissionBudget::maximum();
        let mut settings = config();
        settings.initial_connection_reservations = 1;
        settings.io_timeout = Duration::from_secs(5);
        settings.idle_timeout = Duration::from_secs(60);
        let (address, parent_alive, worker) =
            start_server_with_frame_budget(settings, &directory, budget.clone());
        let mut clients = Vec::new();
        let count = 128;
        let started = std::time::Instant::now();
        let mut frame = Vec::new();
        write_frame(&mut frame, &egress_request()).unwrap();
        let mut held_metrics = None;
        let outcome = (|| -> io::Result<()> {
            for _ in 0..count {
                let client = TcpStream::connect(address)?;
                client.set_read_timeout(Some(Duration::from_secs(5)))?;
                clients.push(client);
                let client = clients.last_mut().unwrap();
                write_frame(client, &hello())?;
                match read_frame(client)? {
                    Message::Response(ack) if ack.status == 0 => {}
                    _ => return Err(io::Error::other("missing Hello acknowledgement")),
                }
            }
            for client in &mut clients {
                client.write_all(&frame[..5])?;
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                let metrics = budget.metrics()?;
                if metrics.in_flight_frames == count {
                    held_metrics = Some(metrics);
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::other(format!(
                        "partial frame reservations did not enter: {metrics:?}"
                    )));
                }
                thread::sleep(Duration::from_millis(1));
            }
            let client = TcpStream::connect(address)?;
            client.set_read_timeout(Some(Duration::from_secs(5)))?;
            clients.push(client);
            let observer = clients.last_mut().unwrap();
            write_frame(observer, &hello())?;
            match read_frame(observer)? {
                Message::Response(ack) if ack.status == 0 => {}
                _ => return Err(io::Error::other("observer Hello refused")),
            }
            write_frame(observer, &egress_request())?;
            match read_frame(observer)? {
                Message::Response(response) if response.status == 0 => {}
                _ => return Err(io::Error::other("unrelated query refused")),
            }
            for client in clients.iter_mut().take(count) {
                client.write_all(&frame[5..])?;
                match read_frame(client)? {
                    Message::Response(response) if response.status == 0 => {}
                    _ => return Err(io::Error::other("held request failed")),
                }
            }
            Ok(())
        })();
        parent_alive.store(false, Ordering::Release);
        drop(clients);
        let metrics = worker.join().unwrap().unwrap();
        outcome.unwrap();
        let held = held_metrics.unwrap();
        assert_eq!(held.in_flight_frames, count);
        assert_eq!(held.in_flight_bytes, (frame.len() - 8) * count);
        assert_eq!(metrics.request_frames, (count + 1) as u64);
        assert_eq!(metrics.rejected_connections, 0);
        assert_eq!(metrics.failed_connections, 0);
        assert_eq!(metrics.active_connections, 0);
        assert_eq!(budget.metrics().unwrap().in_flight_frames, 0);
        assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
        eprintln!(
            "native-frame-burst held_frames={} held_bytes={} settled_ms={:.2}",
            held.in_flight_frames,
            held.in_flight_bytes,
            started.elapsed().as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn real_authenticated_burst_exceeds_initial_reservations_and_joins_all_workers() {
        let directory = tempfile::tempdir().unwrap();
        let mut settings = config();
        settings.initial_connection_reservations = 1;
        settings.idle_timeout = Duration::from_secs(60);
        let budget =
            FrameAdmissionBudget::new(crate::generated_storage_v2::MAX_FRAME_BODY_BYTES).unwrap();
        let held = budget
            .plan_frame(crate::generated_storage_v2::MAX_FRAME_BODY_BYTES)
            .unwrap();
        let (address, parent_alive, worker) =
            start_server_with_frame_budget(settings, &directory, budget.clone());
        let mut clients = Vec::new();
        let started = std::time::Instant::now();
        let outcome = (|| -> io::Result<()> {
            for _ in 0..64 {
                let client = TcpStream::connect(address)?;
                client.set_read_timeout(Some(Duration::from_secs(5)))?;
                clients.push(client);
                let client = clients.last_mut().unwrap();
                write_frame(client, &hello())?;
                let Message::Response(ack) = read_frame(client)? else {
                    return Err(io::Error::other("missing Hello acknowledgement"));
                };
                if ack.status != 0 {
                    return Err(io::Error::other("Hello was refused"));
                }
                write_frame(client, &egress_request())?;
                let Message::Response(response) = read_frame(client)? else {
                    return Err(io::Error::other("missing semantic response"));
                };
                if response.status != 0 {
                    return Err(io::Error::other("semantic request was refused"));
                }
            }
            Ok(())
        })();
        let entered = started.elapsed();
        parent_alive.store(false, Ordering::Release);
        drop(clients);
        let metrics = worker.join().unwrap().unwrap();
        outcome.unwrap();
        assert_eq!(metrics.accepted_connections, 64);
        assert_eq!(metrics.peak_active_connections, 64);
        assert_eq!(metrics.rejected_connections, 0);
        assert_eq!(metrics.active_connections, 0);
        assert_eq!(metrics.request_frames, 64);
        assert_eq!(metrics.failed_connections, 0);
        assert_eq!(metrics.completed_connections, 64);
        assert_eq!(budget.metrics().unwrap().file_buffer_bytes, 0);
        assert_eq!(budget.metrics().unwrap().in_flight_frames, 1);
        drop(held);
        assert_eq!(budget.metrics().unwrap().in_flight_bytes, 0);
        eprintln!("native-demand-burst connections=64 initial_reservations=1 memory_threshold_held=true entered_ms={:.2} joined_ms={:.2}", entered.as_secs_f64()*1000.0, started.elapsed().as_secs_f64()*1000.0);
    }

    #[test]
    fn bind_rejects_non_loopback_before_opening_a_socket() {
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        assert_eq!(
            LoopbackServer::bind(address, config()).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn real_loopback_acceptor_authenticates_executes_and_stops_with_parent_lease() {
        let directory = tempfile::tempdir().unwrap();
        let database = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(directory.path()).unwrap(),
        ));
        let authenticator = Arc::new(
            StorageV2Authenticator::new(
                &[9; crate::protocol::AUTH_TOKEN_BYTES],
                AuthenticatedScope {
                    owner_id: 11,
                    tenant_id: Some(7),
                },
            )
            .unwrap(),
        );
        let server = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            LoopbackListenerConfig {
                io_timeout: Duration::from_secs(30),
                idle_timeout: Duration::from_secs(60),
                ..config()
            },
        )
        .unwrap();
        let address = server.local_addr().unwrap();
        let parent_alive = Arc::new(AtomicBool::new(true));
        let parent_lease = ParentLease::new(TestParentLease {
            alive: Arc::clone(&parent_alive),
        });
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let result = server.run_with_parent_lease(
                database,
                authenticator,
                FrameAdmissionBudget::maximum(),
                parent_lease,
            );
            let _ = stopped_tx.send(());
            result
        });

        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        write_frame(&mut client, &hello()).unwrap();
        let Message::Response(acknowledgement) = read_frame(&mut client).unwrap() else {
            panic!("listener did not acknowledge Hello");
        };
        assert_eq!(acknowledgement.status, 0);
        let request = Message::Request(Request {
            correlation_id: [2; 16],
            deadline_unix_ms: current_unix_milliseconds() + 5_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: None,
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: "desktop.egress_agent.get".to_owned(),
            payload: serde_json::to_vec(&json!({"owner_user_id": 11})).unwrap(),
        });
        write_frame(&mut client, &request).unwrap();
        let Message::Response(response) = read_frame(&mut client).unwrap() else {
            panic!("listener did not return a response");
        };
        assert_eq!(response.status, 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&response.payload).unwrap(),
            json!({"present": false, "agent_id": "", "updated_at_ms": 0})
        );
        parent_alive.store(false, Ordering::Release);
        let stopped = stopped_rx.recv_timeout(Duration::from_secs(2));
        drop(client); // Always unblock cleanup, including a regression failure.
        let metrics = worker.join().unwrap().unwrap();
        assert!(
            stopped.is_ok(),
            "parent EOF waited for the peer's I/O timeout"
        );
        assert_eq!(metrics.accepted_connections, 1);
        assert_eq!(metrics.completed_connections, 1);
        assert_eq!(metrics.failed_connections, 0);
        assert_eq!(metrics.active_connections, 0);
        assert_eq!(metrics.request_frames, 1);
        assert_eq!(metrics.response_frames, 2);
    }

    #[test]
    fn parent_lease_is_alive_only_while_empty_pipe_has_a_writer() {
        let alive = Arc::new(AtomicBool::new(true));
        let mut lease = ParentLease::new(TestParentLease {
            alive: Arc::clone(&alive),
        });
        assert!(lease.poll_alive().unwrap());
        alive.store(false, Ordering::Release);
        assert!(!lease.poll_alive().unwrap());

        let error = ParentLease::new(io::Cursor::new(vec![1_u8]))
            .poll_alive()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn idle_session_survives_mid_frame_io_timeout_within_idle_budget() {
        // io_timeout = 200 ms, idle_timeout = 2 s: a healthy pooled session
        // idling 500 ms (> 2× the mid-frame bound) must stay connected.
        let directory = tempfile::tempdir().unwrap();
        let (address, parent_alive, worker) = start_server(config(), &directory);
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        hello_acknowledged(&mut client);

        thread::sleep(Duration::from_millis(500));
        write_frame(&mut client, &egress_request()).unwrap();
        let Message::Response(response) = read_frame(&mut client).unwrap() else {
            panic!("listener retired an idle session inside the idle budget");
        };
        assert_eq!(response.status, 0);

        parent_alive.store(false, Ordering::Release);
        let metrics = worker.join().unwrap().unwrap();
        drop(client);
        assert_eq!(metrics.completed_connections, 1);
        assert_eq!(metrics.failed_connections, 0);
        assert_eq!(metrics.request_frames, 1);
    }

    #[test]
    fn idle_session_is_retired_at_a_frame_boundary_after_the_idle_budget() {
        // io_timeout = 100 ms, idle_timeout = 300 ms: after 600 ms idle the
        // daemon retires the session with a clean EOF, never a reset.
        let directory = tempfile::tempdir().unwrap();
        let mut configuration = config();
        configuration.io_timeout = Duration::from_millis(100);
        configuration.idle_timeout = Duration::from_millis(300);
        let (address, parent_alive, worker) = start_server(configuration, &directory);
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        hello_acknowledged(&mut client);

        thread::sleep(Duration::from_millis(600));
        let mut byte = [0_u8; 1];
        assert_eq!(
            client.read(&mut byte).unwrap(),
            0,
            "idle-retired session must observe a clean EOF at a frame boundary"
        );

        parent_alive.store(false, Ordering::Release);
        let metrics = worker.join().unwrap().unwrap();
        drop(client);
        assert_eq!(metrics.completed_connections, 1);
        assert_eq!(metrics.failed_connections, 0);
    }

    #[test]
    fn mid_frame_stall_is_still_bounded_by_the_io_timeout() {
        // The idle policy must not widen the wedged-peer bound: once the
        // first byte of a frame arrives, the rest is owed within io_timeout.
        let directory = tempfile::tempdir().unwrap();
        let mut configuration = config();
        configuration.io_timeout = Duration::from_millis(100);
        let (address, parent_alive, worker) = start_server(configuration, &directory);
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        hello_acknowledged(&mut client);

        // Two bytes of a four-byte length prefix, then silence: a wedged peer.
        client.write_all(&[0_u8, 0]).unwrap();
        thread::sleep(Duration::from_millis(400));
        let mut byte = [0_u8; 1];
        let closed = match client.read(&mut byte) {
            Ok(0) => true,
            Ok(_) => false,
            Err(_) => true,
        };
        assert!(closed, "mid-frame stall must kill the connection");

        parent_alive.store(false, Ordering::Release);
        let metrics = worker.join().unwrap().unwrap();
        drop(client);
        assert_eq!(metrics.failed_connections, 1);
        assert_eq!(metrics.completed_connections, 0);
    }

    #[test]
    fn idle_timeout_validation_rejects_inverted_or_unbounded_values() {
        let inverted = LoopbackListenerConfig {
            idle_timeout: Duration::from_millis(100),
            ..config()
        };
        assert_eq!(
            LoopbackServer::bind(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                inverted,
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
        let unbounded = LoopbackListenerConfig {
            idle_timeout: Duration::from_millis(MAX_SESSION_IDLE_TIMEOUT_MILLISECONDS)
                + Duration::from_millis(1),
            ..config()
        };
        assert_eq!(
            LoopbackServer::bind(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                unbounded,
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn connection_ownership_has_no_quota_and_releases_exactly_once() {
        let shared = Arc::new(Mutex::new(ListenerState::default()));
        let first = ConnectionOwnership::acquire(&shared).unwrap();
        let second = ConnectionOwnership::acquire(&shared).unwrap();
        drop(second);
        first.finish(Ok(ConnectionMetrics {
            request_frames: 3,
            response_frames: 4,
        }));
        let metrics = shared.lock().unwrap().metrics;
        assert_eq!(metrics.accepted_connections, 2);
        assert_eq!(metrics.rejected_connections, 0);
        assert_eq!(metrics.completed_connections, 1);
        assert_eq!(metrics.active_connections, 0);
        assert_eq!(metrics.request_frames, 3);
        assert_eq!(metrics.response_frames, 4);
    }

    #[test]
    fn multiplexed_single_connection_runs_reads_while_commit_watch_is_parked_and_cancels_on_close()
    {
        let directory = tempfile::tempdir().unwrap();
        let (address, parent_alive, worker) = start_server(config(), &directory);
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        hello_acknowledged(&mut client);

        let now = current_unix_milliseconds();
        // 1. Prime conversation_watch cursor (returns immediately with cursor).
        let init_watch = Message::Request(Request {
            correlation_id: [1; 16],
            deadline_unix_ms: now + 5_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: None,
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: crate::worker_control::CONVERSATION_WATCH_OPERATION.to_owned(),
            payload: br#"{"cursor":null}"#.to_vec(),
        });
        write_frame(&mut client, &init_watch).unwrap();
        let Message::Response(init_reply) = read_frame(&mut client).unwrap() else {
            panic!("expected watch cursor response");
        };
        assert_eq!(init_reply.status, 0);
        let cursor_val: serde_json::Value = serde_json::from_slice(&init_reply.payload).unwrap();
        let parked_payload = serde_json::to_vec(&serde_json::json!({
            "cursor": cursor_val["cursor"],
        }))
        .unwrap();

        // 2. Park a 10s long-poll watch on this exact socket.
        let parked_watch = Message::Request(Request {
            correlation_id: [2; 16],
            deadline_unix_ms: current_unix_milliseconds() + 10_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: None,
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: crate::worker_control::CONVERSATION_WATCH_OPERATION.to_owned(),
            payload: parked_payload,
        });
        write_frame(&mut client, &parked_watch).unwrap();

        // 3. While the 10s watch is parked, pipeline 8 reads on the SAME socket.
        let started = std::time::Instant::now();
        let mut expected_ids = std::collections::BTreeSet::new();
        for idx in 10_u8..18_u8 {
            let cid = [idx; 16];
            expected_ids.insert(cid);
            let req = Message::Request(Request {
                correlation_id: cid,
                deadline_unix_ms: current_unix_milliseconds() + 5_000,
                owner_id: 11,
                tenant_id: Some(7),
                command_id: None,
                schema_id: STORAGE_SCHEMA_VERSION,
                operation: "conversation.count".to_owned(),
                payload: br#"{"user_id":11}"#.to_vec(),
            });
            write_frame(&mut client, &req).unwrap();
        }
        while !expected_ids.is_empty() {
            let Message::Response(reply) = read_frame(&mut client).unwrap() else {
                panic!("expected read response while watch parked");
            };
            assert_eq!(reply.status, 0);
            assert!(
                expected_ids.remove(&reply.correlation_id),
                "unexpected correlation_id {:?}",
                reply.correlation_id
            );
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "8 reads on the same socket must bypass parked 10s commit watch; took {:?}",
            started.elapsed()
        );

        // 4. Closing the socket cancels the parked 10s watch promptly on server shutdown.
        let shutdown_started = std::time::Instant::now();
        drop(client);
        parent_alive.store(false, Ordering::Release);
        let metrics = worker.join().unwrap().unwrap();
        assert!(
            shutdown_started.elapsed() < Duration::from_secs(2),
            "closing socket must wake parked 10s watch immediately; took {:?}",
            shutdown_started.elapsed()
        );
        assert_eq!(metrics.accepted_connections, 1);
    }

    #[test]
    fn reclaim_thread_connection_worker_advances_generation_on_park() {
        use crate::allocator_reclaim_test_support as reclaim;

        let directory = tempfile::tempdir().unwrap();
        let (address, parent_alive, worker) = start_server(config(), &directory);
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        hello_acknowledged(&mut client);

        let before = reclaim::stats("tofu-db-v2-connection");
        let target = crate::allocator_reclaim_generation_for_test() + 1;
        crate::reclaim_allocator_memory();
        let request = Message::Request(Request {
            correlation_id: [9; 16],
            deadline_unix_ms: current_unix_milliseconds().saturating_add(5_000),
            owner_id: 11,
            tenant_id: Some(7),
            command_id: None,
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: "conversation.count".to_owned(),
            payload: br#"{"user_id":11}"#.to_vec(),
        });
        write_frame(&mut client, &request).unwrap();
        let Message::Response(reply) = read_frame(&mut client).unwrap() else {
            panic!("expected response frame");
        };
        assert_eq!(reply.status, 0);

        let after = reclaim::wait_for_forced_reclaim(
            "tofu-db-v2-connection",
            before,
            target,
            Duration::from_secs(3),
        );
        drop(client);
        parent_alive.store(false, Ordering::Release);
        worker.join().unwrap().unwrap();
        assert!(
            after.forced > before.forced && after.last_generation >= target,
            "expected tofu-db-v2-connection to reclaim on park (before={before:?}, after={after:?}, target={target})"
        );
    }

    #[test]
    fn reclaim_thread_frame_reader_reclaims_only_at_drained_frame_boundaries() {
        use crate::allocator_reclaim_test_support as reclaim;
        use std::collections::VecDeque;

        struct ScriptedReader(VecDeque<io::Result<Vec<u8>>>);
        impl Read for ScriptedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.pop_front() {
                    Some(Ok(chunk)) => {
                        let copy = chunk.len().min(buf.len());
                        buf[..copy].copy_from_slice(&chunk[..copy]);
                        if copy < chunk.len() {
                            self.0.push_front(Ok(chunk[copy..].to_vec()));
                        }
                        Ok(copy)
                    }
                    Some(Err(err)) => Err(err),
                    None => Ok(0),
                }
            }
        }

        fn raw_frame(body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(4 + body.len() + 4);
            out.extend_from_slice(&(body.len() as u32).to_be_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
            out
        }

        let name = "tofu-db-test-frame-reader-reclaim";
        thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let f1 = raw_frame(b"abcd");
                let mut f2_and_f3 = raw_frame(b"xy");
                f2_and_f3.extend_from_slice(&raw_frame(b"z"));
                let scripted = ScriptedReader(VecDeque::from([
                    Ok(f1[..2].to_vec()),
                    Ok(f1[2..6].to_vec()),
                    Ok(f1[6..].to_vec()),
                    Ok(f2_and_f3),
                    Err(io::Error::from(io::ErrorKind::WouldBlock)),
                    Err(io::Error::from(io::ErrorKind::WouldBlock)),
                ]));
                let mut reader = ReclaimingFrameReader::new(scripted);
                let mut buf = [0_u8; 64];

                // No reclaim before first frame or mid-header/mid-body.
                assert_eq!(reader.read(&mut buf[..4]).unwrap(), 2);
                assert_eq!(reclaim::stats(name).calls, 0);
                assert_eq!(reader.read(&mut buf[..2]).unwrap(), 2);
                assert_eq!(reclaim::stats(name).calls, 0);
                reader.read_exact(&mut buf[..4]).unwrap();
                assert_eq!(reclaim::stats(name).calls, 0);
                reader.read_exact(&mut buf[..4]).unwrap();
                assert_eq!(reclaim::stats(name).calls, 0);

                // First read after completing frame 1 with empty BufReader reclaims once.
                // Bump from another thread so this thread's TLS is only updated by
                // `ReclaimingFrameReader` itself.
                let t1 = thread::spawn(|| {
                    let target = crate::allocator_reclaim_generation_for_test() + 1;
                    crate::reclaim_allocator_memory();
                    target
                })
                .join()
                .unwrap();
                reader.read_exact(&mut buf[..10]).unwrap();
                let s1 = reclaim::stats(name);
                assert_eq!(s1.calls, 1);
                assert_eq!(s1.forced, 1);
                assert!(reclaim::last_thread_generation() >= t1);

                // Frame 3 is already buffered in BufReader: reading it must NOT reclaim.
                reader.read_exact(&mut buf[..9]).unwrap();
                assert_eq!(reclaim::stats(name).calls, 1);

                // BufReader is now drained: next read reclaims before hitting WouldBlock.
                let err = reader.read(&mut buf[..4]).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
                assert_eq!(reclaim::stats(name).calls, 2);

                // Retry after WouldBlock with a new global generation reclaims once forced.
                let t2 = thread::spawn(|| {
                    let target = crate::allocator_reclaim_generation_for_test() + 1;
                    crate::reclaim_allocator_memory();
                    target
                })
                .join()
                .unwrap();
                let err = reader.read(&mut buf[..4]).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
                let s2 = reclaim::stats(name);
                assert_eq!(s2.calls, 3);
                assert!(s2.forced > s1.forced);
                assert!(reclaim::last_thread_generation() >= t2);

                // EOF retry with unchanged generation performs zero reclaim calls.
                let gen_before_eof = reclaim::last_thread_generation();
                assert_eq!(reader.read(&mut buf[..4]).unwrap(), 0);
                if crate::allocator_reclaim_generation_for_test() == gen_before_eof {
                    assert_eq!(reclaim::stats(name).calls, 3);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn with_unix_socket_refuses_symlink_and_unsafe_temp_subdir() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"preserve").unwrap();
        let link = dir.path().join("s.sock");
        symlink(&victim, &link).unwrap();

        let server = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            LoopbackListenerConfig::default(),
        )
        .unwrap();
        let err = server.with_unix_socket(link.clone()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "must not unlink pre-existing symlink"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"preserve");

        let wide = std::env::temp_dir().join(format!(
            "tofu-db-unsafe-dir-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            ensure_private_unix_dir(&wide).is_err(),
            "strict ensure_private_unix_dir must refuse 0o755 subdir"
        );
        assert_eq!(
            std::fs::symlink_metadata(&wide)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        let parent_link = std::env::temp_dir().join(format!(
            "tofu-db-link-dir-{}",
            uuid::Uuid::new_v4().simple()
        ));
        symlink(&wide, &parent_link).unwrap();
        let server = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            LoopbackListenerConfig::default(),
        )
        .unwrap();
        let link_res = server.with_unix_socket(parent_link.join("s.sock"));
        let _ = std::fs::remove_file(&parent_link);
        assert!(
            link_res.is_err(),
            "must refuse symlinked parent subdir under temp_dir"
        );
        // Existing user-owned temp subdir is tightened to 0o700 before bind,
        // preserving compatibility with `tempfile::tempdir()` callers while
        // closing the pre-chmod window.
        let server = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            LoopbackListenerConfig::default(),
        )
        .unwrap();
        let bound_wide = server.with_unix_socket(wide.join("s.sock")).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&wide)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        drop(bound_wide);
        let _ = std::fs::remove_dir_all(&wide);

        // Missing parent subdir under temp_dir is created 0o700.
        let created_sub =
            std::env::temp_dir().join(format!("tofu-db-new-dir-{}", uuid::Uuid::new_v4().simple()));
        let bound_new = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            LoopbackListenerConfig::default(),
        )
        .unwrap()
        .with_unix_socket(created_sub.join("s.sock"))
        .unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&created_sub)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        drop(bound_new);
        let _ = std::fs::remove_dir_all(&created_sub);

        // Regular file is refused without unlinking; stale socket is replaced with mode 0o600.
        let server = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            LoopbackListenerConfig::default(),
        )
        .unwrap();
        assert_eq!(
            server.with_unix_socket(victim.clone()).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"preserve");

        let stale = dir.path().join("stale.sock");
        let stale_listener = UnixListener::bind(&stale).unwrap();
        drop(stale_listener);
        let bound = LoopbackServer::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            LoopbackListenerConfig::default(),
        )
        .unwrap()
        .with_unix_socket(stale.clone())
        .unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&stale)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        drop(bound);
    }
}
