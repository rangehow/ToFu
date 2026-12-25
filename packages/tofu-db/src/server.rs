//! Authenticated storage.v2 session state and semantic dispatch.
//!
//! A transport authenticates its private connection token before constructing
//! this object. The session then fixes owner/tenant authority for its lifetime,
//! performs exactly one Hello negotiation, and is the only supported bridge
//! from decoded protocol requests to the semantic executor.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use crate::authority::AuthorityDatabase;
use crate::authority_gc::AuthorityGarbageCollectionBudget;
use crate::generated_storage_operations::{StorageOperationKind, STORAGE_SCHEMA_VERSION};
use crate::generated_storage_v2::{
    DEFAULT_FRAME_MEMORY_BYTES, MAX_FRAME_BODY_BYTES, STATUS_BAD_REQUEST, STATUS_CONFLICT,
    STATUS_DEADLINE_ELAPSED, STATUS_FORBIDDEN, STATUS_INTEGRITY_FAILURE, STATUS_INTERNAL,
    STATUS_NOT_IMPLEMENTED, STATUS_RESOURCE_EXHAUSTED, STATUS_UNAVAILABLE,
    STREAMED_RESPONSE_CHUNK_BYTES,
};
use crate::protocol::{
    read_frame_or_eof_with_buffer_plan, read_frame_or_idle_with_buffer_plan,
    write_frame_with_buffer_plan, FrameBufferPlan, FrameRead, Hello, Message, NegotiatedProtocol,
    Request, Response, ResponseChunk,
};
use crate::semantic::{admit_request, admit_streamed_request, AdmissionError, AuthenticatedScope};
use crate::semantic_executor::{
    execute_admitted_request_with_notices, execute_search_admitted_request, SemanticExecutionError,
};
use crate::turn_search_projection::TurnSearchProjection;
#[path = "dispatch_response.rs"]
pub(crate) mod response;
use response::DispatchedResponse;

#[derive(Clone, Debug)]
pub struct FrameAdmissionBudget {
    shared: Arc<FrameAdmissionAtomics>,
    memory_hint_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameAdmissionMetrics {
    pub in_flight_frames: usize,
    pub in_flight_bytes: usize,
    pub peak_in_flight_frames: usize,
    pub peak_in_flight_bytes: usize,
    pub memory_buffer_bytes: usize,
    pub file_buffer_bytes: usize,
    pub owned_payload_bytes: usize,
}

#[derive(Debug, Default)]
struct FrameAdmissionAtomics {
    in_flight_frames: AtomicUsize,
    in_flight_bytes: AtomicUsize,
    peak_in_flight_frames: AtomicUsize,
    peak_in_flight_bytes: AtomicUsize,
    memory_buffer_bytes: AtomicUsize,
    file_buffer_bytes: AtomicUsize,
    owned_payload_bytes: AtomicUsize,
}

impl FrameAdmissionAtomics {
    fn checked_fetch_add(counter: &AtomicUsize, delta: usize) -> Option<usize> {
        let mut current = counter.load(Ordering::Acquire);
        loop {
            let next = current.checked_add(delta)?;
            match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(next),
                Err(observed) => current = observed,
            }
        }
    }
}

#[derive(Debug)]
pub struct FrameAdmissionGuard {
    shared: Arc<FrameAdmissionAtomics>,
    bytes: usize,
    storage: FrameStorage,
}

#[derive(Debug, Clone, Copy)]
enum FrameStorage {
    Memory,
    File,
    Payload,
}

impl FrameAdmissionBudget {
    pub fn new(memory_hint_bytes: usize) -> io::Result<Self> {
        Ok(Self {
            shared: Arc::default(),
            memory_hint_bytes,
        })
    }

    pub fn maximum() -> Self {
        Self::new(DEFAULT_FRAME_MEMORY_BYTES).expect("generated storage.v2 frame limits are valid")
    }

    pub fn admit(&self, bytes: usize) -> io::Result<FrameAdmissionGuard> {
        if bytes == 0 || bytes > MAX_FRAME_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "storage.v2 frame reservation is invalid",
            ));
        }
        self.admit_counted(bytes, FrameStorage::Memory)
    }

    pub fn plan_frame(&self, bytes: usize) -> io::Result<FrameBufferPlan<FrameAdmissionGuard>> {
        if bytes == 0 || bytes > MAX_FRAME_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid storage.v2 frame size",
            ));
        }
        let spilled = loop {
            let current = self.shared.memory_buffer_bytes.load(Ordering::Acquire);
            match current.checked_add(bytes) {
                Some(next) if next <= self.memory_hint_bytes => {
                    if self
                        .shared
                        .memory_buffer_bytes
                        .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        break false;
                    }
                }
                _ => break true,
            }
        };
        let storage = if spilled {
            self.shared
                .file_buffer_bytes
                .fetch_add(bytes, Ordering::AcqRel);
            FrameStorage::File
        } else {
            FrameStorage::Memory
        };
        match self.admit_totals(bytes, storage) {
            Ok(guard) => Ok(FrameBufferPlan { guard, spilled }),
            Err(error) => {
                match storage {
                    FrameStorage::Memory => {
                        self.shared
                            .memory_buffer_bytes
                            .fetch_sub(bytes, Ordering::AcqRel);
                    }
                    FrameStorage::File => {
                        self.shared
                            .file_buffer_bytes
                            .fetch_sub(bytes, Ordering::AcqRel);
                    }
                    FrameStorage::Payload => {}
                }
                Err(error)
            }
        }
    }

    fn admit_streamed_payload(&self, bytes: usize) -> io::Result<FrameAdmissionGuard> {
        if bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "storage.v2 streamed payload reservation is invalid",
            ));
        }
        self.admit_counted(bytes, FrameStorage::Payload)
    }

    fn admit_counted(
        &self,
        bytes: usize,
        storage: FrameStorage,
    ) -> io::Result<FrameAdmissionGuard> {
        let guard = self.admit_totals(bytes, storage)?;
        match storage {
            FrameStorage::Memory => {
                self.shared
                    .memory_buffer_bytes
                    .fetch_add(bytes, Ordering::AcqRel);
            }
            FrameStorage::File => {
                self.shared
                    .file_buffer_bytes
                    .fetch_add(bytes, Ordering::AcqRel);
            }
            FrameStorage::Payload => {
                self.shared
                    .owned_payload_bytes
                    .fetch_add(bytes, Ordering::AcqRel);
            }
        }
        Ok(guard)
    }

    fn admit_totals(&self, bytes: usize, storage: FrameStorage) -> io::Result<FrameAdmissionGuard> {
        let Some(next_frames) =
            FrameAdmissionAtomics::checked_fetch_add(&self.shared.in_flight_frames, 1)
        else {
            return Err(io::Error::other(
                "storage.v2 frame count accounting overflow",
            ));
        };
        let Some(next_bytes) =
            FrameAdmissionAtomics::checked_fetch_add(&self.shared.in_flight_bytes, bytes)
        else {
            self.shared.in_flight_frames.fetch_sub(1, Ordering::AcqRel);
            return Err(crate::resource_exhaustion::accounting_overflow(
                "storage.v2 frame byte accounting overflow",
            ));
        };
        self.shared
            .peak_in_flight_frames
            .fetch_max(next_frames, Ordering::AcqRel);
        self.shared
            .peak_in_flight_bytes
            .fetch_max(next_bytes, Ordering::AcqRel);
        Ok(FrameAdmissionGuard {
            shared: Arc::clone(&self.shared),
            bytes,
            storage,
        })
    }

    pub fn metrics(&self) -> io::Result<FrameAdmissionMetrics> {
        Ok(FrameAdmissionMetrics {
            in_flight_frames: self.shared.in_flight_frames.load(Ordering::Acquire),
            in_flight_bytes: self.shared.in_flight_bytes.load(Ordering::Acquire),
            peak_in_flight_frames: self.shared.peak_in_flight_frames.load(Ordering::Acquire),
            peak_in_flight_bytes: self.shared.peak_in_flight_bytes.load(Ordering::Acquire),
            memory_buffer_bytes: self.shared.memory_buffer_bytes.load(Ordering::Acquire),
            file_buffer_bytes: self.shared.file_buffer_bytes.load(Ordering::Acquire),
            owned_payload_bytes: self.shared.owned_payload_bytes.load(Ordering::Acquire),
        })
    }
}

impl Drop for FrameAdmissionGuard {
    fn drop(&mut self) {
        self.shared.in_flight_frames.fetch_sub(1, Ordering::AcqRel);
        self.shared
            .in_flight_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
        match self.storage {
            FrameStorage::Memory => {
                self.shared
                    .memory_buffer_bytes
                    .fetch_sub(self.bytes, Ordering::AcqRel);
            }
            FrameStorage::File => {
                self.shared
                    .file_buffer_bytes
                    .fetch_sub(self.bytes, Ordering::AcqRel);
            }
            FrameStorage::Payload => {
                self.shared
                    .owned_payload_bytes
                    .fetch_sub(self.bytes, Ordering::AcqRel);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ConnectionMetrics {
    pub request_frames: u64,
    pub response_frames: u64,
}

/// Wire representation, shared by response emission and pre-effect admission.
/// It is not a resident-memory quota: existing frame owners admit each chunk.
pub(crate) const MAX_STREAMED_RESPONSE_BYTES: u64 =
    (u32::MAX as u64 + 1) * STREAMED_RESPONSE_CHUNK_BYTES as u64;

fn write_response_frames(
    writer: &mut impl Write,
    mut response: Response,
    frame_budget: &FrameAdmissionBudget,
) -> io::Result<u64> {
    if response.status != 0 || response.payload.len() <= STREAMED_RESPONSE_CHUNK_BYTES {
        write_frame_with_buffer_plan(writer, &Message::Response(response), |bytes| {
            frame_budget.plan_frame(bytes)
        })?;
        return Ok(1);
    }
    let chunk_count = response
        .payload
        .len()
        .div_ceil(STREAMED_RESPONSE_CHUNK_BYTES);
    if response.payload.len() as u64 > MAX_STREAMED_RESPONSE_BYTES {
        return Err(io::Error::other(
            "storage.v2 streamed response chunk contract is inconsistent",
        ));
    }
    let stream_id = response.correlation_id;
    for (chunk_index, payload) in response
        .payload
        .chunks(STREAMED_RESPONSE_CHUNK_BYTES)
        .enumerate()
    {
        let chunk = Message::ResponseChunk(ResponseChunk {
            correlation_id: response.correlation_id,
            schema_id: response.schema_id,
            payload: payload.to_vec(),
            stream_id,
            chunk_index: u32::try_from(chunk_index)
                .map_err(|_| io::Error::other("storage.v2 response chunk index overflow"))?,
            final_chunk: chunk_index + 1 == chunk_count,
        });
        write_frame_with_buffer_plan(writer, &chunk, |bytes| frame_budget.plan_frame(bytes))?;
    }
    response.payload.clear();
    write_frame_with_buffer_plan(writer, &Message::Response(response), |bytes| {
        frame_budget.plan_frame(bytes)
    })?;
    u64::try_from(chunk_count + 1)
        .map_err(|_| io::Error::other("storage.v2 response metric overflow"))
}

struct PendingStreamedRequest {
    correlation_id: [u8; 16],
    deadline_unix_ms: u64,
    owner_id: u64,
    tenant_id: Option<u64>,
    command_id: Option<String>,
    schema_id: u32,
    stream_id: [u8; 16],
    next_chunk_index: u64,
    complete: bool,
    total_payload_bytes: usize,
    payload: Vec<u8>,
    _reservation: FrameAdmissionGuard,
}

impl PendingStreamedRequest {
    fn append_map(
        pending_map: &mut HashMap<[u8; 16], Self>,
        chunk: crate::protocol::BlobChunk,
        session: &StorageV2Session,
        frame_budget: &FrameAdmissionBudget,
        now_unix_ms: u64,
    ) -> io::Result<()> {
        let mut entry = pending_map.remove(&chunk.correlation_id);
        let result = Self::append(&mut entry, chunk, session, frame_budget, now_unix_ms);
        if let Some(state) = entry {
            pending_map.insert(state.correlation_id, state);
        }
        result
    }

    fn append(
        pending: &mut Option<Self>,
        chunk: crate::protocol::BlobChunk,
        session: &StorageV2Session,
        frame_budget: &FrameAdmissionBudget,
        now_unix_ms: u64,
    ) -> io::Result<()> {
        let total_payload_bytes = usize::try_from(chunk.total_payload_bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "storage.v2 streamed request declared total exceeds this platform",
            )
        })?;
        if chunk.owner_id != session.authenticated_scope.owner_id
            || chunk.tenant_id != session.authenticated_scope.tenant_id
            || chunk.schema_id != session.negotiated.schema_id
            || chunk.deadline_unix_ms <= now_unix_ms
            || chunk.payload.is_empty()
            || total_payload_bytes == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "storage.v2 streamed request identity or deadline differs",
            ));
        }
        if pending.is_none() {
            if chunk.chunk_index != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "storage.v2 streamed request must begin at chunk zero",
                ));
            }
            let reservation = frame_budget.admit_streamed_payload(total_payload_bytes)?;
            let mut payload = Vec::new();
            payload
                .try_reserve_exact(total_payload_bytes)
                .map_err(|_| {
                    crate::resource_exhaustion::reservation_failure(
                        "storage.v2 streamed request allocation failed",
                    )
                })?;
            *pending = Some(Self {
                correlation_id: chunk.correlation_id,
                deadline_unix_ms: chunk.deadline_unix_ms,
                owner_id: chunk.owner_id,
                tenant_id: chunk.tenant_id,
                command_id: chunk.command_id.clone(),
                schema_id: chunk.schema_id,
                stream_id: chunk.stream_id,
                next_chunk_index: 0,
                complete: false,
                total_payload_bytes,
                payload,
                _reservation: reservation,
            });
        }
        let state = pending.as_mut().expect("stream state was initialized");
        let next_payload_bytes = state
            .payload
            .len()
            .checked_add(chunk.payload.len())
            .filter(|next| *next <= state.total_payload_bytes);
        if state.complete
            || chunk.correlation_id != state.correlation_id
            || chunk.deadline_unix_ms != state.deadline_unix_ms
            || chunk.owner_id != state.owner_id
            || chunk.tenant_id != state.tenant_id
            || chunk.command_id != state.command_id
            || chunk.schema_id != state.schema_id
            || chunk.stream_id != state.stream_id
            || total_payload_bytes != state.total_payload_bytes
            || u64::from(chunk.chunk_index) != state.next_chunk_index
            || next_payload_bytes.is_none()
            || chunk.final_chunk != (next_payload_bytes == Some(state.total_payload_bytes))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "storage.v2 streamed request chunk sequence differs or exceeds its bound",
            ));
        }
        state.payload.extend_from_slice(&chunk.payload);
        state.next_chunk_index += 1;
        state.complete = chunk.final_chunk;
        Ok(())
    }

    fn consume(self, request: Request) -> io::Result<(Request, Vec<FrameAdmissionGuard>)> {
        if !self.complete
            || !request.payload.is_empty()
            || request.correlation_id != self.correlation_id
            || request.deadline_unix_ms != self.deadline_unix_ms
            || request.owner_id != self.owner_id
            || request.tenant_id != self.tenant_id
            || request.command_id != self.command_id
            || request.schema_id != self.schema_id
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "storage.v2 streamed request terminator differs from its chunks",
            ));
        }
        Ok((
            Request {
                payload: self.payload,
                ..request
            },
            vec![self._reservation],
        ))
    }
}
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

pub struct StorageV2Authenticator {
    authenticated_scope: AuthenticatedScope,
    token_witness: [u8; 32],
}

impl StorageV2Authenticator {
    pub fn new(
        auth_token: &[u8; crate::protocol::AUTH_TOKEN_BYTES],
        authenticated_scope: AuthenticatedScope,
    ) -> io::Result<Self> {
        if auth_token.iter().all(|byte| *byte == 0)
            || authenticated_scope.owner_id == 0
            || authenticated_scope.tenant_id == Some(0)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid storage.v2 authentication configuration",
            ));
        }
        Ok(Self {
            authenticated_scope,
            token_witness: Sha256::digest(auth_token).into(),
        })
    }

    pub(crate) fn scope(&self) -> AuthenticatedScope {
        self.authenticated_scope
    }

    pub fn authenticate(&self, hello: &Hello) -> io::Result<StorageV2Session> {
        let mut candidate_witness: [u8; 32] = Sha256::digest(hello.auth_token.as_slice()).into();
        let authenticated = bool::from(candidate_witness.ct_eq(&self.token_witness));
        candidate_witness.zeroize();
        if !authenticated {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "storage.v2 authentication failed",
            ));
        }
        let negotiated = hello.negotiate(&[STORAGE_SCHEMA_VERSION])?;
        Ok(StorageV2Session {
            authenticated_scope: self.authenticated_scope,
            negotiated,
        })
    }
}

impl fmt::Debug for StorageV2Authenticator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StorageV2Authenticator")
            .field("authenticated_scope", &self.authenticated_scope)
            .field("token_witness", &"<redacted>")
            .finish()
    }
}

impl Drop for StorageV2Authenticator {
    fn drop(&mut self) {
        self.token_witness.zeroize();
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StorageV2Session {
    authenticated_scope: AuthenticatedScope,
    negotiated: NegotiatedProtocol,
}

#[path = "server_bindings.rs"]
mod bindings;
pub(crate) use bindings::{OwnedStorageV2Stores, StorageV2Stores};

impl StorageV2Session {
    pub const fn negotiated(&self) -> NegotiatedProtocol {
        self.negotiated
    }

    pub fn dispatch(
        &self,
        database: &mut AuthorityDatabase,
        request: &Request,
        now_unix_ms: u64,
    ) -> Response {
        let admitted = match self.admit(request, now_unix_ms) {
            Ok(admitted) => admitted,
            Err(response) => return response,
        };
        if admitted.operation.name == "conversation.search" {
            return error_response(
                request,
                self.negotiated.schema_id,
                SessionDispatchError::Execution(SemanticExecutionError::StorageUnavailable),
            );
        }
        self.dispatch_admitted(
            database,
            admitted,
            now_unix_ms,
            AuthorityGarbageCollectionBudget::conservative(),
        )
        .into_response()
    }

    pub(crate) fn admit<'request>(
        &self,
        request: &'request Request,
        now_unix_ms: u64,
    ) -> Result<crate::semantic::AdmittedRequest<'request>, Response> {
        admit_request(
            request,
            self.negotiated,
            self.authenticated_scope,
            now_unix_ms,
        )
        .map_err(|error| {
            error_response(
                request,
                self.negotiated.schema_id,
                SessionDispatchError::Admission(error),
            )
        })
    }

    fn admit_streamed<'request>(
        &self,
        request: &'request Request,
        now_unix_ms: u64,
    ) -> Result<crate::semantic::AdmittedRequest<'request>, Response> {
        admit_streamed_request(
            request,
            self.negotiated,
            self.authenticated_scope,
            now_unix_ms,
            usize::MAX,
        )
        .map_err(|error| {
            error_response(
                request,
                self.negotiated.schema_id,
                SessionDispatchError::Admission(error),
            )
        })
    }

    pub(crate) fn dispatch_admitted(
        &self,
        database: &mut AuthorityDatabase,
        admitted: crate::semantic::AdmittedRequest<'_>,
        now_unix_ms: u64,
        authority_gc_budget: AuthorityGarbageCollectionBudget,
    ) -> DispatchedResponse {
        let mut notices = Vec::new();
        let result = execute_admitted_request_with_notices(
            database,
            admitted,
            now_unix_ms,
            authority_gc_budget,
            &mut notices,
        );
        self.finish_admitted(admitted, result, notices)
    }

    /// Speculative cache-only fast-path execution: any cold-block miss or error
    /// returns `None` silently without logging a `request_error`, letting the
    /// caller fall back to a pinned replica that executes and reports normally.
    pub(crate) fn dispatch_admitted_cache_only(
        &self,
        database: &mut AuthorityDatabase,
        admitted: crate::semantic::AdmittedRequest<'_>,
        now_unix_ms: u64,
        authority_gc_budget: AuthorityGarbageCollectionBudget,
    ) -> Option<DispatchedResponse> {
        let mut notices = Vec::new();
        let result = execute_admitted_request_with_notices(
            database,
            admitted,
            now_unix_ms,
            authority_gc_budget,
            &mut notices,
        );
        if database.cache_only_missed() || result.is_err() {
            return None;
        }
        let response = self.finish_admitted(admitted, result, notices);
        (response.status == 0).then_some(response)
    }

    pub(crate) fn dispatch_admitted_compiled(
        &self,
        database: &mut AuthorityDatabase,
        admitted: crate::semantic::AdmittedRequest<'_>,
        ir: &crate::transaction_ir::TransactionIr,
        now_unix_ms: u64,
    ) -> DispatchedResponse {
        let mut notices = Vec::new();
        let result = crate::semantic_executor::execute_compiled_ir_with_notices(
            database,
            admitted,
            ir,
            now_unix_ms,
            &mut notices,
        );
        self.finish_admitted(admitted, result, notices)
    }

    fn finish_admitted(
        &self,
        admitted: crate::semantic::AdmittedRequest<'_>,
        result: Result<crate::transaction_ir::IrResponse, SemanticExecutionError>,
        notices: Vec<crate::authority::ConversationCommitNotice>,
    ) -> DispatchedResponse {
        let request = admitted.request;
        let result = result
            .and_then(|payload| {
                if notices.is_empty() {
                    return Ok(payload);
                }
                if !payload.json_proven() {
                    serde_json::from_slice::<serde::de::IgnoredAny>(&payload).map_err(|_| {
                        crate::semantic_executor::integrity_failure(
                            "commit notice payload is not valid JSON",
                        )
                    })?;
                }
                let mut out = Vec::with_capacity(payload.len() + 128 + notices.len() * 112);
                let encode_err = || {
                    crate::semantic_executor::integrity_failure(
                        "failed to serialize the commit-event envelope",
                    )
                };
                out.extend_from_slice(b"{\"_storageCommitContract\":");
                serde_json::to_writer(
                    &mut out,
                    crate::generated_storage_v2::COMMITTED_EVENTS_CONTRACT,
                )
                .map_err(|_| encode_err())?;
                out.extend_from_slice(b",\"value\":");
                out.extend_from_slice(&payload);
                out.extend_from_slice(b",\"events\":[");
                for (idx, notice) in notices.iter().enumerate() {
                    if idx > 0 {
                        out.push(b',');
                    }
                    out.extend_from_slice(b"{\"contract\":");
                    serde_json::to_writer(
                        &mut out,
                        crate::generated_storage_v2::COMMIT_NOTICE_CONTRACT,
                    )
                    .map_err(|_| encode_err())?;
                    out.extend_from_slice(b",\"topic\":\"conversation\",\"userId\":");
                    let _ = write!(out, "{}", notice.user_id);
                    out.extend_from_slice(b",\"key\":");
                    serde_json::to_writer(&mut out, &notice.key).map_err(|_| encode_err())?;
                    out.extend_from_slice(b",\"sequence\":");
                    let _ = write!(out, "{}}}", notice.sequence);
                }
                out.extend_from_slice(b"]}");
                Ok(crate::transaction_ir::IrResponse::unverified(out))
            })
            .map_err(SessionDispatchError::Execution);
        match result {
            Ok(payload) => DispatchedResponse::successful(request, payload),
            Err(error) => error_response(request, self.negotiated.schema_id, error).into(),
        }
    }

    fn dispatch_search_on_database(
        &self,
        database: &AuthorityDatabase,
        owner_admitted: bool,
        pending_invalidations: bool,
        admitted: crate::semantic::AdmittedRequest<'_>,
        now_unix_ms: u64,
    ) -> Response {
        let request = admitted.request;
        let result = crate::semantic_executor::execute_search_admitted_on_database(
            database,
            owner_admitted,
            pending_invalidations,
            admitted,
            now_unix_ms,
        )
        .map_err(SessionDispatchError::Execution);
        match result {
            Ok(payload) => Response {
                correlation_id: request.correlation_id,
                schema_id: request.schema_id,
                payload,
                status: 0,
                error_code: None,
                error_message: None,
                retryable: false,
            },
            Err(error) => error_response(request, self.negotiated.schema_id, error),
        }
    }

    fn dispatch_search_admitted(
        &self,
        projection: &TurnSearchProjection,
        admitted: crate::semantic::AdmittedRequest<'_>,
        now_unix_ms: u64,
    ) -> Response {
        let request = admitted.request;
        let result = execute_search_admitted_request(projection, admitted, now_unix_ms)
            .map_err(SessionDispatchError::Execution);
        match result {
            Ok(payload) => Response {
                correlation_id: request.correlation_id,
                schema_id: request.schema_id,
                payload,
                status: 0,
                error_code: None,
                error_message: None,
                retryable: false,
            },
            Err(error) => error_response(request, self.negotiated.schema_id, error),
        }
    }

    pub fn dispatch_message(
        &self,
        database: &mut AuthorityDatabase,
        message: &Message,
        now_unix_ms: u64,
    ) -> io::Result<Message> {
        let Message::Request(request) = message else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negotiated storage.v2 session accepts only request messages",
            ));
        };
        Ok(Message::Response(self.dispatch(
            database,
            request,
            now_unix_ms,
        )))
    }
}

enum AuthorityAcquisition<'database> {
    Acquired(AuthorityGuard<'database>),
    DeadlineElapsed,
    ConnectionClosed,
}

/// Field drop order releases the mutex before notifying the Condvar and waking
/// the next FIFO waiter.
enum AuthorityPermit<'database> {
    Synchronous {
        _permit: crate::authority_admission::Permit<'database>,
    },
    #[cfg(test)]
    Queued {
        _permit: crate::authority_admission::OwnedPermit,
    },
}

impl AuthorityPermit<'_> {
    fn admission(&self) -> &crate::authority_admission::AuthorityAdmission {
        match self {
            Self::Synchronous { _permit } => _permit.admission(),
            #[cfg(test)]
            Self::Queued { _permit } => _permit.admission(),
        }
    }
}

struct AuthorityGuard<'database> {
    authority: MutexGuard<'database, AuthorityDatabase>,
    _authority_release: crate::authority_admission::OwnedAuthorityReleaseSignal,
    _permit: AuthorityPermit<'database>,
    _profile_hold: crate::request_profile::Probe,
}

impl std::ops::Deref for AuthorityGuard<'_> {
    type Target = AuthorityDatabase;
    fn deref(&self) -> &Self::Target {
        &self.authority
    }
}

impl std::ops::DerefMut for AuthorityGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.authority
    }
}

/// Rotation-parking budget: a command rejected with rotation backpressure is
/// replayed in place up to this many install-window waits before the client
/// sees the same busy response it already retries.
const MAX_ROTATION_PARKS: u8 = 16;
/// Liveness fallback for one install-window wait. Installs always signal the
/// rotation barrier, so the slice stays short.
const ROTATION_PARK_SLICE: Duration = Duration::from_millis(25);
/// Do not park when the request deadline cannot fit another dispatch plus
/// its durability wait.
const MIN_ROTATION_REDISPATCH_MILLIS: u64 = 32;

fn acquire_authority_until<'database>(
    database: &'database Mutex<AuthorityDatabase>,
    remaining_millis: u64,
    connection_alive: &mut impl FnMut() -> bool,
    admission: &'database crate::authority_admission::AuthorityAdmission,
) -> io::Result<AuthorityAcquisition<'database>> {
    let _stage = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_AUTHORITY_WAIT);
    let started_at = Instant::now();
    let wait_budget = Duration::from_millis(remaining_millis);
    let fifo = crate::request_profile::Probe::new(crate::request_profile::FIFO_WAIT);
    let _permit = match admission.acquire(started_at + wait_budget, connection_alive)? {
        crate::authority_admission::Admission::Entered(permit) => {
            AuthorityPermit::Synchronous { _permit: permit }
        }
        crate::authority_admission::Admission::DeadlineElapsed => {
            return Ok(AuthorityAcquisition::DeadlineElapsed)
        }
        crate::authority_admission::Admission::ConnectionClosed => {
            return Ok(AuthorityAcquisition::ConnectionClosed)
        }
    };
    drop(fifo);
    acquire_authority_permit_until(
        database,
        started_at,
        wait_budget,
        connection_alive,
        _permit,
        _stage,
    )
}

#[cfg(test)]
fn acquire_authority_owned_until<'database>(
    database: &'database Mutex<AuthorityDatabase>,
    remaining_millis: u64,
    connection_alive: &mut impl FnMut() -> bool,
    admission: &crate::authority_admission::AuthorityAdmission,
    permit: crate::authority_admission::OwnedPermit,
) -> io::Result<AuthorityAcquisition<'database>> {
    if !permit.belongs_to(admission) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "queued permit belongs to another authority admission",
        ));
    }
    let stage = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_AUTHORITY_WAIT);
    acquire_authority_permit_until(
        database,
        Instant::now(),
        Duration::from_millis(remaining_millis),
        connection_alive,
        AuthorityPermit::Queued { _permit: permit },
        stage,
    )
}

/// Bounded liveness fallback for `Condvar::wait_timeout` while waiting on the
/// authority mutex so connection cancellation is still observed promptly even
/// if an uninstrumented holder releases the mutex. Foreground and background
/// holders signal the Condvar immediately on drop.
const AUTHORITY_MUTEX_WAIT_SLICE: Duration = Duration::from_millis(25);

fn acquire_authority_permit_until<'database>(
    database: &'database Mutex<AuthorityDatabase>,
    started_at: Instant,
    wait_budget: Duration,
    connection_alive: &mut impl FnMut() -> bool,
    _permit: AuthorityPermit<'database>,
    _stage: crate::fsync_stats::StageTimer,
) -> io::Result<AuthorityAcquisition<'database>> {
    let mutex_wait = crate::request_profile::Probe::new(crate::request_profile::MUTEX_WAIT);
    // Only a `WouldBlock` below starts this observer: an uncontended
    // `try_lock` success records no foreground wait pressure.
    let mut contended_wait =
        crate::authority_admission::ContendedForegroundWait::new(_permit.admission());
    loop {
        let observed_release = _permit.admission().release_generation();
        match database.try_lock() {
            Ok(authority) => {
                authority.note_foreground_admission();
                let authority_release =
                    crate::authority_admission::OwnedAuthorityReleaseSignal::new(
                        authority.authority_admission(),
                    );
                drop(mutex_wait);
                drop(_stage);
                drop(contended_wait);
                return Ok(AuthorityAcquisition::Acquired(AuthorityGuard {
                    authority,
                    _authority_release: authority_release,
                    _permit,
                    _profile_hold: crate::request_profile::Probe::new(
                        crate::request_profile::AUTHORITY_HOLD,
                    ),
                }));
            }
            Err(TryLockError::Poisoned(_)) => {
                return Err(io::Error::other("storage.v2 authority mutex is poisoned"));
            }
            Err(TryLockError::WouldBlock) => {
                if !connection_alive() {
                    return Ok(AuthorityAcquisition::ConnectionClosed);
                }
                let elapsed = started_at.elapsed();
                if elapsed >= wait_budget {
                    return Ok(AuthorityAcquisition::DeadlineElapsed);
                }
                let slice = (wait_budget - elapsed).min(AUTHORITY_MUTEX_WAIT_SLICE);
                contended_wait.start();
                _permit
                    .admission()
                    .wait_for_release_timeout(observed_release, slice)?;
            }
        }
    }
}

/// Pin saturation waits outside the authority mutex. Writer reservations
/// remain available, cancellation is polled at most 25 ms apart, and a pin
/// release wakes readers immediately without extending their deadline.
#[allow(clippy::large_enum_variant)]
enum ReadReplicaAcquisition {
    Built(AuthorityDatabase),
    DeadlineElapsed,
    ConnectionClosed,
}

// Keep acquisition/wait failures as transport errors and replica-construction
// failures as semantic errors on commands, matching the original boundaries.
#[allow(clippy::large_enum_variant)]
enum ReplicaBuildOutcome {
    Built(AuthorityDatabase),
    DeadlineElapsed,
    ConnectionClosed,
    Rejected(io::Error),
}

#[derive(Clone, Copy)]
enum ReplicaPurpose {
    Query,
    Preparation,
}

#[cfg(test)]
fn build_read_replica_until(
    database: &Mutex<AuthorityDatabase>,
    remaining_millis: u64,
    connection_alive: &mut impl FnMut() -> bool,
    admission: &crate::authority_admission::AuthorityAdmission,
) -> io::Result<ReadReplicaAcquisition> {
    match build_replica_until(
        database,
        remaining_millis,
        connection_alive,
        admission,
        ReplicaPurpose::Query,
        None,
    )? {
        ReplicaBuildOutcome::Built(replica) => Ok(ReadReplicaAcquisition::Built(replica)),
        ReplicaBuildOutcome::DeadlineElapsed => Ok(ReadReplicaAcquisition::DeadlineElapsed),
        ReplicaBuildOutcome::ConnectionClosed => Ok(ReadReplicaAcquisition::ConnectionClosed),
        ReplicaBuildOutcome::Rejected(error) => Err(error),
    }
}

fn build_query_replica_until(
    database: &Mutex<AuthorityDatabase>,
    remaining_millis: u64,
    connection_alive: &mut impl FnMut() -> bool,
    admission: &crate::authority_admission::AuthorityAdmission,
    published: Option<&crate::authority::PublishedQueryView>,
) -> io::Result<ReadReplicaAcquisition> {
    match build_replica_until(
        database,
        remaining_millis,
        connection_alive,
        admission,
        ReplicaPurpose::Query,
        published,
    )? {
        ReplicaBuildOutcome::Built(replica) => Ok(ReadReplicaAcquisition::Built(replica)),
        ReplicaBuildOutcome::DeadlineElapsed => Ok(ReadReplicaAcquisition::DeadlineElapsed),
        ReplicaBuildOutcome::ConnectionClosed => Ok(ReadReplicaAcquisition::ConnectionClosed),
        ReplicaBuildOutcome::Rejected(error) => Err(error),
    }
}

fn build_replica_until(
    database: &Mutex<AuthorityDatabase>,
    remaining_millis: u64,
    connection_alive: &mut impl FnMut() -> bool,
    admission: &crate::authority_admission::AuthorityAdmission,
    purpose: ReplicaPurpose,
    published: Option<&crate::authority::PublishedQueryView>,
) -> io::Result<ReplicaBuildOutcome> {
    let started_at = Instant::now();
    let wait_budget = Duration::from_millis(remaining_millis);
    if !connection_alive() {
        return Ok(ReplicaBuildOutcome::ConnectionClosed);
    }
    if wait_budget.is_zero() {
        return Ok(ReplicaBuildOutcome::DeadlineElapsed);
    }
    if database.is_poisoned() {
        return Err(io::Error::other("storage.v2 authority mutex is poisoned"));
    }
    if let Some(view) = published {
        let result = {
            let _probe = crate::request_profile::Probe::new(crate::request_profile::REPLICA_BUILD);
            match purpose {
                ReplicaPurpose::Query => view.try_build(),
                ReplicaPurpose::Preparation => view.try_build_preparation(),
            }
        };
        match result {
            Some(Ok(replica)) => return Ok(ReplicaBuildOutcome::Built(replica)),
            Some(Err(error)) => return Ok(ReplicaBuildOutcome::Rejected(error)),
            None => {
                crate::request_profile::work(crate::request_profile::Work::PublishedReadFallback, 1)
            }
        }
    }
    // Root capture still needs writer/GC exclusion; no separate capacity queue.
    let remaining = wait_budget.saturating_sub(started_at.elapsed());
    if remaining.as_millis() == 0 {
        return Ok(ReplicaBuildOutcome::DeadlineElapsed);
    }
    match acquire_authority_until(
        database,
        remaining.as_millis() as u64,
        connection_alive,
        admission,
    )? {
        AuthorityAcquisition::Acquired(authority) => {
            let probe = crate::request_profile::Probe::new(crate::request_profile::REPLICA_BUILD);
            let captured = match purpose {
                // The writer's state may hold commits the WAL has not yet
                // acknowledged; a query answers from it only once it is.
                ReplicaPurpose::Query => authority
                    .build_read_replica()
                    .and_then(|replica| Ok((replica, authority.wal_acknowledgement_witness()?))),
                // A command's response waits for its own, later witness.
                ReplicaPurpose::Preparation => authority
                    .build_preparation_replica()
                    .map(|replica| (replica, None)),
            };
            drop(authority);
            drop(probe);
            let (replica, acknowledgement) = match captured {
                Ok(captured) => captured,
                Err(error) => return Ok(ReplicaBuildOutcome::Rejected(error)),
            };
            if let Some((barrier, witness)) = acknowledgement {
                let _wait =
                    crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_WAL_BARRIER_WAIT);
                match barrier.wait_acknowledged(&witness, started_at + wait_budget) {
                    Ok(()) => {}
                    Err(error) if crate::wal::is_barrier_deadline(&error) => {
                        return Ok(ReplicaBuildOutcome::DeadlineElapsed)
                    }
                    Err(error) => return Ok(ReplicaBuildOutcome::Rejected(error)),
                }
            }
            Ok(ReplicaBuildOutcome::Built(replica))
        }
        AuthorityAcquisition::DeadlineElapsed => Ok(ReplicaBuildOutcome::DeadlineElapsed),
        AuthorityAcquisition::ConnectionClosed => Ok(ReplicaBuildOutcome::ConnectionClosed),
    }
}

/// Default budget for retiring an idle authenticated session at a frame
/// boundary. Healthy pooled client sessions idle far longer than the socket
/// mid-frame I/O bound (30 s), so the connection loop must not treat the
/// first-byte wait lapsing as a wedged peer; only a full idle budget lapse
/// closes the session, and it closes cleanly — the client's pooled-session
/// liveness probe then observes the EOF before reusing the session.
pub(crate) const DEFAULT_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

pub fn serve_connection(
    reader: &mut impl Read,
    writer: &mut impl Write,
    database: &Mutex<AuthorityDatabase>,
    authenticator: &StorageV2Authenticator,
    frame_budget: &FrameAdmissionBudget,
    now_unix_ms: impl FnMut() -> u64,
) -> io::Result<ConnectionMetrics> {
    serve_connection_until(
        reader,
        writer,
        StorageV2Stores::new(database, None),
        authenticator,
        frame_budget,
        DEFAULT_SESSION_IDLE_TIMEOUT,
        now_unix_ms,
        || true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn serve_connection_until(
    reader: &mut impl Read,
    writer: &mut impl Write,
    stores: StorageV2Stores<'_>,
    authenticator: &StorageV2Authenticator,
    frame_budget: &FrameAdmissionBudget,
    idle_timeout: Duration,
    mut now_unix_ms: impl FnMut() -> u64,
    mut connection_alive: impl FnMut() -> bool,
) -> io::Result<ConnectionMetrics> {
    let first = read_frame_or_eof_with_buffer_plan(reader, |bytes| frame_budget.plan_frame(bytes))?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "storage.v2 connection closed before Hello",
            )
        })?;
    let Message::Hello(hello) = first else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "storage.v2 first frame must be Hello",
        ));
    };
    let session = authenticator.authenticate(&hello)?;
    let acknowledgement = Message::Response(Response {
        correlation_id: hello.correlation_id,
        schema_id: session.negotiated().schema_id,
        payload: Vec::new(),
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    });
    write_frame_with_buffer_plan(writer, &acknowledgement, |bytes| {
        frame_budget.plan_frame(bytes)
    })?;

    let mut metrics = ConnectionMetrics {
        request_frames: 0,
        response_frames: 1,
    };
    let mut pending_streamed_request = None;
    let mut idle_since: Option<Instant> = None;
    loop {
        if !connection_alive() {
            return Ok(metrics);
        }
        let message = match read_frame_or_idle_with_buffer_plan(reader, |bytes| {
            frame_budget.plan_frame(bytes)
        }) {
            Ok(FrameRead::Message(message)) => {
                idle_since = None;
                message
            }
            Ok(FrameRead::Eof) => return Ok(metrics),
            Ok(FrameRead::IdleLapsed) => {
                if !connection_alive() {
                    return Ok(metrics);
                }
                // Between frames the socket read timeout marks an idle
                // peer, not a wedged one — a stall after the first byte
                // still errors out mid-frame below. Re-arm the wait until
                // the session idle budget lapses; only then retire the
                // connection, at a frame boundary, where the peer
                // observes a clean close instead of a reset mid-request.
                let started = idle_since.get_or_insert_with(Instant::now);
                if started.elapsed() >= idle_timeout {
                    return Ok(metrics);
                }
                continue;
            }
            Err(error)
                if !connection_alive()
                    && matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                return Ok(metrics);
            }
            Err(error) => return Err(error),
        };
        let admitted_at_ms = now_unix_ms();
        let (request, streamed, _stream_reservations) = match message {
            Message::BlobChunk(chunk) => {
                PendingStreamedRequest::append(
                    &mut pending_streamed_request,
                    chunk,
                    &session,
                    frame_budget,
                    admitted_at_ms,
                )?;
                metrics.request_frames = metrics
                    .request_frames
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("storage.v2 request metric overflow"))?;
                continue;
            }
            Message::Request(request) => {
                if let Some(pending) = pending_streamed_request.take() {
                    let (request, reservations) = pending.consume(request)?;
                    (request, true, reservations)
                } else {
                    (request, false, Vec::new())
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "negotiated storage.v2 session accepts only request or blob-chunk messages",
                ));
            }
        };
        let response = match dispatch_one_request(
            &stores,
            &session,
            &request,
            streamed,
            admitted_at_ms,
            &mut now_unix_ms,
            &mut connection_alive,
        )? {
            RequestDispatch::Responded(response) => response,
            RequestDispatch::ConnectionClosed => return Ok(metrics),
        };
        metrics.request_frames = metrics
            .request_frames
            .checked_add(1)
            .ok_or_else(|| io::Error::other("storage.v2 request metric overflow"))?;
        drop(_stream_reservations);
        let written_response_frames =
            write_response_frames(writer, response.into_response(), frame_budget)?;
        metrics.response_frames = metrics
            .response_frames
            .checked_add(written_response_frames)
            .ok_or_else(|| io::Error::other("storage.v2 response metric overflow"))?;
    }
}

/// Demand-created, zero-admission-cap dispatch pool for multiplexed
/// `storage.v2` connections. Reuses idle workers via futex wakeup (~1-2 us) and
/// spawns immediately when no worker is idle so hardware never caps or queues
/// admitted RPCs; idle workers retire naturally after `idle_timeout`.
pub(crate) struct DispatchWorkerPool {
    stack_bytes: usize,
    idle_timeout: Duration,
    state: Arc<(Mutex<DispatchPoolState>, Condvar)>,
}

struct DispatchPoolState {
    queue: VecDeque<Box<dyn FnOnce() + Send>>,
    sleeping: usize,
    waking: usize,
    active_workers: usize,
    closing: bool,
}

impl DispatchWorkerPool {
    pub(crate) fn new(stack_bytes: usize, idle_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            stack_bytes,
            idle_timeout,
            state: Arc::new((
                Mutex::new(DispatchPoolState {
                    queue: VecDeque::new(),
                    sleeping: 0,
                    waking: 0,
                    active_workers: 0,
                    closing: false,
                }),
                Condvar::new(),
            )),
        })
    }

    pub(crate) fn execute(&self, task: Box<dyn FnOnce() + Send>) {
        let (lock, cv) = &*self.state;
        let need_spawn = {
            let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.queue.push_back(task);
            if guard.sleeping > guard.waking {
                guard.waking += 1;
                cv.notify_one();
                false
            } else {
                guard.active_workers += 1;
                true
            }
        };
        if !need_spawn {
            return;
        }
        let state = Arc::clone(&self.state);
        let idle_timeout = self.idle_timeout;
        let spawned = thread::Builder::new()
            .name("tofu-db-v2-dispatch".to_owned())
            .stack_size(self.stack_bytes)
            .spawn(move || Self::worker_loop(state, idle_timeout));
        if spawned.is_err() {
            // If the OS refuses a thread spawn, run one queued task inline and
            // release the worker slot so the request never hangs.
            let inline_task = {
                let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.active_workers = guard.active_workers.saturating_sub(1);
                if guard.active_workers == 0 {
                    cv.notify_all();
                }
                guard.queue.pop_front()
            };
            if let Some(task) = inline_task {
                task();
            }
        }
    }

    fn worker_loop(state: Arc<(Mutex<DispatchPoolState>, Condvar)>, idle_timeout: Duration) {
        let (lock, cv) = &*state;
        let mut ran_task = false;
        loop {
            let task = {
                let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(task) = guard.queue.pop_front() {
                    Some(task)
                } else if guard.closing {
                    guard.active_workers = guard.active_workers.saturating_sub(1);
                    if guard.active_workers == 0 {
                        cv.notify_all();
                    }
                    return;
                } else if ran_task {
                    // Release the pool lock before running thread-local
                    // `mi_collect`, then re-check the queue/closing flag so no
                    // concurrent wakeup is ever missed.
                    drop(guard);
                    ran_task = false;
                    crate::reclaim_thread_allocator_on_park();
                    continue;
                } else {
                    guard.sleeping += 1;
                    let waited = cv
                        .wait_timeout(guard, idle_timeout)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut guard = waited.0;
                    guard.sleeping -= 1;
                    if guard.waking > 0 {
                        guard.waking -= 1;
                    }
                    if let Some(task) = guard.queue.pop_front() {
                        Some(task)
                    } else if guard.closing || waited.1.timed_out() {
                        guard.active_workers = guard.active_workers.saturating_sub(1);
                        if guard.active_workers == 0 {
                            cv.notify_all();
                        }
                        return;
                    } else {
                        None
                    }
                }
            };
            if let Some(task) = task {
                task();
                ran_task = true;
            }
        }
    }

    pub(crate) fn close_and_join(&self) {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.closing = true;
        cv.notify_all();
        while guard.active_workers > 0 {
            guard = cv
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

struct MuxWriterState<W> {
    writer: W,
    response_frames: u64,
    write_error: Option<io::Error>,
}

struct InFlightGuard {
    tracker: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.tracker;
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = guard.saturating_sub(1);
        if *guard == 0 {
            cv.notify_all();
        }
    }
}

/// Full-duplex multiplexed `storage.v2` connection loop.
///
/// Decodes incoming frames continuously on the connection reader thread and
/// dispatches each complete request concurrently onto `dispatch_pool`, writing
/// responses back over the shared serialized writer as each completes (possibly
/// out of order, matched by `correlation_id`). Long-lived commit watches never
/// head-of-line block sibling reads/writes on the same socket, and client
/// disconnect cancels parked watches immediately while letting already-admitted
/// commits finish cleanly before teardown.
#[allow(clippy::too_many_arguments)]
pub(crate) fn serve_connection_multiplexed<R, W, S>(
    reader: &mut R,
    mut writer: W,
    stores: Arc<OwnedStorageV2Stores>,
    authenticator: &StorageV2Authenticator,
    frame_budget: &FrameAdmissionBudget,
    dispatch_pool: &Arc<DispatchWorkerPool>,
    idle_timeout: Duration,
    now_unix_ms: fn() -> u64,
    stopping: &Arc<AtomicBool>,
    wake_reader_on_write_error: S,
) -> io::Result<ConnectionMetrics>
where
    R: Read,
    W: Write + Send + 'static,
    S: Fn() + Send + Sync + 'static,
{
    let first = read_frame_or_eof_with_buffer_plan(reader, |bytes| frame_budget.plan_frame(bytes))?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "storage.v2 connection closed before Hello",
            )
        })?;
    let Message::Hello(hello) = first else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "storage.v2 first frame must be Hello",
        ));
    };
    let session = authenticator.authenticate(&hello)?;
    let acknowledgement = Message::Response(Response {
        correlation_id: hello.correlation_id,
        schema_id: session.negotiated().schema_id,
        payload: Vec::new(),
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    });
    write_frame_with_buffer_plan(&mut writer, &acknowledgement, |bytes| {
        frame_budget.plan_frame(bytes)
    })?;

    let mux_writer = Arc::new(Mutex::new(MuxWriterState {
        writer,
        response_frames: 1,
        write_error: None,
    }));
    let in_flight = Arc::new((Mutex::new(0usize), Condvar::new()));
    let conn_cancelled = Arc::new(AtomicBool::new(false));
    let wake_reader = Arc::new(wake_reader_on_write_error);
    let mut request_frames: u64 = 0;
    let mut pending_streams: HashMap<[u8; 16], PendingStreamedRequest> = HashMap::new();
    let mut idle_since: Option<Instant> = None;
    let mut read_error: Option<io::Error> = None;

    let is_alive = || !stopping.load(Ordering::Acquire) && !conn_cancelled.load(Ordering::Acquire);

    loop {
        if !is_alive() {
            break;
        }
        let eviction_now_ms = now_unix_ms();
        pending_streams.retain(|_, pending| pending.deadline_unix_ms > eviction_now_ms);
        let message = match read_frame_or_idle_with_buffer_plan(reader, |bytes| {
            frame_budget.plan_frame(bytes)
        }) {
            Ok(FrameRead::Message(message)) => {
                idle_since = None;
                message
            }
            Ok(FrameRead::Eof) => break,
            Ok(FrameRead::IdleLapsed) => {
                if !is_alive() {
                    break;
                }
                let active_in_flight = *in_flight
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if active_in_flight > 0 {
                    // Active requests (e.g. long-poll commit watches) keep the
                    // session busy; only count idle time when nothing is running.
                    idle_since = None;
                    continue;
                }
                let started = idle_since.get_or_insert_with(Instant::now);
                if started.elapsed() >= idle_timeout {
                    break;
                }
                continue;
            }
            Err(error)
                if !is_alive()
                    && matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                break;
            }
            Err(error) => {
                read_error = Some(error);
                break;
            }
        };

        let admitted_at_ms = now_unix_ms();
        let (request, streamed, stream_reservations) = match message {
            Message::BlobChunk(chunk) => {
                if let Err(error) = PendingStreamedRequest::append_map(
                    &mut pending_streams,
                    chunk,
                    &session,
                    frame_budget,
                    admitted_at_ms,
                ) {
                    read_error = Some(error);
                    break;
                }
                match request_frames.checked_add(1) {
                    Some(next) => request_frames = next,
                    None => {
                        read_error = Some(io::Error::other("storage.v2 request metric overflow"));
                        break;
                    }
                }
                continue;
            }
            Message::Request(request) => {
                if let Some(pending) = pending_streams.remove(&request.correlation_id) {
                    match pending.consume(request) {
                        Ok((assembled, reservations)) => (assembled, true, reservations),
                        Err(error) => {
                            read_error = Some(error);
                            break;
                        }
                    }
                } else {
                    (request, false, Vec::new())
                }
            }
            _ => {
                read_error = Some(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "negotiated storage.v2 session accepts only request or blob-chunk messages",
                ));
                break;
            }
        };

        match request_frames.checked_add(1) {
            Some(next) => request_frames = next,
            None => {
                read_error = Some(io::Error::other("storage.v2 request metric overflow"));
                break;
            }
        }

        {
            let mut count = in_flight
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *count += 1;
        }
        let guard = InFlightGuard {
            tracker: Arc::clone(&in_flight),
        };
        let worker_stores = Arc::clone(&stores);
        let worker_writer = Arc::clone(&mux_writer);
        let worker_budget = frame_budget.clone();
        let worker_stopping = Arc::clone(stopping);
        let worker_cancel = Arc::clone(&conn_cancelled);
        let worker_wake_reader = Arc::clone(&wake_reader);

        dispatch_pool.execute(Box::new(move || {
            let _in_flight_guard = guard;
            let _stream_reservations = stream_reservations;
            let stores_view = worker_stores.as_stores();
            let mut local_now = now_unix_ms;
            let mut local_alive = || {
                !worker_stopping.load(Ordering::Acquire) && !worker_cancel.load(Ordering::Acquire)
            };
            let dispatched = dispatch_one_request_with_cancel(
                &stores_view,
                &session,
                &request,
                streamed,
                admitted_at_ms,
                &mut local_now,
                &mut local_alive,
                Some(&worker_cancel),
            );
            drop(_stream_reservations);

            match dispatched {
                Ok(RequestDispatch::Responded(response)) => {
                    let mut w = worker_writer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if w.write_error.is_some() {
                        return;
                    }
                    match write_response_frames(
                        &mut w.writer,
                        response.into_response(),
                        &worker_budget,
                    ) {
                        Ok(written) => match w.response_frames.checked_add(written) {
                            Some(next) => w.response_frames = next,
                            None => {
                                w.write_error =
                                    Some(io::Error::other("storage.v2 response metric overflow"));
                                worker_cancel.store(true, Ordering::Release);
                                if let Some(control) = worker_stores.worker_control() {
                                    control.notify_cancel();
                                }
                                worker_wake_reader();
                            }
                        },
                        Err(error) => {
                            w.write_error = Some(error);
                            worker_cancel.store(true, Ordering::Release);
                            if let Some(control) = worker_stores.worker_control() {
                                control.notify_cancel();
                            }
                            worker_wake_reader();
                        }
                    }
                }
                Ok(RequestDispatch::ConnectionClosed) => {}
                Err(error) => {
                    let mut w = worker_writer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if w.write_error.is_none() {
                        w.write_error = Some(error);
                    }
                    worker_cancel.store(true, Ordering::Release);
                    if let Some(control) = worker_stores.worker_control() {
                        control.notify_cancel();
                    }
                    worker_wake_reader();
                }
            }
        }));
    }

    // Drop any incomplete streamed uploads immediately to release admission memory,
    // wake parked commit watches on this connection, and wait for all admitted
    // requests to complete their response writes before closing the socket.
    pending_streams.clear();
    conn_cancelled.store(true, Ordering::Release);
    if let Some(control) = stores.worker_control() {
        control.notify_cancel();
    }
    {
        let (lock, cv) = &*in_flight;
        let mut count = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *count > 0 {
            count = cv
                .wait(count)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    let mut w = mux_writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let write_error = w.write_error.take();
    let response_frames = w.response_frames;
    drop(w);

    if let Some(error) = read_error {
        return Err(error);
    }
    if let Some(error) = write_error {
        return Err(error);
    }
    Ok(ConnectionMetrics {
        request_frames,
        response_frames,
    })
}

/// Outcome of one dispatched request on the shared pipeline.
pub(crate) enum RequestDispatch {
    Responded(DispatchedResponse),
    /// Only the framed connection loop can observe this (its liveness
    /// probe); the embedded in-process transport always reports alive.
    ConnectionClosed,
}

/// One-request dispatch pipeline shared by the framed connection loop and
/// the embedded in-process transport (`crate::embed`): control operations
/// answered from observer handles, semantic admission (single-frame or
/// reassembled streamed), the search-projection lane, the snapshot
/// read-replica lane for queries, and the command lane with the strict-mode
/// WAL-barrier durability wait plus bounded rotation parking. Semantics
/// live here exactly once; transports differ only in framing.
pub(crate) fn dispatch_one_request(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    request: &Request,
    streamed: bool,
    admitted_at_ms: u64,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<RequestDispatch> {
    dispatch_one_request_with_cancel(
        stores,
        session,
        request,
        streamed,
        admitted_at_ms,
        now_unix_ms,
        connection_alive,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_one_request_with_cancel(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    request: &Request,
    streamed: bool,
    admitted_at_ms: u64,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
    watch_cancel: Option<&AtomicBool>,
) -> io::Result<RequestDispatch> {
    profile_request_dispatch(&request.operation, || {
        dispatch_one_request_inner_mode_with_cancel(
            stores,
            session,
            request,
            streamed,
            admitted_at_ms,
            now_unix_ms,
            connection_alive,
            watch_cancel,
            true,
        )
    })
}

/// One profile/outcome boundary for framed and embedded dispatch. The embedded
/// caller includes its immutable-binding preparation inside this same ledger.
pub(crate) fn profile_request_dispatch(
    operation: &str,
    execute: impl FnOnce() -> io::Result<RequestDispatch>,
) -> io::Result<RequestDispatch> {
    let mut profile = crate::request_profile::RequestGuard::start(operation);
    let result = execute();
    if let Some(profile) = profile.as_mut() {
        profile.finish(match &result {
            Ok(RequestDispatch::Responded(response)) if response.status == 0 => "ok",
            Ok(RequestDispatch::Responded(_)) => "response_error",
            Ok(RequestDispatch::ConnectionClosed) => "connection_closed",
            Err(_) => "transport_error",
        });
    }
    result
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_one_request_inner_mode(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    request: &Request,
    streamed: bool,
    admitted_at_ms: u64,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
    allow_parallel: bool,
) -> io::Result<RequestDispatch> {
    dispatch_one_request_inner_mode_with_cancel(
        stores,
        session,
        request,
        streamed,
        admitted_at_ms,
        now_unix_ms,
        connection_alive,
        None,
        allow_parallel,
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch_one_request_inner_mode_with_cancel(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    request: &Request,
    streamed: bool,
    admitted_at_ms: u64,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
    watch_cancel: Option<&AtomicBool>,
    allow_parallel: bool,
) -> io::Result<RequestDispatch> {
    if allow_parallel {
        crate::fsync_stats::note_foreground_request();
    }
    let worker_watch = matches!(
        request.operation.as_str(),
        crate::worker_control::WATCH_OPERATION
            | crate::worker_control::CONVERSATION_WATCH_OPERATION
            | crate::swarm_result_watch::OPERATION
    );
    let response = if let Some((control, scope)) =
        stores.worker_control.as_ref().filter(|_| worker_watch)
    {
        control
            .respond_cancelled(
                request,
                session.negotiated.schema_id,
                admitted_at_ms,
                *scope,
                watch_cancel,
            )
            .into()
    } else if let Some(checkpoint_control) = stores.checkpoint_control.as_ref().filter(|_| {
        matches!(
            request.operation.as_str(),
            crate::daemon_checkpoint::CAPABILITIES | crate::daemon_checkpoint::CONTROL
        )
    }) {
        checkpoint_control
            .respond(request, session.negotiated.schema_id, admitted_at_ms)
            .into()
    } else if crate::control_ops::is_control_operation(&request.operation) {
        // Control operations observe the daemon from observer handles and
        // static launch data; they never touch the authority mutex, so
        // they answer even while a commit holds it, and they stay out of
        // semantic admission (and therefore out of the operation catalog).
        crate::control_ops::respond(
            request,
            session.negotiated.schema_id,
            stores.control_observers.as_ref(),
        )
        .into()
    } else {
        // A replay re-admits the request as it arrived: a reassembled
        // streamed payload exceeds the single-frame bound by construction.
        let admit = |now: u64| {
            if streamed {
                session.admit_streamed(request, now)
            } else {
                session.admit(request, now)
            }
        };
        match admit(admitted_at_ms) {
            Err(response) => response.into(),
            Ok(admitted) if admitted.operation.name == "conversation.search" => {
                match stores.search_projection {
                    None => error_response(
                        request,
                        session.negotiated.schema_id,
                        SessionDispatchError::Execution(SemanticExecutionError::StorageUnavailable),
                    )
                    .into(),
                    Some(projection) => {
                        if request.command_id.is_none()
                            && !projection.is_poisoned()
                            && connection_alive()
                            && now_unix_ms() < request.deadline_unix_ms
                        {
                            if let Some(published) = stores.published_search.as_ref() {
                                if let Some(cached) = published.try_cached(request.into()) {
                                    return Ok(RequestDispatch::Responded(
                                        DispatchedResponse::successful(
                                            request,
                                            cached.into_response(),
                                        ),
                                    ));
                                }
                                if let Some(tenant_id) = request.tenant_id {
                                    if let Some(Ok((replica, pending))) =
                                        published.try_build_replica(tenant_id, request.owner_id)
                                    {
                                        let snapshot = replica.query_snapshot();
                                        let response = session.dispatch_search_on_database(
                                            &replica,
                                            true,
                                            pending,
                                            admitted,
                                            now_unix_ms(),
                                        );
                                        if response.status == 0 {
                                            published.remember(
                                                request,
                                                snapshot,
                                                &response.payload,
                                                pending,
                                            );
                                        }
                                        return Ok(RequestDispatch::Responded(response.into()));
                                    }
                                }
                            }
                        }
                        match acquire_search_projection_until(
                            projection,
                            admitted.remaining_millis,
                            connection_alive,
                        )? {
                            SearchProjectionAcquisition::Acquired(projection) => session
                                .dispatch_search_admitted(&projection, admitted, now_unix_ms())
                                .into(),
                            SearchProjectionAcquisition::DeadlineElapsed => error_response(
                                request,
                                session.negotiated.schema_id,
                                SessionDispatchError::Admission(AdmissionError::DeadlineElapsed),
                            )
                            .into(),
                            SearchProjectionAcquisition::ConnectionClosed => {
                                return Ok(RequestDispatch::ConnectionClosed)
                            }
                        }
                    }
                }
            }
            Ok(admitted)
                if admitted.operation.kind == StorageOperationKind::Query
                    || admitted.operation.name == "project_brain.recovery.snapshot" =>
            {
                // This maintenance operation is a certified read: no business
                // mutation, receipt, or outbox entry. Keep wire admission intact
                // but hydrate history on a pinned replica. Holding the writer
                // here makes recovery trigger the authority wedge watchdog.
                // Replicas remain read-only if its IR ever attempts a mutation.
                if request.command_id.is_none()
                    && !stores.authority.is_poisoned()
                    && connection_alive()
                    && now_unix_ms() < request.deadline_unix_ms
                {
                    if let Some(view) = stores.published_queries.as_ref() {
                        if let Some(cached) = view.try_cached(request.into()) {
                            return Ok(RequestDispatch::Responded(DispatchedResponse::successful(
                                request,
                                cached.into_response(),
                            )));
                        }
                        // LAT-1.4: zero-pin, non-blocking cache-only fast path for
                        // hot published reads on the wire daemon (falls back
                        // seamlessly to pinned `build_query_replica_until` on any
                        // cold page, external blob, contention, or non-ok result).
                        if matches!(
                            admitted.operation.name,
                            "record.get"
                                | "record.list"
                                | "conversation.count"
                                | "conversation.get"
                                | "conversation.list"
                                | "turn.get"
                                | "turn.revision"
                                | "turn.sync.snapshot"
                                | "attempt.get"
                        ) {
                            let now = now_unix_ms();
                            if let Some((snapshot, response)) =
                                view.try_with_cache_only(|snapshot, mut replica| {
                                    let _probe = crate::request_profile::Probe::new(
                                        crate::request_profile::QUERY_EXECUTE,
                                    );
                                    let response = session.dispatch_admitted_cache_only(
                                        &mut replica,
                                        admitted,
                                        now,
                                        stores.authority_gc_budget,
                                    )?;
                                    Some((snapshot, response))
                                })
                            {
                                view.remember(request, snapshot, &response);
                                return Ok(RequestDispatch::Responded(response));
                            }
                        }
                    }
                }
                match build_query_replica_until(
                    stores.authority,
                    admitted.remaining_millis,
                    connection_alive,
                    &stores.authority_admission,
                    stores.published_queries.as_ref(),
                )? {
                    ReadReplicaAcquisition::Built(mut replica) => {
                        let _probe = crate::request_profile::Probe::new(
                            crate::request_profile::QUERY_EXECUTE,
                        );
                        let snapshot = replica.query_snapshot();
                        let response = session.dispatch_admitted(
                            &mut replica,
                            admitted,
                            now_unix_ms(),
                            stores.authority_gc_budget,
                        );
                        if let Some(view) = &stores.published_queries {
                            view.remember(request, snapshot, &response);
                        }
                        response
                    }
                    ReadReplicaAcquisition::DeadlineElapsed => error_response(
                        request,
                        session.negotiated.schema_id,
                        SessionDispatchError::Admission(AdmissionError::DeadlineElapsed),
                    )
                    .into(),
                    ReadReplicaAcquisition::ConnectionClosed => {
                        return Ok(RequestDispatch::ConnectionClosed)
                    }
                }
            }
            Ok(mut admitted) => {
                // Request-scoped memo: parallel preparation / exclusive
                // rehearsal compresses chunks once off-lock; exclusive
                // execution and any defer_spill replay reuse exact frames
                // without re-running Zstd under the authority mutex.
                let mut chunk_memo = Some(crate::blob_codec::ChunkEncodingMemoGuard::enter());
                let (mut compiled_ir, parallel_safe) = {
                    let _probe = crate::request_profile::Probe::new(
                        crate::request_profile::PARALLEL_COMPILE,
                    );
                    match crate::semantic_executor::compile_admitted_command_once(
                        admitted,
                        now_unix_ms(),
                    ) {
                        Ok(Some((ir, safe))) => (Some(ir), safe),
                        Ok(None) => (None, false),
                        Err(error) => {
                            let response = RequestDispatch::Responded(session.finish_admitted(
                                admitted,
                                Err(error),
                                Vec::new(),
                            ));
                            return Ok(response);
                        }
                    }
                };
                let mut parallel_warmed = false;
                if allow_parallel && parallel_safe {
                    if let Some(ir) = compiled_ir.as_ref() {
                        match try_parallel_command_compiled(
                            stores,
                            session,
                            admitted,
                            ir,
                            now_unix_ms,
                            connection_alive,
                        )? {
                            ParallelCommandOutcome::Dispatched(outcome) => return Ok(outcome),
                            ParallelCommandOutcome::FallbackWarmed => {
                                parallel_warmed = true;
                            }
                            ParallelCommandOutcome::FallbackCold => {}
                        }
                    }
                }
                let is_command = admitted.request.command_id.is_some();
                if !parallel_warmed {
                    if let Some(ir) = compiled_ir.as_ref() {
                        rehearse_exclusive_ir(stores, admitted, ir, now_unix_ms());
                    }
                }
                let mut parks = 0_u8;
                // Open from a deferred spill until its replay has committed.
                let mut spill_window: Option<DeferredSpillWindow> = None;
                let response = loop {
                    let mut rotation_since = None;
                    let attempt = match acquire_authority_until(
                        stores.authority,
                        admitted.remaining_millis,
                        connection_alive,
                        &stores.authority_admission,
                    )? {
                        AuthorityAcquisition::Acquired(mut authority) => {
                            let is_command = admitted.request.command_id.is_some();
                            let (response, deferred_spill) = {
                                let _hold = crate::authority_watch::AuthorityHoldTimer::start(
                                    &request.operation,
                                );
                                let _stage = crate::fsync_stats::StageTimer::new(
                                    crate::fsync_stats::STAGE_COMMAND_EXECUTE,
                                );
                                // One deferral per request: its replay spills inline.
                                let spill = spill_window
                                    .is_none()
                                    .then(crate::engine::SpillDeferralScope::allow);
                                let response = match compiled_ir.as_ref() {
                                    Some(ir) => session.dispatch_admitted_compiled(
                                        &mut authority,
                                        admitted,
                                        ir,
                                        now_unix_ms(),
                                    ),
                                    None => session.dispatch_admitted(
                                        &mut authority,
                                        admitted,
                                        now_unix_ms(),
                                        stores.authority_gc_budget,
                                    ),
                                };
                                (response, spill.and_then(|spill| spill.take_deferred()))
                            };
                            if let Some(references) = deferred_spill {
                                // The commit wrote and applied nothing. Its
                                // referenced blocks become durable without the
                                // authority, inside an online-GC publication
                                // window (rule S9) opened before they leave the
                                // staged set, and the request replays once.
                                let window = DeferredSpillWindow::open(
                                    authority.block_store_shared(),
                                    &references,
                                );
                                drop(authority);
                                drop(response);
                                if let Err(error) = publish_deferred_spill_outside_authority(
                                    stores,
                                    &window.blocks,
                                    &references,
                                ) {
                                    crate::engine_log::warn("spill_deferral", &format!(
                                        "off-lock publication failed; the replay spills inline: {error}"));
                                }
                                spill_window = Some(window);
                                admitted = match admit(now_unix_ms()) {
                                    Ok(admitted) => admitted,
                                    Err(response) => break response.into(),
                                };
                                continue;
                            }
                            if is_command
                                && response.error_code.as_deref() == Some("database_busy")
                                && authority.rotation_blocks_appends()
                            {
                                // Capture the predicate and wake generation
                                // in the dispatch hold. A second FIFO mutex
                                // acquisition here doubles the waiting convoy.
                                rotation_since = stores
                                    .rotation_barrier
                                    .as_ref()
                                    .map(|barrier| barrier.completed_generation());
                            }
                            if is_command {
                                if let Some(barrier) = &stores.wal_barrier {
                                    // The response is written only after this
                                    // commit's witness reaches its tier's
                                    // acknowledgement point (Strict: synced,
                                    // Normal: written). The wait runs WITHOUT the
                                    // authority mutex, so concurrent connections
                                    // pipeline instead of queueing behind one
                                    // physical write or fsync.
                                    let witness = barrier.witness(authority.wal_len()?)?;
                                    drop(authority);
                                    chunk_memo.take();
                                    let _stage = crate::fsync_stats::StageTimer::new(
                                        crate::fsync_stats::STAGE_WAL_BARRIER_WAIT,
                                    );
                                    barrier.wait_acknowledged(
                                        &witness,
                                        std::time::Instant::now() + crate::wal::MAX_BARRIER_WAIT,
                                    )?;
                                    response
                                } else {
                                    response
                                }
                            } else {
                                response
                            }
                        }
                        AuthorityAcquisition::DeadlineElapsed => error_response(
                            request,
                            session.negotiated.schema_id,
                            SessionDispatchError::Admission(AdmissionError::DeadlineElapsed),
                        )
                        .into(),
                        AuthorityAcquisition::ConnectionClosed => {
                            return Ok(RequestDispatch::ConnectionClosed)
                        }
                    };
                    // Rotation parking: a command rejected with database_busy
                    // while a rotation blocks admission waits out the install
                    // window on the rotation barrier and replays in place,
                    // instead of bouncing the whole round trip off the
                    // client. The budget is bounded; exhaustion falls back to
                    // the same busy response the client already retries.
                    if !is_command
                        || attempt.status == 0
                        || attempt.error_code.as_deref() != Some("database_busy")
                        || parks >= MAX_ROTATION_PARKS
                    {
                        break attempt;
                    }
                    let Some(rotation_barrier) = &stores.rotation_barrier else {
                        break attempt;
                    };
                    // Wait for publication, not each transient drain retry.
                    // The monotonic deadline and small cancellation slices
                    // bound this park even if the clock callback stops moving.
                    let remaining_millis = request.deadline_unix_ms.saturating_sub(now_unix_ms());
                    if remaining_millis <= MIN_ROTATION_REDISPATCH_MILLIS {
                        break attempt;
                    }
                    let Some(since) = rotation_since else {
                        break attempt;
                    };
                    let park_deadline = Instant::now()
                        + Duration::from_millis(remaining_millis - MIN_ROTATION_REDISPATCH_MILLIS);
                    let _park = crate::fsync_stats::StageTimer::new(
                        crate::fsync_stats::STAGE_ROTATION_PARK,
                    );
                    loop {
                        if !connection_alive() {
                            return Ok(RequestDispatch::ConnectionClosed);
                        }
                        let remaining = park_deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        if rotation_barrier
                            .park_until_completed(since, remaining.min(ROTATION_PARK_SLICE))
                            != since
                        {
                            break;
                        }
                    }
                    if Instant::now() >= park_deadline {
                        break attempt;
                    }
                    parks += 1;
                    compiled_ir = None;
                    admitted = match admit(now_unix_ms()) {
                        Ok(admitted) => admitted,
                        Err(response) => break response.into(),
                    };
                };
                response
            }
        }
    };
    Ok(RequestDispatch::Responded(response))
}

/// Evaluate a certified transaction against a pinned snapshot without holding
/// the sequencer. A conflict falls back to the existing FIFO execution lane,
/// so hot keys cannot livelock through repeated optimistic retries.
/// Owned phase boundary: preparation may leave its execution carrier while
/// the transaction retains pins/private blobs until commit or cancellation.
#[cfg(test)]
#[path = "server_command_continuation.rs"]
mod command_continuation;
#[cfg(test)]
pub(crate) use command_continuation::{CompiledOwnedCommand, OwnedCommandOutcome};

#[allow(clippy::large_enum_variant)]
enum ParallelPreparationOutcome {
    Fallback,
    FallbackWarmed,
    Finished(RequestDispatch),
    Prepared(crate::transaction_ir::PreparedTransactionIr),
}

enum ParallelCommandOutcome {
    Dispatched(RequestDispatch),
    FallbackWarmed,
    FallbackCold,
}

#[cfg(test)]
fn try_parallel_command(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    admitted: crate::semantic::AdmittedRequest<'_>,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<Option<RequestDispatch>> {
    let ir = match crate::semantic_executor::compile_parallel_transaction(admitted, now_unix_ms()) {
        Ok(Some(ir)) => ir,
        Ok(None) => return Ok(None),
        Err(error) => {
            return Ok(Some(RequestDispatch::Responded(session.finish_admitted(
                admitted,
                Err(error),
                Vec::new(),
            ))));
        }
    };
    match try_parallel_command_compiled(
        stores,
        session,
        admitted,
        &ir,
        now_unix_ms,
        connection_alive,
    )? {
        ParallelCommandOutcome::Dispatched(response) => Ok(Some(response)),
        ParallelCommandOutcome::FallbackWarmed | ParallelCommandOutcome::FallbackCold => Ok(None),
    }
}

#[cfg(test)]
fn prepare_parallel_command(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    admitted: crate::semantic::AdmittedRequest<'_>,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<ParallelPreparationOutcome> {
    let ir = match crate::semantic_executor::compile_parallel_transaction(admitted, now_unix_ms()) {
        Ok(Some(ir)) => ir,
        Ok(None) => return Ok(ParallelPreparationOutcome::Fallback),
        Err(error) => {
            return Ok(ParallelPreparationOutcome::Finished(
                RequestDispatch::Responded(session.finish_admitted(
                    admitted,
                    Err(error),
                    Vec::new(),
                )),
            ));
        }
    };
    prepare_parallel_command_compiled(
        stores,
        session,
        admitted,
        &ir,
        now_unix_ms,
        connection_alive,
    )
}

fn try_parallel_command_compiled(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    admitted: crate::semantic::AdmittedRequest<'_>,
    ir: &crate::transaction_ir::TransactionIr,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<ParallelCommandOutcome> {
    match prepare_parallel_command_compiled(
        stores,
        session,
        admitted,
        ir,
        now_unix_ms,
        connection_alive,
    )? {
        ParallelPreparationOutcome::Fallback => Ok(ParallelCommandOutcome::FallbackCold),
        ParallelPreparationOutcome::FallbackWarmed => Ok(ParallelCommandOutcome::FallbackWarmed),
        ParallelPreparationOutcome::Finished(response) => {
            // A refusal can report state its preparation replica read before
            // the WAL acknowledged it; answer once everything requested is.
            if let (Some(barrier), RequestDispatch::Responded(_)) = (&stores.wal_barrier, &response)
            {
                let _wait =
                    crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_WAL_BARRIER_WAIT);
                barrier
                    .wait_requested_acknowledged(Instant::now() + crate::wal::MAX_BARRIER_WAIT)?;
            }
            Ok(ParallelCommandOutcome::Dispatched(response))
        }
        ParallelPreparationOutcome::Prepared(prepared) => match finish_parallel_command(
            stores,
            session,
            admitted,
            prepared,
            now_unix_ms,
            connection_alive,
        )? {
            Some(response) => Ok(ParallelCommandOutcome::Dispatched(response)),
            None => Ok(ParallelCommandOutcome::FallbackWarmed),
        },
    }
}

fn prepare_parallel_command_compiled(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    admitted: crate::semantic::AdmittedRequest<'_>,
    ir: &crate::transaction_ir::TransactionIr,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<ParallelPreparationOutcome> {
    let request = admitted.request;
    let remaining = request.deadline_unix_ms.saturating_sub(now_unix_ms());
    // Pin saturation is admission pressure, not a reason to execute the whole
    // command under the writer mutex. Share the query lane's bounded,
    // release-notified wait; current prepared holders remain free to commit.
    let replica = match build_replica_until(
        stores.authority,
        remaining,
        connection_alive,
        &stores.authority_admission,
        ReplicaPurpose::Preparation,
        stores.published_queries.as_ref(),
    )? {
        ReplicaBuildOutcome::Built(replica) => replica,
        ReplicaBuildOutcome::DeadlineElapsed => {
            return Ok(ParallelPreparationOutcome::Finished(
                RequestDispatch::Responded(session.finish_admitted(
                    admitted,
                    Err(SemanticExecutionError::DeadlineElapsed),
                    Vec::new(),
                )),
            ));
        }
        ReplicaBuildOutcome::ConnectionClosed => {
            return Ok(ParallelPreparationOutcome::Finished(
                RequestDispatch::ConnectionClosed,
            ))
        }
        ReplicaBuildOutcome::Rejected(error)
            if error.kind() == io::ErrorKind::WouldBlock
                || crate::engine::is_rotation_backpressure(&error) =>
        {
            crate::fsync_stats::note_parallel_fallback(
                crate::fsync_stats::ParallelFallbackPhase::Snapshot,
                &error,
            );
            return Ok(ParallelPreparationOutcome::Fallback);
        }
        ReplicaBuildOutcome::Rejected(error) => {
            return Ok(ParallelPreparationOutcome::Finished(
                RequestDispatch::Responded(session.finish_admitted(
                    admitted,
                    Err(crate::semantic_executor::map_storage_error(error)),
                    Vec::new(),
                )),
            ))
        }
    };
    prepare_parallel_ir(replica, session, admitted, ir, now_unix_ms)
}

fn prepare_parallel_ir(
    mut replica: AuthorityDatabase,
    session: &StorageV2Session,
    admitted: crate::semantic::AdmittedRequest<'_>,
    ir: &crate::transaction_ir::TransactionIr,
    now_unix_ms: &mut impl FnMut() -> u64,
) -> io::Result<ParallelPreparationOutcome> {
    let request = admitted.request;
    let preparation_timer =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PARALLEL_PREPARE);
    let prepared = crate::transaction_ir::prepare_transaction_ir_with_deadline(
        &mut replica,
        ir,
        Duration::from_millis(request.deadline_unix_ms.saturating_sub(now_unix_ms())),
    );
    // The prepared transaction retains the snapshot registration and private
    // blob bytes; dropping the facade must not release either prematurely.
    drop(replica);
    drop(preparation_timer);
    let mut prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error)
            if error.kind() == io::ErrorKind::WouldBlock
                || crate::engine::is_rotation_backpressure(&error) =>
        {
            crate::fsync_stats::note_parallel_fallback(
                crate::fsync_stats::ParallelFallbackPhase::Preparation,
                &error,
            );
            return Ok(ParallelPreparationOutcome::FallbackWarmed);
        }
        Err(error) => {
            return Ok(ParallelPreparationOutcome::Finished(
                RequestDispatch::Responded(session.finish_admitted(
                    admitted,
                    Err(crate::semantic_executor::map_storage_error(error)),
                    Vec::new(),
                )),
            ))
        }
    };
    // Pre-validate, frame, and BLAKE3-hash staged stream appends completely
    // off-lock before acquiring the commit mutex.
    if let Some(tx) = prepared.transaction.as_mut() {
        if let Err(error) = tx.preencode_off_lock() {
            return Ok(ParallelPreparationOutcome::Finished(
                RequestDispatch::Responded(session.finish_admitted(
                    admitted,
                    Err(crate::semantic_executor::map_storage_error(error)),
                    Vec::new(),
                )),
            ));
        }
    }
    Ok(ParallelPreparationOutcome::Prepared(prepared))
}

fn finish_parallel_command(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    admitted: crate::semantic::AdmittedRequest<'_>,
    prepared: crate::transaction_ir::PreparedTransactionIr,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<Option<RequestDispatch>> {
    let request = admitted.request;
    let remaining = request.deadline_unix_ms.saturating_sub(now_unix_ms());
    if remaining == 0 {
        return Ok(Some(RequestDispatch::Responded(session.finish_admitted(
            admitted,
            Err(SemanticExecutionError::DeadlineElapsed),
            Vec::new(),
        ))));
    }
    if prepared_commit_refused_off_lock(stores, &prepared) {
        return Ok(None);
    }
    let acquisition = acquire_authority_until(
        stores.authority,
        remaining,
        connection_alive,
        &stores.authority_admission,
    )?;
    finish_parallel_command_acquired(
        stores,
        session,
        admitted,
        prepared,
        acquisition,
        now_unix_ms,
        connection_alive,
    )
}

#[cfg(test)]
pub(crate) fn finish_parallel_command_with_permit(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    admitted: crate::semantic::AdmittedRequest<'_>,
    prepared: crate::transaction_ir::PreparedTransactionIr,
    permit: Option<crate::authority_admission::OwnedPermit>,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<Option<RequestDispatch>> {
    let request = admitted.request;
    let remaining = request.deadline_unix_ms.saturating_sub(now_unix_ms());
    if remaining == 0 {
        return Ok(Some(RequestDispatch::Responded(session.finish_admitted(
            admitted,
            Err(SemanticExecutionError::DeadlineElapsed),
            Vec::new(),
        ))));
    }
    // A queued permit already holds this command's FIFO position, so its
    // owner rehearsed when preparation ended (`CompiledOwnedCommand::prepare`).
    if permit.is_none() && prepared_commit_refused_off_lock(stores, &prepared) {
        return Ok(None);
    }
    let acquisition = match permit {
        Some(permit) => acquire_authority_owned_until(
            stores.authority,
            remaining,
            connection_alive,
            &stores.authority_admission,
            permit,
        )?,
        None => acquire_authority_until(
            stores.authority,
            remaining,
            connection_alive,
            &stores.authority_admission,
        )?,
    };
    finish_parallel_command_acquired(
        stores,
        session,
        admitted,
        prepared,
        acquisition,
        now_unix_ms,
        connection_alive,
    )
}

fn finish_parallel_command_acquired(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    admitted: crate::semantic::AdmittedRequest<'_>,
    prepared: crate::transaction_ir::PreparedTransactionIr,
    acquisition: AuthorityAcquisition<'_>,
    now_unix_ms: &mut impl FnMut() -> u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<Option<RequestDispatch>> {
    let request = admitted.request;
    let mut authority = match acquisition {
        AuthorityAcquisition::Acquired(authority) => authority,
        AuthorityAcquisition::DeadlineElapsed => {
            return Ok(Some(RequestDispatch::Responded(session.finish_admitted(
                admitted,
                Err(SemanticExecutionError::DeadlineElapsed),
                Vec::new(),
            ))))
        }
        AuthorityAcquisition::ConnectionClosed => {
            return Ok(Some(RequestDispatch::ConnectionClosed))
        }
    };
    // Admission may hand over an available mutex at the edge of its wait
    // budget. Recheck the request before any publication, as the exclusive
    // semantic executor does when it enters with a freshly sampled clock.
    if !connection_alive() {
        return Ok(Some(RequestDispatch::ConnectionClosed));
    }
    if now_unix_ms() >= request.deadline_unix_ms {
        return Ok(Some(RequestDispatch::Responded(session.finish_admitted(
            admitted,
            Err(SemanticExecutionError::DeadlineElapsed),
            Vec::new(),
        ))));
    }
    let mut notices = Vec::new();
    if let Some(transaction) = prepared.transaction {
        let _hold = crate::authority_watch::AuthorityHoldTimer::start(&request.operation);
        let _commit = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_IR_COMMIT);
        let _parallel_commit =
            crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PARALLEL_COMMIT);
        // A commit past the carried bound refuses like a conflict and falls
        // back to the exclusive lane, which publishes its blocks off the
        // writer and replays it.
        let _spill = crate::engine::SpillDeferralScope::allow();
        match authority.commit(transaction) {
            Ok(commit) => notices = commit.conversation_notices,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || crate::engine::is_rotation_backpressure(&error) =>
            {
                crate::fsync_stats::note_parallel_fallback(
                    crate::fsync_stats::ParallelFallbackPhase::Commit,
                    &error,
                );
                return Ok(None);
            }
            Err(error) => {
                return Ok(Some(RequestDispatch::Responded(session.finish_admitted(
                    admitted,
                    Err(crate::semantic_executor::map_storage_error(error)),
                    Vec::new(),
                ))))
            }
        }
    }
    // Capture the exact committed WAL boundary before relinquishing authority.
    // Response materialization consumes only request-owned bytes and notices;
    // successors can commit while this request encodes its private response.
    let durability = stores
        .wal_barrier
        .as_ref()
        .map(|barrier| Ok::<_, io::Error>((barrier, barrier.witness(authority.wal_len()?)?)))
        .transpose()?;
    drop(authority);
    let response = session.finish_admitted(admitted, Ok(prepared.response), notices);
    if let Some((barrier, witness)) = durability {
        let _wait = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_WAL_BARRIER_WAIT);
        barrier.wait_acknowledged(&witness, Instant::now() + crate::wal::MAX_BARRIER_WAIT)?;
    }
    Ok(Some(RequestDispatch::Responded(response)))
}

/// Online-GC publication window (rule S9) over the blocks a deferred spill
/// makes durable without the authority: opened under it before they leave the
/// staged set, closed once the request's replay has committed them or failed.
struct DeferredSpillWindow {
    blocks: Arc<crate::block::BlockStore>,
    window: u64,
}

impl DeferredSpillWindow {
    fn open(
        blocks: Arc<crate::block::BlockStore>,
        references: &std::collections::BTreeSet<crate::block::BlockId>,
    ) -> Self {
        let window = blocks.open_publication_window(references.iter().copied());
        Self { blocks, window }
    }
}

impl Drop for DeferredSpillWindow {
    fn drop(&mut self) {
        self.blocks.close_publication_window(self.window);
    }
}

/// Rehearses `prepared`'s commit validation on the newest published head
/// without the writer, right before the command queues for it: the pages
/// validation reads land in the caches the writer shares, so the hold
/// validates from memory. True when that head already refuses the
/// transaction; the caller then skips the doomed acquisition and hands the
/// command to the FIFO exclusive lane, as a refused commit would.
fn prepared_commit_refused_off_lock(
    stores: &StorageV2Stores<'_>,
    prepared: &crate::transaction_ir::PreparedTransactionIr,
) -> bool {
    let (Some(transaction), Some(view)) = (&prepared.transaction, &stores.published_queries) else {
        return false;
    };
    let _rehearsal =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PARALLEL_COMMIT_REHEARSAL);
    let Some(Ok(head)) = view.try_build_latest() else {
        return false;
    };
    match head.rehearse_commit_validation(transaction) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            crate::fsync_stats::note_commit_refused_off_lock(&error);
            true
        }
        _ => false,
    }
}

/// DB-5 Route 2: publishes a multi-block deferred spill by packing its staged
/// payloads into bounded `TDBSEG01` payload segment(s) off the authority mutex
/// and adopting them via the 3-phase lock-free catalog publication funnel
/// (zero block-store I/O under the authority mutex). Single-block spills,
/// legacy stores, and busy/full catalogs fall back transparently to the loose
/// deferred-spill path.
fn publish_deferred_spill_outside_authority(
    stores: &StorageV2Stores<'_>,
    blocks: &Arc<crate::block::BlockStore>,
    references: &std::collections::BTreeSet<crate::block::BlockId>,
) -> io::Result<()> {
    let (payloads, sync_only) = blocks.collect_deferred_spill_payloads(references)?;
    if let Some(batch) = blocks.pack_payloads_into_segments(payloads)? {
        let prepared = {
            let mut authority =
                crate::authority_admission::lock_authority_notifying(stores.authority)?;
            authority.try_prepare_external_segment_adoption(batch)?
        };
        if let Ok(prepared) = prepared {
            let outcome = crate::engine::publish_prepared_external_segment_adoption(&prepared);
            let finish_result = {
                let mut authority =
                    crate::authority_admission::lock_authority_notifying(stores.authority)?;
                authority.finish_external_segment_adoption(prepared, outcome)
            };
            finish_result?;
            if !sync_only.is_empty() {
                blocks.flush_pending_references(&sync_only)?;
            }
            return Ok(());
        }
        // Catalog full or another physical publication owns the lane: the
        // unadopted batch's Drop defers segment retirement and we fall back to
        // loose publication off-lock.
    }
    blocks.publish_deferred_spill(references)
}

/// Executes the already-compiled command IR once on a lock-free,
/// preparation-capable replica of the newest published head and drops
/// everything it produced, so the pages its exclusive execution reads are
/// cached before it queues for the writer.
fn rehearse_exclusive_ir(
    stores: &StorageV2Stores<'_>,
    admitted: crate::semantic::AdmittedRequest<'_>,
    ir: &crate::transaction_ir::TransactionIr,
    now_unix_ms: u64,
) {
    let Some(view) = &stores.published_queries else {
        return;
    };
    let _rehearsal =
        crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_EXCLUSIVE_REHEARSAL);
    let Some(Ok(mut replica)) = view.try_build_rehearsal() else {
        return;
    };
    let remaining = Duration::from_millis(
        admitted
            .request
            .deadline_unix_ms
            .saturating_sub(now_unix_ms),
    );
    if let Ok(crate::transaction_ir::PreparedTransactionIr {
        transaction: Some(mut transaction),
        ..
    }) = crate::transaction_ir::prepare_transaction_ir_with_deadline(&mut replica, ir, remaining)
    {
        let _ = replica.rehearse_commit_owned_effects(&mut transaction);
    }
}

enum SearchProjectionAcquisition<'projection> {
    Acquired(MutexGuard<'projection, TurnSearchProjection>),
    DeadlineElapsed,
    ConnectionClosed,
}

fn acquire_search_projection_until<'projection>(
    projection: &'projection Mutex<TurnSearchProjection>,
    remaining_millis: u64,
    connection_alive: &mut impl FnMut() -> bool,
) -> io::Result<SearchProjectionAcquisition<'projection>> {
    let started_at = Instant::now();
    let wait_budget = Duration::from_millis(remaining_millis);
    loop {
        match projection.try_lock() {
            Ok(projection) => return Ok(SearchProjectionAcquisition::Acquired(projection)),
            Err(TryLockError::Poisoned(_)) => {
                return Err(io::Error::other(
                    "storage.v2 search-projection mutex is poisoned",
                ));
            }
            Err(TryLockError::WouldBlock) => {
                if !connection_alive() {
                    return Ok(SearchProjectionAcquisition::ConnectionClosed);
                }
                let elapsed = started_at.elapsed();
                if elapsed >= wait_budget {
                    return Ok(SearchProjectionAcquisition::DeadlineElapsed);
                }
                thread::sleep((wait_budget - elapsed).min(Duration::from_millis(1)));
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SessionDispatchError {
    Admission(AdmissionError),
    Execution(SemanticExecutionError),
}

fn error_response(
    request: &Request,
    response_schema_id: u32,
    error: SessionDispatchError,
) -> Response {
    let (status, code, retryable, error_message) = match &error {
        SessionDispatchError::Admission(admission) => {
            let status = match admission {
                AdmissionError::AuthorityScopeMismatch => STATUS_FORBIDDEN,
                AdmissionError::DeadlineElapsed => STATUS_DEADLINE_ELAPSED,
                _ => STATUS_BAD_REQUEST,
            };
            let code = admission.code();
            (status, code, admission.retryable(), code.to_owned())
        }
        SessionDispatchError::Execution(execution) => {
            let status = match execution {
                SemanticExecutionError::InvalidPayload
                | SemanticExecutionError::InvalidPayloadFence(_)
                | SemanticExecutionError::ToolResultQuery(_, _)
                | SemanticExecutionError::DiagnosticInvalidPayload
                | SemanticExecutionError::SearchCursorInvalidPayload => STATUS_BAD_REQUEST,
                SemanticExecutionError::DiagnosticUnsupported => STATUS_NOT_IMPLEMENTED,
                SemanticExecutionError::NotFound => STATUS_BAD_REQUEST,
                SemanticExecutionError::AuthorityScopeMismatch => STATUS_FORBIDDEN,
                SemanticExecutionError::DeadlineElapsed => STATUS_DEADLINE_ELAPSED,
                SemanticExecutionError::UnsupportedOperation => STATUS_NOT_IMPLEMENTED,
                SemanticExecutionError::Conflict | SemanticExecutionError::ConflictFence(_) => {
                    STATUS_CONFLICT
                }
                // Legacy serves this code as a bare 500 fallthrough; tofu-db
                // classifies it as the caller-correctable conflict it is.
                SemanticExecutionError::PluginStorageIncompatible => STATUS_CONFLICT,
                SemanticExecutionError::TurnInProgress
                | SemanticExecutionError::TurnLaneAdvanced
                | SemanticExecutionError::TurnParentInvalid
                | SemanticExecutionError::TurnProjectionStale
                | SemanticExecutionError::TurnSupersededByHuman
                | SemanticExecutionError::TurnLaterTurnsUnacknowledged
                | SemanticExecutionError::TurnLaterTurnsChanged => STATUS_CONFLICT,
                SemanticExecutionError::Integrity(_) => STATUS_INTEGRITY_FAILURE,
                SemanticExecutionError::Internal(_) => STATUS_INTERNAL,
                SemanticExecutionError::StorageUnavailable
                | SemanticExecutionError::StorageFull => STATUS_UNAVAILABLE,
                SemanticExecutionError::PayloadTooLarge
                | SemanticExecutionError::ResourceExhausted(_)
                | SemanticExecutionError::ResourceBound(_)
                | SemanticExecutionError::CapacityBusy => STATUS_RESOURCE_EXHAUSTED,
            };
            let code = execution.code();
            // Integrity and internal failures, literal validation and
            // conflict fences, deterministic resource bounds and counted
            // transient refusals carry their exact fixed diagnostic, and a
            // full volume its fixed cause; every other code keeps echoing the
            // code as the message.
            let error_message = match &execution {
                SemanticExecutionError::Integrity(message)
                | SemanticExecutionError::Internal(message) => message.clone(),
                SemanticExecutionError::InvalidPayloadFence(reason) => reason.clone(),
                SemanticExecutionError::ConflictFence(reason) => (*reason).to_owned(),
                SemanticExecutionError::SearchCursorInvalidPayload => {
                    "invalid conversation search cursor".to_owned()
                }
                // Defense in depth: execution boundaries wrap payload
                // refusals with their operation context, but a refusal
                // reaching this layer unwrapped still names its operation
                // here instead of echoing the bare code as the message.
                SemanticExecutionError::InvalidPayload => {
                    format!("{}: invalid payload", request.operation)
                }
                SemanticExecutionError::DiagnosticInvalidPayload => {
                    format!("{}: invalid diagnostic payload", request.operation)
                }
                SemanticExecutionError::StorageFull => "storage_full".to_owned(),
                SemanticExecutionError::ResourceBound(bound) => bound.message().to_owned(),
                SemanticExecutionError::ResourceExhausted(refusal) => refusal.message().to_owned(),
                _ => code.to_owned(),
            };
            (status, code, execution.retryable(), error_message)
        }
    };
    // Every refused request leaves a server-side trace naming the operation,
    // the wire code, the fence/diagnostic message and the correlation id, so
    // a client-side `database_protocol_error` can be matched to the exact
    // request and validation fence in the daemon log. A counted resource
    // refusal also names its fixed reason class (never payload bytes).
    // Client logs only carry what the wire sends; bare-code refusals would
    // otherwise be anonymous.
    let correlation_id = hex::encode(request.correlation_id);
    let resource_reason = match &error {
        SessionDispatchError::Execution(SemanticExecutionError::ResourceExhausted(refusal)) => {
            format!(" resource_exhaustion_reason={}", refusal.reason())
        }
        _ => String::new(),
    };
    crate::engine_log::error(
        "request_error",
        &format!(
            "operation={} code={} retryable={} correlation_id={} message={}{}",
            request.operation, code, retryable, correlation_id, error_message, resource_reason
        ),
    );
    Response {
        correlation_id: request.correlation_id,
        schema_id: response_schema_id,
        payload: Vec::new(),
        status,
        error_code: Some(code.to_owned()),
        error_message: Some(error_message),
        retryable,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod published_query_tests {
    use super::*;
    use std::sync::{mpsc, Arc};
    fn writer() -> (
        tempfile::TempDir,
        Mutex<AuthorityDatabase>,
        crate::authority::PublishedQueryView,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut tx = authority.begin(7, 11).unwrap();
        authority
            .entity_put(
                &mut tx,
                crate::entity::EntityKey::new(7, 11, "published", b"k").unwrap(),
                b"old".to_vec(),
            )
            .unwrap();
        authority.commit(tx).unwrap();
        let view = authority.enable_published_queries().unwrap();
        (directory, Mutex::new(authority), view)
    }
    #[test]
    fn published_query_acquires_while_writer_fifo_and_authority_are_held() {
        let (_directory, database, view) = writer();
        let gate = crate::authority_admission::AuthorityAdmission::default();
        let crate::authority_admission::Admission::Entered(_permit) = gate
            .acquire(Instant::now() + Duration::from_secs(5), &mut || true)
            .unwrap()
        else {
            panic!()
        };
        let _writer_guard = database.lock().unwrap();
        thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let database = &database;
            let gate = &gate;
            let view = &view;
            scope.spawn(move || {
                let result =
                    build_query_replica_until(database, 100, &mut || true, gate, Some(view))
                        .unwrap();
                tx.send(matches!(result, ReadReplicaAcquisition::Built(_)))
                    .unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        });
    }
    #[test]
    fn published_queries_start_with_all_old_readers_and_writer_guards_retained() {
        let (_directory, database, view) = writer();
        let gate = crate::authority_admission::AuthorityAdmission::default();
        let readers: Vec<_> = (0..512)
            .map(|_| view.try_build().unwrap().unwrap())
            .collect();
        assert!(matches!(
            build_query_replica_until(&database, 0, &mut || true, &gate, Some(&view)).unwrap(),
            ReadReplicaAcquisition::DeadlineElapsed
        ));
        assert!(matches!(
            build_query_replica_until(&database, 1000, &mut || false, &gate, Some(&view)).unwrap(),
            ReadReplicaAcquisition::ConnectionClosed
        ));
        let crate::authority_admission::Admission::Entered(_permit) = gate
            .acquire(Instant::now() + Duration::from_secs(5), &mut || true)
            .unwrap()
        else {
            panic!()
        };
        let _authority = database.lock().unwrap();
        thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel();
            for _ in 0..32 {
                let sender = sender.clone();
                let database = &database;
                let gate = &gate;
                let view = &view;
                scope.spawn(move || {
                    let result =
                        build_query_replica_until(database, 1000, &mut || true, gate, Some(view))
                            .unwrap();
                    sender
                        .send(matches!(result, ReadReplicaAcquisition::Built(_)))
                        .unwrap();
                });
            }
            for _ in 0..32 {
                assert!(receiver.recv_timeout(Duration::from_secs(5)).unwrap());
            }
        });
        drop(_authority);
        drop(readers);
    }
    #[test]
    fn published_query_does_not_bypass_poisoned_authority() {
        let (_directory, database, view) = writer();
        let database = Arc::new(database);
        let other = Arc::clone(&database);
        assert!(thread::spawn(move || {
            let _guard = other.lock().unwrap();
            panic!("authority poison");
        })
        .join()
        .is_err());
        let gate = crate::authority_admission::AuthorityAdmission::default();
        assert_eq!(
            build_query_replica_until(&database, 100, &mut || true, &gate, Some(&view))
                .err()
                .unwrap()
                .to_string(),
            "storage.v2 authority mutex is poisoned"
        );
    }
}

#[cfg(test)]
mod snapshot_capture_deadline_tests {
    use super::*;
    #[test]
    fn authority_capture_preserves_deadline_and_connection_close_without_leaking_roots() {
        for connection_closes in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
            let view = authority.enable_published_queries().unwrap();
            let database = Mutex::new(authority);
            let held = database.lock().unwrap();
            let admission = crate::authority_admission::AuthorityAdmission::default();
            let mut probes = 0;
            let started = Instant::now();
            let outcome = build_replica_until(
                &database,
                20,
                &mut || {
                    probes += 1;
                    !connection_closes || probes == 1
                },
                &admission,
                ReplicaPurpose::Preparation,
                None,
            )
            .unwrap();
            if connection_closes {
                assert!(matches!(outcome, ReplicaBuildOutcome::ConnectionClosed));
            } else {
                assert!(matches!(outcome, ReplicaBuildOutcome::DeadlineElapsed));
            }
            assert!(started.elapsed() < Duration::from_secs(1));
            // With an active PublishedQueryView, Preparation captures lock-free even while
            // the authority mutex is held, and releases its pin cleanly on drop.
            let lock_free = build_replica_until(
                &database,
                20,
                &mut || true,
                &admission,
                ReplicaPurpose::Preparation,
                Some(&view),
            )
            .unwrap();
            assert!(matches!(lock_free, ReplicaBuildOutcome::Built(_)));
            drop(lock_free);
            drop(held);
            assert_eq!(
                database
                    .lock()
                    .unwrap()
                    .snapshot_pin_metrics()
                    .unwrap()
                    .active_handles,
                0
            );
            assert!(view.try_build().unwrap().is_ok());
        }
    }
}

#[cfg(test)]
mod poisoned_snapshot_capture_tests {
    use super::*;
    use std::sync::Arc;
    #[test]
    fn snapshot_capture_keeps_authority_poison_visible_with_many_live_readers() {
        let directory = tempfile::tempdir().unwrap();
        let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
        let view = authority.enable_published_queries().unwrap();
        let readers: Vec<_> = (0..512)
            .map(|_| view.try_build().unwrap().unwrap())
            .collect();
        let database = Arc::new(Mutex::new(authority));
        let poison = Arc::clone(&database);
        assert!(std::thread::spawn(move || {
            let _guard = poison.lock().unwrap();
            panic!("intentional authority poison");
        })
        .join()
        .is_err());
        let admission = crate::authority_admission::AuthorityAdmission::default();
        for purpose in [ReplicaPurpose::Preparation, ReplicaPurpose::Query] {
            let result = build_replica_until(
                &database,
                1000,
                &mut || true,
                &admission,
                purpose,
                Some(&view),
            );
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("authority poison was hidden"),
            };
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert_eq!(error.to_string(), "storage.v2 authority mutex is poisoned");
        }
        drop(readers);
    }
}
