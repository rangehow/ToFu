//! The stable storage failure taxonomy (`packages/tofu-core-rs/src`).

use std::fmt;

use crate::contract::contract;

/// A sanitized, transport-stable storage failure.
///
/// Field semantics match the Python `StorageError` dataclass exactly: a code
/// outside the stable taxonomy folds to `database_internal` and keeps the
/// authority's own code in `wire_code` for diagnostics, and
/// `request_not_dispatched` (which unlocks command replay) is only ever set
/// by this client's own pre-dispatch proofs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub operation_id: String,
    pub request_not_dispatched: bool,
    pub wire_code: String,
    /// The peer closed at a frame boundary (`_ConnectionClosedError`): an
    /// availability failure whose command replay is receipt-safe.
    pub(crate) connection_closed: bool,
}

impl StorageError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        let (code, wire_code) = if contract().error_codes.contains(code) {
            (code.to_owned(), String::new())
        } else {
            ("database_internal".to_owned(), code.to_owned())
        };
        Self {
            code,
            message: message.into(),
            retryable: false,
            retry_after_ms: None,
            operation_id: String::new(),
            request_not_dispatched: false,
            wire_code,
            connection_closed: false,
        }
    }

    /// `StorageError(code, message, retryable, retry_after_ms)`.
    pub fn retryable(code: &str, message: impl Into<String>, retry_after_ms: u64) -> Self {
        let mut error = Self::new(code, message);
        error.retryable = true;
        error.retry_after_ms = Some(retry_after_ms);
        error
    }

    pub(crate) fn not_dispatched(mut self) -> Self {
        self.request_not_dispatched = true;
        self
    }

    pub(crate) fn with_operation(mut self, operation: &str) -> Self {
        self.operation_id = operation.to_owned();
        self
    }

    /// `is_transient_storage_error`: a classified availability failure.
    pub fn is_transient(&self) -> bool {
        crate::policy::is_transient_storage_code(&self.code)
    }

    /// The JSON shape of `StorageError.to_payload()`.
    pub fn to_payload(&self) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "code": self.code,
            "message": self.message,
            "retryable": self.retryable,
            "retry_after_ms": self.retry_after_ms,
            "operation_id": self.operation_id,
        });
        if self.request_not_dispatched {
            payload["request_not_dispatched"] = serde_json::Value::Bool(true);
        }
        if !self.wire_code.is_empty() {
            payload["wire_code"] = serde_json::Value::String(self.wire_code.clone());
        }
        payload
    }

    /// One-line rendering carrying every diagnostic field for logs and tool
    /// results forwarded upstream: the folded stable `code`, the authority's
    /// original `wire_code` when the taxonomy folded it, the operation that
    /// was refused, and the retry/dispatch facts a debugger needs to tell a
    /// deterministic refusal from a transient one. The message is collapsed
    /// to one line; it is data, never parsed back.
    pub fn diagnostic(&self) -> String {
        let message: Vec<&str> = self.message.split_whitespace().collect();
        format!(
            "code={} wire_code={} operation_id={} retryable={} \
             request_not_dispatched={} retry_after_ms={} message={}",
            self.code,
            self.wire_code,
            self.operation_id,
            self.retryable,
            self.request_not_dispatched,
            self.retry_after_ms
                .map(|ms| ms.to_string())
                .unwrap_or_default(),
            message.join(" "),
        )
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for StorageError {}

pub type StorageResult<T> = Result<T, StorageError>;

/// Availability-class retries escalate from this base (`v2_client`
/// `_AVAILABILITY_BACKOFF_BASE_S`); load shedding uses it as its first hint.
pub(crate) const AVAILABILITY_BACKOFF_BASE_MS: u64 = 500;

/// `StorageV2Client._to_storage_error`: one failed wire response (or a
/// refused Hello) mapped onto the stable taxonomy.
pub(crate) fn from_wire(
    wire_code: Option<&str>,
    wire_message: Option<&str>,
    retryable: bool,
    operation: &str,
) -> StorageError {
    let wire_code = wire_code.unwrap_or("");
    let message = match wire_message {
        Some(message) if !message.is_empty() => message,
        _ => "storage.v2 request failed",
    };
    // Engines predating the domain_resource_bound split shed the
    // deterministic per-request bound as a retryable availability failure
    // whose whole message is the wire code (`is_resource_bound_refusal`
    // recognizes the same shape). Replaying it re-hits the bound.
    let legacy_resource_bound = retryable && message == "database_resource_exhausted";
    let code = if legacy_resource_bound {
        "database_resource_exhausted"
    } else {
        match wire_code {
            // A retryable refusal is transient load shedding; a non-retryable
            // one is a deterministic per-request bound the caller must shrink.
            "database_resource_exhausted" if retryable => "database_unavailable",
            "database_resource_exhausted" => "database_resource_exhausted",
            "authority_scope_mismatch" => "database_forbidden",
            "deadline_elapsed" => "database_timeout",
            other => other,
        }
    };
    let mut error = StorageError::new(code, message).with_operation(operation);
    if wire_code != code {
        error.wire_code = wire_code.to_owned();
    }
    if retryable && !legacy_resource_bound {
        error.retryable = true;
        error.retry_after_ms = Some(if wire_code == "database_resource_exhausted" {
            AVAILABILITY_BACKOFF_BASE_MS
        } else {
            50
        });
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_codes_fold_to_internal_and_keep_the_wire_code() {
        let error = StorageError::new("invalid_request", "bad");
        assert_eq!(error.code, "database_internal");
        assert_eq!(error.wire_code, "invalid_request");
    }

    #[test]
    fn wire_mapping_splits_resource_exhaustion_by_retry_policy() {
        let shed = from_wire(Some("database_resource_exhausted"), Some("x"), true, "op");
        assert_eq!(
            (
                shed.code.as_str(),
                shed.wire_code.as_str(),
                shed.message.as_str(),
                shed.retry_after_ms,
            ),
            (
                "database_unavailable",
                "database_resource_exhausted",
                "x",
                Some(500)
            )
        );
        let bound = from_wire(Some("database_resource_exhausted"), Some("x"), false, "op");
        assert_eq!(
            (bound.code.as_str(), bound.retry_after_ms),
            ("database_resource_exhausted", None)
        );
        let deadline = from_wire(Some("deadline_elapsed"), None, false, "op");
        assert_eq!(deadline.code, "database_timeout");
        assert_eq!(deadline.message, "storage.v2 request failed");
        assert_eq!(deadline.operation_id, "op");
        let scope = from_wire(Some("authority_scope_mismatch"), Some("m"), true, "op");
        assert_eq!(
            (scope.code.as_str(), scope.retry_after_ms),
            ("database_forbidden", Some(50))
        );
    }

    #[test]
    fn diagnostic_and_payload_keep_the_folded_wire_code() {
        let error = from_wire(
            Some("database_protocol_error"),
            Some("turn.create_pair conversation_id is required"),
            false,
            "turn.create_pair",
        );
        let diagnostic = error.diagnostic();
        assert!(
            diagnostic.contains("code=database_protocol_error")
                && diagnostic.contains("wire_code=")
                && diagnostic.contains("operation_id=turn.create_pair")
                && diagnostic.contains("retryable=false")
                && diagnostic.contains("message=turn.create_pair conversation_id is required"),
            "{diagnostic}"
        );
        let payload = error.to_payload();
        assert_eq!(payload["code"], "database_protocol_error");
        assert_eq!(payload["operation_id"], "turn.create_pair");
        assert!(payload.get("wire_code").is_none());

        let folded = StorageError::new("invalid_request", "bad\npayload");
        let diagnostic = folded.diagnostic();
        assert!(
            diagnostic.contains("code=database_internal"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("wire_code=invalid_request"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("message=bad payload"), "{diagnostic}");
        assert_eq!(folded.to_payload()["wire_code"], "invalid_request");
    }

    #[test]
    fn legacy_retryable_resource_bound_is_not_retried() {
        let legacy = from_wire(
            Some("database_unavailable"),
            Some("database_resource_exhausted"),
            true,
            "op",
        );
        assert_eq!(legacy.code, "database_resource_exhausted");
        assert!(!legacy.retryable);
        assert_eq!(legacy.retry_after_ms, None);
    }

    #[test]
    fn retryable_refusal_keeps_literal_and_wire_code_in_diagnostics_and_payload() {
        let error = from_wire(
            Some("database_resource_exhausted"),
            Some("compaction archive collection is full"),
            true,
            "compaction_archive.create",
        );
        assert_eq!(
            (
                error.code.as_str(),
                error.wire_code.as_str(),
                error.message.as_str(),
                error.retryable,
                error.retry_after_ms,
            ),
            (
                "database_unavailable",
                "database_resource_exhausted",
                "compaction archive collection is full",
                true,
                Some(500),
            )
        );
        let payload = error.to_payload();
        assert_eq!(payload["wire_code"], "database_resource_exhausted");
        assert_eq!(payload["message"], "compaction archive collection is full");
        assert!(error
            .diagnostic()
            .contains("wire_code=database_resource_exhausted"));
    }
}
