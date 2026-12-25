use std::fmt;
use std::io;

// Resume-operation (continue/checkpoint_resume/answer_guidance) contextSnapshot
// rebind budget — mirrors the sidecar's _CTX_SNAPSHOT_MAX_BYTES.

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SemanticExecutionError {
    InvalidPayload,
    /// Deterministic validation fence. The message travels as the response
    /// `error_message` (same wire code as `InvalidPayload`) so client logs
    /// name the fence. Messages are built only from compile-time literals,
    /// the operation name, and payload field names — never request values —
    /// so they can never echo request bytes.
    InvalidPayloadFence(String),
    ToolResultQuery(&'static str, bool),
    DiagnosticInvalidPayload,
    SearchCursorInvalidPayload,
    DiagnosticUnsupported,
    NotFound,
    AuthorityScopeMismatch,
    DeadlineElapsed,
    UnsupportedOperation,
    Conflict,
    /// Ownership conflict raised through [`conflict_fence`]. Its compile-time
    /// literal travels as the response `error_message` (same wire code as
    /// `Conflict`), so clients log which fence refused them, as SQL does.
    ConflictFence(&'static str),
    TurnInProgress,
    TurnLaneAdvanced,
    TurnParentInvalid,
    TurnProjectionStale,
    TurnSupersededByHuman,
    TurnLaterTurnsUnacknowledged,
    TurnLaterTurnsChanged,
    /// Deterministic corruption fence. The payload is a bounded diagnostic
    /// naming the exact fence that fired; it travels as the response
    /// `error_message` while `error_code` stays `database_integrity`, so
    /// clients classify on the code and never parse this text.
    Integrity(String),
    /// An engine failure no classification recognizes: a poisoned lock, a
    /// panicked worker, an invariant the engine checks. A retry of the same
    /// request cannot pass before the process restarts, so it answers the
    /// non-retryable `database_internal` with a bounded diagnostic naming the
    /// cause; as a retryable `database_unavailable` clients retried it for as
    /// long as the authority kept answering.
    Internal(String),
    StorageUnavailable,
    /// The volume refused space (ENOSPC) or quota (EDQUOT). Same retryable
    /// `database_unavailable` wire code as `StorageUnavailable`, so every
    /// caller keeps its transient handling; the fixed `error_message`
    /// `storage_full` names the cause.
    StorageFull,
    PayloadTooLarge,
    /// Retryable `database_resource_exhausted`: transient capacity, quota or
    /// memory refusal. Only `crate::resource_exhaustion` can build the token,
    /// after it read the class the construction site declared.
    ResourceExhausted(crate::resource_exhaustion::TransientRefusal),
    /// Same `database_resource_exhausted` wire code as `ResourceExhausted`,
    /// but non-retryable: a deterministic bound (resource-exhaustion reason
    /// `domain_resource_bound`) re-fires on the identical replay, so the
    /// caller must shrink the request instead. Its fixed literal travels as
    /// the response `error_message`.
    ResourceBound(crate::resource_exhaustion::BoundRefusal),
    CapacityBusy,
    PluginStorageIncompatible,
    /// Internal speculative cache-only read miss; handled silently before wire
    /// response emission so cold pages/blobs fall back to a pinned replica
    /// without ever logging `database_conflict`.
    CacheOnlyMiss,
}

impl SemanticExecutionError {
    /// Name the operation on a payload refusal at the execution boundary:
    /// a bare `InvalidPayload` becomes a fence carrying the operation, and
    /// an existing fence without the operation prefix gains it. Field-level
    /// fences from the compile lap keep their detail. Other variants (and
    /// their wire codes) pass through untouched. This is what makes every
    /// `database_protocol_error` refusal self-describing on the wire and in
    /// the server log, whichever compile lap rejected the payload.
    pub(crate) fn with_operation_context(self, operation: &str) -> Self {
        match self {
            SemanticExecutionError::InvalidPayload => {
                SemanticExecutionError::InvalidPayloadFence(format!("{operation}: invalid payload"))
            }
            SemanticExecutionError::InvalidPayloadFence(message) => {
                let prefix = format!("{operation}:");
                if message.starts_with(&prefix) {
                    SemanticExecutionError::InvalidPayloadFence(message)
                } else {
                    SemanticExecutionError::InvalidPayloadFence(format!("{operation}: {message}"))
                }
            }
            other => other,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidPayload | Self::InvalidPayloadFence(_) => "database_protocol_error",
            Self::ToolResultQuery(code, _) => code,
            Self::DiagnosticInvalidPayload | Self::SearchCursorInvalidPayload => {
                "database_invalid_payload"
            }
            Self::DiagnosticUnsupported => "database_unsupported",
            Self::NotFound => "database_not_found",
            Self::AuthorityScopeMismatch => "authority_scope_mismatch",
            Self::DeadlineElapsed => "deadline_elapsed",
            Self::UnsupportedOperation => "operation_not_implemented",
            Self::Conflict | Self::ConflictFence(_) => "database_conflict",
            Self::TurnInProgress => "turn_in_progress",
            Self::TurnLaneAdvanced => "turn_lane_advanced",
            Self::TurnParentInvalid => "turn_parent_invalid",
            Self::TurnProjectionStale => "turn_projection_stale",
            Self::TurnSupersededByHuman => "turn_superseded_by_human",
            Self::TurnLaterTurnsUnacknowledged => "turn_later_turns_unacknowledged",
            Self::TurnLaterTurnsChanged => "turn_later_turns_changed",
            Self::Integrity(_) => "database_integrity",
            Self::Internal(_) => "database_internal",
            Self::StorageUnavailable | Self::StorageFull => "database_unavailable",
            Self::PayloadTooLarge => "storage_payload_too_large",
            Self::ResourceExhausted(_) | Self::ResourceBound(_) => "database_resource_exhausted",
            Self::CapacityBusy => "database_busy",
            Self::PluginStorageIncompatible => "plugin_storage_incompatible",
            Self::CacheOnlyMiss => "database_unavailable",
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(
            self,
            Self::StorageUnavailable
                | Self::StorageFull
                | Self::ResourceExhausted(_)
                | Self::CapacityBusy
                | Self::CacheOnlyMiss
                | Self::ToolResultQuery(_, true)
        )
    }
}

/// Cap one integrity or internal diagnostic for the wire: a single line within the
/// protocol error-message budget, so the response encoder never rejects an
/// error frame of its own. The cap counts BYTES: multibyte input must stay
/// under `MAX_ERROR_MESSAGE_BYTES` too, and truncation never splits UTF-8.
fn bounded_integrity_message(message: &str) -> String {
    const MAX_INTEGRITY_MESSAGE_BYTES: usize = 400;
    let single_line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.len() <= MAX_INTEGRITY_MESSAGE_BYTES {
        return single_line;
    }
    let mut end = MAX_INTEGRITY_MESSAGE_BYTES;
    while end > 0 && !single_line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &single_line[..end])
}

/// Literal reason of a caller-correctable storage validation failure.
#[derive(Debug)]
struct ValidationFence(&'static str);

impl fmt::Display for ValidationFence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ValidationFence {}

/// `InvalidInput` storage error whose literal reason reaches the client.
/// Ordinary `InvalidInput` messages may be formatted from request values and
/// keep the bare code; only this typed literal is forwarded.
pub(crate) fn validation_fence(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, ValidationFence(reason))
}

/// Literal reason of a deterministic ownership or identity conflict.
#[derive(Debug)]
struct ConflictReason(&'static str);

/// A command ID whose stored receipt names another request or operation. The
/// SQL authority refuses with the same text (`receipt_codec`); clients tell
/// an already accepted command from an ordinary conflict by this literal
/// (`lib.agent_core.storage_errors.is_command_id_reuse`).
pub(crate) const COMMAND_ID_REUSED: &str = "command_id was reused for a different request";

/// A versioned document `expected_version`/`expected_value` CAS refusal.
/// Unlike the bare `Conflict` code, this literal reaches the wire so a
/// `database_conflict` distinguishes a version CAS race from command-id reuse
/// (`COMMAND_ID_REUSED`) or a domain guard refusal.
pub(crate) const VERSION_CONFLICT: &str = "versioned document version conflict";

impl fmt::Display for ConflictReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ConflictReason {}

/// Marker for a versioned-document optimistic version/CAS refusal before an
/// operation boundary decides whether to expose a stable wire detail.
#[derive(Debug)]
pub(crate) struct VersionConflict;

impl fmt::Display for VersionConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("versioned document version conflict")
    }
}

impl std::error::Error for VersionConflict {}

/// `AlreadyExists` storage error whose literal reason reaches the client.
/// Other conflicts keep the bare code; only this typed literal is forwarded.
pub(crate) fn conflict_fence(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, ConflictReason(reason))
}

pub(crate) fn version_conflict() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, VersionConflict)
}

/// Build the integrity variant with a bounded diagnostic message.
pub(crate) fn integrity_failure(message: impl AsRef<str>) -> SemanticExecutionError {
    SemanticExecutionError::Integrity(bounded_integrity_message(message.as_ref()))
}

/// Build the internal variant with a bounded diagnostic message.
pub(crate) fn internal_failure(message: impl AsRef<str>) -> SemanticExecutionError {
    SemanticExecutionError::Internal(bounded_integrity_message(message.as_ref()))
}

/// Failures a retry can outlive, which answer the retryable
/// `database_unavailable`: the authority's latch (its recycle reopens it), an
/// OS error (also when `vfs::PathIoError` names it), a WAL write or sync
/// failure the barrier latched (a receipt resolves the commit), a component
/// closed or cancelled for a stop or restart, an index still opening, and a
/// write that made no progress. `map_storage_error` answers every other
/// unclassified failure as `Internal`.
fn retry_can_outlive(error: &io::Error) -> bool {
    crate::engine::requires_reopen(error)
        || crate::vfs::os_error_code(error).is_some()
        || crate::wal::is_latched_flush_failure(error)
        || matches!(
            error.kind(),
            io::ErrorKind::Interrupted
                | io::ErrorKind::NotConnected
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::WriteZero
        )
}

impl fmt::Display for SemanticExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for SemanticExecutionError {}

pub(crate) fn map_storage_error(error: io::Error) -> SemanticExecutionError {
    if crate::entity::is_cache_only_miss(&error) {
        return SemanticExecutionError::CacheOnlyMiss;
    }
    if let Some((code, retryable)) = crate::artifact::query::failure_classification(&error) {
        return SemanticExecutionError::ToolResultQuery(code, retryable);
    }
    if crate::engine::is_rotation_backpressure(&error) {
        return SemanticExecutionError::CapacityBusy;
    }

    if let Some(kind) = crate::turn::conflict_kind(&error) {
        return match kind {
            crate::turn::TurnConflictKind::InProgress => SemanticExecutionError::TurnInProgress,
            crate::turn::TurnConflictKind::LaneAdvanced => SemanticExecutionError::TurnLaneAdvanced,
            crate::turn::TurnConflictKind::ParentInvalid => {
                SemanticExecutionError::TurnParentInvalid
            }
            crate::turn::TurnConflictKind::ProjectionStale => {
                SemanticExecutionError::TurnProjectionStale
            }
            crate::turn::TurnConflictKind::SupersededByHuman => {
                SemanticExecutionError::TurnSupersededByHuman
            }
            crate::turn::TurnConflictKind::LaterTurnsUnacknowledged => {
                SemanticExecutionError::TurnLaterTurnsUnacknowledged
            }
            crate::turn::TurnConflictKind::LaterTurnsChanged => {
                SemanticExecutionError::TurnLaterTurnsChanged
            }
        };
    }
    if crate::plugin::is_incompatible(&error) {
        return SemanticExecutionError::PluginStorageIncompatible;
    }
    if error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::turn::ledger_ops::StaleCasRejected>())
        .is_some()
    {
        return SemanticExecutionError::ConflictFence("StaleCasRejected");
    }
    if error.to_string().starts_with("storage_payload_too_large:") {
        return SemanticExecutionError::PayloadTooLarge;
    }
    if let Some(refusal) = crate::resource_exhaustion::semantic_refusal(&error) {
        return refusal;
    }
    if crate::vfs::is_storage_full(&error) {
        return SemanticExecutionError::StorageFull;
    }
    match error.kind() {
        io::ErrorKind::InvalidInput => match error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<ValidationFence>())
        {
            Some(fence) if fence.0 == "invalid conversation search cursor" => {
                SemanticExecutionError::SearchCursorInvalidPayload
            }
            Some(fence) => SemanticExecutionError::InvalidPayloadFence(fence.0.to_owned()),
            None => SemanticExecutionError::InvalidPayload,
        },
        io::ErrorKind::NotFound => SemanticExecutionError::NotFound,
        io::ErrorKind::InvalidData => integrity_failure(error.to_string()),
        io::ErrorKind::PermissionDenied => SemanticExecutionError::AuthorityScopeMismatch,
        io::ErrorKind::WouldBlock | io::ErrorKind::AlreadyExists => match error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<ConflictReason>())
        {
            Some(reason) => SemanticExecutionError::ConflictFence(reason.0),
            None => SemanticExecutionError::Conflict,
        },
        io::ErrorKind::TimedOut => SemanticExecutionError::DeadlineElapsed,
        _ if retry_can_outlive(&error) => SemanticExecutionError::StorageUnavailable,
        _ => internal_failure(error.to_string()),
    }
}
