//! Synchronous C ABI v3 controller with active-call condvar teardown barrier,
//! thread-local reentrancy refusal, and `extern "C"` callback trampolines
//! (`lib/storage_authority_sql/native_checkpoint.py`).

use std::cell::RefCell;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::callbacks::{self, GoalTransaction};
use super::config::NativeCheckpointConfiguration;
use super::loader::{self, LoadedLibraryHandle, LoadedSymbols};
use super::{
    status_name, ENVELOPE_BYTES, REQUEST_DOCUMENT_SLOTS, REQUEST_IDENTITY_ESCAPE_SLOTS, STATUS_CONFLICT,
    STATUS_INELIGIBLE, STATUS_INTERNAL, STATUS_INVALID, STATUS_OK, STATUS_OVERSIZE,
};
use crate::backend::Backend;
use crate::error::{Failure, OpResult, StorageError};
use crate::json as pyjson;

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub enum NativeControlError {
    /// Storage error originating inside a SQL callback; propagated verbatim.
    Storage(StorageError),
    /// Content-free ABI/lifetime/invocation failure (`NativeSqlCheckpointError`).
    Native(String),
}

pub enum GoalTxError {
    PolicyRefusal(&'static str),
    Failure(Failure),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseState {
    Open,
    Closing,
    Closed,
    Failed,
}

struct Lifecycle {
    state: CloseState,
    active: usize,
}

struct ActiveInvocation {
    instance_id: u64,
    deadline: Instant,
    error: Option<NativeControlError>,
}

thread_local! {
    static ACTIVE_INVOCATIONS: RefCell<Vec<ActiveInvocation>> = const { RefCell::new(Vec::new()) };
}

fn has_active_invocation(instance_id: u64) -> bool {
    ACTIVE_INVOCATIONS.with(|slot| slot.borrow().iter().any(|entry| entry.instance_id == instance_id))
}

fn current_deadline(instance_id: u64) -> Option<Instant> {
    ACTIVE_INVOCATIONS
        .with(|slot| slot.borrow().iter().rev().find(|entry| entry.instance_id == instance_id).map(|e| e.deadline))
}

fn record_invocation_error(instance_id: u64, error: NativeControlError) {
    ACTIVE_INVOCATIONS.with(|slot| {
        if let Some(entry) = slot.borrow_mut().iter_mut().rev().find(|e| e.instance_id == instance_id) {
            entry.error = Some(error);
        }
    });
}

pub struct ControllerCore {
    pub instance_id: u64,
    pub backend: Arc<Backend>,
    pub config: NativeCheckpointConfiguration,
    pub maximum: usize,
    pub symbols: LoadedSymbols,
    pub handle: AtomicU64,
    lifecycle: Mutex<Lifecycle>,
    condvar: Condvar,
    library_handle: Mutex<Option<LoadedLibraryHandle>>,
}

impl ControllerCore {
    /// Pure handoff lineage/retirement validator invoked inside the SQL transaction.
    pub fn validate_handoff(&self, request: &Value, observations: &Value) -> OpResult<Option<&'static str>> {
        let raw = pyjson::dumps(request);
        let actual = pyjson::dumps(observations);
        if raw.len() > self.maximum || actual.len() > self.maximum {
            return Ok(Some("oversize"));
        }
        let status = unsafe {
            (self.symbols.validate_handoff)(
                self.config.tenant_id,
                self.config.owner_user_id,
                self.config.document_bytes,
                self.config.identity_bytes,
                raw.as_ptr(),
                raw.len(),
                actual.as_ptr(),
                actual.len(),
            )
        };
        match status {
            STATUS_OK => Ok(None),
            STATUS_INVALID => Ok(Some("invalid")),
            STATUS_CONFLICT => Ok(Some("conflict")),
            STATUS_INELIGIBLE => Ok(Some("ineligible")),
            STATUS_OVERSIZE => Ok(Some("oversize")),
            other => {
                Err(StorageError::protocol(format!("native SQL checkpoint refused: {}", status_name(other))).into())
            }
        }
    }

    /// Execute whole Goal transaction inside the already-entered SQLite writer session.
    pub fn goal_transaction(
        &self,
        request: &Value,
        goal_tx: &mut GoalTransaction<'_, '_>,
        deadline: Instant,
    ) -> Result<Value, GoalTxError> {
        let raw = pyjson::dumps(request);
        if raw.len() > self.maximum {
            return Err(GoalTxError::PolicyRefusal("oversize"));
        }
        let mut ctx = GoalCallbackCtx { goal_tx, maximum: self.maximum, deadline, error: None };
        let mut response = vec![0u8; self.config.document_bytes];
        let mut written: usize = 0;

        // Guard against recursive control/close even if a writer ran on another thread.
        let pushed_own = !has_active_invocation(self.instance_id);
        if pushed_own {
            ACTIVE_INVOCATIONS.with(|slot| {
                slot.borrow_mut().push(ActiveInvocation { instance_id: self.instance_id, deadline, error: None });
            });
        }
        let status = unsafe {
            (self.symbols.goal_transaction)(
                self.config.tenant_id,
                self.config.owner_user_id,
                self.config.document_bytes,
                self.config.identity_bytes,
                raw.as_ptr(),
                raw.len(),
                goal_callback_trampoline,
                (&mut ctx as *mut GoalCallbackCtx<'_, '_, '_>).cast::<c_void>(),
                response.as_mut_ptr(),
                response.len(),
                &mut written,
            )
        };
        if pushed_own {
            ACTIVE_INVOCATIONS.with(|slot| {
                let mut stack = slot.borrow_mut();
                if let Some(pos) = stack.iter().rposition(|e| e.instance_id == self.instance_id) {
                    stack.remove(pos);
                }
            });
        }
        if let Some(failure) = ctx.error {
            return Err(GoalTxError::Failure(failure));
        }
        match status {
            STATUS_OK => {}
            STATUS_INVALID => return Err(GoalTxError::PolicyRefusal("invalid")),
            STATUS_CONFLICT => return Err(GoalTxError::PolicyRefusal("conflict")),
            STATUS_INELIGIBLE => return Err(GoalTxError::PolicyRefusal("ineligible")),
            STATUS_OVERSIZE => return Err(GoalTxError::PolicyRefusal("oversize")),
            other => {
                return Err(GoalTxError::Failure(
                    StorageError::protocol(format!("native SQL checkpoint refused: {}", status_name(other))).into(),
                ));
            }
        }
        if written == 0 || written > self.config.document_bytes {
            return Err(GoalTxError::Failure(
                StorageError::protocol("native Goal transaction response length invalid").into(),
            ));
        }
        pyjson::loads(&response[..written]).map_err(|_| {
            GoalTxError::Failure(StorageError::protocol("native Goal transaction response invalid JSON").into())
        })
    }
}

struct GoalCallbackCtx<'g, 'a, 'c> {
    goal_tx: &'g mut GoalTransaction<'a, 'c>,
    maximum: usize,
    deadline: Instant,
    error: Option<Failure>,
}

unsafe extern "C" fn goal_callback_trampoline(
    context: *mut c_void,
    pointer: *const u8,
    length: usize,
    response: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> u32 {
    if context.is_null() || pointer.is_null() || response.is_null() || written.is_null() {
        return STATUS_INTERNAL;
    }
    let ctx = &mut *(context.cast::<GoalCallbackCtx<'_, '_, '_>>());
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<usize, Failure> {
        if length > ctx.maximum || Instant::now() >= ctx.deadline {
            return Err(StorageError::protocol("native Goal transaction callback expired or unbounded").into());
        }
        let slice = std::slice::from_raw_parts(pointer, length);
        let parsed = pyjson::loads(slice)
            .map_err(|_| StorageError::protocol("native Goal transaction callback invalid JSON"))?;
        let value = ctx.goal_tx.dispatch(&parsed)?;
        let encoded = pyjson::dumps(&value);
        if encoded.len() > capacity {
            return Err(StorageError::protocol("native Goal transaction response exceeds capacity").into());
        }
        std::ptr::copy_nonoverlapping(encoded.as_ptr(), response, encoded.len());
        Ok(encoded.len())
    }));
    match outcome {
        Ok(Ok(len)) => {
            *written = len;
            STATUS_OK
        }
        Ok(Err(failure)) => {
            if ctx.error.is_none() {
                ctx.error = Some(failure);
            }
            STATUS_INTERNAL
        }
        Err(_) => {
            if ctx.error.is_none() {
                ctx.error = Some(Failure::Internal("native Goal callback panicked".into()));
            }
            STATUS_INTERNAL
        }
    }
}

unsafe extern "C" fn outer_callback_trampoline(
    context: *mut c_void,
    request: *const u8,
    length: usize,
    response: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> u32 {
    if context.is_null() || request.is_null() || response.is_null() || written.is_null() {
        return STATUS_INTERNAL;
    }
    let core = &*(context.cast::<ControllerCore>());
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<usize, NativeControlError> {
        let Some(deadline) = current_deadline(core.instance_id) else {
            return Err(NativeControlError::Native("native SQL callback lacks a bounded invocation".into()));
        };
        if length > core.maximum {
            return Err(NativeControlError::Native("native SQL callback lacks a bounded invocation".into()));
        }
        if Instant::now() >= deadline {
            return Err(NativeControlError::Native("native SQL callback deadline elapsed".into()));
        }
        let slice = std::slice::from_raw_parts(request, length);
        let parsed =
            pyjson::loads(slice).map_err(|_| NativeControlError::Native("native SQL callback invalid JSON".into()))?;
        let value = callbacks::dispatch(core, &parsed, deadline).map_err(NativeControlError::Storage)?;
        let encoded = pyjson::dumps(&value);
        if encoded.len() > capacity {
            return Err(NativeControlError::Native("native SQL callback response exceeds capacity".into()));
        }
        std::ptr::copy_nonoverlapping(encoded.as_ptr(), response, encoded.len());
        Ok(encoded.len())
    }));
    match outcome {
        Ok(Ok(len)) => {
            *written = len;
            STATUS_OK
        }
        Ok(Err(error)) => {
            record_invocation_error(core.instance_id, error);
            STATUS_INTERNAL
        }
        Err(_) => {
            record_invocation_error(
                core.instance_id,
                NativeControlError::Native("native SQL callback panicked".into()),
            );
            STATUS_INTERNAL
        }
    }
}

struct InvocationGuard<'a> {
    core: &'a ControllerCore,
}

impl<'a> InvocationGuard<'a> {
    fn enter(core: &'a ControllerCore, deadline: Instant) -> Result<Self, NativeControlError> {
        if has_active_invocation(core.instance_id) {
            return Err(NativeControlError::Native("native SQL checkpoint reentrant invocation refused".into()));
        }
        {
            let mut lifecycle = core.lifecycle.lock().expect("checkpoint lifecycle");
            if lifecycle.state != CloseState::Open {
                return Err(NativeControlError::Native("native SQL checkpoint is closed".into()));
            }
            lifecycle.active += 1;
        }
        ACTIVE_INVOCATIONS.with(|slot| {
            slot.borrow_mut().push(ActiveInvocation { instance_id: core.instance_id, deadline, error: None });
        });
        Ok(Self { core })
    }

    fn take_error(&self) -> Option<NativeControlError> {
        ACTIVE_INVOCATIONS.with(|slot| {
            slot.borrow_mut()
                .iter_mut()
                .rev()
                .find(|entry| entry.instance_id == self.core.instance_id)
                .and_then(|entry| entry.error.take())
        })
    }
}

impl Drop for InvocationGuard<'_> {
    fn drop(&mut self) {
        ACTIVE_INVOCATIONS.with(|slot| {
            let mut stack = slot.borrow_mut();
            if let Some(pos) = stack.iter().rposition(|entry| entry.instance_id == self.core.instance_id) {
                stack.remove(pos);
            }
        });
        let mut lifecycle = self.core.lifecycle.lock().expect("checkpoint lifecycle");
        lifecycle.active = lifecycle.active.saturating_sub(1);
        self.core.condvar.notify_all();
    }
}

pub struct NativeSqlCheckpoint {
    core: Arc<ControllerCore>,
}

impl NativeSqlCheckpoint {
    pub fn open(
        backend: Arc<Backend>,
        config: NativeCheckpointConfiguration,
        read_only_preview: bool,
    ) -> Result<Arc<Self>, String> {
        if read_only_preview {
            return Err("native SQL checkpoint authority configuration is unsupported".into());
        }
        if let Some(pipeline) = backend.logical_outbox.get() {
            if pipeline.policy.capture_enabled && !pipeline.capture_enabled() {
                return Err("native SQL checkpoint authority configuration is unsupported".into());
            }
        }
        let maximum = config
            .document_bytes
            .checked_mul(REQUEST_DOCUMENT_SLOTS)
            .and_then(|n| {
                config.identity_bytes.checked_mul(REQUEST_IDENTITY_ESCAPE_SLOTS).and_then(|i| n.checked_add(i))
            })
            .and_then(|n| n.checked_add(ENVELOPE_BYTES))
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or_else(|| "native SQL checkpoint request capacity overflow".to_owned())?;

        let (symbols, lib_handle) = loader::load_library(&config.library_path, &config.sha256, config.binary_bytes)?;
        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let core = Arc::new(ControllerCore {
            instance_id,
            backend,
            config,
            maximum,
            symbols,
            handle: AtomicU64::new(0),
            lifecycle: Mutex::new(Lifecycle { state: CloseState::Open, active: 0 }),
            condvar: Condvar::new(),
            library_handle: Mutex::new(Some(lib_handle)),
        });

        let mut handle: u64 = 0;
        let status = unsafe {
            (core.symbols.open)(
                core.config.tenant_id,
                core.config.owner_user_id,
                core.config.document_bytes,
                core.config.identity_bytes,
                outer_callback_trampoline,
                Arc::as_ptr(&core).cast_mut().cast::<c_void>(),
                &mut handle,
            )
        };
        if status != STATUS_OK {
            if let Some(lib) = core.library_handle.lock().expect("library handle").take() {
                let _ = lib.unload();
            }
            core.lifecycle.lock().expect("lifecycle").state = CloseState::Closed;
            return Err(format!("native SQL checkpoint refused: {}", status_name(status)));
        }
        core.handle.store(handle, Ordering::Release);
        Ok(Arc::new(Self { core }))
    }

    pub fn maximum(&self) -> usize {
        self.core.maximum
    }

    pub fn control(
        &self,
        operation: &str,
        payload: &Value,
        deadline: Instant,
        response_bytes: usize,
    ) -> Result<Value, NativeControlError> {
        let now = Instant::now();
        if !operation.is_ascii()
            || operation.is_empty()
            || operation.len() > 32
            || response_bytes == 0
            || response_bytes > self.core.maximum
            || deadline <= now
            || deadline.duration_since(now) > Duration::from_secs(3600)
        {
            return Err(NativeControlError::Native("native SQL checkpoint invocation bounds invalid".into()));
        }
        let raw = pyjson::dumps(payload);
        if raw.len() > self.core.maximum {
            return Err(NativeControlError::Native("native SQL checkpoint request exceeds capacity".into()));
        }

        let guard = InvocationGuard::enter(&self.core, deadline)?;
        let mut output = vec![0u8; response_bytes];
        let mut written: usize = 0;
        let now_unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0;
        let remaining_ms = deadline.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0;
        let deadline_unix_ms = (now_unix_ms + remaining_ms).max(0.0) as u64;
        let handle = self.core.handle.load(Ordering::Acquire);
        let status = unsafe {
            (self.core.symbols.control)(
                handle,
                operation.as_ptr(),
                operation.len(),
                raw.as_ptr(),
                raw.len(),
                deadline_unix_ms,
                output.as_mut_ptr(),
                response_bytes,
                &mut written,
            )
        };
        let callback_error = guard.take_error();
        drop(guard);

        if let Some(error) = callback_error {
            return Err(error);
        }
        if status != STATUS_OK {
            return Err(NativeControlError::Native(format!("native SQL checkpoint refused: {}", status_name(status))));
        }
        if written == 0 || written > response_bytes {
            return Err(NativeControlError::Native("native SQL checkpoint response length invalid".into()));
        }
        pyjson::loads(&output[..written])
            .map_err(|_| NativeControlError::Native("native SQL checkpoint response invalid JSON".into()))
    }

    pub fn close(&self) -> Result<(), String> {
        if has_active_invocation(self.core.instance_id) {
            return Err("native SQL checkpoint close from callback refused".into());
        }
        {
            let mut lifecycle = self.core.lifecycle.lock().expect("checkpoint lifecycle");
            while lifecycle.state == CloseState::Closing {
                lifecycle = self.core.condvar.wait(lifecycle).expect("checkpoint lifecycle wait");
            }
            if lifecycle.state == CloseState::Closed {
                return Ok(());
            }
            if lifecycle.state == CloseState::Failed {
                return Err("native SQL checkpoint teardown failed; resources retained".into());
            }
            lifecycle.state = CloseState::Closing;
            self.core.condvar.notify_all();
            while lifecycle.active > 0 {
                lifecycle = self.core.condvar.wait(lifecycle).expect("checkpoint active wait");
            }
        }
        let handle = self.core.handle.load(Ordering::Acquire);
        let status = unsafe { (self.core.symbols.close)(handle) };
        if status != STATUS_OK {
            let mut lifecycle = self.core.lifecycle.lock().expect("checkpoint lifecycle");
            lifecycle.state = CloseState::Failed;
            self.core.condvar.notify_all();
            return Err(format!("native SQL checkpoint refused: {}", status_name(status)));
        }
        let unloaded = self
            .core
            .library_handle
            .lock()
            .expect("library handle")
            .take()
            .ok_or_else(|| "native SQL checkpoint is closed".to_owned())
            .and_then(LoadedLibraryHandle::unload);
        if let Err(error) = unloaded {
            let mut lifecycle = self.core.lifecycle.lock().expect("checkpoint lifecycle");
            lifecycle.state = CloseState::Failed;
            self.core.condvar.notify_all();
            return Err(error);
        }
        let mut lifecycle = self.core.lifecycle.lock().expect("checkpoint lifecycle");
        lifecycle.state = CloseState::Closed;
        self.core.condvar.notify_all();
        Ok(())
    }
}

impl Drop for NativeSqlCheckpoint {
    fn drop(&mut self) {
        let state = self.core.lifecycle.lock().expect("checkpoint lifecycle").state;
        if state == CloseState::Open {
            let _ = self.close();
        }
        // If teardown failed, deliberately leak the LoadedLibraryHandle so we
        // never dlclose code after an unproven join.
        if self.core.lifecycle.lock().expect("checkpoint lifecycle").state == CloseState::Failed {
            if let Some(retained) = self.core.library_handle.lock().expect("library handle").take() {
                std::mem::forget(retained);
            }
        }
    }
}
