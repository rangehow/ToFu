//! Speculative zero-pin cache-only fast path for hot published reads.
//!
//! Expected cache-only misses (cold B+Tree pages, external blobs, non-blocking
//! lock contention) fall back silently to pinned published reads without
//! emitting `request_error` daemon log spam or re-parsing/re-compiling the
//! request payload.

use super::{DispatchedResponse, StorageV2Session, StorageV2Stores};
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;

/// Outcome of the published query cache and LAT-1.4 zero-pin cache-only fast path.
pub(super) enum CacheOnlyFastPathOutcome {
    /// Query was answered from the snapshot result cache, answered from the
    /// zero-pin cache-only replica, or failed deterministic compilation before
    /// acquiring any replica.
    Responded(DispatchedResponse),
    /// Cache-only execution declined (cold page, external blob, contention, or
    /// non-ok execution); hand the already-compiled `TransactionIr` directly to
    /// the pinned read fallback so JSON parsing and compilation never run twice.
    Fallback(TransactionIr),
}

/// Hot published reads eligible for the LAT-1.4 zero-pin cache-only fast path.
/// `turn.sync.snapshot` is excluded because it structurally reads external blobs.
fn is_cache_only_candidate(operation: &str) -> bool {
    matches!(
        operation,
        "record.get"
            | "record.list"
            | "conversation.count"
            | "conversation.get"
            | "conversation.list"
            | "turn.get"
            | "turn.revision"
            | "attempt.get"
    )
}

pub(super) fn try_cache_only_query(
    stores: &StorageV2Stores<'_>,
    session: &StorageV2Session,
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Option<CacheOnlyFastPathOutcome> {
    let view = stores.published_queries.as_ref()?;
    let request = admitted.request;
    if let Some(cached) = view.try_cached(request.into()) {
        return Some(CacheOnlyFastPathOutcome::Responded(
            DispatchedResponse::successful(request, cached.into_response()),
        ));
    }
    if !is_cache_only_candidate(admitted.operation.name) {
        return None;
    }
    // Compile once before speculative cache-only execution so cold misses reuse
    // the compiled `TransactionIr` on the pinned fallback without re-parsing JSON.
    let ir = match crate::semantic_executor::compile_admitted_query_once(admitted, now_unix_ms) {
        Ok(ir) => ir,
        Err(error) => {
            return Some(CacheOnlyFastPathOutcome::Responded(
                session.finish_admitted(admitted, Err(error), Vec::new()),
            ));
        }
    };
    if let Some((snapshot, response)) = view.try_with_cache_only(|snapshot, mut replica| {
        let _probe = crate::request_profile::Probe::new(crate::request_profile::QUERY_EXECUTE);
        session
            .try_dispatch_compiled_cache_only(&mut replica, admitted, &ir, now_unix_ms)
            .map(|response| (snapshot, response))
    }) {
        view.remember(request, snapshot, &response);
        return Some(CacheOnlyFastPathOutcome::Responded(response));
    }
    Some(CacheOnlyFastPathOutcome::Fallback(ir))
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::engine_log::test_capture::LogCaptureGuard;
    use crate::protocol::PROTOCOL_VERSION;
    use serde_json::{json, Value};

    fn hello() -> Hello {
        Hello {
            correlation_id: [1; 16],
            minimum_version: PROTOCOL_VERSION,
            maximum_version: PROTOCOL_VERSION,
            schema_ids: vec![STORAGE_SCHEMA_VERSION],
            auth_token: [9; crate::protocol::AUTH_TOKEN_BYTES],
        }
    }

    fn request(operation: &str, owner_id: u64, payload: Value) -> Request {
        Request {
            correlation_id: [4; 16],
            deadline_unix_ms: 20_000,
            owner_id,
            tenant_id: Some(7),
            command_id: None,
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: operation.to_owned(),
            payload: serde_json::to_vec(&payload).unwrap(),
        }
    }

    fn session() -> StorageV2Session {
        StorageV2Authenticator::new(
            &[9; crate::protocol::AUTH_TOKEN_BYTES],
            AuthenticatedScope {
                owner_id: 11,
                tenant_id: Some(7),
            },
        )
        .unwrap()
        .authenticate(&hello())
        .unwrap()
    }

    #[test]
    fn cache_only_cold_page_and_blob_misses_fall_back_without_request_error_logs() {
        let directory = tempfile::tempdir().unwrap();
        let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
        authority.set_write_overlay_for_test(false);
        let view = authority.enable_published_queries().unwrap();
        let observer = view.observer();
        authority
            .configure_hot_data_caches(0, 64 * 1024 * 1024)
            .unwrap();
        let database = Mutex::new(authority);
        let stores = StorageV2Stores::new(&database, None).with_published_queries(view.clone());
        let session = session();

        // Seed one inline record and one external-blob record (> MAX_ENTITY_INLINE_VALUE_BYTES).
        let mut put_inline = request(
            "record.put",
            11,
            json!({
                "user_id": 11,
                "namespace": "cache.only.log",
                "key": "inline",
                "value": {"kind": "inline"}
            }),
        );
        put_inline.command_id = Some("cache-only-log-inline".to_owned());
        let RequestDispatch::Responded(resp) = dispatch_one_request(
            &stores,
            &session,
            &put_inline,
            false,
            5_000,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap() else {
            panic!("inline put disconnected")
        };
        assert_eq!(resp.status, 0);

        let large_text = "b".repeat(16 * 1024);
        let mut put_blob = request(
            "record.put",
            11,
            json!({
                "user_id": 11,
                "namespace": "cache.only.log",
                "key": "blob",
                "value": {"kind": "blob", "body": large_text}
            }),
        );
        put_blob.command_id = Some("cache-only-log-blob".to_owned());
        let RequestDispatch::Responded(resp) = dispatch_one_request(
            &stores,
            &session,
            &put_blob,
            false,
            5_000,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap() else {
            panic!("blob put disconnected")
        };
        assert_eq!(resp.status, 0);

        let capture = LogCaptureGuard::start();

        // 1. External-blob read hits cache-only miss in ReplicaBlockIo::read_verified,
        //    must fall back cleanly and emit ZERO request_error logs.
        let get_blob = request(
            "record.get",
            11,
            json!({"user_id": 11, "namespace": "cache.only.log", "key": "blob"}),
        );
        let RequestDispatch::Responded(blob_resp) = dispatch_one_request(
            &stores,
            &session,
            &get_blob,
            false,
            5_000,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap() else {
            panic!("blob get disconnected")
        };
        assert_eq!(blob_resp.status, 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&blob_resp.payload).unwrap()["value"]["body"],
            json!(large_text)
        );
        let blob_errors: Vec<_> = capture
            .take()
            .into_iter()
            .filter(|entry| entry.target == "request_error")
            .collect();
        assert!(
            blob_errors.is_empty(),
            "external-blob cache-only miss must not emit request_error logs, got: {blob_errors:?}"
        );

        // 2. Cold page miss (evict decoded entity page cache) must also fall back
        //    cleanly and emit ZERO request_error logs.
        database
            .lock()
            .unwrap()
            .configure_hot_data_caches(0, 0)
            .unwrap();
        let before_total = observer.metrics()["successfulReads"].as_u64().unwrap();
        let before_cache_only = observer.metrics()["cacheOnlyReads"].as_u64().unwrap();

        let get_inline = request(
            "record.get",
            11,
            json!({"user_id": 11, "namespace": "cache.only.log", "key": "inline"}),
        );
        let RequestDispatch::Responded(cold_resp) = dispatch_one_request(
            &stores,
            &session,
            &get_inline,
            false,
            5_000,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap() else {
            panic!("cold get disconnected")
        };
        assert_eq!(cold_resp.status, 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&cold_resp.payload).unwrap()["value"],
            json!({"kind": "inline"})
        );
        assert_eq!(
            observer.metrics()["cacheOnlyReads"].as_u64().unwrap(),
            before_cache_only
        );
        assert_eq!(
            observer.metrics()["successfulReads"].as_u64().unwrap(),
            before_total + 1
        );
        let cold_errors: Vec<_> = capture
            .take()
            .into_iter()
            .filter(|entry| entry.target == "request_error")
            .collect();
        assert!(
            cold_errors.is_empty(),
            "cold-page cache-only miss must not emit request_error logs, got: {cold_errors:?}"
        );

        // 3. Direct session.dispatch_admitted against a cache-only replica that misses
        //    must classify as typed CacheOnlyMiss (STATUS_UNAVAILABLE, never conflict)
        //    and emit ZERO request_error logs.
        let direct_admitted = session.admit(&get_inline, 5_000).unwrap();
        let direct_missed = view.try_with_cache_only(|_, mut replica| {
            let response = session.dispatch_admitted(
                &mut replica,
                direct_admitted,
                5_000,
                AuthorityGarbageCollectionBudget::conservative(),
            );
            assert!(replica.cache_only_missed());
            assert_eq!(response.status, STATUS_UNAVAILABLE);
            assert_eq!(response.error_code.as_deref(), Some("database_unavailable"));
            Some(())
        });
        assert_eq!(direct_missed, Some(()));
        let direct_errors: Vec<_> = capture
            .take()
            .into_iter()
            .filter(|entry| entry.target == "request_error")
            .collect();
        assert!(
            direct_errors.is_empty(),
            "direct dispatch_admitted cache-only miss must not emit request_error logs, got: {direct_errors:?}"
        );

        // 4. Real protocol error on a cache-only-eligible query MUST STILL emit
        //    exactly ONE request_error log (never zero, never duplicated).
        let bad_get = request("record.get", 11, json!({"user_id": 11}));
        let RequestDispatch::Responded(bad_resp) = dispatch_one_request(
            &stores,
            &session,
            &bad_get,
            false,
            5_000,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap() else {
            panic!("bad get disconnected")
        };
        assert_eq!(bad_resp.status, STATUS_BAD_REQUEST);
        let protocol_errors: Vec<_> = capture
            .take()
            .into_iter()
            .filter(|entry| entry.target == "request_error")
            .collect();
        assert_eq!(
            protocol_errors.len(),
            1,
            "real protocol error must emit exactly one request_error log, got: {protocol_errors:?}"
        );
        assert!(protocol_errors[0].message.contains("operation=record.get"));

        // 5. Expected optimistic CAS conflict (version conflict on record.put)
        //    logs calmly at info under request_cas_conflict (zero request_error).
        let mut stale_put = request(
            "record.put",
            11,
            json!({
                "user_id": 11,
                "namespace": "cache.only.log",
                "key": "inline",
                "expected_version": 0,
                "value": {"kind": "conflict"}
            }),
        );
        stale_put.command_id = Some("cache-only-log-conflict".to_owned());
        let RequestDispatch::Responded(conflict_resp) = dispatch_one_request(
            &stores,
            &session,
            &stale_put,
            false,
            5_000,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap() else {
            panic!("conflict put disconnected")
        };
        assert_eq!(conflict_resp.status, STATUS_CONFLICT);
        let cas_logs = capture.take();
        let cas_errors: Vec<_> = cas_logs
            .iter()
            .filter(|entry| entry.target == "request_error")
            .collect();
        assert!(
            cas_errors.is_empty(),
            "expected CAS conflict must log at request_cas_conflict instead of request_error, got: {cas_errors:?}"
        );
        let cas_infos: Vec<_> = cas_logs
            .iter()
            .filter(|entry| entry.level == "info" && entry.target == "request_cas_conflict")
            .collect();
        assert_eq!(
            cas_infos.len(),
            1,
            "expected CAS conflict must emit exactly one request_cas_conflict info log, got: {cas_logs:?}"
        );
        assert!(cas_infos[0].message.contains("code=database_conflict"));

        // 6. Real non-CAS conflict (reusing a committed command_id with a different
        //    payload) MUST STILL emit exactly ONE request_error log.
        let mut reused_cmd_put = request(
            "record.put",
            11,
            json!({
                "user_id": 11,
                "namespace": "cache.only.log",
                "key": "inline",
                "value": {"kind": "different-payload"}
            }),
        );
        reused_cmd_put.command_id = Some("cache-only-log-inline".to_owned());
        let RequestDispatch::Responded(reused_resp) = dispatch_one_request(
            &stores,
            &session,
            &reused_cmd_put,
            false,
            5_000,
            &mut || 5_000,
            &mut || true,
        )
        .unwrap() else {
            panic!("reused command put disconnected")
        };
        assert_eq!(reused_resp.status, STATUS_CONFLICT);
        let reused_errors: Vec<_> = capture
            .take()
            .into_iter()
            .filter(|entry| entry.level == "error" && entry.target == "request_error")
            .collect();
        assert_eq!(
            reused_errors.len(),
            1,
            "real non-CAS conflict must emit exactly one request_error log, got: {reused_errors:?}"
        );
        assert!(reused_errors[0].message.contains("code=database_conflict"));
    }
}
